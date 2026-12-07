import { describe, expect, it } from "vitest";
import { boardHtmlPrelude } from "./board-render";

describe("boardHtmlPrelude（html item の土台）", () => {
	it("⚠️ class セレクタを配らない（要素セレクタだけ）", () => {
		const css = boardHtmlPrelude();
		expect(css).not.toMatch(/\.[a-zA-Z][\w-]*\s*\{/);
	});

	it("semantic 要素の既定を持つ（AI が style を書かなくて済む集合）", () => {
		const css = boardHtmlPrelude();
		for (const sel of ["h1", "h2", "p", "code", "pre", "a", "ul", "blockquote", "table", "th,td", "hr"]) {
			expect(css).toContain(sel);
		}
	});

	it("背景と文字色を body に敷く（暗い VP の中に白い紙を出さない）", () => {
		const css = boardHtmlPrelude();
		expect(css).toContain("--color-surface-bg-base");
		expect(css).toContain("--color-text-primary");
	});

	it("⚠️ token の値を書き写さない（参照だけ持つ）", () => {
		const css = boardHtmlPrelude();
		expect(css).not.toMatch(/#[0-9a-fA-F]{6}\b/);
		expect(css).not.toMatch(/rgb\(/);
	});

	it("style 要素として閉じている（srcdoc に連結して壊れない）", () => {
		const css = boardHtmlPrelude();
		expect(css.startsWith("<style>")).toBe(true);
		expect(css.endsWith("</style>")).toBe(true);
	});

	it("DOM 不在（単体テスト環境）でも落ちない — 土台なしでも HTML 自体は出る", () => {
		expect(() => boardHtmlPrelude()).not.toThrow();
		expect(boardHtmlPrelude()).toContain("blockquote");
	});
});
