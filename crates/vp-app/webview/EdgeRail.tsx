import { render } from '@solidjs/web'
import { createSignal, For, Show } from 'solid-js'
import type { JSX } from '@solidjs/web'
import { CreoIcon } from '@chronista-club/creo-ui-icons-web'
import {
  isMyResponse,
  nextRequestId,
  type BusRequestId,
  type AgentsDetail,
} from './console'
import { newPaneChoices } from './lane-panes'
import {
  isMacPlatform,
  normalizeNewPanePrefs,
  quickShortcutLabel,
  type NewPanePrefs,
} from './new-pane-prefs'
import { agentIcon } from './src/sidebar/lane'
import type { IconName } from '@chronista-club/creo-ui-icons-web'
import {
  EDGE_RESIDENT_REGISTRY,
  edgeResidentsInRailOrder,
  type SolidEdgeResidentId,
} from './edge-residents'

export type StowedPane = {
  id: string
  kind: 'term' | 'chat' | 'board' | 'code'
  label: string
  session?: number
  agent?: string
}

export function stowedIconOf(p: StowedPane): IconName {
  if (p.kind === 'board') return 'ph:compass'
  if (p.kind === 'code') return 'ph:code'
  return (p.agent && agentIcon(p.agent, false)) || (p.kind === 'chat' ? 'ph:chat-circle' : 'ph:terminal-window')
}

type RailStand = { name: string; label?: string; chat_capable?: boolean }

export interface EdgeRailApi {
  setLane(addr: string | null): void
}

