import Foundation

struct PlanEntry: Sendable, Equatable {
    var content: String
    var status: String
}

struct QuestionOption: Sendable, Equatable {
    var label: String
    var description: String

    init?(json: JSONValue) {
        guard let label = json["label"]?.string else { return nil }
        self.label = label
        description = json["description"]?.string ?? ""
    }
}

struct Question: Sendable, Equatable, Identifiable {
    /// 回答の key。Claude 系は質問文、codex は質問 id。
    var answerKey: String
    var header: String
    var question: String
    var options: [QuestionOption]
    var multiSelect: Bool
    var isSecret: Bool
    var id: String { answerKey }

    init?(json: JSONValue) {
        guard let question = json["question"]?.string else { return nil }
        self.question = question
        answerKey = json["id"]?.string ?? question
        header = json["header"]?.string ?? ""
        options = (json["options"]?.array ?? []).compactMap(QuestionOption.init(json:))
        multiSelect = json["multi_select"]?.bool ?? false
        isSecret = json["is_secret"]?.bool ?? false
    }

    static func list(_ json: JSONValue?) -> [Question] { (json?.array ?? []).compactMap(Question.init(json:)) }
}

struct PermissionPrompt: Sendable, Equatable {
    var toolName: String
    var displayName: String?
    var description: String?
    var input: JSONValue
    /// 計画の承認。許可した後に permission mode を default へ戻す（vp-app と同じ）。
    var isPlan: Bool { toolName == "ExitPlanMode" }

    /// 承認の判断材料。読みやすい項目を先に出し、残りの指定（sandbox の無効化など）も隠さない。
    var details: String {
        guard case .object(var rest) = input else { return input.displayText }
        var parts: [String] = []
        // 計画の本文は Markdown で別に見せる。
        if isPlan { rest["plan"] = nil }
        if let command = rest["command"]?.string {
            parts.append(command)
            rest["command"] = nil
        }
        if !rest.isEmpty { parts.append(JSONValue.object(rest).displayText) }
        return parts.joined(separator: "\n\n")
    }
}

struct PromptCard: Sendable, Equatable {
    enum Phase: Sendable, Equatable {
        case open, sending
        /// 送ったが、届いたか分からない。daemon の状態で確かめるまで、押させない。
        case checking
        case answered, expired
        var isPending: Bool { self == .open || self == .sending || self == .checking }
    }
    var requestID: String
    var questions: [Question] = []
    var permission: PermissionPrompt?
    var phase: Phase = .open
    var summary: String?
    var error: String?
    /// 履歴の再生をまたいで持ち越した。まだ回答を待っているかは、lane の状態で確かめる。
    var isCarried = false
}

/// codex の未回答要求。毎回 snapshot で届き、一覧から消えたら解決済み。
struct CodexInteraction: Sendable, Equatable, Identifiable {
    var requestID: String
    var kind: String
    var title: String
    var details: String
    var questions: [Question]
    var canAccept: Bool
    /// 値の入力フォームを伴う要求。手元では拒否だけできる。
    var needsForm: Bool
    /// 拒否すると、turn ごと止まる。
    var cancelsTurnOnDeny: Bool
    var phase: PromptCard.Phase = .open
    var error: String?
    var id: String { requestID }
    var isPermissions: Bool { kind == "permissions" }

    init?(json: JSONValue) {
        guard let id = json["request_id"]?.string else { return nil }
        requestID = id
        kind = json["kind"]?.string ?? "approval"
        title = json["title"]?.string ?? "Codex の要求"
        details = (json["details"] ?? json["detail"])?.displayText ?? ""
        questions = Question.list(json["questions"])
        canAccept = json["can_accept"]?.bool ?? true
        cancelsTurnOnDeny = json["cancel_on_deny"]?.bool ?? false
        let elicitation = json["elicitation"]
        // MCP の承認では details が空で、何を許すのかはここにしか無い。
        if let message = elicitation?["message"]?.string {
            let text = [elicitation?["server_name"]?.string, message].compactMap(\.self).filter { !$0.isEmpty }.joined(separator: ": ")
            details = [text, details].filter { !$0.isEmpty }.joined(separator: "\n")
        }
        needsForm = !(elicitation?["fields"]?.array ?? []).isEmpty || elicitation?["url"]?.string != nil
    }
}

struct ToolCall: Sendable, Equatable {
    enum Status: Sendable, Equatable { case running, done, failed }
    var callID: String
    var name: String
    var input: JSONValue
    var status: Status = .running
    var result: String?

    /// 1 行表示。入力の中で人が見分けに使う項目を選ぶ。
    var summary: String {
        for key in ["command", "file_path", "path", "pattern", "query", "url", "description", "prompt"] {
            if let text = input[key]?.string, !text.isEmpty {
                return text.split(separator: "\n", maxSplits: 1).first.map(String.init) ?? text
            }
        }
        return ""
    }
}

struct AssistantMessage: Sendable, Equatable {
    var text: String
    var isSealed = false
    var codexItemID: String?
}

struct UserMessage: Sendable, Equatable {
    var text: String
    var clientID: String?
}

struct ChatItem: Sendable, Equatable, Identifiable {
    enum Kind: Sendable, Equatable {
        case user(UserMessage)
        case assistant(AssistantMessage)
        case thinking(String)
        case tool(ToolCall)
        case prompt(PromptCard)
        case notice(String)
        case error(String)

        /// daemon の `conversation_pump.rs`（`replay_batch`）が送る文言と一致させる。ずれると「+ 新しいセッション」が出なくなる。
        private static let truncatedHistoryNotice = "会話が長いため、古い部分と長い出力の一部を省いて表示しています"

        /// 履歴を省いて再生した、というお知らせか（vp-app の `is_truncated_history_notice` と同じ完全一致）。
        var isTruncatedHistoryNotice: Bool { self == .notice(Self.truncatedHistoryNotice) }
    }
    let id: Int
    var kind: Kind
}

struct Submission: Sendable, Equatable {
    var id: String
    var text: String
    var error: String?
}
