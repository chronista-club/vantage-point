import Foundation

/// 端末の中だけで動く World。本物と同じ wire の JSON を流すので、画面は本物と同じ経路で描かれる。
actor DemoWorldSession: WorldSession {
    nonisolated let updates: AsyncStream<WorldUpdate>
    private let sink: AsyncStream<WorldUpdate>.Continuation
    /// 1 片ごとの間。
    private let pace: Duration
    private var target: ConversationTarget?
    private var histories: [ConversationTarget: [JSONValue]] = [:]
    private var turns: [ConversationTarget: Task<Void, Never>] = [:]
    private var lanes = DemoScript.lanes
    private var pins = FocusSlots(entries: DemoScript.lanes.prefix(FocusSlots.count).map { PinSlot(path: $0.repoPath, address: $0.key) })
    /// 回答待ちのカード。lane を切り替えて戻っても残す。
    private var cards: [String: [JSONValue]] = DemoScript.pending
    private var nextRequest = 1

    init(pace: Duration = .milliseconds(28)) {
        self.pace = pace
        (updates, sink) = AsyncStream.makeStream()
    }

    func start() {
        sink.yield(.link(.online))
        sink.yield(.pins(pins))
        sink.yield(.repos(DemoScript.repos))
        sink.yield(.chatAgents(["claude", "codex", "bokka"]))
        for repo in DemoScript.repos { sink.yield(.lanes(repoPath: repo.path, lanes.map(\.info).filter { $0.repoPath == repo.path })) }
    }

    func stop() {
        for turn in turns.values { turn.cancel() }
        sink.finish()
    }

    func resume() {}
    func reconnect() {}

    func open(_ target: ConversationTarget?) {
        self.target = target
        guard let target else { return }
        emit(target, ["kind": "replay_start"])
        for event in history(target) { emit(target, event) }
        emit(target, ["kind": "replay_end", "in_flight": .bool(turns[target] != nil)])
        if turns[target] == nil { for card in cards[cardKey(target)] ?? [] { emit(target, card) } }
    }

    func submit(_ target: ConversationTarget, prompt: String, clientID: String) throws {
        guard turns[target] == nil else { throw SessionError.refused("前の応答がまだ続いています。") }
        cards[cardKey(target)] = nil
        record(target, ["kind": "user_message", "text": .string(prompt)])
        let id = "demo-question-\(nextRequest)"
        nextRequest += 1
        play(target, DemoScript.reply(to: prompt), then: DemoScript.question(id: id))
    }

    func respond(_ target: ConversationTarget, _ reply: PromptReply, thenMode: String?) throws -> String? {
        cards[cardKey(target)] = nil
        clearNeedsYou(target.laneKey)
        play(target, DemoScript.followUp(reply.decision), then: nil)
        return nil
    }

    func interrupt(_ target: ConversationTarget) {
        turns.removeValue(forKey: target)?.cancel()
        record(target, ["kind": "message_chunk", "text": "\n\n_停止しました_"], show: true)
        record(target, ["kind": "turn_completed", "session_id": "demo"], show: true)
    }

    func createChat(repoPath: String, laneKey: String, agent: String?) throws -> Int {
        guard let i = lanes.firstIndex(where: { $0.key == laneKey }) else { throw SessionError.refused("lane がありません") }
        let key = lanes[i].addSession(agent: agent ?? "claude")
        sink.yield(.lanes(repoPath: repoPath, lanes.map(\.info).filter { $0.repoPath == repoPath }))
        return key
    }

    func startRepo(name: String) throws { throw SessionError.refused("Demo では repo を起動できません。") }

    func setPins(_ slots: FocusSlots) -> FocusSlots {
        pins = slots
        sink.yield(.pins(pins))
        return pins
    }

    func board(repoPath: String, laneName: String) -> [BoardItem] { DemoScript.board }

    // MARK: - 内部

    private func cardKey(_ target: ConversationTarget) -> String {
        target.session == 1 ? target.laneKey : "\(target.laneKey)#\(target.session)"
    }

    private func history(_ target: ConversationTarget) -> [JSONValue] {
        histories[target] ?? (target.session == 1 ? DemoScript.history(laneKey: target.laneKey) : [])
    }

    private func record(_ target: ConversationTarget, _ event: JSONValue, show: Bool = false) {
        histories[target] = history(target) + [event]
        if show { emit(target, event) }
    }

    private func emit(_ target: ConversationTarget, _ event: JSONValue) {
        guard target == self.target else { return }
        sink.yield(.conversation(target, event))
    }

    private func play(_ target: ConversationTarget, _ events: [JSONValue], then card: JSONValue?) {
        turns[target]?.cancel()
        turns[target] = Task {
            for event in events {
                if pace > .zero { try? await Task.sleep(for: pace) }
                // 停止した後の片を流さない。
                guard !Task.isCancelled else { return }
                record(target, event, show: true)
            }
            turns[target] = nil
            if let card {
                cards[cardKey(target)] = [card]
                emit(target, card)
            }
        }
    }

    private func clearNeedsYou(_ laneKey: String) {
        guard let i = lanes.firstIndex(where: { $0.key == laneKey }), lanes[i].needsYou else { return }
        lanes[i].needsYou = false
        let path = lanes[i].repoPath
        sink.yield(.lanes(repoPath: path, lanes.map(\.info).filter { $0.repoPath == path }))
    }
}
