import { testPath } from './test-utils/paths'
import { afterEach, beforeAll, describe, expect, it } from 'vitest'
import { build } from 'esbuild'
import { solidTestPlugin as solidPlugin, callDom, flushDom, evalDom, clickDom, dispatchDom } from './test-utils/solid'
import { Window, type HTMLElement, type HTMLInputElement } from 'happy-dom'
import { fileURLToPath } from 'node:url'

type Probe = Window & { SETTINGS_ITEMS: { id: string; label: string }[]; sent: unknown[]; vpSettings: { open(): void; handleResult(s: unknown): void; handleUpdateCheckResult(s: unknown): void }; selectLane(lane: string): void; selectDevices(): void; route(): string; dispose(): void }
let bundle: string
const windows: Window[] = []
beforeAll(async () => {
  const result = await build({
    stdin: {
      contents: `
        import { render } from '@solidjs/web';
        import { createComponent } from 'solid-js';
        import { SettingsPanel, SETTINGS_ITEMS, SETTINGS_PANEL_CSS } from './src/sidebar/SettingsPanel';
        import { applySidebarState, emptyState } from './src/sidebar/store';
        import { useRouteSync, currentRoute } from './src/sidebar/route-store';
        window.route = currentRoute;
        window.SETTINGS_ITEMS = SETTINGS_ITEMS;
        window.sent = [];
        window.ipc = { postMessage: m => window.sent.push(JSON.parse(m)) };
        window.selectLane = lane => applySidebarState({ ...emptyState(), active_lane_address: lane });
        window.selectDevices = () => applySidebarState({ ...emptyState(), devices_active: true });
        window.selectLane('vp/root');
        const style = document.createElement('style');
        style.textContent = SETTINGS_PANEL_CSS;
        document.head.append(style);
        // 開閉の SSOT は route（doc 87 §3）。作業の選択で閉じる配線は Shell が useRouteSync で張るので、
        // SettingsPanel 単体の fixture でも同じ配線を張る。
        window.dispose = render(() => { useRouteSync(); return createComponent(SettingsPanel, {}) }, document.getElementById('sidebar-root'));
      `,
      resolveDir: testPath(import.meta.url), loader: 'tsx',
    }, bundle: true, write: false, format: 'iife', platform: 'browser',
    preserveSymlinks: true, plugins: [solidPlugin()], define: { 'process.env.NODE_ENV': '"production"' },
  })
  bundle = result.outputFiles[0].text
})
function fixture() {
  const win = new Window({ settings: { enableJavaScriptEvaluation: true, suppressInsecureJavaScriptEnvironmentWarning: true } }) as Probe
  windows.push(win)
  win.document.body.innerHTML = '<div id="sidebar-root"></div><div id="host"><div id="work"><textarea>draft</textarea></div><div id="already-inert" inert></div></div>'
  evalDom(win, bundle)
  return win
}
const snapshot = { developerMode: false, developerModeLocked: false, defaultRepoRoot: '/repos', resolvedRepoRoot: '/repos', daemonReachable: true, logLevel: 'info', idleTimeoutMinutes: 5, defaultAgent: 'claude', defaultModel: '', defaultAgentTakesModel: true }
const SLOTS = [
  ...['claude', 'codex', 'grok', 'opencode', 'agy', 'muse'].flatMap(engine => [{ engine, mode: 'tui' }, { engine, mode: 'gui' }]),
  { engine: 'shell', mode: 'tui' },
]
const ORDER = ['claude', 'codex', 'grok', 'opencode', 'agy', 'muse', 'shell']
const newPane = (patch: object = {}) => ({ order: ORDER, hidden: [], quick: { engine: 'shell', mode: 'tui' }, quick_default: true, slots: SLOTS, ...patch })
afterEach(async () => { for (const win of windows.splice(0)) await win.happyDOM.abort() })

