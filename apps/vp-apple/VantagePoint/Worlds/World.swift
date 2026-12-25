import Foundation

/// 接続先の Mac（daemon 1 つ）。
struct World: Sendable, Hashable, Codable, Identifiable {
    enum Credential: String, Sendable, Codable { case creoID, pairing }
    var id: String
    var name: String
    var endpoints: [HostPort]
    /// 接続先から事前に知らされた指紋（Hub または pair URL）。
    var certSHA256: CertFingerprint?
    var credential: Credential
    var isOnline = true

    var pinKey: String { "cert-pin.\(id)" }
    var pairSecretKey: String { "pair-secret.\(id)" }
}

enum WorldDiscovery {
    /// Hub の Discover は、他人の公開 node も返す。自分の node にだけ `audience` の key が付く。
    /// 他人の Mac に自分の token を送らないよう、key の無いものは落とす。
    static func worlds(from reply: JSONValue) -> [World] {
        struct Candidate { var world: World; var handle: String; var registeredAt: String }
        var newest: [String: Candidate] = [:]
        for node in reply["nodes"]?.array ?? [] {
            guard node["audience"] != nil, let handle = node["handle"]?.string, !handle.isEmpty else { continue }
            let endpoints = (node["endpoints"]?.array ?? []).compactMap(\.string).compactMap { HostPort($0) }
                .appendingLocalName(handle)
            guard !endpoints.isEmpty else { continue }
            let nodeID = node["node_id"]?.string.flatMap { $0.isEmpty ? nil : $0 }
            let candidate = Candidate(
                world: World(id: nodeID ?? "handle:\(handle)", name: node["name"]?.string ?? handle, endpoints: endpoints,
                             certSHA256: node["cert_sha256"]?.string.flatMap(CertFingerprint.init),
                             credential: .creoID, isOnline: node["connected"]?.bool ?? false),
                handle: handle, registeredAt: node["registered_at"]?.string ?? "")
            if let old = newest[handle], (old.world.isOnline ? 1 : 0, old.registeredAt) >= (candidate.world.isOnline ? 1 : 0, candidate.registeredAt) { continue }
            newest[handle] = candidate
        }
        return newest.values.map(\.world).sorted { ($0.isOnline ? 0 : 1, $0.name, $0.id) < ($1.isOnline ? 0 : 1, $1.name, $1.id) }
    }
}

private extension [HostPort] {
    /// Mac は LAN の住所を Hub に載せない。handle が mDNS の名前（`….local`）なら、同じ LAN にいる時のために最後に試す。
    /// 名前は誰でも名乗れるが、credential を送る前に証明書を照合するのは、ほかの住所と同じ。
    func appendingLocalName(_ handle: String) -> [HostPort] {
        guard handle.lowercased().hasSuffix(".local"), !handle.hasPrefix("."),
              let local = HostPort("\(handle):\(first?.port ?? HostPort.defaultPort)"),
              !contains(where: { $0.port == local.port && $0.host.lowercased() == local.host.lowercased() }) else { return self }
        return self + [local]
    }
}

/// `vp://pair?host=…&cert_sha256=…&token=pair:…&name=…`
struct PairLink: Sendable, Equatable, Identifiable {
    enum Failure: Error, Equatable { case notPairLink, duplicated(String), invalid(String) }
    var endpoint: HostPort
    var fingerprint: CertFingerprint
    /// `pair:` を含む、そのまま送る形。
    var credential: String
    var name: String
    var id: String { fingerprint.hex }

    init(url: URL) throws(Failure) {
        guard url.scheme?.lowercased() == "vp", url.host()?.lowercased() == "pair",
              let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems else { throw .notPairLink }
        var values: [String: String] = [:]
        for item in items {
            guard values[item.name] == nil else { throw .duplicated(item.name) }
            values[item.name] = item.value ?? ""
        }
        guard let endpoint = values["host"].flatMap({ HostPort($0) }) else { throw .invalid("host") }
        guard let fingerprint = values["cert_sha256"].flatMap(CertFingerprint.init) else { throw .invalid("cert_sha256") }
        guard let token = values["token"], token.hasPrefix("pair:"), token.count > 5 else { throw .invalid("token") }
        self.endpoint = endpoint
        self.fingerprint = fingerprint
        credential = token
        name = values["name"].flatMap { $0.isEmpty ? nil : String($0.prefix(60)) } ?? endpoint.host
    }

    var world: World {
        World(id: "pair:\(fingerprint.hex)", name: name, endpoints: [endpoint], certSHA256: fingerprint, credential: .pairing)
    }
}
