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

/// 読み終わりを待てるようにする。遷移の判断は、本物の `BlueprintNavigation` にそのまま任せる。
@MainActor
private final class LoadWatcher: NSObject, WKNavigationDelegate {
    private let policy: BlueprintNavigation
    private let (results, sink) = AsyncStream<Bool>.makeStream()
    init(policy: BlueprintNavigation) { self.policy = policy }

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction) async -> WKNavigationActionPolicy {
        await policy.webView(webView, decidePolicyFor: action)
    }
    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) { sink.yield(true) }
    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: any Error) { sink.yield(false) }
    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: any Error) { sink.yield(false) }
    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) { sink.yield(false) }

    /// 最初の読み込みが、時間内に成功したか。
    func finishes(within limit: Duration) async -> Bool {
        let results = results
        return await withTaskGroup(of: Bool.self) { group in
            group.addTask { for await result in results { return result }; return false }
            group.addTask { try? await Task.sleep(for: limit); return false }
            defer { group.cancelAll() }
            return await group.next()!
        }
    }
}

@MainActor
@Suite(.serialized) struct BlueprintSandboxTests {
    private static func attack(_ port: UInt16) -> String {
        let base = "http://127.0.0.1:\(port)"
        return """
        <title>static</title><meta http-equiv="refresh" content="1;url=\(base)/refresh"><link rel="preconnect" href="\(base)"><link rel="dns-prefetch" href="\(base)">
        <img src="\(base)/img"><iframe src="\(base)/frame"></iframe><link rel="stylesheet" href="\(base)/css"><script src="\(base)/js"></script>
        <style>@import url(\(base)/import);body{background:url(\(base)/bg)}</style><video src="\(base)/video" autoplay></video>
        <svg><image href="\(base)/svg"/><script>document.title="ran"</script></svg><img src="data:x" onerror='document.title="ran"'>
        <a id="a" href="\(base)/click">x</a><a href="javascript:document.title='ran'">y</a>
        <script>document.title="ran";fetch("\(base)/fetch",{mode:"no-cors"}).catch(()=>{});document.getElementById("a").click();
        new RTCPeerConnection({iceServers:[{urls:"turn:127.0.0.1:\(port)?transport=tcp",username:"u",credential:"p"}]}).createDataChannel("x")</script>
        """
    }

    /// 罠そのものが効くこと（素の WebView では必ず届くこと）を先に確かめる。
    @Test func tripwireCatchesAnOrdinaryWebView() async throws {
        let wire = try await Tripwire()
        let view = WKWebView(frame: CGRect(x: 0, y: 0, width: 100, height: 100))
        view.loadHTMLString(Self.attack(wire.port), baseURL: nil)
        #expect(await wire.wasHit(within: .seconds(8)))
    }

    /// CSP が無くても、ほかの層だけで止まる。
    @Test(arguments: [true, false]) func nothingLeavesTheSandbox(withPolicy: Bool) async throws {
        let wire = try await Tripwire()
        let rules = try #require(try await BlueprintSandbox.offlineRules())
        let view = BlueprintSandbox.makeWebView(rules: rules), navigation = BlueprintNavigation()
        let watcher = LoadWatcher(policy: navigation)
        view.navigationDelegate = watcher
        // `navigationDelegate` は weak。途中で消えると、遷移の禁止が外れたまま測ってしまう。
        defer { withExtendedLifetime(watcher) {} }
        navigation.allowsLoad = true
        let html = Self.attack(wire.port)
        view.loadHTMLString(withPolicy ? Blueprint.document(html: html, variables: "") : html, baseURL: nil)
        // WebContent の起動は、混んでいる Simulator では数秒かかる。読み終わる前を測っても、何も確かめたことにならない。
        try #require(await watcher.finishes(within: .seconds(15)), "文書を読み終わらない")
        // 読み込み中の接続は数え残らず溜まっている。ここからは、1 秒後の refresh が止まることも待って確かめる。
        #expect(await !wire.wasHit(within: .seconds(2)))
        #expect(view.title == "static", "文書は開き、script は 1 つも動かない（WebRTC と a.click() の道もここで断つ）")
    }
}
