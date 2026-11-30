/**
 * ④ 3D Prism Flip の「状態が変わった直後だけ真」になる signal（spec mem_1ChYVN1uqfTbkG5DyUgTSx）。
 *
 * 名簿の状態バッジ（`.vp-lane-status`）・activity point・lane の名札の lane chip が、状態の**変化**を
 * 1 回の回転で知らせるのに使う。最初の値（mount 時）では鳴らさない — 名簿を開くたびに全行が回ると、
 * 変化の知らせでなくなる。`null` / `undefined` は値として数えない（下の effect）。見た目（keyframe）は各 component の CSS 定数が持つ。
 */
import { createEffect, createSignal, onCleanup } from "solid-js";

/** prism flip の長さ（keyframe 460ms + 余白）。flag はこの間だけ真。 */
export const FLIP_MS = 480;

export function createFlip<T>(source: () => T, ms: number = FLIP_MS): () => boolean {
	const [flipping, setFlipping] = createSignal(false);
	let seen = false;
	let last: T | undefined;
	let timer: ReturnType<typeof setTimeout> | undefined;
	createEffect(source, (value) => {
		// 値が無い間（lane 未選択など）は数えない — 最初に値が入った時は「表示が始まった」であって変化ではない。
		// 値 → 無し → 同じ値 の往復でも回らない
		if (value === null || value === undefined) return;
		if (!seen) {
			seen = true;
			last = value;
			return;
		}
		if (Object.is(value, last)) return;
		last = value;
		if (timer !== undefined) clearTimeout(timer);
		// 回転中の次の変化は回転を延ばすだけ（class を付けたままにする — 頭から鳴り直させると、
		// 状態が続けて変わる時に途中で弾かれて見える）
		setFlipping(true);
		timer = setTimeout(() => {
			timer = undefined;
			setFlipping(false);
		}, ms);
	});
	onCleanup(() => {
		if (timer !== undefined) clearTimeout(timer);
	});
	return flipping;
}
