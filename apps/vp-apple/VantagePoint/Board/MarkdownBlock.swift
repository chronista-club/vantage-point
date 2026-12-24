import Foundation

/// 会話と Board の Markdown を、画面に積む塊へ分ける。文字の装飾は AttributedString に任せる。
enum MarkdownBlock: Sendable, Equatable {
    case heading(Int, String)
    case paragraph(String)
    case bullet(String, depth: Int)
    case numbered(String, String, depth: Int)
    case quote(String)
    case code(String)
    case table([[String]])
    case rule

    static func parse(_ text: String) -> [MarkdownBlock] {
        var blocks: [MarkdownBlock] = [], paragraph: [String] = [], quote: [String] = []
        func flush() {
            if !paragraph.isEmpty { blocks.append(.paragraph(paragraph.joined(separator: "\n"))) }
            if !quote.isEmpty { blocks.append(.quote(quote.joined(separator: "\n"))) }
            paragraph = []
            quote = []
        }
        let lines = text.replacingOccurrences(of: "\r\n", with: "\n").split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        var i = 0
        while i < lines.count {
            let line = lines[i], trimmed = line.trimmingCharacters(in: .whitespaces)
            i += 1
            if trimmed.hasPrefix("```") {
                flush()
                var code: [String] = []
                // 閉じる前（応答の途中）でも code として見せる。
                while i < lines.count, !lines[i].trimmingCharacters(in: .whitespaces).hasPrefix("```") {
                    code.append(lines[i])
                    i += 1
                }
                i += 1
                blocks.append(.code(code.joined(separator: "\n")))
            } else if trimmed.isEmpty {
                flush()
            } else if trimmed.hasPrefix(">") {
                if !paragraph.isEmpty { flush() }
                quote.append(trimmed.dropFirst().trimmingCharacters(in: .whitespaces))
            } else if let m = trimmed.wholeMatch(of: /(#{1,6})\s+(.+)/) {
                flush()
                blocks.append(.heading(m.1.count, String(m.2)))
            } else if trimmed.wholeMatch(of: /(-\s*){3,}|(\*\s*){3,}/) != nil {
                flush()
                blocks.append(.rule)
            } else if let m = trimmed.wholeMatch(of: /[-*+]\s+(.+)/) {
                flush()
                blocks.append(.bullet(String(m.1), depth: depth(line)))
            } else if let m = trimmed.wholeMatch(of: /(\d{1,9})[.)]\s+(.+)/) {
                flush()
                blocks.append(.numbered(String(m.1), String(m.2), depth: depth(line)))
            } else if trimmed.hasPrefix("|"), i < lines.count, isTableRule(lines[i]) {
                flush()
                var rows = [cells(trimmed)]
                i += 1
                while i < lines.count, lines[i].trimmingCharacters(in: .whitespaces).hasPrefix("|") {
                    rows.append(cells(lines[i]))
                    i += 1
                }
                blocks.append(.table(rows))
            } else {
                if !quote.isEmpty { flush() }
                paragraph.append(line)
            }
        }
        flush()
        return blocks
    }

    private static func depth(_ line: String) -> Int {
        min(4, line.prefix { $0 == " " || $0 == "\t" }.reduce(0) { $0 + ($1 == "\t" ? 2 : 1) } / 2)
    }

    private static func isTableRule(_ line: String) -> Bool {
        line.trimmingCharacters(in: .whitespaces).wholeMatch(of: /\|(\s*:?-+:?\s*\|)+/) != nil
    }

    private static func cells(_ line: String) -> [String] {
        var body = line.trimmingCharacters(in: .whitespaces)[...]
        if body.hasPrefix("|") { body = body.dropFirst() }
        if body.hasSuffix("|") { body = body.dropLast() }
        return body.split(separator: "|", omittingEmptySubsequences: false).map { $0.trimmingCharacters(in: .whitespaces) }
    }
}

enum DataURL {
    /// Board の画像は `data:image/…;base64,…` で届く。外の URL は読みに行かない。
    static func decode(_ text: String) -> Data? {
        guard text.hasPrefix("data:image/"), let comma = text.firstIndex(of: ","), text[..<comma].hasSuffix(";base64") else { return nil }
        return Data(base64Encoded: String(text[text.index(after: comma)...]), options: .ignoreUnknownCharacters)
    }
}
