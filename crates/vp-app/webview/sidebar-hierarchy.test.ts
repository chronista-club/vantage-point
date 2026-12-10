import { testPath } from './test-utils/paths'
import { afterEach, beforeAll, expect, it } from 'vitest'
import { build } from 'esbuild'
import { solidTestPlugin as solidPlugin, callDom, flushDom, evalDom, clickDom, dispatchDom } from './test-utils/solid'
import { Window } from 'happy-dom'
import { fileURLToPath } from 'node:url'

let bundle: string
const windows: Window[] = []
beforeAll(async () => {
  const result = await build({ stdin: { contents: `
    import { render } from '@solidjs/web';
    import { createComponent } from 'solid-js';
    import { Shell } from './src/sidebar/Shell';
    import { installConsole } from './console';
    import { runCaptureMode, runQuickPane, runRestart } from './src/sidebar/actions/handlers';
    import { applySidebarState, emptyState } from './src/sidebar/store';
    window.sent = [];
    window.ipc = { postMessage: m => window.sent.push(JSON.parse(m)) };
    const lane = (name, flow_state) => ({ address: { repo: 'project', name, key: 'project/' + name }, state: 'running', agent: 'codex', pid: 42, cwd: '/project', branch: 'wip/' + name, flow_state, sub_status: null, sessions: null });
    const base = { ...emptyState(), processes: [{ path: '/project', name: 'Project', state: 'running', expanded: true }], lanes_by_repo: { '/project': [lane('main', 'working'), lane('one', 'working'), lane('two', 'awaiting_user')] }, active_lane_address: 'project/main' };
    window.setRepo = patch => applySidebarState({ ...base, processes: [{ ...base.processes[0], ...patch }] });
    window.setRepo({});
    window.setState = patch => applySidebarState({ ...base, ...patch, processes: patch.processes ? patch.processes.map(p => ({ ...base.processes[0], ...p })) : base.processes });
    window.setResponse = (timestamp) => applySidebarState({ ...base, lanes_by_repo: { '/project': [{ ...base.lanes_by_repo['/project'][0], sessions: { root: 1, focused: 1, sessions: [{key: 1, agent:'codex', last_response_at: timestamp}, {key:2, agent:'codex', last_response_at: timestamp}] } }] } });
    window.con = installConsole();
    window.capture = runCaptureMode;
    window.restart = runRestart;
    window.quick = runQuickPane;
    window.setNewPane = new_pane => applySidebarState({ ...base, activity: { ...base.activity, new_pane } });
    window.dispose = render(() => createComponent(Shell, {}), document.getElementById('sidebar-root'));
  `, loader: 'tsx', resolveDir: testPath(import.meta.url) }, bundle: true, write: false, format: 'iife', platform: 'browser', preserveSymlinks: true, plugins: [solidPlugin()], define: { 'process.env.NODE_ENV': '"production"' } })
  bundle = result.outputFiles[0].text
})
function fixture() {
  const win = new Window({ settings: { enableJavaScriptEvaluation: true, suppressInsecureJavaScriptEnvironmentWarning: true } }) as Window & { sent: any[]; setRepo(patch: object): void; setState(patch: object): void; dispose(): void; capture(): void; setResponse(timestamp: number | null): void; con: any; restart(): void; quick(): void; setNewPane(np: unknown): void }
  windows.push(win)
  win.document.body.innerHTML = '<div id="sidebar-root"></div><div id="host"></div>'
  evalDom(win, bundle)
  return win
}
afterEach(async () => { for (const win of windows.splice(0)) await win.happyDOM.abort() })

