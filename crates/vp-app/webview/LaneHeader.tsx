import {
  LEAD_DISPLAY_NAME,
  isLeadLaneName,
  repoOfAddress,
  subNameOfAddress,
} from './lane-address'
import { Portal, render } from '@solidjs/web'
import { createMemo, createSignal, For, Show } from 'solid-js'
import { CreoIcon } from '@chronista-club/creo-ui-icons-web'
import {
  sessionListOf,
  type VpConsole,
  type LaneHeaderState,
  type ConversationSession,
} from './console'
import { copyText } from './clipboard'
import { createFlip } from './src/sidebar/flip-signal'

export function tildify(path: string): string {
  return path.replace(/^\/(?:Users|home)\/[^/]+(?=\/|$)/, '~')
}

export function middleEllipsis(s: string, maxLen = 42): string {
  if (s.length <= maxLen) return s
  const tail = Math.ceil((maxLen - 1) * 0.6)
  const head = maxLen - 1 - tail
  return `${s.slice(0, head)}…${s.slice(s.length - tail)}`
}

export function laneShortName(addr: string): string {
  return subNameOfAddress(addr) ?? LEAD_DISPLAY_NAME
}

export type LaneIdentity = {
  repo: string
  lane: string
  isLead: boolean
}

export function laneIdentityOf(addr: string, name?: string | null): LaneIdentity {
  const repo = repoOfAddress(addr).trim()
  const rawName = name?.trim()
  const lane = rawName
    ? isLeadLaneName(rawName)
      ? LEAD_DISPLAY_NAME
      : rawName
    : laneShortName(addr)
  return { repo, lane, isLead: isLeadLaneName(lane) }
}

export function sessionChipPrefix(agent: string | null | undefined): string {
  switch (agent) {
    case 'claude':
    case 'hd':
      return 'cc'
    case 'codex':
      return 'cdx'
    case 'grok':
      return 'grok'
    case 'opencode':
      return 'oc'
    case 'muse':
      return 'muse'
    case 'agy':
      return 'agy'
    default:
      return 'sid'
  }
}

export type RootPickerItem = {
  key: number
  label: string
  isRoot: boolean
  /** 切替不可（resume を持たない session）。判定は chip prefix `sid` を代理指標にしている。 */
  disabled: boolean
}

export function rootPickerItems(sessions: ConversationSession[]): RootPickerItem[] {
  return sessions.map((s) => ({
    key: s.key,
    label: `${sessionChipPrefix(s.agent)}:${s.engine_session_id ? s.engine_session_id.slice(0, 8) : '新品'}`,
    isRoot: s.root === true,
    disabled: sessionChipPrefix(s.agent) === 'sid',
  }))
}

export type HeaderLaneCtx = {
  addr: string
  name: string | null
  cwd: string | null
  branch: string | null
  chat: boolean
  /** active engine の session id。tui は ConversationEvent が流れないので、この供給が無いと chip が出ない。 */
  sessionId: string | null
  agent: string | null
}

export type LaneHeaderApi = {
  setLane(ctx: HeaderLaneCtx | null): void
}

