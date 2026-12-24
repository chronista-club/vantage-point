import Foundation

/// 1 session 分の表示状態。daemon の ConversationEvent を畳むだけで、I/O は持たない。
/// 意味は crates/vp-app/src/chat/model.rs の fold_event に合わせる。
struct ConversationState: Sendable, Equatable {
    private(set) var items: [ChatItem] = []
    private(set) var plan: [PlanEntry] = []
    private(set) var codexInteractions: [CodexInteraction] = []
    private(set) var isStreaming = false
    private(set) var isReplaying = false
    private(set) var nowLine: String?
    private(set) var submission: Submission?
    private(set) var contextTokens: Int?
    private(set) var contextWindow: Int?

    /// 表示が変わるたびに進む。
    private(set) var revision = 0
    private var nextID = 0
    /// 再生のあいだ預かる未回答のカード。daemon は再生に未回答の要求を含めない。
    private var carried: [PromptCard] = []
    /// これ以前の item には追記しない（turn をまたいで思考がつながるのを防ぐ）。
    private var closedBefore = 0

    var contextPercent: Int? {
        guard let contextTokens, let contextWindow, contextWindow > 0 else { return nil }
        return min(100, max(0, Int((Double(contextTokens) / Double(contextWindow) * 100).rounded())))
    }

    mutating func apply(_ event: JSONValue) {
        revision += 1
        switch event["kind"]?.string {
        case "replay_start":
            beginHistory()
            isStreaming = false
        case "replay_end":
            isReplaying = false
            isStreaming = event["in_flight"]?.bool ?? false
            if !isStreaming { closeTurn() }
            restoreLocalItems()
        case "codex_history":
            beginHistory()
            for inner in event["events"]?.array ?? [] { apply(inner) }
            isReplaying = false
            isStreaming = event["in_flight"]?.bool ?? false
            if !isStreaming { closeTurn() }
            restoreLocalItems()
        case "user_message":
            guard let text = event["text"]?.string else { return }
            if !isReplaying, case .user(let last)? = items.last?.kind, last.clientID != nil, last.text == text { return }
            append(.user(UserMessage(text: text)))
        case "message_chunk":
            guard let text = event["text"]?.string else { return }
            isStreaming = true
            if let last = items.last, last.id >= closedBefore, case .assistant(var m) = last.kind, !m.isSealed, m.codexItemID == nil {
                m.text += text
                items[items.count - 1].kind = .assistant(m)
            } else {
                append(.assistant(AssistantMessage(text: text)))
            }
        case "codex_message":
            applyCodexMessage(event)
        case "thought_chunk":
            guard let text = event["text"]?.string else { return }
            isStreaming = true
            if let last = items.last, last.id >= closedBefore, case .thinking(let old) = last.kind {
                items[items.count - 1].kind = .thinking(old + text)
            } else {
                append(.thinking(text))
            }
        case "tool_call":
            isStreaming = true
            append(.tool(ToolCall(callID: event["id"]?.string ?? "", name: event["name"]?.string ?? "tool", input: event["input"] ?? .null)))
        case "tool_call_update":
            guard let id = event["tool_use_id"]?.string, !id.isEmpty else { return }
            updateLast { kind in
                guard case .tool(var tool) = kind, tool.callID == id else { return nil }
                tool.status = event["is_error"]?.bool == true ? .failed : .done
                tool.result = event["content"]?.displayText
                return .tool(tool)
            }
        case "plan":
            plan = (event["entries"]?.array ?? []).compactMap { entry in
                entry["content"]?.string.map { PlanEntry(content: $0, status: entry["status"]?.string ?? "pending") }
            }
        case "now_line":
            nowLine = event["text"]?.string.flatMap { $0.isEmpty ? nil : $0 }
        case "turn_completed":
            isStreaming = false
            nowLine = nil
            contextTokens = event["context_tokens"]?.int ?? contextTokens
            contextWindow = event["context_window"]?.int ?? contextWindow
            closeTurn()
            // turn が終わったなら、待っている要求はもう無い（Mac で答えたなど）。送信中のものは結果を待つ。
            for i in items.indices {
                if case .prompt(var card) = items[i].kind, card.phase == .open || card.phase == .checking {
                    card.phase = .expired
                    items[i].kind = .prompt(card)
                }
            }
        case "error":
            isStreaming = false
            isReplaying = false
            nowLine = nil
            closeTurn()
            append(.error(event["message"]?.string ?? "不明なエラー"))
        case "engine_exited":
            isStreaming = false
            isReplaying = false
            nowLine = nil
            closeTurn()
            expirePrompts(nil)
        case "question":
            guard let id = event["request_id"]?.string else { return }
            isStreaming = false
            receive(PromptCard(requestID: id, questions: Question.list(event["questions"])))
        case "permission_request":
            guard let id = event["request_id"]?.string else { return }
            isStreaming = false
            receive(PromptCard(requestID: id, permission: PermissionPrompt(
                toolName: event["tool_name"]?.string ?? "tool", displayName: event["display_name"]?.string,
                description: event["description"]?.string, input: event["input"] ?? .null)))
        case "permission_cancelled":
            if let id = event["request_id"]?.string { expirePrompts(id) }
        case "codex_interactions", "codex_requests":
            let old = Dictionary(codexInteractions.map { ($0.requestID, $0) }, uniquingKeysWith: { $1 })
            codexInteractions = (event["requests"]?.array ?? []).compactMap(CodexInteraction.init(json:)).map {
                var r = $0
                r.error = old[r.requestID]?.error
                switch old[r.requestID]?.phase {
                // 受け付けられなくなった非同期質問は、送信中のまま残さない。
                case .sending where !(r.kind == "async_question" && !r.canAccept): r.phase = .sending
                case .checking: r.phase = .checking
                default: break
                }
                return r
            }
        case "codex_interaction_result", "codex_response":
            if let id = event["request_id"]?.string, let error = event["error"]?.string { failResponse(id, error: error) }
        case "notice":
            guard let text = event["message"]?.string else { return }
            if !items.contains(where: { $0.kind == .notice(text) }) { append(.notice(text)) }
        default:
            break
        }
    }

