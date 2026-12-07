// settings は丸ごと置換なので、片方だけ変えるときも他方を roster の intent から引き継いで送る（送らない = 既定に戻る）。
// streaming 中は disable — engine の入れ替えが進行中 turn を切る。
import { For, Show } from 'solid-js'

import type { ConversationSession, PickerChoice } from './console'
import type { ClaudeSettings } from './src/generated/ClaudeSettings'
import { ModelSelect, postIpc, postSettings, type SettingsContext } from './engine-settings-shared'

export function setPermissionMode(ctx: Pick<SettingsContext, 'lane' | 'session' | 'lc'>, mode: string): void {
  ctx.lc.set((s) => { s.permissionMode = mode })
  postIpc({ t: 'conversation:set_permission_mode', lane: ctx.lane, session: ctx.session, mode })
}

function claudeIntent(entry: ConversationSession | undefined): ClaudeSettings {
  const settings = entry?.settings
  return settings && 'claude' in settings ? settings.claude : {}
}

/** intent を優先し、無いときだけ実測に落とす — claude は header.model を次の turn の最初にしか出さず、切替直後の respawn では旧 model が見える。 */
export function claudeModelCurrent(entry: ConversationSession | undefined, observed: string): string {
  const settings = entry?.settings
  if (settings && 'claude' in settings) return settings.claude.model ?? ''
  return observed
}

export function ClaudeSettingsPanel(props: SettingsContext) {
  const state = () => props.lc.state
  const observedModel = (): string => state().header?.model ?? ''
  const intent = (): ClaudeSettings => claudeIntent(props.rosterEntry())
  const modelChoices = (): ReadonlyArray<PickerChoice> => props.rosterEntry()?.model_choices ?? []
  const effortChoices = (): ReadonlyArray<PickerChoice> => props.rosterEntry()?.effort_choices ?? []
  const permissionChoices = (): ReadonlyArray<PickerChoice> =>
    props.rosterEntry()?.permission_choices ?? []
  const currentPermMode = (): string => state().permissionMode ?? 'bypassPermissions'
  const send = (next: { model?: string; effort?: string }) => {
    const claude: ClaudeSettings = {}
    if (next.model) claude.model = next.model
    if (next.effort) claude.effort = next.effort
    postSettings(props, { claude })
  }
  return (
    <>
      <Show when={modelChoices().length > 0}>
        <ModelSelect
          choices={modelChoices()}
          current={claudeModelCurrent(props.rosterEntry(), observedModel())}
          disabled={state().streaming}
          title="model（この session に適用 — 会話は resume で継続したまま入れ替わる）"
          onChange={(value) => send({ model: value, effort: intent().effort })}
        />
      </Show>
      <Show when={effortChoices().length > 0}>
        <select
          class="conversation-model-select"
          aria-label="Claude effort"
          disabled={state().streaming}
          title="effort（この session に適用 — model と同じく resume で継続したまま入れ替わる）"
          onChange={(e) => send({ model: intent().model, effort: e.currentTarget.value })}
        >
          <For each={effortChoices()}>
            {(c) => (
              <option value={c.value} selected={(intent().effort ?? '') === c.value}>
                {c.label}
              </option>
            )}
          </For>
        </select>
      </Show>
      <Show when={permissionChoices().length > 0}>
        <select
          class="conversation-model-select"
          title="permission mode（この session に適用。表記は TUI と同一）"
          onChange={(e) => setPermissionMode(props, e.currentTarget.value)}
        >
          <For each={permissionChoices()}>
            {(c) => (
              <option value={c.value} selected={currentPermMode() === c.value}>
                {c.label}
              </option>
            )}
          </For>
        </select>
      </Show>
    </>
  )
}
