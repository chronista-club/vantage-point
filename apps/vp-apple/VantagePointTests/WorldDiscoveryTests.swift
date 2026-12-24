import Foundation
import Testing
@testable import VantagePoint

@Suite struct WorldDiscoveryTests {
    @Test func keepsOnlyMyReachableWorldsNewestPerHandle() {
        let worlds = WorldDiscovery.worlds(from: json(#"""
        {"nodes":[
          {"node_id":"nd_disco","handle":"vp-disco","name":"VP discovery (transient)","endpoints":[],"connected":false,"registered_at":"2026-08-29T00:00:00Z","audience":null},
          {"node_id":"old","handle":"win","name":"Win","endpoints":["[2001:db8::1]:32000"],"connected":false,"registered_at":"2026-12-09T00:00:00Z","audience":null},
          {"node_id":"new","handle":"win","name":"Win","endpoints":["[2001:db8::2]:32000"],"connected":false,"registered_at":"2026-12-18T00:00:00Z","audience":null},
          {"node_id":"mac","handle":"mac","name":"Mac","endpoints":["192.168.1.5:32001","bad host"],"connected":true,"registered_at":"2026-12-01T00:00:00Z","audience":null,"cert_sha256":"\#(String(repeating: "ab", count: 32))"},
          {"node_id":"evil","handle":"evil","name":"他人の公開 node","endpoints":["203.0.113.9:32001"],"connected":true,"registered_at":"2026-12-24T00:00:00Z"}
        ]}
        """#))
        #expect(worlds.map(\.id) == ["mac", "new"], "他人の node（audience 無し）には token を送らないので出さない")
        #expect(worlds[0].isOnline && worlds[0].certSHA256?.hex == String(repeating: "ab", count: 32))
        #expect(worlds[0].endpoints == [HostPort(host: "192.168.1.5", port: 32001)])
    }

    private func endpoints(handle: String, _ advertised: [String], mine: Bool = true) -> [String]? {
        let node: JSONValue = .object([
            "node_id": "n", "handle": .string(handle), "endpoints": .array(advertised.map { .string($0) }),
        ].merging(mine ? ["audience": .null] : [:]) { $1 })
        return WorldDiscovery.worlds(from: ["nodes": .array([node])]).first?.endpoints.map(\.description)
    }

    /// Mac は LAN の住所を Hub に載せないので、同じ LAN にいる時のために mDNS の名前を最後に試す。
    @Test func localHandleIsTriedAfterEveryAdvertisedEndpoint() {
        #expect(endpoints(handle: "mito-mba.local", ["[2001:db8::1]:32005", "203.0.113.9:32006"])
            == ["[2001:db8::1]:32005", "203.0.113.9:32006", "mito-mba.local:32005"])
        #expect(endpoints(handle: "Mito-MBA.LOCAL", ["[2001:db8::1]:32001"]) == ["[2001:db8::1]:32001", "Mito-MBA.LOCAL:32001"])
        #expect(endpoints(handle: "mac.local", []) == ["mac.local:32001"])
        #expect(endpoints(handle: "mac.local", ["Mac.Local:32001"]) == ["Mac.Local:32001"], "同じ住所を二度試さない")
    }

    @Test(arguments: ["mac", "mac.local.example", ".local", "a b.local", "evil:1.local", "user@mac.local"])
    func otherHandlesAddNothing(handle: String) {
        #expect(endpoints(handle: handle, []) == nil)
        #expect(endpoints(handle: handle, ["192.168.1.5:32001"]) == ["192.168.1.5:32001"])
    }

    @Test func someoneElsesLocalNodeStaysOut() {
        #expect(endpoints(handle: "mac.local", [], mine: false) == nil)
        #expect(endpoints(handle: "mac.local", ["192.168.1.5:32001"], mine: false) == nil)
    }

    /// Mac の `~/.config/vp/config.kdl` の hub-addr と同じ番号。
    @Test func hubAddressMatchesTheMac() { #expect(HubDirectory.defaultAddress.description == "hub.chronista.club:12879") }

    @Test(arguments: [
        ("192.168.1.5:32001", "192.168.1.5", 32001), ("[::1]:32000", "::1", 32000), ("[fd00::1]", "fd00::1", 32001),
        ("mac.local", "mac.local", 32001), (" mac.tail.ts.net:9 ", "mac.tail.ts.net", 9), ("fd00::1", "fd00::1", 32001),
    ])
    func parsesHostPort(text: String, host: String, port: Int) {
        #expect(HostPort(text) == HostPort(host: host, port: UInt16(port)))
    }

    @Test(arguments: ["", ":1", "a:0", "a:70000", "[::1", "a b:1", "http://x:1", "a/b", "user@h:1", "[::1]x"])
    func rejectsBadHostPort(text: String) { #expect(HostPort(text) == nil) }

    @Test func hubDefaultsToItsOwnPort() {
        #expect(HostPort("hub.example", defaultPort: 443)?.port == 443 && HostPort("hub.example:8443", defaultPort: 443)?.port == 8443)
    }

    @Test func loopback() {
        #expect(HostPort("127.0.0.1:1")?.isLoopback == true && HostPort("[::1]:1")?.isLoopback == true)
        #expect(HostPort("127.evil.example:1")?.isLoopback == false && HostPort("192.168.0.1:1")?.isLoopback == false)
    }

    @Test func fingerprint() {
        #expect(CertFingerprint(String(repeating: "AB", count: 32))?.hex == String(repeating: "ab", count: 32))
        #expect(CertFingerprint("abc") == nil && CertFingerprint(String(repeating: "zz", count: 32)) == nil)
        #expect(CertFingerprint(der: Data("abc".utf8)).hex == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    }
}

@Suite struct TrustDecisionTests {
    let a = CertFingerprint(String(repeating: "aa", count: 32))!, b = CertFingerprint(String(repeating: "bb", count: 32))!

    @Test func advertisedPinWinsThenSavedThenAsk() {
        #expect(TrustDecision.decide(presented: a, advertised: a, saved: b) == .trusted)
        #expect(TrustDecision.decide(presented: b, advertised: a, saved: b) == .mismatch(expected: a))
        #expect(TrustDecision.decide(presented: a, advertised: nil, saved: a) == .trusted)
        #expect(TrustDecision.decide(presented: b, advertised: nil, saved: a) == .mismatch(expected: a))
        #expect(TrustDecision.decide(presented: a, advertised: nil, saved: nil) == .askUser)
    }
}
