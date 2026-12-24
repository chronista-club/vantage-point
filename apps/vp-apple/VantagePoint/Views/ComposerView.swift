import CreoUI
import SwiftUI

struct ComposerView: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme
    @FocusState private var isTyping: Bool

    var body: some View {
        @Bindable var store = store
        HStack(alignment: .bottom, spacing: 8) {
            // 音声は iOS のキーボードの音声入力を使う。
            TextField("話すか、入力", text: $store.draft, axis: .vertical)
                .lineLimit(1...6).creoText(.body)
                .padding(.horizontal, 16).padding(.vertical, 10).frame(minHeight: 44)
                .background(theme.surfaceSurface, in: .rect(cornerRadius: 22))
                .focused($isTyping)
                .accessibilityIdentifier("composer")
            if store.conversation?.isStreaming == true {
                button("停止", "stop.fill", theme.semanticError) { store.interrupt() }
            } else {
                button("送信", "arrow.up", store.canSend ? theme.brandPrimary : theme.surfaceBorder) {
                    store.send()
                    isTyping = false
                }
                    .disabled(!store.canSend)
            }
        }
        .padding(CreoUITokens.spacingS)
        .frame(maxWidth: CreoUITokens.layoutContainerM)
    }

    private func button(_ label: String, _ icon: String, _ color: Color, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: icon).font(.body.bold()).foregroundStyle(theme.surfaceBgBase)
                .frame(width: 44, height: 44).background(color, in: .circle)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
    }
}
