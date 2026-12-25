import Dispatch
import Foundation
import Testing
@testable import VantagePoint

@Suite struct VoiceTranscriptTests {
    @Test func updatesOnlyTheCurrentPhrase() {
        var buffer = VoiceTranscriptBuffer()
        buffer.update(text: "明日の資料", start: 0.4, end: 1.1)
        buffer.update(text: "明日の資料を作る。", start: 0.35, end: 2.4)
        #expect(buffer.transcript == "明日の資料を作る。")
        buffer.update(text: "田中さん", start: 3.2, end: 4.0)
        buffer.update(text: "田中さんに送る。", start: 3.15, end: 5.1)
        #expect(buffer.transcript == "明日の資料を作る。\n田中さんに送る。")
        buffer.update(text: "", start: nil, end: nil)
        buffer.commit()
        buffer.commit()
        buffer.update(text: "予約する。", start: 0.1, end: 1.2)
        #expect(buffer.transcript == "明日の資料を作る。\n田中さんに送る。\n予約する。")
    }

    @Test func correctionsAndRepeatedWordsAreNeitherDuplicatedNorDropped() {
        var buffer = VoiceTranscriptBuffer()
        buffer.update(text: "資料", start: 0, end: 0.8)
        buffer.update(text: "資料を送る。", start: 0.05, end: 1.8)
        buffer.update(text: "資料を送る。明日。", start: 0, end: 2.9)
        #expect(buffer.transcript == "資料を送る。明日。")
        buffer.update(text: "はい", start: 4, end: 4.4)
        buffer.update(text: "はい", start: 5, end: 5.4)
        #expect(buffer.transcript == "資料を送る。明日。\nはい\nはい")
    }

    @Test func cumulativeResultDoesNotRepeatCommittedPhrase() {
        var buffer = VoiceTranscriptBuffer()
        buffer.update(text: "first", start: 0, end: 2)
        buffer.update(text: "second", start: 3, end: 4)
        buffer.update(text: "first second revised", start: 0, end: 5, spans: [
            VoiceTranscriptSpan(range: NSRange(location: 0, length: 5), start: 0, end: 2),
            VoiceTranscriptSpan(range: NSRange(location: 6, length: 14), start: 3, end: 5),
        ])
        #expect(buffer.transcript == "first\nsecond revised")
        buffer.update(text: "first", start: 0, end: 2)
        #expect(buffer.transcript == "first\nsecond revised")
    }

    @Test func mergesPhrasesAndDraft() {
        #expect(VoiceTranscriptMerger.combinedTranscript(committedSegments: ["  ", "一。"], activeSegment: "二") == "一。\n二")
        #expect(VoiceTranscriptMerger.mergeDraft(base: "  \n ", spoken: "  音声  ") == "音声")
        #expect(VoiceTranscriptMerger.mergeDraft(base: "既存", spoken: "追記") == "既存\n追記")
        #expect(VoiceTranscriptMerger.mergeDraft(base: "既存\n", spoken: "追記") == "既存\n追記")
        #expect(VoiceTranscriptMerger.mergeDraft(base: "既存", spoken: "  ") == "既存")
    }

    @Test func audioLevel() {
        #expect(VoiceAudioMath.rms([]) == 0)
        #expect(abs(VoiceAudioMath.rms([0.5, -0.5, 0.5, -0.5]) - 0.5) < 0.0001)
        #expect(abs(VoiceAudioMath.normalizedLevel(rms: 0.1) - 0.42) < 0.0001)
        #expect(VoiceAudioMath.normalizedLevel(rms: 1) == 1 && VoiceAudioMath.normalizedLevel(rms: -0.2) == 0)
        #expect(VoiceAudioMath.normalizedLevel(rms: .nan) == 0)
    }

    @Test func localeIsTheFirstPreferredLanguage() {
        #expect(VoicePromptBuilder.localeIdentifier(preferredLanguages: [" ", "ja-JP", "en-US"]) == "ja-JP")
        #expect(VoicePromptBuilder.localeIdentifier(preferredLanguages: []) == "en-US")
    }

    /// 許可の結果は裏の queue で届く。
    @MainActor @Test func permissionCallbackMayArriveOffTheMainThread() async {
        #expect(await VoiceSpeechCallbackBridge.requestSpeechAuth { done in DispatchQueue.global().async { done(.authorized) } })
        #expect(await !VoiceSpeechCallbackBridge.requestSpeechAuth { done in DispatchQueue.global().async { done(.denied) } })
    }

    @MainActor @Test func usageDescriptionsExist() {
        for key in ["NSMicrophoneUsageDescription", "NSSpeechRecognitionUsageDescription"] {
            #expect(Bundle.main.object(forInfoDictionaryKey: key) is String, "無いと、許可を求めた瞬間に落ちる")
        }
    }
}

