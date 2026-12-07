import { readFileSync, readdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { EDITOR_CSS } from "../../editor/styles";

const here = dirname(fileURLToPath(import.meta.url));
const read = (rel: string) => readFileSync(join(here, rel), "utf8");

function cssConstants(src: string): Array<{ name: string; css: string }> {
	return [...src.matchAll(/const\s+(\w*CSS\w*)\s*=\s*`([\s\S]*?)`/g)].map((m) => ({
		name: m[1],
		css: m[2].replace(/\/\*[\s\S]*?\*\//g, ""),
	}));
}

function declarations(block: string): Map<string, string> {
	const out = new Map<string, string>();
	for (const m of block.matchAll(/(--[\w-]+)\s*:\s*([^;]+);?/g)) out.set(m[1], m[2].trim());
	return out;
}

const SHELL_CSS = cssConstants(read("Shell.tsx")).find((c) => c.name === "SHELL_CSS")!.css;
const PALETTE_BLOCK = SHELL_CSS.match(/:root\{(--sb-text-base[\s\S]*?)\}/)![1];
const PALETTE = declarations(PALETTE_BLOCK);
const PRESET = declarations(
	EDITOR_CSS.match(/:root\[data-vp-editor-theme\]:not\(\[data-vp-editor-theme="contrast-dark"\]\)\s*\{([^}]*)\}/)![1],
);

const SIDEBAR_CSS = (function walk(dir: string): string[] {
	return readdirSync(dir, { withFileTypes: true }).flatMap((e) =>
		e.isDirectory() ? walk(join(dir, e.name)) : e.name.endsWith(".tsx") ? [join(dir, e.name)] : [],
	);
})(here).flatMap((file) =>
	cssConstants(readFileSync(file, "utf8")).map(({ name, css }) => ({ where: `${file.slice(here.length + 1)} ${name}`, css })),
);

function colorLiterals(css: string): string[] {
	const stripped = css.replace(/var\(--[\w-]+,\s*(?:#[0-9a-fA-F]{3,8}|rgba?\([^)]*\)|oklch\([^)]*\))\)/g, "VAR");
	return [...stripped.matchAll(/#[0-9a-fA-F]{3,8}\b|rgba?\([^)]*\)|hsla?\([^)]*\)|oklch\([^)]*\)/g)].map((m) => m[0]);
}

describe("Shell.tsx の CSS — 直書きの色は palette の宣言だけ", () => {
	it("palette の外に色の literal が無い（例外: mask の #000 と、危険色の塗りに載せる白の文字）", () => {
		const outside = SHELL_CSS.replace(PALETTE_BLOCK, "");
		const leftovers: string[] = [];
		for (const rule of outside.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
			const [selector, body] = [rule[1].trim(), rule[2]];
			for (const decl of body.split(";")) {
				const [prop, ...rest] = decl.split(":");
				const value = rest.join(":");
				for (const literal of colorLiterals(value)) {
					const maskStop = literal === "#000" && /mask-image/.test(prop);
					const onDanger = literal === "#fff" && selector.includes(".danger") && prop.trim() === "color";
					if (!maskStop && !onDanger) leftovers.push(`${selector} { ${decl.trim()} }`);
				}
			}
		}
		expect(leftovers).toEqual([]);
	});
});

describe("白い重ね（Lucid Glass の veil）", () => {
	it("--lg-veil は白、--lg-veil-1〜4 はそれを旧 #ffffff04 / 06 / 08 / 0c と同じ alpha で混ぜる", () => {
		expect(PALETTE.get("--lg-veil")).toBe("#fff");
		const alphaBytes = [4, 6, 8, 12];
		alphaBytes.forEach((byte, i) => {
			const value = PALETTE.get(`--lg-veil-${i + 1}`);
			const pct = value?.match(/^color-mix\(in srgb,var\(--lg-veil\) ([\d.]+)%,transparent\)$/)?.[1];
			expect(pct, `--lg-veil-${i + 1}: ${value}`).toBeDefined();
			expect(Math.round((Number(pct) / 100) * 255), `--lg-veil-${i + 1}`).toBe(byte);
		});
	});

	it("src/sidebar のどの CSS にも、使われる色として 8 桁の白（#ffffffXX）が残っていない", () => {
		const hits = SIDEBAR_CSS.flatMap(({ where, css }) =>
			colorLiterals(css)
				.filter((c) => /^#ffffff[0-9a-f]{2}$/i.test(c))
				.map((c) => `${where}: ${c}`),
		);
		expect(hits).toEqual([]);
	});

	it("CSS が引く --lg-* は全部 palette に定義がある（未定義の token は fallback の直書きが描かれる）", () => {
		const undefinedRefs = SIDEBAR_CSS.flatMap(({ where, css }) =>
			[...css.matchAll(/var\((--lg-[\w-]+)/g)].filter((m) => !PALETTE.has(m[1])).map((m) => `${where}: ${m[1]}`),
		);
		expect(undefinedRefs).toEqual([]);
	});
});

describe("palette と プリセットの写し", () => {
	it("切れた接続の丸の地は --lg-cyan-deep（旧 #123039 の直書き）", () => {
		expect(PALETTE.get("--lg-cyan-deep")).toBe("#123039");
	});

	it("context menu の影は --lg-shadow（旧 rgba(0,0,0,.4) の直書き）— creo-ui の --color-shadow-base を直に引かない", () => {
		expect(PALETTE.get("--lg-shadow")).toBe("rgba(0,0,0,.4)");
		expect(SHELL_CSS).toMatch(/\.vp-ctx-menu\{[^}]*box-shadow:0 8px 24px var\(--lg-shadow\)/);
	});

	it("literal の色を持つ --lg-* は、Light Grid 以外のプリセットで全部写される", () => {
		const literal = [...PALETTE].filter(([name, value]) => name.startsWith("--lg-") && !value.includes("var("));
		expect(literal.length).toBeGreaterThan(0);
		for (const [name] of literal) expect(PRESET.has(name), name).toBe(true);
	});

	it("プリセットの veil は文字の色（--lg-hot）に従う — 明るい地では暗い重ねになる", () => {
		expect(PRESET.get("--lg-veil")).toBe("var(--lg-hot)");
	});
});
