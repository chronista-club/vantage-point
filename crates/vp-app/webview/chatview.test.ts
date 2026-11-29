import { describe, it, expect } from 'vitest'
import {
  foldInto,
  emptyChatState,
  deriveStatus,
  canDequeuePending,
  classifyToolRun,
  toolGroupStatus,
  lampOf,
  deriveNowLine,
  clampNowLine,
  subagentTaskLine,
  runningSubagents,
} from './chat-model'
import {
  linkOpenPayload,
  isTurnClosingEvent,
  formatToolInput,
  formatToolResult,
  shortenPath,
  toolOneLiner,
  headLine,
  classifyActivityRun,
  activityRunStatus,
  fmtElapsed,
  mdToHtml,
  creoLinkHtml,
  clampToolDetail,
  canSwitchTo,
  canCloseSession,
  chatKey,
  resolveAnswer,
  OTHER_LABEL } from './chatview'
import type { ConversationEvent } from './console'
import { marked as markedSingleton } from 'marked'

it('native Queue becomes read-only on host exit without losing waiting text or edit drafts', () => {
  const state = emptyChatState()
  const queue = {thread_id:'thread',turn_id:'turn',ready:true,items:[{id:'q',client_id:'c',text:'待機入力',editable:true}],error:null}
  foldInto(state,{kind:'codex_queue',queue,request_id:null,error:null})
  state.codexQueueEdits={q:'編集中'}
  foldInto(state,{kind:'engine_exited',message:'切断しました'})
  expect(state).toMatchObject({codexQueue:{ready:false,items:queue.items},codexQueueEdits:{q:'編集中'}})
})

it('native Queue acknowledgements keep rejected input and ignore stale acknowledgements', () => {
  const state = emptyChatState()
  Object.assign(state, { codexInput: { id: 'current', text: '追加指示', status: 'sending', error: null } })
  state.streaming = true
  foldInto(state, { kind: 'codex_queue', queue: null, request_id: 'old', error: null } as ConversationEvent)
  expect(state).toMatchObject({ codexInput: { id: 'current', status: 'sending' } })
  foldInto(state, { kind: 'codex_queue', queue: null, request_id: 'current', error: '宛先ターンは終了しました' } as ConversationEvent)
  expect(state).toMatchObject({ codexInput: { text: '追加指示', status: 'failed', error: '宛先ターンは終了しました' }, streaming: true })
})

// mem_1CeySwxuoVc17bGLnU5Np3: Queue は本文・送信待ちと独立した native snapshot。
it('native Queue snapshots preserve drafts and never append waiting input to history', () => {
  const state = emptyChatState()
  state.pending = '別エンジンの下書き'
  const queue = { thread_id: 'thread', turn_id: 'turn', ready: true,
    items: [{ id: 'queued', client_id: 'client', text: '次に実行', editable: true }], error: null }
  foldInto(state, { kind: 'codex_queue', queue, request_id: null, error: null } as ConversationEvent)
  expect(state).toMatchObject({ codexQueue: queue, pending: '別エンジンの下書き', items: [] })
  foldInto(state, { kind: 'codex_queue', queue: { ...queue, ready: false }, request_id: null, error: null } as ConversationEvent)
  expect(state).toMatchObject({ codexQueue: { ...queue, ready: false }, items: [] })
})

/** tool ChatItem を手軽に組む helper（classifyToolRun のテスト用）。 */
let toolSeq = 0
function tool(name: string, done = true, error = false) {
  return { kind: 'tool' as const, id: `${name}-${toolSeq++}`, name, done, error }
}

/** ConversationEvent 列を空 state に順に畳んで結果を返す helper。 */
function fold(events: ConversationEvent[]) {
  const s = emptyChatState()
  for (const ev of events) foldInto(s, ev)
  return s
}

