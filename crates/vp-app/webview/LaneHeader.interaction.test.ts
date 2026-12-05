import { testPath } from './test-utils/paths'
import { afterEach, beforeAll, describe, expect, it } from 'vitest'
import { build } from 'esbuild'
import { solidTestPlugin as solidPlugin, callDom, flushDom, evalDom, clickDom, dispatchDom } from './test-utils/solid'
import { Window, type HTMLElement as DomHTMLElement } from 'happy-dom'
import type { LaneHeaderApi } from './LaneHeader'
import { fileURLToPath } from 'node:url'

// build.mjs と同じく実 Solid コンポーネントをコンパイルする。DOM click では
// WebKit の compositor の hit test を再現できないため、背後の terminal canvas に
// クリックが届いた問題の clipping 境界も配置の条件として検証する。
type ProbeWindow = Window & { sent: unknown[]; header: LaneHeaderApi }
let bundle: string
const windows: Window[] = []
beforeAll(async () => {
  const result = await build({
    stdin: {
      contents: `
        import { mountLaneHeader, LANE_HEADER_CSS } from './LaneHeader';
        import { noteSessionList } from './console';
        const lane = 'vp/lane/lead';
        noteSessionList(lane, 39, [
          { key: 35, agent: 'claude', root: true, engine_session_id: 'claude-thread' },
          { key: 39, agent: 'codex', root: false, engine_session_id: 'codex-thread' },
          { key: 40, agent: 'shell', root: false }
        ]);
        const style = document.createElement('style');
        style.textContent = LANE_HEADER_CSS;
        document.head.append(style);
        window.sent = [];
        window.ipc = { postMessage: message => window.sent.push(JSON.parse(message)) };
        window.header = mountLaneHeader(document.getElementById('lane-header'), { headerState: () => ({}) });
        window.header.setLane({ addr: lane, sessionId: 'claude-thread', agent: 'claude' });
      `,
      resolveDir: testPath(import.meta.url),
      loader: 'tsx',
    },
    bundle: true,
    write: false,
    format: 'iife',
    platform: 'browser',
    preserveSymlinks: true, plugins: [solidPlugin()],
    define: { 'process.env.NODE_ENV': '"production"' },
  })
  bundle = result.outputFiles[0].text
})

function fixture() {
  const win = new Window({ settings: { enableJavaScriptEvaluation: true, suppressInsecureJavaScriptEnvironmentWarning: true } }) as ProbeWindow
  windows.push(win)
  win.document.body.innerHTML = '<div id="pane-lane"><div id="lane-header" style="height:30px;overflow:hidden"></div><canvas id="terminal"></canvas></div>'
  evalDom(win, bundle)
  clickDom(win.document.querySelector<DomHTMLElement>('.eh-session')!)
  return win
}

afterEach(async () => {
  for (const win of windows.splice(0)) await win.happyDOM.abort()
})

describe('root picker interaction above terminal panes', () => {
  it('keeps the menu outside the clipped header and sends the chosen Codex session once', () => {
    const win = fixture()
    const menu = win.document.querySelector('.eh-root-picker')!
    expect(menu.closest('#lane-header')).toBeNull()
    expect(menu.closest('#pane-lane')).not.toBeNull()
    const row = menu.querySelectorAll('button')[1]
    expect(callDom(win, () => win.getComputedStyle(row)).display).toBe('flex')
    clickDom(row)
    expect(win.sent).toEqual([{ t: 'console:switch_root', lane: 'vp/lane/lead', session: 39 }])
    expect(win.document.querySelector('.eh-root-picker')).toBeNull()
  })

  it('does not send a switch for an unknown engine or the current root', () => {
    const win = fixture()
    dispatchDom(win.document.querySelectorAll('.eh-rp-row')[2], new win.MouseEvent('click', { bubbles: true }))
    expect(win.sent).toEqual([])
    expect(win.document.querySelector('.eh-root-picker')).not.toBeNull()
    clickDom(win.document.querySelector<DomHTMLElement>('.eh-rp-row')!)
    expect(win.sent).toEqual([])
    expect(win.document.querySelector('.eh-root-picker')).toBeNull()
  })

  it('removes the detached menu on outside click and when leaving the lane', () => {
    const win = fixture()
    dispatchDom(win.document.getElementById('terminal')!, new win.MouseEvent('click', { bubbles: true }))
    expect(win.document.querySelector('.eh-root-picker')).toBeNull()
    clickDom(win.document.querySelector<DomHTMLElement>('.eh-session')!)
    callDom(win, () => win.header.setLane(null))
    flushDom(win)
    expect(win.document.querySelector('.eh-root-picker')).toBeNull()
    expect(win.sent).toEqual([])
  })
})

