import Testing
@testable import VantagePoint

/// 期待値は crates/vp-app/src/lane/conversation.rs と app/on_conversation.rs が送る JSON の写し。
@Suite struct ConversationWireTests {
    let target = ConversationTarget(repoPath: "/r/vp", laneKey: "vp/lane/lead", session: 3)

    @Test func subscribeTopicEncodesSlashAsTilde() {
        #expect(ConversationWire.subscribe(target) ==
            json(#"{"repo_path":"/r/vp","pattern":"repo/conversation/data/vp~lane~lead/event"}"#))
    }

    @Test func viewTopicEncodesSlashAsTilde() {
        #expect(ConversationWire.subscribeView(target) ==
            json(#"{"repo_path":"/r/vp","pattern":"repo/conversation/view/vp~lane~lead/active"}"#))
    }

    @Test func demandStart() {
        #expect(ConversationWire.demandStart(target) == json(#"{"lane":"vp/lane/lead","session":3}"#))
    }

    @Test func submit() {
        #expect(ConversationWire.submit(target, prompt: "やあ", clientID: "c1") ==
            json(#"{"lane":"vp/lane/lead","prompt":"やあ","session":3,"images":[],"client_user_message_id":"c1"}"#))
    }

    @Test func interrupt() {
        #expect(ConversationWire.interrupt(target) == json(#"{"lane":"vp/lane/lead","session":3}"#))
    }

    @Test func questionAnswerGoesOnTheGuiChannelWithoutBehavior() {
        let call = ConversationWire.respond(target, .init(requestID: "q1", decision: .answer(["どれ?": "赤, 青"])))
        #expect(call.channel == .gui && call.method == "conversation_respond")
        #expect(call.payload == json(#"{"lane":"vp/lane/lead","request_id":"q1","session":3,"answers":{"どれ?":"赤, 青"}}"#))
    }

    @Test func questionCancelCarriesTheMessage() {
        let call = ConversationWire.respond(target, .init(requestID: "q1", decision: .cancelQuestion))
        #expect(call.payload == json(#"{"lane":"vp/lane/lead","request_id":"q1","session":3,"behavior":"deny","message":"ユーザーが質問をキャンセルしました（回答なしで進めてください）"}"#))
    }

    @Test func permissionAllowAndDenyOmitAbsentKeys() {
        #expect(ConversationWire.respond(target, .init(requestID: "p", decision: .allow)).payload ==
            json(#"{"lane":"vp/lane/lead","request_id":"p","session":3,"behavior":"allow"}"#))
        #expect(ConversationWire.respond(target, .init(requestID: "p", decision: .deny)).payload ==
            json(#"{"lane":"vp/lane/lead","request_id":"p","session":3,"behavior":"deny"}"#))
    }

    @Test(arguments: ["codex:7", "codex-async:7"])
    func codexRepliesGoThroughRepoProxyAndKeepNulls(id: String) {
        let deny = ConversationWire.respond(target, .init(requestID: id, decision: .deny))
        #expect(deny.channel == .repoProxy)
        #expect(deny.payload == json(#"{"lane":"vp/lane/lead","session":3,"request_id":"\#(id)","answers":null,"behavior":"deny","message":null}"#))
        let answer = ConversationWire.respond(target, .init(requestID: id, decision: .answer(["0": "A"])))
        #expect(answer.payload == json(#"{"lane":"vp/lane/lead","session":3,"request_id":"\#(id)","answers":{"0":"A"},"behavior":"allow","message":null}"#))
    }

    @Test func boardAndSessionCreate() {
        #expect(ConversationWire.readBoard(laneName: "lead") == json(#"{"scope":"lane","lane":"lead"}"#))
        #expect(ConversationWire.createSession(laneKey: "vp/lane/lead", agent: "bokka") ==
            json(#"{"lane":"vp/lane/lead","focus":false,"agent":"bokka"}"#))
        #expect(ConversationWire.createSession(laneKey: "vp/lane/lead", agent: nil) ==
            json(#"{"lane":"vp/lane/lead","focus":false}"#))
    }

    @Test func answerResolutionMatchesTheDesktop() {
        #expect(AnswerDraft(selected: ["赤", "青"]).resolved(multiSelect: true) == "赤, 青")
        #expect(AnswerDraft(selected: ["赤"], other: " 紫 ", usesOther: true).resolved(multiSelect: true) == "赤, 紫")
        #expect(AnswerDraft(selected: [], other: " 紫 ", usesOther: true).resolved(multiSelect: false) == "紫")
        #expect(AnswerDraft(selected: [], other: "  ", usesOther: true).resolved(multiSelect: false).isEmpty)
        #expect(AnswerDraft(selected: [], other: "書きかけ", usesOther: false).resolved(multiSelect: false).isEmpty)
    }

    @Test func remoteErrorsInBothFormsAreFailures() {
        #expect(DaemonReply.error(in: json(#"{"error":"Lane not found"}"#)) == "Lane not found")
        #expect(DaemonReply.error(in: json(#"{"status":"ok"}"#)) == nil)
        #expect(DaemonReply.error(in: json(#"[{"name":"a"}]"#)) == nil)
    }
}
