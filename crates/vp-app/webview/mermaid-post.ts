import mermaid from 'mermaid'

let initialized = false

function ensureInitialized(): void {
  if (initialized) return
  initialized = true
  mermaid.initialize({
    startOnLoad: false,
    securityLevel: 'loose',
    theme: 'dark',
  })
}

let idSeq = 0

const svgCache = new Map<string, string>()

function replaceWithSvg(target: Element, svg: string): void {
  const wrap = document.createElement('div')
  wrap.className = 'creo-md-mermaid'
  wrap.innerHTML = svg
  target.replaceWith(wrap)
}

export async function renderMermaidBlocks(
  container: HTMLElement,
  opts: { showErrors: boolean },
): Promise<void> {
  const blocks = container.querySelectorAll<HTMLElement>('code.language-mermaid')
  if (blocks.length === 0) return
  ensureInitialized()
  for (const code of Array.from(blocks)) {
    const src = code.textContent ?? ''
    if (!src.trim()) continue
    const replaceTarget = code.closest('pre') ?? code
    const cached = svgCache.get(src)
    if (cached !== undefined) {
      replaceWithSvg(replaceTarget, cached)
      continue
    }
    const id = `pp-mermaid-${idSeq++}`
    try {
      const { svg } = await mermaid.render(id, src)
      svgCache.set(src, svg)
      // await 中に container が再構築されていたら（chat の chunk 更新）置換先は document に居ない — 何もしない（次回 cache で拾う）。
      if (replaceTarget.isConnected) replaceWithSvg(replaceTarget, svg)
    } catch (e) {
      // mermaid.render は失敗時、document.body に挿した作業用要素を残すことがある。掃除してから error 表示へ。
      document.getElementById(`d${id}`)?.remove()
      if (!opts.showErrors) continue
      console.warn('[mermaid-post] render failed', e)
      if (!replaceTarget.isConnected) continue
      const errEl = document.createElement('pre')
      errEl.className = 'creo-md-mermaid-error'
      errEl.textContent = `mermaid render error: ${String(e)}\n\n${src}`
      replaceTarget.replaceWith(errEl)
    }
  }
}
