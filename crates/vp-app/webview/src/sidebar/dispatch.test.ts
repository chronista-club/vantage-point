import { beforeEach, describe, expect, it, vi } from 'vitest'

import type { IpcEventEnvelope } from '../generated/SidebarIpc'
import type { SidebarPushHandlers } from './dispatch'

function recordingHandlers(): { calls: string[]; handlers: SidebarPushHandlers } {
  const calls: string[] = []
  return {
    calls,
    handlers: {
      actionsRefreshResult: r => calls.push(`actions-refresh:${r.req}`),
      localUrlsResult: r => calls.push(`local-urls:${r.req}`),
      state: (s) => calls.push(`state:${(s as { version?: number }).version}`),
      error: (m) => calls.push(`error:${m}`),
      subCreateResult: (p, n, e) => calls.push(`sub:${p}/${n}:${e}`),
      agentsResult: (p, s, e) => calls.push(`agents:${p}:${s.length}:${e}`),
      wireResult: (p) => calls.push(`wire:${(p as { total?: number }).total}`),
      updateCheckResult: (r) => calls.push(`update:${r.update_available}:${r.latest_version}:${r.error}`),
      settingsResult: (dev, locked, root, resolved, reachable, level, idle, agent, model, takes) =>
        calls.push(
          `settings:${dev}:${locked}:${root}:${resolved}:${reachable}:${level}:${idle}:${agent}:${model}:${takes}`,
        ),
    },
  }
}

const dispatch = (msg: IpcEventEnvelope): void => {
  ;(window as unknown as { vpSidebarDispatch: (m: IpcEventEnvelope) => void }).vpSidebarDispatch(
    msg,
  )
}

describe('sidebar dispatch', () => {
  it('delivers correlated local URL results to the requesting form', async () => {
    const mod = await import('./dispatch')
    mod.openSidebarDispatch()
    const { handlers } = recordingHandlers()
    const results: unknown[] = []
    mod.installSidebarDispatch({ ...handlers, localUrlsResult: (r: unknown) => results.push(r) })
    const result = { t: 'local_urls:result' as const, req: 'request-1', payload: { entries: [] } }
    dispatch(result)
    expect(results).toEqual([result])
  })

  it('delivers a manual update check result', async () => {
    const mod = await import('./dispatch')
    mod.openSidebarDispatch()
    const { calls, handlers } = recordingHandlers()
    mod.installSidebarDispatch(handlers)
    dispatch({ t: 'update:check_result', update_available: true, latest_version: '0.99.0' })
    expect(calls).toEqual(['update:true:0.99.0:undefined'])
  })
  beforeEach(() => {
    ;(globalThis as unknown as { window: unknown }).window = globalThis
    vi.resetModules()
  })

  it('install 前に届いた push を到着順で流す', async () => {
    const mod = await import('./dispatch')
    mod.openSidebarDispatch()

    dispatch({ t: 'sidebar:state', state: { version: 1 } })
    dispatch({ t: 'sidebar:error', message: 'boom' })

    const { calls, handlers } = recordingHandlers()
    expect(calls).toEqual([])

    mod.installSidebarDispatch(handlers)
    expect(calls).toEqual(['state:1', 'error:boom'])
  })

  it('install 後は保留を経由せず直通で呼ばれる', async () => {
    const mod = await import('./dispatch')
    mod.openSidebarDispatch()
    const { calls, handlers } = recordingHandlers()
    mod.installSidebarDispatch(handlers)

    dispatch({ t: 'sidebar:error', message: '/tmp/x' })
    expect(calls).toEqual(['error:/tmp/x'])
  })

  it('保留分と直通分が 1 本の順序に並ぶ', async () => {
    const mod = await import('./dispatch')
    mod.openSidebarDispatch()
    dispatch({ t: 'sidebar:error', message: '/tmp/a' })

    const { calls, handlers } = recordingHandlers()
    mod.installSidebarDispatch(handlers)
    dispatch({ t: 'sidebar:error', message: '/tmp/b' })

    expect(calls).toEqual(['error:/tmp/a', 'error:/tmp/b'])
  })

  it('optional field の省略は null として渡る（成功 = error 無し）', async () => {
    const mod = await import('./dispatch')
    mod.openSidebarDispatch()
    const { calls, handlers } = recordingHandlers()
    mod.installSidebarDispatch(handlers)

    dispatch({ t: 'sub:create_result', repo_path: '/p', name: 'w1' })
    dispatch({ t: 'sub:create_result', repo_path: '/p', name: 'w2', error: 'ng' })
    dispatch({ t: 'agents:result', repo_path: '/p', agents: [{}, {}] })

    expect(calls).toEqual(['sub:/p/w1:null', 'sub:/p/w2:ng', 'agents:/p:2:null'])
  })

  it('オブジェクトを分解した面が元の形で受け手に届く', async () => {
    const mod = await import('./dispatch')
    mod.openSidebarDispatch()
    const { calls, handlers } = recordingHandlers()
    mod.installSidebarDispatch(handlers)

    dispatch({
      t: 'agents:result',
      repo_path: '/p',
      agents: [{}, {}, {}],
      error: 'ng',
    })
    dispatch({ t: 'wire:result', payload: { total: 7 } })

    expect(calls).toEqual(['agents:/p:3:ng', 'wire:7'])
  })

  it('設定の確定値は 4 引数の順序どおりに届く（doc 59 P1）', async () => {
    const mod = await import('./dispatch')
    mod.openSidebarDispatch()
    const { calls, handlers } = recordingHandlers()
    mod.installSidebarDispatch(handlers)

    dispatch({
      t: 'settings:result',
      developer_mode: true,
      developer_mode_locked: false,
      default_repo_root: '/Users/x/repos',
      resolved_repo_root: '/Users/x/repos',
      daemon_reachable: true,
      log_level: 'debug',
      idle_timeout_minutes: 10,
      default_agent: 'claude',
      default_model: 'claude-opus-5',
      default_agent_takes_model: true,
    })

    expect(calls).toEqual([
      'settings:true:false:/Users/x/repos:/Users/x/repos:true:debug:10:claude:claude-opus-5:true',
    ])
  })

  it('⚠️ 未設定の path は空文字に潰れる（「未設定」と「空」を受け手で分岐させない）', async () => {
    const mod = await import('./dispatch')
    mod.openSidebarDispatch()
    const { calls, handlers } = recordingHandlers()
    mod.installSidebarDispatch(handlers)

    dispatch({
      t: 'settings:result',
      developer_mode: false,
      developer_mode_locked: true,
      daemon_reachable: false,
      default_agent_takes_model: false,
    })

    expect(calls).toEqual(['settings:false:true:::false::0:::false'])
  })

  it('install 前に届いた分は二重に流れない', async () => {
    const mod = await import('./dispatch')
    mod.openSidebarDispatch()
    dispatch({ t: 'sidebar:error', message: 'once' })

    const { calls, handlers } = recordingHandlers()
    mod.installSidebarDispatch(handlers)
    expect(calls).toEqual(['error:once'])

    mod.installSidebarDispatch(handlers)
    expect(calls).toEqual(['error:once'])
  })
})
