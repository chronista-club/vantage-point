import type { Pr } from './pr-list'

export interface LaneLinksView {
  host: HTMLElement
  lane: string | null
  visible: boolean
  urls: string[]
  pr: Pr | null
}
const EVENT = 'vp:lane-links-view'
declare global { interface Window { vpLaneLinksView?: LaneLinksView } }

export function publishLaneLinksView(view: LaneLinksView): void {
  window.vpLaneLinksView = view
  window.dispatchEvent(new CustomEvent(EVENT, { detail: view }))
}

export function onLaneLinksView(receive: (view: LaneLinksView) => void): () => void {
  const listener = (event: Event) => receive((event as CustomEvent<LaneLinksView>).detail)
  window.addEventListener(EVENT, listener)
  if (window.vpLaneLinksView) receive(window.vpLaneLinksView)
  return () => window.removeEventListener(EVENT, listener)
}
