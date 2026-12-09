/**
 * Devices pane の ✕ の bundle 間 bridge（editor-host → sidebar、同一 document の CustomEvent）。
 *
 * ✕ は editor-host（entry.tsx）が受けるが、どこへ戻るか（Devices に入る前の route と lane）は sidebar の
 * pseudo-route だけが知っている。editor-host は配置を戻すだけにして、Rust の devices_active を解く役
 * （lane:select / devices:close）は sidebar に渡す。渡さないと route が `/devices` のまま食い違い、
 * Rust も Devices のままなので、次の Devices の選択が「既に active」で黙って捨てられる。
 */

export const DEVICES_CLOSE_EVENT = "vp:devices-close";

export function emitDevicesClose(): void {
	window.dispatchEvent(new CustomEvent(DEVICES_CLOSE_EVENT));
}

export function onDevicesClose(fn: () => void): () => void {
	const handler = () => fn();
	window.addEventListener(DEVICES_CLOSE_EVENT, handler);
	return () => window.removeEventListener(DEVICES_CLOSE_EVENT, handler);
}
