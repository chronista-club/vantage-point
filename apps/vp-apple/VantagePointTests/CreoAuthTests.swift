import Foundation
import os
import Testing
@testable import VantagePoint

@Suite struct PKCETests {
    @Test func challengeMatchesRFC7636() {
        #expect(PKCE(verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").challenge == "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")
    }

    @Test func verifierAndStateAreRandomAndURLSafe() {
        let allowed = Set("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_")
        let made = (0..<50).map { _ in AuthorizationRequest.make(config: .creoID) }
        #expect(Set(made.map(\.pkce.verifier)).count == 50 && Set(made.map(\.state)).count == 50)
        for r in made {
            #expect(r.pkce.verifier.count == 64 && r.state.count >= 32)
            #expect(r.pkce.verifier.allSatisfy(allowed.contains) && r.state.allSatisfy(allowed.contains))
        }
    }

    @Test func authorizeURLCarriesTheRegisteredValues() throws {
        let r = AuthorizationRequest.make(config: .creoID)
        let parts = try #require(URLComponents(url: r.url, resolvingAgainstBaseURL: false))
        let q = Dictionary(uniqueKeysWithValues: (parts.queryItems ?? []).map { ($0.name, $0.value ?? "") })
        #expect(parts.host == "id.creo-memories.in" && parts.path == "/authorize")
        #expect(q == [
            "response_type": "code", "client_id": "KF9BRED9ZVWEI7YDqbncNQ0LhX9QoUYm",
            "redirect_uri": "http://127.0.0.1:32800/callback", "scope": "openid profile email offline_access",
            "audience": "https://hub.chronista.club", "code_challenge": r.pkce.challenge,
            "code_challenge_method": "S256", "state": r.state,
        ])
    }

    @Test func choosingAnotherAccountForcesALogin() throws {
        func prompt(_ r: AuthorizationRequest) -> String? {
            URLComponents(url: r.url, resolvingAgainstBaseURL: false)?.queryItems?.first { $0.name == "prompt" }?.value
        }
        #expect(prompt(.make(config: .creoID, forceLogin: true)) == "login" && prompt(.make(config: .creoID)) == nil)
    }

    @Test func callbackIsAcceptedOnlyWithMatchingState() {
        #expect(CallbackRequest.parse(requestLine: "GET /callback?code=a%2Bb&state=S HTTP/1.1", state: "S") == .code("a+b"))
        #expect(CallbackRequest.parse(requestLine: "GET /callback?code=a&state=X HTTP/1.1", state: "S") == .ignored)
        #expect(CallbackRequest.parse(requestLine: "GET /favicon.ico HTTP/1.1", state: "S") == .ignored)
        #expect(CallbackRequest.parse(requestLine: "POST /callback?code=a&state=S HTTP/1.1", state: "S") == .ignored)
        #expect(CallbackRequest.parse(requestLine: "GET /callback?error=access_denied&state=S HTTP/1.1", state: "S") == .denied("access_denied"))
        #expect(CallbackRequest.parse(requestLine: "GET /callback?error=access_denied HTTP/1.1", state: "S") == .ignored)
    }
}

private actor FakeTokenEndpoint {
    private(set) var bodies: [String] = []
    var replies: [(Int, String)]
    init(_ replies: [(Int, String)]) { self.replies = replies }
    func post(_ request: URLRequest) async throws -> (Data, Int) {
        bodies.append(String(decoding: request.httpBody ?? Data(), as: UTF8.self))
        try await Task.sleep(for: .milliseconds(30))
        let (status, body) = replies.removeFirst()
        return (Data(body.utf8), status)
    }
}

/// 保存の途中で割り込みを起こす。割り込みが actor の順番待ちに並ぶまで、保存を終えない。
private final class InterruptingStore: SecretStore {
    let inner = MemorySecretStore()
    let onSave = OSAllocatedUnfairLock<(@Sendable () -> Void)?>(initialState: nil)
    func load(_ key: String) throws -> Data? { try inner.load(key) }
    func save(_ data: Data, for key: String) throws {
        try inner.save(data, for: key)
        onSave.withLock { $0 }?()
        Thread.sleep(forTimeInterval: 0.1)
    }
    func remove(_ key: String) throws { try inner.remove(key) }
}

