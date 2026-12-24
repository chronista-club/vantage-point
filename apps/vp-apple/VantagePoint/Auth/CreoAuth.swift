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
    /// 更新した token をまだ保存できていない grant。
    private var unsaved: Set<Int> = []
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
    /// `promoted` は、仮の id から `sub` への読み替え。
    var accounts: (saved: [CreoAccount], activeID: String?, promoted: [String: String]) {
        try? load()
        return (entries.map(\.account), active?.account.id, promoted)
    }

    private var active: Entry? {
        try? load()
        return entries.first { $0.account.id == activeID }
    }

    /// ブラウザを開かずに、保存済みの別の人へ替える。待っている側へは、前の人の token を渡さない。
    func switchAccount(id: String) throws {
        try load()
        let id = current(id)
        guard entries.contains(where: { $0.account.id == id }) else { throw Failure.signInRequired }
        activeID = id
        try saveIndex()
    }

    func signOut() throws {
        try load()
        if let activeID { try signOutAccount(id: activeID) }
    }

    /// 使っている人を消したら、残りの先頭へ移る。
    /// 誰か分からないままの枠は、消す本人かもしれない。後で本人と分かって戻ってこないよう、一緒に消す。
    func signOutAccount(id: String) throws {
        try load()
        let id = current(id)
        signOuts += 1
        guard let target = entries.first(where: { $0.account.id == id })?.account else { return }
        try drop(movesToNext: true) { $0.id == id || (target.sub != nil && $0.sub == nil) }
    }

    /// 手元からは必ず消す。保存先から消せなかった時だけ throw する。
    private func drop(movesToNext: Bool, _ isGone: (CreoAccount) -> Bool) throws {
        let gone = entries.filter { isGone($0.account) }
        entries.removeAll { isGone($0.account) }
        for entry in gone { refreshing.removeValue(forKey: entry.grant)?.cancel() }
        if gone.contains(where: { $0.account.id == activeID }) { activeID = movesToNext ? entries.first?.account.id : nil }
        let removals = gone.map { entry in Result { try secrets.remove(Self.tokenKey(entry.account.id)) } }
        try saveIndex()
        for removal in removals { try removal.get() }
    }

    private func current(_ id: String) -> String { promoted[id] ?? id }

    // MARK: - token

    /// `id` を渡すと、その人が選ばれている間だけ渡す。別の人の token を、前の人の接続先へ送らないため。
    func accessToken(for id: String? = nil) async throws -> String {
        guard let entry = active, id == nil || id.map(current) == entry.account.id else { throw Failure.signInRequired }
        let result: Result<TokenSet, any Error>
        do { result = .success(try await freshTokens(entry)) } catch { result = .failure(error) }
        if case .failure(Failure.signInRequired) = result { throw Failure.signInRequired }
        // 待つ間に、サインアウトや切り替えが入りうる。その時は token を渡さない。
        guard active?.grant == entry.grant else { throw CancellationError() }
        return try result.get().accessToken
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

    /// 誰か分からないままの人を確かめる。使っていない人も含む。できなくても、サインインはそのまま使える。
    func resolveProfiles() async {
        try? load()
        for grant in entries.filter({ $0.account.email == nil }).map(\.grant) {
            // 前の人を待つ間に更新が済んでいることがある。使い終わった refresh token を送らないよう、毎回引き直す。
            guard let entry = entries.first(where: { $0.grant == grant }), let token = try? await freshTokens(entry).accessToken, let profile = await userInfo(token) else { continue }
            identify(grant, as: profile)
        }
    }

    /// 途中で待たないので、保存できなければ始める前に戻せる。
    private func identify(_ grant: Int, as profile: CreoProfile) {
        guard let i = entries.firstIndex(where: { $0.grant == grant }) else { return }
        let before = (entries, activeID), old = entries[i].account
        guard old.sub == nil || old.sub == profile.sub else { return }
        do {
            if old.sub == nil, entries.contains(where: { $0.account.id == profile.sub }) {
                // 同じ人で後からサインインしてある。新しい方を残す。
                entries.remove(at: i)
            } else {
                entries[i].account.adopt(profile)
                try save(entries[i])
            }
            if activeID == old.id { activeID = profile.sub }
            try saveIndex()
        } catch {
            // 片方だけ進めると、次の更新が一覧に無い保存先へ書かれ、再起動で古い token を読む。
            (entries, activeID) = before
            return
        }
        guard old.id != profile.sub else { return }
        promoted[old.id] = profile.sub
        // 一覧に載るまで元の保存先を残す。途中で終わっても、次の起動でどちらかは読める。
        try? secrets.remove(Self.tokenKey(old.id))
    }

    /// `entry` は、待たずに引いた今の枠であること。
    private func freshTokens(_ entry: Entry) async throws -> TokenSet {
        if unsaved.contains(entry.grant), (try? save(entry)) != nil { unsaved.remove(entry.grant) }
        guard let expiresAt = entry.tokens.expiresAt, expiresAt.timeIntervalSinceNow < Self.expirySkew else { return entry.tokens }
        return try await (refreshing[entry.grant] ?? startRefresh(entry)).value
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
                // 保存できなくても（端末のロック中など）、手にした新しい token は使い続け、次に使う時に保存し直す。
                entries[i].tokens = fresh
                do { try save(entries[i]) } catch { unsaved.insert(grant) }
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
        if let id = entries.first(where: { $0.grant == grant })?.account.id { try? drop(movesToNext: false) { $0.id == id } }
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
