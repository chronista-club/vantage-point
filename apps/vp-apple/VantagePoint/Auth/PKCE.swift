import CryptoKit
import Foundation

/// 登録値の正本は crates/vantage-point/src/commands/auth.rs。
struct OIDCConfig: Sendable {
    var authorizeEndpoint: URL
    var tokenEndpoint: URL
    var userInfoEndpoint: URL
    var clientID: String
    var audience: String
    var scope: String
    /// Auth0 は loopback でも port の完全一致を求める。
    var callbackPort: UInt16
    var redirectURI: String { "http://127.0.0.1:\(callbackPort)/callback" }

    static let creoID = OIDCConfig(
        authorizeEndpoint: URL(string: "https://id.creo-memories.in/authorize")!,
        tokenEndpoint: URL(string: "https://id.creo-memories.in/oauth/token")!,
        userInfoEndpoint: URL(string: "https://id.creo-memories.in/userinfo")!,
        clientID: "KF9BRED9ZVWEI7YDqbncNQ0LhX9QoUYm", audience: "https://hub.chronista.club",
        scope: "openid profile email offline_access", callbackPort: 32800)

    /// Creo のアカウント API 用。1 回の操作にだけ使うので、refresh token は求めない。
    static let creoAccountAPI: OIDCConfig = {
        var config = creoID
        config.audience = "https://id.anycreative.tech"
        config.scope = "openid profile email"
        return config
    }()
}

struct PKCE: Sendable {
    let verifier: String
    var challenge: String { Data(SHA256.hash(data: Data(verifier.utf8))).base64URL }
}

struct AuthorizationRequest: Sendable {
    let url: URL
    let pkce: PKCE
    let state: String

    /// `forceLogin` は、認証側に残っているサインインを使わず、選び直させる。
    /// `loginHint` は入力欄に入るだけで、別の人としてサインインすることもできる。
    static func make(config: OIDCConfig, forceLogin: Bool = false, loginHint: String? = nil) -> AuthorizationRequest {
        let pkce = PKCE(verifier: randomBytes(48).base64URL), state = randomBytes(24).base64URL
        var parts = URLComponents(url: config.authorizeEndpoint, resolvingAgainstBaseURL: false)!
        parts.queryItems = [
            .init(name: "response_type", value: "code"), .init(name: "client_id", value: config.clientID),
            .init(name: "redirect_uri", value: config.redirectURI), .init(name: "scope", value: config.scope),
            .init(name: "audience", value: config.audience), .init(name: "code_challenge", value: pkce.challenge),
            .init(name: "code_challenge_method", value: "S256"), .init(name: "state", value: state),
        ]
        if forceLogin { parts.queryItems?.append(.init(name: "prompt", value: "login")) }
        if let loginHint, !loginHint.isEmpty { parts.queryItems?.append(.init(name: "login_hint", value: loginHint)) }
        return AuthorizationRequest(url: parts.url!, pkce: pkce, state: state)
    }

    private static func randomBytes(_ count: Int) -> Data {
        var rng = SystemRandomNumberGenerator()
        return Data((0..<count).map { _ in UInt8.random(in: .min ... .max, using: &rng) })
    }
}

/// loopback に届いた HTTP request の 1 行目。state が合わないものは、別の誰かの request として無視する。
enum CallbackRequest: Sendable, Equatable {
    case code(String)
    case denied(String)
    case ignored

    static func parse(requestLine: String, state: String) -> CallbackRequest {
        let parts = requestLine.split(separator: " ")
        guard parts.count == 3, parts[0] == "GET", let url = URLComponents(string: String(parts[1])), url.path == "/callback" else { return .ignored }
        func value(_ name: String) -> String? { url.queryItems?.first { $0.name == name }?.value }
        guard value("state") == state else { return .ignored }
        if let error = value("error") { return .denied(error) }
        guard let code = value("code"), !code.isEmpty else { return .ignored }
        return .code(code)
    }
}

extension Data {
    init?(base64URL text: some StringProtocol) {
        let standard = text.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        self.init(base64Encoded: standard + String(repeating: "=", count: (4 - standard.utf8.count % 4) % 4))
    }

    var base64URL: String {
        base64EncodedString().replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "")
    }
}
