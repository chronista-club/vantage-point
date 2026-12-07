import { laneAddressKey } from "./lane"
import { createSignal } from 'solid-js'
import type { RepoPaneState } from '../generated/RepoPaneState'
import { sidebar, setCurrentsOrder } from './store'
import { sendIpc } from './ipc'

export type DropPos = 'before' | 'after'

export const [dragPath, setDragPath] = createSignal<string | null>(null)

export const [dropMark, setDropMark] = createSignal<{ path: string; pos: DropPos } | null>(null)

export function clearDrag(): void {
  setDragPath(null)
  setDropMark(null)
}

export function resolveRepoOrder(
  processes: readonly RepoPaneState[],
  currentsOrder: readonly string[] | null | undefined,
): RepoPaneState[] {
  if (!currentsOrder || currentsOrder.length === 0) return [...processes]
  const rank = new Map(currentsOrder.map((path, i) => [path, i]))
  const TAIL = Number.MAX_SAFE_INTEGER
  return [...processes].sort(
    (a, b) => (rank.get(a.path) ?? TAIL) - (rank.get(b.path) ?? TAIL),
  )
}

export function moveInOrder(
  order: readonly string[],
  dragged: string,
  target: string,
  pos: DropPos,
): string[] {
  if (dragged === target) return [...order]
  if (order.indexOf(dragged) === -1 || order.indexOf(target) === -1) return [...order]
  const without = order.filter((p) => p !== dragged)
  const ti = without.indexOf(target)
  without.splice(pos === 'before' ? ti : ti + 1, 0, dragged)
  return without
}

export const [dragLane, setDragLane] = createSignal<{
  path: string
  address: string
} | null>(null)

export const [laneDropMark, setLaneDropMark] = createSignal<{
  address: string
  pos: DropPos
} | null>(null)

export function clearLaneDrag(): void {
  setDragLane(null)
  setLaneDropMark(null)
}

/** lane の並べ替えは楽観更新しない（真実源は Host の帳簿で、保存失敗時に UI だけが嘘をつく）。 */
export function commitLaneReorder(
  repoPath: string,
  dragged: string,
  target: string,
  pos: DropPos,
): void {
  const lanes = sidebar.lanes_by_repo?.[repoPath]
  if (!lanes || lanes.length === 0) return
  // ⚠️ 手組みしない — daemon 発行の key を返す `laneAddressKey` を通す。
  const current = lanes.map(laneAddressKey)
  const order = moveInOrder(current, dragged, target, pos)
  sendIpc({ t: 'lane:reorder', path: repoPath, order })
}

export function commitRepoReorder(dragged: string, target: string, pos: DropPos): void {
  const resolved = resolveRepoOrder(sidebar.processes, sidebar.currents_order)
  const order = moveInOrder(
    resolved.map((p) => p.path),
    dragged,
    target,
    pos,
  )
  setCurrentsOrder(order)
  sendIpc({ t: 'process:reorder', order })
}
