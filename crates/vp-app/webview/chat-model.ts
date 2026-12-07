import type { ConversationEvent, PlanEntry, QuestionSpec, SubagentRole } from './console'
import type { toWirePayload } from './paste-image'
import { foldCodexInteractions, type CodexInteractionState } from './codex-interaction-model'
import type { CodexQuestion, CodexQueueView } from '@chronista-club/agent-chat/protocol'
import type { StoreSetter } from 'solid-js'

export type ChatItem =
  | { kind: 'user'; text: string; submissionId?: string; clientId?: string; images?: Submission['images'] }
  | { kind: 'assistant'; text: string; sealed?: boolean; codexItemId?: string; codexQuestions?: CodexQuestion[] }
  | { kind: 'thinking'; text: string; at?: number }
  | {
      kind: 'tool'
      id: string
      name: string
      done: boolean
      error: boolean
      input?: unknown
      result?: string
      subagent?: SubagentEntry[]
      task?: SubagentTaskView
      interrupted?: boolean
      at?: number
      doneAt?: number
    }
  | {
      kind: 'prompt'
      requestId: string
      questions: QuestionSpec[]
      answered: boolean
      answers?: Record<string, string>
      permission?: { toolName: string; input: unknown }
      decision?: 'allow' | 'deny'
      expired?: boolean
    }

export type SubagentEntry = { role: SubagentRole; text: string }

export type SubagentTaskView = {
  taskId: string
  status: string
  description?: string
  subagentType?: string
  backgrounded?: boolean
  lastToolName?: string
  totalTokens?: number
  toolUses?: number
  durationMs?: number
  summary?: string
}

function formatTokens(n: number): string {
  return n >= 1000 ? `${(n / 1000).toFixed(1)}k` : String(n)
}

function formatDuration(ms: number): string {
  const sec = ms / 1000
  if (sec < 60) return `${sec.toFixed(1)}s`
  const total = Math.round(sec)
  return `${Math.floor(total / 60)}m ${total % 60}s`
}

export type RunningSubagent = { id: string; title: string; task?: SubagentTaskView }

/** subagent を回す tool 名。claude は `Agent`（旧 `Task`）、agy は title 優先で `Run invoke_subagent` として来る。 */
export const AGENT_TOOL_NAMES: ReadonlySet<string> = new Set([
  'Agent',
  'Task',
  'invoke_subagent',
  'Run invoke_subagent',
])

function inputText(input: unknown, key: string): string | null {
  if (input === null || typeof input !== 'object') return null
  const v = (input as Record<string, unknown>)[key]
  return typeof v === 'string' && v.trim() ? v : null
}

function isOpenSubagent(it: ToolItem): boolean {
  return it.task ? it.task.status === 'running' : AGENT_TOOL_NAMES.has(it.name) && !it.done
}

/**
 * 開いたままの subagent を全部「中断」にする。親プロセスが死ぬと終了の行も tool_call_update も来ないので、
 * 区切り（engine_exited / replay の user_message / 停止した turn_completed / error）を見た側で閉じる。
 */
function closeOpenSubagents(s: ChatState): void {
  for (const it of s.items) {
    if (it.kind === 'tool' && !it.interrupted && isOpenSubagent(it)) it.interrupted = true
  }
}

/**
 * 今走っている subagent を会話順に並べる。streaming でない foreground と `interrupted` は出さない
 * （engine が途中で死ぬと終了の行が来ず spinner が回り続ける）。
 */
export function runningSubagents(items: ChatItem[], streaming: boolean): RunningSubagent[] {
  const out: RunningSubagent[] = []
  for (const it of items) {
    if (it.kind !== 'tool' || it.interrupted) continue
    const bg = it.task?.backgrounded === true
    const running = it.task
      ? it.task.status === 'running' && (bg || (!it.done && streaming))
      : AGENT_TOOL_NAMES.has(it.name) && !it.done && streaming
    if (!running) continue
    const title =
      inputText(it.input, 'description') ??
      inputText(it.input, 'Role') ??
      (it.task?.description || null) ??
      inputText(it.input, 'TypeName') ??
      it.name
    out.push({ id: it.id, title, task: it.task })
  }
  return out
}