describe('foldInto — ConversationEvent → ChatState 畳み込み (doc 33 C2)', () => {
  it('session_init が header を立てる', () => {
    const s = fold([
      { kind: 'session_init', session_id: 'sid-1', model: 'claude-haiku-4-5' },
    ])
    expect(s.header).toEqual({ model: 'claude-haiku-4-5', sessionId: 'sid-1' })
  })

  it('session_init が permission mode を per-lane に反映する（review #2）', () => {
    const s = fold([{ kind: 'session_init', session_id: 'sid-2', permission_mode: 'default' }])
    expect(s.permissionMode).toBe('default')
  })

  it('連続 message_chunk が 1 つの assistant item に accumulate する', () => {
    const s = fold([
      { kind: 'message_chunk', text: 'こん' },
      { kind: 'message_chunk', text: 'にちは' },
    ])
    expect(s.items).toEqual([{ kind: 'assistant', text: 'こんにちは' }])
    expect(s.streaming).toBe(true)
  })

  it('thinking と message は別 item に分かれ、各々 accumulate する', () => {
    const s = fold([
      { kind: 'thought_chunk', text: '考え' },
      { kind: 'thought_chunk', text: '中' },
      { kind: 'message_chunk', text: '答え' },
    ])
    expect(s.items).toEqual([
      // at = live 受信時刻（doc 57 §4.2）。replay でなければ刻まれる。
      { kind: 'thinking', text: '考え中', at: expect.any(Number) },
      { kind: 'assistant', text: '答え' },
    ])
  })

  it('thought_chunk で streaming が立つ（thinking も active turn = shimmer 判定用）', () => {
    const s = fold([{ kind: 'thought_chunk', text: '考え' }])
    expect(s.streaming).toBe(true)
  })

  it('replay_start で replaying=true、replay_end で false（再同期ローダーの trigger）', () => {
    // 初期は false
    expect(emptyChatState().replaying).toBe(false)
    // replay_start → 再同期中
    const mid = fold([{ kind: 'replay_start' }])
    expect(mid.replaying).toBe(true)
    // replay_start→replay_end で戻る
    const done = fold([{ kind: 'replay_start' }, { kind: 'replay_end', in_flight: false }])
    expect(done.replaying).toBe(false)
  })

  it('tool_call → tool_call_update が id 一致で done 化する', () => {
    const s = fold([
      { kind: 'tool_call', id: 'tu-1', name: 'Bash', input: { command: 'ls' } },
      { kind: 'tool_call_update', tool_use_id: 'tu-1', content: 'file.txt', is_error: false },
    ])
    expect(s.items).toEqual([
      {
        kind: 'tool',
        id: 'tu-1',
        name: 'Bash',
        done: true,
        error: false,
        input: { command: 'ls' },
        result: 'file.txt',
        // live 受信/settle 時刻（doc 57 §4.2 経過時間の材料）。
        at: expect.any(Number),
        doneAt: expect.any(Number),
      },
    ])
  })

  it('tool_call_update の is_error が error flag に載る', () => {
    const s = fold([
      { kind: 'tool_call', id: 'tu-x', name: 'Bash', input: {} },
      { kind: 'tool_call_update', tool_use_id: 'tu-x', content: 'boom', is_error: true },
    ])
    const tool = s.items[0]
    expect(tool.kind === 'tool' && tool.error).toBe(true)
  })

  it('id 不一致の update は既存 tool を触らない', () => {
    const s = fold([
      { kind: 'tool_call', id: 'tu-1', name: 'Read', input: {} },
      { kind: 'tool_call_update', tool_use_id: 'other', content: 'x', is_error: false },
    ])
    expect(s.items[0]).toEqual({
      kind: 'tool',
      id: 'tu-1',
      name: 'Read',
      done: false,
      error: false,
      input: {},
      at: expect.any(Number), // 孤児 update は doneAt を刻まない（done 化していない）
    })
  })

  it('plan は毎回 replace（累積しない）', () => {
    const s = fold([
      { kind: 'plan', entries: [{ content: 'a', status: 'pending' }] },
      {
        kind: 'plan',
        entries: [
          { content: 'a', status: 'completed' },
          { content: 'b', status: 'in_progress', active_form: 'doing b' },
        ],
      },
    ])
    expect(s.plan).toHaveLength(2)
    expect(s.plan[0].status).toBe('completed')
    expect(s.plan[1].active_form).toBe('doing b')
  })

  it('turn_completed で streaming が下り、cost が載る', () => {
    const s = fold([
      { kind: 'message_chunk', text: 'hi' },
      { kind: 'turn_completed', session_id: 'sid-1', cost_usd: 0.012 },
    ])
    expect(s.streaming).toBe(false)
    expect(s.cost).toBe(0.012)
  })

  it('turn 完了後の chunk は前 turn のバブルに融合しない（§5.1 封印）', () => {
    const s = fold([
      { kind: 'user_message', text: 'q1' },
      { kind: 'message_chunk', text: 'A' },
      { kind: 'turn_completed', session_id: 's' },
      { kind: 'message_chunk', text: 'B' }, // 別 turn = 新バブルになるべき
    ])
    const assistants = s.items.filter((i) => i.kind === 'assistant')
    expect(assistants.length).toBe(2) // 融合していない
    expect(assistants[0]).toMatchObject({ text: 'A', sealed: true })
    expect(assistants[1]).toMatchObject({ text: 'B' })
  })

  it('deriveStatus: streaming→応答中 / idle→待機中 / pending 反映（§5.1 status バー）', () => {
    expect(deriveStatus(null)).toMatchObject({ kind: 'idle' })
    const idle = emptyChatState()
    expect(deriveStatus(idle)).toMatchObject({ kind: 'idle', label: '待機中', pending: false })
    const streaming = fold([{ kind: 'message_chunk', text: 'hi' }])
    expect(deriveStatus(streaming)).toMatchObject({ kind: 'streaming', label: '応答中…' })
    // 待機中 かつ pending = flush 失敗の兆候を status が拾える
    idle.pending = 'buf'
    expect(deriveStatus(idle)).toMatchObject({ kind: 'idle', pending: true })
    // streaming なのに最終イベントから STALL_MS 超過 = 無反応(hang) を status が正直に暴く
    const stalled = fold([{ kind: 'message_chunk', text: 'hi' }])
    stalled.lastEventAt = 1000
    expect(deriveStatus(stalled, 1000 + 9000)).toMatchObject({ kind: 'streaming', stalled: true })
    // 本物の異常(error)は待機ではなくエラーとして出す
    const errored = fold([{ kind: 'error', message: 'x' }])
    expect(deriveStatus(errored)).toMatchObject({ kind: 'error', label: 'エラー' })
    // engine の休眠(engine_exited)は異常ではない = idle 扱いで「💤 休眠」と穏当に出す
    const dormant = fold([{ kind: 'engine_exited', message: '休眠' }])
    expect(deriveStatus(dormant)).toMatchObject({ kind: 'idle', label: '💤 休眠' })
  })

  it('lampOf: 灯 3 状態への畳み込み（doc 51 §1 A2 — 横目の視覚言語）', () => {
    // 動いている = run（streaming / thinking / tool）
    expect(lampOf(deriveStatus(fold([{ kind: 'message_chunk', text: 'hi' }])))).toBe('run')
    expect(lampOf(deriveStatus(fold([{ kind: 'thought_chunk', text: '…' }])))).toBe('run')
    // あなたが要る = need（HITL 質問/承認 + engine 異常 — 介入が要る側）
    const asking = fold([
      {
        kind: 'question',
        request_id: 'q1',
        questions: [{ question: 'どっち?', header: 'Q', options: [], multi_select: false }],
      },
    ])
    expect(lampOf(deriveStatus(asking))).toBe('need')
    expect(lampOf(deriveStatus(fold([{ kind: 'error', message: 'x' }])))).toBe('need')
    // 待っている = off（待機中 / 💤 休眠）— presence でなく活動の灯
    expect(lampOf(deriveStatus(emptyChatState()))).toBe('off')
    expect(lampOf(deriveStatus(fold([{ kind: 'engine_exited', message: '休眠' }])))).toBe('off')
    // stalled は run のまま（8s 無イベントは平常でも起きる — 嘘の告発は status 行の文字の領分）
    const stalled = fold([{ kind: 'message_chunk', text: 'hi' }])
    stalled.lastEventAt = 1000
    expect(lampOf(deriveStatus(stalled, 1000 + 9000))).toBe('run')
  })

  it('deriveNowLine: 質問要旨 > 契約 > 機械導出 > null（doc 51 §1 A3）', () => {
    // 待っている pane に「今」は無い — 空なら描かない
    expect(deriveNowLine(null)).toBeNull()
    expect(deriveNowLine(emptyChatState())).toBeNull()
    // turn 中の頼まれごと（機械導出の最終段 = user prompt 先頭）
    const working = fold([
      { kind: 'user_message', text: 'resize の設計を検討して\n詳細は…' },
      { kind: 'message_chunk', text: '見ています' },
    ])
    expect(deriveNowLine(working)).toBe('resize の設計を検討して')
    // 実行中 tool は頼まれごとより濃い
    const tooling = fold([
      { kind: 'user_message', text: '調査して' },
      { kind: 'tool_call', id: 't1', name: 'Grep', input: {} },
    ])
    expect(deriveNowLine(tooling)).toBe('Grep を実行中')
    // 契約（nowLine — A3b の口）は機械導出より濃い
    tooling.nowLine = 'panic 箇所を特定中'
    expect(deriveNowLine(tooling)).toBe('panic 箇所を特定中')
    // 契約の書き手 = `vp now` 発の now_line event（fold 経路）
    const reported = fold([
      { kind: 'user_message', text: '調査して' },
      { kind: 'message_chunk', text: 'x' },
      { kind: 'now_line', text: 'pty_slot の lock 順を確認中' },
    ])
    expect(deriveNowLine(reported)).toBe('pty_slot の lock 順を確認中')
    // 質問の要旨は契約より濃い（ボールが人にある）
    const asking = fold([
      {
        kind: 'question',
        request_id: 'q1',
        questions: [{ question: 'resize はどちらで束ねますか？', header: 'Q', options: [], multi_select: false }],
      },
    ])
    asking.nowLine = '古い自己報告'
    expect(deriveNowLine(asking)).toBe('resize はどちらで束ねますか？')
    // turn_completed で契約の「今」は消える
    const done = fold([{ kind: 'message_chunk', text: 'x' }])
    done.nowLine = '作業中'
    foldInto(done, { kind: 'turn_completed', session_id: 's1' })
    expect(done.nowLine).toBeNull()
    expect(deriveNowLine(done)).toBeNull()
  })

  it('clampNowLine: 先頭行のみ + 長すぎは…で切る（1 行らしさの保証）', () => {
    expect(clampNowLine('一行目\n二行目')).toBe('一行目')
    expect(clampNowLine(`${'あ'.repeat(70)}`)).toHaveLength(60)
    expect(clampNowLine(`${'あ'.repeat(70)}`).endsWith('…')).toBe(true)
  })

  it('isTurnClosingEvent: pending flush の発火契機（doc 35 §5.1 + engine_exited の自己修復継承）', () => {
    // turn を閉じる 3 種 = flush してよい（engine_exited は pending 送信が respawn トリガを兼ねる）
    expect(isTurnClosingEvent('turn_completed')).toBe(true)
    expect(isTurnClosingEvent('error')).toBe(true)
    expect(isTurnClosingEvent('engine_exited')).toBe(true)
    // turn 継続中 / 特殊 window では流さない（順序が壊れる — foldEvent のコメント参照）
    expect(isTurnClosingEvent('message_chunk')).toBe(false)
    expect(isTurnClosingEvent('replay_start')).toBe(false)
    expect(isTurnClosingEvent('replay_end')).toBe(false)
    expect(isTurnClosingEvent('question')).toBe(false)
    expect(isTurnClosingEvent('permission_request')).toBe(false)
  })

  it('canDequeuePending: 送信待ちを入力欄へ戻せる条件（composer が空 かつ pending あり）', () => {
    // 正常系: composer 空 + pending あり → 戻せる
    expect(canDequeuePending('', 'buffered')).toBe(true)
    // composer に打ちかけ下書き → 潰さないため戻せない（MVP グレーアウト）
    expect(canDequeuePending('typing…', 'buffered')).toBe(false)
    // 空白だけの下書きは「空」とみなす（trim）
    expect(canDequeuePending('   \n ', 'buffered')).toBe(true)
    // pending が無ければ戻す対象が無い
    expect(canDequeuePending('', null)).toBe(false)
    expect(canDequeuePending('', '')).toBe(false)
  })

  it('replay 終端の replay_end で streaming が真値に確定する（応答中の永久居座り根治）', () => {
    // replay は過去 assistant 発話を message_chunk で送るので streaming が立つ。
    // 生成中 turn が無ければ replay_end{in_flight:false} が下ろす。
    const idle = fold([
      { kind: 'replay_start' },
      { kind: 'user_message', text: 'q' },
      { kind: 'message_chunk', text: '過去の返答' },
      { kind: 'replay_end', in_flight: false },
    ])
    expect(idle.streaming).toBe(false)
    expect(deriveStatus(idle)).toMatchObject({ kind: 'idle', label: '待機中' })
    // 本当に生成中なら in_flight:true で streaming は立ったまま
    const live = fold([
      { kind: 'replay_start' },
      { kind: 'message_chunk', text: '生成中…' },
      { kind: 'replay_end', in_flight: true },
    ])
    expect(live.streaming).toBe(true)
  })

  it('turn_completed が context ゲージ（tokens/window）を載せ、欠落 turn では前値を保つ', () => {
    const s = emptyChatState()
    foldInto(s, {
      kind: 'turn_completed',
      session_id: 's',
      context_tokens: 38403,
      context_window: 200000,
    })
    expect(s.contextTokens).toBe(38403)
    expect(s.contextWindow).toBe(200000)
    // 値を運ばない turn（別 engine / 旧版）ではゲージを消さない。
    foldInto(s, { kind: 'turn_completed', session_id: 's' })
    expect(s.contextTokens).toBe(38403)
    expect(s.contextWindow).toBe(200000)
  })

  it('error は streaming を下ろし assistant item に警告を積む', () => {
    const s = fold([{ kind: 'error', message: 'boom' }])
    expect(s.streaming).toBe(false)
    const last = s.items[s.items.length - 1]
    expect(last.kind === 'assistant' && last.text.includes('boom')).toBe(true)
  })

  it('question が未回答の prompt item を積み、streaming を下ろす（HITL pause、doc 35 PR1）', () => {
    const s = fold([
      { kind: 'message_chunk', text: '確認です' },
      {
        kind: 'question',
        request_id: 'req-1',
        questions: [
          {
            question: 'どちらの言語？',
            header: 'Language',
            options: [
              { label: 'English', description: 'en' },
              { label: '日本語', description: 'ja' },
            ],
            multi_select: false,
          },
        ],
      },
    ])
    expect(s.streaming).toBe(false)
    const last = s.items[s.items.length - 1]
    expect(last.kind).toBe('prompt')
    if (last.kind === 'prompt') {
      expect(last.requestId).toBe('req-1')
      expect(last.answered).toBe(false)
      expect(last.questions[0].options).toHaveLength(2)
    }
  })

  it('回答後の message_chunk は新 assistant バブルを立てる（質問→継続の流れ）', () => {
    const s = fold([
      { kind: 'question', request_id: 'r1', questions: [{ question: 'Q?', header: 'H', options: [{ label: 'A', description: '' }], multi_select: false }] },
      { kind: 'message_chunk', text: '続き' },
    ])
    expect(s.items.map((i) => i.kind)).toEqual(['prompt', 'assistant'])
    expect(s.streaming).toBe(true)
  })

  // 答え先が無くなったカードは閉じる。ただし閉じる合図は「閉じた側（host）が id で知らせる」
  // permission_cancelled と、process が終わった engine_exited だけ。turn の終わりで一律に閉じると、
  // turn をまたいで承認を待つ claude（background subagent の can_use_tool）のカードまで閉じてしまう。
  const askBoth: ConversationEvent[] = [
    { kind: 'question', request_id: 'q1', questions: [{ question: 'Q?', header: 'H', options: [{ label: 'A', description: '' }], multi_select: false }] },
    { kind: 'permission_request', request_id: 'p1', tool_name: 'Bash', input: { command: 'ls' } },
  ]
  const promptOf = (s: ReturnType<typeof fold>, id: string) =>
    s.items.find((i) => i.kind === 'prompt' && i.requestId === id) as Extract<(typeof s.items)[number], { kind: 'prompt' }>

  it('permission_cancelled はその id のカードだけを打ち切りとして閉じる', () => {
    const s = fold([...askBoth, { kind: 'permission_cancelled', request_id: 'q1' }])
    expect(promptOf(s, 'q1').answered).toBe(true)
    expect(promptOf(s, 'q1').expired).toBe(true)
    expect(promptOf(s, 'q1').decision).toBeUndefined()
    expect(promptOf(s, 'p1').answered).toBe(false)
  })

  for (const end of [{ kind: 'turn_completed' }, { kind: 'error', message: 'boom' }] as ConversationEvent[]) {
    it(`${end.kind} だけでは未回答のカードを閉じない（turn をまたいで待つ engine がある）`, () => {
      const s = fold([...askBoth, end])
      expect(promptOf(s, 'q1').answered).toBe(false)
      expect(promptOf(s, 'p1').answered).toBe(false)
    })
  }

  it('engine_exited は未回答のカードを全部打ち切りとして閉じる', () => {
    const s = fold([...askBoth, { kind: 'engine_exited', message: '切断しました' }])
    for (const id of ['q1', 'p1']) {
      expect(promptOf(s, id).answered).toBe(true)
      expect(promptOf(s, id).expired).toBe(true)
    }
    expect(deriveStatus(s).label).not.toBe('質問待ち')
  })

  it('回答済みのカードは打ち切りにしない', () => {
    const s = fold([askBoth[0]])
    const p = promptOf(s, 'q1')
    p.answered = true
    p.answers = { 'Q?': 'A' }
    foldInto(s, { kind: 'permission_cancelled', request_id: 'q1' } as ConversationEvent)
    foldInto(s, { kind: 'engine_exited', message: 'x' } as ConversationEvent)
    expect(p.expired).toBeUndefined()
  })

  it('permission_request が allow/deny 用 permission prompt を積む（doc 35 PR3）', () => {
    const s = fold([
      { kind: 'message_chunk', text: 'Bash 実行前' },
      { kind: 'permission_request', request_id: 'perm-1', tool_name: 'Bash', input: { command: 'ls' } },
    ])
    expect(s.streaming).toBe(false)
    const last = s.items[s.items.length - 1]
    expect(last.kind).toBe('prompt')
    if (last.kind === 'prompt') {
      expect(last.requestId).toBe('perm-1')
      expect(last.answered).toBe(false)
      expect(last.permission?.toolName).toBe('Bash')
      expect(last.questions).toHaveLength(0)
    }
  })

  it('実ターン相当（init→thinking→tool→result→text→done）で item 構成が正しい', () => {
    const s = fold([
      { kind: 'session_init', session_id: 's', model: 'm' },
      { kind: 'thought_chunk', text: 'plan it' },
      { kind: 'tool_call', id: 't1', name: 'Read', input: {} },
      { kind: 'tool_call_update', tool_use_id: 't1', content: 'lines', is_error: false },
      { kind: 'message_chunk', text: 'done' },
      { kind: 'turn_completed', session_id: 's' },
    ])
    expect(s.items.map((i) => i.kind)).toEqual(['thinking', 'tool', 'assistant'])
    expect(s.streaming).toBe(false)
  })
})

