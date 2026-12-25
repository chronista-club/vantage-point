import Foundation

/// 1 session 分の表示状態。daemon の ConversationEvent を畳むだけで、I/O は持たない。
/// 意味は crates/vp-app/src/chat/model.rs の fold_event に合わせる。
struct ConversationState: Sendable, Equatable {
    /// 画面に出ている会話。
    private var shown = Transcript()
    /// 再生の間だけある。
    private var replay: Replay?
    private(set) var codexInteractions: [CodexInteraction] = []
    private(set) var submission: Submission?
    /// 表示が変わるたびに進む。再生の途中では進まず、差し替えた時に 1 回だけ進む。
    private(set) var revision = 0

    /// 履歴の再生。途中の姿を見せず、終わった時に画面と差し替える。
    private struct Replay: Sendable, Equatable {
        var page = Transcript()
        /// 再生が始まった時に回答待ちだったカード。daemon は再生に未回答の要求を含めない。
        var cards: Set<String>
        /// これ以降の id の発言は、再生の間に手元で書いたもの。
        var localFrom: Int
    }

    var items: [ChatItem] { shown.items }
    var plan: [PlanEntry] { shown.plan }
    var isStreaming: Bool { shown.isStreaming }
    var isReplaying: Bool { replay != nil }
    var nowLine: String? { shown.nowLine }
    var contextTokens: Int? { shown.contextTokens }
    var contextWindow: Int? { shown.contextWindow }

    var contextPercent: Int? {
        guard let contextTokens, let contextWindow, contextWindow > 0 else { return nil }
        return min(100, max(0, Int((Double(contextTokens) / Double(contextWindow) * 100).rounded())))
    }

    mutating func apply(_ event: JSONValue) {
        switch event["kind"]?.string {
        case "replay_start":
            beginReplay()
        case "replay_end":
            endReplay(inFlight: event["in_flight"]?.bool ?? false)
        case "codex_history":
            beginReplay()
            for inner in event["events"]?.array ?? [] { replay?.page.fold(inner, isHistory: true) }
            endReplay(inFlight: event["in_flight"]?.bool ?? false)
        case "error", "engine_exited":
            // 再生の途中で止まったら、終わりの印を待たずに今の画面で続ける。
            replay = nil
            shown.fold(event, isHistory: false)
        case "permission_cancelled":
            // 履歴には載らない、今のこと。答えられなくなったカードを押せるままにしないよう、再生の途中でも見えている方を閉じる。
            if let id = event["request_id"]?.string { shown.expirePrompts(id) }
            replay?.page.fold(event, isHistory: true)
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
        default:
            if replay == nil { shown.fold(event, isHistory: false) } else { replay?.page.fold(event, isHistory: true) }
        }
        if replay == nil { revision += 1 }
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
        shown.append(.user(UserMessage(text: text, clientID: id)))
        return true
    }

