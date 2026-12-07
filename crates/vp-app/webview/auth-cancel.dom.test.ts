import { testPath } from './test-utils/paths'
// mem_1ChmZJucGP5i515ce9dMHr — ログイン待ち（browser の callback 待ち）を見せて、その場で
// キャンセルできること。browser を閉じた後もボタンが「ログイン」のまま無反応にならない。
import { afterEach, beforeAll, describe, expect, it } from 'vitest'
import { build } from 'esbuild'
import { solidTestPlugin as solidPlugin, callDom, evalDom, clickDom } from './test-utils/solid'
import { Window } from 'happy-dom'

type Probe = Window & {
  sent: any[]
  setAuth(inFlight: string | null, targets: Record<string, string>): void
  vpSettings: { open(): void; handleResult(s: unknown): void }
}

let bundle: string
const windows: Window[] = []

beforeAll(async () => {
  const result = await build({
    stdin: {
      contents: `
        import { render } from '@solidjs/web';
        import { createComponent } from 'solid-js';
        import { SettingsPanel } from './src/sidebar/SettingsPanel';
        import { CreoIdRow, MachineStrip } from './src/sidebar/DaemonWidget';
        import { applySidebarState, emptyState } from './src/sidebar/store';
        import { useRouteSync } from './src/sidebar/route-store';
        window.sent = [];
        window.ipc = { postMessage: m => window.sent.push(JSON.parse(m)) };
        window.setAuth = (inFlight, targets) => {
          const s = emptyState();
          applySidebarState({
            ...s,
            active_lane_address: 'vp/root',
            activity: { ...s.activity, node_online: true, hub: 'connected', auth_targets: targets, auth_in_flight: inFlight },
          });
        };
        window.setAuth(null, { hub: 'none', creo: 'none' });
        render(() => [
          createComponent(CreoIdRow, {}),
          createComponent(MachineStrip, {}),
          (() => { useRouteSync(); return createComponent(SettingsPanel, {}) })(),
        ], document.getElementById('sidebar-root'));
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
  win.document.body.innerHTML = '<div id="sidebar-root"></div><div id="host"></div>'
  evalDom(win, bundle)
  callDom(win, () => win.vpSettings.open())
  callDom(win, () => win.vpSettings.handleResult({
    developerMode: false, developerModeLocked: false, defaultRepoRoot: '/repos', resolvedRepoRoot: '/repos',
    daemonReachable: true, logLevel: 'info', idleTimeoutMinutes: 5, defaultAgent: 'claude', defaultModel: '',
    defaultAgentTakesModel: true,
  }))
  return win
}

afterEach(async () => { for (const win of windows.splice(0)) await win.happyDOM.abort() })

function settingsRow(win: Probe, id: 'hub' | 'creo-id') {
  const row = win.document.querySelector(`[data-setting="${id}"]`)!
  return {
    status: () => row.querySelector('.vp-settings-status')!.textContent,
    button: () => row.querySelector('.vp-settings-btn')! as unknown as { textContent: string; click(): void },
  }
}

function sidebarButton(win: Probe, target: 'hub' | 'creo') {
  return win.document.querySelector(`.vp-hub-auth-btn[data-auth-target="${target}"]`)! as unknown as {
    textContent: string; title: string; click(): void
  }
}

describe('ログイン待ちの可視化とキャンセル', () => {
  it('設定画面: 待機中の行は「ブラウザ待機中…」+「キャンセル」で auth:cancel を送り、終われば「ログイン」に戻る', () => {
    const win = fixture()
    for (const [row, target] of [['hub', 'hub'], ['creo-id', 'creo']] as const) {
      callDom(win, () => win.setAuth(null, { hub: 'none', creo: 'none' }))
      expect(settingsRow(win, row).button().textContent).toBe('ログイン')

      callDom(win, () => win.setAuth(target, { hub: 'none', creo: 'none' }))
      expect(settingsRow(win, row).status()).toBe('ブラウザ待機中…')
      expect(settingsRow(win, row).button().textContent).toBe('キャンセル')
      win.sent.length = 0
      clickDom(settingsRow(win, row).button())
      expect(win.sent).toEqual([{ t: 'auth:cancel' }])

      // 待機が終われば即座に元の表示へ戻る
      callDom(win, () => win.setAuth(null, { hub: 'none', creo: 'none' }))
      expect(settingsRow(win, row).status()).toBe('none')
      expect(settingsRow(win, row).button().textContent).toBe('ログイン')
    }
  })

  it('設定画面: 別の宛先が待機中なら、こちらの行は普段どおりログイン（Rust 側が張り替える）', () => {
    const win = fixture()
    callDom(win, () => win.setAuth('hub', { hub: 'none', creo: 'valid' }))
    expect(settingsRow(win, 'creo-id').status()).toBe('valid')
    expect(settingsRow(win, 'creo-id').button().textContent).toBe('ログアウト')
    callDom(win, () => win.setAuth('hub', { hub: 'none', creo: 'none' }))
    win.sent.length = 0
    clickDom(settingsRow(win, 'creo-id').button())
    expect(win.sent).toEqual([{ t: 'auth:login', target: 'creo' }])
  })

  it('sidebar: Creo ID 行と hub 行のボタンも待機中はキャンセルになる', () => {
    const win = fixture()
    callDom(win, () => win.setAuth('creo', { hub: 'none', creo: 'none' }))
    expect(sidebarButton(win, 'creo').textContent).toBe('待機中… ×')
    expect(sidebarButton(win, 'creo').title).toContain('クリックでキャンセル')
    expect(sidebarButton(win, 'hub').textContent).toBe('Login')
    win.sent.length = 0
    clickDom(sidebarButton(win, 'creo'))
    expect(win.sent).toEqual([{ t: 'auth:cancel' }])

    callDom(win, () => win.setAuth('hub', { hub: 'none', creo: 'none' }))
    expect(sidebarButton(win, 'hub').textContent).toBe('Cancel')
    expect(sidebarButton(win, 'creo').textContent).toBe('creo')
    win.sent.length = 0
    clickDom(sidebarButton(win, 'hub'))
    expect(win.sent).toEqual([{ t: 'auth:cancel' }])

    callDom(win, () => win.setAuth(null, { hub: 'none', creo: 'none' }))
    expect(sidebarButton(win, 'hub').textContent).toBe('Login')
    win.sent.length = 0
    clickDom(sidebarButton(win, 'hub'))
    expect(win.sent).toEqual([{ t: 'auth:login', target: 'hub' }])
  })
})
