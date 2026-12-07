import { createEffect, createSignal, onCleanup, onSettled, For, Show } from 'solid-js'
import { sendIpc } from './ipc'
import { createLaneCreation, subscribeAgents } from './feedback'
import { sidebar } from './store'
import { agentOptionDetail, agentOptionLabel } from './usage'

type AgentInfo = { name: string; description: string }

export function AddSub(props: { repoPath: string; onClose: () => void; onPendingChange: (pending: boolean) => void }) {
  const [name, setName] = createSignal('')
  const [branch, setBranch] = createSignal('')
  const [agents, setAgents] = createSignal<AgentInfo[]>([])
  const [agent, setAgent] = createSignal<string>('')

  const creation = createLaneCreation(props.repoPath, (message) => {
    if (!window.ipc) throw new Error('接続がありません。しばらくしてから再試行してください。')
    sendIpc(message)
  }, props.onClose)
  createEffect(creation.pending, pending => { props.onPendingChange(pending) })
  onCleanup(() => { creation.dispose(); props.onPendingChange(false) })
  onSettled(() => {
    const unsubscribe = subscribeAgents((p) => {
      if (p.repo_path !== props.repoPath) return
      const list = (p.agents ?? []).filter((a): a is AgentInfo =>
        typeof a === 'object' && a !== null && 'name' in a && typeof a.name === 'string' &&
        'description' in a && typeof a.description === 'string')
      setAgents(list)
      if (list.length > 0 && !agent()) setAgent(list[0]!.name)
    })
    return unsubscribe
    sendIpc({ t: 'agents:fetch', path: props.repoPath })
  })

  const submit = () => {
    const n = name().trim()
    if (!n) return
    const b = branch().trim()
    const s = agent().trim()
    creation.submit({
      name: n,
      branch: b || undefined,
      agent: s || undefined,
    })
  }

  const onKey = (e: KeyboardEvent) => {
    if (e.key === 'Enter') submit()
    else if (e.key === 'Escape' && !creation.pending()) props.onClose()
  }

  return (
    <div class="vp-add-sub-form">
      <input
        class="vp-add-sub-input"
        disabled={creation.pending()}
        placeholder="sub name"
        ref={(el) => queueMicrotask(() => el.focus())}
        onInput={(e) => setName(e.currentTarget.value)}
        onKeyDown={onKey}
      />
      <input
        class="vp-add-sub-input"
        disabled={creation.pending()}
        placeholder="branch (optional)"
        onInput={(e) => setBranch(e.currentTarget.value)}
        onKeyDown={onKey}
      />
      <Show when={agents().length > 1}>
        <select
          class="vp-add-sub-input vp-add-sub-agent"
          value={agent()}
          disabled={creation.pending()}
          onChange={(e) => setAgent(e.currentTarget.value)}
          onKeyDown={onKey}
        >
          <For each={agents()}>
            {(s) => (
              <option
                value={s.name}
                title={[s.description, agentOptionDetail(s.name, sidebar.engine_usage, Date.now())]
                  .filter(Boolean)
                  .join('\n')}
              >
                {agentOptionLabel(s.name, sidebar.engine_usage)}
              </option>
            )}
          </For>
        </select>
      </Show>
      <Show when={creation.error()}><div role="alert" class="vp-operation-error">{creation.error()}</div></Show>
      <div class="vp-add-sub-actions">
        <button disabled={creation.pending()} onClick={props.onClose}>キャンセル</button>
        <button class="primary" disabled={creation.pending() || !name().trim()} onClick={submit}>
          {creation.pending() ? '作成中…' : '作成'}
        </button>
      </div>
    </div>
  )
}