it('keeps one project root, Japanese states and selectable lanes', () => {
  const win = fixture()
  const root = win.document.querySelector('.vp-proj-summary .vp-lane-row')!
  expect(root).not.toBeNull()
  expect(root.textContent).toContain('Project')
  expect(root.textContent).toContain('作業中')
  expect(win.document.querySelectorAll('.vp-lane-row')).toHaveLength(3)
  expect(win.document.querySelectorAll('.vp-lane-dot,.vp-lane-icon')).toHaveLength(0)
  expect(win.document.querySelector('.vp-proj-content')!.textContent).toContain('指示待ち')
  dispatchDom(root, new win.MouseEvent('click', { bubbles: true }))
  expect(win.sent.at(-1)).toEqual({ t: 'lane:select', path: '/project', address: 'project/main' })
})
it('collapses children into one point per sub lane and preserves root selection', () => {
  const win = fixture()
  const toggle = win.document.querySelector('[aria-label="Project を折りたたむ"]')!
  expect(toggle).not.toBeNull()
  dispatchDom(toggle, new win.MouseEvent('click', { bubbles: true }))
  expect(win.sent.at(-1)).toEqual({ t: 'process:toggle', path: '/project', expanded: false })
  callDom(win, () => win.setRepo({ expanded: false }))
  expect(win.document.querySelector('.vp-proj-content')!.hasAttribute('hidden')).toBe(true)
  expect(win.document.querySelectorAll('.vp-sub-point')).toHaveLength(2)
  expect(win.document.querySelector('.vp-sub-points')!.getAttribute('aria-label')).toBe('sub lane 2個')
  callDom(win, () => win.setRepo({ expanded: true }))
  expect(win.document.querySelectorAll('.vp-sub-point')).toHaveLength(0)
})
it('automatically groups stopped projects and returns starting ones to CURRENTs', () => {
  const win = fixture()
  expect(win.document.querySelector('[data-section="currents"] .vp-proj')).not.toBeNull()
  callDom(win, () => win.setRepo({ state: 'stopped' }))
  expect(win.document.querySelector('[data-section="currents"] .vp-proj')).toBeNull()
  expect(win.document.querySelector('[data-section="stopped"] .vp-proj')).not.toBeNull()
  const stopped = win.document.querySelector('details[data-section="stopped"]') as any
  expect(stopped).not.toBeNull()
  expect(stopped.open).toBe(false)
  expect(stopped.querySelector('summary').textContent).toContain('PAUSED 1')
  stopped.open = true
  expect(stopped.querySelector('[aria-label="Project を再開"]')).not.toBeNull()
  callDom(win, () => win.setRepo({ state: 'stopped' }))
  expect(stopped.open).toBe(true)
  callDom(win, () => win.setRepo({ state: 'starting' }))
  expect(win.document.querySelector('[data-section="currents"] .vp-proj')).not.toBeNull()
})
it('uses the same caret icon for the PAUSED header as the project fold caret (mem_1ChNtdQKHrSB78Ppek2etg)', () => {
  const win = fixture()
  callDom(win, () => win.setRepo({ state: 'stopped' }))
  const caret = win.document.querySelector('details[data-section="stopped"] > summary .vp-stopped-caret') as any
  expect(caret).not.toBeNull()
  expect(caret.icon).toBe('ph:caret-right')
  expect(win.document.querySelector('.vp-proj-toggle .vp-proj-caret') as any).toHaveProperty('icon', 'ph:caret-right')
})
it('keeps both session and project operations on the unified root menu', () => {
  const win = fixture()
  dispatchDom(win.document.querySelector('.vp-proj-summary .vp-lane-row')!, new win.MouseEvent('contextmenu', { bubbles: true }))
  const menu = win.document.querySelector('.vp-ctx-menu')!
  expect(menu.textContent).toContain('Restart Session')
  expect(menu.textContent).toContain('Stop repo')
})
it('retains the ACTIONS capture draft across folding and keeps Creo ID out of the sidebar', () => {
  const win = fixture()
  const details = win.document.querySelector('details.vp-act-buckets') as any
  expect(details).not.toBeNull()
  const input = details.querySelector('textarea')
  input.value = '未送信のメモ'
  dispatchDom(input, new win.Event('input', { bubbles: true }))
  details.open = false
  details.open = true
  expect(details.querySelector('textarea')).toBe(input)
  expect(input.value).toBe('未送信のメモ')
  expect(win.document.querySelector('.vp-creo-zone .vp-creo-id')).toBeNull()
})

