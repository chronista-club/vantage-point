import { testPath } from './test-utils/paths'
/**
 * mem_1Chjh6ZNCHDayqESbyo1dQ — nanoKONTROL2 のノブ 1〜8 × VP Editor（DOM 統合）。
 * Luau の Editor 系 ScriptAction（`vp:midi-navigation`）で開閉・タブ・バンク・ノブを動かし、
 * ノブ番号バッジ（必須条件）と Pickup、上りの `vp:midi-editor` を確かめる。
 */
import { build } from 'esbuild'
import { solidTestPlugin as solidPlugin, callDom, evalDom, dispatchDom } from './test-utils/solid'
import { Window } from 'happy-dom'
import { afterEach, beforeAll, expect, it } from 'vitest'

let bundle: string
type Win = Window & { vpEditorHost: any; dispose(): void; editorEvents: any[] }
const windows: Win[] = []
beforeAll(async () => {
  const result = await build({ stdin: { contents: `
    import { render } from '@solidjs/web';
    import { createComponent } from 'solid-js';
    import { VpEditor } from './editor/VpEditor';
    window.dispose = render(() => createComponent(VpEditor, {}), document.getElementById('editor-root'));
  `, loader: 'tsx', resolveDir: testPath(import.meta.url) }, bundle: true, write: false, format: 'iife', platform: 'browser', preserveSymlinks: true, plugins: [solidPlugin()], define: { 'process.env.NODE_ENV': '"production"' } })
  bundle = result.outputFiles[0].text
})
afterEach(async () => { for (const win of windows.splice(0)) { callDom(win, () => win.dispose?.()); await win.happyDOM.abort() } })

function fixture(midiTarget?: 'true' | 'false') {
  const win = new Window({ url: 'http://localhost:12889', settings: { enableJavaScriptEvaluation: true, suppressInsecureJavaScriptEnvironmentWarning: true } }) as Win
  windows.push(win)
  win.editorEvents = []
  win.addEventListener('vp:midi-editor', e => win.editorEvents.push((e as unknown as CustomEvent).detail))
  win.document.documentElement.dataset.theme = 'contrast-dark'
  if (midiTarget) win.document.documentElement.dataset.midiTarget = midiTarget
  win.document.body.innerHTML = '<div id="editor-root"></div>'
  evalDom(win, bundle)
  return win
}
const tick = () => new Promise(resolve => setTimeout(resolve, 0))
/** Rust の fleet_dispatch_js と同じ形で Luau の ScriptAction を流す。戻り値 = 誰かが preventDefault したか */
function act(win: Window, action: object): boolean {
  const event = new win.CustomEvent('vp:midi-navigation', { detail: { kind: 'script_action', port_name: 'nanoKONTROL2 SLIDER/KNOB', action }, cancelable: true })
  dispatchDom(win, event)
  return event.defaultPrevented
}
const numberFields = (win: Window) => Array.from(win.document.querySelectorAll('.vp-editor-content .vp-editor-field'))
  .filter(el => el.querySelector('input[type=range]')) as any[]
const badgeOf = (el: any) => el.querySelector('.vp-editor-knob-badge') as any
const badges = (win: Window) => numberFields(win).map(el => badgeOf(el) ? Number(badgeOf(el).textContent) : null)
const fieldId = (el: any) => el.dataset.field as string
const value = (win: Win, id: string) => callDom(win, () => win.vpEditorHost.getValue(id)) as number
const fieldDef = (win: Win, id: string) => callDom(win, () => win.vpEditorHost.getField(id)) as any
const norm = (win: Win, id: string, v: number) => {
  const c = fieldDef(win, id).constraints ?? {}
  const min = c.min ?? 0, max = c.max ?? 100
  return (v - min) / (max - min)
}
const lastEditor = (win: Win) => win.editorEvents.at(-1)

it('toggle_editor で開閉し、上りの状態（vp:midi-editor / __vpMidiEditor）が追う', async () => {
  const win = fixture()
  await tick()
  expect(callDom(win, () => win.vpEditorHost.mode())).toBe('off')
  expect(act(win, { type: 'toggle_editor' })).toBe(true)
  await tick()
  expect(callDom(win, () => win.vpEditorHost.mode())).toBe('on')
  expect(lastEditor(win)).toMatchObject({ open: true, section: 'THEME', bank_index: 1 })
  expect((win as any).__vpMidiEditor).toEqual(lastEditor(win))
  act(win, { type: 'toggle_editor' })
  await tick()
  expect(callDom(win, () => win.vpEditorHost.mode())).toBe('off')
  expect(lastEditor(win)).toEqual({ open: false, section: null, bank_index: 0, bank_count: 0, has_prev_bank: false, has_next_bank: false })
})

