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
    /// 履歴で差し替える前の行が、今はどの行か。`isSame` が false なら、その行は無くなっていて、次に残った行を返す。
    ///
    /// id は並び順の番号なので、履歴に載らない回答済みのカードや、長い会話で切り落とされた先頭の分だけずれる。中身で突き合わせる。
    func row(for rowID: String, in old: ConversationState) -> (id: String, isSame: Bool)? {
        guard let from = old.items.firstIndex(where: { rowID == "item-\($0.id)" || rowID == "group-\($0.id)" }) else { return nil }
        let changes = items.map(\.fingerprint).difference(from: old.items.map(\.fingerprint))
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
    /// 再生し直しても変わらない見分け。長い文は頭だけで足りる。
    var fingerprint: String {
        switch kind {
        case .user(let message): "u" + message.text.prefix(200)
        case .assistant(let message): "a" + message.text.prefix(200)
        case .thinking(let text): "t" + text.prefix(200)
        case .tool(let tool): "c" + tool.callID
        case .prompt(let card): "p" + card.requestID
        case .notice(let text): "n" + text
        case .error(let text): "e" + text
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
