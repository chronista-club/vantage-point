import Foundation

/// 会話の表示単位。続いた作業（思考と tool）だけを束ね、それ以外は必ず単独で見せる。
/// 考え方は crates/vp-app/src/chat/model.rs の segment_timeline に合わせる。違いは、思考だけの続きも束ねること。
enum TimelineSegment: Sendable, Equatable, Identifiable {
    case single(ChatItem)
    case group(ActivityGroup)

    var id: String {
        switch self {
        case .single(let item): "item-\(item.id)"
        case .group(let group): group.id
        }
    }
}

struct ActivityGroup: Sendable, Equatable, Identifiable {
    /// 2 件以上。
    let items: [ChatItem]
    /// 会話の末尾にあり、応答がまだ続いている。
    let isLive: Bool

    /// 後ろに作業が増えても変わらない（開閉の状態を保つため）。
    var id: String { "group-\(items[0].id)" }

    var summary: ActivitySummary {
        let tools = items.compactMap { if case .tool(let tool) = $0.kind { tool } else { nil } }
        let running = tools.last { $0.status == .running }
        let isRunning = running != nil || isLive
        let preview = if isRunning {
            running?.oneLine ?? items.last?.activityLine
        } else {
            (tools.last { $0.status == .failed } ?? tools.last)?.oneLine ?? items.last?.activityLine
        }
        return ActivitySummary(
            totalTools: tools.count,
            doneTools: tools.count { $0.status != .running },
            failedTools: tools.count { $0.status == .failed },
            hasThinking: tools.count < items.count,
            isRunning: isRunning,
            preview: preview ?? "")
    }
}

struct ActivitySummary: Sendable, Equatable {
    var totalTools: Int
    /// 失敗で終わったものも含む。
    var doneTools: Int
    var failedTools: Int
    var hasThinking: Bool
    var isRunning: Bool
    var preview: String

    var label: String {
        guard totalTools > 0 else { return "思考" }
        let count = isRunning ? "ツール \(doneTools)/\(totalTools)" : "ツール \(totalTools) 件"
        return failedTools > 0 ? "\(count) · 失敗 \(failedTools)" : count
    }
}

extension ConversationState {
    var timeline: [TimelineSegment] {
        var segments: [TimelineSegment] = []
        var rest = items[...]
        while let first = rest.first {
            let run = rest.prefix { $0.isActivity }
            if run.count >= 2 {
                segments.append(.group(ActivityGroup(items: Array(run), isLive: isStreaming && run.endIndex == items.endIndex)))
                rest = rest[run.endIndex...]
            } else {
                segments.append(.single(first))
                rest = rest.dropFirst()
            }
        }
        return segments
    }
}

extension ConversationState {
    static let planRow = "plan"

    /// 履歴で差し替える前の行が、今はどの行か。`isSame` が false なら、その行は無くなっていて、次に残った行を返す。
    ///
    /// id は並び順の番号なので、履歴に載らない回答済みのカードや、長い会話で切り落とされた先頭の分だけずれる。中身で突き合わせる。
    func row(for rowID: String, in old: ConversationState) -> (id: String, isSame: Bool)? {
        // 番号の付いていない行（計画と codex のカード）は、id がそのまま中身を指す。
        if rowID == Self.planRow ? !plan.isEmpty : codexInteractions.contains(where: { $0.id == rowID }) { return (rowID, true) }
        guard let from = old.items.firstIndex(where: { rowID == "item-\($0.id)" || rowID == "group-\($0.id)" }) else { return nil }
        let changes = items.difference(from: old.items) { old, new in new.continues(old) }
        var removed: Set<Int> = [], inserted: Set<Int> = []
        for change in changes {
            switch change {
            case .remove(let offset, _, _): removed.insert(offset)
            case .insert(let offset, _, _): inserted.insert(offset)
            }
        }
        // 残ったものは、前後で同じ順に並んでいる。
        let kept = zip(old.items.indices.filter { !removed.contains($0) }, items.indices.filter { !inserted.contains($0) })
        guard let match = kept.first(where: { $0.0 >= from }) ?? Array(kept).last else { return nil }
        let id = items[match.1].id
        let row = timeline.first {
            switch $0 {
            case .single(let item): item.id == id
            case .group(let group): group.items.contains { $0.id == id }
            }
        }
        return row.map { ($0.id, match.0 == from) }
    }
}

private extension ChatItem {
    /// 差し替える前の `old` と同じ行か。読んでいる間に伸びた応答も、同じ行とみなす。
    func continues(_ old: ChatItem) -> Bool {
        func grown(_ new: String, _ old: String) -> Bool { old.isEmpty ? new.isEmpty : new.utf8.starts(with: old.utf8) }
        return switch (kind, old.kind) {
        case (.user(let new), .user(let old)): new.text == old.text
        case (.assistant(let new), .assistant(let old)): grown(new.text, old.text)
        case (.thinking(let new), .thinking(let old)): grown(new, old)
        case (.tool(let new), .tool(let old)): new.callID == old.callID
        case (.prompt(let new), .prompt(let old)): new.requestID == old.requestID
        default: kind == old.kind
        }
    }

    var isActivity: Bool {
        switch kind {
        case .thinking, .tool: true
        case .user, .assistant, .prompt, .notice, .error: false
        }
    }

    var activityLine: String? {
        switch kind {
        case .thinking(let text):
            text.split(whereSeparator: \.isNewline).lazy.map { $0.trimmingCharacters(in: .whitespaces) }.first { !$0.isEmpty }
        case .tool(let tool): tool.oneLine
        case .user, .assistant, .prompt, .notice, .error: nil
        }
    }
}

private extension ToolCall {
    var oneLine: String { [name, summary].filter { !$0.isEmpty }.joined(separator: " ") }
}