it('THEME: 画面の上から 8 個の数値スライダーに 1〜8 のバッジ（見出しをまたいでも続き番号、最初は待機）', async () => {
  const win = fixture()
  await tick()
  act(win, { type: 'toggle_editor' })
  await tick()
  const fields = numberFields(win)
  expect(fields.length).toBeGreaterThan(8) // 2 バンク以上ある前提（下の bank テスト）
  expect(badges(win).slice(0, 8)).toEqual([1, 2, 3, 4, 5, 6, 7, 8])
  expect(badges(win).slice(8).every(b => b === null)).toBe(true)
  // 8 個は 1 つの見出しに収まっていない — バッジが見出しをまたいで続く（2026-12-06 実測: 6 + 1 + 1、計 15 個）
  const groupName = (el: any) => el.closest('.vp-editor-group').querySelector('summary').firstChild.textContent
  expect(fields.slice(0, 8).map(groupName)).toEqual([...Array(6).fill('配色・Boardの文字'), 'pane の名札', '境界の動き'])
  expect(fields).toHaveLength(15)
  for (const el of fields.slice(0, 8)) expect(badgeOf(el).dataset.armed).toBe('false')
  // 色の field にはバッジが付かない
  const colorField = Array.from(win.document.querySelectorAll('.vp-editor-content .vp-editor-field')).find(el => el.querySelector('input[type=color]'))
  expect(colorField).toBeDefined()
  expect(colorField!.querySelector('.vp-editor-knob-badge')).toBeNull()
  expect(win.document.querySelector('.vp-editor-bank')!.textContent).toContain('KNOB 1–8')
  expect(lastEditor(win)).toMatchObject({ bank_index: 1, bank_count: Math.ceil(fields.length / 8), has_prev_bank: false, has_next_bank: true })
})

it('Pickup: 今の値に重なる前は値が動かず、重なった瞬間にバッジが点いて追従する。外から変えたら待機に戻る', async () => {
  const win = fixture()
  await tick()
  act(win, { type: 'toggle_editor' })
  await tick()
  const el = numberFields(win)[0]
  const id = fieldId(el)
  const before = value(win, id)
  const target = norm(win, id, before)
  // 今の値から離れた所（反対側）から回し始める
  const far = target > 0.5 ? 0 : 1
  const towards = target > 0.5 ? Math.max(0, target - 0.2) : Math.min(1, target + 0.2)
  act(win, { type: 'set_editor_knob', slot: 1, value: far })
  await tick()
  expect(value(win, id)).toBe(before)
  expect(badgeOf(el).dataset.armed).toBe('false')
  // 今の値をまたいで反対へ → 捕捉、値はノブの位置に
  const across = target > 0.5 ? 1 : 0
  act(win, { type: 'set_editor_knob', slot: 1, value: across })
  await tick()
  expect(badgeOf(el).dataset.armed).toBe('true')
  const c = fieldDef(win, id).constraints ?? {}
  expect(value(win, id)).toBe(across === 1 ? (c.max ?? 100) : (c.min ?? 0))
  // 追従中はそのまま動く
  act(win, { type: 'set_editor_knob', slot: 1, value: towards })
  await tick()
  expect(value(win, id)).not.toBe(across === 1 ? (c.max ?? 100) : (c.min ?? 0))
  expect(badgeOf(el).dataset.armed).toBe('true')
  // マウス / MCP など外からの変更 → そのスロットだけ待機に戻る
  callDom(win, () => win.vpEditorHost.setValue(id, fieldDef(win, id).initial))
  await tick()
  expect(badgeOf(el).dataset.armed).toBe('false')
})

it('step_editor_bank(1) で残りにバッジが移り、待機に戻り、上りは 2/2・前だけ移れる', async () => {
  const win = fixture()
  await tick()
  act(win, { type: 'toggle_editor' })
  await tick()
  const total = numberFields(win).length
  // まず 1 番を捕捉しておく（バンク移動でリセットされることを見る）
  const first = numberFields(win)[0]
  act(win, { type: 'set_editor_knob', slot: 1, value: norm(win, fieldId(first), value(win, fieldId(first))) })
  await tick()
  expect(badgeOf(first).dataset.armed).toBe('true')
  expect(act(win, { type: 'step_editor_bank', delta: 1 })).toBe(true)
  await tick()
  expect(total).toBe(15)
  expect(badges(win).slice(0, 8).every(b => b === null)).toBe(true)
  expect(badges(win).slice(8)).toEqual([1, 2, 3, 4, 5, 6, 7])
  for (const el of numberFields(win).slice(8, 16)) expect(badgeOf(el).dataset.armed).toBe('false')
  const count = Math.ceil(total / 8)
  expect(lastEditor(win)).toEqual({ open: true, section: 'THEME', bank_index: 2, bank_count: count, has_prev_bank: true, has_next_bank: count > 2 })
  // 端で止まる
  for (let i = 0; i < count + 1; i++) act(win, { type: 'step_editor_bank', delta: 1 })
  await tick()
  expect(lastEditor(win)).toMatchObject({ bank_index: count, has_next_bank: false })
  // 戻る: 1 番は待機に戻っている（バンク移動でリセット）
  for (let i = 0; i < count; i++) act(win, { type: 'step_editor_bank', delta: -1 })
  await tick()
  expect(lastEditor(win)).toMatchObject({ bank_index: 1, has_prev_bank: false })
  expect(badgeOf(numberFields(win)[0]).dataset.armed).toBe('false')
})

