import CreoUI
import SwiftUI

/// 親指で押せる大きさの選択肢。
private struct ChoiceRow: View {
    let label: String
    var detail = ""
    let isOn: Bool
    let isMulti: Bool
    let action: () -> Void
    @Environment(\.creoTheme) private var theme

    var body: some View {
        Button(action: action) {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Image(systemName: isMulti ? (isOn ? "checkmark.square.fill" : "square") : (isOn ? "largecircle.fill.circle" : "circle"))
                    .foregroundStyle(isOn ? theme.brandPrimary : theme.textTertiary)
                VStack(alignment: .leading, spacing: 2) {
                    Text(label).creoText(.body)
                    if !detail.isEmpty { Text(detail).creoText(.bodyCaption).foregroundStyle(theme.textSecondary) }
                }
                Spacer(minLength: 0)
            }
            .padding(12).frame(minHeight: 48)
            .background(isOn ? theme.brandPrimarySubtle : theme.surfaceBgSubtle, in: .rect(cornerRadius: CreoUITokens.radiusM))
            .contentShape(.rect)
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(isOn ? .isSelected : [])
    }
}

private struct WideButton: View {
    let title: String
    var isPrimary = true
    let action: () -> Void

    var body: some View {
        CreoButton(variant: isPrimary ? .primary : .secondary, action: action) { Text(title).frame(maxWidth: .infinity) }
    }
}

private struct CardFrame<Content: View>: View {
    let icon: String
    let title: String
    var isActive = true
    @ViewBuilder let content: Content
    @Environment(\.creoTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label(title, systemImage: icon).creoText(.bodyEmphasis).foregroundStyle(isActive ? theme.semanticWarningText : theme.textTertiary)
            content
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(theme.surfaceSurface, in: .rect(cornerRadius: CreoUITokens.radiusL))
        .overlay(RoundedRectangle(cornerRadius: CreoUITokens.radiusL).stroke(isActive ? theme.semanticWarning : theme.surfaceBorder))
    }
}

struct PromptCardView: View {
    let card: PromptCard
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme

    private var title: String {
        guard let permission = card.permission else { return "質問" }
        return permission.isPlan ? "計画の承認" : "許可の確認"
    }

    var body: some View {
        CardFrame(icon: card.permission == nil ? "questionmark.bubble" : "hand.raised", title: title, isActive: card.phase == .open) {
            switch card.phase {
            case .expired: Text("この確認は終わっています。").creoText(.bodyHelper).foregroundStyle(theme.textTertiary)
            case .answered, .sending, .checking:
                ForEach(card.questions) { Text($0.question).creoText(.bodyHelper) }
                HStack {
                    if card.phase != .answered { ProgressView().controlSize(.small) }
                    Text(card.summary ?? "").creoText(.bodyEmphasis)
                }
                if card.phase == .checking { Text("届いたか確かめています…").creoText(.bodyCaption).foregroundStyle(theme.textTertiary) }
            case .open:
                if let permission = card.permission { permissionBody(permission) } else { questionBody }
                if let error = card.error { Text(error).creoText(.bodyCaption).foregroundStyle(theme.semanticError) }
            }
        }
    }

    @ViewBuilder private func permissionBody(_ permission: PermissionPrompt) -> some View {
        if let text = permission.description, !text.isEmpty { Text(text).creoText(.body) }
        if permission.isPlan, let plan = permission.input["plan"]?.string {
            MarkdownView(text: plan)
        } else {
            Text(permission.displayName ?? permission.toolName).font(.footnote.bold())
            // 許可の判断材料なので、省略せず全部見せる。
            CodeText(text: permission.input["command"]?.string ?? permission.input.displayText)
        }
        HStack {
            WideButton(title: "拒否", isPrimary: false) { store.respond(card.requestID, .deny, summary: "拒否しました") }
            WideButton(title: permission.isPlan ? "この計画で進める" : "許可") { store.respond(card.requestID, .allow, summary: "許可しました") }
        }
    }

    @ViewBuilder private var questionBody: some View {
        ForEach(card.questions) { question in
            QuestionFields(question: question, draft: store.binding(card.requestID, question.answerKey))
        }
        let answers = Dictionary(card.questions.map { ($0.answerKey, store.answerDraft(card.requestID, $0.answerKey).resolved(multiSelect: $0.multiSelect)) }, uniquingKeysWith: { $1 })
        HStack {
            WideButton(title: "答えない", isPrimary: false) { store.respond(card.requestID, .cancelQuestion, summary: "回答せずに進めました") }
            WideButton(title: "回答する") {
                store.respond(card.requestID, .answer(answers), summary: card.questions.compactMap { answers[$0.answerKey] }.joined(separator: " / "))
            }
            .disabled(answers.isEmpty || answers.values.contains(""))
        }
    }
}

