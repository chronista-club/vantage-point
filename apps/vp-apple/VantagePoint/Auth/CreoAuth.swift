import Foundation

struct TokenSet: Sendable, Codable, Equatable {
    var accessToken: String
    var refreshToken: String?
    var expiresAt: Date?
}

/// Creo ID の token を 1 か所で持つ。何人分でも保存し、使うのは選ばれた 1 人の分だけ。
/// 更新は 1 人につき同時に 1 本だけ走らせる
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
    /// 1 人分しか持てなかった頃の保存先。`sub` が分かるまでは、ここに置いたまま使う。
    static let legacyKey = "creo-id.tokens"
    static let indexKey = "creo-id.accounts"
    private static let legacyID = "local:legacy"
    private static let expirySkew: TimeInterval = 60

    static func tokenKey(_ id: String) -> String { id == legacyID ? legacyKey : "\(legacyKey).\(id)" }

    private struct Index: Codable {
        var active: String?
        var accounts: [CreoAccount]
    }

    private struct Entry {
        var account: CreoAccount
        var tokens: TokenSet
        /// サインイン 1 回ごとの番号。古い更新の結果を、消えた枠やサインインし直した枠へ書き戻さないため。
        let grant: Int
    }

    private let config: OIDCConfig
    private let secrets: any SecretStore
    private let post: Post
    private var entries: [Entry] = []
    private var activeID: String?
    private var isLoaded = false
    private var lastGrant = 0
    /// grant ごとの、走っている更新。切り替えても止めない。サーバー側で rotation が済んでいると、
    /// 新しい token を受け取り損ねた人は、戻った時にサインインし直しになる。
    private var refreshing: [Int: Task<TokenSet, any Error>] = [:]
    /// サインアウトで進める。その前に始めたサインインは、終わっても採用しない。
    private var signOuts = 0
    /// 仮の id から `sub` への読み替え。仮の id で始めた接続が、そのまま続けられるようにする。
    private var promoted: [String: String] = [:]

    init(config: OIDCConfig, secrets: any SecretStore, post: @escaping Post = CreoAuth.urlSessionPost) {
        self.config = config
        self.secrets = secrets
        self.post = post
    }

    // MARK: - アカウント

    var isSignedIn: Bool { active != nil }
    var accounts: (saved: [CreoAccount], activeID: String?) {
        try? load()
        return (entries.map(\.account), active?.account.id)
    }

    private var active: Entry? {
        try? load()
        return entries.first { $0.account.id == activeID }
    }

    /// ブラウザを開かずに、保存済みの別の人へ替える。待っている側へは、前の人の token を渡さない。
    func switchAccount(id: String) throws {
        try load()
        guard entries.contains(where: { $0.account.id == id }) else { throw Failure.signInRequired }
        activeID = id
        try saveIndex()
    }

    func signOut() throws {
        try load()
        if let activeID { try signOutAccount(id: activeID) }
    }

    /// 使っている人を消したら、残りの先頭へ移る。
    func signOutAccount(id: String) throws {
        try load()
        signOuts += 1
        try drop(id, movesToNext: true)
    }

    /// 手元からは必ず消す。保存先から消せなかった時だけ throw する。
    private func drop(_ id: String, movesToNext: Bool) throws {
        guard let i = entries.firstIndex(where: { $0.account.id == id }) else { return }
        refreshing.removeValue(forKey: entries.remove(at: i).grant)?.cancel()
        if activeID == id { activeID = movesToNext ? entries.first?.account.id : nil }
        let removed = Result { try secrets.remove(Self.tokenKey(id)) }
        try saveIndex()
        try removed.get()
    }

    // MARK: - token

    /// `id` を渡すと、その人が選ばれている間だけ渡す。別の人の token を、前の人の接続先へ送らないため。
    func accessToken(for id: String? = nil) async throws -> String {
        guard let entry = active, id.map({ promoted[$0] ?? $0 }) ?? entry.account.id == entry.account.id else { throw Failure.signInRequired }
        if let expiresAt = entry.tokens.expiresAt, expiresAt.timeIntervalSinceNow < Self.expirySkew {
            return try await refresh(entry).accessToken
        }
        return entry.tokens.accessToken
    }

    /// 同じ人なら置き換え、初めての人なら足す。どちらも、その人を選んだ状態にする。
    func exchange(code: String, verifier: String) async throws {
        // 読めないまま進むと、保存済みの人を一覧から消してしまう。
        try load()
        let before = signOuts
        let (data, status) = try await send([
            "grant_type": "authorization_code", "client_id": config.clientID, "code": code,
            "redirect_uri": config.redirectURI, "code_verifier": verifier,
        ])
        guard status == 200 else { throw Failure.rejected("HTTP \(status)") }
        let fresh = try Self.parse(data, previous: nil)
        var profile = JSONValue(data: data)?["id_token"]?.string.flatMap(CreoProfile.init(idToken:))
        if profile?.email == nil, let more = await userInfo(fresh.accessToken), profile == nil || profile?.sub == more.sub { profile = more }
        guard signOuts == before else { throw CancellationError() }

        var account = CreoAccount(id: "local:\(UUID().uuidString)")
        if let profile {
            account = entries.first { $0.account.id == profile.sub }?.account ?? account
            account.adopt(profile)
        }
        lastGrant += 1
        let entry = Entry(account: account, tokens: fresh, grant: lastGrant)
        if let i = entries.firstIndex(where: { $0.account.id == account.id }) {
            refreshing.removeValue(forKey: entries[i].grant)?.cancel()
            entries[i] = entry
        } else {
            entries.append(entry)
        }
        activeID = account.id
        try save(entry)
        try saveIndex()
    }

    /// 誰のサインインか分からないままの人を確かめる。できなくても、サインインはそのまま使える。
    func resolveProfile() async {
        guard let entry = active, entry.account.email == nil,
              let token = try? await accessToken(for: entry.account.id), let profile = await userInfo(token),
              let i = entries.firstIndex(where: { $0.grant == entry.grant }) else { return }
        let old = entries[i]
        guard old.account.sub == nil || old.account.sub == profile.sub else { return }
        if old.account.sub == nil, entries.contains(where: { $0.account.id == profile.sub }) {
            // 同じ人で後からサインインしてある。新しい方を残す。
            entries.remove(at: i)
        } else {
            entries[i].account.adopt(profile)
            do { try save(entries[i]) } catch {
                entries[i] = old
                return
            }
        }
        if activeID == old.account.id { activeID = profile.sub }
        if old.account.id != profile.sub { promoted[old.account.id] = profile.sub }
        // 一覧に載るまで元の保存先を残す。途中で終わっても、次の起動でどちらかは読める。
        guard (try? saveIndex()) != nil, old.account.id != profile.sub else { return }
        try? secrets.remove(Self.tokenKey(old.account.id))
    }

    private func refresh(_ entry: Entry) async throws -> TokenSet {
        let task = refreshing[entry.grant] ?? startRefresh(entry)
        let result = await task.result
        if case .failure(Failure.signInRequired) = result { throw Failure.signInRequired }
        // 待つ間に、サインアウトや切り替えが入りうる。その時は token を渡さない。
        guard active?.grant == entry.grant else { throw CancellationError() }
        return try result.get()
    }

    private func startRefresh(_ entry: Entry) -> Task<TokenSet, any Error> {
        let grant = entry.grant
        let task = Task { () throws -> TokenSet in
            defer { refreshing[grant] = nil }
            guard let refreshToken = entry.tokens.refreshToken else { throw expire(grant) }
            let (data, status) = try await send([
                "grant_type": "refresh_token", "client_id": config.clientID, "refresh_token": refreshToken,
            ])
            guard let i = entries.firstIndex(where: { $0.grant == grant }) else { throw CancellationError() }
            if status == 200 {
                let fresh = try Self.parse(data, previous: entry.tokens)
                // 保存できなくても（端末のロック中など）、手にした新しい token は使い続ける。
                entries[i].tokens = fresh
                try? save(entries[i])
                return fresh
            }
            // 失効と断定できる応答の時だけ捨てる（vp auth と同じ）。
            if [400, 401, 403].contains(status), JSONValue(data: data)?["error"]?.string == "invalid_grant" { throw expire(grant) }
            throw Failure.temporary("HTTP \(status)")
        }
        refreshing[grant] = task
        return task
    }

    /// 失効した人を外す。本人が選んだことではないので、黙ってほかの人へは移らない。
    private func expire(_ grant: Int) -> Failure {
        if let id = entries.first(where: { $0.grant == grant })?.account.id { try? drop(id, movesToNext: false) }
        return .signInRequired
    }

    // MARK: - 保存

    /// 端末のロック中は読めない。その時は「誰もいない」と決めず、次に使う時に読み直す。
    private func load() throws {
        guard !isLoaded else { return }
        let index = try secrets.load(Self.indexKey).flatMap { try? JSONDecoder().decode(Index.self, from: $0) }
        var found: [Entry] = []
        for account in index?.accounts ?? [CreoAccount(id: Self.legacyID)] {
            guard let data = try secrets.load(Self.tokenKey(account.id)),
                  let tokens = try? JSONDecoder().decode(TokenSet.self, from: data) else { continue }
            lastGrant += 1
            found.append(Entry(account: account, tokens: tokens, grant: lastGrant))
        }
        entries = found
        activeID = index.map(\.active) ?? found.first?.account.id
        isLoaded = true
        // 移し終えた後、または消し損ねた後の残り。
        if let index, !index.accounts.contains(where: { $0.id == Self.legacyID }) { try? secrets.remove(Self.legacyKey) }
    }

    private func save(_ entry: Entry) throws {
        try secrets.save(JSONEncoder().encode(entry.tokens), for: Self.tokenKey(entry.account.id))
    }

    private func saveIndex() throws {
        try secrets.save(JSONEncoder().encode(Index(active: activeID, accounts: entries.map(\.account))), for: Self.indexKey)
    }

    // MARK: - 通信

    private func userInfo(_ accessToken: String) async -> CreoProfile? {
        var request = URLRequest(url: config.userInfoEndpoint, timeoutInterval: 10)
        request.setValue("Bearer \(accessToken)", forHTTPHeaderField: "Authorization")
        guard let (data, status) = try? await post(request), status == 200 else { return nil }
        return JSONValue(data: data).flatMap(CreoProfile.init(claims:))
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
