import Foundation
import os
import Testing
@testable import VantagePoint

private typealias Failure = AccountDeletionService.Failure

/// 認証の開き方と、削除 API に届いた request を記録する。
private final class Recorder: Sendable {
    struct Opened: Equatable { var ephemeral: Bool, loginHint: String? }
    let opened = OSAllocatedUnfairLock<[Opened]>(initialState: [])
    let requests = OSAllocatedUnfairLock<[URLRequest]>(initialState: [])

    func service(sub: String?, status: Int = 200, body: String = accepted) -> AccountDeletionService {
        service(sub: sub, replies: [(status, body)])
    }

    /// 届いた順に返す。足りなければ 599。
    func service(sub: String?, replies: [(Int, String)]) -> AccountDeletionService {
        AccountDeletionService(
            authorize: { ephemeral, hint in
                self.opened.withLock { $0.append(Opened(ephemeral: ephemeral, loginHint: hint)) }
                return OneShotAuthResult(accessToken: "once", sub: sub)
            },
            post: { request in
                let i = self.requests.withLock { $0.append(request); return $0.count - 1 }
                let (status, body) = i < replies.count ? replies[i] : (599, "")
                return (Data(body.utf8), status)
            })
    }

    var openedList: [Opened] { opened.withLock { $0 } }
    var requestList: [URLRequest] { requests.withLock { $0 } }
    var calls: [String] { requestList.map { "\($0.httpMethod ?? "") \($0.url?.path ?? "")" } }
}

private let accepted = #"{"status":"deletion_pending","requestedAt":"2026-12-25T00:00:00.000Z","deleteAfter":"2027-01-24T00:00:00.000Z","renewal":"none"}"#

private func known(_ sub: String) -> CreoAccount {
    var account = CreoAccount(id: sub)
    (account.sub, account.email) = (sub, "\(sub)@example.com")
    return account
}

@Suite struct AccountDeletionTests {
    private let recorder = Recorder()

    @Test(arguments: [("a@example.com", "a@example.com"), ("", nil), (nil, nil)] as [(String?, String?)])
    func loginHintIsAddedOnlyWhenPresent(hint: String?, expected: String?) throws {
        let url = AuthorizationRequest.make(config: .creoAccountAPI, loginHint: hint).url
        let items = try #require(URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems)
        #expect(items.first { $0.name == "login_hint" }?.value == expected)
        #expect(items.first { $0.name == "audience" }?.value == "https://id.anycreative.tech")
        #expect(items.first { $0.name == "scope" }?.value == "openid profile email")
    }

    @Test func matchingAccountIsDeleted() async throws {
        let (sub, result) = try await recorder.service(sub: "a").delete(known("a"), forceLogin: false)
        #expect(sub == "a" && result.deleteAfterDate == Date(timeIntervalSince1970: 1_800_748_800))
        #expect(recorder.openedList == [.init(ephemeral: false, loginHint: "a@example.com")])
        let request = try #require(recorder.requestList.first)
        #expect(recorder.requestList.count == 1 && request.httpMethod == "POST")
        #expect(request.url?.absoluteString == "https://app.creo-memories.in/api/account/deletion")
        #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer once")
        #expect(request.value(forHTTPHeaderField: "Content-Type") == "application/json")
        #expect(request.httpBody == Data("{}".utf8))
    }

    @Test(arguments: [("b", Failure.differentAccount), (nil, .unknownAccount)] as [(String?, AccountDeletionService.Failure)])
    func anotherOrUnknownAccountIsNeverDeleted(returned: String?, failure: AccountDeletionService.Failure) async {
        await #expect(throws: failure) { try await recorder.service(sub: returned).delete(known("a"), forceLogin: false) }
        #expect(recorder.requestList.isEmpty)
    }

