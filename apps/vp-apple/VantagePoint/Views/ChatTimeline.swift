import CreoUI
import SwiftUI

struct ChatTimeline: View {
    let target: ConversationTarget
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme
    /// 開いた時の読み位置。開いている間は変えない。
    @State private var initial: ScrollMemory
    /// 本人が上へ戻って読んでいる間は、新しい応答で画面を動かさない。
    @State private var follows: Bool
    @State private var isAtBottom = false
    /// 画面の上端にかかっている行と、その位置。スクロールのたびに変わるので、描画には使わない。
    @State private var top = TopRow()
    /// 前の読み位置へ戻している間は、途中で末尾が見えても、追いついたとみなさない。
    @State private var isRestoring: Bool
    /// 前の読み位置に戻るまで隠す。戻す前の、会話の先頭が一瞬見えるのを防ぐ。
    @State private var isPlaced: Bool
    /// 続けて戻した時は、最後の 1 回が終わるまで待つ。
    @State private var restoring: Task<Void, Never>?

    private static let bottom = "bottom"
    private nonisolated static let spacing: CGFloat = 12

    init(target: ConversationTarget, memory: ScrollMemory) {
        self.target = target
        _initial = State(initialValue: memory)
        _follows = State(initialValue: memory.followsBottom)
        _isRestoring = State(initialValue: !memory.followsBottom)
        _isPlaced = State(initialValue: memory.followsBottom)
    }

