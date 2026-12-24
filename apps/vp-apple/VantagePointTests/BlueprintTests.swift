import Testing
@testable import VantagePoint

@Suite struct BlueprintTests {
    @Test func policyPrecedesTheAuthoredHTML() throws {
        let html = Blueprint.document(html: "<!DOCTYPE html><html><head><title>x</title></head><body>B</body></html>", variables: "--color-text-primary:#fff;")
        let policy = try #require(html.range(of: "Content-Security-Policy")), authored = try #require(html.range(of: "<title>x"))
        #expect(policy.lowerBound < authored.lowerBound)
        #expect(html.contains("default-src 'none'") && html.contains("connect-src 'none'") && !html.contains("script-src") && html.contains("--color-text-primary:#fff;"))
    }

    @Test func markdownBlocks() {
        let blocks = MarkdownBlock.parse("# 題\n本文\n続き\n\n- a\n- b\n1. c\n> 引用\n```swift\nlet x = 1\n\n# not heading\n```\n| A | B |\n|---|---|\n| 1 | 2 |\n---")
        #expect(blocks == [
            .heading(1, "題"), .paragraph("本文\n続き"), .bullet("a", depth: 0), .bullet("b", depth: 0), .numbered("1", "c", depth: 0),
            .quote("引用"), .code("let x = 1\n\n# not heading"), .table([["A", "B"], ["1", "2"]]), .rule,
        ])
    }

    @Test func unclosedFenceWhileStreamingIsStillCode() {
        #expect(MarkdownBlock.parse("a\n```\nb") == [.paragraph("a"), .code("b")])
        #expect(MarkdownBlock.parse("").isEmpty)
    }

    @Test func imageDataURL() {
        #expect(DataURL.decode("data:image/png;base64,AAEC")?.count == 3)
        #expect(DataURL.decode("https://example.com/a.png") == nil && DataURL.decode("") == nil)
    }
}