export function subagentTaskLine(t: SubagentTaskView): string {
  const parts: string[] = []
  if (t.subagentType) parts.push(t.subagentType)
  if (t.description) parts.push(t.description)
  if (t.lastToolName) parts.push(t.lastToolName)
  if (t.toolUses !== undefined) parts.push(`${t.toolUses} tool${t.toolUses === 1 ? '' : 's'}`)
  if (t.totalTokens !== undefined) parts.push(`${formatTokens(t.totalTokens)} tok`)
  if (t.durationMs !== undefined) parts.push(formatDuration(t.durationMs))
  if (t.backgrounded) parts.push('background')
  return parts.join(' · ')
}

export type ToolItem = Extract<ChatItem, { kind: 'tool' }>

export type ToolRunRole =
  | { role: 'single' }
  | { role: 'head'; run: ToolItem[] }
  | { role: 'member' }

export function classifyToolRun(items: ChatItem[], idx: number): ToolRunRole {
  const it = items[idx]
  if (!it || it.kind !== 'tool') return { role: 'single' }
  const name = it.name
  let start = idx
  while (start - 1 >= 0) {
    const p = items[start - 1]
    if (p.kind !== 'tool' || p.name !== name) break
    start--
  }
  let end = idx
  while (end + 1 < items.length) {
    const n = items[end + 1]
    if (n.kind !== 'tool' || n.name !== name) break
    end++
  }
  if (end - start + 1 < 2) return { role: 'single' }
  if (idx === start) return { role: 'head', run: items.slice(start, end + 1) as ToolItem[] }
  return { role: 'member' }
}

export function toolGroupStatus(tools: ToolItem[]): { running: boolean; label: string } {
  const doneCount = tools.filter((t) => t.done).length
  if (doneCount < tools.length) return { running: true, label: `${doneCount}/${tools.length}` }
  return { running: false, label: tools.some((t) => t.error) ? 'error' : '✓' }
}

export type ChatState = {
  codexQueue?: CodexQueueView
  codexQueueEdits?: Record<string, string>
  codexInput?: { id: string; text: string; images?: Submission['images']; status: 'sending' | 'failed'; error: string | null } | null
  codexInteractions?: CodexInteractionState
  header: { model?: string; sessionId?: string } | null
  items: ChatItem[]
  plan: PlanEntry[]
  streaming: boolean
  cost: number | null
  contextTokens: number | null
  contextWindow: number | null
  permissionMode?: string
  /** この session で打てる slash command。⚠️ skill / plugin / MCP で session ごとに増減するので per-session で持つ。`/` 無しの素の名前で来る。 */
  slashCommands: string[]
  /** slash command の説明。⚠️ 候補の源ではない（説明の無い候補が普通に混ざる）。 */
  commandDocs: Record<string, string>
  pending: string | null
  submission: Submission | null
  lastEvent: string | null
  lastEventAt: number | null
  replaying: boolean
  noticeReplayActive: boolean
  replayNotices: string[]
  liveNotices: string[]
  historyTruncated?: boolean
  historyThreadId?: string
  unconfirmedCodexInputs?: Pick<Submission, 'id' | 'text' | 'images'>[]
  codexInputCapacityError?: string | null
  interruptRequested?: boolean
  codexConfig?: Extract<ConversationEvent, { kind: 'codex_config' }>['config']
  codexSettingsRequest?: string | null
  codexSettingsError?: string | null
  nowLine: string | null
}

export type Submission = {
  id: string
  text: string
  images: ReturnType<typeof toWirePayload>
  status: 'sending' | 'failed'
  error: string | null
}
export type LaneChat = {
  state: ChatState
  set: StoreSetter<ChatState>
}

/**
 * 答え先の無くなった未回答 prompt を打ち切りとして閉じる（合図は permission_cancelled と engine_exited だけ）。
 * ⚠️ turn の終わりでは閉じない — claude host は承認待ちを stdout EOF まで保持し、turn をまたいで答えを待つ承認がありうる。
 */
function expireOpenPrompts(s: ChatState, requestId?: string): void {
  for (const item of s.items) {
    if (item.kind === 'prompt' && !item.answered && (requestId === undefined || item.requestId === requestId)) {
      item.answered = true
      item.expired = true
    }
  }
}

export function dismissNotice(s: ChatState, message: string): void {
  s.liveNotices = s.liveNotices.filter(notice => notice !== message)
}