it('マウスのバンクバー ◀ ▶ も同じバンクを動かす', async () => {
  const win = fixture()
  await tick()
  act(win, { type: 'toggle_editor' })
  await tick()
  const [prev, next] = Array.from(win.document.querySelectorAll('.vp-editor-bank button')) as any[]
  expect(prev.disabled).toBe(true)
  dispatchDom(next, new win.MouseEvent('click', { bubbles: true }))
  await tick()
  expect(lastEditor(win)).toMatchObject({ bank_index: 2, has_prev_bank: true })
  expect(badges(win)[8]).toBe(1)
})

it('step_editor_tab(1) で SIDEBAR へ（1 バンクに収まる）、タブを移るとバンクは 1 から。循環する', async () => {
  const win = fixture()
  await tick()
  act(win, { type: 'toggle_editor' })
  act(win, { type: 'step_editor_bank', delta: 1 })
  await tick()
  expect(act(win, { type: 'step_editor_tab', delta: 1 })).toBe(true)
  await tick()
  expect(win.document.querySelector('[role=tab][aria-selected=true]')!.textContent).toBe('SIDEBAR')
  const sidebar = numberFields(win)
  expect(sidebar).toHaveLength(7)
  expect(badges(win)).toEqual(sidebar.map((_, i) => i + 1))
  expect(lastEditor(win)).toEqual({ open: true, section: 'SIDEBAR', bank_index: 1, bank_count: 1, has_prev_bank: false, has_next_bank: false })
  expect(win.document.querySelector('.vp-editor-bank')!.textContent).toBe(`KNOB 1–${sidebar.length}`)
  act(win, { type: 'step_editor_tab', delta: -1 })
  act(win, { type: 'step_editor_tab', delta: -1 })
  await tick()
  expect(win.document.querySelector('[role=tab][aria-selected=true]')!.textContent).toBe('COMPONENT')
  // 未選択の COMPONENT は数値フィールドが無い = バンク 0、バンクバーも出ない
  expect(lastEditor(win)).toMatchObject({ section: 'COMPONENT', bank_index: 0, bank_count: 0 })
  expect(win.document.querySelector('.vp-editor-bank')).toBeNull()
})

it('閉じている間は Editor 系の操作（toggle 以外）を無視し、MIDI target でない window は何も拾わない', async () => {
  const win = fixture()
  await tick()
  expect(act(win, { type: 'step_editor_tab', delta: 1 })).toBe(true)
  act(win, { type: 'set_editor_knob', slot: 1, value: 1 })
  await tick()
  expect(callDom(win, () => win.vpEditorHost.mode())).toBe('off')

  const other = fixture('false')
  await tick()
  expect(act(other, { type: 'toggle_editor' })).toBe(false)
  await tick()
  expect(callDom(other, () => other.vpEditorHost.mode())).toBe('off')
  // Editor 以外の action には触らない（sidebar / gallery の分）
  expect(act(win, { type: 'select_pin', slot: 1 })).toBe(false)
})

it('別の window が MIDI target になったら、捕捉していたノブは待機に戻る', async () => {
  const win = fixture('true')
  await tick()
  act(win, { type: 'toggle_editor' })
  await tick()
  const first = numberFields(win)[0]
  act(win, { type: 'set_editor_knob', slot: 1, value: norm(win, fieldId(first), value(win, fieldId(first))) })
  await tick()
  expect(badgeOf(first).dataset.armed).toBe('true')
  win.document.documentElement.dataset.midiTarget = 'false'
  // Rust（app/midi_target.rs）と同じく detail は素の boolean。happy-dom の型は detail を object に絞るので外す
  dispatchDom(win, new win.CustomEvent('vp:midi-target', { detail: false as unknown as object }))
  await tick()
  expect(badgeOf(first).dataset.armed).toBe('false')
})