private struct QuestionFields: View {
    let question: Question
    @Binding var draft: AnswerDraft
    @Environment(\.creoTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if !question.header.isEmpty { Text(question.header).creoText(.bodyCaption).foregroundStyle(theme.textTertiary) }
            Text(question.question).creoText(.bodyEmphasis)
            ForEach(Array(question.options.enumerated()), id: \.offset) { _, option in
                ChoiceRow(label: option.label, detail: option.description, isOn: draft.selected.contains(option.label), isMulti: question.multiSelect) {
                    draft.toggle(option.label, multiSelect: question.multiSelect)
                }
            }
            if question.options.isEmpty {
                field.onAppear { draft.usesOther = true }
            } else {
                ChoiceRow(label: "自分で書く", isOn: draft.usesOther, isMulti: question.multiSelect) { draft.toggleOther(multiSelect: question.multiSelect) }
                if draft.usesOther { field }
            }
        }
    }

    @ViewBuilder private var field: some View {
        if question.isSecret {
            SecureField("回答", text: $draft.other).textFieldStyle(.roundedBorder)
        } else {
            TextField("回答", text: $draft.other, axis: .vertical).lineLimit(1...5).textFieldStyle(.roundedBorder)
        }
    }
}

struct CodexCard: View {
    let request: CodexInteraction
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme

    private func isAllowed(_ q: Question) -> Bool { store.answerDraft(request.requestID, q.id).selected == ["allow"] }
    private var wholeSession: Bool { store.answerDraft(request.requestID, "scope").selected == ["session"] }

    private var permissions: [Question] { request.questions.filter { $0.id != "scope" } }

    private var answers: [String: String] {
        if request.isPermissions {
            var out = Dictionary(permissions.map { ($0.id, isAllowed($0) ? "allow" : "deny") }, uniquingKeysWith: { $1 })
            out["scope"] = wholeSession ? "session" : "turn"
            return out
        }
        return Dictionary(request.questions.map { ($0.id, store.answerDraft(request.requestID, $0.id).resolved(multiSelect: false)) }, uniquingKeysWith: { $1 })
    }

    private var isReady: Bool {
        guard request.canAccept, !request.needsForm else { return false }
        return request.isPermissions ? permissions.contains(where: isAllowed) : !answers.values.contains("")
    }

    var body: some View {
        CardFrame(icon: "hand.raised", title: request.title) {
            if !request.details.isEmpty { CodeText(text: request.details) }
            if request.isPermissions {
                ForEach(permissions) { q in
                    ChoiceRow(label: q.question, isOn: isAllowed(q), isMulti: true) {
                        store.setAnswerDraft(AnswerDraft(selected: isAllowed(q) ? [] : ["allow"]), request.requestID, q.id)
                    }
                }
                if request.questions.contains(where: { $0.id == "scope" }) {
                    Toggle("このセッションの間ずっと許可", isOn: Binding(
                        get: { wholeSession }, set: { store.setAnswerDraft(AnswerDraft(selected: $0 ? ["session"] : []), request.requestID, "scope") }))
                }
            } else {
                ForEach(request.questions) { q in
                    QuestionFields(question: q, draft: store.binding(request.requestID, q.id))
                }
            }
            if request.needsForm { Text("入力フォームへの回答は、Mac で行ってください。").creoText(.bodyHelper) }
            if let error = request.error { Text(error).creoText(.bodyCaption).foregroundStyle(theme.semanticError) }
            HStack {
                WideButton(title: request.cancelsTurnOnDeny ? "許可せず中断" : request.questions.isEmpty || request.isPermissions ? "拒否" : "答えない", isPrimary: false) {
                    store.respond(request.requestID, .deny, summary: "")
                }
                WideButton(title: request.phase == .sending ? "送信中…" : request.phase == .checking ? "確認中…" : request.questions.isEmpty || request.isPermissions ? "許可" : "回答する") {
                    store.respond(request.requestID, request.questions.isEmpty ? .allow : .answer(answers), summary: "")
                }.disabled(!isReady)
            }.disabled(request.phase != .open)
        }
    }
}

struct PlanCard: View {
    let entries: [PlanEntry]
    @State private var isOpen = true
    @Environment(\.creoTheme) private var theme

    var body: some View {
        DisclosureGroup("計画 \(entries.count { $0.status == "completed" })/\(entries.count)", isExpanded: $isOpen) {
            VStack(alignment: .leading, spacing: 8) {
                ForEach(Array(entries.enumerated()), id: \.offset) { _, entry in
                    let done = entry.status == "completed", active = entry.status == "in_progress"
                    Label { Text(entry.content).strikethrough(done) } icon: {
                        Image(systemName: done ? "checkmark.circle.fill" : active ? "circle.dotted.circle" : "circle")
                            .foregroundStyle(done ? theme.semanticSuccess : active ? theme.brandPrimary : theme.textTertiary)
                    }
                    .creoText(.bodyHelper).foregroundStyle(done ? theme.textTertiary : theme.textPrimary)
                    .accessibilityValue(done ? "完了" : active ? "進行中" : "未着手")
                }
            }.frame(maxWidth: .infinity, alignment: .leading).padding(.top, 8)
        }
        .padding(14)
        .background(theme.surfaceSurface, in: .rect(cornerRadius: CreoUITokens.radiusL))
    }
}

private extension CockpitStore {
    /// 書きかけの回答は store に置く。カードの View は、lane の切り替えや履歴の再生で作り直される。
    func binding(_ requestID: String, _ question: String) -> Binding<AnswerDraft> {
        Binding(get: { self.answerDraft(requestID, question) }, set: { self.setAnswerDraft($0, requestID, question) })
    }
}
