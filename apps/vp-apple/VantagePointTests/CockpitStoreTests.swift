import Foundation
import Testing
@testable import VantagePoint

/// 応答の時期をテストから決められる World。
private actor ScriptedSession: WorldSession {
    nonisolated let updates: AsyncStream<WorldUpdate>
    nonisolated let sink: AsyncStream<WorldUpdate>.Continuation
    private var gate: CheckedContinuation<Void, any Error>?
    private(set) var opened: [ConversationTarget?] = []

    init() { (updates, sink) = AsyncStream.makeStream() }
    func start() {
        sink.yield(.link(.online))
        sink.yield(.repos([RepoInfo(name: "r", path: "/r", status: "running")]))
        sink.yield(.lanes(repoPath: "/r", ["a", "b"].map(Self.lane)))
    }
    static func lane(_ name: String) -> LaneInfo { lane(name, phase: "requesting") }
    static func lane(_ name: String, phase: String) -> LaneInfo {
        LaneInfo(json: json(#"{"address":{"key":"r/lane/\#(name)","name":"\#(name)","repo":"r"},"sessions":{"focused":1,"root":1,"sessions":[{"key":1,"agent":"claude","mode":"gui","chat_capable":true,"progress":{"phase":"\#(phase)"}}]}}"#), repoPath: "/r")!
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
    func interrupt(_ target: ConversationTarget) {}
    func createChat(repoPath: String, laneKey: String, agent: String?) async throws -> Int { try await wait(); return 9 }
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

    private func opened() async throws -> (CockpitStore, ScriptedSession) {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: UserDefaults(suiteName: "t-\(UUID())")!), session = ScriptedSession()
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