describe('transcript replay — gui replay-on-attach', () => {
  /** repo が attach 時に送る replay 列（ReplayStart + 過去会話）。 */
  const replay: ConversationEvent[] = [
    { kind: 'replay_start' },
    { kind: 'user_message', text: '直して' },
    { kind: 'tool_call', id: 't1', name: 'Edit', input: {} },
    { kind: 'tool_call_update', tool_use_id: 't1', content: 'ok', is_error: false },
    { kind: 'message_chunk', text: '直しました' },
  ]

  it('user_message が user bubble として復元される', () => {
    const s = fold(replay)
    expect(s.items).toEqual([
      { kind: 'user', text: '直して' },
      { kind: 'tool', id: 't1', name: 'Edit', done: true, error: false, input: {}, result: 'ok' },
      { kind: 'assistant', text: '直しました' },
    ])
  })

  it('replay_start は既存の会話をクリアする（live 途中で attach しても混ざらない）', () => {
    const s = emptyChatState()
    foldInto(s, { kind: 'message_chunk', text: '古い応答' })
    foldInto(s, { kind: 'plan', entries: [{ content: 'old', status: 'pending' }] })
    expect(s.items).toHaveLength(1)

    for (const ev of replay) foldInto(s, ev)
    expect(s.items.map((i) => i.kind)).toEqual(['user', 'tool', 'assistant'])
    expect(s.plan).toEqual([])
  })

  /** terminal replay の clear-prefix と同じ教訓: backend は新規 attach と reconnect を
   *  区別できないので、replay は冪等でなければならない。 */
  it('replay が二重に届いても会話は二重化しない（冪等 — reconnect / demand 再発火）', () => {
    const once = fold(replay)
    const twice = fold([...replay, ...replay])
    expect(twice.items).toEqual(once.items)
  })

  it('replay 後に live event が続いても正しく積み上がる', () => {
    const s = fold([...replay, { kind: 'user_message', text: '次' }])
    expect(s.items.map((i) => i.kind)).toEqual(['user', 'tool', 'assistant', 'user'])
  })

  it('replay_start は header を保持する（live engine の session_init 由来）', () => {
    const s = emptyChatState()
    foldInto(s, { kind: 'session_init', session_id: 'sid', model: 'opus' })
    foldInto(s, { kind: 'replay_start' })
    expect(s.header).toEqual({ model: 'opus', sessionId: 'sid' })
  })

  it('replay_start は context ゲージを保持する（transcript は turn_completed を運ばないため）', () => {
    const s = emptyChatState()
    foldInto(s, {
      kind: 'turn_completed',
      session_id: 'sid',
      context_tokens: 50000,
      context_window: 200000,
    })
    foldInto(s, { kind: 'replay_start' })
    expect(s.contextTokens).toBe(50000)
    expect(s.contextWindow).toBe(200000)
  })
})

/**
 * 生成中（in-flight）の replay 着地。
 *
 * claude は message を完了時にしか transcript へ flush しない。assistant が生成している最中に
 * WS/QUIC が瞬断して demand が再発火すると、replay は「生成中 message の直前まで」しか
 * disk から復元できない。conversation topic は非 retained なので、瞬断前に届いていた delta は
 * どこにも残っていない。
 *
 * そこで backend（ClaudeHost）は未 commit の増分を in-flight tail として保持し、
 * replay 列を `transcript(commit 済み) ++ tail(未 commit)` として送る。以下はその契約を
 * frontend 側から固定するテスト。
 */
describe('replay が in-flight stream の途中に着地した場合', () => {
  /** 瞬断前に GUI が既に描いていた状態（committed 部 + 生成中の途中まで）。 */
  function liveStateBeforeBlip() {
    const s = emptyChatState()
    foldInto(s, { kind: 'user_message', text: '直して' })
    foldInto(s, { kind: 'tool_call', id: 't1', name: 'Edit', input: {} })
    foldInto(s, { kind: 'tool_call_update', tool_use_id: 't1', content: 'ok', is_error: false })
    foldInto(s, { kind: 'message_chunk', text: '直しま' })
    return s
  }

  /** backend が瞬断後に送る replay 列。tail が生成中 message の現在までを運ぶ。 */
  const replayWithTail: ConversationEvent[] = [
    { kind: 'replay_start' },
    // --- transcript（commit 済み） ---
    { kind: 'user_message', text: '直して' },
    { kind: 'tool_call', id: 't1', name: 'Edit', input: {} },
    { kind: 'tool_call_update', tool_use_id: 't1', content: 'ok', is_error: false },
    // --- in-flight tail（disk にまだ無い増分） ---
    { kind: 'message_chunk', text: '直しま' },
  ]

  it('tail が生成中の assistant バブルを復元する（瞬断前と同じ state に収束）', () => {
    const before = liveStateBeforeBlip()
    const restored = fold(replayWithTail)
    // 時刻（at/doneAt）は意図した非対称: live は刻み、replay は刻まない（doc 57 §4.2 —
    // 実時間を再現できないものに時刻を偽装しない）。収束の主張は構造なので時刻を除いて比較。
    const strip = (items: unknown[]) =>
      items.map((i) => {
        const { at: _a, doneAt: _d, ...rest } = i as { at?: number; doneAt?: number }
        return rest
      })
    expect(strip(restored.items)).toEqual(strip(before.items))
  })

  it('復帰後の message_chunk は既存バブルに繋がる（文の途中で新バブルを立てない）', () => {
    const s = fold(replayWithTail)
    foldInto(s, { kind: 'message_chunk', text: 'した' })

    expect(s.items.map((i) => i.kind)).toEqual(['user', 'tool', 'assistant'])
    const last = s.items[s.items.length - 1]
    expect(last.kind === 'assistant' && last.text).toBe('直しました')
  })

  it('tail が無いまま chunk が続くと文が割れる（= tail が防いでいる退行の再現）', () => {
    // tail を落とした replay 列（PR #699 時点の挙動）。
    const withoutTail = replayWithTail.filter((e) => e.kind !== 'message_chunk')
    const s = fold(withoutTail)
    foldInto(s, { kind: 'message_chunk', text: 'した' })

    const last = s.items[s.items.length - 1]
    expect(last.kind === 'assistant' && last.text).toBe('した') // 「直しま」が失われる
  })

  it('tail の message_chunk が streaming を立て直す（カーソルが戻る）', () => {
    const s = fold(replayWithTail)
    expect(s.streaming).toBe(true)
  })

  it('生成中の thinking も tail 経由なら復元される（commit 済み thinking は disk に残らない）', () => {
    const s = fold([
      { kind: 'replay_start' },
      { kind: 'user_message', text: 'やって' },
      // tail: 生成中の thinking 増分
      { kind: 'thought_chunk', text: '考え' },
      { kind: 'thought_chunk', text: '中' },
    ])
    expect(s.items).toEqual([
      { kind: 'user', text: 'やって' },
      { kind: 'thinking', text: '考え中' },
    ])
    expect(s.streaming).toBe(true)
  })

  it('tail 込みの replay も冪等（demand が何度再発火しても二重化しない）', () => {
    const once = fold(replayWithTail)
    const twice = fold([...replayWithTail, ...replayWithTail])
    expect(twice.items).toEqual(once.items)
  })

  it('replay 直後に届く tool_call_update も id で結ばれる（tool 実行中に着地）', () => {
    // 瞬断時に Edit が実行中 → transcript には tool_call だけが載っている。
    const s = fold([
      { kind: 'replay_start' },
      { kind: 'user_message', text: '直して' },
      { kind: 'tool_call', id: 't1', name: 'Edit', input: {} },
    ])
    foldInto(s, { kind: 'tool_call_update', tool_use_id: 't1', content: 'ok', is_error: false })

    expect(s.items[1]).toEqual({
      kind: 'tool',
      id: 't1',
      name: 'Edit',
      done: true,
      error: false,
      input: {},
      result: 'ok',
    })
  })

  it('孤児 tool_call_update は既存 item を壊さない（backend 不変条件の最終防衛線）', () => {
    const s = fold([
      { kind: 'replay_start' },
      { kind: 'message_chunk', text: '本文' },
      // 結び先の tool_call が無い update（起きたら backend のバグ）
      { kind: 'tool_call_update', tool_use_id: 'ghost', content: 'x', is_error: false },
    ])
    expect(s.items).toEqual([{ kind: 'assistant', text: '本文' }])
  })
})

describe('linkOpenPayload — chat リンクの OS ブラウザ起動 一次弾き（scheme 検証）', () => {
  it('https は open-url ペイロードを返す', () => {
    expect(linkOpenPayload('https://localhost:5173/creo-ui/')).toBe(
      JSON.stringify({ t: 'open-url', url: 'https://localhost:5173/creo-ui/' }),
    )
  })

  it('http も open-url ペイロードを返す', () => {
    expect(linkOpenPayload('http://example.com')).toBe(
      JSON.stringify({ t: 'open-url', url: 'http://example.com' }),
    )
  })

  it('file: は null（webview に file:// を開かせない — 多層防御）', () => {
    expect(linkOpenPayload('file:///etc/passwd')).toBeNull()
  })

  it('javascript: は null（scheme injection を通さない）', () => {
    expect(linkOpenPayload('javascript:alert(1)')).toBeNull()
  })

  it('相対リンクは null（webview 内遷移も抑止 = ハンドラ側 preventDefault で担保、emit はしない）', () => {
    expect(linkOpenPayload('/creo-ui/')).toBeNull()
    expect(linkOpenPayload('#section')).toBeNull()
  })

  it('空 href は null', () => {
    expect(linkOpenPayload('')).toBeNull()
  })
})

describe('classifyToolRun — 連続同名 tool の accordion 集約 (描画時のみ・reducer 非依存)', () => {
  it('単発 tool は single（畳まない）', () => {
    const items = [tool('Bash')]
    expect(classifyToolRun(items, 0)).toEqual({ role: 'single' })
  })

  it('連続同名 2 件: 先頭が head で run 全体を持ち、2 件目が member', () => {
    const a = tool('Agent')
    const b = tool('Agent')
    const items = [a, b]
    const head = classifyToolRun(items, 0)
    expect(head.role).toBe('head')
    expect(head.role === 'head' && head.run).toEqual([a, b])
    expect(classifyToolRun(items, 1)).toEqual({ role: 'member' })
  })

  it('連続同名 4 件（Agent ×4）: head 1 + member 3', () => {
    const items = [tool('Agent'), tool('Agent'), tool('Agent'), tool('Agent')]
    expect(classifyToolRun(items, 0).role).toBe('head')
    expect(classifyToolRun(items, 1)).toEqual({ role: 'member' })
    expect(classifyToolRun(items, 2)).toEqual({ role: 'member' })
    expect(classifyToolRun(items, 3)).toEqual({ role: 'member' })
    const head = classifyToolRun(items, 0)
    expect(head.role === 'head' && head.run.length).toBe(4)
  })

  it('異なる名前は run を分断する（Bash / Agent×2 / Bash）', () => {
    const items = [tool('Bash'), tool('Agent'), tool('Agent'), tool('Bash')]
    expect(classifyToolRun(items, 0)).toEqual({ role: 'single' }) // 先頭 Bash 単発
    expect(classifyToolRun(items, 1).role).toBe('head') // Agent run 先頭
    expect(classifyToolRun(items, 2)).toEqual({ role: 'member' }) // Agent run 2件目
    expect(classifyToolRun(items, 3)).toEqual({ role: 'single' }) // 末尾 Bash 単発
  })

  it('非 tool（assistant 等）が run を分断する', () => {
    const items = [
      tool('Agent'),
      { kind: 'assistant' as const, text: '間の応答' },
      tool('Agent'),
    ]
    // 前後の Agent は間に非 tool が挟まるので各々 single
    expect(classifyToolRun(items, 0)).toEqual({ role: 'single' })
    expect(classifyToolRun(items, 2)).toEqual({ role: 'single' })
  })

  it('append-only で single→head へ昇格する（stream 追記の再現）', () => {
    // Agent 1 件時点は single
    const one = [tool('Agent')]
    expect(classifyToolRun(one, 0)).toEqual({ role: 'single' })
    // 同名がもう 1 件 push されると先頭は head へ（描画側は reactive に再評価）
    const two = [...one, tool('Agent')]
    expect(classifyToolRun(two, 0).role).toBe('head')
  })

  it('run は末尾でも成立（末尾で走行中の Agent×2）', () => {
    const items = [
      { kind: 'assistant' as const, text: 'やります' },
      tool('Agent', true),
      tool('Agent', false), // 走行中
    ]
    expect(classifyToolRun(items, 1).role).toBe('head')
    expect(classifyToolRun(items, 2)).toEqual({ role: 'member' })
  })
})

