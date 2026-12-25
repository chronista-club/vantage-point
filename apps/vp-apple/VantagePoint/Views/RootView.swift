import CreoUI
import SwiftUI

struct RootView: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme
    @State private var showsSettings = false

    var body: some View {
        ZStack {
            if store.world == nil { NavigationStack { WorldsView(showsSettings: $showsSettings) } } else { CockpitView(showsSettings: $showsSettings) }
        }
        .background(theme.surfaceBgBase)
        // 設定からの切り替えや削除で World を離れることがある。画面が入れ替わっても閉じないよう、外側に付ける。
        .sheet(item: sheet) {
            switch $0 {
            case .settings: SettingsView()
            case .pair(let link): PairConfirmView(link: link)
            }
        }
        // 確認が済んだ後に、設定へ戻さない。
        .onChange(of: store.pendingPair?.id) { _, id in if id != nil { showsSettings = false } }
        .environment(\.openURL, OpenURLAction { url in
            // 会話の中のリンクから、ほかのアプリの操作やペアリングを起こさせない。
            ["http", "https"].contains(url.scheme) ? .systemAction : .discarded
        })
    }

    /// シートを 2 つ並べると、片方を開いている間に届いたもう片方が出ないまま消える。1 つにまとめ、ペアリングの確認を優先する。
    private var sheet: Binding<RootSheet?> {
        Binding {
            store.pendingPair.map(RootSheet.pair) ?? (showsSettings ? .settings : nil)
        } set: {
            guard $0 == nil else { return }
            if store.pendingPair != nil { store.pendingPair = nil } else { showsSettings = false }
        }
    }
}

private enum RootSheet: Identifiable {
    case settings
    case pair(PairLink)

    var id: String {
        switch self {
        case .settings: "settings"
        case .pair(let link): "pair:\(link.id)"
        }
    }
}

private struct PairConfirmView: View {
    let link: PairLink
    @Environment(CockpitStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @Environment(\.creoTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: CreoUITokens.spacingM) {
            Text("この Mac とペアリングしますか？").creoText(.titleCard)
            Text("自分の Mac に表示した QR や URL から開いた時だけ、続けてください。").creoText(.bodyHelper).foregroundStyle(theme.textSecondary)
            CreoCard {
                VStack(alignment: .leading, spacing: CreoUITokens.spacingS) {
                    Text(link.name).creoText(.bodyEmphasis)
                    Text(link.endpoint.description).creoText(.bodyHelper)
                    FingerprintText(fingerprint: link.fingerprint)
                }.frame(maxWidth: .infinity, alignment: .leading)
            }
            Spacer()
            CreoButton("ペアリングする") { store.confirmPair(link) }.frame(maxWidth: .infinity)
            CreoButton("やめる", variant: .ghost) { dismiss() }.frame(maxWidth: .infinity)
        }
        .padding(CreoUITokens.spacingL)
        .foregroundStyle(theme.textPrimary)
        .presentationDetents([.medium, .large])
        .presentationBackground(theme.surfaceBgBase)
    }
}

struct FingerprintText: View {
    let fingerprint: CertFingerprint
    @Environment(\.creoTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text("証明書の指紋（cert_sha256）").creoText(.bodyCaption).foregroundStyle(theme.textTertiary)
            Text(fingerprint.grouped).font(.footnote.monospaced()).textSelection(.enabled)
        }
        .accessibilityElement(children: .combine)
    }
}