    var body: some View {
        // 閉じていく間に、選び直された別の会話を描かない（その見え方で、この会話の読み位置を書き換えてしまう）。
        let conversation = store.conversation(for: target) ?? ConversationState()
        let first = conversation.plan.isEmpty ? conversation.timeline.first?.id : ConversationState.planRow
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: Self.spacing) {
                    if !conversation.plan.isEmpty { tracked(ConversationState.planRow, isFirst: true) { PlanCard(entries: conversation.plan) } }
                    ForEach(conversation.timeline) { segment in
                        tracked(segment.id, isFirst: segment.id == first) {
                            switch segment {
                            case .single(let item): ChatItemView(item: item, target: target)
                            case .group(let group): ActivityGroupView(group: group, target: target)
                            }
                        }
                    }
                    ForEach(conversation.codexInteractions) { request in tracked(request.id, isFirst: false) { CodexCard(request: request) } }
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
                    Color.clear.frame(height: 1)
                        .onGeometryChange(for: Bool.self) { geometry in
                            // LazyVStack は見える前から行を作るので、onAppear では末尾に着いたと言えない。
                            guard let visible = geometry.bounds(of: .scrollView) else { return false }
                            return visible.maxY >= -24
                        } action: { isAtBottom = $0 }
                        .onDisappear { isAtBottom = false }
                        // まだ作られていない行へも飛べるよう、一番外側に付ける。
                        .id(Self.bottom)
                }
                .padding(CreoUITokens.spacingM)
                .frame(maxWidth: CreoUITokens.layoutContainerM)
                .frame(maxWidth: .infinity)
            }
            .opacity(isPlaced ? 1 : 0)
            .defaultScrollAnchor(initial.followsBottom ? .bottom : .top)
            .scrollDismissesKeyboard(.interactively)
            .overlay {
                if conversation.items.isEmpty, !conversation.isReplaying {
                    Text("思いついたことを、そのまま書いてみてください。").creoText(.bodyHelper).foregroundStyle(theme.textTertiary)
                }
            }
            .overlay(alignment: .bottom) {
                if !follows, !isAtBottom, !conversation.items.isEmpty { latestPill(proxy) }
            }
            .simultaneousGesture(DragGesture()
                .onChanged { if $0.translation.height > 10 { follows = false } }
                .onEnded { drag in
                    // 上へ払った時は、指を離した後も惰性で離れていく。
                    let coasting = drag.predictedEndTranslation.height - drag.translation.height
                    if isAtBottom, coasting < 24 { follows = true }
                })
            .onChange(of: conversation.submission?.id) { _, id in if id != nil { follows = true } }
            .onChange(of: conversation.revision) { if follows { jump(proxy, to: Self.bottom, anchor: .bottom) } }
            .onChange(of: isAtBottom) { _, now in if now, !isRestoring { follows = true } }
            .onChange(of: follows) {
                if follows {
                    // 戻している途中で最新を選んだら、そちらを優先する。
                    restoring?.cancel()
                    (isRestoring, isPlaced) = (false, true)
                }
                remember()
            }
            .onAppear { if !initial.followsBottom { restore(initial, proxy) } }
            .onChange(of: store.scrollRequest) { _, request in
                guard let request, request.target == target, !follows else { return }
                restore(request.memory, proxy)
            }
        }
    }

    /// 画面の上端にかかっている間、その位置を覚える行。
    private func tracked(_ id: String, isFirst: Bool, @ViewBuilder _ row: () -> some View) -> some View {
        row()
            .onGeometryChange(for: TopRow.Place?.self) { TopRow.Place($0, isFirst: isFirst) } action: { place in
                guard let place else { return }
                (top.id, top.place) = (id, place)
                remember()
            }
            .id(id)
    }

    /// 覚えた位置へ戻す。離れている間に行の高さが変わっていたら、行を画面に出して今の高さを測り、もう一度合わせる。
    private func restore(_ memory: ScrollMemory, _ proxy: ScrollViewProxy) {
        isRestoring = true
        if let anchor = memory.anchorID { place(proxy, anchor, memory.anchorOffset, room: memory.anchorRoom) }
        restoring?.cancel()
        restoring = Task {
            do {
                try await Task.sleep(for: .milliseconds(50))
                if let anchor = memory.anchorID, top.id != anchor || abs(top.place.offset - memory.anchorOffset) > 2 {
                    jump(proxy, to: anchor, anchor: .top)
                    try await Task.sleep(for: .milliseconds(50))
                    // 縮んでいたら、行の終わりまでにする。
                    if top.id == anchor { place(proxy, anchor, min(memory.anchorOffset, top.place.height), room: top.place.room) }
                }
                try await Task.sleep(for: .milliseconds(50))
            } catch { return }
            isRestoring = false
            isPlaced = true
        }
    }

    /// 行の上端を、画面の上端より `offset` だけ上に置く。
    /// `scrollTo` は行の上端を「割合 ×（画面の高さ − 行の高さ）」に置くので、そこから割合を求める。
    private func place(_ proxy: ScrollViewProxy, _ id: String, _ offset: CGFloat, room: CGFloat) {
        jump(proxy, to: id, anchor: abs(room) < 1 ? .top : UnitPoint(x: 0.5, y: -offset / room))
    }

    private func latestPill(_ proxy: ScrollViewProxy) -> some View {
        Button {
            follows = true
            jump(proxy, to: Self.bottom, anchor: .bottom)
        } label: {
            Text("↓ 最新へ").creoText(.bodyHelper).padding(.horizontal, 14).frame(minHeight: 36)
                .background(theme.surfaceSurface, in: .capsule)
                .overlay(Capsule().stroke(theme.surfaceBorder))
                .frame(minHeight: 44).contentShape(.rect)
        }
        .buttonStyle(.plain)
        .padding(.bottom, CreoUITokens.spacingXs)
        .accessibilityIdentifier("jump-latest")
    }

    /// 位置を動かすのはここだけ。`scrollPosition(id:)` を併用すると、前の行へ引き戻されて動かないことがある。
    /// 切り替えや再生で、上から下へ流れて見えないよう、動きを付けない。
    private func jump(_ proxy: ScrollViewProxy, to id: String, anchor: UnitPoint) {
        var transaction = Transaction()
        transaction.disablesAnimations = true
        withTransaction(transaction) { proxy.scrollTo(id, anchor: anchor) }
    }

    private func remember() {
        // 戻している途中の位置で、覚えていた位置を上書きしない。
        guard !isRestoring else { return }
        store.rememberScroll(follows ? ScrollMemory() : ScrollMemory(followsBottom: false, anchorID: top.id, anchorOffset: top.place.offset, anchorRoom: top.place.room), for: target)
    }

    private final class TopRow {
        struct Place: Equatable {
            /// 行の上端から、画面の上端までの距離。
            var offset: CGFloat = 0
            var height: CGFloat = 0
            /// 画面の高さと行の高さの差。
            var room: CGFloat = 0

            init() {}

            /// 画面の上端にかかっている行（下の行との隙間も含む）だけが値を持つ。先頭の行は、上の余白が見えている間も持つ。
            init?(_ geometry: GeometryProxy, isFirst: Bool) {
                guard let visible = geometry.bounds(of: .scrollView),
                      visible.minY >= -1 || isFirst, visible.minY < geometry.size.height + ChatTimeline.spacing - 1 else { return nil }
                (offset, height) = (visible.minY, geometry.size.height)
                room = visible.height - height
            }
        }

        var id: String?
        var place = Place()
    }
}

private struct ChatItemView: View {
    let item: ChatItem
    let target: ConversationTarget
    @Environment(CockpitStore.self) private var store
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
        case .notice(let text):
            VStack(alignment: .leading, spacing: 0) {
                Label(text, systemImage: "info.circle").creoText(.bodyCaption).foregroundStyle(theme.textSecondary)
                if item.kind.isTruncatedHistoryNotice { newSessionButton }
            }
        case .error(let text): Label(text, systemImage: "exclamationmark.triangle").creoText(.bodyHelper).foregroundStyle(theme.semanticError)
        }
    }

    private var newSessionButton: some View {
        Button { store.createNextChat(after: target) } label: {
            Text("+ 新しいセッション").creoText(.bodyHelper).foregroundStyle(theme.textPrimary)
                .padding(.horizontal, 12).frame(minHeight: 32)
                .background(theme.surfaceBgSubtle, in: .capsule)
                .overlay(Capsule().stroke(theme.surfaceBorder))
                .frame(minHeight: 44).contentShape(.rect)
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("notice-new-session")
    }
}

/// 続いた作業を 1 行にたたむ。開くと、1 件ずつの行が並ぶ。
private struct ActivityGroupView: View {
    let group: ActivityGroup
    let target: ConversationTarget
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
                    ForEach(group.items) { item in ChatItemView(item: item, target: target) }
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
