import Foundation
import Network
import Security
import UnisonClient

/// 相手の leaf 証明書だけを見る。必ず検証失敗で終わらせるので、接続は成立せず、何も送らない。
/// UnisonClient の `.pinned` が DER の全文を求めるため、指紋（hex64）との橋渡しに使う。
enum CertificateProbe {
    static func leafDER(of endpoint: HostPort, timeout: Duration = .seconds(5)) async throws -> Data {
        let (results, sink) = AsyncStream<Data?>.makeStream()
        let quic = NWProtocolQUIC.Options(alpn: ["unison"])
        let queue = DispatchQueue(label: "tech.anycreative.vp.probe")
        sec_protocol_options_set_verify_block(quic.securityProtocolOptions, { _, trustRef, complete in
            let trust = sec_trust_copy_ref(trustRef).takeRetainedValue()
            let leaf = (SecTrustCopyCertificateChain(trust) as? [SecCertificate])?.first
            sink.yield(leaf.map { SecCertificateCopyData($0) as Data })
            complete(false)
        }, queue)
        let conn = NWConnection(host: NWEndpoint.Host(endpoint.host), port: NWEndpoint.Port(rawValue: endpoint.port)!, using: NWParameters(quic: quic))
        conn.stateUpdateHandler = { state in
            // `.waiting` は経路がまだ無い時にも出るので、期限まで待つ。
            if case .failed = state { sink.yield(nil) }
        }
        let deadline = Task {
            try await Task.sleep(for: timeout)
            sink.yield(nil)
        }
        defer {
            deadline.cancel()
            conn.stateUpdateHandler = nil
            conn.cancel()
        }
        conn.start(queue: queue)
        for await der in results {
            guard let der else { break }
            return der
        }
        try Task.checkCancellation()
        throw UnisonError.timeout
    }
}
