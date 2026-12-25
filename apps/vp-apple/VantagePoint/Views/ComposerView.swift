import CreoUI
import SwiftUI

struct ComposerView: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme
    @Environment(\.scenePhase) private var scenePhase
    @FocusState private var isTyping: Bool
    @State private var voice = VoiceDictation()

    var body: some View {
        @Bindable var store = store
        VStack(spacing: CreoUITokens.spacingS) {
            if voice.isCapturing {
                VoiceStatusBar(isStarting: voice.speech.isStarting, level: voice.speech.micLevel,
                               onCancel: { voice.cancel(in: store) }, onFinish: { voice.finish(in: store) })
            } else if let message = voice.speech.errorMessage {
                VoiceErrorNotice(message: message, needsSettings: voice.speech.permissionDeniedKind != nil) { voice.dismissError() }
            }
            HStack(alignment: .bottom, spacing: 8) {
                TextField("メッセージを入力", text: $store.draft, axis: .vertical)
                    .lineLimit(1...6).creoText(.body)
                    .padding(.horizontal, 16).padding(.vertical, 10).frame(minHeight: 44)
                    .background(theme.surfaceSurface, in: .rect(cornerRadius: 22))
                    .focused($isTyping)
                    // 録音の間は、話した言葉が書き込まれる。手の入力と混ぜない。
                    .disabled(voice.isCapturing)
                    .accessibilityIdentifier("composer")
                button(voice.isCapturing ? "音声入力を終える" : "音声入力", "mic.fill",
                       foreground: voice.isCapturing ? theme.surfaceBgBase : theme.textPrimary,
                       background: voice.isCapturing ? theme.brandPrimary : theme.surfaceSurface) {
                    if voice.isCapturing { voice.finish(in: store) } else {
                        isTyping = false
                        voice.start(in: store)
                    }
                }
                .accessibilityIdentifier("voice-toggle")
                if store.conversation?.isStreaming == true {
                    button("停止", "stop.fill", background: theme.semanticError) { store.interrupt() }
                } else {
                    button("送信", "arrow.up", background: store.canSend ? theme.brandPrimary : theme.surfaceBorder) {
                        voice.finish(in: store)
                        store.send()
                        isTyping = false
                    }
                    .disabled(!store.canSend)
                }
            }
        }
        .padding(CreoUITokens.spacingS)
        .frame(maxWidth: CreoUITokens.layoutContainerM)
        .onChange(of: voice.speech.transcript) { voice.sync(to: store) }
        .onChange(of: store.target) { voice.leave() }
        .onChange(of: store.world?.id) { voice.leave() }
        .onChange(of: scenePhase) { if scenePhase == .background { voice.finish(in: store) } }
        .onDisappear { voice.leave() }
    }

    private func button(_ label: String, _ icon: String, foreground: Color? = nil, background: Color, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: icon).font(.body.bold()).foregroundStyle(foreground ?? theme.surfaceBgBase)
                .frame(width: 44, height: 44).background(background, in: .circle).contentShape(.circle)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
    }
}
