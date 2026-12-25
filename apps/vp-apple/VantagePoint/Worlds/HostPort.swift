import CryptoKit
import Foundation
import Network

struct HostPort: Sendable, Hashable, Codable, CustomStringConvertible {
    /// daemon の remote 用 listener。
    static let defaultPort: UInt16 = 32001
    var host: String
    var port: UInt16

    init(host: String, port: UInt16) {
        self.host = host
        self.port = port
    }

    /// `host` / `host:port` / `[v6]:port` / 括弧なしの v6。
    init?(_ text: String, defaultPort: UInt16 = HostPort.defaultPort) {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        var host = text
        var portText: Substring?
        if text.hasPrefix("[") {
            guard let close = text.firstIndex(of: "]") else { return nil }
            host = String(text[text.index(after: text.startIndex)..<close])
            let rest = text[text.index(after: close)...]
            guard IPv6Address(host) != nil, rest.isEmpty || rest.hasPrefix(":") else { return nil }
            if !rest.isEmpty { portText = rest.dropFirst() }
        } else if IPv6Address(text) == nil {
            let parts = text.split(separator: ":", omittingEmptySubsequences: false)
            guard parts.count <= 2 else { return nil }
            host = String(parts[0])
            if parts.count == 2 { portText = parts[1] }
            guard !host.isEmpty, host.utf8.allSatisfy({ c in
                (48...57).contains(c) || (65...90).contains(c) || (97...122).contains(c) || c == 45 || c == 46 || c == 95
            }) else { return nil }
        }
        var port = defaultPort
        if let portText {
            guard let value = UInt16(portText), value > 0 else { return nil }
            port = value
        }
        self.init(host: host, port: port)
    }

    var isLoopback: Bool {
        if host == "localhost" { return true }
        if let v4 = IPv4Address(host) { return v4.rawValue.first == 127 }
        return IPv6Address(host)?.isLoopback ?? false
    }

    var description: String { host.contains(":") ? "[\(host)]:\(port)" : "\(host):\(port)" }
}

/// server leaf 証明書（DER）の SHA-256。表記は小文字 hex 64 文字（daemon の `cert_sha256` と同じ）。
struct CertFingerprint: Sendable, Hashable, Codable {
    let hex: String

    init?(_ text: String) {
        let hex = text.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard hex.utf8.count == 64, hex.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }) else { return nil }
        self.hex = hex
    }

    init(der: Data) {
        hex = SHA256.hash(data: der).map { String(format: "%02x", $0) }.joined()
    }

    /// 目で見比べるための 8 文字区切り。
    var grouped: String {
        stride(from: 0, to: 64, by: 8).map { i in
            let start = hex.index(hex.startIndex, offsetBy: i)
            return String(hex[start..<hex.index(start, offsetBy: 8)])
        }.joined(separator: " ")
    }
}

/// credential を送る前に、相手の証明書をどう扱うか。
enum TrustDecision: Sendable, Equatable {
    case trusted
    case askUser
    case mismatch(expected: CertFingerprint)

    static func decide(presented: CertFingerprint, advertised: CertFingerprint?, saved: CertFingerprint?) -> TrustDecision {
        guard let expected = advertised ?? saved else { return .askUser }
        return presented == expected ? .trusted : .mismatch(expected: expected)
    }
}