    mutating func finishSubmission(id: String, error: String?) {
        guard submission?.id == id, submission?.error == nil else { return }
        guard let error else {
            submission = nil
            return
        }
        submission?.error = error
        shown.items.removeAll { if case .user(let m) = $0.kind { m.clientID == id } else { false } }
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
        for i in shown.items.indices {
            guard case .prompt(var card) = shown.items[i].kind else { continue }
            switch (card.phase, stillRequesting) {
            case (.checking, true) where decidesUnconfirmed:
                card.phase = .open
                card.summary = nil
                card.error = Self.notDelivered
            case (.checking, false) where decidesUnconfirmed: card.phase = .answered
            case (.open, false) where card.isCarried: card.phase = .expired
            default: continue
            }
            shown.items[i].kind = .prompt(card)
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

    // MARK: - 再生

    /// 終わりの印が届かない再生を、届いた所までで終える。daemon も SDK も、溢れた event を知らせずに捨てることがある。
    mutating func finishStalledReplay() {
        guard replay != nil else { return }
        endReplay(inFlight: false)
        revision += 1
    }

    private mutating func beginReplay() {
        let waiting = shown.items.compactMap { if case .prompt(let card) = $0.kind, card.phase.isPending { card.requestID } else { nil } }
        // 前の再生が終わらないままやり直された時、その間に答えたカードは履歴に載らないので引き継ぐ。
        // その間に届いた発言は、これから届く履歴に入っている。
        var next = Replay(cards: Set(waiting).union(replay?.cards ?? []), localFrom: shown.nextID)
        // 履歴に無ければ、今の値のまま。
        next.page.nowLine = shown.nowLine
        next.page.contextTokens = shown.contextTokens
        next.page.contextWindow = shown.contextWindow
        replay = next
    }

    /// 終わりの印を取りこぼした応答を閉じる。本当に終わっているかは、呼ぶ側が daemon の状態で確かめる。
    mutating func clearStreaming() {
        guard shown.isStreaming else { return }
        shown.endTurn()
        revision += 1
    }

    /// 裏で作り直した会話に、履歴には無い手元のものを足して、画面と差し替える。
    private mutating func endReplay(inFlight: Bool) {
        var page = replay?.page ?? shown
        page.isStreaming = inFlight
        if !inFlight { page.closeTurn() }
        if let replay {
            let sent = shown.items.compactMap { item -> (id: Int, text: String)? in
                guard case .user(let message) = item.kind, let id = message.clientID,
                      item.id >= replay.localFrom || (submission?.id == id && submission?.error == nil) else { return nil }
                return (item.id, message.text)
            }
            // 発言は送った順に届くので、履歴の末尾は、手元の発言の先頭から何件かと同じ並びになる。残りがまだ履歴に無い分。
            let arrived = (0...sent.count).last { page.lastUserTexts($0) == sent.prefix($0).map(\.text) } ?? 0
            let missing = Set(sent.dropFirst(arrived).map(\.id))
            for item in shown.items {
                switch item.kind {
                case .user where missing.contains(item.id): page.append(item.kind)
                // 取り消しが返答より先に届いた回答（要約がある）は、返答で「回答済み」に変わるのを待つ。
                case .prompt(var card) where replay.cards.contains(card.requestID)
                    && (card.phase.isPending || card.phase == .answered || card.summary != nil):
                    card.isCarried = true
                    page.carry(card)
                default: break
                }
            }
        }
        shown = page
        replay = nil
    }

    private mutating func updatePrompt(_ requestID: String, _ change: (inout PromptCard) -> Bool) -> Bool {
        for i in shown.items.indices.reversed() {
            guard case .prompt(var card) = shown.items[i].kind, card.requestID == requestID else { continue }
            let changed = change(&card)
            shown.items[i].kind = .prompt(card)
            return changed
        }
        return false
    }
}

/// 会話 1 本分の中身。画面に出ているものと、裏で再生しているものが、同じ畳み方を通る。
private struct Transcript: Sendable, Equatable {
    var items: [ChatItem] = []
    var plan: [PlanEntry] = []
    var isStreaming = false
    var nowLine: String?
    var contextTokens: Int?
    var contextWindow: Int?
    /// 0 から順に振る。同じ履歴を再生すれば同じ id になり、読んでいた位置を保てる。
    private(set) var nextID = 0
    /// これ以前の item には追記しない（turn をまたいで思考がつながるのを防ぐ）。
    private var closedBefore = 0

    /// 最後の `count` 件の発言を、古い順に。
    func lastUserTexts(_ count: Int) -> [String] {
        items.reversed().lazy.compactMap { if case .user(let message) = $0.kind { message.text } else { nil } }.prefix(count).reversed()
    }

    mutating func fold(_ event: JSONValue, isHistory: Bool) {
        switch event["kind"]?.string {
        case "user_message":
            guard let text = event["text"]?.string else { return }
            if !isHistory, case .user(let last)? = items.last?.kind, last.clientID != nil, last.text == text { return }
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
            endTurn()
            contextTokens = event["context_tokens"]?.int ?? contextTokens
            contextWindow = event["context_window"]?.int ?? contextWindow
            // turn が終わったなら、待っている要求はもう無い（Mac で答えたなど）。送信中のものは結果を待つ。
            for i in items.indices {
                if case .prompt(var card) = items[i].kind, card.phase == .open || card.phase == .checking {
                    card.phase = .expired
                    items[i].kind = .prompt(card)
                }
            }
        case "error":
            endTurn()
            append(.error(event["message"]?.string ?? "不明なエラー"))
        case "engine_exited":
            endTurn()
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
        case "notice":
            guard let text = event["message"]?.string else { return }
            if !items.contains(where: { $0.kind == .notice(text) }) { append(.notice(text)) }
        default:
            break
        }
    }

    mutating func append(_ kind: ChatItem.Kind) {
        items.append(ChatItem(id: nextID, kind: kind))
        nextID += 1
    }

    mutating func closeTurn() {
        closedBefore = nextID
        updateLast { kind in
            guard case .assistant(var m) = kind else { return nil }
            m.isSealed = true
            return .assistant(m)
        }
    }

    mutating func endTurn() {
        isStreaming = false
        nowLine = nil
        closeTurn()
    }

    /// 同じ要求が届き直しても、カードは 1 枚のまま。回答の途中なら触らない。
    private mutating func receive(_ card: PromptCard) {
        guard let i = index(of: card.requestID), case .prompt(let old) = items[i].kind else { return append(.prompt(card)) }
        if old.phase == .open || old.phase == .expired { items[i].kind = .prompt(card) }
    }

    /// 再生の前からあるカードを移す。再生の間に届き直していたら、回答を始めていた時だけ手元のものを残す。
    mutating func carry(_ card: PromptCard) {
        guard let i = index(of: card.requestID) else { return append(.prompt(card)) }
        if card.phase != .open { items[i].kind = .prompt(card) }
    }

    mutating func expirePrompts(_ requestID: String?) {
        for i in items.indices {
            guard case .prompt(var card) = items[i].kind, card.phase.isPending,
                  requestID == nil || card.requestID == requestID else { continue }
            card.phase = .expired
            items[i].kind = .prompt(card)
        }
    }

    private func index(of requestID: String) -> Int? {
        items.firstIndex { if case .prompt(let card) = $0.kind { card.requestID == requestID } else { false } }
    }

    private mutating func applyCodexMessage(_ event: JSONValue) {
        guard let id = event["item_id"]?.string, let text = event["text"]?.string else { return }
        let isDelta = event["append"]?.bool ?? false
        // 完成した文だけでは応答中にしない（vp-app の codex_message は応答中にするので、ここは違う）。turn の終わりの後に届くと、応答中のまま戻らない。
        if isDelta { isStreaming = true }
        let found = updateLast { kind in
            guard case .assistant(var m) = kind, m.codexItemID == id else { return nil }
            m.text = isDelta ? m.text + text : text
            m.isSealed = !isDelta
            return .assistant(m)
        }
        if !found { append(.assistant(AssistantMessage(text: text, isSealed: !isDelta, codexItemID: id))) }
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
}
