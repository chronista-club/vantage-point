import { createSignal, onCleanup, type Accessor } from 'solid-js'
import { restorePins, type PinSettings } from '../midi-pins'

export interface MidiSettings {
  settings: Accessor<PinSettings>
  /** 保存値が届くまでは書かない。既定値で送ると保存済みのピンを上書きしてしまう。 */
  ready: Accessor<boolean>
  update(next: PinSettings): void
}

type MidiWindow = Window & { __vpMidiSettings?: unknown; ipc?: { postMessage(message: string): void } }

export function createMidiSettings(win: MidiWindow = window as MidiWindow): MidiSettings {
  const [settings, setSettings] = createSignal<PinSettings>(restorePins(win.__vpMidiSettings))
  const [ready, setReady] = createSignal(win.__vpMidiSettings !== undefined)
  // 送ったが配り直しがまだ戻っていない値（正規化した JSON）。スライダーを動かし続けている間に
  // 古い値の echo が後から届いても、手元の新しい値へ巻き戻さない。
  let inflight: string[] = []
  const receive = (value: unknown) => {
    const next = restorePins(value)
    const key = JSON.stringify(next)
    const at = inflight.indexOf(key)
    if (at >= 0) {
      inflight = inflight.slice(at + 1)
      if (inflight.length) return
    }
    setSettings(next)
    setReady(true)
  }
  const onSettings = (event: Event) => receive((event as CustomEvent).detail)
  win.addEventListener('vp:midi-settings', onSettings)
  onCleanup(() => win.removeEventListener('vp:midi-settings', onSettings))

  return {
    settings,
    ready,
    update(next) {
      if (!ready()) return
      const key = JSON.stringify(next)
      if (key === JSON.stringify(settings())) return
      setSettings(next)
      inflight.push(key)
      win.ipc?.postMessage(JSON.stringify({ t: 'midi:navigation', settings: key }))
    },
  }
}
