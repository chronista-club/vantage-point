import Foundation
import Testing
@testable import VantagePoint

/// 手元の Mac で動く本物の daemon を読む。書き込みはしない。
/// 実行: TEST_RUNNER_VP_LIVE_LANE=vantage-point/lane/lead xcodebuild … test-without-building
@Suite(.enabled(if: ProcessInfo.processInfo.environment["VP_LIVE_LANE"] != nil)) struct LiveDaemonTests {
    @Test(.timeLimit(.minutes(1))) func readsLanesAndReplaysAConversation() async throws {
        let laneKey = try #require(ProcessInfo.processInfo.environment["VP_LIVE_LANE"])
        let world = World(id: "live", name: "live", endpoints: [HostPort(host: "::1", port: 32000)], credential: .creoID)
        let session = LiveWorldSession(world: world, savedPin: nil) { throw SessionError.refused("loopback に credential は送らない") }
        await session.start()
        var lane: LaneInfo?, sawSnapshot = false, state = ConversationState(), kinds: [String: Int] = [:], agents: [String] = []
        for await update in session.updates {
            switch update {
            case .chatAgents(let list): agents = list
            case .allLanes(let all):
                #expect(all.allSatisfy { !$0.repoPath.isEmpty })
                let found = try #require(all.first { $0.key == laneKey })
                lane = found
                let chat = try #require(found.preferredChatSession)
                await session.open(ConversationTarget(repoPath: found.repoPath, laneKey: found.key, session: chat.key))
            case .lanes: sawSnapshot = true
            case .conversation(_, let event):
                state.apply(event)
                kinds[event["kind"]?.string ?? "?", default: 0] += 1
            default: break
            }
            if sawSnapshot, kinds["replay_end"] != nil || kinds["codex_history"] != nil { break }
        }
        let found = try #require(lane)
        let board = try await session.board(repoPath: found.repoPath, laneName: found.name)
        print("LIVE items=\(state.items.count) kinds=\(kinds.sorted { $0.key < $1.key }) board=\(board.map(\.kind)) agents=\(agents)")
        #expect(!state.items.isEmpty && !agents.isEmpty)
        await session.stop()
    }

    @Test(.timeLimit(.minutes(1))) func probeReadsTheCertificateWithoutConnecting() async throws {
        let endpoint = HostPort(host: "::1", port: 32000)
        let a = try await CertificateProbe.leafDER(of: endpoint), b = try await CertificateProbe.leafDER(of: endpoint)
        #expect(a == b && a.first == 0x30)
    }

    @Test(.timeLimit(.minutes(1))) func unknownCertificateStopsBeforeTheCredential() async throws {
        let world = World(id: "live", name: "live", endpoints: [HostPort(host: "::1", port: 32000)], credential: .pairing)
        let asked = MemorySecretStore()
        let session = LiveWorldSession(world: world, savedPin: nil) {
            try asked.save(Data(), for: "asked")
            return "pair:x"
        }
        await session.start()
        for await case .link(.needsTrust) in session.updates { break }
        #expect(try asked.load("asked") == nil)
        await session.stop()

        let wrong = LiveWorldSession(world: world, savedPin: CertFingerprint(String(repeating: "aa", count: 32))) {
            try asked.save(Data(), for: "asked")
            return "pair:x"
        }
        await wrong.start()
        for await case .link(.stopped) in wrong.updates { break }
        #expect(try asked.load("asked") == nil)
        await wrong.stop()
    }
}
