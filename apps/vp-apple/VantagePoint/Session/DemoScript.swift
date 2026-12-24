import Foundation

/// Demo World の台本。
enum DemoScript {
    struct Lane {
        var repo: String
        var name: String
        var agent: String
        var title: String
        var needsYou = false
        var working = false
        private(set) var extraAgents: [String] = []

        init(_ repo: String, _ name: String, _ agent: String, _ title: String, needsYou: Bool = false, working: Bool = false) {
            (self.repo, self.name, self.agent, self.title, self.needsYou, self.working) = (repo, name, agent, title, needsYou, working)
        }

        var key: String { "\(repo)/lane/\(name)" }
        var repoPath: String { "/demo/\(repo)" }

        mutating func addSession(agent: String) -> Int {
            extraAgents.append(agent)
            return extraAgents.count + 1
        }

        /// 本物の lanes snapshot と同じ形を通して作る。
        var info: LaneInfo {
            var first: [String: JSONValue] = ["key": 1, "agent": .string(agent), "mode": "gui", "chat_capable": true, "title": .string(title)]
            if needsYou || working { first["progress"] = ["phase": needsYou ? "requesting" : "working"] }
            let extra = extraAgents.enumerated().map { i, agent -> JSONValue in
                ["key": .int(Int64(i + 2)), "agent": .string(agent), "mode": "gui", "chat_capable": true, "title": "新しい Chat"]
            }
            return LaneInfo(json: [
                "address": ["key": .string(key), "name": .string(name), "repo": .string(repo)], "agent": .string(agent),
                "state": "running", "branch": .string(name == "lead" ? "nightly" : "wip/\(name)"),
                "sessions": ["focused": 1, "root": 1, "sessions": .array([.object(first)] + extra)],
            ], repoPath: repoPath)!
        }
    }

    static let lanes: [Lane] = [
        Lane("vantage-point", "lead", "claude", "ソファーから壁打ち"),
        Lane("vantage-point", "couch-cockpit", "claude", "iPhone の操作画面", needsYou: true),
        Lane("vantage-point", "remote-auth", "codex", "外からの接続", working: true),
        Lane("trail-notes", "lead", "claude", "山行メモの整理"),
        Lane("trail-notes", "offline-map", "codex", "オフライン地図", needsYou: true),
        Lane("synth-lab", "lead", "claude", "音作りの相談"),
        Lane("synth-lab", "midi-clock", "codex", "同期のずれ"),
        Lane("base-camp", "lead", "bokka", "歩荷くん"),
    ]

    static let repos: [RepoInfo] = [
        RepoInfo(name: "vantage-point", path: "/demo/vantage-point", status: "running"),
        RepoInfo(name: "trail-notes", path: "/demo/trail-notes", status: "running"),
        RepoInfo(name: "synth-lab", path: "/demo/synth-lab", status: "running"),
        RepoInfo(name: "base-camp", path: "/demo/base-camp", status: "running"),
        RepoInfo(name: "old-ideas", path: "/demo/old-ideas", status: "stopped"),
    ]

    static func history(laneKey: String) -> [JSONValue] {
        switch laneKey {
        case "vantage-point/lane/lead":
            [
                user("ソファーからでも、アイデアの相談ができるようにしたい"),
                ["kind": "thought_chunk", "text": "手が片方ふさがっている前提で考える。打つより、選ぶ・話す・眺めるを主役にしたい。"],
                tool("t1", "Read", ["file_path": "docs/spec/01-core-concept.md"]), toolResult("t1", "# コアコンセプト"),
                say("いいですね。スマートフォンでは **考えを進める 3 つの動作** に絞るのがよさそうです。\n\n1. 思いつきを話す\n2. 出てきた選択肢から選ぶ\n3. できた設計図を眺める\n\n細かな編集は Mac に任せます。右上の **Board** に最初の設計図を貼りました。"),
                done(38_000),
            ]
        case "vantage-point/lane/couch-cockpit":
            [
                user("操作画面を実装して"),
                plan([("画面の骨組み", "completed"), ("会話の流れ", "completed"), ("質問カード", "in_progress"), ("実機で確認", "pending")]),
                tool("t1", "Bash", ["command": "xcodebuild test"]), toolResult("t1", "Test run passed"),
                say("骨組みと会話の流れまでできました。次に進むため、確認したいことがあります。"), done(92_000),
            ]
        case "trail-notes/lane/offline-map":
            [
                user("古い地図のキャッシュを片付けて"),
                say("30 日以上使っていないタイルが 1.2 GB ありました。削除の許可をください。"), done(54_000),
            ]
        case "base-camp/lane/lead":
            [say("歩荷くんです。この Mac の中だけで動いています。運ぶものがあれば、いつでもどうぞ。"), done(3_000)]
        default:
            [user("いまの状況を教えて"), say("前回の作業は区切りがついています。次に進めたいことを、ひとこと書いてください。"), done(21_000)]
        }
    }

    /// 履歴の後ろで待っている要求。
    static let pending: [String: [JSONValue]] = [
        "vantage-point/lane/couch-cockpit": [question(id: "demo-couch-question")],
        "trail-notes/lane/offline-map": [[
            "kind": "permission_request", "request_id": "demo-map-permission", "tool_name": "Bash",
            "description": "30 日以上使っていない地図タイルを削除",
            "input": ["command": "find cache/tiles -mtime +30 -delete"],
        ]],
    ]

