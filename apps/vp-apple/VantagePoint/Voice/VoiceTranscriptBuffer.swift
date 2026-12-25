import Foundation

struct VoiceTranscriptSpan: Sendable {
    let range: NSRange
    let start: TimeInterval
    let end: TimeInterval
}

/// 認識の途中経過を、確定した句と話している途中の句に分けて持つ。
/// 認識器は、句が変わると前の句を落とした結果を返すことも、全体を返し直すこともある。
struct VoiceTranscriptBuffer {
    private(set) var committedSegments: [String] = []
    private(set) var activeSegment = ""
    private var activeStart: TimeInterval?
    private var activeEnd: TimeInterval?
    private var committedThrough: TimeInterval?

    var transcript: String {
        VoiceTranscriptMerger.combinedTranscript(committedSegments: committedSegments, activeSegment: activeSegment)
    }

    mutating func update(text: String, start: TimeInterval?, end: TimeInterval?, spans: [VoiceTranscriptSpan] = []) {
        var candidate = text
        var candidateStart = start
        if let floor = committedThrough, let start, start < floor {
            guard let firstNewSpan = spans.first(where: { $0.start >= floor }),
                  firstNewSpan.range.location >= 0,
                  firstNewSpan.range.location <= (text as NSString).length,
                  let suffixRange = Range(NSRange(location: firstNewSpan.range.location,
                                                 length: (text as NSString).length - firstNewSpan.range.location), in: text)
            else { return }
            candidate = String(text[suffixRange])
            candidateStart = firstNewSpan.start
        }
        guard !candidate.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        if let start = candidateStart, let end, start.isFinite, end.isFinite, end >= start,
           let activeStart, let activeEnd,
           start > activeStart, start >= activeEnd {
            appendActiveSegment()
            committedThrough = activeEnd
        }
        activeSegment = candidate
        activeStart = candidateStart
        activeEnd = end
    }

    mutating func commit() {
        appendActiveSegment()
        activeStart = nil
        activeEnd = nil
        committedThrough = nil
    }

    private mutating func appendActiveSegment() {
        let text = activeSegment.trimmingCharacters(in: .whitespacesAndNewlines)
        if !text.isEmpty { committedSegments.append(text) }
        activeSegment = ""
    }
}
