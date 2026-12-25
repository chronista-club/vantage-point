import Foundation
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

    private static func pin(_ name: String) -> PinSlot { PinSlot(path: "/r/\(name)", address: name) }

    @Test func focusSlotsRoundTripTheDaemonShape() throws {
        let reply = json(##"{"slots":[{"path":"/r/a","address":"a"},null,{"path":"/r/c","address":"c"},null,null,null,null,null],"colors":["#000001","#000002","#000003","#000004","#000005","#000006","#000007","#ABCDEF"],"dimGain":0.5}"##)
        let slots = FocusSlots(daemonJSON: reply)
        #expect(slots.entries[0] == Self.pin("a") && slots.keys == ["a", nil, "c", nil, nil, nil, nil, nil])
        #expect(slots.colors.last == "#ABCDEF" && slots.dimGain == 0.5)
        #expect(slots.daemonJSON == reply)
        #expect(try JSONDecoder().decode(FocusSlots.self, from: JSONEncoder().encode(slots)) == slots)
    }

    @Test func focusSlotsRepairAnythingThatBreaksTheContract() {
        let old = FocusSlots(daemonJSON: json(##"{"slots":[{"path":"/r/a","address":"a"},{"path":"","address":"b"},{"path":"/r/c"},{"path":"/r/a","address":"a"}],"colors":["#111111","red","#12345","#１２"],"dimGain":7}"##))
        #expect(old.keys == ["a", nil, nil, nil, nil, nil, nil, nil])
        #expect(old.colors == ["#111111"] + FocusSlots.defaultColors.dropFirst() && old.dimGain == 0.25)
        #expect(FocusSlots(daemonJSON: .null) == FocusSlots())
        #expect(FocusSlots().daemonJSON["slots"]?.array?.count == 8 && FocusSlots().colors.count == 8)
        #expect(FocusSlots(daemonJSON: json(#"{"dimGain":1}"#)).dimGain == 1)
    }

    @Test func pinsReadWhileWritingAreForgottenAndTheTruthComesBackAfterAFailure() {
        let mac = FocusSlots(entries: [Self.pin("c")]), saved = FocusSlots(entries: [Self.pin("b")])
        for result in [saved, nil] {
            var sync = PinSync(), told: [Bool] = []
            func read(_ pins: FocusSlots, _ mark: Int) { told.append(sync.read(pins, since: mark)) }
            read(FocusSlots(), sync.mark)
            read(FocusSlots(), sync.mark)
            #expect(told == [true, false], "空の並びも、読めたことを 1 度は知らせる")
            let before = sync.mark
            sync.beginWriting()
            let during = sync.mark
            read(mac, before)
            read(mac, during)
            sync.endWriting(result)
            read(mac, during)
            #expect(told.suffix(3) == [false, false, false], "書き込みと重なって読んだもの")
            read(mac, sync.mark)
            read(mac, sync.mark)
            sync.connected()
            read(mac, sync.mark)
            #expect(told.suffix(3) == [true, false, true], "繋ぎ直したら、変わっていなくても知らせる")
        }
    }

    /// vp-app の `assign_pin_slot` と同じ。
    @Test func pinningALaneThatIsAlreadyThereSwaps() {
        var slots = FocusSlots(entries: ["a", "b", "c"].map(Self.pin))
        slots.pin(Self.pin("a"), at: 2)
        #expect(slots.keys.prefix(4) == ["c", "b", "a", nil])
        slots.pin(Self.pin("a"), at: 3)
        #expect(slots.keys.prefix(4) == ["c", "b", nil, "a"])
        slots.pin(Self.pin("new"), at: 0)
        #expect(slots.keys.prefix(4) == ["new", "b", nil, "a"])
        let before = slots
        slots.pin(Self.pin("a"), at: 3)
        slots.pin(Self.pin("a"), at: 8)
        #expect(slots == before)
    }

    @Test func focusSlotsMoveSwaps() {
        var slots = FocusSlots(entries: ["a", "b", "c"].map(Self.pin))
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