export function foldInto(s: ChatState, ev: ConversationEvent): void {
  if (ev.kind === 'engine_exited' && s.codexQueue) {
    s.codexQueue.ready = false
    s.codexQueue.turn_id = null
  }
  if (foldCodexInteractions(s, ev)) return
  if (ev.kind === 'codex_queue') {
    if (ev.queue && !ev.request_id) s.codexQueue = ev.queue
    if (ev.request_id && s.codexInput?.id === ev.request_id) {
      if (ev.error) {
        s.codexInput.status = 'failed'
        s.codexInput.error = ev.error
      } else s.codexInput = null
    }
    return
  }
  if (ev.kind === 'codex_config') {
    if (ev.request_id && ev.request_id !== s.codexSettingsRequest) return
    if (ev.config && !ev.request_id) s.codexConfig = ev.config
    if (ev.request_id) {
      s.codexSettingsRequest = null
      s.codexSettingsError = ev.error
    }
    return
  }
  // Acknowledgements are scoped by request as well as lane/session. They are not
  // turn-closing engine events and must never flush type-ahead on rejection.
  if (ev.kind === 'submit_result') {
    const submission = s.submission
    if (!submission || submission.id !== ev.request_id || submission.status !== 'sending') return
    if (ev.error !== null) {
      submission.status = 'failed'
      submission.error = ev.error
      s.replaying = false
      s.items = s.items.filter((item) => item.kind !== 'user' || item.submissionId !== submission.id)
      s.unconfirmedCodexInputs = s.unconfirmedCodexInputs?.filter(input => input.id !== submission.id)
    } else {
      for (const item of s.items) {
        if (item.kind === 'user' && item.submissionId === submission.id) {
          delete item.submissionId
          delete item.images
        }
      }
      s.submission = null
    }
    return
  }
  s.lastEvent = ev.kind
  switch (ev.kind) {
    case 'codex_history': {
      const included = new Set(ev.user_message_ids)
      const local = new Map((s.unconfirmedCodexInputs ?? []).map(input => [input.id, input]))
      for (const item of s.items) {
        if (item.kind === 'user' && item.clientId && !local.has(item.clientId)) {
          local.set(item.clientId, { id: item.clientId, text: item.text, images: item.images ?? [] })
        }
      }
      // Missing identity is not evidence of either delivery or failure. Preserve
      // the input separately instead of presenting it as the latest user turn.
      s.unconfirmedCodexInputs = s.historyThreadId && s.historyThreadId !== ev.thread_id
        ? [] : [...local.values()].filter(input => !included.has(input.id))
      foldInto(s, { kind: 'replay_start' })
      for (const event of ev.events) {
        if (['user_message', 'message_chunk', 'codex_message', 'thought_chunk', 'tool_call', 'tool_call_update', 'turn_completed'].includes(event.kind)) {
          foldInto(s, event)
        }
      }
      foldInto(s, { kind: 'replay_end', in_flight: ev.in_flight })
      s.historyThreadId = ev.thread_id
      s.header = { ...s.header, sessionId: ev.thread_id }
      s.historyTruncated = ev.truncated
      s.lastEvent = ev.kind
      break
    }
    case 'notice':
      if (s.noticeReplayActive) {
        if (!s.liveNotices.includes(ev.message) && !s.replayNotices.includes(ev.message)) {
          s.replayNotices.push(ev.message)
        }
      } else {
        s.replayNotices = s.replayNotices.filter(message => message !== ev.message)
        if (!s.liveNotices.includes(ev.message)) s.liveNotices.push(ev.message)
      }
      break
    case 'replay_start':
      // transcript replay は一度クリアしてから畳み直す（backend は新規 attach と reconnect を区別できず、追記すると会話が二重化する）。
      // header / context ゲージは保持する — replay は turn_completed / session_init を運ばないので消すと空に戻る。
      s.items = []
      s.historyTruncated = false
      s.replayNotices = []
      s.noticeReplayActive = true
      s.plan = []
      s.streaming = false
      s.cost = null
      s.replaying = true
      break
    case 'replay_end':
      s.noticeReplayActive = false
      s.replaying = false
      // replay は turn_completed を運ばないので、生成中 turn が無ければここで streaming を下ろす（残すと type-ahead の flush が二度と発火しない）。
      s.streaming = ev.in_flight
      break
    case 'user_message':
      // replay 専用。replay は subagent_task も turn_completed も運ばないので、結果の無い Agent は次の人間の発話で閉じる。
      closeOpenSubagents(s)
      s.items.push({ kind: 'user', text: ev.text })
      break
    case 'session_init':
      s.header = { model: ev.model, sessionId: ev.session_id }
      // engine は respawn 時 bypassPermissions で立ち上がるので、session_init の値で permission mode を上書きする。
      s.permissionMode = ev.permission_mode
      // この session で打てる slash command。⚠️ CLI 側で「対話端末なしで動くもの」に
      // **絞り込み済み**なので、VP 側で除外リストを持たない（公式 agent-sdk/slash-commands）。
      if (ev.slash_commands) s.slashCommands = ev.slash_commands
      if (ev.command_docs) s.commandDocs = ev.command_docs
      break
    case 'codex_message': {
      s.streaming = true
      const item = s.items.find(i => i.kind === 'assistant' && i.codexItemId === ev.item_id)
      if (item?.kind === 'assistant') {
        item.text = ev.append ? item.text + ev.text : ev.text
        item.sealed = !ev.append
        if (!ev.append) item.codexQuestions = ev.questions
      } else {
        s.items.push({ kind: 'assistant', text: ev.text, codexItemId: ev.item_id,
          codexQuestions: ev.questions, sealed: !ev.append })
      }
      break
    }
    case 'message_chunk': {
      s.streaming = true
      const last = s.items[s.items.length - 1]
      if (last && last.kind === 'assistant' && !last.sealed) last.text += ev.text
      else s.items.push({ kind: 'assistant', text: ev.text })
      break
    }
    case 'thought_chunk': {
      s.streaming = true
      const last = s.items[s.items.length - 1]
      if (last && last.kind === 'thinking') last.text += ev.text
      else
        s.items.push({
          kind: 'thinking',
          text: ev.text,
          at: s.replaying ? undefined : Date.now(),
        })
      break
    }
    case 'tool_call':
      // tool 直行の turn があるので tool 実行でも streaming を立てる（chunk だけだと待機中と誤表示する）。
      s.streaming = true
      s.items.push({
        kind: 'tool',
        id: ev.id,
        name: ev.name,
        done: false,
        error: false,
        input: ev.input,
        at: s.replaying ? undefined : Date.now(),
      })
      break
    case 'tool_call_update': {
      const t = s.items.find((i) => i.kind === 'tool' && i.id === ev.tool_use_id) as
        | Extract<ChatItem, { kind: 'tool' }>
        | undefined
      if (t) {
        t.done = true
        t.error = ev.is_error ?? false
        t.result = ev.content
        // 終了の行が来ない・遅れても running で残さない: tool 失敗なら failed、foreground が返れば終了。background は tool が即返るので触らない。
        if (t.task?.status === 'running') {
          if (t.error) t.task = { ...t.task, status: 'failed' }
          else if (!t.task.backgrounded) t.task = { ...t.task, status: 'completed' }
        }
        if (!s.replaying) t.doneAt = Date.now()
      } else {
        // 結び先の無い update は配送順序のバグ（backend は replay 列に孤児を出さない）。黙って捨てず残す。
        console.warn('[chatview] 孤児 tool_call_update（結び先の tool_call が無い）', ev.tool_use_id)
      }
      break
    }
    case 'subagent_message': {
      const t = s.items.find((i) => i.kind === 'tool' && i.id === ev.parent_tool_use_id) as
        | Extract<ChatItem, { kind: 'tool' }>
        | undefined
      if (!t) {
        console.warn('[chatview] 親 tool の無い subagent_message', ev.parent_tool_use_id)
        break
      }
      const list = (t.subagent ??= [])
      const last = list[list.length - 1]
      const mergeable = ev.role !== 'tool_use' && ev.role !== 'tool_result'
      if (mergeable && last && last.role === ev.role) last.text += `\n${ev.text}`
      else list.push({ role: ev.role, text: ev.text })
      break
    }
    case 'subagent_task': {
      const t = s.items.find((i) => i.kind === 'tool' && i.id === ev.parent_tool_use_id) as
        | Extract<ChatItem, { kind: 'tool' }>
        | undefined
      if (!t) {
        console.warn('[chatview] 親 tool の無い subagent_task', ev.parent_tool_use_id)
        break
      }
      // 来た field だけ上書き（部分スナップショット）。undefined/null は「この行が運ばなかった」。
      const next: SubagentTaskView = { ...(t.task ?? {}), taskId: ev.task_id, status: ev.status }
      if (ev.description != null) next.description = ev.description
      if (ev.subagent_type != null) next.subagentType = ev.subagent_type
      if (ev.backgrounded != null) next.backgrounded = ev.backgrounded
      if (ev.last_tool_name != null) next.lastToolName = ev.last_tool_name
      if (ev.total_tokens != null) next.totalTokens = ev.total_tokens
      if (ev.tool_uses != null) next.toolUses = ev.tool_uses
      if (ev.duration_ms != null) next.durationMs = ev.duration_ms
      if (ev.summary != null) next.summary = ev.summary
      t.task = next
      delete t.interrupted
      break
    }
    case 'plan':
      s.plan = ev.entries
      break
    case 'now_line':
      s.nowLine = ev.text
      break
    case 'turn_completed':
      s.streaming = false
      s.cost = ev.cost_usd ?? s.cost
      s.contextTokens = ev.context_tokens ?? s.contextTokens
      s.contextWindow = ev.context_window ?? s.contextWindow
      s.nowLine = null
      sealLastAssistant(s)
      if (s.interruptRequested) {
        s.interruptRequested = false
        s.items.push({ kind: 'assistant', text: '_停止しました_' })
        sealLastAssistant(s)
        closeOpenSubagents(s)
      }
      break
    case 'error':
      closeOpenSubagents(s)
      s.interruptRequested = false
      s.streaming = false
      s.replaying = false // replay window 中に error が割り込んでも再同期ローダーを固着させない（streaming と同じ防御）
      sealLastAssistant(s)
      s.items.push({ kind: 'assistant', text: `\n\n⚠️ **engine error**: ${ev.message}` })
      break
    case 'engine_exited':
      s.streaming = false
      s.replaying = false
      s.noticeReplayActive = false
      expireOpenPrompts(s)
      sealLastAssistant(s)
      // 停止の印を次の turn へ持ち越さない（残すと次の turn の終わりに「停止しました」が誤って出る）。
      if (s.interruptRequested) {
        s.interruptRequested = false
        s.items.push({ kind: 'assistant', text: '_停止しました_' })
        sealLastAssistant(s)
      }
      // 親プロセスが死んだ = 中の subagent も死んだ。⚠️ session_init は turn ごとに来るので区切りに使えない（使うと turn をまたぐ background を毎回殺す）。
      closeOpenSubagents(s)
      break
    case 'question':
      s.streaming = false
      s.items.push({
        kind: 'prompt',
        requestId: ev.request_id,
        questions: ev.questions,
        answered: false,
      })
      break
    case 'permission_cancelled':
      expireOpenPrompts(s, ev.request_id)
      break
    case 'permission_request':
      s.streaming = false
      s.items.push({
        kind: 'prompt',
        requestId: ev.request_id,
        questions: [],
        answered: false,
        permission: { toolName: ev.tool_name, input: ev.input },
      })
      break
  }
}

