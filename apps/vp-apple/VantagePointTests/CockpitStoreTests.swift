import Foundation
import Testing
@testable import VantagePoint

/// 応答の時期をテストから決められる World。
actor ScriptedSession: WorldSession {
    nonisolated let updates: AsyncStream<WorldUpdate>
    nonisolated let sink: AsyncStream<WorldUpdate>.Continuation
    private var gate: CheckedContinuation<Void, any Error>?
    private(set) var opened: [ConversationTarget?] = []

    /// nil は、`pins/get` を知らない古い daemon。
    private let pins: FocusSlots?
    private(set) var pinWrites: [FocusSlots] = []

    init(pins: FocusSlots? = FocusSlots()) {
        self.pins = pins
        (updates, sink) = AsyncStream.makeStream()
    }
    /// daemon が整えた形を返すことを、dimGain で見分ける。
    func setPins(_ slots: FocusSlots) async throws -> FocusSlots {
        pinWrites.append(slots)
        try await wait()
        var saved = slots
        saved.dimGain = 0.75
        return saved
    }
    func start() {
        sink.yield(.link(.online))
        if let pins { sink.yield(.pins(pins)) }
        sink.yield(.repos([RepoInfo(name: "r", path: "/r", status: "running")]))
        sink.yield(.lanes(repoPath: "/r", ["a", "b"].map(Self.lane)))
    }
    static func lane(_ name: String) -> LaneInfo { lane(name, phase: "requesting") }
    static func lane(_ name: String, phase: String?) -> LaneInfo {
        let progress = phase.map { #","progress":{"phase":"\#($0)"}"# } ?? ""
        return LaneInfo(json: json(#"{"address":{"key":"r/lane/\#(name)","name":"\#(name)","repo":"r"},"sessions":{"focused":1,"root":1,"sessions":[{"key":1,"agent":"claude","mode":"gui","chat_capable":true\#(progress)}]}}"#), repoPath: "/r")!
    }
    func stop() { release(SessionError.notConnected) }
    func resume() {}
    private(set) var reconnects = 0
    func reconnect() { reconnects += 1 }
    func open(_ target: ConversationTarget?) { opened.append(target) }
    private func wait() async throws { try await withCheckedThrowingContinuation { gate = $0 } }
    var isWaiting: Bool { gate != nil }
    func release(_ error: (any Error)? = nil) {
        if let error { gate?.resume(throwing: error) } else { gate?.resume() }
        gate = nil
    }
    func submit(_ target: ConversationTarget, prompt: String, clientID: String) async throws { try await wait() }
    func respond(_ target: ConversationTarget, _ reply: PromptReply, thenMode: String?) async throws -> String? { try await wait(); return nil }
    private var interruptError: (any Error)?
    func failInterrupts(_ error: any Error) { interruptError = error }
    func interrupt(_ target: ConversationTarget) throws { if let interruptError { throw interruptError } }
    struct CreatedChat: Equatable { var laneKey: String, agent: String? }
    private(set) var createdChats: [CreatedChat] = []
    func createChat(repoPath: String, laneKey: String, agent: String?) async throws -> Int {
        createdChats.append(CreatedChat(laneKey: laneKey, agent: agent))
        try await wait()
        return 9
    }
    func startRepo(name: String) {}
    private var boards: [CheckedContinuation<[BoardItem], Never>] = []
    private var holdsBoards = false
    func holdBoards() { holdsBoards = true }
    var heldBoards: Int { boards.count }
    func releaseBoard(_ title: String) { boards.removeFirst().resume(returning: [BoardItem(id: title, kind: .text, content: "", title: title)]) }
    func board(repoPath: String, laneName: String) async -> [BoardItem] {
        holdsBoards ? await withCheckedContinuation { boards.append($0) } : []
    }
}

@MainActor
@Suite struct CockpitStoreTests {
    private let world = World(id: "w", name: "w", endpoints: [], credential: .creoID)

    private func until(_ condition: () async -> Bool) async throws {
        for _ in 0..<300 {
            if await condition() { return }
            try await Task.sleep(for: .milliseconds(10))
        }
        Issue.record("3 秒以内に起きない")
    }

    private func opened(pins: FocusSlots? = FocusSlots(), defaults: UserDefaults = UserDefaults(suiteName: "t-\(UUID())")!) async throws -> (CockpitStore, ScriptedSession) {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: defaults, replayLimit: .milliseconds(200)), session = ScriptedSession(pins: pins)
        store.begin(world, session)
        try await until { store.target != nil && store.link == .online }
        return (store, session)
    }

    @Test func reconnectingKeepsWordsConversationAndSelection() async throws {
        let (store, first) = try await opened()
        store.select(lane: ScriptedSession.lane("b"))
        store.draft = "書きかけ"
        store.setAnswerDraft(AnswerDraft(other: "途中", usesOther: true), "q", "k")
        let target = store.target, second = ScriptedSession()
        first.sink.yield(.link(.stopped("失効")))
        store.begin(world, second)
        #expect(store.draft == "書きかけ" && store.target == target && store.answerDraft("q", "k").other == "途中")
        try await until { await second.opened.last == target }
    }

    @Test func messageInFlightReturnsWhenReconnectingOrLeaving() async throws {
        let (store, first) = try await opened()
        store.draft = "届いたか不明"
        store.send()
        try await until { await first.isWaiting }
        store.begin(world, ScriptedSession())
        try await until { store.draft == "届いたか不明" }
        #expect(store.conversation?.submission == nil)

        let (other, session) = try await opened()
        other.draft = "離れる"
        other.send()
        try await until { await session.isWaiting }
        other.disconnect()
        other.begin(world, ScriptedSession())
        try await until { other.target != nil }
        #expect(other.draft == "離れる")
    }

    @Test func lateBoardFromTheOldConnectionIsDropped() async throws {
        let (store, first) = try await opened()
        await first.holdBoards()
        let late = Task { await store.refreshBoard() }
        try await until { await first.heldBoards == 1 }
        let second = ScriptedSession()
        await second.holdBoards()
        store.begin(world, second)
        let fresh = Task { await store.refreshBoard() }
        try await until { await second.heldBoards >= 1 }
        while await second.heldBoards > 0 { await second.releaseBoard("新") }
        await fresh.value
        await first.releaseBoard("古")
        await late.value
        #expect(store.boardItems.map(\.title) != ["古"])
    }

    @Test func requestAskedBeforeOpeningIsPointedOut() async throws {
        let (store, session) = try await opened()
        let target = try #require(store.target)
        session.sink.yield(.conversation(target, ["kind": "replay_end", "in_flight": false]))
        try await until { store.isWaitingWithoutCard }
        session.sink.yield(.conversation(target, json(#"{"kind":"question","request_id":"q","questions":[]}"#)))
        try await until { !store.isWaitingWithoutCard }
    }

    /// daemon の起動中は、一覧が途中までしか埋まっていない。
    @Test func missingLaneNeitherMovesTheUserNorDropsThePin() async throws {
        let (store, first) = try await opened()
        store.pinSelected(at: 5)
        try await until { await first.isWaiting }
        await first.release()
        let target = store.target, slots = store.slots
        store.draft = "書いている途中"
        for partial in [[], [ScriptedSession.lane("b")]] {
            first.sink.yield(.lanes(repoPath: "/r", partial))
            try await until { store.lanes.count == partial.count }
            #expect(store.target == target && store.draft == "書いている途中")
            #expect(store.slots.keys[5] == slots.keys[5])
        }
        first.sink.yield(.lanes(repoPath: "/r", ["a", "b"].map(ScriptedSession.lane)))
        try await until { store.selectedLane != nil }
        #expect(store.target == target && store.focusLanes[5]?.key == target?.laneKey)
    }

    // MARK: - #1–#8

    private static func slots(_ names: String?...) -> FocusSlots {
        FocusSlots(entries: names.map { $0.map { PinSlot(path: "/r", address: "r/lane/\($0)") } })
    }

    @Test func pinsComeOnlyFromTheMac() async throws {
        let (store, session) = try await opened()
        #expect(store.lanes.count == 2 && store.slots == FocusSlots(), "空の枠を、届いた lane で埋めない")
        session.sink.yield(.pins(Self.slots("b", nil, "a")))
        try await until { store.slots == Self.slots("b", nil, "a") }
        #expect(store.focusLanes.prefix(3).map { $0?.name } == ["b", nil, "a"])
    }

    @Test func pinningSendsTheWholeListAndTakesTheReply() async throws {
        let (store, session) = try await opened(pins: Self.slots("b"))
        store.select(lane: ScriptedSession.lane("a"))
        store.pinSelected(at: 3)
        #expect(store.slots == Self.slots("b", nil, nil, "a"), "返事を待たずに見せる")
        try await until { await session.isWaiting }
        // 保存の前に読まれた古い一覧で巻き戻さない。
        session.sink.yield(.pins(Self.slots("b")))
        session.sink.yield(.chatAgents(["印"]))
        try await until { store.chatAgents == ["印"] }
        #expect(store.slots.keys[3] == "r/lane/a")
        await session.release()
        try await until { store.slots.dimGain == 0.75 }
        #expect(await session.pinWrites == [Self.slots("b", nil, nil, "a")])
        // 保存が済めば、Mac での変更をまた受け取る。
        session.sink.yield(.pins(Self.slots("a")))
        try await until { store.slots == Self.slots("a") }
    }

    @Test func rapidEditsAreWrittenInOrderAndSettleOnTheLast() async throws {
        let (store, session) = try await opened(pins: Self.slots("a", "b"))
        store.moveSlot(from: 0, to: 1)
        store.clearSlot(0)
        try await until { await session.isWaiting }
        #expect(await session.pinWrites.count == 1)
        await session.release()
        try await until { await session.pinWrites.count == 2 }
        #expect(store.slots == Self.slots(nil, "a"), "前の返事で、後の操作を巻き戻さない")
        try await until { await session.isWaiting }
        await session.release()
        try await until { store.slots.dimGain == 0.75 }
        #expect(store.slots.keys == Self.slots(nil, "a").keys)
        #expect(await session.pinWrites == [Self.slots("b", "a"), Self.slots(nil, "a")])
    }

    @Test func failedPinWriteGoesBackToTheMacsList() async throws {
        let (store, session) = try await opened(pins: Self.slots("a", "b"))
        store.clearSlot(0)
        #expect(store.slots == Self.slots(nil, "b"))
        try await until { await session.isWaiting }
        await session.release(SessionError.refused("保存できない"))
        try await until { store.banner?.contains("保存できない") == true }
        #expect(store.slots == Self.slots("a", "b"))
    }

    /// `pins/set` は全部を上書きするので、読む前に送ると Mac の並びを消してしまう。
    @Test func pinsAreNotWrittenBeforeTheMacsListIsRead() async throws {
        let (store, session) = try await opened(pins: nil)
        store.pinSelected(at: 0)
        #expect(store.banner != nil && store.slots == FocusSlots())
        session.sink.yield(.pins(Self.slots("b")))
        try await until { store.slots == Self.slots("b") }
        session.sink.yield(.link(.retrying("切断")))
        try await until { store.link != .online }
        store.pinSelected(at: 4)
        #expect(store.slots == Self.slots("b"))
        #expect(await session.pinWrites.isEmpty)
    }

    @Test func pinWriteLostWithTheOldConnectionDoesNotBlockTheNewOne() async throws {
        let (store, first) = try await opened(pins: Self.slots("a"))
        store.clearSlot(0)
        try await until { await first.isWaiting }
        let second = ScriptedSession(pins: Self.slots("b"))
        store.begin(world, second)
        try await until { store.slots == Self.slots("b") }
        try await Task.sleep(for: .milliseconds(50))
        #expect(store.slots == Self.slots("b") && store.banner == nil)
        store.clearSlot(0)
        try await until { await second.isWaiting }
        #expect(await second.pinWrites == [FocusSlots()])
    }

    @Test func lastKnownPinsAreShownWhileConnectingAndTheOldOrderIsIgnored() async throws {
        let defaults = UserDefaults(suiteName: "t-\(UUID())")!
        defaults.set(["r/lane/a", "r/lane/b"], forKey: "focus-slots.w")
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: defaults)
        store.begin(world, ScriptedSession(pins: nil))
        #expect(store.slots == FocusSlots())
        _ = try await opened(pins: Self.slots("b", "a"), defaults: defaults)
        let next = CockpitStore(secrets: MemorySecretStore(), defaults: defaults)
        next.begin(world, ScriptedSession(pins: nil))
        #expect(next.slots == Self.slots("b", "a"))
    }

    // MARK: - 読んでいた位置

    @Test func readingPositionIsKeptPerConversationUntilLeaving() async throws {
        let (store, _) = try await opened()
        let a = try #require(store.target)
        #expect(store.scrollMemory(a) == ScrollMemory(followsBottom: true, anchorID: nil))
        store.rememberScroll(ScrollMemory(followsBottom: false, anchorID: "item-3"), for: a)
        store.select(lane: ScriptedSession.lane("b"))
        let b = try #require(store.target)
        #expect(store.scrollMemory(b).followsBottom)
        store.select(lane: ScriptedSession.lane("a"))
        #expect(store.scrollMemory(a) == ScrollMemory(followsBottom: false, anchorID: "item-3"))
        store.begin(world, ScriptedSession())
        #expect(store.scrollMemory(a).anchorID == "item-3", "同じ World への繋ぎ直しでは残す")
        store.disconnect()
        #expect(store.scrollMemory(a) == ScrollMemory())
        store.rememberScroll(ScrollMemory(followsBottom: false, anchorID: "x"), for: a)
        #expect(store.scrollMemory(a) == ScrollMemory(), "離れた後に画面が閉じても書き戻さない")
    }

    @Test func swappedHistoryKeepsTheReadingRow() async throws {
        let (store, session) = try await opened()
        let target = try #require(store.target)
        func send(_ kinds: String...) { for text in kinds { session.sink.yield(.conversation(target, json(text))) } }
        send(#"{"kind":"notice","message":"履歴に無い"}"#, #"{"kind":"user_message","text":"読んでいる"}"#)
        try await until { store.conversation?.items.count == 2 }
        store.rememberScroll(ScrollMemory(followsBottom: false, anchorID: "item-1", anchorOffset: 0.3), for: target)
        send(#"{"kind":"replay_start"}"#, #"{"kind":"user_message","text":"読んでいる"}"#, #"{"kind":"replay_end","in_flight":false}"#)
        try await until { store.scrollRequest != nil }
        #expect(store.scrollRequest?.target == target && store.scrollRequest?.memory == store.scrollMemory(target))
        #expect(store.scrollMemory(target) == ScrollMemory(followsBottom: false, anchorID: "item-0", anchorOffset: 0.3))
    }

    @Test func replayWithoutAnEndDoesNotFreezeTheScreen() async throws {
        let (store, session) = try await opened()
        let target = try #require(store.target)
        func send(_ kinds: String...) { for text in kinds { session.sink.yield(.conversation(target, json(text))) } }
        send(#"{"kind":"replay_start"}"#, #"{"kind":"message_chunk","text":"履歴"}"#)
        try await until { store.conversation?.isReplaying == true }
        #expect(store.conversation?.items.isEmpty == true)
        try await until { store.conversation?.assistantTexts == ["履歴"] }
        #expect(store.conversation?.isReplaying == false)

        // 切れている間は、途中までの履歴に替えない。
        send(#"{"kind":"replay_start"}"#, #"{"kind":"message_chunk","text":"途中"}"#)
        session.sink.yield(.link(.retrying("切断")))
        try await until { store.link != .online }
        try await Task.sleep(for: .milliseconds(400))
        #expect(store.conversation?.assistantTexts == ["履歴"])
        // つながった後も履歴が届かなければ、届いていた所までを見せて先へ進む。
        session.sink.yield(.link(.online))
        try await until { store.conversation?.assistantTexts == ["途中"] }
        #expect(store.conversation?.isReplaying == false)
    }

    @Test(arguments: [("requesting", PromptCard.Phase.open), ("working", .answered)])
    func unconfirmedAnswerIsDecidedOnlyByTheNextConnection(phase: String, expected: PromptCard.Phase) async throws {
        let (store, session) = try await opened()
        let target = try #require(store.target)
        session.sink.yield(.conversation(target, json(#"{"kind":"question","request_id":"q","questions":[]}"#)))
        try await until { store.conversation?.openPrompts.count == 1 }
        store.respond("q", .allow, summary: "はい")
        try await until { await session.isWaiting }
        await session.release(SessionError.unconfirmed("切断"))
        try await until { await session.reconnects == 1 }
        // 前の接続から遅れて届いた一覧では決めない。
        session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: phase)]))
        try await until { store.lanes.count == 1 }
        #expect(store.conversation?.prompt("q")?.phase == .checking)
        session.sink.yield(.link(.retrying("切断")))
        session.sink.yield(.link(.online))
        session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: phase)]))
        try await until { store.conversation?.prompt("q")?.phase == expected }
    }

    /// lane の状態と codex の一覧は、別の channel なのでどちらが先に届くか決まっていない。
    @Test(arguments: [true, false]) func undeliveredAsyncAnswerComesBack(lanesFirst: Bool) async throws {
        let (store, session) = try await opened()
        let target = try #require(store.target)
        let list = json(#"{"kind":"codex_interactions","requests":[{"request_id":"codex-async:1","kind":"async_question","title":"","details":"","questions":[],"blocking":false,"can_accept":true}]}"#)
        session.sink.yield(.conversation(target, list))
        try await until { store.conversation?.codexInteractions.count == 1 }
        store.respond("codex-async:1", .answer(["0": "A"]), summary: "")
        try await until { await session.isWaiting }
        await session.release(SessionError.unconfirmed("切断"))
        try await until { await session.reconnects == 1 }
        #expect(store.conversation?.codexInteractions.first?.phase == .checking)
        session.sink.yield(.link(.online))
        let updates: [WorldUpdate] = [.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: "waiting")]), .conversation(target, list)]
        for update in lanesFirst ? updates : updates.reversed() { session.sink.yield(update) }
        try await until { store.lanes.count == 1 && store.conversation?.codexInteractions.first?.phase == .open }
    }

    // MARK: - 応答中のまま戻らない時

    /// 応答中の会話を、指定した phase の lane で用意する。
    private func streaming(phase: String?, quiet: Duration = .milliseconds(150), stop: Duration = .milliseconds(50)) async throws -> (CockpitStore, ScriptedSession, ConversationTarget) {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: UserDefaults(suiteName: "t-\(UUID())")!, quietLimit: quiet, stopLimit: stop)
        let session = ScriptedSession()
        store.begin(world, session)
        try await until { store.target != nil && store.link == .online }
        let target = try #require(store.target)
        session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: phase)]))
        session.sink.yield(.conversation(target, ["kind": "message_chunk", "text": "途中"]))
        try await until { store.conversation?.isStreaming == true && store.lanes.count == 1 }
        return (store, session, target)
    }

    @Test(arguments: ["waiting", "stopped", "requesting", nil]) func lostTurnEndIsSettledByTheLaneState(phase: String?) async throws {
        let (store, session, _) = try await streaming(phase: "working")
        try await Task.sleep(for: .milliseconds(300))
        #expect(store.conversation?.isStreaming == true, "動いている間は、静かでも閉じない")
        session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: phase)]))
        try await until { store.conversation?.isStreaming == false }
        store.draft = "次"
        #expect(store.canSend)
    }

    /// 一覧は変わった時しか届かない。最後の一覧の後に静かになっても戻れる。
    @Test func settlesWithoutAnotherSnapshot() async throws {
        let (store, _, _) = try await streaming(phase: "waiting")
        try await until { store.conversation?.isStreaming == false }
    }

    /// 会話を開く前に届いた一覧の phase も覚えておく。
    @Test func phaseSeenBeforeOpeningCounts() async throws {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: UserDefaults(suiteName: "t-\(UUID())")!, quietLimit: .milliseconds(100))
        let session = ScriptedSession()
        store.begin(world, session)
        try await until { store.target != nil && store.link == .online }
        let target = try #require(store.target)
        session.sink.yield(.conversation(target, ["kind": "message_chunk", "text": "途中"]))
        session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: nil)]))
        try await until { store.conversation?.isStreaming == true }
        try await until { store.conversation?.isStreaming == false }
    }

    /// daemon は、最初の出力が出るまで phase を working にしない。黙って考えている turn を、終わったことにしない。
    @Test(arguments: [#"{"kind":"codex_history","events":[{"kind":"user_message","text":"u"},{"kind":"message_chunk","text":"前の答え"}],"in_flight":true}"#, #"{"kind":"replay_end","in_flight":true}"#])
    func silentTurnIsSettledOnlyAfterItsOwnOutput(start: String) async throws {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: UserDefaults(suiteName: "t-\(UUID())")!, quietLimit: .milliseconds(100), stopLimit: .milliseconds(50))
        let session = ScriptedSession()
        store.begin(world, session)
        try await until { store.target != nil && store.link == .online }
        let target = try #require(store.target)
        func phase(_ phase: String) { session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: phase)])) }
        // 前の turn の出力も、一覧に残った前の working も、この turn が動いた証拠にしない。
        phase("working")
        session.sink.yield(.conversation(target, ["kind": "message_chunk", "text": "前の答え"]))
        session.sink.yield(.conversation(target, ["kind": "turn_completed"]))
        session.sink.yield(.conversation(target, json(start)))
        phase("waiting")
        try await until { store.conversation?.isStreaming == true && store.lanes.first?.sessions.first?.phase == "waiting" }
        try await Task.sleep(for: .milliseconds(300))
        #expect(store.conversation?.isStreaming == true)

        session.sink.yield(.conversation(target, ["kind": "thought_chunk", "text": "考えた"]))
        try await until { store.conversation?.isStreaming == false }

        session.sink.yield(.conversation(target, json(start)))
        try await until { store.conversation?.isStreaming == true }
        store.interrupt()
        try await until { store.conversation?.isStreaming == false }
    }

    /// 切れている間は、前の接続で見た一覧で決めない。
    @Test func staleListIsNotUsedWhileDisconnected() async throws {
        let (store, session, _) = try await streaming(phase: "waiting", quiet: .milliseconds(400))
        session.sink.yield(.link(.retrying("切断")))
        try await until { store.link != .online }
        try await Task.sleep(for: .milliseconds(700))
        #expect(store.conversation?.isStreaming == true)
        session.sink.yield(.link(.online))
        session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: "waiting")]))
        try await until { store.conversation?.isStreaming == false }
    }

    /// 始まったばかりの応答では、手元の phase がまだ古い。
    @Test func chunksKeepTheTurnOpenUnderAStalePhase() async throws {
        let (store, session, target) = try await streaming(phase: "waiting", quiet: .milliseconds(600))
        for _ in 0..<15 {
            session.sink.yield(.conversation(target, ["kind": "message_chunk", "text": "."]))
            session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: "waiting")]))
            try await Task.sleep(for: .milliseconds(60))
            #expect(store.conversation?.isStreaming == true)
        }
    }

    @Test func messageBeingSentIsNotSettled() async throws {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: UserDefaults(suiteName: "t-\(UUID())")!, quietLimit: .milliseconds(50))
        let session = ScriptedSession()
        store.begin(world, session)
        try await until { store.target != nil && store.link == .online }
        let target = try #require(store.target)
        store.draft = "送る"
        store.send()
        try await until { await session.isWaiting }
        session.sink.yield(.conversation(target, ["kind": "message_chunk", "text": "a"]))
        try await until { store.conversation?.isStreaming == true }
        try await Task.sleep(for: .milliseconds(200))
        #expect(store.conversation?.isStreaming == true)
        await session.release()
        try await until { store.conversation?.isStreaming == false }
    }

    /// phase や lane が一覧に無いことを、終わった根拠にしない。
    @Test func unknownStateIsNotTakenAsTheEnd() async throws {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: UserDefaults(suiteName: "t-\(UUID())")!, quietLimit: .milliseconds(50))
        let session = ScriptedSession()
        store.begin(world, session)
        try await until { store.target != nil && store.link == .online }
        let first = try #require(store.target)
        let other = LaneInfo(json: json(#"{"address":{"key":"r/lane/old","name":"old","repo":"r"},"sessions":{"focused":1,"root":1,"sessions":[{"key":1,"agent":"claude","mode":"gui","chat_capable":true}]}}"#), repoPath: "/r")!
        session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: "working"), other]))
        try await until { store.lanes.count == 2 && store.lanes.contains { $0.name == "old" } }
        store.select(lane: other)
        let old = try #require(store.target)
        for target in [first, old] { session.sink.yield(.conversation(target, ["kind": "message_chunk", "text": "a"])) }
        try await until { store.conversation(for: old)?.isStreaming == true }
        session.sink.yield(.lanes(repoPath: "/r", [other]))
        try await Task.sleep(for: .milliseconds(200))
        #expect(store.conversation(for: old)?.isStreaming == true, "phase を知らない daemon")
        #expect(store.conversation(for: first)?.isStreaming == true, "一覧に無い lane")
    }

    @Test(arguments: [false, true]) func stoppingAnIdleEngineAlwaysGivesTheInputBack(fails: Bool) async throws {
        // phase を一度も知らせない daemon では、自動では閉じない。本人が止めた時だけ閉じる。
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: UserDefaults(suiteName: "t-\(UUID())")!, quietLimit: .seconds(60), stopLimit: .milliseconds(50))
        let session = ScriptedSession()
        if fails { await session.failInterrupts(SessionError.refused("動いていません")) }
        store.begin(world, session)
        try await until { store.target != nil && store.link == .online }
        let target = try #require(store.target)
        session.sink.yield(.conversation(target, ["kind": "message_chunk", "text": "a"]))
        try await until { store.conversation?.isStreaming == true }
        store.interrupt()
        try await until { store.conversation?.isStreaming == false }
    }

    @Test func stoppingAWorkingEngineWaitsForItsState() async throws {
        let (store, session, _) = try await streaming(phase: "working", quiet: .seconds(60))
        store.interrupt()
        try await Task.sleep(for: .milliseconds(200))
        #expect(store.conversation?.isStreaming == true)
        session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: "waiting")]))
        try await until { store.conversation?.isStreaming == false }
    }

    @Test func aPreviousStopDoesNotShortenTheNextTurn() async throws {
        let (store, session, target) = try await streaming(phase: "waiting", quiet: .seconds(60))
        store.interrupt()
        session.sink.yield(.conversation(target, ["kind": "turn_completed"]))
        try await until { store.conversation?.isStreaming == false }
        session.sink.yield(.conversation(target, ["kind": "message_chunk", "text": "次"]))
        try await until { store.conversation?.isStreaming == true }
        try await Task.sleep(for: .milliseconds(200))
        #expect(store.conversation?.isStreaming == true)
    }

    @Test func draftsDoNotLeakIntoAnotherWorld() async throws {
        let (store, _) = try await opened()
        store.draft = "w の言葉"
        store.begin(World(id: "x", name: "x", endpoints: [], credential: .creoID), ScriptedSession())
        try await until { store.target != nil }
        #expect(store.draft.isEmpty)
    }

    @Test func creatingAChatDoesNotPullTheUserBack() async throws {
        let (store, session) = try await opened()
        store.createChat(in: ScriptedSession.lane("a"), agent: nil)
        try await until { await session.isWaiting }
        store.select(lane: ScriptedSession.lane("b"))
        await session.release()
        try await Task.sleep(for: .milliseconds(50))
        #expect(store.selectedLaneKey == "r/lane/b" && store.target?.session == 1)
    }

    @Test func createdChatOpensAndSurvivesAnOlderSnapshot() async throws {
        let (store, session) = try await opened()
        store.createChat(in: ScriptedSession.lane("a"), agent: nil)
        try await until { await session.isWaiting }
        await session.release()
        try await until { store.target?.session == 9 }
        session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a")]))
        try await Task.sleep(for: .milliseconds(50))
        #expect(store.target?.session == 9)
    }

    /// lane a に、engine の分かる session 2 と、分からない session 3 を足す。
    private func openedWithEngines() async throws -> (CockpitStore, ScriptedSession) {
        let (store, session) = try await opened()
        let lane = try #require(LaneInfo(json: json(#"{"address":{"key":"r/lane/a","name":"a","repo":"r"},"agent":"claude","sessions":{"focused":1,"root":1,"sessions":[{"key":1,"agent":"claude","mode":"gui","chat_capable":true},{"key":2,"agent":"agy","mode":"gui","chat_capable":true},{"key":3,"mode":"gui","chat_capable":true}]}}"#), repoPath: "/r"))
        session.sink.yield(.lanes(repoPath: "/r", [lane]))
        try await until { store.lanes.first?.sessions.count == 3 }
        return (store, session)
    }

    private func target(_ session: Int, lane: String = "r/lane/a") -> ConversationTarget {
        ConversationTarget(repoPath: "/r", laneKey: lane, session: session)
    }

    @Test func theNextChatUsesTheEngineOfTheShownSession() async throws {
        let (store, _) = try await openedWithEngines()
        #expect(store.agentForNextChat(after: target(2)) == "agy")
        #expect(store.agentForNextChat(after: target(3)) == nil, "agent が空")
        #expect(store.agentForNextChat(after: target(9)) == nil, "session なし")
        #expect(store.agentForNextChat(after: target(2, lane: "r/lane/none")) == nil, "lane なし")
    }

    @Test(arguments: [(2, "agy"), (3, nil)] as [(Int, String?)])
    func startingTheNextChatCreatesItInTheSameLane(shown: Int, agent: String?) async throws {
        let (store, session) = try await openedWithEngines()
        store.createNextChat(after: target(shown))
        try await until { await session.isWaiting }
        #expect(await session.createdChats == [.init(laneKey: "r/lane/a", agent: agent)])
        await session.release()
        try await until { store.target == target(9) }
    }

    @Test func startingTheNextChatWithoutTheLaneDoesNothing() async throws {
        let (store, session) = try await openedWithEngines()
        let before = store.target
        store.createNextChat(after: target(2, lane: "r/lane/none"))
        try await Task.sleep(for: .milliseconds(50))
        #expect(await session.createdChats.isEmpty)
        #expect(store.target == before && store.banner == nil)
    }

    @Test func cardAnsweredElsewhereWhileOfflineIsClosed() async throws {
        let (store, session) = try await opened()
        let target = try #require(store.target)
        func send(_ text: String) { session.sink.yield(.conversation(target, json(text))) }
        send(#"{"kind":"question","request_id":"q","questions":[]}"#)
        send(#"{"kind":"replay_start"}"#)
        send(#"{"kind":"replay_end","in_flight":false}"#)
        try await until { store.conversation?.openPrompts.count == 1 }
        session.sink.yield(.lanes(repoPath: "/r", [ScriptedSession.lane("a", phase: "working"), ScriptedSession.lane("b")]))
        try await until { store.conversation?.openPrompts.isEmpty == true }
    }
}

/// どの token で探されたかを、World の名前にして返す Hub。
private actor FakeHub {
    private var held: [CheckedContinuation<Void, Never>] = []
    private var holds = false
    var heldCount: Int { held.count }
    func hold() { holds = true }
    func releaseAll() {
        holds = false
        held.forEach { $0.resume() }
        held = []
    }
    func discover(_ token: String) async -> [World] {
        if holds { await withCheckedContinuation { held.append($0) } }
        return [World(id: token, name: token, endpoints: [], credential: .creoID)]
    }
}

@MainActor
@Suite struct AccountSwitchTests {
    private let hub = FakeHub(), id = FakeCreoID()

    /// a と b がいて、b が選ばれている。
    private func signedIn() async throws -> CockpitStore {
        let secrets = MemorySecretStore()
        let auth = CreoAuth(config: .creoID, secrets: secrets, post: { [id] in try await id.post($0) })
        for who in ["a", "b"] { try await auth.exchange(code: who, verifier: "v") }
        return CockpitStore(secrets: secrets, defaults: UserDefaults(suiteName: "t-\(UUID())")!, auth: auth,
                            discoverWorlds: { [hub] _, token in await hub.discover(token) })
    }

    @Test func switchingReplacesWorldsAndLeavesTheOldConnection() async throws {
        let store = try await signedIn()
        await store.bootstrap()
        #expect(store.activeAccountEmail == "b@example.com" && store.hubWorlds.map(\.name) == ["b-0"])
        store.begin(store.hubWorlds[0], ScriptedSession())
        await store.switchAccount("a")
        #expect(store.world == nil && store.activeAccountEmail == "a@example.com" && store.hubWorlds.map(\.name) == ["a-0"])
    }

    @Test func pairedWorldStaysConnectedAcrossASwitch() async throws {
        let store = try await signedIn()
        await store.bootstrap()
        store.begin(World(id: "p", name: "p", endpoints: [], credential: .pairing), ScriptedSession())
        await store.switchAccount("a")
        #expect(store.world?.id == "p")
    }

    /// 画面がまだ仮の id を見せている間に、使っている本人の枠へ統合されていた。
    @Test func signingOutByAStaleIDStillClosesThePreviousConnection() async throws {
        let secrets = MemorySecretStore()
        try secrets.save(JSONEncoder().encode(TokenSet(accessToken: "a-old", refreshToken: "a-r")), for: CreoAuth.legacyKey)
        let auth = CreoAuth(config: .creoID, secrets: secrets, post: { [id] in try await id.post($0) })
        let stale = try #require(await auth.accounts.activeID)
        for who in ["c", "a"] { try await auth.exchange(code: who, verifier: "v") }
        await id.setUserInfo(false)
        let store = CockpitStore(secrets: secrets, defaults: UserDefaults(suiteName: "t-\(UUID())")!, auth: auth,
                                 discoverWorlds: { [hub] _, token in await hub.discover(token) })
        await store.bootstrap()
        store.begin(store.hubWorlds[0], ScriptedSession())
        await id.setUserInfo(true)
        await auth.resolveProfiles()
        await store.signOutAccount(stale)
        #expect(store.world == nil && store.activeAccountID == "c" && store.hubWorlds.map(\.name) == ["c-0"])
    }

    /// 仮の id が本人の id に替わるだけなら、つないだまま続ける。
    @Test func promotionKeepsTheConnection() async throws {
        let secrets = MemorySecretStore()
        try secrets.save(JSONEncoder().encode(TokenSet(accessToken: "a-old", refreshToken: "a-r")), for: CreoAuth.legacyKey)
        await id.setUserInfo(false)
        let store = CockpitStore(secrets: secrets, defaults: UserDefaults(suiteName: "t-\(UUID())")!,
                                 auth: CreoAuth(config: .creoID, secrets: secrets, post: { [id] in try await id.post($0) }),
                                 discoverWorlds: { [hub] _, token in await hub.discover(token) })
        await store.bootstrap()
        store.begin(store.hubWorlds[0], ScriptedSession())
        await id.setUserInfo(true)
        await store.reload()
        #expect(store.activeAccountID == "a" && store.world != nil && store.hubWorlds.count == 1)
    }

    /// 使っている枠が誰か分からない間に、別の枠をサインアウトすると、使っている枠も一緒に消える。
    @Test func losingTheActiveAccountClosesItsConnection() async throws {
        let secrets = MemorySecretStore()
        try secrets.save(JSONEncoder().encode(TokenSet(accessToken: "a-old", refreshToken: "a-r")), for: CreoAuth.legacyKey)
        let auth = CreoAuth(config: .creoID, secrets: secrets, post: { [id] in try await id.post($0) })
        let old = try #require(await auth.accounts.activeID)
        try await auth.exchange(code: "a", verifier: "v")
        try await auth.switchAccount(id: old)
        await id.setUserInfo(false)
        let store = CockpitStore(secrets: secrets, defaults: UserDefaults(suiteName: "t-\(UUID())")!, auth: auth,
                                 discoverWorlds: { [hub] _, token in await hub.discover(token) })
        await store.bootstrap()
        store.begin(store.hubWorlds[0], ScriptedSession())
        await store.signOutAccount("a")
        #expect(!store.isSignedIn && store.world == nil && store.hubWorlds.isEmpty)
    }

    /// 前の人の探索が終わるのを待たずに探し、遅れて戻った結果は捨てる。
    @Test func slowDiscoveryOfThePreviousAccountIsDropped() async throws {
        let store = try await signedIn()
        await hub.hold()
        let first = Task { await store.bootstrap() }
        while await hub.heldCount < 1 { await Task.yield() }
        let second = Task { await store.switchAccount("a") }
        while await hub.heldCount < 2 { await Task.yield() }
        #expect(store.isDiscovering && store.hubWorlds.isEmpty)
        await hub.releaseAll()
        await first.value
        await second.value
        #expect(store.hubWorlds.map(\.name) == ["a-0"] && !store.isDiscovering)
    }

    @Test func signingOutTheActiveAccountLooksForTheNextOnesWorlds() async throws {
        let store = try await signedIn()
        await store.bootstrap()
        await store.signOutAccount("b")
        #expect(store.activeAccountID == "a" && store.hubWorlds.map(\.name) == ["a-0"])
    }

    @Test func signingOutAnIdleAccountKeepsTheConnection() async throws {
        let store = try await signedIn()
        await store.bootstrap()
        store.begin(store.hubWorlds[0], ScriptedSession())
        await store.signOutAccount("a")
        #expect(store.world != nil && store.savedAccounts.map(\.id) == ["b"], "使っていない人を消しても、接続は切らない")
        await store.signOutAccount("b")
        #expect(store.world == nil && !store.isSignedIn && store.hubWorlds.isEmpty && store.savedAccounts.isEmpty)
    }
}

@Suite struct ReauthenticationTests {
    private actor Log { var calls: [String] = []; func add(_ s: String) -> Int { calls.append(s); return calls.count } }

    @Test func retriesOnceAfterAuthenticating() async throws {
        let log = Log()
        let out = try await retryingAfterAuthentication {
            if await log.add("request") == 1 { throw SessionError.refused("unauthenticated") }
            return "ok"
        } authenticate: { _ = await log.add("auth") }
        #expect(out == "ok")
        #expect(await log.calls == ["request", "auth", "request"])
    }

    @Test(arguments: [SessionError.unconfirmed("x"), .refused("Lane not found")]) func neverResendsOtherFailures(error: SessionError) async {
        let log = Log()
        await #expect(throws: error) {
            try await retryingAfterAuthentication { () async throws -> Int in
                _ = await log.add("request")
                throw error
            } authenticate: { _ = await log.add("auth") }
        }
        #expect(await log.calls == ["request"])
    }
}