describe('settings in the main area', () => {
  it('checks now without applying, then offers the confirmed update explicitly', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult(snapshot))
    const panel = win.document.querySelector('.vp-settings-panel')!
    expect(panel.textContent).not.toContain('最新版です')
    const check = [...panel.querySelectorAll('button')].find(b => b.textContent === '今すぐ確認')!
    expect(check).toBeDefined()
    clickDom(check)
    clickDom(check)
    expect(win.sent.filter((m: any) => m.t === 'update:check')).toHaveLength(1)
    expect(panel.textContent).toContain('確認中')
    callDom(win, () => win.vpSettings.handleUpdateCheckResult({ latest_version: '0.99.0', update_available: true }))
    const update = [...panel.querySelectorAll('button')].find(b => b.textContent.includes('0.99.0 に更新'))!
    expect(update).toBeDefined()
    expect(win.sent.filter((m: any) => m.t === 'update:apply')).toHaveLength(0)
    clickDom(update)
    expect(win.sent.at(-1)).toEqual({ t: 'update:apply', version: '0.99.0' })
  })
  it('distinguishes a failed check from latest and allows retry', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult(snapshot))
    const panel = win.document.querySelector('.vp-settings-panel')!
    const check = () => [...panel.querySelectorAll('button')].find(b => b.textContent === '今すぐ確認')!
    expect(check()).toBeDefined()
    clickDom(check())
    callDom(win, () => win.vpSettings.handleUpdateCheckResult({ error: '接続できません' }))
    expect(panel.textContent).toContain('確認できませんでした')
    expect(panel.textContent).not.toContain('最新版です')
    expect(check().disabled).toBe(false)
    clickDom(check())
    callDom(win, () => win.vpSettings.handleUpdateCheckResult({ latest_version: '0.76.0', update_available: false }))
    expect(panel.textContent).toContain('最新版です')
    expect(panel.textContent).not.toContain('確認できませんでした')
  })
  it('opens in host and returns to the same workspace DOM, draft and focus', () => {
    const win = fixture()
    const work = win.document.getElementById('work')!
    const input = win.document.querySelector('textarea')!
    input.focus()
    callDom(win, () => win.vpSettings.open())
    const panel = win.document.querySelector('.vp-settings-panel')!
    expect(panel.closest('#host')).not.toBeNull()
    expect(work.hasAttribute('inert')).toBe(true)
    expect(panel.contains(win.document.activeElement)).toBe(true)
    expect(win.sent).toEqual([{ t: 'settings:fetch' }])
    const back = [...panel.querySelectorAll('button')].find(b => b.textContent.includes('作業に戻る'))!
    expect(back).toBeDefined()
    clickDom(back)
    expect(win.document.querySelector('.vp-settings-panel')).toBeNull()
    expect(win.document.getElementById('work')).toBe(work)
    expect(input.value).toBe('draft')
    expect(win.document.activeElement).toBe(input)
    expect(work.hasAttribute('inert')).toBe(false)
    expect(win.document.getElementById('already-inert')!.hasAttribute('inert')).toBe(true)
  })
  it('ignores a same-lane push, closes on a lane switch and can reopen', () => {
    const win = fixture()
    const input = win.document.querySelector('textarea')!
    input.focus()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.selectLane('vp/root'))
    expect(win.document.querySelector('.vp-settings-panel')).not.toBeNull()
    callDom(win, () => win.selectLane('vp/other'))
    expect(win.document.activeElement).not.toBe(input)
    expect(win.document.querySelector('.vp-settings-panel')).toBeNull()
    expect(win.document.getElementById('work')!.hasAttribute('inert')).toBe(false)
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.selectDevices())
    expect(win.document.querySelector('.vp-settings-panel')).toBeNull()
    callDom(win, () => win.vpSettings.open())
    dispatchDom(win.document, new win.KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))
    expect(win.document.querySelector('.vp-settings-panel')).toBeNull()
  })
  it('opened over Devices, closing settings returns to Devices (the main area still shows the Devices pane)', () => {
    const win = fixture()
    callDom(win, () => win.selectDevices())
    expect(win.route()).toBe('/devices')
    callDom(win, () => win.vpSettings.open())
    expect(win.document.querySelector('.vp-settings-panel')).not.toBeNull()
    dispatchDom(win.document, new win.KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))
    expect(win.document.querySelector('.vp-settings-panel')).toBeNull()
    expect(win.route()).toBe('/devices')
  })
  it('is one flat list: label + control per row, no section headings and no hints (mako 2026-11-07「ミニマムにしよう」)', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult(snapshot))
    const panel = win.document.querySelector('.vp-settings-panel')!
    expect(panel.querySelectorAll('.vp-settings-h, .vp-settings-section, .vp-settings-hint')).toHaveLength(0)
    const labels = Array.from(panel.querySelectorAll('.vp-settings-row > .vp-settings-label')).map(el => el.textContent)
    expect(labels).toEqual(['Add Repo の初期フォルダ', 'hub', 'Creo ID', '新しい lane の既定', '+ メニューとショートカット', 'アイドルとみなす時間', 'ログの詳細度', 'Developer Mode', 'アップデート', 'daemon の再起動'])
  })
  it('the Settings rail index (doc 87 §3) lists exactly the rows, in order, with the same labels', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult(snapshot))
    const rows = Array.from(win.document.querySelectorAll('.vp-settings-row'))
    expect(rows.map(r => r.getAttribute('data-setting'))).toEqual(callDom(win, () => win.SETTINGS_ITEMS.map(i => i.id)))
    expect(rows.map(r => r.querySelector(':scope > .vp-settings-label')!.textContent)).toEqual(callDom(win, () => win.SETTINGS_ITEMS.map(i => i.label)))
  })
  it('keeps existing settings save messages and authoritative result updates', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult(snapshot))
    const input = win.document.querySelector<HTMLInputElement>('#vp-set-reporoot')!
    expect(input.closest('#host')).not.toBeNull()
    input.value = ' /new/repos '
    dispatchDom(input, new win.Event('change', { bubbles: true }))
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', default_repo_root: '/new/repos' })
    callDom(win, () => win.vpSettings.handleResult({ ...snapshot, defaultRepoRoot: '/confirmed' }))
    expect(input.value).toBe('/confirmed')
    clickDom(win.document.querySelector<HTMLElement>('.vp-settings-toggle')!)
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', developer_mode: true })
  })
  it('offers claude/codex/agy/grok as default agents, resets default_model on save, and omits the model selector', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult({ ...snapshot, defaultAgent: 'claude', defaultModel: 'opus', defaultAgentTakesModel: true }))
    const row = win.document.querySelector('[data-setting="default-agent"]')!
    const selects = Array.from(row.querySelectorAll('select'))
    expect(selects).toHaveLength(1)
    const agentSelect = selects[0] as unknown as HTMLInputElement
    expect(agentSelect.id).toBe('vp-set-agent')
    expect(Array.from(selects[0].querySelectorAll('option')).map(o => o.getAttribute('value'))).toEqual(['', 'claude', 'codex', 'agy', 'grok'])
    expect(row.textContent).not.toContain('側で選択')
    expect(row.textContent).not.toContain('engine 既定')

    agentSelect.value = 'agy'
    dispatchDom(agentSelect, new win.Event('change', { bubbles: true }))
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', default_agent: 'agy', default_model: '' })

    agentSelect.value = 'grok'
    dispatchDom(agentSelect, new win.Event('change', { bubbles: true }))
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', default_agent: 'grok', default_model: '' })

    callDom(win, () => win.vpSettings.handleResult({ ...snapshot, defaultAgent: 'grok', defaultModel: '', defaultAgentTakesModel: false }))
    expect(row.querySelectorAll('select')).toHaveLength(1)
    expect(row.textContent).not.toContain('側で選択')

    agentSelect.value = ''
    dispatchDom(agentSelect, new win.Event('change', { bubbles: true }))
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', default_agent: '', default_model: '' })
  })
  it('new-pane: 7 engines × Chat / Console matrix, shell has no Chat, ⌘D marks exactly the quick slot', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult({ ...snapshot, newPane: newPane() }))
    const row = win.document.querySelector('[data-setting="new-pane"]')!
    const rows = Array.from(row.querySelectorAll('tbody tr'))
    expect(rows.map(r => r.querySelector('th')!.textContent)).toEqual(['Claude', 'Codex', 'Grok', 'OpenCode', 'Antigravity', 'Muse', 'Shell'])
    expect(row.querySelectorAll('[data-slot]')).toHaveLength(13)
    expect(rows.at(-1)!.querySelector('[data-slot="shell/gui"]')).toBeNull()
    expect(rows.at(-1)!.textContent).toContain('—')
    expect(row.querySelectorAll('.vp-np-toggle.on')).toHaveLength(13)
    const quickOn = Array.from(row.querySelectorAll('.vp-np-kbd.on')).map(el => el.closest('[data-slot]')!.getAttribute('data-slot'))
    expect(quickOn).toEqual(['shell/tui'])
  })
  it('new-pane: toggling sends the whole hidden list, ⌘D assigns / unassigns independently of visibility', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult({ ...snapshot, newPane: newPane({ hidden: [{ engine: 'codex', mode: 'gui' }] }) }))
    const cell = (slot: string) => win.document.querySelector(`[data-slot="${slot}"]`)!
    expect(cell('codex/gui').querySelector('.vp-np-toggle')!.classList.contains('on')).toBe(false)
    clickDom(cell('shell/tui').querySelector<HTMLElement>('.vp-np-toggle')!)
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', seq: 1, new_pane_hidden: [{ engine: 'codex', mode: 'gui' }, { engine: 'shell', mode: 'tui' }] })
    clickDom(cell('codex/gui').querySelector<HTMLElement>('.vp-np-toggle')!)
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', seq: 2, new_pane_hidden: [{ engine: 'shell', mode: 'tui' }] })
    clickDom(cell('codex/gui').querySelector<HTMLElement>('.vp-np-kbd')!)
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', seq: 3, quick_pane: { engine: 'codex', mode: 'gui' } })
    clickDom(cell('codex/gui').querySelector<HTMLElement>('.vp-np-kbd')!)
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', seq: 4, quick_pane: 'none' })
    callDom(win, () => win.vpSettings.handleResult({ ...snapshot, newPane: newPane({ quick: null, quick_default: false }) }))
    expect(win.document.querySelectorAll('.vp-np-kbd.on')).toHaveLength(0)
  })
  it('new-pane: rows follow the daemon order and ↑ / ↓ send the whole new order (ends are disabled)', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult({ ...snapshot, newPane: newPane({ order: ['shell', ...ORDER.filter(e => e !== 'shell')] }) }))
    const rows = () => Array.from(win.document.querySelectorAll('[data-setting="new-pane"] tbody tr'))
    expect(rows().map(r => r.getAttribute('data-engine'))).toEqual(['shell', 'claude', 'codex', 'grok', 'opencode', 'agy', 'muse'])
    const disabled = (row: number, which: 0 | 1) => rows().at(row)!.querySelectorAll('.vp-np-arrow')[which].hasAttribute('disabled')
    expect(disabled(0, 0)).toBe(true)
    expect(disabled(-1, 1)).toBe(true)
    expect(disabled(1, 0)).toBe(false)
    expect(disabled(0, 1)).toBe(false)
    clickDom(rows()[1].querySelectorAll<HTMLElement>('.vp-np-arrow')[0])
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', seq: 1, new_pane_order: ['claude', 'shell', 'codex', 'grok', 'opencode', 'agy', 'muse'] })
    expect(rows().map(r => r.getAttribute('data-engine'))).toEqual(['claude', 'shell', 'codex', 'grok', 'opencode', 'agy', 'muse'])
    // 応答待ち（handleResult 未到着）のまま連続クリックしても前の移動を失わず積み上がる
    clickDom(rows()[2].querySelectorAll<HTMLElement>('.vp-np-arrow')[0])
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', seq: 2, new_pane_order: ['claude', 'codex', 'shell', 'grok', 'opencode', 'agy', 'muse'] })
    clickDom(rows()[1].querySelectorAll<HTMLElement>('.vp-np-arrow')[0])
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', seq: 3, new_pane_order: ['codex', 'claude', 'shell', 'grok', 'opencode', 'agy', 'muse'] })
  })
  it('new-pane: rapid consecutive toggles before settings:result arrives accumulate without dropping earlier clicks', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult({ ...snapshot, newPane: newPane() }))
    const cell = (slot: string) => win.document.querySelector(`[data-slot="${slot}"]`)!
    clickDom(cell('claude/tui').querySelector<HTMLElement>('.vp-np-toggle')!)
    clickDom(cell('codex/gui').querySelector<HTMLElement>('.vp-np-toggle')!)
    expect(win.sent.at(-1)).toEqual({
      t: 'settings:save',
      seq: 2,
      new_pane_hidden: [
        { engine: 'claude', mode: 'tui' },
        { engine: 'codex', mode: 'gui' },
      ],
    })
    expect(cell('claude/tui').querySelector('.vp-np-toggle')!.classList.contains('on')).toBe(false)
    expect(cell('codex/gui').querySelector('.vp-np-toggle')!.classList.contains('on')).toBe(false)
    clickDom(cell('claude/gui').querySelector<HTMLElement>('.vp-np-kbd')!)
    expect(cell('claude/gui').querySelector('.vp-np-kbd')!.classList.contains('on')).toBe(true)
    clickDom(cell('claude/gui').querySelector<HTMLElement>('.vp-np-kbd')!)
    expect(win.sent.at(-1)).toEqual({ t: 'settings:save', seq: 4, quick_pane: 'none' })
    expect(win.document.querySelectorAll('.vp-np-kbd.on')).toHaveLength(0)
  })
  it('new-pane: late settings:result from an earlier save does not revert a newer click or drop it from subsequent saves', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult({ ...snapshot, seq: 0, newPane: newPane() }))
    const cell = (slot: string) => win.document.querySelector(`[data-slot="${slot}"]`)!
    // 操作 A (seq=1): claude/tui を隠す
    clickDom(cell('claude/tui').querySelector<HTMLElement>('.vp-np-toggle')!)
    // 保存応答前にフォルダ選択が完了（confirmed_seq=0 の古い newPane キャッシュ付き）しても、repoRoot だけ反映して操作 A を失わない
    callDom(win, () => win.vpSettings.handleResult({
      ...snapshot,
      defaultRepoRoot: '/picked/repos',
      seq: 0,
      newPane: newPane({ hidden: [] }),
    }))
    expect((win.document.getElementById('vp-set-reporoot') as HTMLInputElement).value).toBe('/picked/repos')
    expect(cell('claude/tui').querySelector('.vp-np-toggle')!.classList.contains('on')).toBe(false)
    // 操作 B (seq=2): 応答 A 到着前に codex/gui を隠す
    clickDom(cell('codex/gui').querySelector<HTMLElement>('.vp-np-toggle')!)
    // 応答 A (seq=1 < latest 2) が遅れて到着しても、操作 B の codex/gui 非表示を巻き戻さない
    callDom(win, () => win.vpSettings.handleResult({
      ...snapshot,
      seq: 1,
      newPane: newPane({ hidden: [{ engine: 'claude', mode: 'tui' }] }),
    }))
    expect(cell('codex/gui').querySelector('.vp-np-toggle')!.classList.contains('on')).toBe(false)
    // さらに操作 C (seq=3): grok/gui を隠した時、A・B・C の 3 件すべてが保存 payload に残る
    clickDom(cell('grok/gui').querySelector<HTMLElement>('.vp-np-toggle')!)
    expect(win.sent.at(-1)).toEqual({
      t: 'settings:save',
      seq: 3,
      new_pane_hidden: [
        { engine: 'claude', mode: 'tui' },
        { engine: 'codex', mode: 'gui' },
        { engine: 'grok', mode: 'gui' },
      ],
    })
    // 最終応答 C (seq=3) は確定値として反映される
    callDom(win, () => win.vpSettings.handleResult({
      ...snapshot,
      seq: 3,
      newPane: newPane({
        hidden: [
          { engine: 'claude', mode: 'tui' },
          { engine: 'codex', mode: 'gui' },
          { engine: 'grok', mode: 'gui' },
        ],
      }),
    }))
    expect(cell('grok/gui').querySelector('.vp-np-toggle')!.classList.contains('on')).toBe(false)
  })
  it('new-pane falls back to a status line when the daemon is away or too old', () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    callDom(win, () => win.vpSettings.handleResult({ ...snapshot, daemonReachable: false, newPane: null }))
    const row = () => win.document.querySelector('[data-setting="new-pane"]')!
    expect(row().textContent).toContain('daemon 未接続')
    expect(row().querySelector('table')).toBeNull()
    callDom(win, () => win.vpSettings.handleResult({ ...snapshot }))
    expect(row().querySelector('table')).toBeNull()
    expect(row().textContent).toContain('daemon')
  })
  it('restores inert state for new panes and cleans up on unmount', async () => {
    const win = fixture()
    callDom(win, () => win.vpSettings.open())
    const iconRetry = win.setTimeout(() => {}, 60_000)
    const pane = win.document.createElement('div')
    const shielded = new Promise<void>(resolve => {
      const observer = new win.MutationObserver(() => { observer.disconnect(); resolve() })
      observer.observe(pane, { attributes: true, attributeFilter: ['inert'] })
    })
    win.document.getElementById('host')!.append(pane)
    await shielded
    expect(pane.hasAttribute('inert')).toBe(true)
    win.clearTimeout(iconRetry)
    callDom(win, () => win.dispose())
    expect(pane.hasAttribute('inert')).toBe(false)
    expect(win.document.querySelector('.vp-settings-panel')).toBeNull()
    expect(win.vpSettings).toBeUndefined()
  })
})