    /// 同じ人の保存済みの token を、1 回だけの token で上書きしない。
    @Test func oneShotTokenIsNeverStored() async throws {
        let keychain = KeychainStore(), id = FakeCreoID(), keys = [CreoAuth.indexKey, CreoAuth.tokenKey("a")]
        // 試す端末に本物のサインインがあれば、元に戻す。
        let saved = try keys.map { try keychain.load($0) }
        defer { for (key, data) in zip(keys, saved) { if let data { try? keychain.save(data, for: key) } else { try? keychain.remove(key) } } }
        for key in keys { try keychain.remove(key) }
        let result = try await OneShotAuthResult.exchange(config: .creoAccountAPI, code: "a", verifier: "v", post: { try await id.post($0) })
        #expect(result.sub == "a" && !result.accessToken.isEmpty)
        for key in keys { #expect(try keychain.load(key) == nil) }
    }

    @Test func retryAfterAMismatchAsksForAFreshLogin() async throws {
        _ = try await recorder.service(sub: "a").delete(known("a"), forceLogin: true)
        #expect(recorder.openedList == [.init(ephemeral: true, loginHint: "a@example.com")])
    }

    @Test func unresolvedAccountRequiresAFreshLoginAndAnIdentity() async throws {
        await #expect(throws: Failure.unknownAccount) { try await recorder.service(sub: nil).delete(CreoAccount(id: "local:legacy"), forceLogin: false) }
        #expect(recorder.openedList == [.init(ephemeral: true, loginHint: nil)] && recorder.requestList.isEmpty)
        let (sub, _) = try await recorder.service(sub: "a").delete(CreoAccount(id: "local:legacy"), forceLogin: false)
        #expect(sub == "a" && recorder.requestList.count == 1)
    }

    @Test(arguments: [
        (200, #"{"status":"deletion_pending","deleteAfter":null,"renewal":"failed"}"#, Failure.renewalNotStopped),
        (200, #"{"status":"active"}"#, .unconfirmed), (200, "<html>", .unconfirmed),
        (500, "x", .server(500)),
    ] as [(Int, String, AccountDeletionService.Failure)])
    func otherRepliesAreFailures(status: Int, body: String, failure: AccountDeletionService.Failure) async {
        await #expect(throws: failure) { try await recorder.service(sub: "a", status: status, body: body).delete(known("a"), forceLogin: false) }
        #expect(recorder.requestList.count == 1)
    }

    /// VP だけを使ってきた人は、Creo Memories にまだ登録が無い。
    @Test func unregisteredAccountIsRegisteredThenDeleted() async throws {
        _ = try await recorder.service(sub: "a", replies: [(401, "Account not found"), (200, "{}"), (200, accepted)]).delete(known("a"), forceLogin: false)
        #expect(recorder.calls == ["POST /api/account/deletion", "GET /api/app-settings/creo/sidebar", "POST /api/account/deletion"])
        #expect(recorder.requestList.allSatisfy { $0.value(forHTTPHeaderField: "Authorization") == "Bearer once" })
    }

    @Test(arguments: [403, 401, 404, 503]) func failedRegistrationIsNotRetried(status: Int) async {
        await #expect(throws: Failure.notRecognized) {
            try await recorder.service(sub: "a", replies: [(401, "x"), (status, "x"), (200, accepted)]).delete(known("a"), forceLogin: false)
        }
        #expect(recorder.requestList.count == 2)
    }

    @Test func deletionIsRetriedOnlyOnce() async {
        await #expect(throws: Failure.notRecognized) {
            try await recorder.service(sub: "a", replies: [(401, "x"), (200, "{}"), (401, "x"), (200, "{}")]).delete(known("a"), forceLogin: false)
        }
        #expect(recorder.requestList.count == 3)
    }

    @Test func lostReplyIsReportedAsUnconfirmed() async {
        var service = recorder.service(sub: "a")
        service.post = { _ in throw URLError(.timedOut) }
        await #expect(throws: Failure.unconfirmed) { try await service.delete(known("a"), forceLogin: false) }
    }
}

@MainActor
@Suite struct AccountDeletionStoreTests {
    private let id = FakeCreoID(), recorder = Recorder()

    private func store(_ auth: CreoAuth, _ secrets: MemorySecretStore, _ deletion: AccountDeletionService) async -> CockpitStore {
        let store = CockpitStore(secrets: secrets, defaults: UserDefaults(suiteName: "t-\(UUID())")!, auth: auth, deletion: deletion, discoverWorlds: { _, _ in [] })
        await store.bootstrap()
        return store
    }

    /// a と b がいて、b が選ばれている。
    private func signedIn(_ deletion: AccountDeletionService) async throws -> CockpitStore {
        let secrets = MemorySecretStore()
        let auth = CreoAuth(config: .creoID, secrets: secrets, post: { [id] in try await id.post($0) })
        for who in ["a", "b"] { try await auth.exchange(code: who, verifier: "v") }
        return await store(auth, secrets, deletion)
    }

    @Test func onlyTheDeletedAccountIsSignedOut() async throws {
        let store = try await signedIn(recorder.service(sub: "b"))
        _ = try await store.deleteAccount(#require(store.activeAccount))
        #expect(store.savedAccounts.map(\.id) == ["a"] && store.activeAccountID == "a")
    }

    @Test func failureKeepsEveryoneSignedIn() async throws {
        let store = try await signedIn(recorder.service(sub: "a"))
        let active = try #require(store.activeAccount)
        await #expect(throws: Failure.differentAccount) { try await store.deleteAccount(active) }
        #expect(store.savedAccounts.map(\.id) == ["a", "b"] && store.activeAccountID == "b" && recorder.requestList.isEmpty)
        // Safari に残った a のサインインを、次は使わせない。
        await #expect(throws: Failure.differentAccount) { try await store.deleteAccount(active) }
        #expect(recorder.openedList.map(\.ephemeral) == [false, true])
    }

    /// 誰か分からない枠から消した本人が、別の枠にもサインインしていた。
    @Test func deletingFromAnUnresolvedEntryAlsoSignsOutTheSamePerson() async throws {
        let secrets = MemorySecretStore()
        try secrets.save(JSONEncoder().encode(TokenSet(accessToken: "a-old", refreshToken: "a-r")), for: CreoAuth.legacyKey)
        let auth = CreoAuth(config: .creoID, secrets: secrets, post: { [id] in try await id.post($0) })
        let old = try #require(await auth.accounts.activeID)
        for who in ["a", "b"] { try await auth.exchange(code: who, verifier: "v") }
        try await auth.switchAccount(id: old)
        await id.setUserInfo(false)
        let store = await store(auth, secrets, recorder.service(sub: "a"))
        let active = try #require(store.activeAccount)
        #expect(active.sub == nil)
        _ = try await store.deleteAccount(active)
        #expect(store.savedAccounts.map(\.id) == ["b"])
    }
}
