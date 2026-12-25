import CreoUI
import SwiftUI
import UIKit

/// 録音中だけ、入力欄の上に出す。
struct VoiceStatusBar: View {
    let isStarting: Bool
    let level: Double
    let onCancel: () -> Void
    let onFinish: () -> Void
    @Environment(\.creoTheme) private var theme

    var body: some View {
        HStack(spacing: CreoUITokens.spacingS) {
            VoiceLevelBars(level: level).padding(.leading, CreoUITokens.spacingS)
            Text(isStarting ? "マイクを起動中…" : "聴いています…").creoText(.bodyHelper)
            Spacer()
            button("音声入力を取り消す", "xmark", theme.textPrimary, "voice-cancel", onCancel)
            button("音声入力を確定", "checkmark", theme.brandPrimary, "voice-finish", onFinish)
        }
        .foregroundStyle(theme.textPrimary)
        .padding(.horizontal, CreoUITokens.spacingS)
        .background(theme.surfaceSurface, in: .rect(cornerRadius: 22))
        .overlay(RoundedRectangle(cornerRadius: 22).stroke(theme.surfaceBorder))
    }

    private func button(_ label: String, _ icon: String, _ color: Color, _ id: String, _ action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: icon).font(.body.bold()).foregroundStyle(color).frame(width: 44, height: 44).contentShape(.circle)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
        .accessibilityIdentifier(id)
    }
}

private struct VoiceLevelBars: View {
    let level: Double
    @Environment(\.creoTheme) private var theme
    private let weights: [Double] = [0.45, 0.8, 1.0, 0.75, 0.45]

    var body: some View {
        HStack(spacing: 2.5) {
            ForEach(Array(weights.enumerated()), id: \.offset) { _, weight in
                Capsule().fill(theme.brandPrimary).frame(width: 3, height: 4 + level * 14 * weight)
            }
        }
        .frame(height: 18)
        .accessibilityHidden(true)
    }
}

/// 音声が使えない時の案内。文字の入力は妨げない。
struct VoiceErrorNotice: View {
    let message: String
    let needsSettings: Bool
    let onDismiss: () -> Void
    @Environment(\.creoTheme) private var theme
    @Environment(\.openURL) private var openURL

    var body: some View {
        HStack(spacing: CreoUITokens.spacingS) {
            Text(message).creoText(.bodyHelper).foregroundStyle(theme.semanticError)
            Spacer()
            if needsSettings, let url = URL(string: UIApplication.openSettingsURLString) {
                Button { openURL(url) } label: {
                    Text("設定を開く").creoText(.bodyHelper).foregroundStyle(theme.brandPrimary)
                        .frame(minHeight: 44).contentShape(.rect)
                }
            }
            Button(action: onDismiss) { Image(systemName: "xmark").frame(width: 44, height: 44).contentShape(.circle) }
                .accessibilityLabel("音声の案内を閉じる")
        }
        .buttonStyle(.plain)
        .foregroundStyle(theme.textPrimary)
        .padding(.leading, CreoUITokens.spacingS)
    }
}
