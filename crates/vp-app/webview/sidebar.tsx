import { render } from '@solidjs/web'
import './src/sidebar/midi-navigation'
import creoTokensCss from '@chronista-club/creo-ui/tokens.css'
import creoComponentsCss from '@chronista-club/creo-ui/components.css'
import creoShellsCss from '@chronista-club/creo-ui/shells/index.css'
import { Shell, SHELL_CSS } from './src/sidebar/Shell'
import { installIpcBridge } from './src/sidebar/ipc'
import { openSidebarDispatch } from './src/sidebar/dispatch'
import { installSidebarKeybindings } from './src/sidebar/keybindings'
import { installSidebarFormRestore } from './src/sidebar/form'
import { onSessionNow } from './session-now-bridge'
import { applySessionNow } from './src/sidebar/session-now'
import { startFreshnessClock } from './src/sidebar/activity-freshness'
import { installLaneLinks } from './src/sidebar/lane-links'

// Rust → sidebar の押し込みの受け口は module 評価の最初に生やす。遅いと bundle 評価中の押し込みが Rust 側の
// `window.vpSidebarDispatch &&` guard に黙って捨てられる。
openSidebarDispatch()

console.info('[vp-sidebar] booting (v1.0 柱2 PR-1 scaffold)')

// render 中の throw は無音で sidebar が空になるので、boot を try/catch で囲み例外を IPC でホストログに残す。
function bootLog(msg: string): void {
  try {
    window.ipc?.postMessage(JSON.stringify({ t: 'debug', msg: `[sidebar-boot] ${msg}` }))
  } catch (_) {
  }
  console.info(`[sidebar-boot] ${msg}`)
}

try {
  installIpcBridge()
  installLaneLinks()
  installSidebarKeybindings()
  installSidebarFormRestore()

  onSessionNow((d) => applySessionNow(d.lane, d.session, d.text))
  startFreshnessClock()

  document.addEventListener('contextmenu', (e) => e.preventDefault())

  // tokens.css は data-theme 未指定かつ prefers-color-scheme: light で light に逆転するので、dark を明示する。
  document.documentElement.setAttribute('data-theme', 'mint-dark')

  // CSS 注入順: creo tokens → components → shells → SHELL_CSS。同 specificity は後勝ちなので VP の override が常に効く。
  const style = document.createElement('style')
  style.textContent = `${creoTokensCss}\n${creoComponentsCss}\n${creoShellsCss}\n${SHELL_CSS}`
  document.head.appendChild(style)

  const root = document.getElementById('sidebar-root')
  if (root) {
    render(() => <Shell />, root)
  } else {
    bootLog('#sidebar-root が見つかりません — Shell mount をスキップ')
  }
} catch (e) {
  bootLog(`BOOT FAILED: ${(e as Error).name}: ${(e as Error).message}\n${(e as Error).stack ?? ''}`)
  throw e
}
