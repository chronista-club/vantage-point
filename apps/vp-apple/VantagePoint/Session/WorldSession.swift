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
    /// repo の lane 一覧。daemon や repo の起動中は途中までしか入っていないので、「無い」ことを根拠に何かを決めない。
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
    /// 今の接続を捨てて繋ぎ直す。
    func reconnect() async
    func open(_ target: ConversationTarget?) async
    func submit(_ target: ConversationTarget, prompt: String, clientID: String) async throws
    /// `thenMode` は回答が届いた後に切り替える permission mode。戻り値は、その切り替えだけが失敗した理由。
    func respond(_ target: ConversationTarget, _ reply: PromptReply, thenMode: String?) async throws -> String?
    func interrupt(_ target: ConversationTarget) async throws
    func createChat(repoPath: String, laneKey: String, agent: String?) async throws -> Int
    func startRepo(name: String) async throws
    func board(repoPath: String, laneName: String) async throws -> [BoardItem]
}

/// daemon は token の期限が過ぎた接続に、新しい channel を開かせない。
/// 断られるのは要求が処理される前なので、認証し直して同じ要求を 1 回だけ送ってよい。
func retryingAfterAuthentication<T: Sendable>(
    _ request: @Sendable () async throws -> T, authenticate: @Sendable () async throws -> Void
) async throws -> T {
    do { return try await request() } catch SessionError.refused("unauthenticated") {
        try await authenticate()
        return try await request()
    }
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
