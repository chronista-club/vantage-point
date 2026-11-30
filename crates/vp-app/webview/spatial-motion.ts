/**
 * spatial-motion — 二重 3x3 Frame の 3D 空間アニメーション（spec `mem_1ChYVN1uqfTbkG5DyUgTSx`）の
 * 判定と「一度だけ鳴らす」書き込み。
 *
 * ## 層の分離（CLAUDE.md: data / calculations / actions）
 *
 * - **calculations**: `diveDirection` / `deckDirection` / `easeOutCubic` / `glideStep` / `samePose` — 純関数。
 *   どの向きに動かすか・補間のどこにいるかだけを決め、DOM も three.js も知らない
 *   （`prefersReducedMotion` は OS 設定を読むだけの薄い口）
 * - **actions**: `replayMotion` — dataset に 1 回分の印を書き、時間が来たら消す。見た目は全部 CSS
 *   （main_area.rs / 各 component の CSS 定数）が持つ
 *
 * ## 数値の出典
 *
 * keyframe の数値・長さ（dive / unstow / prism flip / hinge / deck / カメラ 400ms）は lead の handoff の
 * task text に従う。spec memory の本文とは一部違うが、handoff が後から決めた値を正とする。
 *
 * ## 守る規律（doc 49 R1 / compositor hit-test）
 *
 * - DOM を reparent しない・pane の大きさを変えない。ここが触るのは `data-*` 属性だけで、
 *   動きは CSS の `transform` / `opacity` に限る（layout を動かさないので xterm の fit は走らない）
 * - **止まっている時の transform は `none`**。`transform` / `perspective` が `none` 以外だと、その要素が
 *   `position:fixed` の子孫の containing block になる。#pane-lane の中には viewport 座標で置く popup
 *   （`.eh-root-picker` は #pane-lane へ portal、`.er-menu` は #edge-rail の中）があるので、静止時に
 *   transform を残すと popup が pane の原点ぶんずれる。動きは 1 回きりの animation の間だけに閉じる
 */

/** lane 切替の向き。lead → sub は潜る（in）、sub → lead は浮く（out）、同格の移動は横（lateral）。 */
export type DiveDirection = "in" | "out" | "lateral";

/**
 * 切り替え前後の lane から dive の向きを決める。初回（prev = null）と同じ lane は動かさない（null）。
 * `isSub` は address が sub lane か（`subNameOfAddress(addr) !== null`）。判定を外から受けるのは、
 * lane address の形の知識を lane-address.ts の 1 か所に置いたままにするため。
 */
export function diveDirection(
	prev: string | null,
	next: string,
	isSub: (address: string) => boolean,
): DiveDirection | null {
	if (prev === null || prev === next) return null;
	const from = isSub(prev);
	const to = isSub(next);
	if (!from && to) return "in";
	if (from && !to) return "out";
	return "lateral";
}

/** rail の peek を入れ替える向き。order が増える = 下の rail へ（down）。 */
export type DeckDirection = "down" | "up";

/** 前後の rail の order から deck の向きを決める。どちらかが不明・同じなら動かさない（null）。 */
export function deckDirection(
	prev: number | undefined,
	next: number | undefined,
): DeckDirection | null {
	if (prev === undefined || next === undefined || prev === next) return null;
	return next > prev ? "down" : "up";
}

/** `1 - (1 - t)^3`。t は [0, 1] に丸める（frame の遅れで 1 を越えても着地点を通り越さない）。 */
export function easeOutCubic(t: number): number {
	const c = Math.min(1, Math.max(0, t));
	return 1 - (1 - c) ** 3;
}

export interface Vec3 {
	x: number;
	y: number;
	z: number;
}

/** カメラの位置と注視点の組。 */
export interface CameraPose {
	position: Vec3;
	target: Vec3;
}

const lerp3 = (a: Vec3, b: Vec3, k: number): Vec3 => ({
	x: a.x + (b.x - a.x) * k,
	y: a.y + (b.y - a.y) * k,
	z: a.z + (b.z - a.z) * k,
});

/**
 * カメラ補間の 1 コマ。経過 `elapsedMs` / 全体 `durationMs` を outCubic で写し、位置と注視点を同じ
 * 割合で動かす。`done` になった frame で終点そのもの（丸め誤差なし）を返し、呼び手は描画ループを止める。
 */
export function glideStep(
	from: CameraPose,
	to: CameraPose,
	elapsedMs: number,
	durationMs: number,
): CameraPose & { done: boolean } {
	if (durationMs <= 0 || elapsedMs >= durationMs) {
		return { position: { ...to.position }, target: { ...to.target }, done: true };
	}
	const k = easeOutCubic(elapsedMs / durationMs);
	return {
		position: lerp3(from.position, to.position, k),
		target: lerp3(from.target, to.target, k),
		done: false,
	};
}

/** 2 つの姿勢が同じ所にあるか（差が eps 以下）。差の無い補間は始めない — 無駄な frame を回さない。 */
export function samePose(a: CameraPose, b: CameraPose, eps = 1e-4): boolean {
	const d = (p: Vec3, q: Vec3) => Math.abs(p.x - q.x) + Math.abs(p.y - q.y) + Math.abs(p.z - q.z);
	return d(a.position, b.position) <= eps && d(a.target, b.target) <= eps;
}

/** OS の「視差効果を減らす」。matchMedia の無い環境（テスト・古い WebView）は減らさない側に倒す。 */
export function prefersReducedMotion(): boolean {
	return globalThis.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches ?? false;
}

/** `replayMotion` が使う最小の要素の形（テストから偽物を渡せるようにする）。 */
export interface MotionTarget {
	dataset: DOMStringMap;
	readonly offsetWidth: number;
}

const motionTimers = new WeakMap<MotionTarget, Map<string, ReturnType<typeof setTimeout>>>();

/**
 * `data-<key>` に value を書き、`ms` 後に消す。同じ値の連打でも CSS animation が頭から鳴り直すよう、
 * 一度消して reflow（`offsetWidth` を読む）を挟んでから書く。前の回の消去 timer は取り消す
 * （新しい印を古い timer が途中で消さない）。
 */
export function replayMotion(el: MotionTarget, key: string, value: string, ms: number): void {
	let timers = motionTimers.get(el);
	if (!timers) {
		timers = new Map();
		motionTimers.set(el, timers);
	}
	const pending = timers.get(key);
	if (pending !== undefined) clearTimeout(pending);
	delete el.dataset[key];
	void el.offsetWidth; // reflow — 消した状態を一度確定させないと animation が鳴り直さない
	el.dataset[key] = value;
	timers.set(
		key,
		setTimeout(() => {
			timers.delete(key);
			if (el.dataset[key] === value) delete el.dataset[key];
		}, ms),
	);
}
