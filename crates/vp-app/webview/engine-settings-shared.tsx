// panel はここだけを import し、束ね役（engine-settings-panel）が panel を import する — この向きで循環 import を作らない。
import { For, Show } from 'solid-js'
import type { LaneChat } from './chat-model'
import type { ConversationSession, PickerChoice } from './console'
import type { EngineSettings } from './src/generated/EngineSettings'

export type SettingsContext = {
  lane: string
  session: number
  lc: LaneChat
  rosterEntry: () => ConversationSession | undefined
}

type Ipc = { postMessage(m: string): void }
// window でなく globalThis を引く（webview では同一。vitest の node 環境でも差し替えられる）
const ipc = (): Ipc | undefined => (globalThis as unknown as { ipc?: Ipc }).ipc

export function postSettings(
  ctx: Pick<SettingsContext, 'lane' | 'session'>,
  settings: EngineSettings | null,
  requestId?: string,
): boolean {
  const target = ipc()
  if (!target) return false
  target.postMessage(
    JSON.stringify({
      t: 'conversation:set_settings',
      lane: ctx.lane,
      session: ctx.session,
      settings,
      request_id: requestId,
    }),
  )
  return true
}

export function postIpc(message: Record<string, unknown>): boolean {
  const target = ipc()
  if (!target) return false
  target.postMessage(JSON.stringify(message))
  return true
}

export function ReadonlyModel(props: { model: string }) {
  return (
    <Show when={props.model}>
      <span class="conversation-model-readonly" title="model は engine 側で選択します（VP からは切替不可）">
        {props.model}
      </span>
    </Show>
  )
}

export function ModelSelect(props: {
  choices: ReadonlyArray<PickerChoice>
  current: string
  disabled: boolean
  title: string
  onChange: (value: string) => void
}) {
  const choices = (): ReadonlyArray<PickerChoice> => {
    const m = props.current
    return m && props.choices.length > 0 && !props.choices.some((c) => c.value === m)
      ? [...props.choices, { value: m, label: m }]
      : props.choices
  }
  return (
    <select
      class="conversation-model-select"
      disabled={props.disabled}
      title={props.title}
      onChange={(e) => props.onChange(e.currentTarget.value)}
    >
      <For each={choices()}>
        {(c) => (
          <option value={c.value} selected={c.value === props.current}>
            {c.label}
          </option>
        )}
      </For>
    </select>
  )
}
