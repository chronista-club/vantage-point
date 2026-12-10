import { describe, expect, it } from "vitest";
import { laneShortcutKeyOf, directiveKeyOf, directiveShortcutLabel, type DirectiveKeyInput } from "./chord";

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

describe("directiveKeyOf — d（クイック追加）は Mac ⌘D / 非 Mac Ctrl+Shift+D", () => {
	it("Mac: ⌘D だけが発火（Ctrl / Alt / Shift 併用は reject）", () => {
		expect(directiveKeyOf(ev({ key: "d", metaKey: true }), true)).toBe("d");
		expect(directiveKeyOf(ev({ key: "d", metaKey: true, ctrlKey: true }), true)).toBeNull();
		expect(directiveKeyOf(ev({ key: "d", metaKey: true, altKey: true }), true)).toBeNull();
		expect(directiveKeyOf(ev({ key: "D", metaKey: true, shiftKey: true }), true)).toBeNull();
	});

	it("Mac: 素の Ctrl+D は shell の EOF なので奪わない", () => {
		expect(directiveKeyOf(ev({ key: "d", ctrlKey: true }), true)).toBeNull();
	});

	it("非 Mac: Ctrl+Shift+D で発火（Shift で key が大文字になっても拾う）", () => {
		expect(directiveKeyOf(ev({ key: "D", ctrlKey: true, shiftKey: true }), false)).toBe("d");
		expect(directiveKeyOf(ev({ key: "d", ctrlKey: true, shiftKey: true }), false)).toBe("d");
	});

	it("⚠️ 非 Mac: 素の Ctrl+D は必ず素通し（Console の EOF ^D を奪わない）", () => {
		expect(directiveKeyOf(ev({ key: "d", ctrlKey: true }), false)).toBeNull();
	});

	it("非 Mac: Meta / Alt を足した Ctrl+Shift+D は reject", () => {
		expect(
			directiveKeyOf(ev({ key: "D", ctrlKey: true, shiftKey: true, metaKey: true }), false),
		).toBeNull();
		expect(
			directiveKeyOf(ev({ key: "D", ctrlKey: true, shiftKey: true, altKey: true }), false),
		).toBeNull();
	});

	it("d 以外の Ctrl+Shift+letter は従来どおり directive にしない", () => {
		expect(directiveKeyOf(ev({ key: "F", ctrlKey: true, shiftKey: true }), false)).toBeNull();
	});
});

describe("directiveShortcutLabel", () => {
	it("Mac は ⌘ + 大文字、非 Mac は Ctrl+ + 大文字。d だけ非 Mac は Ctrl+Shift+D", () => {
		expect(directiveShortcutLabel("f", true)).toBe("⌘F");
		expect(directiveShortcutLabel("f", false)).toBe("Ctrl+F");
		expect(directiveShortcutLabel("d", true)).toBe("⌘D");
		expect(directiveShortcutLabel("d", false)).toBe("Ctrl+Shift+D");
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
