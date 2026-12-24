import CreoUI
import SwiftUI

struct ChatTimeline: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme
    /// 本人が上へ戻って読んでいる間は、新しい応答で画面を動かさない。
    @State private var follows = true

    var body: some View {
        let conversation = store.conversation ?? ConversationState()
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    if !conversation.plan.isEmpty { PlanCard(entries: conversation.plan) }
                    ForEach(conversation.timeline) { segment in
                        switch segment {
                        case .single(let item): ChatItemView(item: item)
                        case .group(let group): ActivityGroupView(group: group)
                        }
                    }
                    ForEach(conversation.codexInteractions) { CodexCard(request: $0).id($0.id) }
                    if store.isWaitingWithoutCard {
                        Label("この lane は返事を待っています。ここを開く前に出た質問は届かないため、Mac で回答してください。", systemImage: "hand.raised")
                            .creoText(.bodyHelper).foregroundStyle(theme.semanticWarningText)
                    }
                    if conversation.isStreaming {
                        HStack(spacing: 8) {
                            ProgressView().controlSize(.small)
                            Text(conversation.nowLine ?? "考えています…").creoText(.bodyCaption).foregroundStyle(theme.textTertiary).lineLimit(1)
                        }
                    }
                    Color.clear.frame(height: 1).id("bottom").onAppear { follows = true }
                }
                .padding(CreoUITokens.spacingM)
                .frame(maxWidth: CreoUITokens.layoutContainerM)
                .frame(maxWidth: .infinity)
            }
            .defaultScrollAnchor(.bottom)
            .scrollDismissesKeyboard(.interactively)
            .overlay {
                if conversation.items.isEmpty, !conversation.isReplaying {
                    Text("思いついたことを、そのまま書いてみてください。").creoText(.bodyHelper).foregroundStyle(theme.textTertiary)
                }
            }
            .simultaneousGesture(DragGesture().onChanged { if $0.translation.height > 10 { follows = false } })
            .onChange(of: conversation.submission?.id) { _, id in if id != nil { follows = true } }
            .onChange(of: conversation.revision) { if follows { proxy.scrollTo("bottom", anchor: .bottom) } }
        }
    }
}

private struct ChatItemView: View {
    let item: ChatItem
    @Environment(\.creoTheme) private var theme

    var body: some View {
        switch item.kind {
        case .user(let message):
            Text(message.text).creoText(.body).textSelection(.enabled)
                .padding(12)
                .background(theme.brandPrimarySubtle, in: .rect(cornerRadius: CreoUITokens.radiusL))
                .frame(maxWidth: .infinity, alignment: .trailing)
                .padding(.leading, 40)
        case .assistant(let message): MarkdownView(text: message.text)
        case .thinking(let text): Fold(title: "思考", icon: "brain", text: text)
        case .tool(let tool): ToolRow(tool: tool)
        case .prompt(let card): PromptCardView(card: card)
        case .notice(let text): Label(text, systemImage: "info.circle").creoText(.bodyCaption).foregroundStyle(theme.textSecondary)
        case .error(let text): Label(text, systemImage: "exclamationmark.triangle").creoText(.bodyHelper).foregroundStyle(theme.semanticError)
        }
    }
}

/// 続いた作業を 1 行にたたむ。開くと、1 件ずつの行が並ぶ。
private struct ActivityGroupView: View {
    let group: ActivityGroup
    @State private var isOpen = false
    @Environment(\.creoTheme) private var theme

    var body: some View {
        let summary = group.summary
        VStack(alignment: .leading, spacing: 6) {
            Button { isOpen.toggle() } label: {
                HStack(spacing: 8) {
                    if summary.isRunning {
                        ProgressView().controlSize(.mini)
                    } else if summary.failedTools > 0 {
                        Image(systemName: "xmark").foregroundStyle(theme.semanticError)
                    } else {
                        Image(systemName: "checkmark").foregroundStyle(theme.semanticSuccess)
                    }
                    Text(summary.label).font(.footnote.bold()).lineLimit(1).layoutPriority(1)
                    Text(summary.preview).font(.footnote.monospaced()).foregroundStyle(theme.textTertiary).lineLimit(1).truncationMode(.middle)
                    Spacer(minLength: 0)
                    Image(systemName: isOpen ? "chevron.down" : "chevron.right").font(.caption2).foregroundStyle(theme.textTertiary)
                }
                .padding(.horizontal, 12).frame(minHeight: 44)
                .background(theme.surfaceBgSubtle, in: .rect(cornerRadius: CreoUITokens.radiusM))
                .contentShape(.rect)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("activity-group")
            .accessibilityValue(isOpen ? "開いています" : "閉じています")
            if isOpen {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(group.items) { item in ChatItemView(item: item) }
                }
                .padding(.leading, 12)
                .overlay(alignment: .leading) { Rectangle().fill(theme.surfaceBorder).frame(width: 1) }
                .padding(.leading, 12)
            }
        }.foregroundStyle(theme.textSecondary)
    }
}

