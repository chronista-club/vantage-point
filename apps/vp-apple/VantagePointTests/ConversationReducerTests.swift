import Testing
@testable import VantagePoint

private func state(_ events: [String]) -> ConversationState {
    var s = ConversationState()
    for e in events { s.apply(json(e)) }
    return s
}

@Suite struct ConversationReducerTests {
    /// 正本は daemon の `conversation_pump.rs`（`replay_batch`）。vp-app の `is_truncated_history_notice` と同じ規則。
    @Test func onlyTheExactTruncationNoticeOffersANewChat() {
        let notice = "会話が長いため、古い部分と長い出力の一部を省いて表示しています"
        #expect(ChatItem.Kind.notice(notice).isTruncatedHistoryNotice)
        for other in ["", "会話が長いため", notice + "。", " " + notice] {
            #expect(!ChatItem.Kind.notice(other).isTruncatedHistoryNotice, "\(other)")
        }
        #expect(!ChatItem.Kind.error(notice).isTruncatedHistoryNotice)
        #expect(!ChatItem.Kind.assistant(AssistantMessage(text: notice)).isTruncatedHistoryNotice)
    }

    @Test func chunksAppendToOneAssistantItemUntilTheTurnCloses() {
        let s = state([
            #"{"kind":"message_chunk","text":"こん"}"#, #"{"kind":"message_chunk","text":"にちは"}"#,
            #"{"kind":"turn_completed","session_id":"s","context_tokens":50000,"context_window":200000}"#,
            #"{"kind":"message_chunk","text":"次"}"#,
        ])
        #expect(s.assistantTexts == ["こんにちは", "次"])
        #expect(s.contextPercent == 25)
        #expect(s.isStreaming)
    }

    @Test func thoughtDoesNotMergeAcrossTurns() {
        let s = state([
            #"{"kind":"thought_chunk","text":"a"}"#, #"{"kind":"thought_chunk","text":"b"}"#,
            #"{"kind":"turn_completed","session_id":"s"}"#, #"{"kind":"thought_chunk","text":"c"}"#,
        ])
        #expect(s.items.compactMap { if case .thinking(let t) = $0.kind { t } else { nil } } == ["ab", "c"])
        #expect(s.contextPercent == nil)
    }

    @Test func toolResultMatchesByID() {
        let s = state([
            #"{"kind":"tool_call","id":"t1","name":"Bash","input":{"command":"ls -la"}}"#,
            #"{"kind":"tool_call","id":"t2","name":"Read","input":{"file_path":"/a/b.md"}}"#,
            #"{"kind":"tool_call_update","tool_use_id":"t1","content":"boom","is_error":true}"#,
        ])
        let tools = s.items.compactMap { if case .tool(let t) = $0.kind { t } else { nil } }
        #expect(tools[0].status == .failed && tools[0].result == "boom" && tools[0].summary == "ls -la")
        #expect(tools[1].status == .running && tools[1].summary == "/a/b.md")
    }

    @Test func replayIsIdempotentAndEndsWithTheDeclaredInFlight() {
        let replay = [
            #"{"kind":"replay_start"}"#, #"{"kind":"user_message","text":"質問"}"#,
            #"{"kind":"message_chunk","text":"答え"}"#, #"{"kind":"replay_end","in_flight":false}"#,
        ]
        let once = state(replay), twice = state(replay + replay)
        #expect(once.items.count == 2 && twice.items.count == 2)
        #expect(!twice.isStreaming)
    }

    @Test func newChunkAfterFinishedReplayStartsANewBubble() {
        let s = state([
            #"{"kind":"replay_start"}"#, #"{"kind":"message_chunk","text":"過去"}"#,
            #"{"kind":"replay_end","in_flight":false}"#, #"{"kind":"message_chunk","text":"今"}"#,
        ])
        #expect(s.assistantTexts == ["過去", "今"])
    }

