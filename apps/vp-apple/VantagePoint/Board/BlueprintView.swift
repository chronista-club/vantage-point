import CreoUI
import SwiftUI
import WebKit

/// HTML を閉じた箱の中で描く。script は動かさず、CSP・読み込みの遮断・画面遷移の禁止・保存なしを重ねる。
struct BlueprintView: View {
    let html: String
    @Environment(\.creoTheme) private var theme
    @Environment(\.self) private var environment
    @State private var rules: WKContentRuleList?
    @State private var failed = false

    var body: some View {
        if let rules {
            Web(document: Blueprint.document(html: html, variables: theme.cssVariables(in: environment)), rules: rules)
        } else if failed {
            ContentUnavailableView("表示できません", systemImage: "lock.trianglebadge.exclamationmark", description: Text("通信を遮断する準備ができなかったため、開きませんでした。"))
        } else {
            ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity).task { await prepare() }
        }
    }

    private func prepare() async {
        rules = try? await BlueprintSandbox.offlineRules()
        failed = rules == nil
    }

    private struct Web: UIViewRepresentable {
        let document: String
        let rules: WKContentRuleList

        func makeCoordinator() -> BlueprintNavigation { BlueprintNavigation() }

        func makeUIView(context: Context) -> WKWebView {
            let view = BlueprintSandbox.makeWebView(rules: rules)
            view.navigationDelegate = context.coordinator
            view.isOpaque = false
            view.backgroundColor = .clear
            return view
        }

        func updateUIView(_ view: WKWebView, context: Context) {
            guard context.coordinator.loaded != document else { return }
            context.coordinator.loaded = document
            context.coordinator.allowsLoad = true
            view.loadHTMLString(document, baseURL: nil)
        }
    }
}

@MainActor
enum BlueprintSandbox {
    /// 端末の中の内容だけを通す。WebKit の url-filter は `|` を使えないので、通す scheme ごとに規則を分ける。
    static func offlineRules() async throws -> WKContentRuleList? {
        let allowed = ["about:", "data:", "blob:"].map { #"{"trigger":{"url-filter":"^\#($0)"},"action":{"type":"ignore-previous-rules"}}"# }
        let source = "[" + ([#"{"trigger":{"url-filter":".*"},"action":{"type":"block"}}"#] + allowed).joined(separator: ",") + "]"
        return try await WKContentRuleListStore.default().compileContentRuleList(forIdentifier: "board-offline", encodedContentRuleList: source)
    }

    static func makeWebView(rules: WKContentRuleList) -> WKWebView {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        // script を動かすと、CSP でも content rule でも止まらない WebRTC や、人が押したように見せる `a.click()` で外へ出られる。
        config.defaultWebpagePreferences.allowsContentJavaScript = false
        config.userContentController.add(rules)
        let view = WKWebView(frame: .zero, configuration: config)
        // リンクの長押しで外のページを先読みさせない。
        view.allowsLinkPreview = false
        return view
    }
}

/// こちらから渡した文書のほかへは移らせない。
final class BlueprintNavigation: NSObject, WKNavigationDelegate {
    var loaded: String?
    /// 渡した文書の 1 回だけを通す。
    var allowsLoad = false

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction) async -> WKNavigationActionPolicy {
        let url = action.request.url
        if allowsLoad, action.navigationType == .other, action.targetFrame?.isMainFrame == true, url?.scheme == "about" {
            allowsLoad = false
            return .allow
        }
        // 文書の中の目次。
        if url?.scheme == "about", url?.fragment() != nil { return .allow }
        return .cancel
    }
}
