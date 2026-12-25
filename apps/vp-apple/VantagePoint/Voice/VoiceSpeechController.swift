import AVFoundation
import Foundation
import Observation
import os
import Speech

enum VoicePermissionDeniedKind: Equatable, Sendable {
    case microphone
    case speech
}

/// Speech の callback は裏の queue で届く。@MainActor の中で closure を作ると Swift 6 の実行時検査で落ちるので、外で受ける。
enum VoiceSpeechCallbackBridge {
    nonisolated static func requestSpeechAuth(
        using requester: @Sendable (@escaping @Sendable (SFSpeechRecognizerAuthorizationStatus) -> Void) -> Void = { handler in
            SFSpeechRecognizer.requestAuthorization(handler)
        }
    ) async -> Bool {
        await withCheckedContinuation { continuation in
            requester { status in
                continuation.resume(returning: status == .authorized)
            }
        }
    }

    nonisolated static func startRecognitionTask(
        recognizer: SFSpeechRecognizer,
        request: SFSpeechAudioBufferRecognitionRequest,
        onUpdate: @escaping @Sendable (String?, [VoiceTranscriptSpan], Bool, String?) -> Void
    ) -> SFSpeechRecognitionTask {
        recognizer.recognitionTask(with: request) { result, error in
            let text = result?.bestTranscription.formattedString
            let isFinal = result?.isFinal ?? false
            let errorDescription = error?.localizedDescription
            let segments = result?.bestTranscription.segments
            let spans = segments?.map {
                VoiceTranscriptSpan(range: $0.substringRange, start: $0.timestamp, end: $0.timestamp + $0.duration)
            } ?? []
            onUpdate(text, spans, isFinal, errorDescription)
        }
    }
}

/// 音声の thread から書き込む先。認識を区切る時に差し替える。
private final class VoiceAudioBufferSink: Sendable {
    private let request = OSAllocatedUnfairLock<SFSpeechAudioBufferRecognitionRequest?>(uncheckedState: nil)

    nonisolated func swap(_ next: SFSpeechAudioBufferRecognitionRequest?) -> SFSpeechAudioBufferRecognitionRequest? {
        request.withLockUnchecked { current in
            defer { current = next }
            return current
        }
    }

    nonisolated func append(_ buffer: AVAudioPCMBuffer) {
        request.withLockUnchecked { $0?.append(buffer) }
    }
}

/// `VoiceDictation` から見た録音と認識。テストではマイクを使わないものに替える。
@MainActor
protocol VoiceCapturing: AnyObject {
    var isRecording: Bool { get }
    var isStarting: Bool { get }
    var transcript: String { get }
    var micLevel: Double { get }
    var errorMessage: String? { get }
    var permissionDeniedKind: VoicePermissionDeniedKind? { get }
    func start()
    func stopAndDeliver() -> String
    func cancel()
}

/// 端末のマイクと音声認識。creo-ios の同名の型を移した。
@MainActor
@Observable
final class VoiceSpeechController: VoiceCapturing {
    private(set) var isRecording = false
    private(set) var isStarting = false
    private(set) var transcript = ""
    private(set) var micLevel: Double = 0
    private(set) var errorMessage: String?
    private(set) var permissionDeniedKind: VoicePermissionDeniedKind?

    @ObservationIgnored private var wantsRecording = false
    @ObservationIgnored private var startTask: Task<Void, Never>?
    @ObservationIgnored private var rotationWatchTask: Task<Void, Never>?
    @ObservationIgnored private var engine: AVAudioEngine?
    @ObservationIgnored private var activeRecognizer: SFSpeechRecognizer?
    @ObservationIgnored private var bufferSink: VoiceAudioBufferSink?
    @ObservationIgnored private var recognitionTask: SFSpeechRecognitionTask?
    @ObservationIgnored private var recognitionGeneration: UInt64 = 0
    @ObservationIgnored private var startGeneration: UInt64 = 0
    @ObservationIgnored private var transcriptBuffer = VoiceTranscriptBuffer()
    @ObservationIgnored private var sessionStartedAt: ContinuousClock.Instant = .now
    @ObservationIgnored private var consecutiveEmptyRotations = 0
    @ObservationIgnored private var deferredRotationTask: Task<Void, Never>?
    @ObservationIgnored private var interruptionTasks: [Task<Void, Never>] = []
    /// 話した内容は log に書かない。
    @ObservationIgnored private let log = Logger(subsystem: "tech.anycreative.vp.ios", category: "voice")

