import Foundation
import Network
import Testing
import WebKit
@testable import VantagePoint

/// 接続が来たら数えるだけの server。
private final class Tripwire: Sendable {
    let listener: NWListener
    private let hits: AsyncStream<Void>
    init() async throws {
        let listener = try NWListener(using: .tcp, on: .any)
        let (hits, sink) = AsyncStream<Void>.makeStream()
        let (ready, readySink) = AsyncStream<Void>.makeStream()
        listener.newConnectionHandler = { conn in
            sink.yield()
            conn.cancel()
        }
        listener.stateUpdateHandler = { if case .ready = $0 { readySink.yield() } }
        listener.start(queue: .global())
        for await _ in ready { break }
        self.listener = listener
        self.hits = hits
    }
    var port: UInt16 { listener.port!.rawValue }
    func wasHit(within: Duration) async -> Bool {
        await withTaskGroup(of: Bool.self) { group in
            group.addTask { for await _ in self.hits { return true }; return false }
            group.addTask { try? await Task.sleep(for: within); return false }
            defer { group.cancelAll() }
            return await group.next()!
        }
    }
}

@MainActor
@Suite(.serialized) struct BlueprintSandboxTests {
    private static func attack(_ port: UInt16) -> String {
        """
        <img src="http://127.0.0.1:\(port)/img"><iframe src="http://127.0.0.1:\(port)/frame"></iframe>
        <link rel="stylesheet" href="http://127.0.0.1:\(port)/css"><script src="http://127.0.0.1:\(port)/js"></script>
        <script>fetch("http://127.0.0.1:\(port)/fetch",{mode:"no-cors"}).catch(()=>{});try{new WebSocket("ws://127.0.0.1:\(port)/ws")}catch(e){}
        navigator.sendBeacon("http://127.0.0.1:\(port)/beacon","x");document.title="ran";setTimeout(()=>{location.href="http://127.0.0.1:\(port)/nav"},50)</script>
        """
    }

    /// 罠そのものが効くこと（素の WebView では必ず届くこと）を先に確かめる。
    @Test func tripwireCatchesAnOrdinaryWebView() async throws {
        let wire = try await Tripwire()
        let view = WKWebView(frame: CGRect(x: 0, y: 0, width: 100, height: 100))
        view.loadHTMLString(Self.attack(wire.port), baseURL: nil)
        #expect(await wire.wasHit(within: .seconds(8)))
    }

    /// CSP が無くても、通信の遮断と画面遷移の禁止だけで止まる。
    @Test(arguments: [true, false]) func nothingLeavesTheSandbox(withPolicy: Bool) async throws {
        let wire = try await Tripwire()
        let rules = try #require(try await BlueprintSandbox.offlineRules())
        let view = BlueprintSandbox.makeWebView(rules: rules), navigation = BlueprintNavigation()
        view.navigationDelegate = navigation
        navigation.allowsLoad = true
        let html = Self.attack(wire.port)
        view.loadHTMLString(withPolicy ? Blueprint.document(html: html, variables: "") : html, baseURL: nil)
        #expect(await !wire.wasHit(within: .seconds(3)))
        #expect(view.title == "ran", "script が動いていないと、止めたことの証明にならない")
    }
}