export function mountLaneHeader(mount: HTMLElement, vpConsole: VpConsole): LaneHeaderApi {
  const [ctx, setCtx] = createSignal<HeaderLaneCtx | null>(null)
  const [summary, setSummary] = createSignal<LaneHeaderState>({})
  const [copiedKey, setCopiedKey] = createSignal<string | null>(null)
  let copiedTimer: number | undefined

  const copy = (key: string, text: string): void => {
    copyText(text)
    setCopiedKey(key)
    if (copiedTimer) clearTimeout(copiedTimer)
    copiedTimer = window.setTimeout(() => setCopiedKey(null), 900)
  }

  const [pickerOpen, setPickerOpen] = createSignal(false)
  const [pickerPos, setPickerPos] = createSignal<{ x: number; y: number }>({ x: 0, y: 0 })
  const [sessions, setSessions] = createSignal<ConversationSession[]>([])

  const sendIpc = (payload: Record<string, unknown>): void => {
    const ipc = (window as unknown as { ipc?: { postMessage(m: string): void } }).ipc
    ipc?.postMessage(JSON.stringify(payload))
  }

  const openPicker = (chip: HTMLElement): void => {
    const lane = ctx()?.addr
    if (!lane) return
    const rect = chip.getBoundingClientRect()
    setPickerPos({ x: rect.left, y: rect.bottom + 4 })
    setPickerOpen(true)
    setSessions(sessionListOf(lane))
  }

  const switchRoot = (key: number): void => {
    const lane = ctx()?.addr
    setPickerOpen(false)
    if (!lane) return
    sendIpc({ t: 'console:switch_root', lane, session: key })
  }

  document.addEventListener('click', (ev) => {
    const target = ev.target as HTMLElement | null
    if (pickerOpen() && !target?.closest('.eh-root-picker, .eh-session')) {
      setPickerOpen(false)
    }
  })

  document.addEventListener('vp:conversation-sessions', (e) => {
    const d = (e as CustomEvent<{ lane: string; sessions?: ConversationSession[] }>).detail
    if (d?.lane && d.lane === ctx()?.addr) setSessions(d.sessions ?? [])
  })
  document.addEventListener('vp:lane-header', (e) => {
    const d = (e as CustomEvent<{ lane: string }>).detail
    if (d?.lane && d.lane === ctx()?.addr) setSummary(vpConsole.headerState(d.lane))
  })

  const Header = () => {
    const laneFlipping = createFlip(() => ctx()?.addr ?? null)
    return (
    <div class={["eh-root", { 'eh-empty': !ctx() }]} >
      <Show when={ctx()}>
        {(c) => {
          const identity = createMemo(() => laneIdentityOf(c().addr, c().name))
          return (
          <>
            <span
              class={["eh-chip eh-lane", { 'is-flipping': laneFlipping(), 'is-solo': !identity().repo }]}
              title={c().addr}
            >
              <span class="eh-lane-icon" aria-hidden="true">
                <CreoIcon name={identity().repo ? 'ph:folder-simple' : 'ph:record'} size={13} />
              </span>
              <Show when={identity().repo}>
                {(repo) => (
                  <>
                    <span class="eh-lane-repo">{repo()}</span>
                    <span class="eh-lane-sep" aria-hidden="true">/</span>
                  </>
                )}
              </Show>
              <span class={["eh-lane-name", { 'is-lead': identity().isLead }]}>
                {identity().lane}
              </span>
            </span>
            <Show when={c().cwd}>
              <button
                type="button"
                class={["eh-chip eh-cwd", { copied: copiedKey() === 'cwd' }]}

                title={`${c().cwd}（click で full path を copy）`}
                onClick={() => copy('cwd', c().cwd!)}
              >
                {middleEllipsis(tildify(c().cwd!))}
              </button>
            </Show>
            <Show when={c().branch}>
              <span class="eh-chip eh-branch" title="git branch">
                <CreoIcon name="ph:git-branch" size={12} />
                {c().branch}
              </span>
            </Show>
            <Show when={summary().sessionId ?? c().sessionId}>
              {(sid) => (
                <button
                  type="button"
                  class="eh-chip eh-session"
                  title={`${sessionChipPrefix(c().agent)} session ${sid()}（click で Root 切替）`}
                  onClick={(ev) => {
                    if (pickerOpen()) setPickerOpen(false)
                    else openPicker(ev.currentTarget as HTMLElement)
                  }}
                >
                  {sessionChipPrefix(c().agent)}:{sid().slice(0, 8)}
                  <CreoIcon name="ph:caret-down" size={10} class="eh-session-caret" />
                </button>
              )}
            </Show>
            {/* header の clipping の外へ出し、lane 内に留めて pane / gallery の
                非表示を継承する（doc 39 §9）。 */}
            <Show when={pickerOpen()}>
              <Portal mount={mount.parentElement ?? document.body}>
                <div
                  class="eh-root-picker"
                  style={{ left: `${pickerPos().x}px`, top: `${pickerPos().y}px` }}
                >
                  <div class="eh-rp-title">Root agent</div>
                  <For
                    each={rootPickerItems(sessions())}
                    fallback={<div class="eh-rp-empty">読み込み中…</div>}
                  >
                    {(item) => (
                      <button
                        type="button"
                        class={["eh-rp-row", { 'eh-rp-root': item.isRoot, 'eh-rp-disabled': item.disabled }]}

                        title={
                          item.isRoot
                            ? '今の slot（root）'
                            : item.disabled
                              ? 'この session は resume を持たないため root に切替不可'
                              : 'この session を root にする（slot を resume で張り替え）'
                        }
                        onClick={() => {
                          if (item.disabled) return
                          if (item.isRoot) setPickerOpen(false)
                          else switchRoot(item.key)
                        }}
                      >
                        <CreoIcon
                          name={item.isRoot ? 'ph:circle-fill' : 'ph:circle'}
                          size={9}
                        />
                        {item.label}
                        <span class="eh-rp-key">#{item.key}</span>
                        <Show when={item.isRoot}>
                          <span class="eh-rp-now">今の slot</span>
                        </Show>
                      </button>
                    )}
                  </For>
                  <div class="eh-rp-divider" />
                  <Show when={summary().sessionId ?? c().sessionId}>
                    {(sid) => (
                      <button
                        type="button"
                        class="eh-rp-row"
                        onClick={() => {
                          copy('sid', sid())
                          setPickerOpen(false)
                        }}
                      >
                        <CreoIcon name="ph:copy" size={11} />
                        今の id を copy
                      </button>
                    )}
                  </Show>
                </div>
              </Portal>
            </Show>
          </>
          )
        }}
      </Show>
    </div>
    )
  }

  render(() => <Header />, mount)

  return {
    setLane(next) {
      setCtx(next)
      setSummary(next ? vpConsole.headerState(next.addr) : {})
      setPickerOpen(false)
      setSessions(next ? sessionListOf(next.addr) : [])
      // lane 文脈がある時だけ #pane-lane に .lane-header-active を付けて grid の track を開く。
      // 無いと strip は #lane-header の overflow:hidden で高さ 0 のまま見えない。
      document
        .getElementById('pane-lane')
        ?.classList.toggle('lane-header-active', !!next)
    },
  }
}

