import { renderBoard, clearBoard, type ContentType } from './board-render'
import { LEAD_LANE_NAME } from './lane-address'


export interface BoardItem {
  id: string
  content: string
  contentType: ContentType
  title?: string
  createdAt: string
  updatedAt?: string
}

interface Board {
  items: BoardItem[]
  cursor: string | null
  unread: Set<string>
}

interface BoardUpdatedMessage {
  type: 'board_updated'
  scope: string
  repo?: string | null
  lane?: string | null
  items: BoardItem[]
  cursor?: string | null
}

type AnyMessage = BoardUpdatedMessage | { type: string; [key: string]: unknown }

function emptyBoard(): Board {
  return { items: [], cursor: null, unread: new Set() }
}

/**
 * board の同一性キー `(repo, lane)`。全 repo の root lane が同じ名前を名乗るので repo を落とさない。
 * `\u0000` 区切りは repo 名にも lane 名にも現れない文字だから（`/` は lane address に出る）。
 */
export function boardKey(repo: string | null | undefined, lane: string | null | undefined): string {
  return `${repo ?? ''}\u0000${lane ?? LEAD_LANE_NAME}`
}

const canvasState: {
  activeKey: string
  activeLane: string
  boards: Record<string, Board>
} = {
  activeKey: boardKey(null, null),
  activeLane: LEAD_LANE_NAME,
  boards: {},
}

function activeBoard(): Board {
  return canvasState.boards[canvasState.activeKey] ?? emptyBoard()
}

function isActiveView(repo: string | null | undefined, lane: string | null | undefined): boolean {
  return boardKey(repo, lane) === canvasState.activeKey
}

type StateListener = () => void
const stateListeners = new Set<StateListener>()

function notifyStateChange(): void {
  for (const listener of stateListeners) {
    try {
      listener()
    } catch (e) {
      console.warn('[vp-canvas] state listener error', e)
    }
  }
}

function sendIpc(payload: Record<string, unknown>): void {
  const ipc = (globalThis as unknown as { ipc?: { postMessage(msg: string): void } }).ipc
  if (!ipc || typeof ipc.postMessage !== 'function') {
    return
  }
  try {
    ipc.postMessage(JSON.stringify(payload))
  } catch (e) {
    console.warn('[vp-canvas] ipc failed', e)
  }
}

function boardLaneKey(): string | null {
  return canvasState.activeLane === LEAD_LANE_NAME ? null : canvasState.activeLane
}

export function setActiveBoard(repo: string | null, lane: string | null): void {
  canvasState.activeKey = boardKey(repo, lane)
  canvasState.activeLane = lane ?? LEAD_LANE_NAME
  renderCurrentMain()
  notifyStateChange()
}

export function formatFreshness(item: BoardItem | undefined): string {
  if (!item) return ''
  const stamp = item.updatedAt ?? item.createdAt
  const t = Date.parse(stamp)
  if (Number.isNaN(t)) return ''
  return `更新 ${new Date(t).toLocaleTimeString('ja-JP')}`
}

function renderFreshness(item: BoardItem | undefined): void {
  if (typeof document === 'undefined') return
  const el = document.getElementById('board-freshness')
  if (el) el.textContent = formatFreshness(item)
}

function renderCurrentMain(): void {
  const b = activeBoard()
  if (b.cursor === null) {
    clearBoard()
    renderFreshness(undefined)
    return
  }
  const item = b.items.find((i) => i.id === b.cursor)
  if (!item) {
    clearBoard()
    renderFreshness(undefined)
    return
  }
  renderBoard(item.content, item.contentType)
  renderFreshness(item)
}

/** board の新着 signal を放送する。fresh は active view のときだけ立てる（裏 lane の新着で focus を奪わない）。
 * ⚠️ `present` は読み手ゼロ — roster 判定には 'vp:board-view' を使う。 */
