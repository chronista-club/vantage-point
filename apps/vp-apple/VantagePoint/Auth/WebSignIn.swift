import AuthenticationServices
import UIKit

struct OneShotAuthResult: Sendable {
    var accessToken: String
    /// 誰として認証したか。確かめられなければ nil。
    var sub: String?

    /// 使い捨ての `CreoAuth` で受けるので、端末には何も残らない。
    static func exchange(config: OIDCConfig, code: String, verifier: String, post: @escaping CreoAuth.Post = CreoAuth.urlSessionPost) async throws -> Self {
        let once = CreoAuth(config: config, secrets: DiscardingSecretStore(), post: post)
        try await once.exchange(code: code, verifier: verifier)
        return Self(accessToken: try await once.accessToken(), sub: await once.accounts.saved.first?.sub)
    }
}

/// 認証シートと loopback の受け口を 1 回のサインインとして束ねる。
@MainActor
final class WebSignIn: NSObject, ASWebAuthenticationPresentationContextProviding {
    struct CannotPresent: Error, LocalizedError {
        var errorDescription: String? { "認証画面を開けませんでした。" }
    }

    /// `ephemeral` は Safari の Cookie を使わない。前と違う Creo ID を選ぶ時に使う。
    func run(config: OIDCConfig, auth: CreoAuth, ephemeral: Bool = false) async throws {
        let (code, verifier) = try await authorize(config: config, ephemeral: ephemeral, loginHint: nil)
        try await auth.exchange(code: code, verifier: verifier)
    }

    /// 1 回の操作にだけ使う token を得る。保存済みのサインインには触れない。
    func authorizeOnce(config: OIDCConfig, ephemeral: Bool, loginHint: String?) async throws -> OneShotAuthResult {
        let (code, verifier) = try await authorize(config: config, ephemeral: ephemeral, loginHint: loginHint)
        return try await .exchange(config: config, code: code, verifier: verifier)
    }

    private func authorize(config: OIDCConfig, ephemeral: Bool, loginHint: String?) async throws -> (code: String, verifier: String) {
        let request = AuthorizationRequest.make(config: config, forceLogin: ephemeral, loginHint: loginHint)
        let server = try await LoopbackCallbackServer.start(port: config.callbackPort, state: request.state)
        // callback は loopback で受けるので custom scheme は使わない。閉じた時の通知だけを受け取る。
        let session = ASWebAuthenticationSession(url: request.url, callbackURLScheme: nil) { @Sendable _, _ in
            Task { await server.stop() }
        }
        session.presentationContextProvider = self
        session.prefersEphemeralWebBrowserSession = ephemeral
        defer { session.cancel() }
        guard session.start() else {
            await server.stop()
            throw CannotPresent()
        }
        let code: String
        do {
            code = try await server.waitForCode()
        } catch {
            await server.stop()
            throw error
        }
        await server.stop()
        return (code, request.pkce.verifier)
    }

    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let scene = scenes.first { $0.activationState == .foregroundActive } ?? scenes.first
        return scene?.keyWindow ?? scene.map(ASPresentationAnchor.init(windowScene:)) ?? ASPresentationAnchor()
    }
}
