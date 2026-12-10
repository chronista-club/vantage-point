import { noteActionsSnapshot, receiveActionsRefresh } from './actions-panel/refresh'
import { receiveLocalUrls } from './local-urls'
import { reportSidebarError, reportSubCreateResult, reportAgentsResult } from './feedback'
import { applySidebarState } from './store'
import { applyActionsFromDaemon, setActionPersist } from './actions-panel/store'
import type { SidebarState } from '../generated/SidebarState'
import type { IpcEnvelope } from '../generated/SidebarIpc'
import { installSidebarDispatch } from './dispatch'

interface WryIpc {
  postMessage(msg: string): void
}

declare global {
  interface Window {
    ipc?: WryIpc
  }
}

export function sendIpc(msg: IpcEnvelope): void {
  const ipc = window.ipc
  if (!ipc) {
    console.warn('[vp-sidebar] window.ipc 未注入 — メッセージを破棄:', msg)
    return
  }
  ipc.postMessage(JSON.stringify(msg))
}

/**
 * overlay 系の受け手は mount / unmount で出入りするので、各 handler は `window.*` を呼ぶ時に引く
 * （install 時に capture すると unmount 後の古い closure を掴む）。
 */
export function installIpcBridge(): void {
  // Rust 側が 400ms coalesce するので、打鍵ごとに撃ってよい。
  setActionPersist((payload) =>
    sendIpc({
      t: 'actions:persist',
      scope: payload.scope,
      import_legacy: payload.import_legacy,
      items: payload.items.map((i) => ({ ...i })),
      removed: [...payload.removed],
    }),
  )

  installSidebarDispatch({
    localUrlsResult: receiveLocalUrls,
    actionsRefreshResult: receiveActionsRefresh,
    state: (state) => {
      const next = state as SidebarState
      applySidebarState(next)
      // ACTIONS は Rust mirror に混ぜると reconcile が編集中の行を差し戻すため、別 store に版が変わった時だけ取り込む。
      applyActionsFromDaemon(next.activity?.actions, next.activity?.actions_rev, next.activity?.actions_scope, next.activity?.actions_imported)
      noteActionsSnapshot(next.activity?.actions_rev, next.activity?.actions_error)
    },
    error: (message) => reportSidebarError(message),
    subCreateResult: (repo_path, name, error) =>
      reportSubCreateResult(repo_path, name, error),
    agentsResult: (repo_path, agents, error) =>
      reportAgentsResult({ repo_path, agents, error }),
    wireResult: (payload) =>
      window.vpWire?.handleResult(
        payload as Parameters<NonNullable<Window['vpWire']>['handleResult']>[0],
      ),
    updateCheckResult: (result) => window.vpSettings?.handleUpdateCheckResult(result),
    settingsResult: (
      developerMode,
      developerModeLocked,
      defaultRepoRoot,
      resolvedRepoRoot,
      daemonReachable,
      logLevel,
      idleTimeoutMinutes,
      defaultAgent,
      defaultModel,
      defaultAgentTakesModel,
      newPane,
      seq,
    ) =>
      window.vpSettings?.handleResult({
        developerMode,
        developerModeLocked,
        defaultRepoRoot,
        resolvedRepoRoot,
        daemonReachable,
        logLevel,
        idleTimeoutMinutes,
        defaultAgent,
        defaultModel,
        defaultAgentTakesModel,
        newPane,
        seq,
      }),
  })
}
