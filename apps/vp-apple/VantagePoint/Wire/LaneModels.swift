import Foundation

struct RepoInfo: Sendable, Equatable, Identifiable {
    var name: String
    var path: String
    var status: String
    var id: String { path }
    var isRunning: Bool { status == "running" }

    static func list(_ json: JSONValue) -> [RepoInfo] {
        (json.array ?? []).compactMap { item in
            guard let name = item["name"]?.string, let path = item["path"]?.string else { return nil }
            return RepoInfo(name: name, path: path, status: item["process_status"]?.string ?? "stopped")
        }
    }
}

struct ChatSession: Sendable, Equatable, Identifiable {
    var key: Int
    var agent: String
    var isGUI: Bool
    var chatCapable: Bool
    var title: String?
    var phase: String?
    var now: String?
    var id: Int { key }
    var isChat: Bool { isGUI && chatCapable }

    init?(json: JSONValue) {
        guard let key = json["key"]?.int, key > 0 else { return nil }
        self.key = key
        agent = json["agent"]?.string ?? ""
        isGUI = json["mode"]?.string == "gui"
        chatCapable = json["chat_capable"]?.bool ?? false
        title = json["title"]?.string
        phase = json["progress"]?["phase"]?.string
        now = json["progress"]?["now"]?.string
    }
}

struct LaneInfo: Sendable, Equatable, Identifiable {
    /// daemon が発行した address。client では組み立てない。
    var key: String
    var name: String
    var repo: String
    var repoPath: String
    var agent: String
    var branch: String?
    var state: String
    var flowState: String?
    var sessions: [ChatSession]
    var focused: Int?
    var root: Int?
    var id: String { key }

    init?(json: JSONValue, repoPath: String) {
        guard let address = json["address"], let key = address["key"]?.string, !key.isEmpty,
              let name = address["name"]?.string, let repo = address["repo"]?.string
        else { return nil }
        self.key = key
        self.name = name
        self.repo = repo
        self.repoPath = repoPath
        agent = json["agent"]?.string ?? ""
        branch = json["branch"]?.string
        state = json["state"]?.string ?? ""
        flowState = json["flow_state"]?.string
        sessions = (json["sessions"]?["sessions"]?.array ?? []).compactMap(ChatSession.init(json:))
        focused = json["sessions"]?["focused"]?.int
        root = json["sessions"]?["root"]?.int
    }

    static func list(_ json: JSONValue, repoPath: String) -> [LaneInfo] {
        (json.array ?? []).compactMap { LaneInfo(json: $0, repoPath: repoPath) }
    }

    var chatSessions: [ChatSession] { sessions.filter(\.isChat) }

    var preferredChatSession: ChatSession? {
        chatSessions.first { $0.key == focused } ?? chatSessions.first { $0.key == root } ?? chatSessions.first
    }

    /// daemon の `roto_surface::needs_you` と同じ条件。
    var needsYou: Bool { flowState == "awaiting_user" || sessions.contains { $0.phase == "requesting" } }
    var isWorking: Bool { sessions.contains { $0.phase == "working" } }
    /// 起点 lane は repo 名だけで通じる。
    var displayName: String { name == "lead" ? repo : name }
}

/// `#1–#8` の並び。Step 1 では端末内にだけ持つ。
struct FocusSlots: Sendable, Equatable {
    static let count = 8
    private(set) var keys: [String?]

    init(keys: [String?] = []) {
        self.keys = Array((keys + Array(repeating: nil, count: Self.count)).prefix(Self.count))
    }

    mutating func pin(_ key: String, at index: Int) {
        guard keys.indices.contains(index) else { return }
        for i in keys.indices where keys[i] == key { keys[i] = nil }
        keys[index] = key
    }

    mutating func move(from: Int, to: Int) {
        guard keys.indices.contains(from), keys.indices.contains(to) else { return }
        keys.swapAt(from, to)
    }

    /// 空きを候補順に埋める。`replacingMissing` は一覧が揃っている時だけ真にする（接続途中の不在で pin を捨てない）。
    mutating func fill(candidates: [String], replacingMissing: Bool) {
        if replacingMissing {
            for i in keys.indices { if let key = keys[i], !candidates.contains(key) { keys[i] = nil } }
        }
        var rest = candidates.filter { !keys.contains($0) }[...]
        for i in keys.indices where keys[i] == nil { keys[i] = rest.popFirst() }
    }
}

struct BoardItem: Sendable, Equatable, Identifiable {
    enum Kind: Sendable, Equatable { case markdown, html, image, text, drawio, browser, other }
    var id: String
    var kind: Kind
    var content: String
    var title: String?
    var createdAt: String

    var displayTitle: String { title.flatMap { $0.isEmpty ? nil : $0 } ?? "無題" }

    static func list(_ json: JSONValue) -> [BoardItem] {
        (json["items"]?.array ?? []).compactMap { item in
            guard let id = item["id"]?.string, let content = item["content"]?.string,
                  let type = item["contentType"]?.string else { return nil }
            let kind: Kind = switch type {
            case "markdown": .markdown
            case "html": .html
            case "image": .image
            case "text", "log": .text
            case "drawio": .drawio
            case "browser", "url": .browser
            default: .other
            }
            return BoardItem(id: id, kind: kind, content: content, title: item["title"]?.string,
                             createdAt: item["createdAt"]?.string ?? "")
        }
    }
}

enum ChatAgents {
    /// 新しい Chat の候補。固定表を持たず、daemon の設定（順序・非表示・能力）から作る。
    static func list(settings: JSONValue) -> [String] {
        guard let pane = settings["new_pane"] else { return [] }
        func guiEngines(_ key: String) -> Set<String> {
            Set((pane[key]?.array ?? []).filter { $0["mode"]?.string == "gui" }.compactMap { $0["engine"]?.string })
        }
        let usable = guiEngines("slots").subtracting(guiEngines("hidden"))
        return (pane["order"]?.array ?? []).compactMap(\.string).filter(usable.contains)
    }
}
