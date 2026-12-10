import { emitAgentActivity } from './session-activity-bridge'
import { emitSessionNow, isTurnClosingKind, REPLAY_WATCHDOG_MS } from './session-now-bridge'
import { observeConversationUrls } from './lane-link-discovery'

export type SessionMode = 'tui' | 'gui'

import type { AcpConfigView } from './src/generated/AcpConfigView'
import type { EngineSettings } from './src/generated/EngineSettings'
import type {
  ConversationEvent as EngineConversationEvent,
  PlanEntry,
  QuestionOption,
  QuestionSpec,
  SubagentRole,
} from '@chronista-club/agent-chat/protocol'

export type { EngineConversationEvent, PlanEntry, QuestionOption, QuestionSpec, SubagentRole }

export type LocalConversationEvent =
  { kind: 'submit_result'; request_id: string; error: string | null }

export type ConversationEvent = EngineConversationEvent | LocalConversationEvent

export type ConsoleRenderer = (event: ConversationEvent, session: number) => void

export type ConversationSession = {
  key: number
  agent: string
  engine_session_id: string | null
  live: boolean
  focused: boolean
  /** 旧 server は送らない → undefined（canCloseSession が本数だけで判定する）。 */
  root?: boolean
  /** 旧 server は送らない → undefined（roster 側が `tui` に倒す）。 */
  mode?: 'tui' | 'gui'
  /** 旧 server は送らない → undefined = 不可に倒す（押しても server に弾かれる行き止まりを出さない）。 */
  chat_capable?: boolean
  /** 旧 server は送らない → undefined = 不可に倒す（貼り付け UI を出さない）。 */
  image_capable?: boolean
  model_choices?: PickerChoice[]
  effort_choices?: PickerChoice[]
  settings?: EngineSettings | null
  permission_choices?: PickerChoice[]
  acp_config?: AcpConfigView | null
}

export type PickerChoice = { value: string; label: string }

export type ConversationSessionListPayload = {
  lane?: string
  focused?: number | null
  sessions?: ConversationSession[]
}

export type AgentsPayload = {
  agents?: unknown[]
  /** `+` メニューの設定（daemon の実効値）。旧 daemon は持たない。 */
  new_pane?: unknown
}

export type BusRequestId = string

let busRequestSeq = 0

export function nextRequestId(scope: string): BusRequestId {
  busRequestSeq += 1
  return `${scope}#${busRequestSeq}`
}

/** ⚠️ 素の `===` にしない — 要求していない購読側（pending = null）に req 無しの応答（null）が来ると一致してしまう。 */
export function isMyResponse(
  pending: BusRequestId | null,
  req: BusRequestId | null | undefined,
): boolean {
  return pending !== null && req === pending
}

export type AgentsDetail<S = unknown> = {
  lane: string
  agents: S[]
  req: BusRequestId | null
  /** 未整形のまま運ぶ（受け手が normalizeNewPanePrefs で揃える）。 */
  newPane?: unknown
}

type LaneSessions = { focused: number; sessions: ConversationSession[] }

const laneSessions = new Map<string, LaneSessions>()

export function normalizeSession(session?: number): number {
  return session ?? 1
}

export function noteSessionList(lane: string, focused: number, sessions: ConversationSession[]): void {
  laneSessions.set(lane, { focused, sessions })
}

export function noteFocus(lane: string, session: number): void {
  const cur = laneSessions.get(lane)
  if (cur) cur.focused = session
  else laneSessions.set(lane, { focused: session, sessions: [] })
}

/** ⚠️ mode 切替は full fetch を伴わず `laneSessions` が更新されないので、ここで即時反映する。
 *  無いと `ink.ts` が旧 mode で送り先を判定し、畳まれた PtySlot へ `term:write` が黙って消える。 */
export function noteSessionMode(
  lane: string,
  session: number,
  mode: 'tui' | 'gui',
): void {
  const entry = laneSessions.get(lane)?.sessions.find((s) => s.key === session)
  if (entry) entry.mode = mode
}

export function focusedOf(lane: string): number {
  return laneSessions.get(lane)?.focused ?? 1
}

/** roster の push は変化時だけなので、遅れて現れた購読者は event を待たずここで cache を読む。 */
export function sessionListOf(lane: string): ConversationSession[] {
  return laneSessions.get(lane)?.sessions ?? []
}

