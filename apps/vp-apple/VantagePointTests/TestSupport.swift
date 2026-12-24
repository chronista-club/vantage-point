import Foundation
import os
@testable import VantagePoint

func json(_ text: String) -> JSONValue {
    guard let value = JSONValue(data: Data(text.utf8)) else { fatalError("テストの JSON が不正: \(text)") }
    return value
}

extension ConversationState {
    var assistantTexts: [String] {
        items.compactMap { if case .assistant(let m) = $0.kind { m.text } else { nil } }
    }
    var userTexts: [String] {
        items.compactMap { if case .user(let m) = $0.kind { m.text } else { nil } }
    }
    func prompt(_ id: String) -> PromptCard? {
        for item in items { if case .prompt(let p) = item.kind, p.requestID == id { return p } }
        return nil
    }
}

final class MemorySecretStore: SecretStore {
    private let values = OSAllocatedUnfairLock<[String: Data]>(initialState: [:])
    func load(_ key: String) throws -> Data? { values.withLock { $0[key] } }
    func save(_ data: Data, for key: String) throws { values.withLock { $0[key] = data } }
    func remove(_ key: String) throws { values.withLock { $0[key] = nil } }
}