    /// 回答できるカード。
    var openPrompts: [PromptCard] {
        items.compactMap { if case .prompt(let card) = $0.kind, card.phase == .open { card } else { nil } }
    }

    // MARK: - 送信

    /// 前の送信の結果が出るまで次は受けない。
    mutating func beginSubmission(id: String, text: String) -> Bool {
        guard submission == nil else { return false }
        revision += 1
        submission = Submission(id: id, text: text)
        append(.user(UserMessage(text: text, clientID: id)))
        return true
    }

    mutating func finishSubmission(id: String, error: String?) {
        guard submission?.id == id, submission?.error == nil else { return }
        guard let error else {
            submission = nil
            return
        }
        submission?.error = error
        items.removeAll { if case .user(let m) = $0.kind { m.clientID == id } else { false } }
    }

    mutating func takeFailedSubmission() -> Submission? {
        guard submission?.error != nil else { return nil }
        defer { submission = nil }
        return submission
    }

    // MARK: - 回答

    /// 二度押しは false。
    mutating func beginResponse(_ requestID: String, summary: String) -> Bool {
        if let i = codexInteractions.firstIndex(where: { $0.requestID == requestID }) {
            guard codexInteractions[i].phase == .open else { return false }
            codexInteractions[i].phase = .sending
            codexInteractions[i].error = nil
            return true
        }
        return updatePrompt(requestID) { card in
            guard card.phase == .open else { return false }
            card.phase = .sending
            card.summary = summary
            card.error = nil
            return true
        }
    }

    mutating func finishResponse(_ requestID: String) {
        // codex は解決すると次の snapshot から消えるので、ここでは何もしない。
        _ = updatePrompt(requestID) { card in
            // daemon は回答を受け付けると全員へ取り消しを流す。それが返答より先に届くと、もう閉じている。
            guard card.phase == .sending || (card.phase == .expired && card.summary != nil) else { return false }
            card.phase = .answered
            return true
        }
    }

    private static let notDelivered = "回答は届いていませんでした。もう一度お試しください。"

    /// 送ったが、届いたか分からない。
    mutating func suspectResponse(_ requestID: String) {
        if let i = codexInteractions.firstIndex(where: { $0.requestID == requestID }) {
            if codexInteractions[i].phase == .sending { codexInteractions[i].phase = .checking }
            return
        }
        _ = updatePrompt(requestID) { card in
            guard card.phase == .sending else { return false }
            card.phase = .checking
            return true
        }
    }

    /// 送信中だった時だけ開き直す（その間に取り消された要求は復活させない）。
    mutating func failResponse(_ requestID: String, error: String) {
        if let i = codexInteractions.firstIndex(where: { $0.requestID == requestID }) {
            guard codexInteractions[i].phase == .sending else { return }
            codexInteractions[i].phase = .open
            codexInteractions[i].error = error
            return
        }
        _ = updatePrompt(requestID) { card in
            guard card.phase == .sending else { return false }
            card.phase = .open
            card.summary = nil
            card.error = error
            return true
        }
    }

