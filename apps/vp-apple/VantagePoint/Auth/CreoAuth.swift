import Foundation

struct TokenSet: Sendable, Codable, Equatable {
    var accessToken: String
    var refreshToken: String?
    var expiresAt: Date?
}

/// Creo ID の token を 1 か所で持つ。更新は同時に 1 本だけ走らせる
/// （refresh token の rotation が有効だと、2 本目の更新が失効扱いになりうる）。
actor CreoAuth {
    enum Failure: Error, Equatable, LocalizedError {
        case signInRequired
        case temporary(String)
        case rejected(String)

        var errorDescription: String? {
            switch self {
            case .signInRequired: "Creo ID のサインインが必要です。"
            case .temporary(let why): "Creo ID に確認できませんでした。少し待って再試行してください（\(why)）"
            case .rejected(let why): "サインインできませんでした（\(why)）"
            }
        }
    }

    typealias Post = @Sendable (URLRequest) async throws -> (Data, Int)
    static let secretKey = "creo-id.tokens"
    private static let expirySkew: TimeInterval = 60

    private let config: OIDCConfig
    private let secrets: any SecretStore
    private let post: Post
    private var tokens: TokenSet?
    private var refreshing: Task<TokenSet, any Error>?
    /// サインアウト・再サインインで進める。古い更新の結果を書き戻さないため。
    private var generation = 0

    init(config: OIDCConfig, secrets: any SecretStore, post: @escaping Post = CreoAuth.urlSessionPost) {
        self.config = config
        self.secrets = secrets
        self.post = post
        tokens = (try? secrets.load(Self.secretKey)).flatMap { $0 }.flatMap { try? JSONDecoder().decode(TokenSet.self, from: $0) }
    }

    var isSignedIn: Bool { tokens != nil }

    func accessToken() async throws -> String {
        guard let current = tokens else { throw Failure.signInRequired }
        if let expiresAt = current.expiresAt, expiresAt.timeIntervalSinceNow < Self.expirySkew {
            return try await refresh(current).accessToken
        }
        return current.accessToken
    }

    func exchange(code: String, verifier: String) async throws {
        generation += 1
        refreshing?.cancel()
        refreshing = nil
        let mine = generation
        let (data, status) = try await send([
            "grant_type": "authorization_code", "client_id": config.clientID, "code": code,
            "redirect_uri": config.redirectURI, "code_verifier": verifier,
        ])
        guard status == 200 else { throw Failure.rejected("HTTP \(status)") }
        let fresh = try Self.parse(data, previous: nil)
        guard generation == mine else { throw CancellationError() }
        tokens = fresh
        try save(fresh)
    }

    func signOut() throws {
        generation += 1
        refreshing?.cancel()
        refreshing = nil
        tokens = nil
        try secrets.remove(Self.secretKey)
    }

    private func refresh(_ current: TokenSet) async throws -> TokenSet {
        if let refreshing { return try await value(of: refreshing) }
        guard let refreshToken = current.refreshToken else {
            try signOut()
            throw Failure.signInRequired
        }
        let mine = generation
        let task = Task { () throws -> TokenSet in
            let (data, status) = try await send([
                "grant_type": "refresh_token", "client_id": config.clientID, "refresh_token": refreshToken,
            ])
            guard generation == mine else { throw CancellationError() }
            if status == 200 {
                let fresh = try Self.parse(data, previous: current)
                // 保存できなくても（端末のロック中など）、手にした新しい token は使い続ける。
                tokens = fresh
                try? save(fresh)
                return fresh
            }
            // 失効と断定できる応答の時だけ捨てる（vp auth と同じ）。
            if [400, 401, 403].contains(status), JSONValue(data: data)?["error"]?.string == "invalid_grant" {
                try signOut()
                throw Failure.signInRequired
            }
            throw Failure.temporary("HTTP \(status)")
        }
        refreshing = task
        defer { if generation == mine { refreshing = nil } }
        return try await value(of: task)
    }

    /// 更新が終わってからここへ戻るまでの間に、サインアウトが入りうる。その時は token を渡さない。
    private func value(of task: Task<TokenSet, any Error>) async throws -> TokenSet {
        let mine = generation
        let fresh = try await task.value
        guard generation == mine else { throw CancellationError() }
        return fresh
    }

    private func save(_ fresh: TokenSet) throws {
        try secrets.save(JSONEncoder().encode(fresh), for: Self.secretKey)
    }

    private func send(_ form: [String: String]) async throws -> (Data, Int) {
        var request = URLRequest(url: config.tokenEndpoint, timeoutInterval: 10)
        request.httpMethod = "POST"
        request.setValue("application/x-www-form-urlencoded", forHTTPHeaderField: "Content-Type")
        let safe = CharacterSet(charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~")
        request.httpBody = Data(form.map { "\($0)=\($1.addingPercentEncoding(withAllowedCharacters: safe) ?? "")" }.joined(separator: "&").utf8)
        do { return try await post(request) } catch let error as URLError { throw Failure.temporary(error.localizedDescription) }
    }

    /// 応答に refresh_token が無ければ前の値を使い続ける（RFC 6749 §6）。
    private static func parse(_ data: Data, previous: TokenSet?) throws -> TokenSet {
        guard let json = JSONValue(data: data), let access = json["access_token"]?.string, !access.isEmpty else {
            throw Failure.rejected("token の応答を読めません")
        }
        return TokenSet(accessToken: access, refreshToken: json["refresh_token"]?.string ?? previous?.refreshToken,
                        expiresAt: json["expires_in"]?.int.map { Date(timeIntervalSinceNow: TimeInterval($0)) })
    }

    static let urlSessionPost: Post = { request in
        let (data, response) = try await URLSession(configuration: .ephemeral).data(for: request)
        return (data, (response as? HTTPURLResponse)?.statusCode ?? 0)
    }
}
