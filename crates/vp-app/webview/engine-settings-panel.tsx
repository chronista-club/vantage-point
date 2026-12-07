import { Show, type Component } from 'solid-js'
import { Dynamic } from '@solidjs/web'
import { GrokSettingsPanel } from './grok-settings-panel'
import { AgySettingsPanel, MuseSettingsPanel } from './agy-settings-panel'
import { ClaudeSettingsPanel } from './claude-settings-panel'
import { CodexSettingsPanel } from './codex-settings-panel'
import { VpcodeSettingsPanel } from './vpcode-settings-panel'
import { ReadonlyModel, type SettingsContext } from './engine-settings-shared'

export type { SettingsContext } from './engine-settings-shared'

export const ENGINE_SETTINGS_PANELS: Readonly<Record<string, Component<SettingsContext>>> = {
  claude: ClaudeSettingsPanel,
  codex: CodexSettingsPanel,
  vpcode: VpcodeSettingsPanel,
  agy: AgySettingsPanel,
  muse: MuseSettingsPanel,
  grok: GrokSettingsPanel,
}

export function EngineSettingsPanel(props: SettingsContext) {
  const panel = () => {
    const agent = props.rosterEntry()?.agent ?? ''
    return Object.hasOwn(ENGINE_SETTINGS_PANELS, agent) ? ENGINE_SETTINGS_PANELS[agent] : undefined
  }
  return (
    <Show when={panel()} fallback={<ReadonlyModel model={props.lc.state.header?.model ?? ''} />}>
      {(p) => <Dynamic component={p()} {...props} />}
    </Show>
  )
}