function sealLastAssistant(s: ChatState): void {
  const last = s.items[s.items.length - 1]
  if (last && last.kind === 'assistant') last.sealed = true
}
export function beginSubmission(
  s: ChatState, id: string, text: string, images: Submission['images'], codex = false,
): boolean {
  if (s.submission) return false
  if (codex) {
    const inputs = s.unconfirmedCodexInputs ?? []
    const stringBytes = (value: string) => Math.max(value.length * 2, new TextEncoder().encode(value).length)
    const size = (input: Pick<Submission, 'text' | 'images'>) =>
      stringBytes(input.text) + input.images.reduce((sum, image) => sum + stringBytes(image.data) + stringBytes(image.media_type), 0)
    if (inputs.length >= 20 || inputs.reduce((sum, input) => sum + size(input), 0) + size({ text, images }) > 32 * 1024 * 1024) {
      s.codexInputCapacityError = '未確認入力の保管上限（20件 / 32 MiB）に達しました。履歴を確認し、確認済みの入力を保管から外してください。入力は送信せず入力欄に残しています。'
      return false
    }
    s.unconfirmedCodexInputs = [...inputs, { id, text, images }]
    s.codexInputCapacityError = null
  }
  s.submission = { id, text, images, status: 'sending', error: null }
  s.items.push({ kind: 'user', text, submissionId: id, clientId: id,
    ...(images.length ? { images } : {}) })
  return true
}
export function canDequeuePending(draftText: string, pending: string | null): boolean {
  return draftText.trim() === '' && pending != null && pending !== ''
}

