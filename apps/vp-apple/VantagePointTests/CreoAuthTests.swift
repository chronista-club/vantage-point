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
        if let stored { try? store.save(JSONEncoder().encode(stored), for: CreoAuth.secretKey) }
        return (CreoAuth(config: .creoID, secrets: store, post: { try await endpoint.post($0) }), endpoint, store)
    }
    private let stale = TokenSet(accessToken: "old", refreshToken: "r1", expiresAt: Date(timeIntervalSinceNow: 10))

    @Test func concurrentCallersShareOneRefreshAndKeepTheOldRefreshToken() async throws {
        let (auth, endpoint, store) = make([(200, #"{"access_token":"new","expires_in":3600}"#)], stored: stale)
        async let a = auth.accessToken(), b = auth.accessToken()
        #expect(try await [a, b] == ["new", "new"])
        #expect(await endpoint.bodies.count == 1)
        let saved = try JSONDecoder().decode(TokenSet.self, from: #require(try store.load(CreoAuth.secretKey)))
        #expect(saved.refreshToken == "r1" && saved.accessToken == "new")
    }

    @Test func revokedRefreshSignsOutButTransientFailureDoesNot() async throws {
        let (revoked, _, store1) = make([(403, #"{"error":"invalid_grant"}"#)], stored: stale)
        await #expect(throws: CreoAuth.Failure.signInRequired) { try await revoked.accessToken() }
        #expect(try store1.load(CreoAuth.secretKey) == nil)
        let (flaky, _, store2) = make([(503, "x")], stored: stale)
        await #expect(throws: CreoAuth.Failure.self) { try await flaky.accessToken() }
        #expect(try store2.load(CreoAuth.secretKey) != nil)
    }

    @Test func signOutDuringRefreshDoesNotResurrectTheToken() async throws {
        let (auth, _, store) = make([(200, #"{"access_token":"new","expires_in":3600}"#)], stored: stale)
        let pending = Task { try await auth.accessToken() }
        try await Task.sleep(for: .milliseconds(10))
        try await auth.signOut()
        await #expect(throws: (any Error).self) { try await pending.value }
        #expect(try store.load(CreoAuth.secretKey) == nil)
        #expect(await !auth.isSignedIn)
    }

    /// 更新が保存まで終わり、待っている側が動き出す前にサインアウトが入る。
    @Test func signOutBetweenRefreshAndItsWaitersWithholdsTheToken() async throws {
        let store = InterruptingStore()
        try store.inner.save(JSONEncoder().encode(stale), for: CreoAuth.secretKey)
        let endpoint = FakeTokenEndpoint([(200, #"{"access_token":"new","expires_in":3600}"#)])
        let auth = CreoAuth(config: .creoID, secrets: store, post: { try await endpoint.post($0) })
        store.onSave.withLock { $0 = { Task(priority: .high) { try await auth.signOut() } } }
        let waiters = (0..<4).map { _ in Task { try await auth.accessToken() } }
        for waiter in waiters { await #expect(throws: (any Error).self) { try await waiter.value } }
        #expect(await !auth.isSignedIn)
    }

    @Test func exchangeEscapesTheFormBody() async throws {
        let (auth, endpoint, _) = make([(200, #"{"access_token":"t","refresh_token":"r","expires_in":60}"#)], stored: nil)
        try await auth.exchange(code: "a+b&c", verifier: "v")
        let body = try #require(await endpoint.bodies.first)
        #expect(body.contains("code=a%2Bb%26c") && body.contains("grant_type=authorization_code") && body.contains("code_verifier=v"))
        #expect(body.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A32800%2Fcallback"))
        #expect(await auth.isSignedIn)
    }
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
