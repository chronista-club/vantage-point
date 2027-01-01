import Foundation
import Testing
@testable import VantagePoint

/// 会話を見ている間だけ、daemon に「表示中」の購読を持つ。daemon はこれで engine を起こし、寝かせる。
@Suite(.timeLimit(.minutes(1))) struct LiveWorldSessionTests {
    let daemon = LoopbackDaemon()
    let lead = ConversationTarget(repoPath: "/r/vp", laneKey: "vp/lane/lead", session: 2)
    let sub = ConversationTarget(repoPath: "/r/vp", laneKey: "vp/lane/sub", session: 2)

    private func started() async -> LiveWorldSession {
        let world = World(id: "t", name: "t", endpoints: [], credential: .creoID)
        let session = LiveWorldSession(world: world, savedPin: nil, dial: { [daemon] in daemon.connection() }) { "" }
        await session.start()
        return session
    }

    private func eventually(_ condition: () async -> Bool) async -> Bool {
        let deadline = ContinuousClock.now + .seconds(5)
        while ContinuousClock.now < deadline {
            if await condition() { return true }
            _ = try? await Task.sleep(for: .milliseconds(10))
        }
        return await condition()
    }

    private func settles(on topics: String...) async -> Bool {
        await eventually { await daemon.openTopics == topics }
    }

    @Test func opensTheEventsBeforeTheViewAndAsksForTheSession() async throws {
        let session = await started()
        await session.open(lead)
        #expect(await settles(on: "data vp~lane~lead", "view vp~lane~lead"))
        #expect(await eventually { await daemon.count("conversation_demand_start", "data", "vp~lane~lead") == 1 })
        let requests = await daemon.requests
        #expect(requests.first == .init(kind: "data", lane: "vp~lane~lead", method: "subscribe", session: nil))
        #expect(requests.contains(.init(kind: "data", lane: "vp~lane~lead", method: "conversation_demand_start", session: 2)))
        // 見ている間は降りない。
        try await Task.sleep(for: .milliseconds(700))
        #expect(await daemon.openTopics == ["data vp~lane~lead", "view vp~lane~lead"])
        #expect(await daemon.count("subscribe", "view", "vp~lane~lead") == 1)
        await session.stop()
    }

    @Test func leavingTheConversationUnsubscribesBoth() async {
        let session = await started()
        await session.open(lead)
        #expect(await settles(on: "data vp~lane~lead", "view vp~lane~lead"))
        await session.open(nil)
        #expect(await eventually { await daemon.count("unsubscribe", "view", "vp~lane~lead") == 1 })
        #expect(await eventually { await daemon.count("unsubscribe", "data", "vp~lane~lead") == 1 })
        #expect(await settles())
        await session.stop()
    }

    @Test func switchingLanesMovesTheView() async {
        let session = await started()
        await session.open(lead)
        #expect(await settles(on: "data vp~lane~lead", "view vp~lane~lead"))
        await session.open(sub)
        #expect(await settles(on: "data vp~lane~sub", "view vp~lane~sub"))
        #expect(await daemon.count("unsubscribe", "view", "vp~lane~lead") == 1)
        await session.stop()
    }

    @Test func stoppingUnsubscribesBeforeDisconnecting() async {
        let session = await started()
        await session.open(lead)
        #expect(await settles(on: "data vp~lane~lead", "view vp~lane~lead"))
        await session.stop()
        #expect(await daemon.count("unsubscribe", "view", "vp~lane~lead") == 1)
    }

    /// 応答を待つ間に離れても、daemon が数えた購読を残さない。
    @Test func leavingDuringTheHandshakeStillUnsubscribes() async {
        let session = await started()
        await daemon.holdViewReply()
        await session.open(lead)
        #expect(await eventually { await daemon.count("subscribe", "view", "vp~lane~lead") == 1 })
        await session.open(sub)
        await daemon.releaseViewReply()
        #expect(await eventually { await daemon.count("unsubscribe", "view", "vp~lane~lead") == 1 })
        #expect(await settles(on: "data vp~lane~sub", "view vp~lane~sub"))
        await session.stop()
    }

    @Test func stoppingDoesNotWaitForeverForTheHandshake() async {
        let session = await started()
        await daemon.holdViewReply()
        await session.open(lead)
        #expect(await eventually { await daemon.count("subscribe", "view", "vp~lane~lead") == 1 })
        let began = ContinuousClock.now
        await session.stop()
        #expect(ContinuousClock.now - began < .seconds(5))
        await daemon.releaseViewReply()
    }

    @Test func aLostViewComesBackWithoutTouchingTheEvents() async {
        let session = await started()
        await session.open(lead)
        #expect(await settles(on: "data vp~lane~lead", "view vp~lane~lead"))
        await daemon.drop("view")
        #expect(await settles(on: "data vp~lane~lead", "view vp~lane~lead"))
        #expect(await daemon.count("subscribe", "view", "vp~lane~lead") == 2)
        #expect(await daemon.count("subscribe", "data", "vp~lane~lead") == 1)
        await session.stop()
    }

    @Test func aLostEventChannelReopensBothAndLeavesOneView() async {
        let session = await started()
        await session.open(lead)
        #expect(await settles(on: "data vp~lane~lead", "view vp~lane~lead"))
        await daemon.drop("data")
        #expect(await eventually { await daemon.count("subscribe", "view", "vp~lane~lead") == 2 })
        #expect(await settles(on: "data vp~lane~lead", "view vp~lane~lead"))
        #expect(await daemon.count("unsubscribe", "view", "vp~lane~lead") == 1)
        await session.stop()
    }

    /// Mac で見ている session 1 の再生が先に届いても、頼んだ session 2 が届いたことにはしない。
    @Test func anotherSessionsEventsDoNotCancelTheRetry() async {
        await daemon.refuseNextDemand(chatter: 1)
        let session = await started()
        await session.open(lead)
        #expect(await eventually { await daemon.count("conversation_demand_start", "data", "vp~lane~lead") == 2 })
        await session.stop()
    }

    @Test func theSessionsOwnEventsKeepTheChannel() async throws {
        await daemon.refuseNextDemand(chatter: 2)
        let session = await started()
        await session.open(lead)
        #expect(await eventually { await daemon.count("conversation_demand_start", "data", "vp~lane~lead") == 1 })
        try await Task.sleep(for: .seconds(3.5))
        #expect(await daemon.count("subscribe", "data", "vp~lane~lead") == 1)
        await session.stop()
    }
}