    @Test func optimisticMessageIsNotDuplicatedByTheEcho() {
        var s = ConversationState()
        let ok1 = s.beginSubmission(id: "c1", text: "やあ")
        #expect(ok1)
        let ok2 = s.beginSubmission(id: "c2", text: "二重")
        #expect(!ok2)
        s.apply(json(#"{"kind":"user_message","text":"やあ"}"#))
        #expect(s.userTexts == ["やあ"])
        s.finishSubmission(id: "c1", error: nil)
        #expect(s.submission == nil && s.userTexts == ["やあ"])
    }

    @Test func failedSubmissionRemovesTheBubbleAndKeepsTheText() {
        var s = ConversationState()
        _ = s.beginSubmission(id: "c1", text: "消えては困る")
        s.finishSubmission(id: "c1", error: "切断")
        #expect(s.userTexts.isEmpty)
        let failed = s.takeFailedSubmission()
        #expect(failed?.text == "消えては困る")
        #expect(s.submission == nil)
    }

    @Test func replayDuringSubmissionKeepsTheUnsentBubble() {
        var s = ConversationState()
        _ = s.beginSubmission(id: "c1", text: "送信中")
        s.apply(json(#"{"kind":"replay_start"}"#))
        s.apply(json(#"{"kind":"replay_end","in_flight":false}"#))
        #expect(s.userTexts == ["送信中"])
        s.apply(json(#"{"kind":"replay_start"}"#))
        s.apply(json(#"{"kind":"user_message","text":"送信中"}"#))
        s.apply(json(#"{"kind":"replay_end","in_flight":true}"#))
        #expect(s.userTexts == ["送信中"])
    }

    @Test func questionStopsStreamingAndCancelExpiresOnlyThatCard() {
        var s = state([
            #"{"kind":"message_chunk","text":"x"}"#,
            #"{"kind":"question","request_id":"q1","questions":[{"question":"どれ?","header":"色","options":[{"label":"赤","description":""},{"label":"青"}],"multi_select":true}]}"#,
            #"{"kind":"permission_request","request_id":"p1","tool_name":"Bash","input":{"command":"rm x"},"description":"消す"}"#,
        ])
        #expect(!s.isStreaming)
        #expect(s.prompt("q1")?.questions.first?.multiSelect == true)
        #expect(s.prompt("q1")?.questions.first?.options.map(\.label) == ["赤", "青"])
        s.apply(json(#"{"kind":"permission_cancelled","request_id":"p1"}"#))
        #expect(s.prompt("p1")?.phase == .expired)
        #expect(s.prompt("q1")?.phase == .open)
        s.apply(json(#"{"kind":"engine_exited","message":"bye"}"#))
        #expect(s.prompt("q1")?.phase == .expired)
    }

    @Test func respondingTwiceIsRejectedAndFailureReopens() {
        var s = state([#"{"kind":"permission_request","request_id":"p1","tool_name":"Bash","input":{}}"#])
        let ok3 = s.beginResponse("p1", summary: "許可")
        #expect(ok3)
        let ok4 = s.beginResponse("p1", summary: "拒否")
        #expect(!ok4)
        s.failResponse("p1", error: "切断")
        #expect(s.prompt("p1")?.phase == .open && s.prompt("p1")?.error == "切断")
        let ok5 = s.beginResponse("p1", summary: "許可")
        #expect(ok5)
        s.apply(json(#"{"kind":"permission_cancelled","request_id":"p1"}"#))
        s.failResponse("p1", error: "遅い失敗")
        #expect(s.prompt("p1")?.phase == .expired)
    }

    @Test func planIsReplacedNotAppended() {
        let s = state([
            #"{"kind":"plan","entries":[{"content":"a","status":"pending"},{"content":"b","status":"pending"}]}"#,
            #"{"kind":"plan","entries":[{"content":"a","status":"completed"}]}"#,
        ])
        #expect(s.plan == [PlanEntry(content: "a", status: "completed")])
    }

    @Test func codexHistoryReplacesAndCodexMessageUpdatesInPlace() {
        let s = state([
            #"{"kind":"message_chunk","text":"古い"}"#,
            #"{"kind":"codex_history","thread_id":"t","events":[{"kind":"user_message","text":"u"},{"kind":"codex_message","item_id":"i1","text":"全文","questions":[],"append":false}],"user_message_ids":["x"],"in_flight":false,"truncated":false}"#,
            #"{"kind":"codex_message","item_id":"i2","text":"a","questions":[],"append":true}"#,
            #"{"kind":"codex_message","item_id":"i2","text":"b","questions":[],"append":true}"#,
            #"{"kind":"codex_message","item_id":"i2","text":"確定","questions":[],"append":false}"#,
        ])
        #expect(s.userTexts == ["u"])
        #expect(s.assistantTexts == ["全文", "確定"])
    }

    @Test func finishedCodexMessageAloneDoesNotStartATurn() {
        let done = #"{"kind":"codex_message","item_id":"i","text":"完成","questions":[],"append":false}"#
        let delta = #"{"kind":"codex_message","item_id":"i","text":"途","questions":[],"append":true}"#
        #expect(!state([done]).isStreaming)
        #expect(state([delta]).isStreaming)
        #expect(state([delta, done]).isStreaming, "turn の途中の完成文では、応答中のまま")
        #expect(!state([delta, #"{"kind":"turn_completed"}"#, done]).isStreaming)
    }

    @Test func clearingAStreamClosesTheTurnOnce() {
        var s = state([#"{"kind":"now_line","text":"作業中"}"#, #"{"kind":"message_chunk","text":"前"}"#])
        let before = s.revision
        s.clearStreaming()
        #expect(!s.isStreaming && s.nowLine == nil && s.revision == before + 1)
        s.clearStreaming()
        #expect(s.revision == before + 1)
        s.apply(json(#"{"kind":"message_chunk","text":"後"}"#))
        #expect(s.assistantTexts == ["前", "後"])
    }

    @Test func codexInteractionsAreASnapshot() {
        var s = state([
            #"{"kind":"codex_interactions","requests":[{"request_id":"codex:1","kind":"question","title":"T","details":"D","questions":[{"id":"0","header":"h","question":"q","options":[{"label":"A","description":""}],"is_secret":false}],"blocking":true,"can_accept":true}]}"#
        ])
        #expect(s.codexInteractions.map(\.requestID) == ["codex:1"])
        let ok6 = s.beginResponse("codex:1", summary: "A")
        #expect(ok6)
        let ok7 = s.beginResponse("codex:1", summary: "A")
        #expect(!ok7)
        s.apply(json(#"{"kind":"codex_interactions","requests":[]}"#))
        #expect(s.codexInteractions.isEmpty)
    }

    @Test func unknownAndMalformedEventsAreIgnored() {
        let s = state([#"{"kind":"future_thing","x":1}"#, #"{"text":"no kind"}"#, #"[]"#, #"{"kind":"codex_queue","queue":null}"#])
        #expect(s.items.isEmpty && !s.isStreaming)
    }

    private static let ask = #"{"kind":"question","request_id":"q1","questions":[{"question":"どれ?","header":"","options":[]}]}"#

    @Test func unansweredCardSurvivesAReplayUntilTheLaneSaysOtherwise() {
        var s = state([Self.ask, #"{"kind":"replay_start"}"#, #"{"kind":"message_chunk","text":"履歴"}"#, #"{"kind":"replay_end","in_flight":false}"#])
        #expect(s.items.count == 2 && s.prompt("q1")?.phase == .open)
        s.settlePrompts(stillRequesting: true, decidesUnconfirmed: true)
        #expect(s.prompt("q1")?.phase == .open)
        s.settlePrompts(stillRequesting: false, decidesUnconfirmed: true)
        #expect(s.prompt("q1")?.phase == .expired)
    }

    @Test func freshCardIsNotClosedByAnOlderLaneState() {
        var s = state([Self.ask])
        s.settlePrompts(stillRequesting: false, decidesUnconfirmed: true)
        #expect(s.prompt("q1")?.phase == .open)
    }

    @Test func cardsEndedDuringAReplayDoNotComeBack() {
        let end = #"{"kind":"replay_end","in_flight":false}"#
        var cancelled = state([Self.ask, #"{"kind":"replay_start"}"#, #"{"kind":"permission_cancelled","request_id":"q1"}"#])
        #expect(cancelled.isReplaying && cancelled.prompt("q1")?.phase == .expired, "取り消しは今のことなので、再生を待たずに押せなくする")
        cancelled.apply(json(end))
        #expect(cancelled.prompt("q1") == nil)
        let exited = state([Self.ask, #"{"kind":"replay_start"}"#, #"{"kind":"engine_exited","message":""}"#, end])
        #expect(exited.prompt("q1")?.phase == .expired, "再生を捨てたので、見えていたカードは閉じた姿で残る")
    }

    // MARK: - 裏での再生

    private static let start = #"{"kind":"replay_start"}"#
    private static let end = #"{"kind":"replay_end","in_flight":false}"#
    private static let past = [
        #"{"kind":"plan","entries":[{"content":"新","status":"pending"}]}"#, #"{"kind":"user_message","text":"質問"}"#,
        #"{"kind":"thought_chunk","text":"考え"}"#, #"{"kind":"message_chunk","text":"答え"}"#,
        #"{"kind":"turn_completed","session_id":"s","context_tokens":10,"context_window":100}"#,
    ]

    @Test func replayKeepsTheVisibleItemsAndSwapsOnce() {
        var s = state([#"{"kind":"plan","entries":[{"content":"旧","status":"pending"}]}"#, #"{"kind":"message_chunk","text":"見えている"}"#])
        let before = s
        for event in [Self.start] + Self.past {
            s.apply(json(event))
            #expect(s.isReplaying && s.items == before.items && s.plan == before.plan)
            #expect(s.revision == before.revision && s.isStreaming == before.isStreaming && s.contextPercent == nil)
        }
        s.apply(json(#"{"kind":"replay_end","in_flight":true}"#))
        #expect(!s.isReplaying && s.isStreaming && s.revision == before.revision + 1)
        #expect(s.assistantTexts == ["答え"] && s.plan.map(\.content) == ["新"] && s.contextPercent == 10)
    }

    @Test func replayedIDsAreTheSameEveryTime() {
        var s = state([Self.start] + Self.past + [Self.end])
        let first = s.items
        #expect(first.map(\.id) == [0, 1, 2])
        s.apply(json(#"{"kind":"message_chunk","text":"続き"}"#))
        for event in [Self.start] + Self.past + [Self.end] { s.apply(json(event)) }
        #expect(s.items == first)
        let history = #"{"kind":"codex_history","events":[{"kind":"user_message","text":"u"},{"kind":"error","message":"昔の失敗"},{"kind":"user_message","text":"v"}],"in_flight":false}"#
        let revision = s.revision
        s.apply(json(history))
        #expect(s.items.map(\.id) == [0, 1, 2] && s.userTexts == ["u", "v"] && s.revision == revision + 1 && !s.isReplaying)
    }

    @Test func replayKeepsPendingCardsAndTheMessageBeingSent() {
        var s = state([Self.ask])
        let sent = s.beginSubmission(id: "c1", text: "送信中")
        let codex = #"{"kind":"codex_interactions","requests":[{"request_id":"codex:1","kind":"approval"}]}"#
        for event in [codex, Self.start] + Self.past { s.apply(json(event)) }
        #expect(s.prompt("q1")?.phase == .open && s.userTexts == ["送信中"])
        let answered = s.beginResponse("q1", summary: "赤")
        s.apply(json(Self.end))
        #expect(sent && answered && s.prompt("q1")?.phase == .sending && s.prompt("q1")?.isCarried == true)
        #expect(s.userTexts == ["質問", "送信中"] && s.codexInteractions.map(\.requestID) == ["codex:1"])
        s.apply(json(Self.ask))
        #expect(s.prompt("q1")?.phase == .sending && s.items.count { if case .prompt = $0.kind { true } else { false } } == 1)
    }

    /// 再生の途中で書いて、終わる前に届いた文も、履歴に無ければ残す。
    @Test func messageSentAndDeliveredDuringAReplayStays() {
        var s = state([Self.start, #"{"kind":"message_chunk","text":"過去"}"#])
        let sent = s.beginSubmission(id: "c1", text: "途中で送った")
        s.finishSubmission(id: "c1", error: nil)
        s.apply(json(Self.end))
        #expect(sent && s.userTexts == ["途中で送った"])
        s.apply(json(#"{"kind":"user_message","text":"途中で送った"}"#))
        #expect(s.userTexts == ["途中で送った"])
    }

    @Test func stalledReplayShowsWhatArrivedAndGoesOnLive() {
        var s = state([Self.start] + Self.past)
        let revision = s.revision
        s.finishStalledReplay()
        #expect(!s.isReplaying && s.assistantTexts == ["答え"] && s.revision == revision + 1 && !s.isStreaming)
        s.finishStalledReplay()
        s.apply(json(Self.end))
        s.apply(json(#"{"kind":"message_chunk","text":"続き"}"#))
        #expect(s.assistantTexts == ["答え", "続き"])
    }

    @Test func answerCancelledBeforeItsReplyDuringAReplayEndsAsAnswered() {
        var s = state([Self.ask])
        let began = s.beginResponse("q1", summary: "赤")
        for event in [Self.start, #"{"kind":"permission_cancelled","request_id":"q1"}"#, Self.end] { s.apply(json(event)) }
        s.finishResponse("q1")
        #expect(began && s.prompt("q1")?.phase == .answered)
    }

    /// 履歴には回答済みのカードが載らず、長い会話では先頭も切り落とされる。
    @Test func readingRowIsFoundByContentAfterTheSwap() {
        func say(_ n: Int) -> [String] { [#"{"kind":"user_message","text":"u\#(n)"}"#, #"{"kind":"message_chunk","text":"a\#(n)"}"#] }
        var old = state(say(1) + [Self.ask] + say(2) + [Self.call("t1", "x"), Self.call("t2", "y")] + say(3))
        let began = old.beginResponse("q1", summary: "")
        old.finishResponse("q1")
        func row(_ s: ConversationState, _ match: (ChatItem.Kind) -> Bool) -> String {
            s.timeline.first {
                switch $0 {
                case .single(let item): match(item.kind)
                case .group(let group): group.items.contains { match($0.kind) }
                }
            }!.id
        }
        func user(_ text: String) -> (ChatItem.Kind) -> Bool { { if case .user(let m) = $0 { m.text == text } else { false } } }
        let new = state([Self.start] + say(2) + [Self.call("t1", "x"), Self.call("t2", "y")] + say(3) + say(4) + [Self.end])
        #expect(began)
        for match in [user("u2"), user("u3"), { if case .tool = $0 { true } else { false } }] {
            let found = new.row(for: row(old, match), in: old)
            #expect(found?.id == row(new, match) && found?.isSame == true)
        }
        let gone = new.row(for: row(old, user("u1")), in: old)
        #expect(gone?.id == row(new, user("u2")) && gone?.isSame == false)
        #expect(new.row(for: "item-99", in: old) == nil && ConversationState().row(for: "item-0", in: old) == nil)
    }

    @Test func readingRowIsNotConfusedByASharedOpeningOrGrowth() {
        let opening = String(repeating: "同じ前置き", count: 100)
        func said(_ tail: String) -> String { #"{"kind":"user_message","text":"\#(opening)\#(tail)"}"# }
        let old = state([said("A"), said("B"), #"{"kind":"message_chunk","text":"途中"}"#])
        let new = state([Self.start, said("B"), #"{"kind":"message_chunk","text":"途中から伸びた"}"#, said("C"), Self.end])
        #expect(new.row(for: "item-1", in: old)?.id == "item-0")
        let grown = new.row(for: "item-2", in: old)
        #expect(grown?.id == "item-1" && grown?.isSame == true)
    }

    /// 届いた発言は、同じ再生の続きにも、やり直された再生にも入ってくることがある。
    @Test(arguments: [false, true]) func messagesDeliveredDuringAReplayAreNotDoubled(restarts: Bool) {
        var s = state([Self.start])
        for text in ["A", "B"] {
            let sent = s.beginSubmission(id: text, text: text)
            s.finishSubmission(id: text, error: nil)
            #expect(sent)
        }
        if restarts { s.apply(json(Self.start)) }
        for event in [#"{"kind":"user_message","text":"A"}"#, #"{"kind":"user_message","text":"B"}"#, Self.end] { s.apply(json(event)) }
        #expect(s.userTexts == ["A", "B"])
    }

    @Test func messageBeingSentIsNotMistakenForAnOlderOneWithTheSameText() {
        var s = state([Self.start, #"{"kind":"user_message","text":"A"}"#, #"{"kind":"user_message","text":"B"}"#])
        let first = s.beginSubmission(id: "c1", text: "C")
        s.finishSubmission(id: "c1", error: nil)
        let second = s.beginSubmission(id: "c2", text: "A")
        var partly = s
        s.apply(json(Self.end))
        #expect(first && second && s.userTexts == ["A", "B", "C", "A"])
        for event in [#"{"kind":"user_message","text":"C"}"#, Self.end] { partly.apply(json(event)) }
        #expect(partly.userTexts == ["A", "B", "C", "A"], "届いた分だけを履歴のものとみなす")
    }

    /// 繋ぎ直しで再生が最初からやり直されても、その間に答えたカードを失わない。
    @Test func restartedReplayKeepsWhatHappenedDuringTheFirstOne() {
        var s = state([Self.ask, Self.start])
        let began = s.beginResponse("q1", summary: "赤")
        s.finishResponse("q1")
        for event in [Self.start] + Self.past + [Self.end] { s.apply(json(event)) }
        #expect(began && s.prompt("q1")?.phase == .answered && s.assistantTexts == ["答え"])
    }

    @Test(arguments: [#"{"kind":"error","message":"失敗"}"#, #"{"kind":"engine_exited","message":""}"#])
    func brokenReplayIsDroppedAndDoesNotHang(stop: String) {
        var s = state([#"{"kind":"message_chunk","text":"見えている"}"#, Self.start] + Self.past)
        let revision = s.revision
        s.apply(json(stop))
        #expect(!s.isReplaying && !s.isStreaming && s.revision == revision + 1 && s.assistantTexts == ["見えている"])
        s.apply(json(#"{"kind":"message_chunk","text":"次"}"#))
        #expect(s.assistantTexts == ["見えている", "次"])
        for event in [Self.start] + Self.past + [Self.end] { s.apply(json(event)) }
        #expect(s.assistantTexts == ["答え"])
    }

    @Test func answerDeliveredDuringAReplayStaysAnswered() {
        var s = state([Self.ask])
        let began = s.beginResponse("q1", summary: "赤")
        s.apply(json(#"{"kind":"replay_start"}"#))
        s.finishResponse("q1")
        s.apply(json(#"{"kind":"replay_end","in_flight":false}"#))
        #expect(began && s.prompt("q1")?.phase == .answered)
    }

    /// daemon は回答を受け付けると全員へ取り消しを流す。それが、答えた端末への返答より先に届くことがある。
    @Test func cancelBroadcastBeforeTheReplyStillEndsAsAnswered() {
        var s = state([Self.ask])
        let began = s.beginResponse("q1", summary: "赤")
        s.apply(json(#"{"kind":"permission_cancelled","request_id":"q1"}"#))
        s.finishResponse("q1")
        #expect(began && s.prompt("q1")?.phase == .answered && s.prompt("q1")?.summary == "赤")
    }

    @Test func cardClosedElsewhereIsNotShownAsMyAnswer() {
        var s = state([Self.ask, #"{"kind":"permission_cancelled","request_id":"q1"}"#])
        s.finishResponse("q1")
        #expect(s.prompt("q1")?.phase == .expired)
        var refused = state([Self.ask])
        let began = refused.beginResponse("q1", summary: "赤")
        refused.apply(json(#"{"kind":"permission_cancelled","request_id":"q1"}"#))
        refused.failResponse("q1", error: "処理済み")
        #expect(began && refused.prompt("q1")?.phase == .expired)
    }

    @Test func unconfirmedAnswerCannotBePressedAgainUntilTheDaemonStateDecides() {
        for (requesting, expected) in [(true, PromptCard.Phase.open), (false, .answered)] {
            var s = state([Self.ask])
            let first = s.beginResponse("q1", summary: "赤")
            s.suspectResponse("q1")
            let again = s.beginResponse("q1", summary: "青")
            #expect(first && !again && s.prompt("q1")?.phase == .checking)
            s.apply(json(#"{"kind":"replay_start"}"#))
            s.apply(json(#"{"kind":"replay_end","in_flight":false}"#))
            #expect(s.prompt("q1")?.phase == .checking)
            s.settlePrompts(stillRequesting: requesting, decidesUnconfirmed: false)
            #expect(s.prompt("q1")?.phase == .checking, "回答より前かもしれない状態では決めない")
            s.settlePrompts(stillRequesting: requesting, decidesUnconfirmed: true)
            #expect(s.prompt("q1")?.phase == expected)
        }
    }

    @Test func codexSnapshotDecidesAnUnconfirmedAnswer() {
        let snapshot = #"{"kind":"codex_interactions","requests":[{"request_id":"codex:1","kind":"approval","title":"","details":"","questions":[],"blocking":true,"can_accept":true}]}"#
        var s = state([snapshot])
        let first = s.beginResponse("codex:1", summary: "")
        s.suspectResponse("codex:1")
        let again = s.beginResponse("codex:1", summary: "")
        s.apply(json(snapshot))
        #expect(s.codexInteractions.first?.phase == .checking)
        s.settlePrompts(stillRequesting: false, decidesUnconfirmed: true)
        #expect(s.codexInteractions.first?.phase == .checking, "非同期質問は lane の状態に現れないので、それでは決めない")
        s.reopenUndeliveredCodexAnswers()
        #expect(first && !again && s.codexInteractions.first?.phase == .open && s.codexInteractions.first?.error != nil)
    }

    @Test func finishedTurnClosesCardsAnsweredElsewhere() {
        var s = state([Self.ask, #"{"kind":"turn_completed","session_id":"s"}"#])
        #expect(s.prompt("q1")?.phase == .expired)
        let pressed = s.beginResponse("q1", summary: "許可")
        #expect(!pressed)
    }

    /// 形は crates/vantage-point/src/conversation/codex_interactions.rs の MCP 承認。
    @Test func mcpApprovalShowsWhatIsBeingAllowed() {
        let s = state([#"{"kind":"codex_interactions","requests":[{"request_id":"codex:1","kind":"mcp_elicitation","title":"MCP サーバーからの手続き","details":"","questions":[],"blocking":true,"can_accept":true,"elicitation":{"server_name":"docs","message":"Allow Search?","url":null,"fields":[]}}]}"#])
        #expect(s.codexInteractions.first?.details == "docs: Allow Search?")
        #expect(s.codexInteractions.first?.needsForm == false)
    }

    @Test func permissionShowsEveryRequestedOption() {
        let s = state([#"{"kind":"permission_request","request_id":"p","tool_name":"Bash","input":{"command":"make","dangerouslyDisableSandbox":true}}"#])
        let text = s.prompt("p")?.permission?.details ?? ""
        #expect(text.hasPrefix("make\n") && text.contains("dangerouslyDisableSandbox"))
        let plan = state([#"{"kind":"permission_request","request_id":"p","tool_name":"ExitPlanMode","input":{"plan":"計画"}}"#])
        #expect(plan.prompt("p")?.permission?.details == "")
    }

    // MARK: - 作業のグループ化

    private static let thought = #"{"kind":"thought_chunk","text":"方針を考える\n細部"}"#
    private static func call(_ id: String, _ command: String) -> String {
        #"{"kind":"tool_call","id":"\#(id)","name":"Bash","input":{"command":"\#(command)"}}"#
    }
    private static func finish(_ id: String, failed: Bool = false) -> String {
        #"{"kind":"tool_call_update","tool_use_id":"\#(id)","content":"","is_error":\#(failed)}"#
    }
    private static let turnEnd = #"{"kind":"turn_completed","session_id":"s"}"#

    @Test func consecutiveActivityBecomesOneGroupAndALoneItemStaysSingle() {
        let grouped = state([Self.thought, Self.call("t1", "ls"), Self.call("t2", "pwd")])
        #expect(grouped.timeline.count == 1)
        #expect(grouped.groups.first?.items == grouped.items)
        #expect(grouped.groups.first?.summary.hasThinking == true)
        for lone in [Self.thought, Self.call("t1", "ls")] {
            let s = state([lone])
            #expect(s.timeline == [.single(s.items[0])])
        }
        #expect(ConversationState().timeline.isEmpty)
    }

    @Test func everythingButActivitySplitsGroupsAndStaysVisible() {
        let boundaries = [
            #"{"kind":"user_message","text":"u"}"#, #"{"kind":"message_chunk","text":"a"}"#, Self.ask,
            #"{"kind":"permission_request","request_id":"p1","tool_name":"Bash","input":{}}"#,
            #"{"kind":"notice","message":"n"}"#, #"{"kind":"error","message":"e"}"#,
        ]
        for boundary in boundaries {
            let s = state([Self.call("t1", "a"), Self.call("t2", "b"), boundary, Self.call("t3", "c"), Self.call("t4", "d")])
            #expect(s.timeline.count == 3 && s.groups.map(\.items.count) == [2, 2], "\(boundary)")
            #expect(s.timeline[1] == .single(s.items[2]), "\(boundary)")
            // 片側が 1 件だけなら、境界をまたいで束ねない。
            let split = state([Self.call("t1", "a"), boundary, Self.call("t2", "b")])
            #expect(split.timeline == split.items.map(TimelineSegment.single), "\(boundary)")
        }
    }

    @Test func groupKeepsItsIDWhileStreamingAndTheSummaryFollows() {
        var s = state([Self.call("t1", "one"), Self.call("t2", "two")])
        let id = s.timeline[0].id
        #expect(id == "group-\(s.items[0].id)")
        #expect(s.groups[0].summary == ActivitySummary(totalTools: 2, doneTools: 0, failedTools: 0, hasThinking: false, isRunning: true, preview: "Bash two"))
        #expect(s.groups[0].summary.label == "ツール 0/2")

        s.apply(json(Self.finish("t2")))
        #expect(s.groups[0].summary.preview == "Bash one", "まだ動いている tool を見せる")
        s.apply(json(Self.finish("t1", failed: true)))
        #expect(s.groups[0].summary.isRunning, "tool の合間でも、応答が続く間は完了にしない")
        #expect(s.groups[0].summary.label == "ツール 2/2 · 失敗 1")
        s.apply(json(Self.thought))
        #expect(s.groups[0].summary.preview == "方針を考える")
        s.apply(json(Self.call("t3", "three")))
        s.apply(json(Self.finish("t3")))
        #expect(s.timeline.map(\.id) == [id])

        s.apply(json(Self.turnEnd))
        #expect(s.timeline.map(\.id) == [id])
        #expect(s.groups[0].summary == ActivitySummary(totalTools: 3, doneTools: 3, failedTools: 1, hasThinking: true, isRunning: false, preview: "Bash one"))
        #expect(s.groups[0].summary.label == "ツール 3 件 · 失敗 1")
    }

    @Test func finishedPreviewShowsTheLastFailure() {
        let s = state([
            Self.call("t1", "one"), Self.call("t2", "two"), Self.call("t3", "three"),
            Self.finish("t1", failed: true), Self.finish("t2", failed: true), Self.finish("t3"), Self.turnEnd,
        ])
        #expect(s.groups[0].summary.preview == "Bash two" && s.groups[0].summary.failedTools == 2)
    }

    @Test func onlyTheTailGroupFollowsStreaming() {
        let s = state([
            Self.call("t1", "one"), Self.call("t2", "two"), Self.finish("t1"), Self.finish("t2"),
            #"{"kind":"message_chunk","text":"続けます"}"#,
        ])
        #expect(s.isStreaming && s.groups[0].summary.isRunning == false)
        #expect(s.groups[0].summary.label == "ツール 2 件" && s.groups[0].summary.preview == "Bash two")
    }

    @Test func thinkingOnlyGroupIsLabeledAsThinking() {
        let s = state([Self.thought, Self.turnEnd, #"{"kind":"thought_chunk","text":"\n  次の案\n詳細"}"#, Self.turnEnd])
        #expect(s.groups.count == 1 && s.groups[0].summary.label == "思考")
        #expect(s.groups[0].summary.preview == "次の案" && !s.groups[0].summary.isRunning)
    }
}

private extension ConversationState {
    var groups: [ActivityGroup] {
        timeline.compactMap { if case .group(let group) = $0 { group } else { nil } }
    }
}