export function sessionModeOf(lane: string, session: number): 'tui' | 'gui' {
  return (
    laneSessions.get(lane)?.sessions.find((s) => s.key === session)?.mode ?? 'tui'
  )
}

export function syncHeaderSessionId(lane: string): boolean {
  const cur = laneSessions.get(lane)
  if (!cur) return false
  const sid = cur.sessions.find((s) => s.key === cur.focused)?.engine_session_id ?? undefined
  const h = laneOf(lane).header
  if (h.sessionId === sid) return false
  h.sessionId = sid
  return true
}

export type LaneHeaderState = {
  sessionId?: string
}

export function foldHeaderState(h: LaneHeaderState, event: ConversationEvent): boolean {
  switch (event.kind) {
    case 'session_init':
    case 'turn_completed': {
      const changed = h.sessionId !== event.session_id
      h.sessionId = event.session_id
      return changed
    }
    default:
      return false
  }
}

const BUFFER_CAP = 1000

type BufferedEvent = { event: ConversationEvent; session: number }

type LaneConsole = {
  buffer: BufferedEvent[]
  codexConfigs: Map<number, ConversationEvent>
  codexInteractions: Map<number, ConversationEvent>
  mode: SessionMode
  renderer: ConsoleRenderer | null
  header: LaneHeaderState
}

const lanes = new Map<string, LaneConsole>()

function laneOf(lane: string): LaneConsole {
  let entry = lanes.get(lane)
  if (!entry) {
    entry = { buffer: [], codexConfigs: new Map(), codexInteractions: new Map(), mode: 'tui', renderer: null, header: {} }
    lanes.set(lane, entry)
  }
  return entry
}

export type VpConsole = {
  handleEvent(lane: string, event: ConversationEvent, session?: number): void
  setSessionMode(lane: string, session: number, mode: SessionMode): void
  attachRenderer(lane: string, renderer: ConsoleRenderer): void
  detachRenderer(lane: string): void
  peek(lane: string, n?: number): ConversationEvent[]
  headerState(lane: string): LaneHeaderState
  handleSessionList(lane: string, payload: ConversationSessionListPayload): void
  handleAgents(lane: string, payload: AgentsPayload, req?: BusRequestId | null): void
  focusedOf(lane: string): number
}

const replayingSessions = new Set<string>()

const replayNowTrack = new Map<string, string | null>()

const replayNowWatchdogs = new Map<string, ReturnType<typeof setTimeout>>()

function settleReplayNow(lane: string, session: number, nk: string): void {
  const t = replayNowWatchdogs.get(nk)
  if (t !== undefined) {
    clearTimeout(t)
    replayNowWatchdogs.delete(nk)
  }
  if (replayNowTrack.has(nk)) {
    const v = replayNowTrack.get(nk) ?? null
    replayNowTrack.delete(nk)
    emitSessionNow({ lane, session, text: v })
  }
}

