import Foundation

/// 会話の宛先。session は常に明示する（省略すると daemon は Mac 側の注視に合わせ、別の会話へ送りうる）。
struct ConversationTarget: Sendable, Hashable {
    var repoPath: String
    var laneKey: String
    var session: Int
}

enum PromptDecision: Sendable, Equatable {
    case answer([String: String])
    case allow
    case deny
    case cancelQuestion
}

struct PromptReply: Sendable, Equatable {
    var requestID: String
    var decision: PromptDecision
}

/// vp-app が送る JSON の写し。正本は crates/vp-app/src/lane/conversation.rs と app/on_conversation.rs。
enum ConversationWire {
    enum Channel: Sendable, Equatable { case gui, repoProxy }

    struct Call: Sendable, Equatable {
        var channel: Channel
        var method: String
        var payload: JSONValue
    }

    static func subscribe(_ t: ConversationTarget) -> JSONValue {
        ["repo_path": .string(t.repoPath), "pattern": .string("repo/conversation/data/\(topicKey(t))/event")]
    }

    /// 会話を見ている印。daemon はこの購読がある lane の engine を寝かせない。event は流れてこない。
    static func subscribeView(_ t: ConversationTarget) -> JSONValue {
        ["repo_path": .string(t.repoPath), "pattern": .string("repo/conversation/view/\(topicKey(t))/active")]
    }

    static func demandStart(_ t: ConversationTarget) -> JSONValue { address(t) }
    static func interrupt(_ t: ConversationTarget) -> JSONValue { address(t) }

    static func submit(_ t: ConversationTarget, prompt: String, clientID: String) -> JSONValue {
        [
            "lane": .string(t.laneKey), "prompt": .string(prompt), "session": .int(Int64(t.session)),
            "images": [], "client_user_message_id": .string(clientID),
        ]
    }

    static func setPermissionMode(_ t: ConversationTarget, mode: String) -> JSONValue {
        ["lane": .string(t.laneKey), "mode": .string(mode), "session": .int(Int64(t.session))]
    }

    /// codex の要求だけは購読 channel でなく repo-proxy へ、無い項目も null で送る（vp-app と同じ）。
    static func respond(_ t: ConversationTarget, _ reply: PromptReply) -> Call {
        let isCodex = isCodexRequest(reply.requestID)
        var fields: [String: JSONValue] = [
            "lane": .string(t.laneKey), "request_id": .string(reply.requestID), "session": .int(Int64(t.session)),
        ]
        if isCodex { for key in ["answers", "behavior", "message"] { fields[key] = .null } }
        switch reply.decision {
        case .answer(let answers):
            fields["answers"] = .object(answers.mapValues(JSONValue.string))
            if isCodex { fields["behavior"] = "allow" }
        case .allow:
            fields["behavior"] = "allow"
        case .deny:
            fields["behavior"] = "deny"
        case .cancelQuestion:
            fields["behavior"] = "deny"
            if !isCodex { fields["message"] = "ユーザーが質問をキャンセルしました（回答なしで進めてください）" }
        }
        return Call(channel: isCodex ? .repoProxy : .gui, method: "conversation_respond", payload: .object(fields))
    }

    static func isCodexRequest(_ id: String) -> Bool { id.hasPrefix("codex:") || id.hasPrefix("codex-async:") }

    static func readBoard(laneName: String) -> JSONValue { ["scope": "lane", "lane": .string(laneName)] }

    /// focus は false。手元で会話を増やしても、Mac 側で見ている会話は動かさない。
    static func createSession(laneKey: String, agent: String?) -> JSONValue {
        var fields: [String: JSONValue] = ["lane": .string(laneKey), "focus": false]
        if let agent { fields["agent"] = .string(agent) }
        return .object(fields)
    }

    private static func topicKey(_ t: ConversationTarget) -> String {
        t.laneKey.replacingOccurrences(of: "/", with: "~")
    }

    private static func address(_ t: ConversationTarget) -> JSONValue {
        ["lane": .string(t.laneKey), "session": .int(Int64(t.session))]
    }
}

enum DaemonReply {
    /// 旧 daemon は失敗を成功 frame の `{"error": …}` で返す。
    static func error(in reply: JSONValue) -> String? {
        guard let error = reply["error"], error != .null else { return nil }
        return error.displayText
    }
}

/// 1 つの質問への書きかけの回答。
struct AnswerDraft: Sendable, Equatable {
    var selected: [String] = []
    var other = ""
    var usesOther = false

    /// 複数選択は ", " で連結する（vp-app の resolve_answer と同じ）。
    func resolved(multiSelect: Bool) -> String {
        var kept = selected
        let text = other.trimmingCharacters(in: .whitespacesAndNewlines)
        if usesOther, !text.isEmpty { kept.append(text) }
        return multiSelect ? kept.joined(separator: ", ") : kept.first ?? ""
    }

    mutating func toggle(_ label: String, multiSelect: Bool) {
        if multiSelect {
            if let i = selected.firstIndex(of: label) { selected.remove(at: i) } else { selected.append(label) }
        } else {
            selected = [label]
            usesOther = false
        }
    }

    mutating func toggleOther(multiSelect: Bool) {
        usesOther.toggle()
        if usesOther, !multiSelect { selected = [] }
    }
}
