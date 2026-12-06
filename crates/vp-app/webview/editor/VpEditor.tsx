import { EditorHostProvider, createComponentFieldResolver, useEditorHost, useEditorPicking, type EditorField, type EditorHost, type ThemeId } from '@chronista-club/creo-ui-editor-host'
import { Show, createEffect, createMemo, createSignal, getOwner, onCleanup, onSettled, untrack } from 'solid-js'
import { AppTokenBinds, isEditorManagedVar, isShellLayoutField } from './app-fields'
import { EditorPanel, type EditorSection, type KnobBadge } from './EditorPanel'
import { applyKnobInput, bankOf, editorFeedbackOf, fieldsForSection, knobFieldsOf, releaseOnExternalChange, slotFor, stepBank, stepSection, type PickupSlot } from './midi-bank'
import { isEditorScriptAction, type EditorFeedback, type FleetPayload, type ScriptAction } from '../fleet'
import { EDITOR_CSS } from './styles'
import { createMidiSettings, type MidiSettings } from './midi-settings'
import { linkOptionsFromWindow } from './link-config'
import { RUNTIME_NAMESPACE, clearRuntimeStorage, isThemeId, readThemeLibrary, themeBase, themeValues, writeThemeLibrary, type StoragePort, type ThemeLibrary, type Values } from './theme-store'

// Editor が :root に書いた変数を消す（テーマの切替で前のテーマの調整を持ち越さない）。app の分は field の宣言から
// 導く（app-fields.ts）— registry の行が同梱した field の変数も、行を足すだけで対象に入る（doc 87 §8.3）
function clearEditorStyles(): void {
  const style = document.documentElement.style
  for (const name of Array.from(style)) if (isEditorManagedVar(name)) style.removeProperty(name)
}

function validValue(field: EditorField, value: unknown): boolean {
  if (field.type === 'number') return typeof value === 'number' && Number.isFinite(value) &&
    (field.constraints?.min === undefined || value >= field.constraints.min) && (field.constraints?.max === undefined || value <= field.constraints.max)
  if (field.type === 'boolean') return typeof value === 'boolean'
  if (typeof value !== 'string') return false
  if (field.type === 'select') return field.constraints?.options?.includes(value) ?? false
  if (field.type === 'color') return !value || CSS.supports('color', value)
  return true
}

/** Recreate only the editor host on theme change: 0.8.1 caches the initial color palette. */
export function VpEditor() {
  // The palette must be in CSSOM before appFields/provider capture their initial colors.
  const style = document.createElement('style')
  style.textContent = EDITOR_CSS
  document.head.append(style)
  onCleanup(() => style.remove())
  let storage: StoragePort | undefined
  try { storage = window.localStorage } catch { /* unavailable in some WebViews */ }
  const current = document.documentElement.dataset.theme
  const initial = readThemeLibrary(storage, isThemeId(current) ? current : 'contrast-dark')
  const [library, setLibrary] = createSignal(initial)
  const [section, setSection] = createSignal<EditorSection>('THEME')
  // nk2 のノブのバンク。key（タブ / 選択）が変わったら 0 から — テーマを切り替えても（Provider を作り直しても）残す
  const [bank, setBank] = createSignal<BankPosition>({ key: '', index: 0 })
  const [storageError, setStorageError] = createSignal(false)
  // テーマ切替で Provider を作り直しても、MIDI 設定は Editor の寿命で 1 つ（保存先は session）
  const midi = createMidiSettings()
  const [mount, setMount] = createSignal({ id: initial.selected, base: themeBase(initial), open: false })
  let activeHost: EditorHost | undefined

  const persist = (update: ThemeLibrary | ((current: ThemeLibrary) => ThemeLibrary)) => {
    const next = setLibrary(update)
    setStorageError(!writeThemeLibrary(storage, next))
  }
  const prepare = (base: ThemeId) => {
    clearEditorStyles()
    clearRuntimeStorage(storage)
    document.documentElement.dataset.theme = base
    document.documentElement.dataset.vpEditorTheme = base
  }
  prepare(themeBase(initial))

  const activate = (id: string, source = library()) => {
    const next = { ...source, selected: id }
    if (!isThemeId(id) && !next.custom.some(theme => theme.id === id)) return
    const open = activeHost?.mode() === 'on'
    persist(next)
    prepare(themeBase(next))
    setMount({ id, base: themeBase(next), open })
  }
  const save = (name: string): string | undefined => {
    const trimmed = name.trim()
    if (!trimmed || trimmed.length > 80) return '名前を 1〜80 文字で入力してください。'
    if (library().custom.some(theme => theme.name === trimmed)) return '同じ名前があります。別の名前にするか「変更を保存」を使ってください。'
    const id = `custom:${crypto.randomUUID()}`
    const values = { ...themeValues(library()) }
    const custom = { id, name: trimmed, base: themeBase(library()), values }
    activate(id, { ...library(), custom: [...library().custom, custom], drafts: { ...library().drafts, [id]: values } })
    return undefined
  }
  const updateSaved = () => persist({ ...library(), custom: library().custom.map(theme => theme.id === library().selected ? { ...theme, values: { ...themeValues(library()) } } : theme) })
  const restoreSaved = () => {
    const id = library().selected
    const values = library().custom.find(theme => theme.id === id)?.values ?? {}
    activate(id, { ...library(), drafts: { ...library().drafts, [id]: { ...values } } })
  }
  return <>
    <Show when={mount()} keyed>{profile => <EditorHostProvider config={{
      initialMode: profile.open ? 'on' : 'off', localStorageNamespace: RUNTIME_NAMESPACE,
      // Editor Link (doc 86): Rust が置いた __VP_LINK__ があれば daemon の hub に面として繋ぐ。
      // MCP の editor_* と机の機材はこの線で届く（旧 window.vpEditorHost 経由の JS 評価は撤去）
      link: linkOptionsFromWindow(),
      // editor-host 0.9.0+: click の捕捉は provider 内部の picking が gate する（切替は useEditorPicking、
      // 0.11.0 で export）。旧 0.8.x では selectionRoot を null に切替えて捕捉を止めていたが、その役は provider に移った
    }}>
      <AppTokenBinds />
      <EditorSession library={library} persist={persist}
        section={section} setSection={setSection} bank={bank} setBank={setBank} storageError={storageError}
        activate={activate} save={save} updateSaved={updateSaved} restoreSaved={restoreSaved} midi={midi}
        expose={host => { activeHost = host }} />
    </EditorHostProvider>}</Show>
  </>
}

