import { createSignal } from "solid-js";

/** quiet 閾値の既定 (ms)。実値は daemon 由来（engine 停止の猶予と同値にするため client に真実を持たない）。 */
export const QUIET_AFTER_MS = 5 * 60_000;

export function quietAfterMs(
	idleTimeoutMinutes: number | bigint | undefined | null,
): number {
	// bigint も受ける: ts-rs は u64 を bigint に、club-kdl-codegen は int を number に写すので経路で型が違う。
	const m = Number(idleTimeoutMinutes ?? 0);
	return Number.isFinite(m) && m > 0 ? m * 60_000 : QUIET_AFTER_MS;
}

const TICK_MS = 30_000;

const [clockNow, setClockNow] = createSignal(Date.now());

let started = false;

/** 鮮度時計を開始する。import の副作用で interval を張らない（vitest が interval を抱えたままになる）。 */
export function startFreshnessClock(): void {
	if (started) return;
	started = true;
	setInterval(() => setClockNow(Date.now()), TICK_MS);
}

export { clockNow };

export function quietLabel(
	lastActivityAt: number | null | undefined,
	now: number,
	thresholdMs: number = QUIET_AFTER_MS,
): string | null {
	if (typeof lastActivityAt !== "number" || lastActivityAt <= 0) return null;
	const age = now - lastActivityAt;
	if (age < thresholdMs) return null;
	const min = Math.floor(age / 60_000);
	if (min < 60) return `${min}分`;
	return `${Math.floor(min / 60)}時間`;
}