@MainActor
private final class FakeSpeech: VoiceCapturing {
    var isRecording = false, isStarting = false, transcript = "", micLevel = 0.0
    var errorMessage: String?, permissionDeniedKind: VoicePermissionDeniedKind?
    private(set) var cancels = 0
    func start() { (isRecording, transcript, errorMessage) = (true, "", nil) }
    func stopAndDeliver() -> String { isRecording = false; return transcript }
    func cancel() { (isRecording, transcript, errorMessage) = (false, "", nil); cancels += 1 }
}

@MainActor
@Suite struct VoiceDictationTests {
    private let speech = FakeSpeech()

    private func opened(_ id: String = "w") async throws -> CockpitStore {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: UserDefaults(suiteName: "v-\(UUID())")!)
        try await open(store, id)
        return store
    }
    private func open(_ store: CockpitStore, _ id: String) async throws {
        store.begin(World(id: id, name: id, endpoints: [], credential: .creoID), ScriptedSession())
        for _ in 0..<300 where store.target == nil || store.link != .online { try await Task.sleep(for: .milliseconds(10)) }
        try #require(store.target != nil && store.link == .online)
    }
    private func hear(_ text: String, _ voice: VoiceDictation, _ store: CockpitStore) {
        speech.transcript = text
        voice.sync(to: store)
    }

    @Test func spokenWordsAppearAfterTheDraftAndStay() async throws {
        let store = try await opened(), voice = VoiceDictation(speech: speech)
        store.draft = "前"
        voice.start(in: store)
        hear("これ", voice, store)
        #expect(store.draft == "前\nこれ")
        hear("これを直す", voice, store)
        #expect(store.draft == "前\nこれを直す")
        speech.transcript = "これを直す。"
        voice.finish(in: store)
        #expect(store.draft == "前\nこれを直す。" && !voice.isCapturing)
        store.draft = "手で直した"
        voice.sync(to: store)
        #expect(store.draft == "手で直した", "確定した後は書かない")
    }

    @Test func sendingWhileRecordingSendsTheLastWordsOnce() async throws {
        let store = try await opened(), voice = VoiceDictation(speech: speech)
        store.draft = "前"
        voice.start(in: store)
        hear("途中", voice, store)
        speech.transcript = "途中まで話した"
        voice.finish(in: store)
        store.send()
        voice.sync(to: store)
        #expect(store.conversation?.submission?.text == "前\n途中まで話した")
        #expect(store.draft.isEmpty && !voice.isCapturing)
    }

    @Test func cancellingRestoresTheDraft() async throws {
        let store = try await opened(), voice = VoiceDictation(speech: speech)
        store.draft = "前"
        voice.start(in: store)
        hear("いらない", voice, store)
        voice.cancel(in: store)
        voice.sync(to: store)
        #expect(store.draft == "前" && !voice.isCapturing)
    }

    @Test func switchingLanesNeverMixesTheWords() async throws {
        let store = try await opened(), voice = VoiceDictation(speech: speech)
        let lane = try #require(store.selectedLane)
        voice.start(in: store)
        hear("a への言葉", voice, store)
        store.select(lane: ScriptedSession.lane("b"))
        // 画面が気づくより先に、次の途中経過や確定が来ても混ざらない。
        hear("a への言葉の続き", voice, store)
        #expect(store.draft.isEmpty)
        voice.leave()
        hear("遅れて届いた", voice, store)
        #expect(store.draft.isEmpty && !voice.isCapturing && speech.cancels == 1)
        store.select(lane: lane)
        #expect(store.draft == "a への言葉")
    }

    @Test func finishingInAnotherLaneWritesNothing() async throws {
        let store = try await opened(), voice = VoiceDictation(speech: speech)
        voice.start(in: store)
        speech.transcript = "a への言葉"
        store.select(lane: ScriptedSession.lane("b"))
        voice.finish(in: store)
        #expect(store.draft.isEmpty && !voice.isCapturing)
    }

    /// 別の World でも、会話の住所は同じになりうる。
    @Test func switchingWorldsNeverMixesTheWords() async throws {
        let store = try await opened(), voice = VoiceDictation(speech: speech), target = store.target
        voice.start(in: store)
        try await open(store, "x")
        #expect(store.target == target)
        hear("w への言葉", voice, store)
        #expect(store.draft.isEmpty)
        store.disconnect()
        voice.finish(in: store)
        #expect(!voice.isCapturing)
    }

    @Test func failedMessageReturningDuringRecordingIsKept() async throws {
        let store = try await opened(), voice = VoiceDictation(speech: speech)
        voice.start(in: store)
        hear("話した", voice, store)
        store.draft = "送れなかった文\n話した"
        hear("話した言葉", voice, store)
        #expect(store.draft == "送れなかった文\n話した言葉")
    }

    @Test func leavingAlsoClearsAnOldError() async throws {
        let store = try await opened(), voice = VoiceDictation(speech: speech)
        voice.leave()
        #expect(speech.cancels == 0, "使っていなければ、音声の設定に触れない")
        speech.errorMessage = "許可されていません"
        store.draft = "文字は書ける"
        voice.leave()
        #expect(speech.errorMessage == nil && store.draft == "文字は書ける")
    }
}
