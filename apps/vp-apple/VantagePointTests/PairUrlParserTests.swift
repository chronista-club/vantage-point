import Foundation
import Testing
@testable import VantagePoint

@Suite struct PairUrlParserTests {
    static let hex = String(repeating: "0f", count: 32)

    @Test func parsesTheContract() throws {
        let link = try PairLink(url: URL(string: "vp://pair?host=192.168.1.5:32001&cert_sha256=\(Self.hex)&token=pair:s3cret%2Bx&name=%E6%9B%B8%E6%96%8E")!)
        #expect(link.endpoint == HostPort(host: "192.168.1.5", port: 32001))
        #expect(link.fingerprint.hex == Self.hex && link.credential == "pair:s3cret+x" && link.name == "書斎")
    }

    @Test func parsesIPv6AndDefaultsTheName() throws {
        let link = try PairLink(url: URL(string: "vp://pair?host=%5Bfd00::1%5D:32001&cert_sha256=\(Self.hex)&token=pair:x")!)
        #expect(link.endpoint.host == "fd00::1" && link.name == "fd00::1")
    }

    @Test(arguments: [
        "https://pair?host=a:1&cert_sha256=\(hex)&token=pair:x", "vp://other?host=a:1&cert_sha256=\(hex)&token=pair:x",
        "vp://pair?cert_sha256=\(hex)&token=pair:x", "vp://pair?host=a:1&token=pair:x",
        "vp://pair?host=a:1&cert_sha256=12&token=pair:x", "vp://pair?host=a:1&cert_sha256=\(hex)&token=x",
        "vp://pair?host=a:1&cert_sha256=\(hex)&token=pair:", "vp://pair?host=a:1&host=b:1&cert_sha256=\(hex)&token=pair:x",
    ])
    func rejects(text: String) {
        #expect(throws: PairLink.Failure.self) { try PairLink(url: URL(string: text)!) }
    }
}
