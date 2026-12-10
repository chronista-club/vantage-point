/** Rust → sidebar bundle の単一受け口。bundle が 2 本で module state を共有できないので main の dispatch.ts とは別に持つ。
 bundle 評価前に撃たれた分は届かないが、sidebar state は変化のたびに撃ち直されるので次の push で埋まる。 */
import type { IpcEventEnvelope, UpdateCheckResult, LocalUrlsResult, ActionsRefreshResult } from '../generated/SidebarIpc'

let pending: IpcEventEnvelope[] | null = []

export interface SidebarPushHandlers {
  actionsRefreshResult(result: ActionsRefreshResult): void
  localUrlsResult(result: LocalUrlsResult): void
  state(state: unknown): void
  error(message: string): void
  subCreateResult(repoPath: string, name: string, error: string | null): void
  agentsResult(repoPath: string, agents: unknown[], error: string | null): void
  wireResult(payload: unknown): void
  updateCheckResult(result: UpdateCheckResult): void
  settingsResult(
    developerMode: boolean,
    developerModeLocked: boolean,
    defaultRepoRoot: string,
    resolvedRepoRoot: string,
    daemonReachable: boolean,
    logLevel: string,
    idleTimeoutMinutes: number,
    defaultAgent: string,
    defaultModel: string,
    defaultAgentTakesModel: boolean,
    newPane: unknown,
    seq?: number,
  ): void
}

let handlers: SidebarPushHandlers | null = null

function apply(msg: IpcEventEnvelope): void {
  if (!handlers) return
  switch (msg.t) {
    case 'actions:refresh_result':
      handlers.actionsRefreshResult(msg)
      break
    case 'local_urls:result':
      handlers.localUrlsResult(msg)
      break
    case 'sidebar:state':
      handlers.state(msg.state)
      break
    case 'sidebar:error':
      handlers.error(msg.message)
      break
    case 'sub:create_result':
      handlers.subCreateResult(msg.repo_path, msg.name, msg.error ?? null)
      break
    case 'agents:result':
      handlers.agentsResult(msg.repo_path, msg.agents, msg.error ?? null)
      break
    case 'wire:result':
      handlers.wireResult(msg.payload)
      break
    case 'update:check_result':
      handlers.updateCheckResult(msg)
      break
    case 'settings:result':
      // optional な path は空文字に正規化する（undefined だと入力欄が uncontrolled に化ける）。
      handlers.settingsResult(
        msg.developer_mode,
        msg.developer_mode_locked,
        msg.default_repo_root ?? '',
        msg.resolved_repo_root ?? '',
        msg.daemon_reachable,
        msg.log_level ?? '',
        msg.idle_timeout_minutes ?? 0,
        msg.default_agent ?? '',
        msg.default_model ?? '',
        msg.default_agent_takes_model,
        msg.new_pane,
        msg.seq,
      )
      break
    default: {
      const unknown: never = msg
      console.warn('[vp-sidebar-dispatch] 未知の push', unknown)
    }
  }
}

/** module 評価の先頭で呼ぶ。後ろに置くと bundle 評価中の押し込みが Rust 側の guard で黙って捨てられる。 */
export function openSidebarDispatch(): void {
  ;(window as unknown as { vpSidebarDispatch: (m: IpcEventEnvelope) => void }).vpSidebarDispatch =
    (msg) => {
      if (pending) {
        pending.push(msg)
        return
      }
      apply(msg)
    }
}

export function installSidebarDispatch(h: SidebarPushHandlers): void {
  handlers = h
  const queued = pending ?? []
  pending = null
  for (const msg of queued) apply(msg)
  if (queued.length > 0) {
    console.info(`[vp-sidebar-dispatch] 保留 ${queued.length} 件を流した`)
  }
}