export const LANE_HEADER_CSS = `
/* Conversation の名札（pane 上段）。素性だけを載せる 1 行 — 高さ・地色・境界は Pane 共通の
   名札 token（main_area.rs の --vp-nameplate-*）を参照し、.pane-header と同一の見えにする。
   strip 自体は window drag 面、chip / button は no-drag（.pane-header と同じ規約）。 */
#lane-header .eh-root{ display:flex; align-items:center; gap:6px;
  height:var(--vp-nameplate-h); padding:0 var(--vp-nameplate-pad-x);
  font-size:var(--vp-nameplate-font-size); background:var(--vp-nameplate-bg);
  border-bottom:var(--vp-nameplate-border);
  color:var(--color-text-secondary);
  font-family:var(--vp-font-sans),var(--typography-family-sans); font-weight:300;
  user-select:none; -webkit-app-region:drag; overflow:hidden; white-space:nowrap; }
#lane-header .eh-chip{ -webkit-app-region:no-drag; display:inline-flex; align-items:center; gap:4px;
  flex:none; padding:1px 8px; border-radius:9999px; background:transparent;
  border:1px solid var(--color-surface-border-subtle); color:var(--color-text-secondary);
  font:inherit; line-height:1.6; max-width:36ch; overflow:hidden; text-overflow:ellipsis; }
#lane-header button.eh-chip{ cursor:pointer; }
#lane-header button.eh-chip:hover{ background:var(--color-surface-bg-emphasis); color:var(--color-text-primary); }
#lane-header .eh-chip.copied{ border-color:var(--color-brand-primary); color:var(--color-text-primary); }
#lane-header .eh-lane{ color:var(--color-text-primary); border-color:transparent; border-radius:0;
  padding:1px 4px 1px 0; margin-right:2px; gap:0; max-width:none; }
#lane-header .eh-lane-icon{ flex:0 0 auto; display:inline-flex; align-items:center; margin-right:6px;
  color:color-mix(in srgb,var(--color-brand-primary) 72%,var(--color-text-secondary)); }
#lane-header .eh-lane-repo{ flex:0 0 auto; color:var(--color-text-primary); font-weight:600;
  letter-spacing:-0.01em; white-space:nowrap; }
#lane-header .eh-lane-sep{ flex:0 0 auto; margin:0 5px; color:var(--color-text-tertiary);
  opacity:0.55; font-weight:300; white-space:nowrap; }
#lane-header .eh-lane-name{ display:block; flex:0 1 auto; min-width:0; max-width:24ch;
  overflow:hidden; text-overflow:ellipsis; white-space:nowrap;
  color:var(--color-text-primary); font-weight:400; }
#lane-header .eh-lane-name.is-lead{ color:var(--color-text-secondary); font-weight:400; }
#lane-header .eh-lane.is-solo .eh-lane-name{ color:var(--color-text-primary); font-weight:500; }
/* ④ lane が替わった瞬間の 3D Prism Flip（flip-signal.ts）。名簿の状態バッジと同じ回転を横長の chip 用に浅く */
#lane-header .eh-lane.is-flipping{ animation:eh-lane-prism-flip 460ms cubic-bezier(.34,1.56,.64,1); }
@keyframes eh-lane-prism-flip{
  0%{ transform:perspective(240px) rotateX(0deg) scale(1); }
  45%{ transform:perspective(240px) rotateX(180deg) scale(1.06); }
  100%{ transform:perspective(240px) rotateX(360deg) scale(1); } }
@media (prefers-reduced-motion:reduce){ #lane-header .eh-lane.is-flipping{ animation:none; } }
#lane-header .eh-cwd, #lane-header .eh-session{
  font-family:var(--vp-font-mono),var(--typography-family-mono); font-size:10.5px; }
/* Root picker は Portal で header の clipping から出し、popup 自身を CSS の基点にする。 */
#lane-header .eh-session-caret{ opacity:.6; margin-left:2px; }
.eh-root-picker{ position:fixed; z-index:1000; min-width:230px; padding:4px;
  background:var(--color-surface-surface); border:1px solid var(--color-surface-border-subtle);
  border-radius:8px; box-shadow:0 8px 24px rgba(0,0,0,.35); -webkit-app-region:no-drag;
  user-select:none; white-space:nowrap;
  font-family:var(--vp-font-sans),var(--typography-family-sans); }
.eh-root-picker .eh-rp-title{ padding:4px 8px 2px; color:var(--color-text-secondary); font-size:10.5px; }
.eh-root-picker .eh-rp-row{ display:flex; align-items:center; gap:6px; width:100%; text-align:left;
  padding:5px 8px; border:0; border-radius:6px; background:transparent; cursor:pointer;
  color:var(--color-text-primary);
  font-family:var(--vp-font-mono),var(--typography-family-mono); font-size:10.5px; line-height:1.6; }
.eh-root-picker .eh-rp-row:hover{ background:var(--color-surface-bg-emphasis); }
.eh-root-picker .eh-rp-key{ color:var(--color-text-secondary); }
.eh-root-picker .eh-rp-row.eh-rp-root{ color:var(--color-brand-primary); }
.eh-root-picker .eh-rp-row.eh-rp-disabled{ opacity:.45; cursor:default; }
.eh-root-picker .eh-rp-row.eh-rp-disabled:hover{ background:transparent; }
.eh-root-picker .eh-rp-now{ margin-left:auto; color:var(--color-text-secondary); font-size:10px; }
.eh-root-picker .eh-rp-divider{ height:1px; margin:4px 6px; background:var(--color-surface-border-subtle); }
.eh-root-picker .eh-rp-empty{ padding:6px 8px; color:var(--color-text-secondary); font-size:10.5px; }
/* + New の CSS（.eh-new / .eh-new-menu）は edge rail への移設に伴い撤去（EdgeRail.tsx の
   EDGE_RAIL_CSS が後継、doc 56 prototype 2026-07-30）。 */
`