/** ノブのバンク位置。`key` はタブ（COMPONENT は選択した field も）— 変わったら `index` は読まずに 0 から。 */
type BankPosition = { key: string; index: number }

type SessionProps = {
  library: () => ThemeLibrary; persist(update: ThemeLibrary | ((current: ThemeLibrary) => ThemeLibrary)): void;
  section: () => EditorSection; setSection(section: EditorSection): void;
  bank: () => BankPosition; setBank(bank: BankPosition): void;
  storageError: () => boolean; activate(id: string): void; save(name: string): string | undefined;
  updateSaved(): void; restoreSaved(): void; expose(host: EditorHost): void; midi: MidiSettings;
}

function EditorSession(props: SessionProps) {
  const host = useEditorHost()
  // 「画面から選ぶ」の主語は provider の picking（editor-host 0.9.0+、useEditorPicking は 0.11.0 で export）。
  // toggle は選択と hover も消し、選び終えると provider 側が自動で解除する（onSelected: cancelPicking）
  const pick = useEditorPicking()
  const picking = pick.active
  const setPicking = (on: boolean) => {
    if (on) { if (!pick.active()) pick.toggle() }
    else pick.cancel()
  }
  const resolver = createComponentFieldResolver({ host, owner: getOwner(), root: () => document.body })
  // window.vpEditorHost — DevTools と test（editor-theme.test.ts / editor-midi.test.ts）が host を触る手掛かり。
  // Rust 側はこれを読まなくなった（doc 86: MCP editor_* は daemon の Link hub から WebSocket で届く）
  const bridgeWindow = window as unknown as { vpEditorHost?: EditorHost }
  bridgeWindow.vpEditorHost = host
  props.expose(host)
  onCleanup(() => { if (bridgeWindow.vpEditorHost === host) delete bridgeWindow.vpEditorHost })
  const seen = new Set<string>()
  let restoring = false
  const restoreFields = (fields: ReturnType<typeof host.fields>) => {
    untrack(() => {
      const values = themeValues(props.library())
      restoring = true
      try {
        // 幅（shell.leftEdge.* / shell.rightEdge.*）はテーマではない — 持ち主は shell-layout で、Editor の値は
        // bindShellLayoutFields が今の幅に合わせている。ここで初期値・保存値を当てると復元済みの幅を潰す
        const added = fields.filter(field => !seen.has(field.id) && !isShellLayoutField(field.id))
        // Initialize the whole family first: a default surface field removes its inline color.
        // Doing this between saved hue/color writes would erase an earlier restored value.
        for (const field of added) {
          seen.add(field.id)
          host.setValue(field.id, field.initial)
        }
        for (const field of added) {
          const value = values[field.id]
          if (validValue(field, value)) host.setValue(field.id, value)
        }
      } finally { restoring = false }
    })
  }
  createEffect(() => host.fields().slice(), restoreFields)
  onCleanup(host.onAnyChange((id, value) => {
    if (restoring || isShellLayoutField(id)) return
    const field = host.getField(id)
    if (!field || !validValue(field, value)) return
    // 同じ native patch 内の更新を、まだ未反映の draft にも積み重ねる。
    props.persist(library => {
      const values: Values = { ...themeValues(library) }
      if (value === field.initial) delete values[id]
      else values[id] = value as Values[string]
      if (id.startsWith('color.surface.')) {
        // Hue/chroma and individual surface controls share CSS properties. Capture their
        // effective colors so either edit order (including a per-color reset) round-trips.
        const adjusted = ['color.surface.hue', 'color.surface.chroma'].some(key => host.getValue(key) !== host.getField(key)?.initial)
        const computed = getComputedStyle(document.documentElement)
        const colors = host.fields().filter(item => item.id.startsWith('color.surface.') && item.type === 'color')
          .map(item => ({ field: item, value: computed.getPropertyValue(`--${item.id.replaceAll('.', '-')}`).trim() }))
        for (const color of colors) {
          if (!color.value) continue
          host.setValue(color.field.id, color.value, { silent: true })
          if (!adjusted && color.value === color.field.initial) delete values[color.field.id]
          else values[color.field.id] = color.value
        }
      }
      return { ...library, drafts: { ...library.drafts, [library.selected]: values } }
    })
  }))

  // Restore lazy component fields as their elements appear, without requiring a pick first.
  onSettled(() => {
    const restoreComponents = () => {
      const values = themeValues(props.library())
      const pending = resolver.knobs().filter(knob => Object.hasOwn(values, knob.id) && !host.getField(knob.id))
      for (const id of new Set(pending.map(knob => knob.component))) {
        if (resolver.components().some(component => component.id === id)) resolver.selectComponent(id)
      }
    }
    restoreComponents()
    const observer = new MutationObserver(restoreComponents)
    observer.observe(document.body, { childList: true, subtree: true })
    return () => observer.disconnect()
  })
  createEffect(() => ({ mode: host.mode(), selection: host.selection() }), ({ mode, selection }) => {
    if (mode === 'off') setPicking(false)
    if (selection) {
      setPicking(false)
      host.setHover(null)
    }
  })
  onSettled(() => {
    const cancelPick = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && picking()) {
        event.preventDefault()
        event.stopImmediatePropagation()
        setPicking(false)
        host.setHover(null)
      }
    }
    window.addEventListener('keydown', cancelPick, true)
    return () => window.removeEventListener('keydown', cancelPick, true)
  })
  const knobs = createKnobBank(host, props, setPicking)
  return <EditorPanel {...props} picking={picking} setPicking={setPicking} host={host} resolver={resolver}
    knobOf={knobs.knobOf} knobBank={knobs.bank} stepKnobBank={knobs.stepBank} />
}

