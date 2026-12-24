import Foundation
import UnisonClient

/// Hub から自分の World を引く。Hub は公開 server なので、OS の証明書検証を必ず通す。
enum HubDirectory {
    static let defaultAddress = HostPort(host: "hub.chronista.club", port: 12879)

    static func discover(hub: HostPort, accessToken: String) async throws -> [World] {
        do {
            let conn = try await UnisonClient.connect(to: .host(hub.host, port: hub.port), trust: .system, credential: Array(accessToken.utf8))
            do {
                let reply = try await conn.call(channel: "nodes", "Discover", [:])
                await conn.disconnect()
                return WorldDiscovery.worlds(from: reply)
            } catch {
                await conn.disconnect()
                throw error
            }
        } catch let error as UnisonError {
            throw SessionError.refused("Hub に接続できません: \(error.shortText)")
        }
    }
}