describe('toolGroupStatus — accordion header の集約 status（エンジン状態を偽らない）', () => {
  it('全 tool done・error 無し → ✓', () => {
    expect(toolGroupStatus([tool('Agent', true), tool('Agent', true)])).toEqual({
      running: false,
      label: '✓',
    })
  })

  it('全 tool settle・1 件 error → error', () => {
    expect(toolGroupStatus([tool('Agent', true, true), tool('Agent', true)])).toEqual({
      running: false,
      label: 'error',
    })
  })

  it('走行中は完了数 {done}/{count} を返す（畳んだままでも進捗が見える）', () => {
    expect(toolGroupStatus([tool('Agent', true), tool('Agent', false), tool('Agent', false)])).toEqual(
      { running: true, label: '1/3' },
    )
  })

  it('1 件 error で終わっても他が in-flight なら running を偽らない（moody-blues #2 の反例）', () => {
    // [done+error, 走行中, 走行中] → error/✓ に落とさず「1/3 実行中」を維持する
    const s = toolGroupStatus([tool('Agent', true, true), tool('Agent', false), tool('Agent', false)])
    expect(s.running).toBe(true)
    expect(s.label).toBe('1/3')
  })

  it('1 件も done でない開始直後 → 0/N running', () => {
    expect(toolGroupStatus([tool('Agent', false), tool('Agent', false)])).toEqual({
      running: true,
      label: '0/2',
    })
  })
})

describe('tool 詳細の保持 — accordion の個別展開の表示源（reducer 契約）', () => {
  it('tool_call の input を捨てずに保持する（詳細を開くために要る）', () => {
    const s = fold([
      { kind: 'tool_call', id: 't1', name: 'Bash', input: { command: 'ls -la', description: '一覧' } },
    ])
    const t = s.items[0]
    expect(t.kind === 'tool' && t.input).toEqual({ command: 'ls -la', description: '一覧' })
  })

  it('tool_call_update の content を result として保持する', () => {
    const s = fold([
      { kind: 'tool_call', id: 't1', name: 'Bash', input: { command: 'ls' } },
      { kind: 'tool_call_update', tool_use_id: 't1', content: 'a.txt\nb.txt', is_error: false },
    ])
    const t = s.items[0]
    expect(t.kind === 'tool' && t.result).toBe('a.txt\nb.txt')
  })

  it('error の結果本文も保持する（失敗理由を個別に開いて読める）', () => {
    const s = fold([
      { kind: 'tool_call', id: 't1', name: 'Bash', input: { command: 'nope' } },
      { kind: 'tool_call_update', tool_use_id: 't1', content: 'command not found', is_error: true },
    ])
    const t = s.items[0]
    expect(t.kind === 'tool' && t.error).toBe(true)
    expect(t.kind === 'tool' && t.result).toBe('command not found')
  })

  it('連続同名 tool でも各件が別々の input/result を持つ（group を開いて個別に掘れる）', () => {
    const s = fold([
      { kind: 'tool_call', id: 'a', name: 'Bash', input: { command: 'one' } },
      { kind: 'tool_call_update', tool_use_id: 'a', content: 'r1', is_error: false },
      { kind: 'tool_call', id: 'b', name: 'Bash', input: { command: 'two' } },
      { kind: 'tool_call_update', tool_use_id: 'b', content: 'r2', is_error: false },
    ])
    const tools = s.items.filter((i) => i.kind === 'tool')
    expect(tools).toHaveLength(2)
    expect(tools.map((t) => (t.kind === 'tool' ? t.result : null))).toEqual(['r1', 'r2'])
    // group 集約（描画時）とは独立に、各件の詳細が残っている
    expect(classifyToolRun(s.items, 0).role).toBe('head')
    expect(classifyToolRun(s.items, 1)).toEqual({ role: 'member' })
  })
})

describe('subagent_message — Agent の子の発話を親と取り違えない（--forward-subagent-text）', () => {
  /** 親が Agent を呼び、子が thinking→text を返す最小の実 turn。 */
  const withSubagent = (): ConversationEvent[] => [
    { kind: 'message_chunk', text: '子に投げます' },
    { kind: 'tool_call', id: 'toolu_1', name: 'Agent', input: { prompt: '6x7 は?', subagent_type: 'general-purpose' } },
    { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'prompt', text: '6x7 は?' },
    { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'thinking', text: '掛け算する' },
    { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'text', text: '42' },
    { kind: 'tool_call_update', tool_use_id: 'toolu_1', content: '42', is_error: false },
    { kind: 'message_chunk', text: '答えは 42 です' },
  ]

  it('subagent の発話は親 tool にぶら下がる（item は増えない）', () => {
    const s = fold(withSubagent())
    // assistant / tool の 2 種だけ。subagent 用の独立 item は生えない
    expect(s.items.map((i) => i.kind)).toEqual(['assistant', 'tool', 'assistant'])
    const t = s.items[1]
    expect(t.kind === 'tool' && t.subagent).toEqual([
      { role: 'prompt', text: '6x7 は?' },
      { role: 'thinking', text: '掛け算する' },
      { role: 'text', text: '42' },
    ])
  })

  it('★ subagent の発話が親の吹き出しに混ざらない（親が言っていないことを言わせない）', () => {
    const s = fold(withSubagent())
    const assistants = s.items.filter((i) => i.kind === 'assistant')
    const texts = assistants.map((a) => (a.kind === 'assistant' ? a.text : ''))
    // 親の発話は 2 つとも自分の言葉だけ。子の "42" / "掛け算する" は入らない
    expect(texts).toEqual(['子に投げます', '答えは 42 です'])
    expect(texts.join('')).not.toContain('掛け算する')
  })

  it('★ subagent の prompt が user 発話として描かれない', () => {
    const s = fold(withSubagent())
    // 子への指示は user bubble を作らない（人間が打ったように見せない）
    expect(s.items.some((i) => i.kind === 'user')).toBe(false)
  })

  it('連続する同 role は 1 節に畳む（thinking が細切れにならない）', () => {
    const s = fold([
      { kind: 'tool_call', id: 'toolu_1', name: 'Agent', input: {} },
      { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'thinking', text: 'まず' },
      { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'thinking', text: 'つぎに' },
      { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'text', text: '答え' },
    ])
    const t = s.items[0]
    expect(t.kind === 'tool' && t.subagent).toEqual([
      { role: 'thinking', text: 'まず\nつぎに' },
      { role: 'text', text: '答え' },
    ])
  })

  it('親 tool の無い subagent_message は既存 item を壊さない（孤児の最終防衛線）', () => {
    const s = fold([
      { kind: 'message_chunk', text: '本文' },
      { kind: 'subagent_message', parent_tool_use_id: 'ghost', role: 'text', text: '迷子' },
    ])
    expect(s.items).toEqual([{ kind: 'assistant', text: '本文' }])
  })

  it('tool_use / tool_result は連続しても畳まない（1 呼び出し = 1 節）', () => {
    const s = fold([
      { kind: 'tool_call', id: 'toolu_1', name: 'Agent', input: {} },
      { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'tool_use', text: 'Read\n{"file_path":"/a"}' },
      { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'tool_use', text: 'Read\n{"file_path":"/b"}' },
      { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'tool_result', text: 'A' },
      { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'tool_result', text: 'B' },
    ])
    const t = s.items[0]
    expect(t.kind === 'tool' && t.subagent?.map((e) => e.role)).toEqual([
      'tool_use',
      'tool_use',
      'tool_result',
      'tool_result',
    ])
  })

  it('subagent_task は親 tool に畳まれ、来た field だけ上書きする（部分スナップショット）', () => {
    const s = fold([
      { kind: 'tool_call', id: 'toolu_1', name: 'Agent', input: {} },
      {
        kind: 'subagent_task',
        parent_tool_use_id: 'toolu_1',
        task_id: 't1',
        status: 'running',
        description: 'Summarize',
        subagent_type: 'general-purpose',
        backgrounded: false,
      },
      {
        kind: 'subagent_task',
        parent_tool_use_id: 'toolu_1',
        task_id: 't1',
        status: 'running',
        description: 'Reading /etc/hosts',
        last_tool_name: 'Read',
        total_tokens: 39234,
        tool_uses: 1,
        duration_ms: 1122,
      },
      { kind: 'subagent_task', parent_tool_use_id: 'toolu_1', task_id: 't1', status: 'completed', summary: '要約' },
    ])
    const t = s.items[0]
    expect(t.kind === 'tool' && t.task).toEqual({
      taskId: 't1',
      status: 'completed',
      description: 'Reading /etc/hosts',
      subagentType: 'general-purpose',
      backgrounded: false,
      lastToolName: 'Read',
      totalTokens: 39234,
      toolUses: 1,
      durationMs: 1122,
      summary: '要約',
    })
    // item は増えない
    expect(s.items).toHaveLength(1)
  })

  it('親 tool の無い subagent_task は捨てる', () => {
    const s = fold([
      { kind: 'message_chunk', text: '本文' },
      { kind: 'subagent_task', parent_tool_use_id: 'ghost', task_id: 't', status: 'running' },
    ])
    expect(s.items).toEqual([{ kind: 'assistant', text: '本文' }])
  })

  it('subagentTaskLine は tui の Agent 行と同じ粒度で 1 行にする', () => {
    expect(
      subagentTaskLine({
        taskId: 't',
        status: 'running',
        subagentType: 'general-purpose',
        description: 'Reading /etc/hosts',
        lastToolName: 'Read',
        toolUses: 3,
        totalTokens: 39234,
        durationMs: 61500,
        backgrounded: true,
      }),
    ).toBe('general-purpose · Reading /etc/hosts · Read · 3 tools · 39.2k tok · 1m 2s · background')
    expect(subagentTaskLine({ taskId: 't', status: 'running', toolUses: 1, totalTokens: 900, durationMs: 1122 })).toBe(
      '1 tool · 900 tok · 1.1s',
    )
  })

  it('並行した複数 Agent の発話が互いに混ざらない（parent id で分かれる）', () => {
    const s = fold([
      { kind: 'tool_call', id: 'a', name: 'Agent', input: {} },
      { kind: 'tool_call', id: 'b', name: 'Agent', input: {} },
      { kind: 'subagent_message', parent_tool_use_id: 'b', role: 'text', text: 'B の答え' },
      { kind: 'subagent_message', parent_tool_use_id: 'a', role: 'text', text: 'A の答え' },
    ])
    const tools = s.items.filter((i) => i.kind === 'tool')
    expect(tools.map((t) => (t.kind === 'tool' ? t.subagent?.[0]?.text : null))).toEqual([
      'A の答え',
      'B の答え',
    ])
  })

  it('subagent があれば tool は「詳細あり」扱いになる（caret が出る条件）', () => {
    const s = fold([
      { kind: 'tool_call', id: 'toolu_1', name: 'Agent', input: {} }, // input 空 = それ単体では詳細なし
      { kind: 'subagent_message', parent_tool_use_id: 'toolu_1', role: 'text', text: '42' },
    ])
    const t = s.items[0]
    // input は {} で formatToolInput→null だが、subagent があるので開ける
    expect(t.kind === 'tool' && formatToolInput(t.input)).toBeNull()
    expect(t.kind === 'tool' && (t.subagent?.length ?? 0) > 0).toBe(true)
  })
})

