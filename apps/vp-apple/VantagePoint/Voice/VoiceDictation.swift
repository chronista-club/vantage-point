import Foundation
import Observation

/// 話した言葉を、録音を始めた会話の下書きにだけ書く。
@MainActor
@Observable
final class VoiceDictation {
    private struct Session {
        var target: ConversationTarget
        var worldID: String?
        /// 話した分を除いた下書き。
        var base: String
        /// 最後に書いた下書き。違っていたら、録音の間にほかの経路で変わっている。
        var written: String
    }

    let speech: any VoiceCapturing
    @ObservationIgnored private var session: Session?

    init(speech: any VoiceCapturing = VoiceSpeechController()) { self.speech = speech }

    var isCapturing: Bool { speech.isRecording || speech.isStarting }

    func start(in store: CockpitStore) {
        guard !isCapturing, let target = store.target else { return }
        session = Session(target: target, worldID: store.world?.id, base: store.draft, written: store.draft)
        speech.start()
    }

    /// 途中経過を下書きに映す。
    func sync(to store: CockpitStore) { write(speech.transcript, to: store) }

    /// 聞き取れた所までを下書きに残して終える。
    func finish(in store: CockpitStore) {
        guard isCapturing else { return }
        write(speech.stopAndDeliver(), to: store)
        session = nil
    }

    /// 話した分を捨て、録音を始める前の下書きに戻す。
    func cancel(in store: CockpitStore) {
        guard isCapturing else { return }
        write("", to: store)
        session = nil
        speech.cancel()
    }

    /// 会話や World を離れた。映し終えた分は元の会話の下書きに残り、この後は書かない。
    func leave() {
        session = nil
        if isCapturing || speech.errorMessage != nil { speech.cancel() }
    }

    func dismissError() { if !isCapturing { speech.cancel() } }

    private func write(_ spoken: String, to store: CockpitStore) {
        guard var session, session.target == store.target, session.worldID == store.world?.id else { return }
        let draft = store.draft
        if draft != session.written {
            guard draft.hasSuffix(session.written) else {
                self.session = nil
                speech.cancel()
                return
            }
            // 録音の間に前の送信が失敗すると、その文が下書きの先頭に戻ってくる。
            session.base = draft.dropLast(session.written.count) + session.base
        }
        session.written = VoiceTranscriptMerger.mergeDraft(base: session.base, spoken: spoken)
        self.session = session
        if draft != session.written { store.draft = session.written }
    }
}
