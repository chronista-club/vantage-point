import Foundation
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
