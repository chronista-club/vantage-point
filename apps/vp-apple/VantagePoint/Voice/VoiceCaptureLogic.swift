import Foundation

enum VoiceAudioMath {
    nonisolated static func rms(_ samples: [Float]) -> Double {
        guard !samples.isEmpty else { return 0 }
        var sum = 0.0
        for sample in samples {
            let value = Double(sample)
            sum += value * value
        }
        return (sum / Double(samples.count)).squareRoot()
    }

    nonisolated static func rms(_ samples: Span<Float>) -> Double {
        guard !samples.isEmpty else { return 0 }
        var sum = 0.0
        for index in samples.indices {
            let value = Double(samples[index])
            sum += value * value
        }
        return (sum / Double(samples.count)).squareRoot()
    }

    nonisolated static func normalizedLevel(rms: Double) -> Double {
        guard rms.isFinite else { return 0 }
        return min(1.0, max(0.0, rms * 4.2))
    }
}

enum VoiceTranscriptMerger {
    static func combinedTranscript(committedSegments: [String], activeSegment: String) -> String {
        (committedSegments + [activeSegment])
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
            .joined(separator: "\n")
    }

    static func mergeDraft(base: String, spoken: String) -> String {
        let trimmedSpoken = spoken.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedSpoken.isEmpty else { return base }
        if base.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return trimmedSpoken
        }
        let cleanBase = base.hasSuffix("\n") ? String(base.dropLast()) : base
        return "\(cleanBase)\n\(trimmedSpoken)"
    }
}

enum VoicePromptBuilder {
    /// 話す言葉は、端末の優先言語の先頭とみなす。
    static func localeIdentifier(preferredLanguages: [String] = Locale.preferredLanguages) -> String {
        for raw in preferredLanguages {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                return trimmed
            }
        }
        return "en-US"
    }
}
