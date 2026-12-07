import { testPath } from '../../test-utils/paths'
import { describe, expect, it } from "vitest";
import { formToRestoreOnExit } from "./form";

describe("formToRestoreOnExit（一時展開を戻すか）", () => {
	it("スリムから広げて取り消した → スリムへ戻す", () => {
		expect(formToRestoreOnExit("slim", false)).toBe("slim");
	});

	it("⚠️ 区画を選んだら畳まない（行に focus が当たっていて編集が続く）", () => {
		expect(formToRestoreOnExit("slim", true)).toBeNull();
	});

	it("元からフルなら何もしない（戻す先が無い）", () => {
		expect(formToRestoreOnExit("full", false)).toBeNull();
		expect(formToRestoreOnExit("full", true)).toBeNull();
	});

	it("⚠️ 記録が無ければ何もしない — 二重に抜けても畳まない", () => {
		expect(formToRestoreOnExit(null, false)).toBeNull();
		expect(formToRestoreOnExit(null, true)).toBeNull();
	});
});

describe("capture mode の一時展開が配線されている", async () => {
	const src = await (
		await import("node:fs/promises")
	).readFile(testPath(import.meta.url, "./actions/handlers.ts"), "utf8");

	it("入り口で展開前の形を記録する（連打で上書きしない guard 付き）", () => {
		expect(src).toContain("formBeforeCapture === null");
		expect(src).toContain("formBeforeCapture = sidebarForm()");
	});

	it("漏斗で戻す先を計算して畳む", () => {
		expect(src, "判定を呼んでいない").toContain("formToRestoreOnExit(");
		expect(src, "畳んでいない").toContain("collapseSidebar()");
	});

	it("⚠️ 区画選択の枝だけ `selected` で抜ける（他は取り消し扱い）", () => {
		expect(src).toContain("exitCaptureMode(true)");
	});
});