/**
 * nanoKONTROL2 のノブ 1〜8 × Editor（mem_1Chjh4usRFZUNtzKs7TqAU）。
 * - 割り当て: 開いているタブの数値フィールドを画面の上から 8 個ずつ（midi-bank.ts）
 * - 下り: Luau の Editor 系 ScriptAction（`vp:midi-navigation`）をここで拾う。値はマウス操作（EditorPanel の
 *   FieldControl）と同じ host.setValue に通す — その先（テーマ draft の保存など）はマウスと同じ道を通る
 * - 上り: { open, section, bank } を `vp:midi-editor`（+ `__vpMidiEditor`）で gallery の feedback に載せる
 */
function createKnobBank(host: EditorHost, props: SessionProps, setPicking: (on: boolean) => void) {
  const selectedIds = () => host.selection()?.fieldIds
  const bankKey = () => props.section() === 'COMPONENT' ? `COMPONENT:${(selectedIds() ?? []).join(',')}` : props.section()
  const knobFields = createMemo(() => knobFieldsOf(fieldsForSection(props.section(), host.fields(), selectedIds())))
  const bank = createMemo(() => bankOf(knobFields(), props.bank().key === bankKey() ? props.bank().index : 0))

  // Pickup の正本は素の配列（同期で読み書きする）。Solid の signal は flush まで書き込みが読みに出ないので、
  // host.setValue → onAnyChange が同期で戻った時に古い状態を読んで「外からの変更」と誤認しないようにする。
  // 表示（バッジの armed）にだけ signal へ写す
  let slots: PickupSlot[] = []
  const [armed, setArmed] = createSignal<Record<string, boolean>>({})
  const publish = () => setArmed(Object.fromEntries(slots.filter(slot => slot?.fieldId).map(slot => [slot.fieldId, slot.armed])))
  const resetPickup = () => { slots = []; publish() }

  // 割り当てが変わったら（タブ / バンク / 選択）、Editor を開閉したら、全スロットを待機に戻す
  createEffect(() => `${host.mode()}\u0000${bank().fields.map(field => field.id).join('\u0000')}`, () => resetPickup())

  // マウス・直接入力・↺・MCP の editor_set で値が動いたら、そのスロットだけ待機に戻す
  onCleanup(host.onAnyChange((id, value) => {
    let changed = false
    slots = slots.map(slot => {
      if (slot?.fieldId !== id) return slot
      const next = releaseOnExternalChange(slot, value)
      changed ||= next !== slot
      return next
    })
    if (changed) publish()
  }))

  const moveBank = (delta: number) => {
    const current = bank()
    const index = stepBank(current.index, delta, current.count)
    if (index === current.index) return
    props.setBank({ key: bankKey(), index })
    // 新しいバンクの先頭を見える所へ（要素は全部描画済み — 変わるのはバッジだけ）
    const first = bankOf(knobFields(), index).fields[0]?.id
    const element = first ? Array.from(document.querySelectorAll<HTMLElement>('.vp-editor-content .vp-editor-field')).find(el => el.dataset.field === first) : undefined
    try { element?.scrollIntoView?.({ block: 'nearest', behavior: 'smooth' }) } catch { /* scrollIntoView の無い環境 */ }
  }

  const handle = (action: ScriptAction) => {
    const open = host.mode() === 'on'
    switch (action.type) {
      case 'toggle_editor':
        if (open) host.disable()
        else host.enable()
        return
      case 'step_editor_tab':
        if (!open || !Number.isInteger(action.delta) || action.delta === 0) return
        props.setSection(stepSection(props.section(), action.delta))
        setPicking(false)
        host.setHover(null)
        return
      case 'step_editor_bank':
        if (open && Number.isInteger(action.delta)) moveBank(action.delta)
        return
      case 'set_editor_knob': {
        if (!open || !Number.isInteger(action.slot) || typeof action.value !== 'number') return
        const index = action.slot - 1
        const field = bank().fields[index]
        if (!field) return
        const result = applyKnobInput(slotFor(slots[index], field.id), field, host.getValue(field.id), action.value)
        // 当てる前に保存する（当てた値の onAnyChange を外からの変更と見分けるため）
        slots = [...slots]
        slots[index] = result.slot
        publish()
        if (result.value !== null) host.setValue(field.id, result.value)
        return
      }
    }
  }

  onSettled(() => {
    const onNavigation = (event: Event) => {
      const payload = (event as CustomEvent<FleetPayload>).detail
      if (payload?.kind !== 'script_action' || !isEditorScriptAction(payload.action)) return
      if (document.documentElement.dataset.midiTarget === 'false') return
      event.preventDefault()
      handle(payload.action!)
    }
    // 別の window が MIDI target になったら、戻ってきた時に値が飛ばないよう全部待機に戻す
    const onTarget = (event: Event) => { if ((event as CustomEvent<boolean>).detail === false) resetPickup() }
    window.addEventListener('vp:midi-navigation', onNavigation)
    window.addEventListener('vp:midi-target', onTarget)
    return () => {
      window.removeEventListener('vp:midi-navigation', onNavigation)
      window.removeEventListener('vp:midi-target', onTarget)
    }
  })

  // 上り: 変わった時だけ配る（gallery が fleet:feedback の editor に載せる）
  let lastJson = ''
  createEffect(() => editorFeedbackOf(host.mode() === 'on', props.section(), bank()), feedback => {
    const json = JSON.stringify(feedback)
    if (json === lastJson) return
    lastJson = json
    const target = window as unknown as { __vpMidiEditor?: EditorFeedback }
    target.__vpMidiEditor = feedback
    window.dispatchEvent(new CustomEvent('vp:midi-editor', { detail: feedback }))
  })

  const knobOf = (fieldId: string): KnobBadge | undefined => {
    const index = bank().fields.findIndex(field => field.id === fieldId)
    return index < 0 ? undefined : { slot: index + 1, armed: armed()[fieldId] === true }
  }
  return { knobOf, bank, stepBank: moveBank }
}
