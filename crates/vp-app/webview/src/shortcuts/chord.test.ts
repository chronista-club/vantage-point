import { describe, expect, it } from "vitest";
import { laneShortcutKeyOf,directiveKeyOf, type DirectiveKeyInput } from "./chord";

function ev(partial: Partial<DirectiveKeyInput> & { key: string }): DirectiveKeyInput {
	return {
		metaKey: false,
		ctrlKey: false,
		altKey: false,
		shiftKey: false,
		...partial,
	};
}

describe("directiveKeyOf", () => {
	it("Mac: Cmd+letter / Cmd+symbol が directive に解決する", () => {
		expect(directiveKeyOf(ev({ key: "f", metaKey: true }), true)).toBe("f");
		expect(directiveKeyOf(ev({ key: "[", metaKey: true }), true)).toBe("[");
		expect(directiveKeyOf(ev({ key: "]", metaKey: true }), true)).toBe("]");
	});

	it("非 Mac: Ctrl+letter / Ctrl+symbol が directive に解決する", () => {
		expect(directiveKeyOf(ev({ key: "f", ctrlKey: true }), false)).toBe("f");
		expect(directiveKeyOf(ev({ key: "[", ctrlKey: true }), false)).toBe("[");
	});

	it("非 Mac: Ctrl+Shift+[ / ] は Scene cyclic の領域 — directive は発火しない", () => {
		expect(
			directiveKeyOf(ev({ key: "[", ctrlKey: true, shiftKey: true }), false),
		).toBeNull();
		expect(
			directiveKeyOf(ev({ key: "]", ctrlKey: true, shiftKey: true }), false),
		).toBeNull();
	});

	it("shift 併用は全キー reject（table は shift 無し表記しか持たない）", () => {
		expect(
			directiveKeyOf(ev({ key: "F", metaKey: true, shiftKey: true }), true),
		).toBeNull();
		expect(
			directiveKeyOf(ev({ key: "[", metaKey: true, shiftKey: true }), true),
		).toBeNull();
	});

	it("Alt 併用 / modifier 単独 / 未登録キー / 修飾なしは null", () => {
		expect(directiveKeyOf(ev({ key: "f", metaKey: true, altKey: true }), true)).toBeNull();
		expect(directiveKeyOf(ev({ key: "Meta", metaKey: true }), true)).toBeNull();
		expect(directiveKeyOf(ev({ key: "z", metaKey: true }), true)).toBeNull();
		expect(directiveKeyOf(ev({ key: "f" }), true)).toBeNull();
		expect(directiveKeyOf(ev({ key: "f", ctrlKey: true }), true)).toBeNull();
	});
});

describe('laneShortcutKeyOf（Cmd + 数字）', () => {
  const ev = (o: Partial<DirectiveKeyInput>): DirectiveKeyInput => ({
    metaKey: false,
    ctrlKey: false,
    altKey: false,
    shiftKey: false,
    key: '1',
    ...o,
  })

  it('Mac は Cmd、非 Mac は Ctrl', () => {
    expect(laneShortcutKeyOf(ev({ metaKey: true, key: '3' }), true)).toBe(3)
    expect(laneShortcutKeyOf(ev({ ctrlKey: true, key: '3' }), false)).toBe(3)
  })

  it('修飾なしの数字は拾わない（普通の入力）', () => {
    expect(laneShortcutKeyOf(ev({ key: '1' }), true)).toBeNull()
  })

  it('⚠️ Alt / Shift は reject（terminal の Opt 入力 / 記号と被る）', () => {
    expect(laneShortcutKeyOf(ev({ metaKey: true, altKey: true }), true)).toBeNull()
    expect(laneShortcutKeyOf(ev({ metaKey: true, shiftKey: true }), true)).toBeNull()
  })

  it('0 と 範囲外は対象外（1〜9 だけ）', () => {
    expect(laneShortcutKeyOf(ev({ metaKey: true, key: '0' }), true)).toBeNull()
    expect(laneShortcutKeyOf(ev({ metaKey: true, key: 'a' }), true)).toBeNull()
  })

  it('⚠️ directive の文字キーは奪わない（Cmd+f 等はそのまま）', () => {
    expect(laneShortcutKeyOf(ev({ metaKey: true, key: 'f' }), true)).toBeNull()
  })
})