    static func question(id: String) -> JSONValue {
        [
            "kind": "question", "request_id": .string(id),
            "questions": [[
                "header": "進め方", "question": "どこから始めますか？", "multi_select": false,
                "options": [
                    ["label": "小さな試作 (推奨)", "description": "1 画面だけ作って触ってみる"],
                    ["label": "設計図を先に", "description": "Board に全体像を描いてから決める"],
                    ["label": "似た例を調べる", "description": "3 つほど見比べる"],
                    ["label": "いったん寝かせる", "description": "メモだけ残す"],
                ],
            ]],
        ]
    }

    static func reply(to prompt: String) -> [JSONValue] {
        let topic = prompt.split(separator: "\n").first.map { String($0.prefix(40)) } ?? ""
        return [
            ["kind": "thought_chunk", "text": "何を決めれば前に進めるかを考える。"], ["kind": "thought_chunk", "text": "選べる形にして返そう。"],
        ] + stream("「\(topic)」ですね。\n\nいちばん知りたいのは **使ってうれしいかどうか** なので、早く触れる形にするのが近道だと思います。\n\n- まず 1 つの場面に絞る\n- 触ってみて、残すものを選ぶ\n- 決まったことだけ書き残す\n\n進め方を選んでください。") + [done(44_000)]
    }

    static func followUp(_ decision: PromptDecision) -> [JSONValue] {
        let text = switch decision {
        case .answer(let answers): "**\(answers.values.sorted().joined(separator: "、"))** で進めます。最初の一歩を Board に足しておきますね。"
        case .allow: "ありがとうございます。片付けました。1.2 GB 空きました。"
        case .deny: "わかりました。何も消さずに、そのまま残しておきます。"
        case .cancelQuestion: "では決めずに進めます。気になったら、いつでも声をかけてください。"
        }
        return stream(text) + [done(47_000)]
    }

    static let board: [BoardItem] = [
        BoardItem(id: "demo-html", kind: .html, content: blueprint, title: "操作画面の設計図", createdAt: "2026-12-24T09:00:00Z"),
        BoardItem(id: "demo-md", kind: .markdown, content: """
        # 今日の決定
        片手で **30 秒以内** に 1 つ進められることを基準にする。

        ## 残すもの
        - 話す・選ぶ・眺める
        - 8 つまでの近道

        | 場面 | 主役 |
        |---|---|
        | ソファー | iPhone |
        | 机 | Mac |

        > 迷ったら、小さく作って触ってみる。
        """, title: "決定メモ", createdAt: "2026-12-24T08:30:00Z"),
        BoardItem(id: "demo-image", kind: .image, content: sampleImage, title: "色の見本", createdAt: "2026-12-24T08:00:00Z"),
    ]

    private static func user(_ text: String) -> JSONValue { ["kind": "user_message", "text": .string(text)] }
    private static func say(_ text: String) -> JSONValue { ["kind": "message_chunk", "text": .string(text)] }
    private static func done(_ tokens: Int64) -> JSONValue {
        ["kind": "turn_completed", "session_id": "demo", "context_tokens": .int(tokens), "context_window": 200_000]
    }
    private static func tool(_ id: String, _ name: String, _ input: JSONValue) -> JSONValue {
        ["kind": "tool_call", "id": .string(id), "name": .string(name), "input": input]
    }
    private static func toolResult(_ id: String, _ text: String) -> JSONValue {
        ["kind": "tool_call_update", "tool_use_id": .string(id), "content": .string(text), "is_error": false]
    }
    private static func plan(_ entries: [(String, String)]) -> JSONValue {
        ["kind": "plan", "entries": .array(entries.map { ["content": .string($0.0), "status": .string($0.1)] })]
    }
    private static func stream(_ text: String) -> [JSONValue] {
        var pieces: [JSONValue] = [], rest = text[...]
        while !rest.isEmpty {
            pieces.append(say(String(rest.prefix(4))))
            rest = rest.dropFirst(4)
        }
        return pieces
    }

    private static let blueprint = """
    <style>
    body{font-family:-apple-system,sans-serif;margin:0;padding:20px;background:var(--color-surface-bg-base);color:var(--color-text-primary)}
    h1{font-size:20px}.phone{max-width:280px;margin:auto;border:2px solid var(--color-surface-border);border-radius:32px;padding:18px;background:var(--color-surface-surface)}
    .row{display:flex;gap:6px;margin:10px 0}.chip{flex:1;text-align:center;border-radius:10px;padding:8px 0;background:var(--color-surface-bg-emphasis);font-size:12px}
    .on{background:var(--color-brand-primary);color:var(--color-surface-bg-base)}.need{background:var(--color-semantic-warning);color:var(--color-surface-bg-base)}
    .card{border-radius:14px;padding:14px;margin:10px 0;background:var(--color-surface-bg-subtle);font-size:13px;line-height:1.6}
    </style>
    <h1>片手で回す操作画面</h1>
    <div class="phone"><div class="row"><div class="chip on">#1</div><div class="chip need">#2</div><div class="chip">#3</div><div class="chip">#4</div></div>
    <div class="card">会話はここを流れます。</div><div class="card"><b>どこから始めますか？</b><br>1. 小さな試作<br>2. 設計図を先に</div>
    <div class="row"><div class="chip" style="flex:4">話すか、入力</div><div class="chip on">送信</div></div></div>
    """

    /// 320×200 の 4 色の帯。
    private static let sampleImage = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAUAAAADICAIAAAAWZq/8AAAD0UlEQVR42u3TQREAEBAAQImUkEQgPxk81DAqeMoihOftzFbYVHcPZbYbSlkrlDNyKElggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZYYIEFFlhggQUWWGCBBRZY4B8PRsu3jLLDnk0AAAAASUVORK5CYII="
}
