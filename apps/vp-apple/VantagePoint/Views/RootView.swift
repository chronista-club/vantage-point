import CreoUI
import SwiftUI

struct RootView: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme

    var body: some View {
        @Bindable var store = store
        Group {
            if store.world == nil { NavigationStack { WorldsView() } } else { CockpitView() }
        }
        .background(theme.surfaceBgBase)
        .sheet(item: $store.pendingPair) { PairConfirmView(link: $0) }
        .environment(\.openURL, OpenURLAction { url in
            // 会話の中のリンクから、ほかのアプリの操作やペアリングを起こさせない。
            ["http", "https"].contains(url.scheme) ? .systemAction : .discarded
        })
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