describe('formatToolInput / formatToolResult — 詳細の表示整形（純関数）', () => {
  it('object は pretty JSON になる', () => {
    expect(formatToolInput({ command: 'ls' })).toBe('{\n  "command": "ls"\n}')
  })

  it('string はそのまま通す', () => {
    expect(formatToolInput('raw text')).toBe('raw text')
  })

  it('空 input（{} / [] / 空文字 / null / undefined）は詳細なし = null', () => {
    // 「開いても空」を作らないための判定 — caret を出すかがこれで決まる
    expect(formatToolInput({})).toBeNull()
    expect(formatToolInput([])).toBeNull()
    expect(formatToolInput('')).toBeNull()
    expect(formatToolInput(null)).toBeNull()
    expect(formatToolInput(undefined)).toBeNull()
  })

  it('JSON 化できない入力でも落ちない（循環参照）', () => {
    const cyclic: Record<string, unknown> = {}
    cyclic.self = cyclic
    expect(() => formatToolInput(cyclic)).not.toThrow()
  })

  it('result は空文字/undefined が null、中身があればそのまま', () => {
    expect(formatToolResult(undefined)).toBeNull()
    expect(formatToolResult('')).toBeNull()
    expect(formatToolResult('done')).toBe('done')
  })
})

describe('clampToolDetail — 巨大 detail の honest clamp（黙って切らない）', () => {
  it('上限以下はそのまま・省略 0', () => {
    expect(clampToolDetail('short', 10)).toEqual({ text: 'short', omitted: 0 })
  })

  it('ちょうど上限もそのまま', () => {
    expect(clampToolDetail('12345', 5)).toEqual({ text: '12345', omitted: 0 })
  })

  it('超過は切り詰め、省略した文字数を返す（UI が「…N 文字省略」を出せる）', () => {
    expect(clampToolDetail('abcdefghij', 4)).toEqual({ text: 'abcd', omitted: 6 })
  })
})

describe('canCloseSession — session tab の × 表示条件（doc 38 Phase 3 → doc 39）', () => {
  it('1 本以下では × を出さない（最後の 1 本は backend も Err で拒否）', () => {
    expect(canCloseSession(0)).toBe(false)
    expect(canCloseSession(1)).toBe(false)
  })

  it('2 本以上の非 root タブで × を出す', () => {
    expect(canCloseSession(2)).toBe(true)
    expect(canCloseSession(5)).toBe(true)
    expect(canCloseSession(2, false)).toBe(true)
  })

  it('root タブは本数に依らず隠す（backend の「root は remove 不可」の UI 反映 — doc 39 §6）', () => {
    expect(canCloseSession(2, true)).toBe(false)
    expect(canCloseSession(5, true)).toBe(false)
  })

  it('旧 SP（root field なし = undefined）は従来挙動（本数のみ）に倒す', () => {
    expect(canCloseSession(2, undefined)).toBe(true)
  })
})

describe('canSwitchTo — kind badge の gating（doc 50 §4.6 A6 ②）', () => {
  it('→tui は常に可（tui は login shell に流し込むだけ = §4.0 帰結 1）', () => {
    expect(canSwitchTo('tui', true)).toBe(true)
    expect(canSwitchTo('tui', false)).toBe(true)
    // 能力の申告が無くても tui へは戻せる（term は engine 非依存）。
    expect(canSwitchTo('tui', undefined)).toBe(true)
  })

  it('→gui は server が chat_capable と申告した session のみ', () => {
    expect(canSwitchTo('gui', true)).toBe(true)
    expect(canSwitchTo('gui', false)).toBe(false)
  })

  it('未申告（旧 SP）は不可に倒す — 行き止まりを出さない', () => {
    // 押しても server に弾かれるだけの badge を出さない（newPaneChoices と同じ規律）。
    expect(canSwitchTo('gui', undefined)).toBe(false)
  })

  it('判定は server の申告 1 本で、engine 名の型分岐を持たない', () => {
    // shell の chat host が実装された日、server が true を送るだけで badge が生える
    // （client 側の gating を touch しない = 能力表の SSOT は server）。
    expect(canSwitchTo('gui', true)).toBe(true)
  })
})


// ---------------------------------------------------------------------------
// chatKey — 会話 store の (lane, session) key（doc 50 §4.3 #1）
// ---------------------------------------------------------------------------

describe('chatKey — lane と session が衝突なく畳める', () => {
  it('lane と session を NUL で連結する', () => {
    expect(chatKey('vp/root', 1)).toBe(`vp/root\u00001`)
  })

  it('別 session は別 key', () => {
    expect(chatKey('vp/root', 1)).not.toBe(chatKey('vp/root', 2))
  })

  it('別 lane は別 key', () => {
    expect(chatKey('vp/root', 1)).not.toBe(chatKey('vp/sub/a', 1))
  })

  // key の分離が壊れる典型: 区切りが lane 名に現れうる文字だと、別の (lane, session) が
  // 同じ key に潰れる。`#` や `:` を区切りに選ぶとこの組で衝突する。
  it('lane 名に区切り候補（# : / 空白）が入っても衝突しない', () => {
    const pairs: [string, number][] = [
      ['vp/root#2', 1],
      ['vp/root', 21],
      ['vp:root', 1],
      ['vp/root 2', 1],
      ['vp/sub/a#1', 2],
    ]
    const keys = pairs.map(([l, s]) => chatKey(l, s))
    expect(new Set(keys).size).toBe(pairs.length)
  })

  // prefix 走査（clearReplaying が lane の全 session を舐める経路）が、名前の前方一致で
  // 隣の lane を巻き込まないこと。`vp/root` の prefix で `vp/root-2` を拾ってはいけない。
  it('lane prefix 走査が名前の前方一致で隣の lane を巻き込まない', () => {
    const prefix = `vp/root\u0000`
    expect(chatKey('vp/root', 3).startsWith(prefix)).toBe(true)
    expect(chatKey('vp/root-2', 3).startsWith(prefix)).toBe(false)
    expect(chatKey('vp/rootlike', 1).startsWith(prefix)).toBe(false)
  })
})

describe('resolveAnswer — 選択状態 → engine に送る回答文字列（Other / 空欄の扱い）', () => {
  it('通常の単一選択は label をそのまま返す', () => {
    expect(resolveAnswer(['はい'], '', false)).toBe('はい')
  })

  // Other は sentinel。engine には**入力欄の中身**が行く（sentinel が漏れると AI が
  // 意味不明な文字列を回答として受け取る）。
  it('Other は sentinel でなく入力値に置換される', () => {
    expect(resolveAnswer([OTHER_LABEL], '自分で書いた答え', false)).toBe('自分で書いた答え')
    expect(resolveAnswer([OTHER_LABEL], '  前後に空白  ', false)).toBe('前後に空白')
  })

  // 「Other を選んだだけ」で確定できると、AI には空欄が回答として届く。
  // 空文字 = 未回答の signal として呼び手（canConfirm）が確定を止める契約。
  it('Other を選んで未入力なら空文字（= 未回答）を返す', () => {
    expect(resolveAnswer([OTHER_LABEL], '', false)).toBe('')
    expect(resolveAnswer([OTHER_LABEL], '   ', false)).toBe('')
  })

  it('multiSelect は ", " 結合、Other は入力値として混ざる', () => {
    expect(resolveAnswer(['A', 'B'], '', true)).toBe('A, B')
    expect(resolveAnswer(['A', OTHER_LABEL], 'C', true)).toBe('A, C')
  })

  // multi で Other 未入力のとき、空要素が混じって "A, " のような壊れた回答にならないこと。
  it('multiSelect で Other 未入力なら空要素を落とす', () => {
    expect(resolveAnswer(['A', OTHER_LABEL], '', true)).toBe('A')
  })

  it('未選択は空文字（= 未回答）', () => {
    expect(resolveAnswer([], '何か書いてあっても', false)).toBe('')
  })
})

describe('shortenPath — 親 1 段 + basename (doc 57 §6-1)', () => {
  it('深い path は末尾 2 段に短縮する', () => {
    expect(shortenPath('/Users/x/repos/vp/crates/vp-app/webview/chatview.tsx')).toBe(
      'webview/chatview.tsx',
    )
    expect(shortenPath('crates/vantage-point/src/conversation/engine.rs')).toBe(
      'conversation/engine.rs',
    )
  })
  it('2 段以下はそのまま（先頭 / だけ落ちる）', () => {
    expect(shortenPath('src/main.rs')).toBe('src/main.rs')
    expect(shortenPath('/Cargo.toml')).toBe('Cargo.toml')
    expect(shortenPath('README.md')).toBe('README.md')
  })
  it('Windows 区切り（\\）も短縮できる — 無短縮だと ellipsis で basename 側から欠ける', () => {
    expect(shortenPath('C:\\Users\\mako\\repos\\vp\\src\\model.rs')).toBe('src/model.rs')
  })
})

describe('toolOneLiner — tool ピルの 1 ライナー (doc 57 §4.4)', () => {
  it('Bash は description を優先し、無ければ command の先頭行', () => {
    expect(toolOneLiner('Bash', { command: 'cargo test', description: 'テスト実行' })).toBe(
      'テスト実行',
    )
    expect(toolOneLiner('Bash', { command: 'cargo test -p vp\n# 続き' })).toBe(
      'cargo test -p vp',
    )
  })
  it('file 系は file_path を親 1 段 + basename に短縮', () => {
    expect(toolOneLiner('Edit', { file_path: '/a/b/c/model.rs', old_string: 'x' })).toBe(
      'c/model.rs',
    )
    expect(toolOneLiner('Read', { file_path: '/tmp/shot.png' })).toBe('tmp/shot.png')
    expect(toolOneLiner('NotebookEdit', { notebook_path: '/a/nb/x.ipynb' })).toBe('nb/x.ipynb')
  })
  it('Grep/Glob は pattern、Agent は description、Skill は skill', () => {
    expect(toolOneLiner('Grep', { pattern: 'permission_choices', path: '/x' })).toBe(
      'permission_choices',
    )
    expect(toolOneLiner('Glob', { pattern: '**/*.rs' })).toBe('**/*.rs')
    expect(toolOneLiner('Agent', { description: 'diff レビュー', prompt: '長文…' })).toBe(
      'diff レビュー',
    )
    expect(toolOneLiner('Agent', { prompt: '1 行目\n2 行目' })).toBe('1 行目')
    expect(toolOneLiner('Skill', { skill: 'release' })).toBe('release')
  })
  it('未知 tool（mcp__* 等）は最初の意味ある string field へ fallback', () => {
    expect(toolOneLiner('mcp__vantage-point__show', { content: 'md 本文', kind: 'markdown' })).toBe(
      'md 本文',
    )
    expect(toolOneLiner('TaskUpdate', { taskId: '3', status: 'completed' })).toBe('3')
  })
  it('出せる情報が無ければ null = 従来どおり名前のみ', () => {
    expect(toolOneLiner('Bash', {})).toBe(null)
    expect(toolOneLiner('Edit', { old_string: 1 })).toBe(null)
    expect(toolOneLiner('mcp__x', { n: 42, b: true })).toBe(null)
    expect(toolOneLiner('Bash', undefined)).toBe(null)
    expect(toolOneLiner('Bash', null)).toBe(null)
    expect(toolOneLiner('Bash', '  \n')).toBe(null)
  })
  it('string input は先頭行に正規化', () => {
    expect(toolOneLiner('anything', '1 行目\n2 行目')).toBe('1 行目')
  })
})

