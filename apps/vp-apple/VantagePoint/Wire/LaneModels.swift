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
    }
}

struct LaneInfo: Sendable, Equatable, Identifiable {
    /// daemon が発行した address。client では組み立てない。
    var key: String
    var name: String
    var repo: String
    var repoPath: String
    var agent: String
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

/// `#1–#8` の 1 枠に置いた lane。
struct PinSlot: Sendable, Equatable, Codable {
    var path: String
    /// `LaneInfo.key` と同じ、daemon が発行した address。
    var address: String
}

/// `#1–#8` の並び。正本は Mac の `midi-pins.json` で、`pins/get` / `pins/set` で読み書きする。
struct FocusSlots: Sendable, Equatable {
    static let count = 8
    static let defaultColors = ["#44c2b5", "#639af5", "#b78aee", "#f0b45a", "#c4d655", "#ef7b72", "#6fcf7e", "#e47ac9"]
    static let defaultDimGain = 0.25

    /// 必ず 8 枠。同じ lane は 1 枠にしか居ない。
    private(set) var entries: [PinSlot?]
    /// MIDI 機材の LED の色と暗さ。端末では使わないが、`pins/set` は全体を書き換えるので、読んだまま返す。
    private(set) var colors: [String]
    var dimGain: Double

    var keys: [String?] { entries.map { $0?.address } }

    init(entries: [PinSlot?] = [], colors: [String?] = [], dimGain: Double? = nil) {
        var seen: Set<String> = []
        self.entries = (0..<Self.count).map { i in
            guard i < entries.count, let pin = entries[i], !pin.path.isEmpty, !pin.address.isEmpty,
                  seen.insert(pin.address).inserted else { return nil }
            return pin
        }
        self.colors = Self.defaultColors.enumerated().map { i, fallback in
            guard i < colors.count, let color = colors[i], Self.isHexColor(color) else { return fallback }
            return color
        }
        self.dimGain = dimGain.flatMap { (0...1).contains($0) ? $0 : nil } ?? Self.defaultDimGain
    }

    init(daemonJSON json: JSONValue) {
        self.init(
            entries: (json["slots"]?.array ?? []).map { slot in
                guard let path = slot["path"]?.string, let address = slot["address"]?.string else { return nil }
                return PinSlot(path: path, address: address)
            },
            colors: (json["colors"]?.array ?? []).map(\.string),
            dimGain: json["dimGain"]?.double)
    }

    var daemonJSON: JSONValue {
        [
            "slots": .array(entries.map { pin in pin.map { ["path": .string($0.path), "address": .string($0.address)] } ?? .null }),
            "colors": .array(colors.map(JSONValue.string)),
            "dimGain": .double(dimGain),
        ]
    }

    private static func isHexColor(_ text: String) -> Bool {
        // `isHexDigit` は全角も通すので、ASCII に限る。
        text.count == 7 && text.first == "#" && text.dropFirst().allSatisfy { $0.isASCII && $0.isHexDigit }
    }

    /// 別の枠に居る lane を置くと、行き先に居た lane と入れ替わる（vp-app の `assign_pin_slot` と同じ）。
    mutating func pin(_ slot: PinSlot, at index: Int) {
        guard entries.indices.contains(index) else { return }
        if let from = keys.firstIndex(of: slot.address), from != index { entries[from] = entries[index] }
        entries[index] = slot
    }

    mutating func move(from: Int, to: Int) {
        guard entries.indices.contains(from), entries.indices.contains(to) else { return }
        entries.swapAt(from, to)
    }

    mutating func clear(_ index: Int) {
        if entries.indices.contains(index) { entries[index] = nil }
    }
}

/// `#1–#8` の読み書きが重なった時に、読んだ並びを画面へ知らせてよいかを決める。
struct PinSync: Sendable, Equatable {
    /// 最後に知らせた並び。nil なら、次に読めたものを必ず知らせる。
    private var known: FocusSlots?
    private var isWriting = false
    /// 書き込みの始まりと終わりで進む。
    private var serial = 0

    mutating func connected() { known = nil }

    /// 読み始める時の印。
    var mark: Int { serial }

    /// 知らせる時だけ true。書き込みと重なって読んだものは、書く前の並びかもしれないので、知らせも覚えもしない。
    mutating func read(_ pins: FocusSlots, since mark: Int) -> Bool {
        guard !isWriting, mark == serial, pins != known else { return false }
        known = pins
        return true
    }

    mutating func beginWriting() {
        serial += 1
        isWriting = true
    }

    /// 失敗（nil）なら、次に読めた並びを必ず知らせて、画面を Mac に合わせる。
    mutating func endWriting(_ saved: FocusSlots?) {
        serial += 1
        isWriting = false
        known = saved
    }
}

/// 端末に控える時も daemon と同じ形にして、壊れた控えも同じ検査に通す。
extension FocusSlots: Codable {
    init(from decoder: any Decoder) throws { self.init(daemonJSON: try JSONValue(from: decoder)) }
    func encode(to encoder: any Encoder) throws { try daemonJSON.encode(to: encoder) }
}

struct BoardItem: Sendable, Equatable, Identifiable {
    enum Kind: Sendable, Equatable { case markdown, html, image, text, drawio, browser, other }
    var id: String
    var kind: Kind
    var content: String
    var title: String?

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
            return BoardItem(id: id, kind: kind, content: content, title: item["title"]?.string)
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
