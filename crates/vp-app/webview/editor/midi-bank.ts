// nk2 のノブはモーター無しなので、ノブ位置と今の値が重なる（またぐ）までは値を動かさない（Pickup / soft takeover）。
import type { EditorField } from '@chronista-club/creo-ui-editor-host'
import { appFieldRegion } from './app-fields'
import type { EditorSection } from './EditorPanel'
import { editorSectionOf } from './field-spec'
import type { EditorFeedback } from '../fleet'

export const BANK_SIZE = 8
export const PICKUP_EPS = 1.5 / 127
const SAME_VALUE_EPS = 1e-6

export const SECTIONS: readonly EditorSection[] = ['THEME', 'SIDEBAR', 'CHAT', 'MIDI', 'COMPONENT']

const GROUP_NAMES: Record<string, string> = { Global: '配色・Boardの文字', Surface: '背景と面' }

const clamp = (n: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, n))

export function fieldsForSection(section: EditorSection, fields: readonly EditorField[], selectedIds: readonly string[] | undefined): EditorField[] {
  if (section === 'MIDI') return []
  if (section === 'COMPONENT') return selectedIds ? fields.filter(field => selectedIds.includes(field.id)) : []
  return fields.filter(field => editorSectionOf(field, appFieldRegion(field.id)) === section)
}

export function groupFields(fields: readonly EditorField[]): [string, EditorField[]][] {
  const groups = new Map<string, EditorField[]>()
  for (const field of fields) {
    const name = GROUP_NAMES[field.group ?? ''] ?? field.group ?? '調整'
    groups.set(name, [...(groups.get(name) ?? []), field])
  }
  return [...groups]
}

export function knobFieldsOf(fields: readonly EditorField[]): EditorField[] {
  return groupFields(fields).flatMap(([, group]) => group).filter(field => field.type === 'number')
}

export interface Bank { fields: EditorField[]; index: number; count: number }

export function bankOf(knobFields: readonly EditorField[], bankIndex: number): Bank {
  const count = Math.ceil(knobFields.length / BANK_SIZE)
  const index = clamp(Math.trunc(bankIndex) || 0, 0, Math.max(0, count - 1))
  return { fields: knobFields.slice(index * BANK_SIZE, (index + 1) * BANK_SIZE), index, count }
}

export function stepSection(section: EditorSection, delta: number): EditorSection {
  const index = SECTIONS.indexOf(section)
  const len = SECTIONS.length
  return SECTIONS[(((index + Math.trunc(delta)) % len) + len) % len]
}

export function stepBank(bankIndex: number, delta: number, count: number): number {
  return clamp(bankIndex + Math.trunc(delta), 0, Math.max(0, count - 1))
}

export function editorFeedbackOf(open: boolean, section: EditorSection, bank: Bank): EditorFeedback {
  if (!open) return { open: false, section: null, bank_index: 0, bank_count: 0, has_prev_bank: false, has_next_bank: false }
  // daemon 側は u8 — 範囲外を送ると FleetFeedback ごとデコードに失敗して LED 全体が止まるので、ここで収める
  const bankCount = Math.min(255, bank.count)
  const bankIndex = bankCount > 0 ? Math.min(bankCount, bank.index + 1) : 0
  return {
    open: true, section, bank_index: bankIndex, bank_count: bankCount,
    has_prev_bank: bankIndex > 1, has_next_bank: bankIndex > 0 && bankIndex < bankCount,
  }
}

export interface PickupSlot {
  fieldId: string | null
  armed: boolean
  lastKnobNorm: number | null
  lastAppliedValue: number | null
}

export const freshSlot = (fieldId: string | null): PickupSlot => ({ fieldId, armed: false, lastKnobNorm: null, lastAppliedValue: null })

export function slotFor(stored: PickupSlot | undefined, fieldId: string | null): PickupSlot {
  return stored && stored.fieldId === fieldId ? stored : freshSlot(fieldId)
}

export function releaseOnExternalChange(slot: PickupSlot, currentValue: unknown): PickupSlot {
  if (!slot.armed || slot.lastAppliedValue === null) return slot
  if (typeof currentValue === 'number' && Math.abs(currentValue - slot.lastAppliedValue) <= SAME_VALUE_EPS) return slot
  return freshSlot(slot.fieldId)
}

function decimalsOf(step: number): number {
  const text = String(step)
  const exp = /e-(\d+)$/.exec(text)
  if (exp) return Number(exp[1]) + (text.split('e')[0].split('.')[1]?.length ?? 0)
  return text.split('.')[1]?.length ?? 0
}

function knobValue(knobNorm: number, min: number, max: number, step: number | undefined): number {
  const norm = clamp(knobNorm, 0, 1)
  if (norm >= 1 - 1e-9) return max
  if (norm <= 1e-9) return min
  const raw = min + norm * (max - min)
  if (step === undefined || !Number.isFinite(step) || step <= 0) return raw
  const snapped = min + Math.round((raw - min) / step) * step
  return clamp(Number(snapped.toFixed(decimalsOf(step))), min, max)
}

/** 呼ぶ側は `value` を field に当てる前に返った `slot` を保存すること（当てた値の echo を外からの変更と見分けるため）。 */
export function applyKnobInput(slot: PickupSlot, field: EditorField, currentValue: unknown, knobNorm: number): { slot: PickupSlot; value: number | null } {
  const min = field.constraints?.min ?? 0
  const max = field.constraints?.max ?? 100
  if (!(max > min) || !Number.isFinite(knobNorm)) return { slot, value: null }
  const knob = clamp(knobNorm, 0, 1)
  if (!slot.armed) {
    const current = typeof currentValue === 'number' && Number.isFinite(currentValue) ? currentValue : min
    const target = clamp((current - min) / (max - min), 0, 1)
    const last = slot.lastKnobNorm
    const caught = last === null
      ? Math.abs(knob - target) <= PICKUP_EPS
      : (last <= target + PICKUP_EPS && knob >= target - PICKUP_EPS) || (last >= target - PICKUP_EPS && knob <= target + PICKUP_EPS)
    if (!caught) return { slot: { ...slot, lastKnobNorm: knob }, value: null }
  }
  const value = knobValue(knob, min, max, field.constraints?.step)
  return { slot: { fieldId: slot.fieldId, armed: true, lastKnobNorm: knob, lastAppliedValue: value }, value }
}
