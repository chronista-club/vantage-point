import { testPath } from './test-utils/paths'
import { describe, expect, it } from "vitest";
import {
	DEFAULT_RIGHT_PCT,
	RIGHT_MAX,
	RIGHT_MAX_PCT,
	RIGHT_MIN,
	RIGHT_MIN_PCT,
	SIDEBAR_MAX,
	SIDEBAR_MIN,
	clampWidth,
	nextRightPct,
	nextWidth,
	retainedShellRestore,
} from "./shell-layout";

describe("clampWidth", () => {
	it("範囲に丸める（⚠️ Rust 側の clamp と同じ端）", () => {
		expect(clampWidth(0, SIDEBAR_MIN, SIDEBAR_MAX)).toBe(SIDEBAR_MIN);
		expect(clampWidth(9999, SIDEBAR_MIN, SIDEBAR_MAX)).toBe(SIDEBAR_MAX);
		expect(clampWidth(320, SIDEBAR_MIN, SIDEBAR_MAX)).toBe(320);
	});

	it("⚠️ NaN / 無限大でも掴める値に倒す（幅 0 の sidebar を作らない）", () => {
		expect(clampWidth(Number.NaN, SIDEBAR_MIN, SIDEBAR_MAX)).toBe(SIDEBAR_MIN);
		expect(clampWidth(Number.POSITIVE_INFINITY, SIDEBAR_MIN, SIDEBAR_MAX)).toBe(SIDEBAR_MIN);
	});

	it("整数に丸める（px の端数を持ち回らない）", () => {
		expect(clampWidth(320.4, SIDEBAR_MIN, SIDEBAR_MAX)).toBe(320);
	});
});

describe("nextWidth（drag 中の幅）", () => {
	const shell = { left: 0, right: 1600 };

	it("L は境界の x がそのまま幅", () => {
		expect(nextWidth("left", 300, shell)).toBe(300);
	});

	it("⚠️ R は符号が反転する（窓の右端から境界までの距離）", () => {
		expect(nextWidth("right", 1200, shell)).toBe(400);
	});

	it("shell が画面左端に無くても L が正しい（left を引く）", () => {
		expect(nextWidth("left", 500, { left: 100, right: 1600 })).toBe(400);
	});

	it("L は rail 列の幅を引いた残り = peek の幅（doc 87 slice 1 — 保存値は peek の幅）", () => {
		expect(nextWidth("left", 348, shell, 48)).toBe(300);
		expect(nextWidth("left", 448, { left: 100, right: 1600 }, 48)).toBe(300);
	});

	it("それぞれの範囲で頭打ちになる", () => {
		expect(nextWidth("left", 10_000, shell)).toBe(SIDEBAR_MAX);
		expect(nextWidth("left", -10, shell)).toBe(SIDEBAR_MIN);
		expect(nextWidth("right", -10_000, shell)).toBe(RIGHT_MAX);
		expect(nextWidth("right", 10_000, shell)).toBe(RIGHT_MIN);
	});
});

describe("nextRightPct（R の幅は shell 幅に対する %、doc 82）", () => {
	const shell = { left: 0, right: 1600 };

	it("窓の右端から境界までの距離を shell 幅で割る", () => {
		expect(nextRightPct(1200, shell)).toBe(25);
	});

	it("shell の left を差し引いた幅で割る", () => {
		expect(nextRightPct(1300, { left: 400, right: 1600 })).toBe(25);
	});

	it("小数 1 桁に丸める（保存値を px の揺れで毎回変えない）", () => {
		expect(nextRightPct(1199, shell)).toBe(25.1);
	});

	it("範囲で頭打ち / 幅 0 の shell は既定に倒す", () => {
		expect(nextRightPct(-10_000, shell)).toBe(RIGHT_MAX_PCT);
		expect(nextRightPct(10_000, shell)).toBe(RIGHT_MIN_PCT);
		expect(nextRightPct(0, { left: 0, right: 0 })).toBe(DEFAULT_RIGHT_PCT);
	});
});

describe("shell の CustomEvent bus（送り手と受け口の対）", async () => {
	const read = async (p: string) =>
		await (await import("node:fs/promises")).readFile(testPath(import.meta.url, p), "utf8");

	const sources = Object.fromEntries(
		await Promise.all(
			["./shell-layout.ts", "./right-sidebar.ts", "./src/sidebar/form.ts"].map(
				async (f) => [f, await read(f)] as const,
			),
		),
	);
	const all = Object.values(sources).join("\n");

	for (const ev of [
		"vp:sidebar-form",
		"vp:right-sidebar-state",
		"vp:shell-restore",
	]) {
		it(`${ev} は dispatch と addEventListener が両方ある`, () => {
			expect(all, `${ev} の送り手が無い`).toContain(`CustomEvent("${ev}"`);
			expect(all, `${ev} の受け口が無い`).toContain(`addEventListener("${ev}"`);
		});
	}

	it("復元は保留箱 `__vpShellRestore` にも残り、受け側が install 時に引く", () => {
		expect(sources["./shell-layout.ts"], "撃つ側が保持していない").toContain(
			"__vpShellRestore =",
		);
		expect(sources["./src/sidebar/form.ts"], "受け側が引いていない").toContain(
			"__vpShellRestore",
		);
	});
});

describe("retainedShellRestore（保留箱の読み口）", () => {
	it("何も置かれていなければ null（起動直後 = 復元なし）", () => {
		delete (globalThis as unknown as { __vpShellRestore?: unknown })
			.__vpShellRestore;
		expect(retainedShellRestore()).toBeNull();
	});

	it("置かれていればそのまま返す（遅れて生えた受け口が引く値）", () => {
		(
			globalThis as unknown as { __vpShellRestore?: unknown }
		).__vpShellRestore = { form: "slim", rightOpen: true };
		expect(retainedShellRestore()).toEqual({ form: "slim", rightOpen: true });
	});
});