it('reveals collapsed ACTIONS before keyboard capture focuses its memo', () => {
  const win = fixture()
  const details = win.document.querySelector('details.vp-act-buckets') as any
  details.open = false
  callDom(win, () => win.capture())
  dispatchDom(win, new win.KeyboardEvent('keydown', { key: '1', bubbles: true }))
  expect(details.open).toBe(true)
  expect(win.document.activeElement).toBe(details.querySelector('textarea'))
})

it('pauses the whole project and offers resume after it stops', () => {
  const win = fixture()
  const pause = win.document.querySelector('[aria-label="Project を停止（sub lane を含む）"]')!
  expect(pause).not.toBeNull()
  dispatchDom(pause, new win.MouseEvent('click', { bubbles: true }))
  expect(win.sent.at(-1)).toEqual({ t: 'process:stop', path: '/project' })
  expect(win.sent.some(m => m.t === 'lane:select')).toBe(false)
  callDom(win, () => win.setRepo({ state: 'stopped' }))
  const resume = win.document.querySelector('[aria-label="Project を再開"]')!
  expect(resume.closest('[data-section="stopped"]')).not.toBeNull()
  dispatchDom(resume, new win.MouseEvent('click', { bubbles: true }))
  expect(win.sent.at(-1)).toEqual({ t: 'process:restart', path: '/project' })
})

it('shows pastel response freshness per session without inventing unknown times', () => {
  const win = fixture()
  expect(win.document.querySelectorAll('.vp-response-point')).toHaveLength(0)
  callDom(win, () => win.setResponse(Date.now() - 3 * 60_000))
  const points = win.document.querySelectorAll('.vp-response-point')
  expect(points).toHaveLength(2)
  expect(points[0].getAttribute('title')).toMatch(/最終応答から[23]分/)
  expect(points[0].getAttribute('aria-label')).toBe(points[0].getAttribute('title'))
  expect(points[0].getAttribute('data-freshness')).toBe('fresh')
  callDom(win, () => win.setResponse(Date.now() - 2 * 60 * 60_000))
  expect(win.document.querySelector('.vp-response-point')!.getAttribute('data-freshness')).toBe('old')
  callDom(win, () => win.setResponse(null))
  expect(win.document.querySelectorAll('.vp-response-point')).toHaveLength(0)
})

it('keeps the project activity point beside the fold caret and keeps Result visible', () => {
  const win = fixture()
  const point = () => win.document.querySelector('.vp-proj-summary .vp-lane-leading .vp-activity-point')!
  expect(point()).not.toBeNull()
  expect(win.document.querySelector('.vp-proj-toggle .vp-activity-point')).toBeNull()
  expect(win.document.querySelector('.vp-proj-toggle iconify-icon.vp-proj-caret')).not.toBeNull()
  callDom(win, () => win.con.handleEvent('project/main', {kind:'thought_chunk', text:'thinking'}, 1))
  expect(point().getAttribute('data-activity')).toBe('thinking')
  callDom(win, () => win.con.handleEvent('project/main', {kind:'tool_call', id:'tool', name:'Read', input:{}}, 1))
  expect(point().getAttribute('data-activity')).toBe('working')
  callDom(win, () => win.con.handleEvent('project/main', {kind:'permission_request', request_id:'ask', tool_name:'Read', input:{}}, 1))
  expect(point().getAttribute('data-activity')).toBe('waiting')
  callDom(win, () => win.con.handleEvent('project/main', {kind:'turn_completed', session_id:'conv'}, 1))
  expect(point().getAttribute('data-activity')).toBe('completed')
  expect(point().getAttribute('title')).toContain('応答完了')
  expect(win.document.querySelector('.vp-proj-summary .vp-lane-state')).toBeNull()
  callDom(win, () => win.con.handleEvent('project/one', {kind:'thought_chunk', text:'background'}, 1))
  expect(point().getAttribute('data-activity')).toBe('completed')
  callDom(win, () => win.con.handleEvent('project/main', {kind:'replay_start'}, 1))
  callDom(win, () => win.con.handleEvent('project/main', {kind:'thought_chunk', text:'old thought'}, 1))
  callDom(win, () => win.con.handleEvent('project/main', {kind:'replay_end',in_flight:false}, 1))
  expect(point().getAttribute('data-activity')).toBe('completed')
  dispatchDom(win.document.querySelector('.vp-proj-toggle')!, new win.MouseEvent('click',{bubbles:true}))
  expect(win.sent.at(-1)).toEqual({t:'process:toggle',path:'/project',expanded:false})
  dispatchDom(point(), new win.MouseEvent('click',{bubbles:true}))
  expect(win.sent.at(-1)).toEqual({t:'lane:select',path:'/project',address:'project/main'})
})