@Suite struct CreoAuthTests {
    private func make(_ replies: [(Int, String)], stored: TokenSet?) -> (CreoAuth, FakeTokenEndpoint, MemorySecretStore) {
        let endpoint = FakeTokenEndpoint(replies), store = MemorySecretStore()
        if let stored { try? store.save(JSONEncoder().encode(stored), for: CreoAuth.legacyKey) }
        return (CreoAuth(config: .creoID, secrets: store, post: { try await endpoint.post($0) }), endpoint, store)
    }
    private let stale = TokenSet(accessToken: "old", refreshToken: "r1", expiresAt: Date(timeIntervalSinceNow: 10))

    @Test func concurrentCallersShareOneRefreshAndKeepTheOldRefreshToken() async throws {
        let (auth, endpoint, store) = make([(200, #"{"access_token":"new","expires_in":3600}"#)], stored: stale)
        async let a = auth.accessToken(), b = auth.accessToken()
        #expect(try await [a, b] == ["new", "new"])
        #expect(await endpoint.bodies.count == 1)
        let saved = try JSONDecoder().decode(TokenSet.self, from: #require(try store.load(CreoAuth.legacyKey)))
        #expect(saved.refreshToken == "r1" && saved.accessToken == "new")
    }

    @Test func revokedRefreshSignsOutButTransientFailureDoesNot() async throws {
        let (revoked, _, store1) = make([(403, #"{"error":"invalid_grant"}"#)], stored: stale)
        await #expect(throws: CreoAuth.Failure.signInRequired) { try await revoked.accessToken() }
        #expect(try store1.load(CreoAuth.legacyKey) == nil)
        let (flaky, _, store2) = make([(503, "x")], stored: stale)
        await #expect(throws: CreoAuth.Failure.self) { try await flaky.accessToken() }
        #expect(try store2.load(CreoAuth.legacyKey) != nil)
    }

    @Test func signOutDuringRefreshDoesNotResurrectTheToken() async throws {
        let (auth, _, store) = make([(200, #"{"access_token":"new","expires_in":3600}"#)], stored: stale)
        let pending = Task { try await auth.accessToken() }
        try await Task.sleep(for: .milliseconds(10))
        try await auth.signOut()
        await #expect(throws: (any Error).self) { try await pending.value }
        #expect(try store.load(CreoAuth.legacyKey) == nil)
        #expect(await !auth.isSignedIn)
    }

    /// 更新が保存まで終わり、待っている側が動き出す前にサインアウトが入る。
    @Test func signOutBetweenRefreshAndItsWaitersWithholdsTheToken() async throws {
        let store = InterruptingStore()
        try store.inner.save(JSONEncoder().encode(stale), for: CreoAuth.legacyKey)
        let endpoint = FakeTokenEndpoint([(200, #"{"access_token":"new","expires_in":3600}"#)])
        let auth = CreoAuth(config: .creoID, secrets: store, post: { try await endpoint.post($0) })
        store.onSave.withLock { $0 = { Task(priority: .high) { try await auth.signOut() } } }
        let waiters = (0..<4).map { _ in Task { try await auth.accessToken() } }
        for waiter in waiters { await #expect(throws: (any Error).self) { try await waiter.value } }
        #expect(await !auth.isSignedIn)
    }

    @Test func exchangeEscapesTheFormBody() async throws {
        let (auth, endpoint, _) = make([(200, #"{"access_token":"t","refresh_token":"r","expires_in":60}"#), (503, "")], stored: nil)
        try await auth.exchange(code: "a+b&c", verifier: "v")
        let body = try #require(await endpoint.bodies.first)
        #expect(body.contains("code=a%2Bb%26c") && body.contains("grant_type=authorization_code") && body.contains("code_verifier=v"))
        #expect(body.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A32800%2Fcallback"))
        #expect(await auth.isSignedIn, "誰か分からなくても、サインインは使える")
    }
}

/// 誰の token かを access token の頭の文字で見分ける認証側。
actor FakeCreoID {
    private(set) var refreshes: [String] = []
    private(set) var userInfoCalls = 0
    private var held: [CheckedContinuation<Void, Never>] = []
    private var holds = false
    private var knowsUserInfo = true
    var isHolding: Bool { !held.isEmpty }
    private var holdsUserInfo = false
    func hold() { holds = true }
    func holdUserInfo() { holdsUserInfo = true }
    func release() {
        holds = false
        holdsUserInfo = false
        held.forEach { $0.resume() }
        held = []
    }
    func setUserInfo(_ available: Bool) { knowsUserInfo = available }

    /// code は `<人>` か `<人>:noemail`。`exchange` だけなら、`<人>` は 1 文字でなくてもよい。refresh token は `<人>-r…`。
    func post(_ request: URLRequest) async throws -> (Data, Int) {
        if request.url == OIDCConfig.creoID.userInfoEndpoint {
            userInfoCalls += 1
            if holdsUserInfo { await withCheckedContinuation { held.append($0) } }
            let who = String((request.value(forHTTPHeaderField: "Authorization") ?? "").dropFirst("Bearer ".count).prefix(1))
            return knowsUserInfo ? (Data(#"{"sub":"\#(who)","email":"\#(who)@example.com"}"#.utf8), 200) : (Data(), 503)
        }
        var form = URLComponents()
        form.percentEncodedQuery = String(decoding: request.httpBody ?? Data(), as: UTF8.self)
        func value(_ name: String) -> String { form.queryItems?.first { $0.name == name }?.value ?? "" }
        if value("grant_type") == "refresh_token" {
            let token = value("refresh_token"), who = token.prefix(1)
            refreshes.append(token)
            if holds { await withCheckedContinuation { held.append($0) } }
            if token.hasSuffix("revoked") { return (Data(#"{"error":"invalid_grant"}"#.utf8), 403) }
            return (Data(#"{"access_token":"\#(who)-new","refresh_token":"\#(token)+","expires_in":3600}"#.utf8), 200)
        }
        let code = value("code"), who = code.prefix { $0 != ":" }
        let email = code.hasSuffix(":noemail") ? "" : #","email":"\#(who)@example.com""#
        let claims = Data(#"{"sub":"\#(who)","name":"名前?>\#(who)"\#(email)}"#.utf8).base64URL
        return (Data(#"{"access_token":"\#(who)-\#(refreshes.count)","refresh_token":"\#(who)-r","expires_in":3600,"id_token":"h.\#(claims).s"}"#.utf8), 200)
    }
}

@Suite struct CreoAccountsTests {
    private let id = FakeCreoID(), store = MemorySecretStore()
    private func make() -> CreoAuth { CreoAuth(config: .creoID, secrets: store, post: { [id] in try await id.post($0) }) }
    private func saveTokens(_ key: String, _ access: String, _ refresh: String, expiresIn: TimeInterval = 3600) throws {
        try store.save(JSONEncoder().encode(TokenSet(accessToken: access, refreshToken: refresh, expiresAt: Date(timeIntervalSinceNow: expiresIn))), for: key)
    }
    private func tokens(_ key: String) throws -> TokenSet? {
        try store.load(key).map { try JSONDecoder().decode(TokenSet.self, from: $0) }
    }
    /// a と b がいて、b が選ばれている。a の token は期限切れ。
    private func twoAccounts(refresh: String = "a-r") async throws -> CreoAuth {
        let first = make()
        try await first.exchange(code: "a", verifier: "v")
        try await first.exchange(code: "b", verifier: "v")
        try saveTokens(CreoAuth.tokenKey("a"), "a-old", refresh, expiresIn: 1)
        return make()
    }

    @Test func addsAccountsAndRemembersTheActiveOne() async throws {
        let auth = make()
        try await auth.exchange(code: "a", verifier: "v")
        try await auth.exchange(code: "b", verifier: "v")
        #expect(await auth.accounts.saved.map(\.email) == ["a@example.com", "b@example.com"])
        #expect(await auth.accounts.saved.map(\.name) == ["名前?>a", "名前?>b"])
        #expect(await id.userInfoCalls == 0, "id_token で足りる時は聞きに行かない")
        let again = make()
        #expect(await again.accounts.activeID == "b")
        #expect(try await again.accessToken() == "b-0")
        try await again.switchAccount(id: "a")
        #expect(try await again.accessToken() == "a-0")
        #expect(await make().accounts.activeID == "a")
    }

    @Test func signingInAgainReplacesTheSameAccount() async throws {
        let auth = try await twoAccounts()
        try await auth.exchange(code: "a", verifier: "v")
        #expect(await auth.accounts.saved.map(\.id) == ["a", "b"])
        #expect(await auth.accounts.activeID == "a")
        #expect(try tokens(CreoAuth.tokenKey("a"))?.accessToken == "a-0")
    }

    @Test func missingEmailIsAskedFromUserInfo() async throws {
        let auth = make()
        try await auth.exchange(code: "a:noemail", verifier: "v")
        #expect(await auth.accounts.saved.first?.email == "a@example.com")
    }

    @Test func oldSingleAccountKeepsWorkingAndIsPromotedOnceKnown() async throws {
        try saveTokens(CreoAuth.legacyKey, "a-old", "a-r")
        await id.setUserInfo(false)
        let auth = make(), before = try #require(await auth.accounts.activeID)
        await auth.resolveProfiles()
        #expect(await auth.accounts.activeID == before)
        #expect(try await auth.accessToken() == "a-old")
        #expect(try tokens(CreoAuth.legacyKey) != nil)

        await id.setUserInfo(true)
        await auth.resolveProfiles()
        #expect(await auth.accounts.saved.map(\.email) == ["a@example.com"])
        #expect(try tokens(CreoAuth.legacyKey) == nil && tokens(CreoAuth.tokenKey("a"))?.refreshToken == "a-r")
        #expect(try await auth.accessToken(for: before) == "a-old", "仮の id で始めた接続も続けられる")
        #expect(await make().accounts.activeID == "a")
    }

    @Test func promotionKeepsTheNewerSignInOfTheSamePerson() async throws {
        try saveTokens(CreoAuth.legacyKey, "a-old", "a-r")
        let auth = make(), old = try #require(await auth.accounts.activeID)
        try await auth.exchange(code: "a", verifier: "v")
        try await auth.switchAccount(id: old)
        await auth.resolveProfiles()
        #expect(await auth.accounts.saved.map(\.id) == ["a"])
        #expect(try await auth.accessToken() == "a-0")
        #expect(try tokens(CreoAuth.legacyKey) == nil)
    }

    /// 一覧に載せられなかった昇格は、無かったことにする。片方だけ進むと、再起動で古い refresh token を読む。
    @Test func promotionThatCannotBeListedIsUndone() async throws {
        try saveTokens(CreoAuth.legacyKey, "a-old", "a-r", expiresIn: 90)
        let failing = LockableStore(inner: store)
        failing.isLocked.withLock { $0 = false }
        failing.refusedKey.withLock { $0 = CreoAuth.indexKey }
        let auth = CreoAuth(config: .creoID, secrets: failing, post: { [id] in try await id.post($0) })
        let before = await auth.accounts
        await auth.resolveProfiles()
        #expect(await auth.accounts.activeID == before.activeID)
        #expect(await auth.accounts.saved == before.saved)
        #expect(try tokens(CreoAuth.legacyKey)?.refreshToken == "a-r")
        failing.refusedKey.withLock { $0 = nil }
        await auth.resolveProfiles()
        #expect(await make().accounts.activeID == "a")
    }

    /// 誰か分からないままの枠は、サインアウトする本人かもしれないので一緒に消す。
    @Test func signingOutAlsoRemovesUnidentifiedAccounts() async throws {
        try saveTokens(CreoAuth.legacyKey, "a-old", "a-r")
        let auth = make()
        try await auth.exchange(code: "b", verifier: "v")
        try await auth.exchange(code: "a", verifier: "v")
        try await auth.signOutAccount(id: "a")
        // 起動し直した側を先に見る。サインアウトの時点で消えていないと、ここで戻ってくる。
        for auth in [make(), auth] {
            await auth.resolveProfiles()
            #expect(await auth.accounts.saved.map(\.id) == ["b"])
            #expect(await auth.accounts.activeID == "b")
        }
        #expect(try tokens(CreoAuth.legacyKey) == nil)
    }

    @Test func signingOutAnUnidentifiedAccountLeavesTheOthers() async throws {
        try saveTokens(CreoAuth.legacyKey, "a-old", "a-r")
        let auth = make(), old = try #require(await auth.accounts.activeID)
        try await auth.exchange(code: "b", verifier: "v")
        try await auth.signOutAccount(id: old)
        #expect(await auth.accounts.saved.map(\.id) == ["b"])
    }

    /// 1 人目を確かめている間に、2 人目の更新が別の所で済む。
    @Test func identifyingDoesNotReuseARotatedRefreshToken() async throws {
        await id.setUserInfo(false)
        let first = make()
        try await first.exchange(code: "a:noemail", verifier: "v")
        try await first.exchange(code: "b:noemail", verifier: "v")
        try saveTokens(CreoAuth.tokenKey("b"), "b-old", "b-r", expiresIn: 1)
        let auth = make()
        await id.holdUserInfo()
        let identifying = Task { await auth.resolveProfiles() }
        while await !id.isHolding { await Task.yield() }
        #expect(try await auth.accessToken() == "b-new")
        await id.release()
        await identifying.value
        #expect(await id.refreshes == ["b-r"])
    }

    @Test func refreshedTokenIsSavedOnceTheKeychainOpens() async throws {
        let auth = try await twoAccounts(), locked = LockableStore(inner: store)
        try await auth.switchAccount(id: "a")
        locked.isLocked.withLock { $0 = false }
        locked.refusedKey.withLock { $0 = CreoAuth.tokenKey("a") }
        let limited = CreoAuth(config: .creoID, secrets: locked, post: { [id] in try await id.post($0) })
        #expect(try await limited.accessToken() == "a-new", "保存できなくても使い続ける")
        #expect(try tokens(CreoAuth.tokenKey("a"))?.refreshToken == "a-r")
        locked.refusedKey.withLock { $0 = nil }
        _ = try await limited.accessToken()
        #expect(try tokens(CreoAuth.tokenKey("a"))?.refreshToken == "a-r+")
    }

    @Test func unidentifiedAccountIsMergedEvenWhenNotInUse() async throws {
        try saveTokens(CreoAuth.legacyKey, "a-old", "a-r", expiresIn: 1)
        let auth = make(), old = try #require(await auth.accounts.activeID)
        try await auth.exchange(code: "a", verifier: "v")
        await auth.resolveProfiles()
        #expect(await auth.accounts.saved.map(\.id) == ["a"])
        #expect(try tokens(CreoAuth.tokenKey("a"))?.accessToken == "a-0" && tokens(CreoAuth.legacyKey) == nil)
        try await auth.signOutAccount(id: old)
        #expect(await auth.accounts.saved.isEmpty, "昇格の前に開いた画面からの操作も、同じ人に効く")
    }

    /// 切り替えの後に戻った更新は、待っていた側には渡さず、元の人の枠にだけ残す。
    @Test func switchingDuringARefreshNeitherLeaksNorLosesIt() async throws {
        let auth = try await twoAccounts()
        try await auth.switchAccount(id: "a")
        await id.hold()
        let waiting = Task { try await auth.accessToken() }
        while await !id.isHolding { await Task.yield() }
        try await auth.switchAccount(id: "b")
        await id.release()
        await #expect(throws: CancellationError.self) { try await waiting.value }
        #expect(await auth.accounts.activeID == "b")
        #expect(try await auth.accessToken() == "b-0")
        #expect(try tokens(CreoAuth.tokenKey("b"))?.accessToken == "b-0")
        #expect(try tokens(CreoAuth.tokenKey("a"))?.refreshToken == "a-r+", "rotation 済みの refresh token を失わない")
        try await auth.switchAccount(id: "a")
        #expect(try await auth.accessToken() == "a-new")
        #expect(await id.refreshes == ["a-r"])
    }

    @Test func tokenIsWithheldFromAConnectionOfAnotherAccount() async throws {
        let auth = try await twoAccounts()
        await #expect(throws: CreoAuth.Failure.signInRequired) { try await auth.accessToken(for: "a") }
        #expect(try await auth.accessToken(for: "b") == "b-0")
    }

    @Test func lateRefreshDoesNotOverwriteANewSignIn() async throws {
        let auth = try await twoAccounts()
        try await auth.switchAccount(id: "a")
        await id.hold()
        let waiting = Task { try await auth.accessToken() }
        while await !id.isHolding { await Task.yield() }
        try await auth.exchange(code: "a", verifier: "v")
        await id.release()
        await #expect(throws: CancellationError.self) { try await waiting.value }
        #expect(try tokens(CreoAuth.tokenKey("a"))?.accessToken == "a-1")
    }

    @Test func signingOutOneLeavesTheOthers() async throws {
        let auth = try await twoAccounts()
        try await auth.signOutAccount(id: "a")
        #expect(await auth.accounts.saved.map(\.id) == ["b"])
        #expect(try await auth.accessToken() == "b-0")
        #expect(try tokens(CreoAuth.tokenKey("a")) == nil)
        try await auth.exchange(code: "c", verifier: "v")
        try await auth.signOut()
        #expect(await auth.accounts.activeID == "b", "使っている人を消すと、残りの先頭へ移る")
        try await auth.signOut()
        #expect(await !auth.isSignedIn)
        #expect(await !make().isSignedIn)
    }

    @Test func revokedAccountIsRemovedWithoutSlippingIntoAnother() async throws {
        let auth = try await twoAccounts(refresh: "a-revoked")
        try await auth.switchAccount(id: "a")
        await #expect(throws: CreoAuth.Failure.signInRequired) { try await auth.accessToken() }
        #expect(await !auth.isSignedIn)
        #expect(await auth.accounts.saved.map(\.id) == ["b"])
        #expect(await make().accounts.activeID == nil)
    }

    /// 端末のロック中に起こされても、保存済みの人を忘れない。
    @Test func unreadableKeychainIsNotTakenAsNobody() async throws {
        _ = try await twoAccounts()
        let locked = LockableStore(inner: store)
        let auth = CreoAuth(config: .creoID, secrets: locked, post: { [id] in try await id.post($0) })
        #expect(await !auth.isSignedIn)
        await #expect(throws: LockableStore.Locked.self) { try await auth.exchange(code: "c", verifier: "v") }
        locked.isLocked.withLock { $0 = false }
        #expect(await auth.accounts.saved.map(\.id) == ["a", "b"])
    }
}

private final class LockableStore: SecretStore {
    struct Locked: Error {}
    let inner: MemorySecretStore
    let isLocked = OSAllocatedUnfairLock(initialState: true)
    /// この key への書き込みだけを断る。
    let refusedKey = OSAllocatedUnfairLock<String?>(initialState: nil)
    init(inner: MemorySecretStore) { self.inner = inner }
    private func check() throws { if isLocked.withLock({ $0 }) { throw Locked() } }
    func load(_ key: String) throws -> Data? { try check(); return try inner.load(key) }
    func save(_ data: Data, for key: String) throws {
        try check()
        if refusedKey.withLock({ $0 }) == key { throw Locked() }
        try inner.save(data, for: key)
    }
    func remove(_ key: String) throws { try check(); try inner.remove(key) }
}

@Suite(.serialized) struct LoopbackCallbackServerTests {
    @Test func ignoresForeignRequestsThenReturnsTheCode() async throws {
        let server = try await LoopbackCallbackServer.start(port: 32817, state: "S")
        async let code = server.waitForCode()
        let session = URLSession(configuration: .ephemeral)
        let (_, bad) = try await session.data(from: URL(string: "http://127.0.0.1:32817/callback?code=evil&state=no")!)
        #expect((bad as? HTTPURLResponse)?.statusCode == 404)
        let (_, good) = try await session.data(from: URL(string: "http://127.0.0.1:32817/callback?code=ok&state=S")!)
        #expect((good as? HTTPURLResponse)?.statusCode == 200)
        #expect(try await code == "ok")
        await server.stop()
    }

    @Test func stopReleasesTheWaiterAndThePort() async throws {
        for _ in 0..<2 {
            let server = try await LoopbackCallbackServer.start(port: 32818, state: "S")
            let waiting = Task { try await server.waitForCode() }
            await server.stop()
            await #expect(throws: (any Error).self) { try await waiting.value }
        }
    }
}
