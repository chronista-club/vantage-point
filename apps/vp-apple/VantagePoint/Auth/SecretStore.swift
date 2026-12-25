import Foundation
import Security

protocol SecretStore: Sendable {
    func load(_ key: String) throws -> Data?
    func save(_ data: Data, for key: String) throws
    func remove(_ key: String) throws
}

/// token・ペアリングの秘密・承認した証明書の指紋。端末の外（iCloud・backup の復元先）へは出さない。
struct KeychainStore: SecretStore {
    struct Failure: Error, LocalizedError {
        let status: OSStatus
        var errorDescription: String? { "Keychain を使えませんでした（\(status)）" }
    }

    private func query(_ key: String) -> [CFString: Any] {
        [kSecClass: kSecClassGenericPassword, kSecAttrService: "tech.anycreative.vp", kSecAttrAccount: key]
    }

    func load(_ key: String) throws -> Data? {
        var q = query(key)
        q[kSecReturnData] = true
        var out: CFTypeRef?
        let status = SecItemCopyMatching(q as CFDictionary, &out)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess else { throw Failure(status: status) }
        return out as? Data
    }

    func save(_ data: Data, for key: String) throws {
        let values: [CFString: Any] = [kSecValueData: data, kSecAttrAccessible: kSecAttrAccessibleWhenUnlockedThisDeviceOnly]
        var status = SecItemUpdate(query(key) as CFDictionary, values as CFDictionary)
        if status == errSecItemNotFound {
            status = SecItemAdd(query(key).merging(values) { $1 } as CFDictionary, nil)
        }
        guard status == errSecSuccess else { throw Failure(status: status) }
    }

    func remove(_ key: String) throws {
        let status = SecItemDelete(query(key) as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else { throw Failure(status: status) }
    }
}

/// 何も残さない。1 回だけ使う token のためのもの。
struct DiscardingSecretStore: SecretStore {
    func load(_ key: String) throws -> Data? { nil }
    func save(_ data: Data, for key: String) throws {}
    func remove(_ key: String) throws {}
}