describe('headLine — 先頭の意味ある 1 行 (doc 57 §6-3)', () => {
  it('空行を飛ばして最初の非空行を拾う', () => {
    expect(headLine('\n  \n設計を検討\n詳細')).toBe('設計を検討')
    expect(headLine('  ')).toBe(null)
  })
})

describe('classifyActivityRun — tool/thinking の連続塊 (doc 57 §4.1)', () => {
  const text = { kind: 'user' as const, text: 'x' }
  const think = (t = '思考') => ({ kind: 'thinking' as const, text: t })
  it('異名 tool + thinking の連鎖が 1 つの run になる（head/member）', () => {
    const items = [text, tool('Write'), think(), tool('Bash'), text] as never[]
    const head = classifyActivityRun(items, 1)
    expect(head.role).toBe('head')
    if (head.role === 'head') expect(head.run.length).toBe(3)
    expect(classifyActivityRun(items, 2).role).toBe('member')
    expect(classifyActivityRun(items, 3).role).toBe('member')
    expect(classifyActivityRun(items, 0).role).toBe('plain')
  })
  it('単発 tool / thinking のみの塊は root を作らない（plain = 従来描画）', () => {
    expect(classifyActivityRun([text, tool('Bash'), text] as never[], 1).role).toBe('plain')
    expect(classifyActivityRun([text, think(), think(), text] as never[], 1).role).toBe('plain')
  })
  it('prompt（HITL）は区切り = 塊に吸われない', () => {
    const prompt = { kind: 'prompt', requestId: 'r', questions: [], answered: false }
    const items = [tool('A'), prompt, tool('B')] as never[]
    expect(classifyActivityRun(items, 0).role).toBe('plain')
    expect(classifyActivityRun(items, 2).role).toBe('plain')
  })
})

describe('activityRunStatus — live root の集約 (doc 57 §4.2)', () => {
  it('未 done が居る間は running + 現在（未 done の最新）の 1 ライナー', () => {
    const run = [
      { kind: 'tool', id: 'a', name: 'Write', done: true, error: false, input: { file_path: '/x/y/a.rs' } },
      { kind: 'tool', id: 'b', name: 'Bash', done: false, error: false, input: { description: 'テスト実行' } },
    ] as never[]
    const st = activityRunStatus(run)
    expect(st.running).toBe(true)
    expect(st.liner).toBe('テスト実行')
    expect(st.doneTools).toBe(1)
    expect(st.totalTools).toBe(2)
  })
  it('全 tool done でも tailStreaming 中は running 維持（途中 ✓ の嘘なし）+ 末尾 thinking 冒頭', () => {
    const run = [
      { kind: 'tool', id: 'a', name: 'Bash', done: true, error: false },
      { kind: 'thinking', text: '次の一手を検討\n詳細' },
    ] as never[]
    const st = activityRunStatus(run, true)
    expect(st.running).toBe(true)
    expect(st.liner).toBe('次の一手を検討')
  })
  it('完了時は liner=null、agent 数と error を集約', () => {
    const run = [
      { kind: 'tool', id: 'a', name: 'Agent', done: true, error: false },
      { kind: 'tool', id: 'b', name: 'Bash', done: true, error: true },
    ] as never[]
    const st = activityRunStatus(run)
    expect(st.running).toBe(false)
    expect(st.liner).toBe(null)
    expect(st.agents).toBe(1)
    expect(st.anyError).toBe(true)
  })
  it('経過時間は時刻が揃った完了塊のみ（replay 混じり = null）', () => {
    const full = [
      { kind: 'tool', id: 'a', name: 'A', done: true, error: false, at: 1000, doneAt: 4000 },
      { kind: 'tool', id: 'b', name: 'B', done: true, error: false, at: 4000, doneAt: 9000 },
    ] as never[]
    expect(activityRunStatus(full).elapsedMs).toBe(8000)
    const partial = [
      { kind: 'tool', id: 'a', name: 'A', done: true, error: false }, // replay 由来 = 時刻なし
      { kind: 'tool', id: 'b', name: 'B', done: true, error: false, at: 4000, doneAt: 9000 },
    ] as never[]
    expect(activityRunStatus(partial).elapsedMs).toBe(null)
  })
})

describe('fmtElapsed — 完了 root の経過時間 (doc 57 §6-2)', () => {
  it('s / m / h の 3 段表示', () => {
    expect(fmtElapsed(45_000)).toBe('45s')
    expect(fmtElapsed(192_000)).toBe('3m12s')
    expect(fmtElapsed(3_720_000)).toBe('1h02m')
  })
})

describe('creo link — [[name]] を検索リンク化 (mako 2026-07-31)', () => {
  it('[[slug]] が creo の memory slug URL（/m/{slug}）になる（表示は記法そのまま）', () => {
    const html = mdToHtml('関連: [[feedback_observability_first]] を参照')
    expect(html).toContain('href="https://app.creo-memories.in/m/feedback_observability_first"')
    expect(html).toContain('[[feedback_observability_first]]')
    expect(html).toContain('conversation-creo-link')
  })
  it('name は URL encode され、表示は HTML escape される', () => {
    expect(creoLinkHtml('記憶 名')).toContain(`/m/${encodeURIComponent('記憶 名')}`)
    expect(creoLinkHtml('a<b>&"c')).toContain('[[a&lt;b&gt;&amp;&quot;c]]')
  })
  it('code span / fence の中は誤爆しない（tokenizer 拡張の存在理由）', () => {
    expect(mdToHtml('`[[x]]`')).not.toContain('conversation-creo-link')
    expect(mdToHtml('```\n[[x]]\n```')).not.toContain('conversation-creo-link')
  })
  it('不正形（空・ネスト・改行跨ぎ）はリンク化しない', () => {
    expect(mdToHtml('[[]]')).not.toContain('conversation-creo-link')
    expect(mdToHtml('[[a\nb]]')).not.toContain('conversation-creo-link')
    expect(mdToHtml('[[a]b]]')).not.toContain('conversation-creo-link')
  })
  it('拡張は chat 専用 instance に閉じる — グローバル marked（board-render 側）を汚染しない', () => {
    // marked.use()（singleton）に戻すと board の描画へ波及し、click 配線の無い board で
    // webview ごと遷移しうる（review 指摘 2026-07-31）。この赤で退行を検出する。
    expect(mdToHtml('[[x]]')).toContain('conversation-creo-link')
    expect(markedSingleton.parse('[[x]]') as string).not.toContain('conversation-creo-link')
  })
})

describe('foldInto — 受信時刻の刻印 (doc 57 §4.2)', () => {
  it('live の tool_call / update は at / doneAt を刻む', () => {
    const s = fold([
      { kind: 'tool_call', id: 't1', name: 'Bash', input: {} },
      { kind: 'tool_call_update', tool_use_id: 't1', content: 'ok', is_error: false },
    ] as ConversationEvent[])
    const t = s.items[0] as { at?: number; doneAt?: number }
    expect(typeof t.at).toBe('number')
    expect(typeof t.doneAt).toBe('number')
  })
  it('replay 中の畳み込みは刻まない（実時間を偽らない）', () => {
    const s = fold([
      { kind: 'replay_start' },
      { kind: 'tool_call', id: 't1', name: 'Bash', input: {} },
      { kind: 'tool_call_update', tool_use_id: 't1', content: 'ok', is_error: false },
      { kind: 'thought_chunk', text: '考え' },
    ] as ConversationEvent[])
    const t = s.items.find((i) => i.kind === 'tool') as { at?: number; doneAt?: number }
    expect(t.at).toBe(undefined)
    expect(t.doneAt).toBe(undefined)
    const th = s.items.find((i) => i.kind === 'thinking') as { at?: number }
    expect(th.at).toBe(undefined)
  })
})

describe('raw HTML は文字として描く — 閉じ忘れ <h1> が message 末尾まで巨大化する件 (mako 2026-09-03)', () => {
  it('行頭の <h1>（block HTML）はタグでなく文字になる', () => {
    const html = mdToHtml('<h1>本家....となってる"')
    expect(html).not.toContain('<h1>')
    expect(html).toContain('&lt;h1&gt;本家....となってる&quot;')
  })
  it('文中の <h1>（inline HTML）も文字になり、後続が見出しに巻き込まれない', () => {
    const html = mdToHtml('詳細OK それ以外は、<h1>本家\n本家...')
    expect(html).not.toContain('<h1>')
    expect(html).toContain('&lt;h1&gt;本家')
  })
  it('script を持ち込む HTML（img onerror）は要素にならない — webview は IPC を持つ', () => {
    const html = mdToHtml('<img src=x onerror="alert(1)">')
    expect(html).not.toContain('<img')
    expect(html).toContain('&lt;img')
  })
  it('markdown の見出し・強調・code は今までどおり効く（escape するのは raw HTML だけ）', () => {
    expect(mdToHtml('# 見出し')).toContain('<h1')
    expect(mdToHtml('**太字**')).toContain('<strong>')
    expect(mdToHtml('`<h1>`')).toContain('&lt;h1&gt;')
  })
  it('inline の <code> が開いた後の raw HTML も素通りしない（marked の inRawBlock 経路、review 指摘）', () => {
    // marked は未閉鎖の inline <pre>/<code>/<kbd>/<script> で inRawBlock を立て、以降の text token を
    // escaped 扱いで生のまま吐く。属性前に空白が無い <img/src=…> は tag 正規表現に当たらず text 側を通る
    const html = mdToHtml('a <code> b <img/src=x onerror=alert(1)> c')
    expect(html).not.toContain('<img')
    expect(html).toContain('&lt;img/src=x onerror=alert(1)&gt;')
    // state は段落を跨いで message 末尾まで残る
    const html2 = mdToHtml('a <code> b\n\n新しい段落 <svg/onload=alert(1)>')
    expect(html2).not.toContain('<svg')
  })
  it('block token は <p> で包み、改行は <br>、末尾の改行は落とす（出力形を固定）', () => {
    expect(mdToHtml('<div>a\nb</div>\n\n\n')).toBe('<p>&lt;div&gt;a<br>b&lt;/div&gt;</p>\n')
  })
  it('inline token は <p> を足さない（段落は marked が付ける）', () => {
    expect(mdToHtml('x<b>y</b>z')).toBe('<p>x&lt;b&gt;y&lt;/b&gt;z</p>\n')
  })
  it('hook は chat 専用 instance に閉じる — グローバル marked（board-render 側）は raw HTML を通したまま', () => {
    expect(markedSingleton.parse('<h1>x') as string).toContain('<h1>')
  })
})

