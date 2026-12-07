/**
 * board body の render API。markdown は marked を使う（creoui-md-view は wry で WASM の base URL 解決が落ちる）。
 * html item は `<iframe srcdoc sandbox="allow-scripts">` に隔離する。
 */

import { marked } from 'marked'
import { renderMermaidBlocks } from './mermaid-post'

const TARGET_SELECTOR = '#board-content'

export type ContentType = 'markdown' | 'text' | 'html'

function getTarget(): HTMLElement | null {
  return document.querySelector<HTMLElement>(TARGET_SELECTOR)
}

async function runMermaidPostProcess(container: HTMLElement): Promise<void> {
  await renderMermaidBlocks(container, { showErrors: true })
}

// token は書き写さず getComputedStyle で親から読む（creo-tokens.css との二重管理を避け、theme 変更に既存 item も追従する）。

const BASE_TOKENS = [
  '--color-text-primary',
  '--color-text-secondary',
  '--color-text-tertiary',
  '--color-surface-bg-base',
  '--color-surface-surface',
  '--color-surface-border-subtle',
  '--color-brand-primary',
  '--color-brand-primary-subtle',
  '--typography-family-sans',
  '--typography-family-mono',
  '--vp-font-sans',
] as const

function tokenBlock(): string {
  if (typeof document === 'undefined' || typeof getComputedStyle !== 'function') return ''
  const cs = getComputedStyle(document.documentElement)
  const decls = BASE_TOKENS.map((t) => `${t}:${cs.getPropertyValue(t).trim()}`)
    .filter((d) => !d.endsWith(':'))
    .join(';')
  return decls ? `:root{${decls}}` : ''
}

/** 素の semantic HTML を board の見た目にする土台。⚠️ セレクタは要素だけ（class を配ると AI がそれを使い始める）。 */
const BASE_STYLE = `
html,body{margin:0;padding:16px 20px;background:var(--color-surface-bg-base);
  color:var(--color-text-primary);font-size:13px;line-height:1.6;
  font-family:var(--vp-font-sans),var(--typography-family-sans);font-weight:300;}
h1{font-size:1.6rem;font-weight:500;margin:0 0 .5rem;color:var(--color-text-primary);}
h2{font-size:1.3rem;font-weight:500;margin:1.2rem 0 .5rem;}
h3{font-size:1.1rem;font-weight:500;margin:1rem 0 .4rem;}
p{margin:.5rem 0;color:var(--color-text-secondary);}
code{background:var(--color-surface-surface);padding:1px 5px;border-radius:3px;
  font-family:var(--typography-family-mono);font-size:.9em;}
pre{background:var(--color-surface-surface);padding:12px;border-radius:6px;overflow-x:auto;}
pre code{background:transparent;padding:0;}
a{color:var(--color-brand-primary);}
ul,ol{padding-left:1.5em;margin:.5rem 0;}
blockquote{border-left:3px solid var(--color-brand-primary-subtle);margin:.5rem 0;padding:0 1em;
  color:var(--color-text-tertiary);}
table{border-collapse:collapse;margin:.5rem 0;}
th,td{border:1px solid var(--color-surface-border-subtle);padding:4px 8px;}
th{font-weight:500;color:var(--color-text-primary);}
hr{border:0;border-top:1px solid var(--color-surface-border-subtle);margin:1rem 0;}
img{max-width:100%;}
`

export function boardHtmlPrelude(): string {
  return `<style>${tokenBlock()}${BASE_STYLE}</style>`
}

function toHtml(content: string, contentType: ContentType): string {
  if (contentType === 'markdown') {
    return marked.parse(content) as string
  }
  if (contentType === 'html') {
    // srcdoc 属性値なので & を先にエスケープする（逆順だと &quot; が二重エスケープ）。
    // 土台を先・作者 HTML を後に置き、作者の `<style>` を勝たせる。
    const escaped = (boardHtmlPrelude() + content)
      .replace(/&/g, '&amp;')
      .replace(/"/g, '&quot;')
    return `<iframe class="board-html-frame" sandbox="allow-scripts" srcdoc="${escaped}"></iframe>`
  }
  const span = document.createElement('span')
  span.textContent = content
  return span.outerHTML
}

export function renderBoard(content: string, contentType: ContentType = 'markdown'): void {
  const target = getTarget()
  if (!target) {
    console.warn('[vpPP] renderBoard: target not found:', TARGET_SELECTOR)
    return
  }
  target.innerHTML = toHtml(content, contentType)
  if (contentType === 'markdown') {
    void runMermaidPostProcess(target)
  }
  target.classList.toggle('board-content-html', contentType === 'html')
}

export function clearBoard(): void {
  const target = getTarget()
  if (!target) return
  target.innerHTML = ''
  target.classList.remove('board-content-html')
}

/** board body の末尾に append。`innerHTML +=` は既存 DOM の listener を破棄するので insertAdjacentHTML を使う。 */
export function appendBoard(content: string, contentType: ContentType = 'markdown'): void {
  const target = getTarget()
  if (!target) return
  target.insertAdjacentHTML('beforeend', toHtml(content, contentType))
  if (contentType === 'markdown') {
    void runMermaidPostProcess(target)
  }
}
