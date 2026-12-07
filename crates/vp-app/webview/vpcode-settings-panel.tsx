import { Show } from 'solid-js'
import type { PickerChoice } from './console'
import { ModelSelect, ReadonlyModel, postSettings, type SettingsContext } from './engine-settings-shared'

export function VpcodeSettingsPanel(props: SettingsContext) {
  const state = () => props.lc.state
  const observedModel = (): string => state().header?.model ?? ''
  const modelChoices = (): ReadonlyArray<PickerChoice> => props.rosterEntry()?.model_choices ?? []
  return (
    <Show when={modelChoices().length > 0} fallback={<ReadonlyModel model={observedModel()} />}>
      <ModelSelect
        choices={modelChoices()}
        current={observedModel()}
        disabled={state().streaming}
        title="model（この session に適用 — 会話は transcript で継続したまま入れ替わる）"
        onChange={(value) => {
          if (value) postSettings(props, { vpcode: { model: value } })
        }}
      />
    </Show>
  )
}
