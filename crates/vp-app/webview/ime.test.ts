import { describe, expect, it } from "vitest";
import { isImeKeystroke } from "./ime";

describe("isImeKeystroke — IME の打鍵か（engine 別二段ガード）", () => {
	it("素の Enter は false（= 送信 / 完了してよい）", () => {
		expect(isImeKeystroke({ isComposing: false, keyCode: 13 })).toBe(false);
	});

	it("Blink/Gecko: 確定 keydown は isComposing=true で弾く", () => {
		expect(isImeKeystroke({ isComposing: true, keyCode: 13 })).toBe(true);
	});

	it("⚠️ WebKit: isComposing=false でも keyCode 229 なら弾く", () => {
		expect(isImeKeystroke({ isComposing: false, keyCode: 229 })).toBe(true);
	});

	it("フィールド欠落（合成イベント等）は false = 進める側に倒す", () => {
		expect(isImeKeystroke({})).toBe(false);
	});
});
