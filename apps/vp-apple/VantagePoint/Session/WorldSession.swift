import Foundation

enum LinkState: Sendable, Equatable {
    case connecting
    case online
    /// 自動で繋ぎ直している。
    case retrying(String)
    /// 人の操作が要るので止まった。
    case stopped(String)
    /// 初めて見る証明書。承認されるまで credential は送らない。
    case needsTrust(CertFingerprint, HostPort)
}

enum WorldUpdate: Sendable {
    case link(LinkState)
    case repos([RepoInfo])
    /// 全 repo の一覧。接続のたびに 1 回届く。
    case allLanes([LaneInfo])
    case lanes(repoPath: String, [LaneInfo])
    case chatAgents([String])
    case conversation(ConversationTarget, JSONValue)
    /// 開こうとした session が Chat でなかった。
    case notChat(ConversationTarget)
}

/// 1 つの World との会話。本物の daemon と Demo が同じ形で応える。
protocol WorldSession: Sendable {
    /// 読み手は 1 つ。
    var updates: AsyncStream<WorldUpdate> { get }
    func start() async
    func stop() async
    /// 前面に戻った時。生きていなければすぐ繋ぎ直す。
    func resume() async
    func open(_ target: ConversationTarget?) async
    func submit(_ target: ConversationTarget, prompt: String, clientID: String) async throws
    func respond(_ target: ConversationTarget, _ reply: PromptReply) async throws
    func setPermissionMode(_ target: ConversationTarget, mode: String) async throws
    func interrupt(_ target: ConversationTarget) async throws
    func createChat(repoPath: String, laneKey: String, agent: String?) async throws -> Int
    func startRepo(name: String) async throws
    func board(repoPath: String, laneName: String) async throws -> [BoardItem]
}

enum SessionError: Error, LocalizedError, Equatable {
    /// 相手が断った。届いていないと言い切れる。
    case refused(String)
    /// 届いたかどうか分からない。
    case unconfirmed(String)
    case notConnected

    var errorDescription: String? {
        switch self {
        case .refused(let why): why
        case .unconfirmed(let why): "結果を確認できませんでした。会話の様子を見てから、もう一度お試しください（\(why)）"
        case .notConnected: "World につながっていません。"
        }
    }
}
