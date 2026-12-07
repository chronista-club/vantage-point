// creo-ui の既定 URL は 32000 固定だが、daemon の port（brew 32000 / dev 32100）は Rust が `window.__VP_LINK__` で渡す。
import type { LinkOptions } from '@chronista-club/creo-ui-editor-host'

export interface VpLinkGlobal {
  url?: unknown
  surface?: unknown
  app?: unknown
}

export function linkOptionsFrom(global: unknown): LinkOptions | undefined {
  if (!global || typeof global !== 'object') return undefined
  const g = global as VpLinkGlobal
  if (typeof g.url !== 'string' || !/^wss?:\/\//.test(g.url)) return undefined
  const out: LinkOptions = { url: g.url }
  if (typeof g.surface === 'string' && g.surface) out.surface = g.surface
  if (typeof g.app === 'string' && g.app) out.app = g.app
  return out
}

export function linkOptionsFromWindow(): LinkOptions | undefined {
  if (typeof window === 'undefined') return undefined
  return linkOptionsFrom((window as unknown as { __VP_LINK__?: unknown }).__VP_LINK__)
}