    /// daemon の状態と突き合わせる。返事を待っていないなら、届いたか分からない回答は届いており、
    /// 再生をまたいで持ち越したカードはほかで答えられている。
    /// `decidesUnconfirmed` は、回答を送った接続より後の接続で得た状態の時だけ真にする。
    mutating func settlePrompts(stillRequesting: Bool, decidesUnconfirmed: Bool) {
        for i in items.indices {
            guard case .prompt(var card) = items[i].kind else { continue }
            switch (card.phase, stillRequesting) {
            case (.checking, true) where decidesUnconfirmed:
                card.phase = .open
                card.summary = nil
                card.error = Self.notDelivered
            case (.checking, false) where decidesUnconfirmed: card.phase = .answered
            case (.open, false) where card.isCarried: card.phase = .expired
            default: continue
            }
            items[i].kind = .prompt(card)
        }
    }

    /// 繋ぎ直した後の codex の一覧に、まだ載っている要求には回答が届いていない（届いていれば一覧から消える）。
    /// 非同期質問は lane の状態に現れないので、codex は一覧だけで決める。
    mutating func reopenUndeliveredCodexAnswers() {
        for i in codexInteractions.indices where codexInteractions[i].phase == .checking {
            codexInteractions[i].phase = .open
            codexInteractions[i].error = Self.notDelivered
        }
    }

    // MARK: - 内部

    /// 同じ要求が届き直しても、カードは 1 枚のまま。回答の途中なら触らない。
    private mutating func receive(_ card: PromptCard) {
        carried.removeAll { $0.requestID == card.requestID && $0.phase == .open }
        for i in items.indices {
            guard case .prompt(let old) = items[i].kind, old.requestID == card.requestID else { continue }
            if old.phase == .open || old.phase == .expired { items[i].kind = .prompt(card) }
            return
        }
        append(.prompt(card))
    }

    private mutating func beginHistory() {
        for item in items {
            if case .prompt(let card) = item.kind, card.phase.isPending { carried.append(card) }
        }
        items = []
        plan = []
        isReplaying = true
        closeTurn()
    }

    /// 履歴は画面を作り直すので、履歴に無い手元のものを末尾へ戻す。
    private mutating func restoreLocalItems() {
        restoreUnsentBubble()
        let cards = carried
        carried = []
        for var card in cards where !items.contains(where: { if case .prompt(let p) = $0.kind { p.requestID == card.requestID } else { false } }) {
            card.isCarried = true
            append(.prompt(card))
        }
    }

    private mutating func applyCodexMessage(_ event: JSONValue) {
        guard let id = event["item_id"]?.string, let text = event["text"]?.string else { return }
        let isDelta = event["append"]?.bool ?? false
        isStreaming = true
        let found = updateLast { kind in
            guard case .assistant(var m) = kind, m.codexItemID == id else { return nil }
            m.text = isDelta ? m.text + text : text
            m.isSealed = !isDelta
            return .assistant(m)
        }
        if !found { append(.assistant(AssistantMessage(text: text, isSealed: !isDelta, codexItemID: id))) }
    }

    private mutating func append(_ kind: ChatItem.Kind) {
        items.append(ChatItem(id: nextID, kind: kind))
        nextID += 1
    }

    private mutating func closeTurn() {
        closedBefore = nextID
        updateLast { kind in
            guard case .assistant(var m) = kind else { return nil }
            m.isSealed = true
            return .assistant(m)
        }
    }

    private mutating func restoreUnsentBubble() {
        guard let submission, submission.error == nil else { return }
        if let last = items.last(where: { if case .user = $0.kind { true } else { false } }),
           case .user(let m) = last.kind, m.text == submission.text { return }
        append(.user(UserMessage(text: submission.text, clientID: submission.id)))
    }

    @discardableResult
    private mutating func updateLast(_ change: (ChatItem.Kind) -> ChatItem.Kind?) -> Bool {
        for i in items.indices.reversed() {
            if let next = change(items[i].kind) {
                items[i].kind = next
                return true
            }
        }
        return false
    }

    private mutating func updatePrompt(_ requestID: String, _ change: (inout PromptCard) -> Bool) -> Bool {
        for i in items.indices.reversed() {
            guard case .prompt(var card) = items[i].kind, card.requestID == requestID else { continue }
            let changed = change(&card)
            items[i].kind = .prompt(card)
            return changed
        }
        if let i = carried.firstIndex(where: { $0.requestID == requestID }) { return change(&carried[i]) }
        return false
    }

    private mutating func expirePrompts(_ requestID: String?) {
        carried.removeAll { requestID == nil || $0.requestID == requestID }
        for i in items.indices {
            guard case .prompt(var card) = items[i].kind, card.phase.isPending,
                  requestID == nil || card.requestID == requestID else { continue }
            card.phase = .expired
            items[i].kind = .prompt(card)
        }
    }
}