function notifyBoardPresence(
  repo: string | null | undefined,
  lane: string | null | undefined,
  present: boolean,
  fresh: boolean,
): void {
  if (typeof document === 'undefined' || typeof CustomEvent === 'undefined') return
  document.dispatchEvent(
    new CustomEvent('vp:board-presence', {
      // ⚠️ 合成キーで飛ばす（購読側 lane-panes も同じ key 系の `boardKeyOf` で引く）。
      detail: { lane: boardKey(repo, lane), present, fresh },
    }),
  )
}

export function getCanvasState(): {
  items: ReadonlyArray<BoardItem>
  cursor: string | null
  unread: ReadonlySet<string>
} {
  const b = activeBoard()
  return { items: b.items.slice(), cursor: b.cursor, unread: new Set(b.unread) }
}

export function subscribeCanvasState(listener: StateListener): () => void {
  stateListeners.add(listener)
  return () => stateListeners.delete(listener)
}

export function setCursor(id: string): void {
  const b = activeBoard()
  if (!b.items.some((i) => i.id === id)) {
    console.warn('[vp-canvas] setCursor: item not found:', id)
    return
  }
  b.cursor = id
  b.unread.delete(id)
  sendIpc({ t: 'board:cursor', scope: 'lane', lane: boardLaneKey(), item_id: id })
  renderCurrentMain()
  notifyStateChange()
}

export function deleteItem(id: string): void {
  sendIpc({
    t: 'board:delete',
    scope: 'lane',
    lane: boardLaneKey(),
    item_id: id,
  })
}

export function clearActiveBoard(): void {
  sendIpc({ t: 'board:clear', scope: 'lane', lane: boardLaneKey() })
}

const BOOT_TS = Date.now()

/** webview 起動後に生まれた item（createdAt >= BOOT_TS）の id 一覧。retained replay / re-seed は既存 item の再配信なので空になる。 */
export function freshNewIds(items: BoardItem[], prevIds: Set<string>): string[] {
  return items
    .filter((i) => !prevIds.has(i.id) && Date.parse(i.createdAt) >= BOOT_TS)
    .map((i) => i.id)
}

export function hasFreshArrival(items: BoardItem[], prevIds: Set<string>): boolean {
  return freshNewIds(items, prevIds).length > 0
}

export function computeUnread(
  prevUnread: ReadonlySet<string>,
  itemIds: ReadonlySet<string>,
  freshIds: readonly string[],
  cursor: string | null,
): Set<string> {
  const unread = new Set<string>()
  for (const id of prevUnread) {
    if (itemIds.has(id) && id !== cursor) unread.add(id)
  }
  for (const id of freshIds) {
    if (id !== cursor) unread.add(id)
  }
  return unread
}

function applyBoardUpdated(msg: BoardUpdatedMessage): void {
  if (msg.scope !== 'lane') return
  const key = boardKey(msg.repo, msg.lane)
  const prev = canvasState.boards[key]
  const prevIds = new Set((prev?.items ?? []).map((i) => i.id))
  const items = Array.isArray(msg.items) ? msg.items : []
  const cursor = msg.cursor ?? null
  const freshIds = freshNewIds(items, prevIds)
  const board: Board = {
    items,
    cursor,
    unread: computeUnread(
      prev?.unread ?? new Set(),
      new Set(items.map((i) => i.id)),
      freshIds,
      cursor,
    ),
  }
  canvasState.boards[key] = board
  const cursorFollowed = cursor !== null && freshIds.includes(cursor)
  const fresh = isActiveView(msg.repo, msg.lane) && cursorFollowed
  notifyBoardPresence(msg.repo, msg.lane, board.items.length > 0, fresh)
  if (isActiveView(msg.repo, msg.lane)) {
    renderCurrentMain()
  }
  notifyStateChange()
}

export function handleMessage(msg: AnyMessage): void {
  if (msg.type === 'board_updated') {
    applyBoardUpdated(msg as BoardUpdatedMessage)
  }
}

export function _resetForTest(): void {
  canvasState.activeKey = boardKey(null, null)
  canvasState.activeLane = LEAD_LANE_NAME
  canvasState.boards = {}
  stateListeners.clear()
}
