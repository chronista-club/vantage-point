/**
 * 足元の計器盤（peekFooter の MachineStrip）— daemon 行と hub 行は同じ層の兄弟 2 行。
 *
 * ## ⚠️ ここで守るのは「hub は daemon の中身ではなく、隣に並ぶ計器」であること
 *
 * 旧形は hub が daemon の <details> の内側にあり、daemon を開かないと hub の接続も
 * ログインの入口も見えなかった。Devices の入口も同じ帯にあったが、Lrail の下段（ユーザツール）へ移した。
 */
import { testPath } from './test-utils/paths'
import { afterEach, beforeAll, describe, expect, it } from 'vitest'
import { build } from 'esbuild'
import { solidTestPlugin as solidPlugin, callDom, evalDom, clickDom } from './test-utils/solid'
import { Window } from 'happy-dom'

type Probe = Window & { sent: any[]; setActivity(a: Record<string, unknown>): void }

let bundle: string
const windows: Window[] = []

beforeAll(async () => {
  const result = await build({
    stdin: {
      contents: `
        import { render } from '@solidjs/web';
        import { createComponent } from 'solid-js';
        import { MachineStrip } from './src/sidebar/DaemonWidget';
        import { applySidebarState, emptyState } from './src/sidebar/store';
        window.sent = [];
        window.ipc = { postMessage: m => window.sent.push(JSON.parse(m)) };
        window.setActivity = a => {
          const s = emptyState();
          applySidebarState({ ...s, activity: { ...s.activity, node_online: true, daemon_version: '0.98.0', repo_count: 3, running_repo_count: 2, ...a } });
        };
        window.setActivity({});
        render(() => createComponent(MachineStrip, {}), document.getElementById('sidebar-root'));
      `,
      resolveDir: testPath(import.meta.url), loader: 'tsx',
    }, bundle: true, write: false, format: 'iife', platform: 'browser',
    preserveSymlinks: true, plugins: [solidPlugin()], define: { 'process.env.NODE_ENV': '"production"' },
  })
  bundle = result.outputFiles[0].text
})

function fixture(activity: Record<string, unknown> = {}) {
  const win = new Window({ settings: { enableJavaScriptEvaluation: true, suppressInsecureJavaScriptEnvironmentWarning: true } }) as Probe
  windows.push(win)
  win.document.body.innerHTML = '<div id="sidebar-root"></div>'
  evalDom(win, bundle)
  callDom(win, () => win.setActivity(activity))
  return win
}

afterEach(async () => { for (const win of windows.splice(0)) await win.happyDOM.abort() })

const row = (win: Probe, id: 'daemon' | 'hub') =>
  win.document.querySelector(`.vp-machine-strip > details[data-machine-row="${id}"]`)!
const summaryText = (win: Probe, id: 'daemon' | 'hub') =>
  row(win, id).querySelector(':scope > summary .vp-daemon-line')!.textContent

const CONNECTED = {
  hub: 'connected',
  hub_auth: 'credentialed',
  hub_nodes: [
    { handle: 'mito-mac.local', node_id: 'n1', endpoints_count: 2, connected: true },
    { handle: 'old-mac', node_id: 'n2', endpoints_count: 0, connected: false },
  ],
}

