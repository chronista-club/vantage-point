/**
 * spatial-motion — 3D 空間アニメーションの向き・補間・「一度だけ鳴らす」書き込みの検証。
 */
import { afterEach, describe, expect, it, vi } from "vitest";
import {
	type CameraPose,
	type MotionTarget,
	deckDirection,
	diveDirection,
	easeOutCubic,
	glideStep,
	prefersReducedMotion,
	replayMotion,
	samePose,
} from "./spatial-motion";

const isSub = (addr: string) => addr.includes("/lane/");

describe("diveDirection — lead ⇄ sub の Fractal Dive", () => {
	it("lead → sub は潜る（in）", () => {
		expect(diveDirection("vp", "vp/lane/a", isSub)).toBe("in");
	});
	it("sub → lead は浮く（out）", () => {
		expect(diveDirection("vp/lane/a", "vp", isSub)).toBe("out");
	});
	it("sub → sub と lead → lead は横（lateral）", () => {
		expect(diveDirection("vp/lane/a", "vp/lane/b", isSub)).toBe("lateral");
		expect(diveDirection("vp", "creo", isSub)).toBe("lateral");
	});
	it("初回（前が無い）と同じ lane は動かさない", () => {
		expect(diveDirection(null, "vp/lane/a", isSub)).toBeNull();
		expect(diveDirection("vp", "vp", isSub)).toBeNull();
	});
});

describe("deckDirection — rail の peek を入れ替える向き", () => {
	it("order が増えれば down、減れば up", () => {
		expect(deckDirection(0, 2)).toBe("down");
		expect(deckDirection(2, 1)).toBe("up");
	});
	it("同じ rail・どちらかが不明なら動かさない", () => {
		expect(deckDirection(1, 1)).toBeNull();
		expect(deckDirection(undefined, 1)).toBeNull();
		expect(deckDirection(0, undefined)).toBeNull();
	});
});

describe("easeOutCubic / glideStep — カメラの補間", () => {
	const from: CameraPose = { position: { x: 0, y: 0, z: 10 }, target: { x: 0, y: 0, z: 0 } };
	const to: CameraPose = { position: { x: 4, y: 2, z: 6 }, target: { x: 2, y: 0, z: 0 } };

	it("端点は 0 と 1、範囲外は丸める", () => {
		expect(easeOutCubic(0)).toBe(0);
		expect(easeOutCubic(1)).toBe(1);
		expect(easeOutCubic(-1)).toBe(0);
		expect(easeOutCubic(2)).toBe(1);
		expect(easeOutCubic(0.5)).toBeCloseTo(0.875);
	});

	it("途中は outCubic の割合で位置と注視点を同時に動かす", () => {
		const s = glideStep(from, to, 200, 400);
		expect(s.done).toBe(false);
		expect(s.position.x).toBeCloseTo(4 * 0.875);
		expect(s.position.z).toBeCloseTo(10 - 4 * 0.875);
		expect(s.target.x).toBeCloseTo(2 * 0.875);
	});

	it("時間が来たら終点そのものを返して done（frame の遅れで行き過ぎない）", () => {
		const s = glideStep(from, to, 999, 400);
		expect(s).toEqual({ ...to, done: true });
		expect(s.position).not.toBe(to.position); // 呼び手が書き換えても終点の元を汚さない
	});

	it("samePose は差が無い時だけ真", () => {
		expect(samePose(from, { position: { ...from.position }, target: { ...from.target } })).toBe(true);
		expect(samePose(from, to)).toBe(false);
	});
});

describe("prefersReducedMotion", () => {
	afterEach(() => vi.unstubAllGlobals());
	it("matchMedia が無い環境は減らさない側", () => {
		vi.stubGlobal("matchMedia", undefined);
		expect(prefersReducedMotion()).toBe(false);
	});
	it("OS が減らす設定なら真", () => {
		vi.stubGlobal("matchMedia", (q: string) => ({ matches: q.includes("reduce") }));
		expect(prefersReducedMotion()).toBe(true);
	});
});

describe("replayMotion — 1 回分の印を書いて消す", () => {
	afterEach(() => vi.useRealTimers());

	const fakeEl = () => {
		const reads: string[] = [];
		const el = {
			dataset: {} as DOMStringMap,
			get offsetWidth() {
				reads.push(el.dataset.dive ?? "<none>");
				return 0;
			},
		};
		return { el: el as MotionTarget, reads };
	};

	it("書いて、時間が来たら消す", () => {
		vi.useFakeTimers();
		const { el } = fakeEl();
		replayMotion(el, "dive", "in", 260);
		expect(el.dataset.dive).toBe("in");
		vi.advanceTimersByTime(259);
		expect(el.dataset.dive).toBe("in");
		vi.advanceTimersByTime(1);
		expect(el.dataset.dive).toBeUndefined();
	});

	it("⚠️ 書く前に一度消して reflow を挟む（同じ値の連打でも animation が頭から鳴る）", () => {
		vi.useFakeTimers();
		const { el, reads } = fakeEl();
		replayMotion(el, "dive", "in", 260);
		replayMotion(el, "dive", "in", 260);
		expect(reads).toEqual(["<none>", "<none>"]);
	});

	it("⚠️ 連打は前の消去 timer を取り消す（新しい印を古い timer が途中で消さない）", () => {
		vi.useFakeTimers();
		const { el } = fakeEl();
		replayMotion(el, "dive", "in", 260);
		vi.advanceTimersByTime(200);
		replayMotion(el, "dive", "in", 260);
		vi.advanceTimersByTime(100); // 1 回目の timer の期限（260）を過ぎた
		expect(el.dataset.dive).toBe("in");
		vi.advanceTimersByTime(160);
		expect(el.dataset.dive).toBeUndefined();
	});
});