describe('④ lane chip の 3D Prism Flip', () => {
  const chip = (win: Window) => win.document.querySelector('.eh-lane')!
  it('最初の lane では回らず、lane が替わった瞬間だけ is-flipping が付いて外れる', async () => {
    const win = fixture()
    expect(chip(win).classList.contains('is-flipping')).toBe(false)
    callDom(win, () => win.header.setLane({ addr: 'vp/lane/other', sessionId: 'x', agent: 'claude' } as Parameters<LaneHeaderApi['setLane']>[0]))
    await new Promise((r) => win.setTimeout(r, 0))
    expect(chip(win).classList.contains('is-flipping')).toBe(true)
    await new Promise((r) => win.setTimeout(r, 520))
    expect(chip(win).classList.contains('is-flipping')).toBe(false)
  })

  it('⚠️ 静止中の lane chip に transform を残さない（keyframe の中だけ）', async () => {
    const { LANE_HEADER_CSS } = await import('./LaneHeader')
    const outside = LANE_HEADER_CSS.replace(/@keyframes[^{]*\{(?:[^{}]*\{[^}]*\})*[^}]*\}/g, '')
    expect(outside).not.toMatch(/\.eh-lane[^{]*\{[^}]*transform\s*:/)
  })
})

describe('<repo> / <lane> 統合表示とフォールバック・幅あふれ耐性', () => {
  it('lead lane では repo / lead を分離描画し、lead 側に is-lead と repo アイコンを付ける', () => {
    const win = fixture()
    const laneChip = win.document.querySelector('.eh-lane')!
    expect(laneChip.classList.contains('is-solo')).toBe(false)
    expect(laneChip.querySelector('.eh-lane-repo')?.textContent).toBe('vp')
    expect(laneChip.querySelector('.eh-lane-sep')?.textContent).toBe('/')
    expect(laneChip.querySelector('.eh-lane-sep')?.getAttribute('aria-hidden')).toBe('true')
    const laneName = laneChip.querySelector('.eh-lane-name')!
    expect(laneName.textContent).toBe('lead')
    expect(laneName.classList.contains('is-lead')).toBe(true)
    expect(laneChip.querySelector('.eh-lane-icon iconify-icon')?.getAttribute('icon')).toBe('ph:folder-simple')
  })

  it('sub lane では repo / <sub-name> を描画し、is-lead を外す', () => {
    const win = fixture()
    callDom(win, () =>
      win.header.setLane({
        addr: 'vantage-point/lane/chat-composer-voice-cursor-insert',
        name: 'chat-composer-voice-cursor-insert',
        cwd: '/Users/mako/repos/vantage-point/.vp/lanes/chat-composer-voice-cursor-insert',
        branch: 'wip/chat-composer-voice-cursor-insert',
        chat: true,
        sessionId: 'claude-thread',
        agent: 'claude',
      }),
    )
    flushDom(win)
    const laneChip = win.document.querySelector('.eh-lane')!
    expect(laneChip.classList.contains('is-solo')).toBe(false)
    expect(laneChip.querySelector('.eh-lane-repo')?.textContent).toBe('vantage-point')
    expect(laneChip.querySelector('.eh-lane-sep')?.textContent).toBe('/')
    const laneName = laneChip.querySelector('.eh-lane-name')!
    expect(laneName.textContent).toBe('chat-composer-voice-cursor-insert')
    expect(laneName.classList.contains('is-lead')).toBe(false)
    expect(laneChip.querySelector('.eh-lane-icon iconify-icon')?.getAttribute('icon')).toBe('ph:folder-simple')
  })

  it('repoOfAddress が空文字のときは先頭 / を出さず lane 名単体にフォールバックする', () => {
    const win = fixture()
    callDom(win, () =>
      win.header.setLane({
        addr: '/lane/orphan-work',
        name: null,
        cwd: null,
        branch: null,
        chat: false,
        sessionId: null,
        agent: null,
      }),
    )
    flushDom(win)
    const laneChip = win.document.querySelector('.eh-lane')!
    expect(laneChip.classList.contains('is-solo')).toBe(true)
    expect(laneChip.querySelector('.eh-lane-repo')).toBeNull()
    expect(laneChip.querySelector('.eh-lane-sep')).toBeNull()
    expect(laneChip.textContent?.trim()).toBe('orphan-work')
    expect(laneChip.querySelector('.eh-lane-icon iconify-icon')?.getAttribute('icon')).toBe('ph:record')
  })

  it('幅あふれ耐性: repo は潰れず（flex-shrink: 0）、lane 名側で ellipsis 省略する', () => {
    const win = fixture()
    const laneEl = win.document.querySelector<DomHTMLElement>('.eh-lane')!
    const repoEl = win.document.querySelector<DomHTMLElement>('.eh-lane-repo')!
    const nameEl = win.document.querySelector<DomHTMLElement>('.eh-lane-name')!
    const laneStyle = callDom(win, () => win.getComputedStyle(laneEl))
    const repoStyle = callDom(win, () => win.getComputedStyle(repoEl))
    const nameStyle = callDom(win, () => win.getComputedStyle(nameEl))
    expect(laneStyle.flexShrink).toBe('0')
    expect(laneStyle.maxWidth).toBe('none')
    expect(repoStyle.flexShrink).toBe('0')
    expect(repoStyle.whiteSpace).toBe('nowrap')
    expect(nameStyle.overflow).toBe('hidden')
    expect(nameStyle.textOverflow).toBe('ellipsis')
    expect(nameStyle.whiteSpace).toBe('nowrap')
    expect(nameStyle.minWidth).toMatch(/^0(px)?$/)
    expect(nameStyle.maxWidth).not.toBe('none')
  })
})