it('keeps actionable Codex requests red through background work and Result', () => {
  const win = fixture()
  const point = () => win.document.querySelector('.vp-proj-summary .vp-lane-leading .vp-activity-point')!
  callDom(win, () => win.con.handleEvent('project/main', {kind:'codex_interactions', requests:[{request_id:'q', can_accept:true}]}, 1))
  callDom(win, () => win.con.handleEvent('project/main', {kind:'thought_chunk',text:'still thinking'}, 1))
  expect(point().getAttribute('data-activity')).toBe('waiting')
  callDom(win, () => win.con.handleEvent('project/main', {kind:'turn_completed',session_id:'conv'}, 1))
  expect(point().getAttribute('data-activity')).toBe('waiting')
  callDom(win, () => win.con.handleEvent('project/main', {kind:'codex_interactions',requests:[]}, 1))
  expect(point().getAttribute('data-activity')).toBe('completed')
})

it('uses a five-state symbol instead of the legacy status label', () => {
  const win = fixture()
  const point = win.document.querySelector('.vp-proj-summary [data-lane-state="working"]')!
  expect(point.getAttribute('aria-label')).toBe('作業中')
  expect(win.document.querySelector('.vp-proj-summary .vp-lane-state')).toBeNull()
})

it('scrolls the newly active lane row into view — once per change, again when its repo unfolds', () => {
  const win = fixture()
  const calls: (string | null)[] = []
  win.HTMLElement.prototype.scrollIntoView = function (this: HTMLElement) { calls.push(this.getAttribute('data-address')) }
  callDom(win, () => win.setState({ processes: [{ expanded: false }], active_lane_address: 'project/two' }))
  expect(calls).toEqual(['project/two'])
  callDom(win, () => win.setState({ processes: [{ expanded: false }], active_lane_address: 'project/two' }))
  expect(calls).toEqual(['project/two'])
  callDom(win, () => win.setState({ processes: [{ expanded: true }], active_lane_address: 'project/two' }))
  expect(calls).toEqual(['project/two', 'project/two'])
})

it('carries no MIDI target marker in the header (mako 2026-11-06「MIDI は消して」)', () => {
  const win = fixture()
  expect(win.document.querySelector('.vp-sidebar-header')).not.toBeNull()
  expect(win.document.querySelector('.vp-midi-target')).toBeNull()
})

it('r / d do nothing once devices:select has cleared the active lane (no empty-path restart / pane add)', () => {
  const win = fixture()
  callDom(win, () => win.setState({ active_lane_address: null, devices_active: true }))
  win.sent.length = 0
  callDom(win, () => win.restart())
  callDom(win, () => win.quick())
  expect(win.sent).toEqual([])
})

it('d adds the quick pane to the active lane — default shell · Console before the daemon settings arrive', () => {
  const win = fixture()
  win.sent.length = 0
  callDom(win, () => win.quick())
  expect(win.sent).toEqual([{ t: 'console:new_session', lane: 'project/main', engine: 'shell', mode: 'tui' }])
})

it('d follows the daemon setting even when the slot is hidden from the + menu, and does nothing when unassigned', () => {
  const win = fixture()
  callDom(win, () => win.setNewPane({ hidden: [{ engine: 'claude', mode: 'gui' }], quick: { engine: 'claude', mode: 'gui' } }))
  win.sent.length = 0
  callDom(win, () => win.quick())
  expect(win.sent).toEqual([{ t: 'console:new_session', lane: 'project/main', engine: 'claude', mode: 'gui' }])
  callDom(win, () => win.setNewPane({ hidden: [], quick: null }))
  win.sent.length = 0
  callDom(win, () => win.quick())
  expect(win.sent).toEqual([])
})
