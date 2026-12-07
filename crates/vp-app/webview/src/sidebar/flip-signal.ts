import { createEffect, createSignal, onCleanup } from "solid-js";

export const FLIP_MS = 480;

export function createFlip<T>(source: () => T, ms: number = FLIP_MS): () => boolean {
	const [flipping, setFlipping] = createSignal(false);
	let seen = false;
	let last: T | undefined;
	let timer: ReturnType<typeof setTimeout> | undefined;
	createEffect(source, (value) => {
		if (value === null || value === undefined) return;
		if (!seen) {
			seen = true;
			last = value;
			return;
		}
		if (Object.is(value, last)) return;
		last = value;
		if (timer !== undefined) clearTimeout(timer);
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