    func start() {
        guard !isRecording, !wantsRecording, startTask == nil else { return }
        wantsRecording = true
        isStarting = true
        errorMessage = nil
        permissionDeniedKind = nil
        transcriptBuffer = VoiceTranscriptBuffer()
        consecutiveEmptyRotations = 0
        transcript = ""
        startGeneration &+= 1
        let generation = startGeneration, localeIdentifier = VoicePromptBuilder.localeIdentifier()

        startTask = Task { [weak self] in
            await self?.startCapturePipeline(localeIdentifier: localeIdentifier, generation: generation)
        }
    }

    @discardableResult
    func stopAndDeliver() -> String {
        commitCurrentSegment()
        let finalText = transcriptBuffer.transcript
        stopInternal(clearTranscript: false)
        transcript = finalText
        return finalText
    }

    func cancel() {
        stopInternal(clearTranscript: true)
    }

    private func startCapturePipeline(localeIdentifier: String, generation: UInt64) async {
        defer {
            if startGeneration == generation {
                isStarting = false
                startTask = nil
            }
        }

        let micAllowed = await AVAudioApplication.requestRecordPermission()
        guard !Task.isCancelled, wantsRecording, startGeneration == generation else {
            if startGeneration == generation {
                wantsRecording = false
            }
            return
        }
        guard micAllowed else {
            wantsRecording = false
            permissionDeniedKind = .microphone
            errorMessage = "マイクの使用が許可されていません。"
            log.error("マイク権限が未許可")
            return
        }

        let speechAllowed = await VoiceSpeechCallbackBridge.requestSpeechAuth()
        guard !Task.isCancelled, wantsRecording, startGeneration == generation else {
            if startGeneration == generation {
                wantsRecording = false
            }
            return
        }
        guard speechAllowed else {
            wantsRecording = false
            permissionDeniedKind = .speech
            errorMessage = "音声認識の使用が許可されていません。"
            log.error("音声認識権限が未許可")
            return
        }

        guard let recognizer = SFSpeechRecognizer(locale: Locale(identifier: localeIdentifier))
            ?? SFSpeechRecognizer()
        else {
            wantsRecording = false
            errorMessage = "いまは音声認識を使えません。"
            log.error("SpeechRecognizer を取得できない")
            return
        }

        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playAndRecord, mode: .measurement, options: [.defaultToSpeaker, .allowBluetoothHFP])
            try session.setActive(true, options: .notifyOthersOnDeactivation)
        } catch {
            wantsRecording = false
            errorMessage = error.localizedDescription
            log.error("AVAudioSession 開始失敗: \(error.localizedDescription, privacy: .private)")
            return
        }

        let audioEngine = AVAudioEngine()
        let input = audioEngine.inputNode
        let format = input.outputFormat(forBus: 0)
        guard format.channelCount > 0, format.sampleRate > 0 else {
            wantsRecording = false
            deactivateAudioSession()
            errorMessage = "使えるマイクがありません。"
            log.error("入力フォーマットが不正")
            return
        }

        let sink = VoiceAudioBufferSink()
        do {
            try Self.installTap(on: input, format: format, sink: sink, controller: self)
            audioEngine.prepare()
            try audioEngine.start()
        } catch {
            input.removeTap(onBus: 0)
            deactivateAudioSession()
            wantsRecording = false
            errorMessage = error.localizedDescription
            log.error("AVAudioEngine 起動失敗: \(error.localizedDescription, privacy: .private)")
            return
        }

        guard !Task.isCancelled, wantsRecording, startGeneration == generation else {
            input.removeTap(onBus: 0)
            audioEngine.stop()
            deactivateAudioSession()
            if startGeneration == generation {
                wantsRecording = false
            }
            return
        }

        engine = audioEngine
        activeRecognizer = recognizer
        bufferSink = sink
        isRecording = true
        log.notice("録音開始")
        rotateRecognitionSession(commitSegment: false)
        watchInterruptions()

        rotationWatchTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(10))
                guard let self, self.isRecording else { return }
                // 認識は 1 回およそ 1 分で打ち切られるので、その前に区切る。
                if self.sessionStartedAt.duration(to: .now) > .seconds(45) {
                    self.rotateRecognitionSession(commitSegment: true)
                }
            }
        }
    }

    /// 電話や、マイクの付け外しで engine が止まったら、録音中の表示のまま残さない。
    private func watchInterruptions() {
        interruptionTasks = [AVAudioSession.interruptionNotification, .AVAudioEngineConfigurationChange].map { name in
            Task { [weak self] in
                for await _ in NotificationCenter.default.notifications(named: name).map({ _ in () }) {
                    guard let self, self.isRecording else { return }
                    // 構成の変更だけなら、engine が動いていれば続ける。
                    if name == AVAudioSession.interruptionNotification || self.engine?.isRunning != true { self.stopInternal(clearTranscript: false) }
                }
            }
        }
    }

    private static func installTap(
        on input: AVAudioInputNode,
        format: AVAudioFormat,
        sink: VoiceAudioBufferSink,
        controller: VoiceSpeechController
    ) throws {
        if #available(iOS 27.0, *) {
            try input.installAudioTap(
                onBus: 0,
                bufferSize: 1024,
                format: format,
                tapProvider: makeAudioTapProvider(sink: sink, format: format, controller: controller)
            )
        } else {
            input.installTap(
                onBus: 0,
                bufferSize: 1024,
                format: format,
                block: makeLegacyTapBlock(sink: sink, controller: controller)
            )
        }
    }

    @available(iOS 27.0, *)
    nonisolated private static func makeAudioTapProvider(
        sink: VoiceAudioBufferSink,
        format: AVAudioFormat,
        controller: VoiceSpeechController
    ) -> @Sendable (AVReadOnlyAudioPCMBuffer, AVAudioTime) -> Void {
        { [weak controller] readOnlyBuffer, _ in
            let frames = AVAudioFrameCount(readOnlyBuffer.frameLength)
            guard frames > 0,
                  format.channelCount > 0,
                  let pcm = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: frames),
                  let destination = pcm.floatChannelData
            else { return }
            pcm.frameLength = frames

            var level = 0.0
            for channel in 0..<Int(format.channelCount) {
                if case .float(let span) = readOnlyBuffer.channelData(channel) {
                    if channel == 0 {
                        level = VoiceAudioMath.rms(span)
                    }
                    for index in span.indices {
                        destination[channel][index] = span[index]
                    }
                }
            }
            sink.append(pcm)
            Task { @MainActor [weak controller] in
                controller?.ingestLevel(level)
            }
        }
    }

    nonisolated private static func makeLegacyTapBlock(
        sink: VoiceAudioBufferSink,
        controller: VoiceSpeechController
    ) -> AVAudioNodeTapBlock {
        { [weak controller] buffer, _ in
            var level = 0.0
            if let channelData = buffer.floatChannelData {
                let count = Int(buffer.frameLength)
                if count > 0 {
                    let samples = UnsafeBufferPointer(start: channelData[0], count: count)
                    var sum = 0.0
                    for sample in samples {
                        let d = Double(sample)
                        sum += d * d
                    }
                    level = (sum / Double(count)).squareRoot()
                }
            }
            sink.append(buffer)
            Task { @MainActor [weak controller] in
                controller?.ingestLevel(level)
            }
        }
    }

    private func ingestLevel(_ rms: Double) {
        guard isRecording else { return }
        let normalized = VoiceAudioMath.normalizedLevel(rms: rms)
        micLevel = micLevel * 0.55 + normalized * 0.45
    }

    private func commitCurrentSegment() {
        transcriptBuffer.commit()
    }

    private func rotateRecognitionSession(commitSegment: Bool) {
        guard isRecording, let recognizer = activeRecognizer, let sink = bufferSink else { return }
        if commitSegment {
            commitCurrentSegment()
        }
        recognitionGeneration &+= 1
        let generation = recognitionGeneration
        sessionStartedAt = .now
        transcript = transcriptBuffer.transcript

        let nextRequest = SFSpeechAudioBufferRecognitionRequest()
        nextRequest.shouldReportPartialResults = true
        nextRequest.addsPunctuation = true
        if recognizer.supportsOnDeviceRecognition {
            nextRequest.requiresOnDeviceRecognition = true
        }

        let oldRequest = sink.swap(nextRequest)
        oldRequest?.endAudio()
        recognitionTask?.cancel()

        recognitionTask = VoiceSpeechCallbackBridge.startRecognitionTask(
            recognizer: recognizer,
            request: nextRequest
        ) { [weak self] text, spans, isFinal, errorDescription in
            Task { @MainActor [weak self] in
                guard let self, self.isRecording, self.recognitionGeneration == generation else { return }
                if let text, !text.isEmpty {
                    self.transcriptBuffer.update(text: text, start: spans.first?.start, end: spans.last?.end, spans: spans)
                    self.consecutiveEmptyRotations = 0
                    self.transcript = self.transcriptBuffer.transcript
                }
                if let errorDescription {
                    if self.transcript.isEmpty {
                        self.errorMessage = "音声を文字にできませんでした（\(errorDescription)）"
                        log.error("音声認識エラー: \(errorDescription, privacy: .private)")
                    }
                    self.stopInternal(clearTranscript: false)
                    return
                }
                if isFinal {
                    let hasSegmentText = !self.transcriptBuffer.activeSegment
                        .trimmingCharacters(in: .whitespacesAndNewlines)
                        .isEmpty
                    if hasSegmentText {
                        self.consecutiveEmptyRotations = 0
                        self.rotateRecognitionSession(commitSegment: true)
                    } else if self.consecutiveEmptyRotations < 3 {
                        self.consecutiveEmptyRotations += 1
                        self.deferredRotationTask?.cancel()
                        self.deferredRotationTask = Task { @MainActor [weak self] in
                            try? await Task.sleep(for: .milliseconds(400))
                            guard let self,
                                  !Task.isCancelled,
                                  self.isRecording,
                                  self.recognitionGeneration == generation
                            else { return }
                            self.rotateRecognitionSession(commitSegment: false)
                        }
                    } else {
                        self.stopInternal(clearTranscript: false)
                    }
                }
            }
        }
    }

    private func stopInternal(clearTranscript: Bool) {
        wantsRecording = false
        isStarting = false
        startTask?.cancel()
        startTask = nil
        rotationWatchTask?.cancel()
        rotationWatchTask = nil
        deferredRotationTask?.cancel()
        deferredRotationTask = nil
        for task in interruptionTasks { task.cancel() }
        interruptionTasks = []
        startGeneration &+= 1
        recognitionGeneration &+= 1

        if let engine {
            engine.inputNode.removeTap(onBus: 0)
            engine.stop()
        }
        engine = nil
        activeRecognizer = nil

        let oldRequest = bufferSink?.swap(nil)
        oldRequest?.endAudio()
        bufferSink = nil

        recognitionTask?.cancel()
        recognitionTask = nil

        if isRecording {
            log.notice("録音停止")
        }
        isRecording = false
        micLevel = 0
        deactivateAudioSession()

        if clearTranscript {
            transcriptBuffer = VoiceTranscriptBuffer()
            transcript = ""
            errorMessage = nil
            permissionDeniedKind = nil
        }
    }

    private func deactivateAudioSession() {
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }
}
