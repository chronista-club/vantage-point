/** nk2 × Editor: ノブ 1〜8 の割り当て（B案 = 表示順に 8 個ずつ）と Pickup（soft takeover）の純粋計算。 */
import type { EditorField } from '@chronista-club/creo-ui-editor-host'
import { describe, expect, it } from 'vitest'
import {
  BANK_SIZE, PICKUP_EPS, applyKnobInput, bankOf, editorFeedbackOf, fieldsForSection, freshSlot, groupFields,
  knobFieldsOf, releaseOnExternalChange, slotFor, stepBank, stepSection,
} from './midi-bank'

const num = (id: string, group = 'G', constraints: EditorField['constraints'] = { min: 0, max: 100, step: 1 }): EditorField =>
  ({ id, label: id, type: 'number', initial: 0, group, constraints } as EditorField)
const color = (id: string, group = 'G'): EditorField => ({ id, label: id, type: 'color', initial: '#000', group } as EditorField)
const nums = (n: number) => Array.from({ length: n }, (_, i) => num(`f${i + 1}`))

describe('B案: 表示順の数値フィールドを 8 個ずつ', () => {
  it('0 / 5 / 7 / 8 / 15 件のバンク数', () => {
    expect(bankOf([], 0)).toEqual({ fields: [], index: 0, count: 0 })
    expect(bankOf(nums(5), 0).count).toBe(1)
    expect(bankOf(nums(7), 0).fields.map(f => f.id)).toEqual(['f1', 'f2', 'f3', 'f4', 'f5', 'f6', 'f7'])
    expect(bankOf(nums(8), 0).count).toBe(1)
    const two = nums(15)
    expect(bankOf(two, 0)).toMatchObject({ index: 0, count: 2 })
    expect(bankOf(two, 0).fields).toHaveLength(BANK_SIZE)
    expect(bankOf(two, 1).fields.map(f => f.id)).toEqual(['f9', 'f10', 'f11', 'f12', 'f13', 'f14', 'f15'])
  })

  it('bankIndex は 0..count-1 にクランプ', () => {
    expect(bankOf(nums(15), 5).index).toBe(1)
    expect(bankOf(nums(15), -3).index).toBe(0)
    expect(bankOf([], 4).index).toBe(0)
  })

  it('color などの数値以外は除き、並びは画面の group 順に従う', () => {
    // 登録順は A, B, A だが、画面は group で束ねるので A, A, B
    const fields = [num('a1', 'A'), color('c', 'A'), num('b1', 'B'), num('a2', 'A')]
    expect(groupFields(fields).map(([name, fs]) => [name, fs.map(f => f.id)]))
      .toEqual([['A', ['a1', 'c', 'a2']], ['B', ['b1']]])
    expect(knobFieldsOf(fields).map(f => f.id)).toEqual(['a1', 'a2', 'b1'])
  })

  it('group 名は表示名に寄せ、無ければ「調整」', () => {
    const fields = [num('x', 'Global'), { ...num('y'), group: undefined } as EditorField]
    expect(groupFields(fields).map(([name]) => name)).toEqual(['配色・Boardの文字', '調整'])
  })

  it('タブの field: 互換のためだけの field（HIDDEN）は THEME にも出ない', () => {
    const fields = [num('typography.scale'), num('typography.size.xs'), num('chat.text.body')]
    expect(fieldsForSection('THEME', fields, undefined).map(f => f.id)).toEqual(['typography.scale'])
    expect(fieldsForSection('CHAT', fields, undefined).map(f => f.id)).toEqual(['chat.text.body'])
    expect(fieldsForSection('MIDI', fields, undefined)).toEqual([])
  })

  it('COMPONENT は選択した field だけ（未選択なら空）', () => {
    const fields = [num('a'), num('b')]
    expect(fieldsForSection('COMPONENT', fields, undefined)).toEqual([])
    expect(fieldsForSection('COMPONENT', fields, ['b']).map(f => f.id)).toEqual(['b'])
  })
})

describe('タブ・バンクの移動', () => {
  it('タブは循環する', () => {
    expect(stepSection('THEME', 1)).toBe('SIDEBAR')
    expect(stepSection('THEME', -1)).toBe('COMPONENT')
    expect(stepSection('COMPONENT', 1)).toBe('THEME')
  })
  it('バンクは端で止まる', () => {
    expect(stepBank(0, 1, 2)).toBe(1)
    expect(stepBank(1, 1, 2)).toBe(1)
    expect(stepBank(0, -1, 2)).toBe(0)
    expect(stepBank(0, 1, 0)).toBe(0)
  })
})

describe('上りの Editor 状態（Luau の state.editor）', () => {
  it('閉じていれば全部 0 / null', () => {
    expect(editorFeedbackOf(false, 'THEME', { fields: [], index: 1, count: 2 })).toEqual({
      open: false, section: null, bank_index: 0, bank_count: 0, has_prev_bank: false, has_next_bank: false,
    })
  })
  it('bank_index は 1-based、前後の可否', () => {
    const first = { fields: nums(8), index: 0, count: 2 }
    expect(editorFeedbackOf(true, 'THEME', first)).toEqual({
      open: true, section: 'THEME', bank_index: 1, bank_count: 2, has_prev_bank: false, has_next_bank: true,
    })
    expect(editorFeedbackOf(true, 'THEME', { ...first, index: 1 })).toMatchObject({ bank_index: 2, has_prev_bank: true, has_next_bank: false })
  })
  it('daemon の u8 に収める（範囲外だと FleetFeedback ごと読めなくなる）', () => {
    expect(editorFeedbackOf(true, 'THEME', { fields: [], index: 299, count: 300 })).toMatchObject({ bank_index: 255, bank_count: 255 })
  })
  it('数値フィールドが 0 件のタブは bank 0', () => {
    expect(editorFeedbackOf(true, 'MIDI', { fields: [], index: 0, count: 0 })).toMatchObject({
      open: true, section: 'MIDI', bank_index: 0, bank_count: 0, has_prev_bank: false, has_next_bank: false,
    })
  })
})

