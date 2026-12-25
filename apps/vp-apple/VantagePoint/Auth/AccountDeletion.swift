import Foundation

/// `POST /api/account/deletion` の応答。契約の正本は creo-memories の `routes/account-deletion.ts`。
struct AccountDeletionResult: Sendable, Codable, Equatable {
    var status: String
    var deleteAfter: String?
    /// 定期購入の自動更新を止めた結果。`failed` でも、削除の申請自体は受け付けられている。
    var renewal: String?

    var deleteAfterDate: Date? {
        deleteAfter.flatMap { try? Date($0, strategy: Date.ISO8601FormatStyle(includingFractionalSeconds: true)) }
    }
}

/// Creo ID の削除を申請する。認証した人が、画面で選んだ人だと確かめるまで、API を呼ばない。
struct AccountDeletionService: Sendable {
    enum Failure: Error, Equatable, LocalizedError {
        case differentAccount
        case unknownAccount
        case renewalNotStopped
        case notRecognized
        case server(Int)
        case unconfirmed

        var errorDescription: String? {
            switch self {
            case .differentAccount: "選択中のアカウントと異なるアカウントで認証されたため、削除を中止しました。もう一度押すと、サインインし直せます。"
            case .unknownAccount: "どのアカウントで認証されたか確認できなかったため、削除を中止しました。少し待って再試行してください。"
            case .renewalNotStopped: "削除の申請は受け付けましたが、定期購入の自動更新を止められませんでした。もう一度「アカウントを削除」を押してください。"
            case .notRecognized: "このアカウントを確認できず、削除を申請できませんでした。再試行しても続く場合は、この画面のお問い合わせ先へお知らせください。"
            case .server(let status): "削除を申請できませんでした。少し待って再試行してください（HTTP \(status)）"
            case .unconfirmed: "申請が届いたか確認できませんでした。もう一度「アカウントを削除」を押してください。二重に申請しても問題ありません。"
            }
        }
    }

    /// (ephemeral, loginHint)
    typealias Authorize = @MainActor @Sendable (Bool, String?) async throws -> OneShotAuthResult
    static let endpoint = URL(string: "https://app.creo-memories.in/api/account/deletion")!
    /// 認証の要る API ならどれでもよい。初めて呼ばれた時に、サーバーが利用者を登録する。応答の中身は使わない。
    static let registration = URL(string: "https://app.creo-memories.in/api/app-settings/creo/sidebar")!

    let authorize: Authorize
    var post: CreoAuth.Post = CreoAuth.urlSessionPost

    /// `forceLogin` は、認証側に残っているサインインを使わせない。別の人が残っていると、何度試しても一致しないため。
    /// 戻り値の `sub` は、削除を申請した本人。
    func delete(_ account: CreoAccount, forceLogin: Bool) async throws -> (sub: String, result: AccountDeletionResult) {
        let grant = try await authorize(forceLogin || account.sub == nil, account.email)
        guard let sub = grant.sub else { throw Failure.unknownAccount }
        if let expected = account.sub, expected != sub { throw Failure.differentAccount }

        var (data, status) = try await send("POST", Self.endpoint, grant.accessToken)
        if status == 401 {
            // VP だけを使ってきた人は、Creo Memories にまだ登録が無く、削除の口はそれを断る。
            // 登録は、認証の要る通常の API を呼ぶと済む。
            guard try await send("GET", Self.registration, grant.accessToken).1 == 200 else { throw Failure.notRecognized }
            (data, status) = try await send("POST", Self.endpoint, grant.accessToken)
        }
        switch status {
        case 200: break
        case 401: throw Failure.notRecognized
        default: throw Failure.server(status)
        }
        guard let result = try? JSONDecoder().decode(AccountDeletionResult.self, from: data), result.status == "deletion_pending" else {
            throw Failure.unconfirmed
        }
        if result.renewal == "failed" { throw Failure.renewalNotStopped }
        return (sub, result)
    }

    private func send(_ method: String, _ url: URL, _ accessToken: String) async throws -> (Data, Int) {
        var request = URLRequest(url: url, timeoutInterval: 30)
        request.httpMethod = method
        request.setValue("Bearer \(accessToken)", forHTTPHeaderField: "Authorization")
        if method == "POST" {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = Data("{}".utf8)
        }
        do { return try await post(request) } catch is URLError { throw Failure.unconfirmed }
    }
}