export function emptyChatState(): ChatState {
  return {
    header: null,
    items: [],
    plan: [],
    streaming: false,
    cost: null,
    contextTokens: null,
    contextWindow: null,
    permissionMode: undefined,
    slashCommands: [],
    commandDocs: {},
    pending: null,
    submission: null,
    lastEvent: null,
    lastEventAt: null,
    replaying: false,
    noticeReplayActive: false,
    replayNotices: [],
    liveNotices: [],
    nowLine: null,
  }
}

export type ConversationStatus = {
  kind: 'idle' | 'streaming' | 'thinking' | 'tool' | 'awaiting' | 'error'
  label: string
  detail?: string
  pending: boolean
  lastEvent?: string
  idleSec?: number
  stalled: boolean
}

const STALL_MS = 8000

export function deriveStatus(s: ChatState | null, nowMs = 0): ConversationStatus {
  if (!s) return { kind: 'idle', label: '—', pending: false, stalled: false }
  const pending = !!s.pending
  const lastEvent = s.lastEvent ?? undefined
  const idleSec =
    s.lastEventAt != null && nowMs > 0 ? Math.max(0, Math.round((nowMs - s.lastEventAt) / 1000)) : undefined
  const base = { pending, lastEvent, idleSec }
  const codexWaiting = s.codexInteractions?.requests.find(r => r.blocking)
  if (codexWaiting) return { ...base, kind: 'awaiting', label: codexWaiting.kind === 'question' ? '質問待ち' : '承認待ち', stalled: false }
  const waiting = s.items.find((i) => i.kind === 'prompt' && !i.answered) as
    | Extract<ChatItem, { kind: 'prompt' }>
    | undefined
  if (waiting)
    return { ...base, kind: 'awaiting', label: waiting.permission ? '承認待ち' : '質問待ち', stalled: false }
  const stalled = s.streaming && s.lastEventAt != null && nowMs > 0 && nowMs - s.lastEventAt >= STALL_MS
  const last = s.items[s.items.length - 1]
  if (s.streaming) {
    if (last?.kind === 'thinking') return { ...base, kind: 'thinking', label: '考え中…', stalled }
    if (last?.kind === 'tool' && !last.done) return { ...base, kind: 'tool', label: '実行中', detail: last.name, stalled }
    return { ...base, kind: 'streaming', label: '応答中…', stalled }
  }
  if (lastEvent === 'engine_exited') return { ...base, kind: 'idle', label: '💤 休眠', stalled: false }
  if (lastEvent === 'error') return { ...base, kind: 'error', label: 'エラー', stalled: false }
  return { ...base, kind: 'idle', label: '待機中', stalled: false }
}