describe('MachineStrip — daemon と hub は同じ層の 2 行', () => {
  it('.vp-machine-strip 直下に daemon → hub の兄弟 <details>（入れ子にしない）', () => {
    const win = fixture(CONNECTED)
    const rows = Array.from(win.document.querySelectorAll('.vp-machine-strip > details')).map((d) =>
      d.getAttribute('data-machine-row'),
    )
    expect(rows).toEqual(['daemon', 'hub'])
    expect(win.document.querySelector('.vp-machine-strip details details')).toBeNull()
  })

  it('Devices の入口は足元に無い（Lrail の下段へ移った）', () => {
    const win = fixture(CONNECTED)
    expect(win.document.querySelector('.vp-agent-row')).toBeNull()
    expect(win.document.querySelector('.vp-devices')).toBeNull()
  })

  it('daemon 行: 畳んだ 1 行は version と repo 数、開くと uptime と usage。hub の話はしない', () => {
    const win = fixture({ ...CONNECTED, hub: 'disconnected' })
    expect(summaryText(win, 'daemon')).toBe('daemon v0.98.0 — P3 R2')
    expect(row(win, 'daemon').querySelector('.vp-machine-flag')).toBeNull()
    expect(row(win, 'daemon').querySelector('.vp-usage')).not.toBeNull()
    expect(row(win, 'daemon').textContent).toContain('uptime')
    expect(row(win, 'daemon').querySelector('.vp-hub-auth-btn[data-auth-target="hub"]')).toBeNull()
  })

  it('hub 行: 畳んだ 1 行は dot + hub + 相手のサマリ、開くと remote node 一覧とログイン操作', () => {
    const win = fixture(CONNECTED)
    const hub = row(win, 'hub')
    expect(hub.querySelector(':scope > summary .vp-hub-label')!.textContent).toBe('hub')
    expect(summaryText(win, 'hub')).toBe('mito-mac.local · 1/2')
    expect(hub.querySelector(':scope > summary .vp-daemon-dot')!.className).not.toContain('offline')
    const nodes = Array.from(hub.querySelectorAll('.vp-hub-daemon')).map((n) => ({
      handle: n.querySelector('.k')!.textContent,
      offline: n.querySelector('.vp-hub-daemon-dot')!.className.includes('offline'),
    }))
    expect(nodes).toEqual([
      { handle: 'mito-mac.local', offline: false },
      { handle: 'old-mac', offline: true },
    ])
    const btn = hub.querySelector('.vp-hub-auth-btn[data-auth-target="hub"]')! as unknown as { textContent: string }
    expect(btn.textContent).toBe('Logout')
    clickDom(btn as never)
    expect(win.sent).toEqual([{ t: 'auth:logout', target: 'hub' }])
  })

  it('hub 行: 匿名接続は「未ログイン」+ Login、切断は disconnected の赤 dot、未設定は静かに「未設定」', () => {
    const anon = fixture({ ...CONNECTED, hub_auth: 'anonymous' })
    expect(summaryText(anon, 'hub')).toBe('未ログイン')
    const login = row(anon, 'hub').querySelector('.vp-hub-auth-btn[data-auth-target="hub"]')!
    expect(login.textContent).toBe('Login')
    clickDom(login as never)
    expect(anon.sent).toEqual([{ t: 'auth:login', target: 'hub' }])

    const down = fixture({ ...CONNECTED, hub: 'disconnected' })
    expect(summaryText(down, 'hub')).toBe('disconnected')
    expect(row(down, 'hub').querySelector(':scope > summary .vp-daemon-dot')!.className).toContain('offline')
    // 切れている間は「相手がいない」ではなく「繋がっていない」と言う（node 一覧も出さない）。
    expect(row(down, 'hub').querySelector('.vp-hub-empty')!.textContent).toBe('hub に繋がっていません')

    const off = fixture({ hub: 'disabled' })
    expect(summaryText(off, 'hub')).toBe('未設定')
    expect(row(off, 'hub').querySelector(':scope > summary .vp-daemon-dot')!.className).toContain('unset')
    expect(row(off, 'hub').querySelector('.vp-hub-auth-btn')).toBeNull()
  })

  it('⚠️ daemon が落ちている間は hub の設定を語らない（「未設定」と誤って言わない）', () => {
    const win = fixture({ ...CONNECTED, node_online: false })
    expect(summaryText(win, 'hub')).toBe('—')
    expect(row(win, 'hub').querySelector('.vp-hub-empty')!.textContent).toBe('daemon に繋がっていません')
    expect(row(win, 'hub').querySelector('.vp-hub-auth-btn')).toBeNull()
  })
})