describe('Pickup（ノブが今の値と重なるまで値を動かさない）', () => {
  const field = num('f') // 0..100 step 1
  const at = (v: number) => v / 100

  it('未捕捉: 初回で離れていれば値は動かさず、ノブ位置だけ覚える', () => {
    const r = applyKnobInput(freshSlot('f'), field, 50, 0.1)
    expect(r.value).toBeNull()
    expect(r.slot).toEqual({ fieldId: 'f', armed: false, lastKnobNorm: 0.1, lastAppliedValue: null })
  })

  it('下から上へ今の値を横切った瞬間に捕捉して反映', () => {
    let r = applyKnobInput(freshSlot('f'), field, 50, at(20))
    r = applyKnobInput(r.slot, field, 50, at(40))
    expect(r.value).toBeNull()
    r = applyKnobInput(r.slot, field, 50, at(55))
    expect(r.slot.armed).toBe(true)
    expect(r.value).toBe(55)
    expect(r.slot.lastAppliedValue).toBe(55)
    // 捕捉後はそのまま追従
    r = applyKnobInput(r.slot, field, 55, at(10))
    expect(r.value).toBe(10)
  })

  it('上から下へ横切っても捕捉', () => {
    let r = applyKnobInput(freshSlot('f'), field, 30, at(90))
    r = applyKnobInput(r.slot, field, 30, at(25))
    expect(r.slot.armed).toBe(true)
    expect(r.value).toBe(25)
  })

  it('高速に回して CC が飛んでも、区間が今の値をまたげば捕捉', () => {
    let r = applyKnobInput(freshSlot('f'), field, 50, 0)
    r = applyKnobInput(r.slot, field, 50, 1)
    expect(r.slot.armed).toBe(true)
    expect(r.value).toBe(100)
  })

  it('最初から今の値の付近にあれば初回で捕捉', () => {
    const r = applyKnobInput(freshSlot('f'), field, 50, 50 / 100 + PICKUP_EPS / 2)
    expect(r.slot.armed).toBe(true)
    expect(r.value).toBe(51)
  })

  it('step に丸め、浮動小数のゴミを残さない。端は min / max に届く', () => {
    const scale = num('s', 'G', { min: 0.8, max: 1.6, step: 0.05 })
    let r = applyKnobInput(freshSlot('s'), scale, 1.2, 0.5)
    expect(r.slot.armed).toBe(true)
    expect(r.value).toBe(1.2)
    r = applyKnobInput(r.slot, scale, 1.2, 0.3333)
    expect(r.value).toBe(1.05)
    const odd = num('o', 'G', { min: 0, max: 10, step: 3 })
    let o = applyKnobInput(freshSlot('o'), odd, 0, 0)
    expect(o.value).toBe(0)
    o = applyKnobInput(o.slot, odd, 0, 1)
    expect(o.value).toBe(10)
    const half = num('h', 'G', { min: 12, max: 24, step: 0.5 })
    const h = applyKnobInput({ fieldId: 'h', armed: true, lastKnobNorm: 0.5, lastAppliedValue: 18 }, half, 18, 6.5 / 12)
    expect(h.value).toBe(18.5)
  })

  it('min / max が無い field は 0..100、max <= min は無視', () => {
    const bare = { ...num('b'), constraints: undefined } as EditorField
    expect(applyKnobInput(freshSlot('b'), bare, 0, 0).value).toBe(0)
    const broken = num('x', 'G', { min: 5, max: 5 })
    const r = applyKnobInput(freshSlot('x'), broken, 5, 0.5)
    expect(r.value).toBeNull()
    expect(r.slot).toEqual(freshSlot('x'))
  })

  it('割り当てが変わったスロットは新品（タブ / バンク切替のリセット）', () => {
    const armed = { fieldId: 'a', armed: true, lastKnobNorm: 0.4, lastAppliedValue: 40 }
    expect(slotFor(armed, 'a')).toBe(armed)
    expect(slotFor(armed, 'b')).toEqual(freshSlot('b'))
    expect(slotFor(undefined, 'c')).toEqual(freshSlot('c'))
  })

  it('外から値が変わったら（マウス / 直接入力 / ↺ / MCP）そのスロットだけ待機に戻す', () => {
    const armed = { fieldId: 'f', armed: true, lastKnobNorm: 0.4, lastAppliedValue: 40 }
    expect(releaseOnExternalChange(armed, 40 + 1e-9)).toBe(armed)
    expect(releaseOnExternalChange(armed, 70)).toEqual(freshSlot('f'))
    const waiting = { fieldId: 'f', armed: false, lastKnobNorm: 0.4, lastAppliedValue: null }
    expect(releaseOnExternalChange(waiting, 70)).toBe(waiting)
  })
})
