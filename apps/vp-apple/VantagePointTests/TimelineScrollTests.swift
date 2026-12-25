import SwiftUI
import Testing
import UIKit
@testable import VantagePoint

/// 本物の画面に載せて、スクロールした量を測る。
@MainActor
@Suite(.serialized) struct TimelineScrollTests {
    private let store: CockpitStore, session = ScriptedSession(), window: UIWindow
    private let target = ConversationTarget(repoPath: "/r", laneKey: "r/lane/a", session: 1)

    init() async throws {
        store = CockpitStore(secrets: MemorySecretStore(), defaults: UserDefaults(suiteName: "t-\(UUID())")!)
        let scene = try #require(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        window = UIWindow(windowScene: scene)
        store.begin(World(id: "w", name: "w", endpoints: [], credential: .creoID), session)
        while store.target != target || store.link != .online { try await Task.sleep(for: .milliseconds(5)) }
    }

    private func lines(_ range: ClosedRange<Int>) -> String { range.map { "\($0) 行目の文です。" }.joined(separator: "\\n\\n") }

    /// 長い応答を挟んだ会話を、履歴として流す。
    private func replay(answer: String, plan: Bool = false) async throws {
        let revision = store.conversation?.revision ?? 0
        var events = [#"{"kind":"replay_start"}"#, #"{"kind":"user_message","text":"質問"}"#, #"{"kind":"message_chunk","text":"\#(answer)"}"#,
                      #"{"kind":"user_message","text":"次"}"#, #"{"kind":"message_chunk","text":"\#(lines(1...60))"}"#, #"{"kind":"replay_end","in_flight":false}"#]
        if plan { events.insert(#"{"kind":"plan","entries":[{"content":"計画","status":"pending"}]}"#, at: 1) }
        for event in events { session.sink.yield(.conversation(target, json(event))) }
        while store.conversation?.revision == revision { try await Task.sleep(for: .milliseconds(5)) }
        try await Task.sleep(for: .milliseconds(500))
    }

    /// 開き直す。戻り値は、会話の欄の UIScrollView。
    private func open() async throws -> UIScrollView {
        window.rootViewController = UIHostingController(rootView: ChatTimeline(target: target, memory: store.scrollMemory(target)).environment(store))
        window.isHidden = false
        try await Task.sleep(for: .milliseconds(600))
        func find(_ view: UIView) -> UIScrollView? { (view as? UIScrollView) ?? view.subviews.lazy.compactMap(find).first }
        return try #require(find(window))
    }

    private func scroll(_ view: UIScrollView, to y: CGFloat) async throws {
        // 指で送る時と同じく、途中のコマも通る。
        let from = view.contentOffset.y
        for step in 1...20 {
            view.setContentOffset(CGPoint(x: 0, y: from + (y - from) * CGFloat(step) / 20), animated: false)
            try await Task.sleep(for: .milliseconds(16))
        }
        try await Task.sleep(for: .milliseconds(200))
    }

    @Test func theReadingLineStaysWhenTheAnswerGrows() async throws {
        try await replay(answer: lines(1...60))
        store.rememberScroll(ScrollMemory(followsBottom: false, anchorID: "item-0"), for: target)
        var view = try await open(), length = 60
        for y: CGFloat in [400, 900] {
            try await scroll(view, to: y)
            view = try await open()
            #expect(abs(view.contentOffset.y - y) < 3, "開き直し \(y) → \(view.contentOffset.y)")
            length += 60
            try await replay(answer: lines(1...length))
            #expect(abs(view.contentOffset.y - y) < 3, "伸びた \(y) → \(view.contentOffset.y)")
            view = try await open()
            #expect(abs(view.contentOffset.y - y) < 3, "もう一度 \(y) → \(view.contentOffset.y)")
        }
    }

    /// 開いて読んでいたグループは、戻ると閉じている。
    @Test func aRowThatBecameShorterIsShownToItsEnd() async throws {
        try await replay(answer: lines(1...60))
        store.rememberScroll(ScrollMemory(followsBottom: false, anchorID: "item-0", anchorOffset: 300, anchorRoom: -20), for: target)
        let view = try await open()
        #expect(view.contentOffset.y < 100, "\(view.contentOffset.y)")
        #expect(!store.scrollMemory(target).followsBottom)
    }

    @Test func aChatThatFollowsOpensAtTheEnd() async throws {
        try await replay(answer: lines(1...60))
        let view = try await open()
        func gap() -> CGFloat { view.contentSize.height + view.adjustedContentInset.bottom - view.bounds.maxY }
        #expect(gap() < 24)
        try await replay(answer: lines(1...120))
        #expect(gap() < 24 && store.scrollMemory(target).followsBottom)
    }

    @Test func thePlanAtTheTopStaysVisible() async throws {
        try await replay(answer: lines(1...60), plan: true)
        store.rememberScroll(ScrollMemory(followsBottom: false, anchorID: "item-1"), for: target)
        var view = try await open()
        try await scroll(view, to: 300)
        try await scroll(view, to: -view.adjustedContentInset.top)
        view = try await open()
        try await replay(answer: lines(1...60), plan: true)
        #expect(view.contentOffset.y + view.adjustedContentInset.top < 20)
    }
}