export type SessionLamp = 'run' | 'off' | 'need'

export function lampOf(status: ConversationStatus): SessionLamp {
  if (status.kind === 'awaiting' || status.kind === 'error') return 'need'
  if (status.kind === 'streaming' || status.kind === 'thinking' || status.kind === 'tool') return 'run'
  return 'off'
}

export function clampNowLine(text: string, maxLen = 60): string {
  const line = text.split('\n', 1)[0].trim()
  return line.length <= maxLen ? line : `${line.slice(0, maxLen - 1)}…`
}

export function deriveNowLine(s: ChatState | null): string | null {
  if (!s) return null
  const waiting = s.items.find((i) => i.kind === 'prompt' && !i.answered) as
    | Extract<ChatItem, { kind: 'prompt' }>
    | undefined
  if (waiting) {
    if (waiting.permission) return `承認待ち: ${waiting.permission.toolName}`
    const q = waiting.questions[0]?.question
    return q ? clampNowLine(q) : '質問待ち'
  }
  if (s.nowLine) return clampNowLine(s.nowLine)
  if (!s.streaming) return null
  const last = s.items[s.items.length - 1]
  if (last?.kind === 'tool' && !last.done) return `${last.name} を実行中`
  const lastUser = [...s.items].reverse().find((i) => i.kind === 'user') as
    | Extract<ChatItem, { kind: 'user' }>
    | undefined
  return lastUser ? clampNowLine(lastUser.text) : null
}
