/**
 * 静止時の transform は必ず `none` に戻す — none 以外だとその要素が `position:fixed` 子孫の containing block になり、
 * viewport 座標で置く popup がずれる。動きは data-* 属性と CSS の transform / opacity に限る（reparent しない）。
 */

export type DiveDirection = "in" | "out" | "lateral";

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

export type DeckDirection = "down" | "up";

export function deckDirection(
	prev: number | undefined,
	next: number | undefined,
): DeckDirection | null {
	if (prev === undefined || next === undefined || prev === next) return null;
	return next > prev ? "down" : "up";
}

export function easeOutCubic(t: number): number {
	const c = Math.min(1, Math.max(0, t));
	return 1 - (1 - c) ** 3;
}

export interface Vec3 {
	x: number;
	y: number;
	z: number;
}

export interface CameraPose {
	position: Vec3;
	target: Vec3;
}

const lerp3 = (a: Vec3, b: Vec3, k: number): Vec3 => ({
	x: a.x + (b.x - a.x) * k,
	y: a.y + (b.y - a.y) * k,
	z: a.z + (b.z - a.z) * k,
});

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

export function samePose(a: CameraPose, b: CameraPose, eps = 1e-4): boolean {
	const d = (p: Vec3, q: Vec3) => Math.abs(p.x - q.x) + Math.abs(p.y - q.y) + Math.abs(p.z - q.z);
	return d(a.position, b.position) <= eps && d(a.target, b.target) <= eps;
}

export function prefersReducedMotion(): boolean {
	return globalThis.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches ?? false;
}

export interface MotionTarget {
	dataset: DOMStringMap;
	readonly offsetWidth: number;
}

const motionTimers = new WeakMap<MotionTarget, Map<string, ReturnType<typeof setTimeout>>>();

/** `data-<key>` に value を書き `ms` 後に消す。同値の連打でも animation が鳴り直すよう、一度消して reflow を挟んでから書く。 */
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
