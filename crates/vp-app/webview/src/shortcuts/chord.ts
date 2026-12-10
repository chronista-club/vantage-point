import { DIRECTIVE_TABLE } from './chord-table'

export interface DirectiveContext {
  exec(key: string): void
  selectLane?(n: number): void
}

export interface DirectiveKeyInput {
  metaKey: boolean
  ctrlKey: boolean
  altKey: boolean
  shiftKey: boolean
  key: string
}

// 非 Mac では Cmd が Ctrl に折り畳まれるため、Shift を通すと Ctrl+Shift+[ / ]（Scene cyclic）と
// 二重発火する。Shift 併用は一律 reject（d だけ例外 — quickPaneKeyOf）。
export function directiveKeyOf(
  e: DirectiveKeyInput,
  isMac: boolean,
): string | null {
  if (quickPaneKeyOf(e, isMac)) return 'd'
  const mod = isMac ? e.metaKey : e.ctrlKey
  if (!mod) return null
  // Alt 修飾は terminal の Opt+letter 入力 (π 等) と被るので reject。
  if (e.altKey) return null
  if (e.key === 'Meta' || e.key === 'Control') return null

  if (e.key.length !== 1) return null
  if (e.shiftKey) return null
  const key = e.key.toLowerCase()
  // d は quickPaneKeyOf だけが決める（非 Mac の素の Ctrl+D は Console の EOF ^D なので素通し）。
  if (key === 'd') return null

  return DIRECTIVE_TABLE[key] ? key : null
}

/** クイック追加（d）: Mac は ⌘D、非 Mac は Ctrl+Shift+D。修飾の余りは全て reject。 */
function quickPaneKeyOf(e: DirectiveKeyInput, isMac: boolean): boolean {
  if (e.key.toLowerCase() !== 'd' || e.altKey) return false
  return isMac
    ? e.metaKey && !e.ctrlKey && !e.shiftKey
    : e.ctrlKey && e.shiftKey && !e.metaKey
}

/** Command Palette 等の表記。d だけ非 Mac で Shift が要る。 */
export function directiveShortcutLabel(key: string, isMac: boolean): string {
  const upper = key.toUpperCase()
  if (key === 'd' && !isMac) return 'Ctrl+Shift+D'
  return isMac ? `⌘${upper}` : `Ctrl+${upper}`
}

// 数字は DIRECTIVE_TABLE に入れない（Command Palette の出典なので 9 個がノイズになる）。
// Alt は terminal の Opt 入力、Shift は記号と被るので reject。
export function laneShortcutKeyOf(
	e: DirectiveKeyInput,
	isMac: boolean,
): number | null {
	const mod = isMac ? e.metaKey : e.ctrlKey;
	if (!mod || e.altKey || e.shiftKey) return null;
	if (e.key.length !== 1 || e.key < "1" || e.key > "9") return null;
	return Number.parseInt(e.key, 10);
}

export function installDirectiveHandler(ctx: DirectiveContext): () => void {
  const handler = (event: Event): void => {
    const e = event as KeyboardEvent
    const isMac = navigator.platform.toUpperCase().includes('MAC')

    const lane = laneShortcutKeyOf(e, isMac)
    if (lane !== null) {
      if (!ctx.selectLane) return
      e.preventDefault()
      try {
        ctx.selectLane(lane)
      } catch (err) {
        console.warn('[directive] selectLane failed:', lane, err)
      }
      return
    }

    const key = directiveKeyOf(e, isMac)
    if (key === null) return

    e.preventDefault()
    try {
      ctx.exec(key)
    } catch (err) {
      console.warn('[directive] exec failed:', key, err)
    }
  }

  // capture phase で取って xterm.js / picker input 等の inner listener より先に判定
  window.addEventListener('keydown', handler, true)

  return () => {
    window.removeEventListener('keydown', handler, true)
  }
}
