import Foundation
import Testing
@testable import VantagePoint

@MainActor
@Suite struct DemoWorldSessionTests {
    private func store() -> CockpitStore {
        CockpitStore(secrets: MemorySecretStore(), defaults: UserDefaults(suiteName: "demo-\(UUID())")!)
    }
    private func wait(_ what: String, _ condition: () -> Bool) async throws {
        for _ in 0..<500 where !condition() { try await Task.sleep(for: .milliseconds(10)) }
        try #require(condition(), "\(what) が 5 秒以内に起きない")
    }

    @Test func reviewerCanWalkEveryScreenOffline() async throws {
        let s = store()
        s.openDemo(pace: .zero)
        try await wait("8 lane と最初の会話") { s.focusLanes.compactMap(\.self).count == 8 && !(s.conversation?.items.isEmpty ?? true) }
        #expect(s.focusLanes.contains { $0?.needsYou == true })

        s.draft = "新しいアイデアがある"
        s.send()
        try await wait("擬似ストリーミングの応答") {
            s.conversation?.submission == nil && s.conversation?.isStreaming == false && (s.conversation?.openPrompts ?? []).contains { !$0.questions.isEmpty }
        }
        #expect(s.draft.isEmpty)

        let card = try #require((s.conversation?.openPrompts ?? []).first { !$0.questions.isEmpty })
        let q = try #require(card.questions.first)
        #expect(q.options.count == 4)
        let before = s.conversation?.items.count ?? 0
        s.respond(card.requestID, .answer([q.question: q.options[0].label]), summary: q.options[0].label)
        try await wait("回答の後の続き") { (s.conversation?.items.count ?? 0) > before && s.conversation?.isStreaming == false }

        try await wait("Board") { !s.boardItems.isEmpty }
        #expect(Set(s.boardItems.map(\.kind)).isSuperset(of: [.markdown, .html, .image]))
    }

    @Test func permissionAndPlanCardsExistSomewhereInTheDemo() async throws {
        let s = store()
        s.openDemo(pace: .zero)
        try await wait("8 lane") { s.focusLanes.compactMap(\.self).count == 8 }
        var sawPermission = false, sawPlan = false
        for lane in s.focusLanes.compactMap(\.self) {
            s.select(lane: lane)
            try await wait("\(lane.key) の履歴") { !(s.conversation?.items.isEmpty ?? true) && s.conversation?.isReplaying == false }
            sawPermission = sawPermission || (s.conversation?.openPrompts ?? []).contains { $0.permission != nil }
            sawPlan = sawPlan || !(s.conversation?.plan.isEmpty ?? true)
        }
        #expect(sawPermission && sawPlan)
    }

    @Test func interruptStopsTheStream() async throws {
        let s = store()
        s.openDemo(pace: .milliseconds(30))
        try await wait("最初の会話") { !(s.conversation?.items.isEmpty ?? true) }
        s.draft = "長い話をして"
        s.send()
        try await wait("応答中") { s.conversation?.isStreaming == true }
        s.interrupt()
        try await wait("停止") { s.conversation?.isStreaming == false }
    }

    @Test func leavingTheDemoClearsItsState() async throws {
        let s = store()
        s.openDemo(pace: .zero)
        try await wait("lane") { !s.lanes.isEmpty }
        s.disconnect()
        try await Task.sleep(for: .milliseconds(50))
        #expect(s.lanes.isEmpty && s.conversation == nil && s.world == nil)
    }

    @Test func cardStaysSingleWhenComingBackToALane() async throws {
        let s = store()
        s.openDemo(pace: .zero)
        try await wait("8 lane") { s.focusLanes.compactMap(\.self).count == 8 }
        let lanes = s.focusLanes.compactMap(\.self)
        for lane in [lanes[1], lanes[0], lanes[1]] {
            s.select(lane: lane)
            try await Task.sleep(for: .milliseconds(80))
        }
        func cards() -> [PromptCard] { (s.conversation?.items ?? []).compactMap { if case .prompt(let c) = $0.kind { c } else { nil } } }
        #expect(cards().map(\.phase) == [.open])
        s.respond(cards()[0].requestID, .answer(["q": "a"]), summary: "a")
        try await wait("回答") { cards().map(\.phase) == [.answered] }
    }
}