private struct Fold: View {
    let title: String
    let icon: String
    let text: String
    @State private var isOpen = false
    @Environment(\.creoTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button { isOpen.toggle() } label: {
                Label(title, systemImage: isOpen ? "chevron.down" : icon).creoText(.bodyCaption)
                    .padding(.horizontal, 10).frame(minHeight: 32)
                    .background(theme.surfaceBgSubtle, in: .capsule)
                    .frame(minHeight: 44).contentShape(.rect)
            }.buttonStyle(.plain)
            if isOpen { Text(text).creoText(.bodyHelper).textSelection(.enabled) }
        }.foregroundStyle(theme.textSecondary)
    }
}

private struct ToolRow: View {
    let tool: ToolCall
    @State private var isOpen = false
    @Environment(\.creoTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button { isOpen.toggle() } label: {
                HStack(spacing: 6) {
                    switch tool.status {
                    case .running: ProgressView().controlSize(.mini)
                    case .done: Image(systemName: "checkmark").foregroundStyle(theme.semanticSuccess)
                    case .failed: Image(systemName: "xmark").foregroundStyle(theme.semanticError)
                    }
                    Text(tool.name).font(.footnote.bold())
                    Text(tool.summary).font(.footnote.monospaced()).foregroundStyle(theme.textTertiary).lineLimit(1).truncationMode(.middle)
                    Spacer(minLength: 0)
                }
                .frame(minHeight: 36).contentShape(.rect)
            }.buttonStyle(.plain)
            if isOpen {
                // 長い結果を丸ごと並べると画面が固まるので、頭だけ見せる。
                CodeText(text: String([tool.input.displayText, tool.result ?? ""].filter { !$0.isEmpty }.joined(separator: "\n\n").prefix(4000)))
            }
        }.foregroundStyle(theme.textSecondary)
    }
}

struct CodeText: View {
    let text: String
    @Environment(\.creoTheme) private var theme

    var body: some View {
        ScrollView(.horizontal) {
            Text(text).font(.footnote.monospaced()).textSelection(.enabled).padding(10)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(theme.surfaceSurface, in: .rect(cornerRadius: CreoUITokens.radiusM))
    }
}

struct MarkdownView: View {
    let text: String
    @Environment(\.creoTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(Array(MarkdownBlock.parse(text).enumerated()), id: \.offset) { _, block in view(block) }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .textSelection(.enabled)
    }

    @ViewBuilder private func view(_ block: MarkdownBlock) -> some View {
        switch block {
        case .heading(let level, let text): Text(Self.inline(text)).creoText(level == 1 ? .titleSubsection : level == 2 ? .titleCard : .bodyEmphasis).accessibilityAddTraits(.isHeader)
        case .paragraph(let text): Text(Self.inline(text)).creoText(.body)
        case .bullet(let text, let depth): listRow("•", text, depth)
        case .numbered(let n, let text, let depth): listRow("\(n).", text, depth)
        case .quote(let text):
            Text(Self.inline(text)).creoText(.body).foregroundStyle(theme.textSecondary).padding(.leading, 12)
                .overlay(alignment: .leading) { Rectangle().fill(theme.brandPrimary).frame(width: 3) }
        case .code(let text): CodeText(text: text)
        case .rule: Divider()
        case .table(let rows):
            ScrollView(.horizontal) {
                Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 6) {
                    ForEach(Array(rows.enumerated()), id: \.offset) { index, row in
                        GridRow {
                            ForEach(Array(row.enumerated()), id: \.offset) { _, cell in Text(Self.inline(cell)).creoText(index == 0 ? .bodyEmphasis : .bodyHelper) }
                        }
                        if index == 0 { Divider() }
                    }
                }
            }
        }
    }

    private func listRow(_ mark: String, _ text: String, _ depth: Int) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(mark).foregroundStyle(theme.textTertiary)
            Text(Self.inline(text))
        }.creoText(.body).padding(.leading, CGFloat(depth) * 16)
    }

    private static func inline(_ text: String) -> AttributedString {
        (try? AttributedString(markdown: text, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))) ?? AttributedString(text)
    }
}
