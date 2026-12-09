import { createSignal } from 'solid-js'
import { sendIpc } from '../ipc'
import { newActionId } from './store'
import type { ActionsRefreshResult } from '../../generated/SidebarIpc'

export const [actionsRefreshing,setActionsRefreshing] = createSignal(false)
export const [actionsRefreshError,setActionsRefreshError] = createSignal('')
let pending: {id: string; timer: ReturnType<typeof setTimeout>} | undefined
export function receiveActionsRefresh(result: ActionsRefreshResult): void {
  if(!pending || result.req!==pending.id) return
  clearTimeout(pending.timer);pending=undefined
  setActionsRefreshError(result.error ?? '')
  setActionsRefreshing(false)
}
let lastRev: number | undefined
// 手動リロードの失敗は、その後に daemon が新しい版を正常に取れた時点で古くなる。
// 同じ版の再送や失敗した版では消さない（rev 0 = 未取得も同様）。
export function noteActionsSnapshot(rev: number | undefined, error: string | undefined): void {
  const r = typeof rev === 'number' && Number.isFinite(rev) ? rev : 0
  const changed = lastRev !== undefined && r !== lastRev
  lastRev = r
  if(changed && r !== 0 && !error) setActionsRefreshError('')
}
export function refreshActions(): void {
  if(pending) return
  setActionsRefreshError('')
  if(!window.ipc) {setActionsRefreshError('アプリに接続していません');return}
  const id=newActionId()
  pending={id,timer:setTimeout(()=>receiveActionsRefresh({req:id,error:'再読み込みの応答を確認できませんでした'}),65000)}
  setActionsRefreshing(true)
  try {sendIpc({t:'actions:refresh',req:id})}
  catch(e) {receiveActionsRefresh({req:id,error:e instanceof Error?e.message:String(e)})}
}
