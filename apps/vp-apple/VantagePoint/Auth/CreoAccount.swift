import Foundation

/// サインイン済みの Creo ID。画面に出す分だけを持ち、token は含まない。
struct CreoAccount: Sendable, Codable, Equatable, Identifiable {
    /// `sub`。まだ分からない間は、この端末だけの仮の id。
    var id: String
    var sub: String?
    var email: String?
    var name: String?

    var label: String { email ?? name ?? "Creo ID" }

    init(id: String) { self.id = id }

    init(profile: CreoProfile) {
        self.init(id: profile.sub)
        adopt(profile)
    }

    mutating func adopt(_ profile: CreoProfile) {
        id = profile.sub
        sub = profile.sub
        email = profile.email ?? email
        name = profile.name ?? name
    }
}

/// 誰のサインインかを見分けて画面に出すための値。権限の判断には使わない。
struct CreoProfile: Sendable, Equatable {
    var sub: String
    var email: String?
    var name: String?

    /// `/userinfo` の応答、または id_token の中身。
    init?(claims: JSONValue) {
        guard let sub = claims["sub"]?.string, !sub.isEmpty else { return nil }
        self.sub = sub
        email = claims["email"]?.string.flatMap { $0.isEmpty ? nil : $0 }
        name = claims["name"]?.string.flatMap { $0.isEmpty ? nil : $0 }
    }

    /// 署名は確かめない。token endpoint から TLS で直接受け取ったものだけを渡すこと。
    init?(idToken: String) {
        let parts = idToken.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 3, let payload = Data(base64URL: parts[1]), let claims = JSONValue(data: payload) else { return nil }
        self.init(claims: claims)
    }
}
