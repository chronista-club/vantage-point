/**
 * nanoKONTROL2 のノブ 1〜8 × VP Editor — 割り当てと Pickup の純粋計算（data / calculations）。
 *
 * - **割り当て（B案、mako 裁定 2026-12-06）**: 開いているタブで画面に出ている数値フィールドを、上から 8 個ずつ
 *   区切った「バンク」に機械的に割り当てる。見出し（group）の境目は気にしない — どのスライダーが何番かは
 *   ノブ番号バッジ `1`〜`8` が示す（必須条件）。
 * - **Pickup（soft takeover）**: nk2 のノブはモーター付きではないので、ノブの位置と今の値が重なる（または
 *   またぐ）までは値を動かさない。重なった後は追従する。
 *
 * 正本は Editor 側（VpEditor.tsx）。ここは状態を持たず、入力から次の状態を返すだけ。
 */
import type { EditorField } from '@chronista-club/creo-ui-editor-host'
import { appFieldRegion } from './app-fields'
import type { EditorSection } from './EditorPanel'
import { editorSectionOf } from './field-spec'
import type { EditorFeedback } from '../fleet'

/** ノブの本数 = 1 バンクの大きさ。 */
export const BANK_SIZE = 8
/** Pickup の許容幅（7-bit CC の 1 目盛り強）。 */
export const PICKUP_EPS = 1.5 / 127
/** 外からの変更とみなさない誤差（自分が当てた値との比較）。 */
const SAME_VALUE_EPS = 1e-6

/** タブの並び（EditorPanel のタブと同じ順）。 */
export const SECTIONS: readonly EditorSection[] = ['THEME', 'SIDEBAR', 'CHAT', 'MIDI', 'COMPONENT']

const GROUP_NAMES: Record<string, string> = { Global: '配色・Boardの文字', Surface: '背景と面' }

const clamp = (n: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, n))

/** タブに出す field（EditorPanel の描画と、ノブの割り当ての両方がこれを使う）。 */
export function fieldsForSection(section: EditorSection, fields: readonly EditorField[], selectedIds: readonly string[] | undefined): EditorField[] {
  if (section === 'MIDI') return []
  if (section === 'COMPONENT') return selectedIds ? fields.filter(field => selectedIds.includes(field.id)) : []
  return fields.filter(field => editorSectionOf(field, appFieldRegion(field.id)) === section)
}

/** 画面の見出し（group）で束ねる。並びは各 group が最初に現れた順、group 内は元の順。 */
export function groupFields(fields: readonly EditorField[]): [string, EditorField[]][] {
  const groups = new Map<string, EditorField[]>()
  for (const field of fields) {
    const name = GROUP_NAMES[field.group ?? ''] ?? field.group ?? '調整'
    groups.set(name, [...(groups.get(name) ?? []), field])
  }
  return [...groups]
}

/** ノブに割り当てる field = 画面の上から順の数値フィールド。 */
export function knobFieldsOf(fields: readonly EditorField[]): EditorField[] {
  return groupFields(fields).flatMap(([, group]) => group).filter(field => field.type === 'number')
}

/** 今のバンク（`index` は 0-based、`count` は総数）。 */
export interface Bank { fields: EditorField[]; index: number; count: number }

export function bankOf(knobFields: readonly EditorField[], bankIndex: number): Bank {
  const count = Math.ceil(knobFields.length / BANK_SIZE)
  const index = clamp(Math.trunc(bankIndex) || 0, 0, Math.max(0, count - 1))
  return { fields: knobFields.slice(index * BANK_SIZE, (index + 1) * BANK_SIZE), index, count }
}

/** タブ移動は循環（片方のボタンだけでも一周できる）。 */
export function stepSection(section: EditorSection, delta: number): EditorSection {
  const index = SECTIONS.indexOf(section)
  const len = SECTIONS.length
  return SECTIONS[(((index + Math.trunc(delta)) % len) + len) % len]
}

/** バンク移動は端で止める（◀◀ / ▶▶ の LED = 「そちらへ移れる」と一致させる）。 */
export function stepBank(bankIndex: number, delta: number, count: number): number {
  return clamp(bankIndex + Math.trunc(delta), 0, Math.max(0, count - 1))
}

/** Luau の `state.editor` に上げる形（daemon `vp_midi_script::EditorSnapshot` と同じ形）。 */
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

// ---------- Pickup ----------

/** ノブ 1 本分の Pickup 状態。 */
export interface PickupSlot {
  fieldId: string | null
  /** ノブが今の値を捕まえて、追従している */
  armed: boolean
  /** 前回のノブ位置（0..1）。未入力なら null */
  lastKnobNorm: number | null
  /** 追従中に自分が当てた値（外からの変更を見分ける） */
  lastAppliedValue: number | null
}

export const freshSlot = (fieldId: string | null): PickupSlot => ({ fieldId, armed: false, lastKnobNorm: null, lastAppliedValue: null })

/** 割り当てが変わっていれば新品として読む（タブ / バンク / 選択のどこで変わってもリセットが漏れない）。 */
export function slotFor(stored: PickupSlot | undefined, fieldId: string | null): PickupSlot {
  return stored && stored.fieldId === fieldId ? stored : freshSlot(fieldId)
}

/** 追従中に、自分の当てた値と違う値になった = 外から変えられた。待機に戻す（次にノブを回した時の値飛びを防ぐ）。 */
export function releaseOnExternalChange(slot: PickupSlot, currentValue: unknown): PickupSlot {
  if (!slot.armed || slot.lastAppliedValue === null) return slot
  if (typeof currentValue === 'number' && Math.abs(currentValue - slot.lastAppliedValue) <= SAME_VALUE_EPS) return slot
  return freshSlot(slot.fieldId)
}

/** step の小数桁（`0.05` → 2、`1e-3` → 3）。 */
function decimalsOf(step: number): number {
  const text = String(step)
  const exp = /e-(\d+)$/.exec(text)
  if (exp) return Number(exp[1]) + (text.split('e')[0].split('.')[1]?.length ?? 0)
  return text.split('.')[1]?.length ?? 0
}

/** ノブ位置 → field の値（step に丸め、端は min / max に届く）。 */
function knobValue(knobNorm: number, min: number, max: number, step: number | undefined): number {
  const norm = clamp(knobNorm, 0, 1)
  if (norm >= 1 - 1e-9) return max
  if (norm <= 1e-9) return min
  const raw = min + norm * (max - min)
  if (step === undefined || !Number.isFinite(step) || step <= 0) return raw
  const snapped = min + Math.round((raw - min) / step) * step
  return clamp(Number(snapped.toFixed(decimalsOf(step))), min, max)
}

/**
 * ノブ入力 1 回分。`value` が null なら値は動かさない（まだ重なっていない）。
 * 呼ぶ側は、`value` を field に当てる **前に** 返った `slot` を保存すること（当てた値の echo を外からの変更と
 * 見分けるため）。
 */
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
