import { createEffect, createMemo, createSignal, For, onCleanup, Show } from 'solid-js'
import { ReadonlyModel, postSettings, type SettingsContext } from './engine-settings-shared'
import type { AcpConfigOption } from './src/generated/AcpConfigOption'
import type { AcpConfigView } from './src/generated/AcpConfigView'
import type { AgySettings } from './src/generated/AgySettings'
import type { EngineSettings } from './src/generated/EngineSettings'

const AGY_AXES = ['model', 'thought_level', 'mode'] as const satisfies ReadonlyArray<keyof AgySettings>
type AgyAxis = (typeof AGY_AXES)[number]

const PENDING_TIMEOUT_MS = 20_000

export function agyAxes(view: AcpConfigView | null | undefined): AcpConfigOption[] {
  if (!view) return []
  return AGY_AXES.flatMap((axis) => {
    const opt = view.options.find((o) => o.id === axis)
    if (!opt) return []
    const known = opt.choices.some((c) => c.value === opt.current_value)
    return [
      known || !opt.current_value
        ? opt
        : { ...opt, choices: [...opt.choices, { value: opt.current_value, name: opt.current_value }] },
    ]
  })
}

export function agySettingsFor(axis: AgyAxis, value: string, engine: 'agy' | 'muse' = 'agy'): EngineSettings {
  return engine === 'muse' ? { muse: { [axis]: value } } : { agy: { [axis]: value } }
}

const isAgyAxis = (id: string): id is AgyAxis => (AGY_AXES as ReadonlyArray<string>).includes(id)

export function AgySettingsPanel(props: SettingsContext & { engine?: 'agy' | 'muse' }) {
  const engine = () => props.engine ?? 'agy'
  const view = () => props.rosterEntry()?.acp_config ?? null
  const axes = () => agyAxes(view()).filter((opt) => engine() === 'agy' || opt.id !== 'thought_level')
  const [pending, setPending] = createSignal<string | null>(null)
  let timer: ReturnType<typeof setTimeout> | undefined
  const clearPending = () => {
    if (timer) clearTimeout(timer)
    timer = undefined
    setPending(null)
  }
  // roster の中身（JSON）で比べて送信中を解く。roster は全 lane 共有なので、別 lane の更新で解くと応答前に select が開き、切替が順不同で engine に届く。
  // 中身が変わらない時は timeout で解く。
  const viewContent = createMemo(() => JSON.stringify(view()))
  createEffect(viewContent, clearPending, { defer: true })
  onCleanup(clearPending)
  const busy = () => props.lc.state.streaming || pending() !== null

  const change = (opt: AcpConfigOption, select: HTMLSelectElement) => {
    const value = select.value
    if (!isAgyAxis(opt.id) || value === opt.current_value) return
    if (!postSettings(props, agySettingsFor(opt.id, value, engine()))) {
      select.value = opt.current_value
      return
    }
    setPending(opt.id)
    timer = setTimeout(() => {
      select.value = opt.current_value
      setPending(null)
    }, PENDING_TIMEOUT_MS)
  }

  return (
    <Show when={axes().length > 0} fallback={<ReadonlyModel model={props.lc.state.header?.model ?? ''} />}>
      <For each={axes()}>
        {(opt) => (
          <select
            class="conversation-model-select"
            aria-label={`${engine()} ${opt.name}`}
            disabled={busy()}
            title={`${opt.name}（この session に適用 — 会話は続いたまま切り替わる）`}
            onChange={(e) => change(opt, e.currentTarget)}
          >
            <For each={opt.choices}>
              {(c) => (
                <option value={c.value} selected={c.value === opt.current_value} title={c.description ?? ''}>
                  {c.name}
                </option>
              )}
            </For>
          </select>
        )}
      </For>
      <Show when={view()?.error}>
        {(error) => (
          <span class="conversation-model-readonly conversation-settings-error" title={error()}>
            ⚠ 切替に失敗
          </span>
        )}
      </Show>
    </Show>
  )
}

export function MuseSettingsPanel(props: SettingsContext) {
  return <AgySettingsPanel {...props} engine="muse" />
}