export function mountEdgeRail(
  railRoot: HTMLElement,
  hostOf: (id: string) => HTMLElement | null,
): EdgeRailApi {
  const [lane, setLaneSignal] = createSignal<string | null>(null)
  const [prCounts, setPrCounts] = createSignal<Map<string, { count: number; available: boolean }>>(
    new Map(),
  )
  document.addEventListener('vp:lane-prs-count', (e) => {
    const d = (e as CustomEvent<{ lane: string; count: number; available: boolean }>).detail
    if (!d?.lane) return
    setPrCounts((prev) => new Map(prev).set(d.lane, { count: d.count, available: d.available }))
  })
  const prInfo = () => {
    const l = lane()
    return l ? prCounts().get(l) : undefined
  }
  const PrButton = () => (
    <Show when={prInfo()?.available !== false}>
      <button
        type="button"
        class="rail-btn rail-pr"
        data-label={
          prInfo() ? `Pull Requests — open ${prInfo()!.count} 件` : 'Pull Requests — この repo の open PR'
        }
        onClick={() =>
          document.dispatchEvent(
            new CustomEvent('vp:right-sidebar-reveal', { detail: { section: 'prs' } }),
          )
        }
      >
        <CreoIcon name="ph:git-pull-request" size={14} />
        <Show when={(prInfo()?.count ?? 0) > 0}>
          <span class="rail-pr-count">{prInfo()!.count}</span>
        </Show>
      </button>
    </Show>
  )
  const [stowed, setStowed] = createSignal<StowedPane[]>([])
  const [badges, setBadges] = createSignal<Set<string>>(new Set())
  document.addEventListener('vp:stowed-panes', (e) => {
    const d = (e as CustomEvent<{ lane: string; panes: StowedPane[] }>).detail
    if (!d || d.lane !== lane()) return
    setStowed(d.panes ?? [])
    const alive = new Set(d.panes.map((p) => p.id))
    setBadges((prev) => new Set<string>([...prev].filter((id) => alive.has(id))))
  })
  document.addEventListener('vp:pane-activity', (e) => {
    const d = (e as CustomEvent<{ lane: string; id: string }>).detail
    if (!d || d.lane !== lane()) return
    if (!stowed().some((p) => p.id === d.id)) return
    setBadges((prev) => new Set<string>([...prev, d.id]))
  })
  const unstow = (id: string): void => {
    const addr = lane()
    if (!addr) return
    document.dispatchEvent(new CustomEvent('vp:pane-unstow', { detail: { lane: addr, id } }))
  }
  const Stowed = () => (
    <For each={stowed()}>
      {(p) => (
        <button
          type="button"
          class={["rail-btn rail-stowed", { 'has-badge': badges().has(p.id) }]}

          data-label={`${p.label} — 中央に戻す`}
          onClick={() => unstow(p.id)}
        >
          <CreoIcon name={stowedIconOf(p)} size={14} />
          <span class="rail-stowed-badge" />
        </button>
      )}
    </For>
  )
  const [menu, setMenu] = createSignal<{ agents: RailStand[]; prefs: NewPanePrefs } | null>(null)
  const [menuPos, setMenuPos] = createSignal<{ x: number; y: number }>({ x: 0, y: 0 })
  let menuReq: BusRequestId | null = null

  const sendIpc = (payload: Record<string, unknown>): void => {
    const ipc = (window as unknown as { ipc?: { postMessage(m: string): void } }).ipc
    ipc?.postMessage(JSON.stringify(payload))
  }

  const toggleMenu = (btn: HTMLElement): void => {
    if (menu()) {
      setMenu(null)
      return
    }
    const addr = lane()
    if (!addr) return
    const rect = btn.getBoundingClientRect()
    setMenuPos({ x: rect.left - 8, y: rect.top })
    menuReq = nextRequestId('rail-new')
    sendIpc({ t: 'conversation:agents_fetch', lane: addr, req: menuReq })
  }

  const createPane = (engine: string, mode: 'tui' | 'gui'): void => {
    const addr = lane()
    setMenu(null)
    if (!addr) return
    sendIpc({ t: 'console:new_session', lane: addr, engine, mode })
  }

  document.addEventListener('vp:conversation-agents', (e) => {
    const d = (e as CustomEvent<AgentsDetail<RailStand>>).detail
    if (!isMyResponse(menuReq, d?.req)) return
    menuReq = null
    // 設定は同じ応答で届く（押した瞬間の実効値）。旧 daemon なら既定 = 全枠 + shell · Console。
    setMenu({ agents: d?.agents ?? [], prefs: normalizeNewPanePrefs(d?.newPane) })
  })

  document.addEventListener('click', (ev) => {
    const target = ev.target as HTMLElement | null
    if (menu() && !target?.closest('.er-menu, .rail-new')) setMenu(null)
  })

  const Rail = () => (
    <>
      <button
        type="button"
        class="rail-btn rail-new"
        data-label="New — Engine と Mode を選んで新しいコンソール"
        onClick={(ev) => toggleMenu(ev.currentTarget as HTMLElement)}
      >
        <CreoIcon name="ph:plus" size={15} />
      </button>
      <Show when={menu()}>
        {(m) => (
          <div
            class="er-menu"
            style={{ left: `${menuPos().x}px`, top: `${menuPos().y}px` }}
          >
            <For
              each={newPaneChoices(m().agents, m().prefs)}
              fallback={<div class="er-empty">engine なし</div>}
            >
              {(nc) => (
                <button
                  type="button"
                  class="er-row"
                  onClick={() => createPane(nc.engine, nc.mode)}
                >
                  <CreoIcon
                    name={nc.mode === 'gui' ? 'ph:chat-circle' : 'ph:terminal-window'}
                    size={11}
                  />
                  {nc.engineLabel} · {nc.mode === 'gui' ? 'Chat' : 'Console'}
                  <Show when={nc.quick}>
                    <span class="er-kbd">{quickShortcutLabel(isMacPlatform())}</span>
                  </Show>
                </button>
              )}
            </For>
          </div>
        )}
      </Show>
    </>
  )

  const views: Record<SolidEdgeResidentId, () => JSX.Element> = {
    new: Rail,
    stowed: Stowed,
    prs: PrButton,
  }
  for (const r of edgeResidentsInRailOrder(EDGE_RESIDENT_REGISTRY)) {
    if (r.content !== 'solid') continue
    const host = hostOf(r.hostId)
    if (!host) {
      console.warn(`[edge-rail] 住人 ${r.id} の host #${r.hostId} が見つかりません — 描画をスキップ`)
      continue
    }
    render(views[r.id], host)
  }

  return {
    setLane(addr) {
      setLaneSignal(addr)
      setMenu(null)
      setStowed([])
      setBadges(new Set<string>())
      // lane-panes が先に流した一覧は lane 不一致で捨てているので、順序に依存せずこちらから要求する。
      if (addr) document.dispatchEvent(new CustomEvent('vp:stowed-panes-demand', { detail: { lane: addr } }))
      railRoot.style.display = addr ? '' : 'none'
    },
  }
}

export const EDGE_RAIL_CSS = `
.er-menu{ position:fixed; z-index:1000; min-width:230px; padding:4px;
  transform:translateX(-100%);
  background:var(--color-surface-surface); border:1px solid var(--color-surface-border-subtle);
  border-radius:8px; box-shadow:0 8px 24px rgba(0,0,0,.35); -webkit-app-region:no-drag;
  font-family:var(--vp-font-sans),var(--typography-family-sans); }
.er-row{ display:flex; align-items:center; gap:6px; width:100%; text-align:left;
  padding:5px 8px; border:0; border-radius:6px; background:transparent; cursor:pointer;
  color:var(--color-text-primary);
  font-family:var(--vp-font-mono),var(--typography-family-mono); font-size:10.5px; line-height:1.6; }
.er-row:hover{ background:var(--color-surface-bg-emphasis); }
.er-kbd{ margin-left:auto; padding:0 5px; border-radius:4px; border:1px solid var(--color-surface-border-subtle);
  color:var(--color-text-secondary); font-size:9.5px; line-height:1.5; }
.er-empty{ padding:6px 8px; color:var(--color-text-secondary); font-size:10.5px; }
`