describe('submit acknowledgement', () => {
  it('retains rejected text and images, clears waiting, and ignores stale results', async () => {
    const { beginSubmission } = await import('./chat-model')
    const s = emptyChatState()
    const images = [{ media_type: 'image/png', data: 'aGVsbG8=' }]
    expect(beginSubmission(s, 'req-1', 'hello', images)).toBe(true)
    expect(beginSubmission(s, 'req-2', 'duplicate', [])).toBe(false)
    foldInto(s, { kind: 'submit_result', request_id: 'other', error: null })
    expect(s.submission?.id).toBe('req-1')
    foldInto(s, { kind: 'submit_result', request_id: 'req-1', error: 'engine missing' })
    expect(s.submission).toMatchObject({ text: 'hello', images, error: 'engine missing', status: 'failed' })
    expect(s.streaming).toBe(false)
    expect(isTurnClosingEvent('submit_result')).toBe(false)
    expect(s.items).toEqual([])
  })
  it('adds an accepted message once and never mixes session state', async () => {
    const { beginSubmission } = await import('./chat-model')
    const a = emptyChatState(), b = emptyChatState()
    beginSubmission(a, 'a1', 'first', [])
    beginSubmission(b, 'b1', 'second', [])
    foldInto(b, { kind: 'submit_result', request_id: 'a1', error: 'failed' })
    expect(b.submission?.status).toBe('sending')
    foldInto(a, { kind: 'submit_result', request_id: 'a1', error: null })
    foldInto(a, { kind: 'submit_result', request_id: 'a1', error: null })
    expect(a.items).toEqual([{ kind: 'user', text: 'first', clientId: 'a1' }])
    expect(a.submission).toBe(null)
  })
})

it('keeps user before engine events and does not reopen a turn on a late acknowledgement', async () => {
  const { beginSubmission } = await import('./chat-model')
  const s = emptyChatState()
  beginSubmission(s, 'ordered', 'hello', [])
  foldInto(s, { kind: 'message_chunk', text: 'reply' })
  foldInto(s, { kind: 'turn_completed', session_id: 'sid' })
  foldInto(s, { kind: 'submit_result', request_id: 'ordered', error: null })
  expect(s.items.map(i => i.kind)).toEqual(['user', 'assistant'])
  expect(s.streaming).toBe(false)
})

it('sends once in a WebView without crypto.randomUUID', async () => {
  const { sendSubmission } = await import('./chatview')
  const savedWindow = Object.getOwnPropertyDescriptor(globalThis, 'window')
  const savedCrypto = Object.getOwnPropertyDescriptor(globalThis, 'crypto')
  const sent: string[] = []
  Object.defineProperty(globalThis, 'window', { configurable: true, value: { ipc: { postMessage: (m: string) => sent.push(m) } } })
  Object.defineProperty(globalThis, 'crypto', { configurable: true, value: {} })
  try {
    sendSubmission('webview-test/lead', 2, 'hello', [])
    sendSubmission('webview-test/lead', 2, 'duplicate click', [])
    expect(sent).toHaveLength(1)
    expect(JSON.parse(sent[0]!)).toMatchObject({ t: 'conversation:submit', lane: 'webview-test/lead', session: 2, prompt: 'hello' })
    expect(JSON.parse(sent[0]!).request_id).toBeTruthy()
  } finally {
    if (savedWindow) Object.defineProperty(globalThis, 'window', savedWindow)
    else Reflect.deleteProperty(globalThis, 'window')
    if (savedCrypto) Object.defineProperty(globalThis, 'crypto', savedCrypto)
    else Reflect.deleteProperty(globalThis, 'crypto')
  }
})

describe('停止した turn の表示（2026-09-23）', () => {
  it('停止を押した turn は turn_completed で閉じ、エラーでなく「停止しました」を 1 行出す', () => {
    const s = emptyChatState()
    foldInto(s, { kind: 'message_chunk', text: '作業中' })
    s.interruptRequested = true
    foldInto(s, { kind: 'turn_completed', session_id: 'sid' })
    expect(s.streaming).toBe(false)
    expect(s.interruptRequested).toBe(false)
    const texts = s.items.map((i) => ('text' in i ? i.text : ''))
    expect(texts.some((t) => t.includes('停止しました'))).toBe(true)
    expect(texts.some((t) => t.includes('engine error'))).toBe(false)
  })
  it('停止していない turn の終わりには何も足さない', () => {
    const s = emptyChatState()
    foldInto(s, { kind: 'message_chunk', text: '完了' })
    foldInto(s, { kind: 'turn_completed', session_id: 'sid' })
    expect(s.items.map((i) => ('text' in i ? i.text : '')).some((t) => t.includes('停止しました'))).toBe(false)
  })
  // 2026-11-24: 停止を押しても engine が居なかった（repo が engine_exited を流して「応答中」を下ろす）時。
  // 停止の印を残すと、次の turn の終わりに「停止しました」が誤って出る。
  const stopped = (s: ReturnType<typeof emptyChatState>) =>
    s.items.map((i) => ('text' in i ? i.text : '')).filter((t) => t.includes('停止しました')).length
  it('停止を押した turn が engine_exited で閉じても「停止しました」を 1 行出し、次の turn に持ち越さない', () => {
    const s = emptyChatState()
    foldInto(s, { kind: 'message_chunk', text: '考え中' })
    s.interruptRequested = true
    foldInto(s, { kind: 'engine_exited', message: 'engine 未起動' })
    expect(s.streaming).toBe(false)
    expect(s.interruptRequested).toBe(false)
    expect(stopped(s)).toBe(1)
    foldInto(s, { kind: 'message_chunk', text: '次の答え' })
    foldInto(s, { kind: 'turn_completed', session_id: 'sid' })
    expect(stopped(s)).toBe(1)
  })
  it('中断に答えない engine を host が止めた時（turn_completed → engine_exited）も「停止しました」は 1 行', () => {
    const s = emptyChatState()
    foldInto(s, { kind: 'message_chunk', text: '考え中' })
    s.interruptRequested = true
    foldInto(s, { kind: 'turn_completed', session_id: 'sid' })
    foldInto(s, { kind: 'engine_exited', message: '中断（session/cancel）に 3s 答えがありませんでした' })
    expect(s.streaming).toBe(false)
    expect(stopped(s)).toBe(1)
  })
  it('停止が届かなかった時（vp-app が理由つきの error を出す）は応答中と印を下ろし、「停止しました」は出さない', () => {
    const s = emptyChatState()
    foldInto(s, { kind: 'message_chunk', text: '考え中' })
    s.interruptRequested = true
    foldInto(s, { kind: 'error', message: '停止を engine に届けられませんでした（この lane の会話を購読していません）' })
    expect(s.streaming).toBe(false)
    expect(s.interruptRequested).toBe(false)
    expect(stopped(s)).toBe(0)
    expect(s.items.some((i) => 'text' in i && i.text.includes('届けられませんでした'))).toBe(true)
    foldInto(s, { kind: 'message_chunk', text: '次の答え' })
    foldInto(s, { kind: 'turn_completed', session_id: 'sid' })
    expect(stopped(s)).toBe(0)
  })
  it('停止を押していない engine_exited（休眠）には何も足さない', () => {
    const s = emptyChatState()
    foldInto(s, { kind: 'message_chunk', text: '完了' })
    foldInto(s, { kind: 'engine_exited', message: 'idle' })
    expect(stopped(s)).toBe(0)
  })
})

describe('runningSubagents — 進行中の subagent を会話の流れから独立して並べる', () => {
  const agent = (id: string, description = id): ConversationEvent => ({
    kind: 'tool_call',
    id,
    name: 'Agent',
    input: { description, subagent_type: 'general-purpose' },
  })
  const task = (id: string, status: string, extra: Record<string, unknown> = {}): ConversationEvent =>
    ({ kind: 'subagent_task', parent_tool_use_id: id, task_id: `t-${id}`, status, ...extra }) as ConversationEvent

  it('走っている Agent だけを出し、終わったものは消える', () => {
    const s = fold([
      agent('a', 'A を調べる'),
      task('a', 'running', { description: 'Reading a', tool_uses: 2 }),
      agent('b', 'B を調べる'),
      task('b', 'running'),
      { kind: 'tool_call_update', tool_use_id: 'b', content: 'done', is_error: false },
      task('b', 'completed'),
    ])
    const r = runningSubagents(s.items, true)
    expect(r.map((x) => x.id)).toEqual(['a'])
    expect(r[0].title).toBe('A を調べる')
    expect(r[0].task?.description).toBe('Reading a')
  })

  it('background の Agent は tool が返った後も task が running なら残る', () => {
    const s = fold([
      agent('a'),
      task('a', 'running', { backgrounded: true }),
      { kind: 'tool_call_update', tool_use_id: 'a', content: 'started in background', is_error: false },
    ])
    expect(runningSubagents(s.items, false).map((x) => x.id)).toEqual(['a'])
    // task が完了したら消える
    foldInto(s, task('a', 'completed'))
    expect(runningSubagents(s.items, false)).toEqual([])
  })

  it('task 情報が無い（古い CLI）Agent も、tool が終わるまでは出す', () => {
    const s = fold([agent('a', '古い CLI')])
    expect(runningSubagents(s.items, true).map((x) => x.title)).toEqual(['古い CLI'])
  })

  it('turn が終わっている（streaming でない）なら foreground の取り残しは出さない', () => {
    // engine が途中で死ぬと tool_call_update が来ず done=false のまま残る — 永遠に回るのを防ぐ
    const s = fold([agent('a'), task('a', 'running')])
    expect(runningSubagents(s.items, false)).toEqual([])
  })

  it('Agent 以外の tool は出さない', () => {
    const s = fold([{ kind: 'tool_call', id: 'x', name: 'Bash', input: { command: 'ls' } }])
    expect(runningSubagents(s.items, true)).toEqual([])
  })
})

