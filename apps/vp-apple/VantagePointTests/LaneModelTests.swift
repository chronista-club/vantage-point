import Testing
@testable import VantagePoint

@Suite struct LaneModelTests {
    static let lane = #"""
    {"address":{"key":"vp/lane/lead","name":"lead","repo":"vp"},"agent":"agy","branch":"nightly","state":"running",
     "sessions":{"focused":102,"root":102,"sessions":[
       {"agent":"agy","chat_capable":true,"key":102,"mode":"gui","progress":{"error":false,"now":"Run","phase":"working"},"title":"常駐"},
       {"agent":"shell","chat_capable":false,"key":103,"mode":"tui"}]}}
    """#

    @Test func decodesTheLiveShape() throws {
        let lane = try #require(LaneInfo(json: json(Self.lane), repoPath: "/r/vp"))
        #expect(lane.key == "vp/lane/lead" && lane.name == "lead" && lane.sessions.count == 2)
        #expect(lane.preferredChatSession?.key == 102)
        #expect(!lane.needsYou)
        #expect(lane.isWorking)
    }

    @Test func oneBrokenLaneDoesNotHideTheOthers() {
        let lanes = LaneInfo.list(json(#"[{"nope":1},\#(Self.lane)]"#), repoPath: "/r/vp")
        #expect(lanes.map(\.key) == ["vp/lane/lead"])
    }

    @Test func needsYouFollowsTheDaemonRule() {
        let awaiting = LaneInfo(json: json(#"{"address":{"key":"k","name":"n","repo":"r"},"flow_state":"awaiting_user"}"#), repoPath: "")
        let requesting = LaneInfo(json: json(#"{"address":{"key":"k","name":"n","repo":"r"},"sessions":{"focused":1,"root":1,"sessions":[{"key":1,"agent":"claude","mode":"gui","chat_capable":true,"progress":{"phase":"requesting"}}]}}"#), repoPath: "")
        #expect(awaiting?.needsYou == true && requesting?.needsYou == true)
    }

    @Test func tuiOnlyLaneHasNoChatSession() {
        let lane = LaneInfo(json: json(#"{"address":{"key":"k","name":"n","repo":"r"},"sessions":{"focused":1,"root":1,"sessions":[{"key":1,"agent":"claude","mode":"tui","chat_capable":true}]}}"#), repoPath: "")
        #expect(lane?.preferredChatSession == nil)
    }

    @Test func focusSlotsKeepPinsAndFillGapsInOrder() {
        var slots = FocusSlots(keys: ["b", nil, "gone"])
        slots.fill(candidates: ["a", "b", "c", "d"])
        #expect(slots.keys == ["b", "a", "gone", "c", "d", nil, nil, nil], "見当たらない lane の枠も残す")
        slots.clear(2)
        slots.pin("d", at: 0)
        #expect(slots.keys.prefix(5) == ["d", "a", nil, "c", nil])
        slots.fill(candidates: ["x"])
        #expect(slots.keys.prefix(5) == ["d", "a", "x", "c", nil])
    }

    @Test func focusSlotsMoveSwaps() {
        var slots = FocusSlots(keys: ["a", "b", "c"])
        slots.move(from: 0, to: 2)
        #expect(slots.keys.prefix(3) == ["c", "b", "a"])
        slots.move(from: 0, to: 99)
        #expect(slots.keys.prefix(3) == ["c", "b", "a"])
    }

    @Test func boardItemsReadCamelCase() {
        let items = BoardItem.list(json(#"{"items":[{"id":"1","content":"<p>x</p>","contentType":"html","createdAt":"2026-12-24T00:00:00Z","title":"設計"},{"id":"2"}],"cursor":null}"#))
        #expect(items.map(\.title) == ["設計"])
        #expect(items.first?.kind == .html)
    }

    @Test func chatAgentsComeFromTheDaemonSettings() {
        let settings = json(#"{"new_pane":{"hidden":[{"engine":"muse","mode":"gui"}],"order":["codex","shell","claude","muse"],"slots":[{"engine":"claude","mode":"tui"},{"engine":"claude","mode":"gui"},{"engine":"codex","mode":"gui"},{"engine":"muse","mode":"gui"},{"engine":"shell","mode":"tui"}]}}"#)
        #expect(ChatAgents.list(settings: settings) == ["codex", "claude"])
        #expect(ChatAgents.list(settings: json("{}")) == [])
    }
}