export function installConsole(): VpConsole {
  const api: VpConsole = {
    handleEvent(lane, event, session) {
      const s = normalizeSession(session)
      if (event.kind === 'codex_config' && event.request_id) {
        window.dispatchEvent(new CustomEvent('vp:conversation-settings-result', {
          detail: { lane, session: s, request_id: event.request_id, error: event.error },
        }))
      }
      observeConversationUrls(lane, event, s)
      const entry = laneOf(lane)
      if (event.kind === 'codex_interactions') entry.codexInteractions.set(s, event)
      if (event.kind === 'codex_config' && event.config && !event.request_id) {
        entry.codexConfigs.set(s, { ...event, request_id: null, error: null })
      }
      if (event.kind === 'codex_history') {
        entry.buffer = entry.buffer.filter((b) => b.session !== s)
        replayingSessions.delete(`${lane}\u0000${s}`)
        settleReplayNow(lane, s, `${lane}\u0000${s}`)
      }
      // replay はその session の buffer だけ捨てる（mount 前に 2 回 replay されると後着 renderer が二重に畳むのを防ぐ）。
      if (event.kind === 'replay_start') {
        entry.buffer = entry.buffer.filter((b) => b.session !== s)
        // ⚠️ replay 中の session_init は保持値の配り直しなので `vp:console-ready` を撃たない。
        replayingSessions.add(`${lane}\u0000${s}`)
      }
      if (event.kind === 'replay_end') replayingSessions.delete(`${lane}\u0000${s}`)
      if (!replayingSessions.has(`${lane}\u0000${s}`)) emitAgentActivity(lane, s, event)
      if (!['codex_config', 'codex_interactions', 'codex_interaction_result'].includes(event.kind)) entry.buffer.push({ event, session: s })
      if (entry.buffer.length > BUFFER_CAP) {
        entry.buffer.splice(0, entry.buffer.length - BUFFER_CAP)
      }
      if (event.kind === 'session_init' && !replayingSessions.has(`${lane}\u0000${s}`)) {
        document.dispatchEvent(
          new CustomEvent('vp:console-ready', { detail: { lane } }),
        )
      }
      if (foldHeaderState(entry.header, event)) {
        document.dispatchEvent(
          new CustomEvent('vp:lane-header', { detail: { lane } }),
        )
      }
      // now の tee は renderer 経由にしない — renderer は開いた lane にしか居らず、名簿は背景 lane の now も見せる。
      {
        const nk = `${lane}\u0000${s}`
        if (event.kind === 'replay_start') {
          const prev = replayNowWatchdogs.get(nk)
          if (prev !== undefined) clearTimeout(prev)
          replayNowWatchdogs.set(
            nk,
            setTimeout(() => {
              console.warn('[vpConsole] now-line replay watchdog 発火（replay_end 不着）', lane, s)
              replayingSessions.delete(nk) // 飲み込みの根 — これを消さないと以降も溜まり続ける
              settleReplayNow(lane, s, nk)
            }, REPLAY_WATCHDOG_MS),
          )
        }
        const nowValue =
          event.kind === 'now_line'
            ? ((event as { text?: string }).text ?? null)
            : isTurnClosingKind(event.kind)
              ? null
              : undefined
        if (nowValue !== undefined) {
          if (replayingSessions.has(nk)) replayNowTrack.set(nk, nowValue)
          else emitSessionNow({ lane, session: s, text: nowValue })
        } else if (event.kind === 'replay_end') {
          settleReplayNow(lane, s, nk)
        }
      }
      if (entry.renderer) {
        try {
          entry.renderer(event, s)
        } catch (e) {
          console.warn('[vpConsole] renderer error', lane, e)
        }
      }
    },
    setSessionMode(lane, session, mode) {
      noteSessionMode(lane, session, mode)
      document.dispatchEvent(
        new CustomEvent('vp:session-mode', { detail: { lane, session, mode } }),
      )
    },
    attachRenderer(lane, renderer) {
      const entry = laneOf(lane)
      entry.renderer = renderer
      const configs = [...entry.codexConfigs].map(([session, event]) => ({ session, event }))
      const interactions = [...entry.codexInteractions].map(([session, event]) => ({ session, event }))
      for (const b of [...configs, ...entry.buffer, ...interactions]) {
        try {
          renderer(b.event, b.session)
        } catch (e) {
          console.warn('[vpConsole] replay error', lane, e)
          break
        }
      }
    },
    detachRenderer(lane) {
      laneOf(lane).renderer = null
    },
    peek(lane, n = 20) {
      return laneOf(lane).buffer.slice(-n).map((b) => b.event)
    },
    headerState(lane) {
      return { ...laneOf(lane).header }
    },
    handleSessionList(lane, payload) {
      const focused = normalizeSession(
        typeof payload?.focused === 'number' ? payload.focused : undefined,
      )
      const sessions = Array.isArray(payload?.sessions) ? payload!.sessions! : []
      noteSessionList(lane, focused, sessions)
      if (syncHeaderSessionId(lane)) {
        document.dispatchEvent(
          new CustomEvent('vp:lane-header', { detail: { lane } }),
        )
      }
      document.dispatchEvent(
        new CustomEvent('vp:conversation-sessions', { detail: { lane, focused, sessions } }),
      )
    },
    handleAgents(lane, payload, req) {
      const agents = Array.isArray(payload?.agents) ? payload!.agents! : []
      const detail: AgentsDetail = { lane, agents, req: req ?? null, newPane: payload?.new_pane }
      document.dispatchEvent(new CustomEvent('vp:conversation-agents', { detail }))
    },
    // property 名は method binding を作らないので module-level の focusedOf を指す（自己再帰にはならない）。
    focusedOf,
  }
  ;(window as unknown as { vpConsole: VpConsole }).vpConsole = api
  return api
}