describe('終了を告げずに消えた subagent — engine の死と replay の区切りで閉じる', () => {
  // testdata/turn_subagent.jsonl の形（id / task_id / description は実測値）を background にしたもの
  const AGENT_ID = 'toolu_01Jsj2pNjsT48vbozSnvjpsC'
  const agentCall: ConversationEvent = {
    kind: 'tool_call',
    id: AGENT_ID,
    name: 'Agent',
    input: { description: 'Summarize /etc/hosts in one line', subagent_type: 'general-purpose' },
  }
  const started = {
    kind: 'subagent_task',
    parent_tool_use_id: AGENT_ID,
    task_id: 'a52d8d217661d822c',
    status: 'running',
    description: 'Summarize /etc/hosts in one line',
    subagent_type: 'general-purpose',
    backgrounded: true,
  } as ConversationEvent
  const launched: ConversationEvent = {
    kind: 'tool_call_update',
    tool_use_id: AGENT_ID,
    content: 'Async agent launched successfully.',
    is_error: false,
  }

  it('★ background の subagent は engine_exited で閉じる（task_notification が来なくても）', () => {
    const s = fold([agentCall, started, launched, { kind: 'turn_completed', session_id: 'sid' }])
    expect(runningSubagents(s.items, s.streaming).map((x) => x.id)).toEqual([AGENT_ID])
    foldInto(s, { kind: 'engine_exited', message: '休眠' })
    expect(runningSubagents(s.items, s.streaming)).toEqual([])
    // claude の語彙に無い status を発明しない — 最後に分かった status はそのまま
    const t = s.items.find((i) => i.kind === 'tool')
    expect(t?.kind === 'tool' && t.task?.status).toBe('running')
    expect(t?.kind === 'tool' && t.interrupted).toBe(true)
  })

  it('★ session_init は turn ごとに来るので、turn をまたぐ background subagent を閉じない', () => {
    // 実測（claude 2.1.296）: 同じプロセスでも user message 1 通ごとに system/init が出る
    const s = fold([agentCall, started, launched, { kind: 'turn_completed', session_id: 'sid' }])
    foldInto(s, { kind: 'session_init', session_id: 'sid', model: 'claude-haiku-5-5' })
    foldInto(s, { kind: 'message_chunk', text: '次の turn' })
    expect(runningSubagents(s.items, s.streaming).map((x) => x.id)).toEqual([AGENT_ID])
  })

  it('★ engine が死んだ後の新しい turn で、結果の来ない foreground Agent が蘇らない', () => {
    // foreground は streaming で隠しているだけなので、次の turn が streaming を立てると回り出していた
    const s = fold([agentCall, { ...started, backgrounded: false } as ConversationEvent])
    foldInto(s, { kind: 'engine_exited', message: '休眠' })
    foldInto(s, { kind: 'session_init', session_id: 'sid', model: 'claude-haiku-5-5' })
    foldInto(s, { kind: 'message_chunk', text: '再開後の turn' })
    expect(s.streaming).toBe(true)
    expect(runningSubagents(s.items, s.streaming)).toEqual([])
  })

  it('★ replay: 結果の無い Agent の後に次の user 発話があれば、そこで閉じる', () => {
    // replay は subagent_task を運ばない（transcript.rs は system 行を捨てる）ので、task の無い
    // Agent 行として再構築される。生成中の turn（in_flight）に着地すると streaming が立つ。
    const s = fold([
      { kind: 'replay_start' },
      { kind: 'user_message', text: 'review して' },
      agentCall,
      { kind: 'user_message', text: 'まだ？' },
      { kind: 'message_chunk', text: '生成中' },
      { kind: 'replay_end', in_flight: true },
    ])
    expect(s.streaming).toBe(true)
    expect(runningSubagents(s.items, s.streaming)).toEqual([])
    const t = s.items.find((i) => i.kind === 'tool')
    expect(t?.kind === 'tool' && t.interrupted).toBe(true)
  })

  it('replay: 区切りが来ていない末尾の Agent は生きている turn の一部なので出す', () => {
    // reconnect がちょうど foreground subagent の実行中に着地した場合
    const s = fold([
      { kind: 'replay_start' },
      { kind: 'user_message', text: 'review して' },
      agentCall,
      { kind: 'replay_end', in_flight: true },
    ])
    expect(runningSubagents(s.items, s.streaming).map((x) => x.id)).toEqual([AGENT_ID])
  })

  it('閉じた後に task の行が来たら生きている証拠なので開き直す', () => {
    const s = fold([agentCall, started, launched, { kind: 'engine_exited', message: '休眠' }])
    foldInto(s, { ...started, tool_uses: 3 } as ConversationEvent)
    expect(runningSubagents(s.items, s.streaming).map((x) => x.id)).toEqual([AGENT_ID])
  })
})

describe('Dock に残り続ける subagent — 停止・エラー・tool の結果で閉じる（2026-11-29）', () => {
  // mako「Claude の chat でも SubagentDock に残る時があった」。background は streaming を見ないので、
  // 閉じる契機を見落とすと永遠に「進行中」になる
  const AGENT_ID = 'toolu_bg'
  const agentCall: ConversationEvent = {
    kind: 'tool_call',
    id: AGENT_ID,
    name: 'Agent',
    input: { description: '調べる', subagent_type: 'general-purpose' },
  }
  const task = (status: string, extra: Record<string, unknown> = {}): ConversationEvent =>
    ({ kind: 'subagent_task', parent_tool_use_id: AGENT_ID, task_id: 't1', status, ...extra }) as ConversationEvent
  const update = (is_error = false, content = 'Async agent launched successfully.'): ConversationEvent => ({
    kind: 'tool_call_update',
    tool_use_id: AGENT_ID,
    content,
    is_error,
  })
  const toolOf = (s: ReturnType<typeof emptyChatState>) => {
    const t = s.items.find((i) => i.kind === 'tool')
    if (t?.kind !== 'tool') throw new Error('tool item が無い')
    return t
  }

  it('★ 停止した turn の終わりで background の subagent を閉じる', () => {
    const s = fold([agentCall, task('running', { backgrounded: true }), update()])
    s.interruptRequested = true
    foldInto(s, { kind: 'turn_completed', session_id: 'sid' })
    expect(runningSubagents(s.items, s.streaming)).toEqual([])
    expect(toolOf(s).interrupted).toBe(true)
  })

  it('停止していない turn の終わりでは background の subagent を閉じない（turn をまたいで走る）', () => {
    const s = fold([agentCall, task('running', { backgrounded: true }), update()])
    foldInto(s, { kind: 'turn_completed', session_id: 'sid' })
    expect(runningSubagents(s.items, s.streaming).map((x) => x.id)).toEqual([AGENT_ID])
  })

  it('★ engine error で background の subagent を閉じる', () => {
    const s = fold([agentCall, task('running', { backgrounded: true }), update()])
    foldInto(s, { kind: 'error', message: 'boom' })
    expect(runningSubagents(s.items, s.streaming)).toEqual([])
  })

  it('閉じた後に task の行が来たら（子は生きていた）Dock に戻る', () => {
    const s = fold([agentCall, task('running', { backgrounded: true }), update()])
    s.interruptRequested = true
    foldInto(s, { kind: 'turn_completed', session_id: 'sid' })
    foldInto(s, task('running', { backgrounded: true, tool_uses: 4 }))
    expect(runningSubagents(s.items, s.streaming).map((x) => x.id)).toEqual([AGENT_ID])
  })

  it('★ tool 自体が失敗したら、background でも task を failed にして Dock から外す', () => {
    const s = fold([agentCall, task('running', { backgrounded: true }), update(true, 'Error: launch failed')])
    expect(toolOf(s).task?.status).toBe('failed')
    expect(runningSubagents(s.items, false)).toEqual([])
  })

  it('★ foreground の Agent が返ったら、task_notification が来なくても task を completed に収束させる', () => {
    const s = fold([agentCall, task('running', { backgrounded: false }), update(false, '結果')])
    expect(toolOf(s).task?.status).toBe('completed')
    expect(runningSubagents(s.items, true)).toEqual([])
    // 後から task_notification が来ても同じ所に落ち着く
    foldInto(s, task('completed', { summary: '要約' }))
    expect(toolOf(s).task?.status).toBe('completed')
    expect(toolOf(s).task?.summary).toBe('要約')
  })

  it('★ foreground の Agent が失敗で返ったら failed', () => {
    const s = fold([agentCall, task('running'), update(true, 'Error')])
    expect(toolOf(s).task?.status).toBe('failed')
  })

  it('background の Agent は tool が返っても running のまま（task の完了まで Dock に残す）', () => {
    const s = fold([agentCall, task('running', { backgrounded: true }), update()])
    expect(toolOf(s).task?.status).toBe('running')
    expect(runningSubagents(s.items, false).map((x) => x.id)).toEqual([AGENT_ID])
  })

  it('既に終わっている task の status は tool の結果で書き換えない', () => {
    const s = fold([agentCall, task('running'), task('completed', { summary: '済' }), update(true, 'Error')])
    expect(toolOf(s).task?.status).toBe('completed')
  })
})

describe('agy の invoke_subagent — Claude の Agent と同じ Subagent 表示に載せる', () => {
  // agent-chat-acp の translate は title を優先するので、name は 'Run invoke_subagent'（title が無ければ 'invoke_subagent'）
  const invoke = (id: string, name = 'Run invoke_subagent'): ConversationEvent => ({
    kind: 'tool_call',
    id,
    name,
    input: { Prompt: '調べて\n詳しく', Role: 'TeamB Purple Haze Researcher', TypeName: 'purple-haze' },
  })
  const task = (id: string, status: string, extra: Record<string, unknown> = {}): ConversationEvent =>
    ({ kind: 'subagent_task', parent_tool_use_id: id, task_id: id, status, ...extra }) as ConversationEvent

  it('tool が即座に返っても、task が running の間は Dock に Role を名前にして残る', () => {
    const s = fold([
      invoke('s1'),
      task('s1', 'running', { backgrounded: true, description: 'TeamB Purple Haze Researcher', subagent_type: 'purple-haze' }),
      { kind: 'tool_call_update', tool_use_id: 's1', content: 'Created the following subagent: {}', is_error: false },
    ])
    const r = runningSubagents(s.items, false)
    expect(r.map((x) => x.title)).toEqual(['TeamB Purple Haze Researcher'])
    foldInto(s, task('s1', 'completed', { summary: '報告' }))
    expect(runningSubagents(s.items, false)).toEqual([])
  })

  it('Role が無ければ task の説明 → TypeName → tool 名の順で名前を拾う', () => {
    const s = fold([
      { kind: 'tool_call', id: 'a', name: 'invoke_subagent', input: { TypeName: 'purple-haze' } },
      task('a', 'running', { backgrounded: true, description: '子の説明' }),
      { kind: 'tool_call', id: 'b', name: 'invoke_subagent', input: { TypeName: 'purple-haze' } },
      task('b', 'running', { backgrounded: true }),
      { kind: 'tool_call', id: 'c', name: 'invoke_subagent', input: {} },
      task('c', 'running', { backgrounded: true }),
    ])
    expect(runningSubagents(s.items, false).map((x) => x.title)).toEqual([
      '子の説明',
      'purple-haze',
      'invoke_subagent',
    ])
  })

  it('途中で attach した（起動の task を見ていない）時も、進捗の task で Dock に出る', () => {
    // History は subagent の event を控えないので、attach の再生は tool 行（返り済み）だけ。
    // agent-chat-acp は進捗の task にも backgrounded / description / subagent_type を毎回載せる
    const s = fold([
      invoke('s1'),
      { kind: 'tool_call_update', tool_use_id: 's1', content: 'Created the following subagent: {}', is_error: false },
      task('s1', 'running', {
        backgrounded: true,
        description: 'TeamB Purple Haze Researcher',
        subagent_type: 'purple-haze',
        tool_uses: 3,
      }),
    ])
    const r = runningSubagents(s.items, false)
    expect(r.map((x) => x.title)).toEqual(['TeamB Purple Haze Researcher'])
    expect(r[0].task?.toolUses).toBe(3)
  })

  it('task 情報が来る前でも、invoke_subagent は tool が返るまで Dock に出す', () => {
    const s = fold([invoke('s1', 'invoke_subagent')])
    expect(runningSubagents(s.items, true).map((x) => x.id)).toEqual(['s1'])
  })

  it('tool ピルの 1 ライナーは Role → TypeName → Prompt の先頭行', () => {
    for (const name of ['invoke_subagent', 'Run invoke_subagent']) {
      expect(toolOneLiner(name, { Prompt: 'p', Role: 'Researcher', TypeName: 't' })).toBe('Researcher')
      expect(toolOneLiner(name, { Prompt: 'p', TypeName: 'purple-haze' })).toBe('purple-haze')
      expect(toolOneLiner(name, { Prompt: '\n調べて\n詳しく' })).toBe('調べて')
    }
  })

  it('activityRunStatus の agents に invoke_subagent も数える', () => {
    const run = [
      { kind: 'tool', id: 'a', name: 'Agent', done: true, error: false, input: {} },
      { kind: 'tool', id: 'b', name: 'Run invoke_subagent', done: true, error: false, input: {} },
      { kind: 'tool', id: 'c', name: 'invoke_subagent', done: true, error: false, input: {} },
      { kind: 'tool', id: 'd', name: 'Bash', done: true, error: false, input: {} },
    ] as never[]
    expect(activityRunStatus(run).agents).toBe(3)
  })
})
