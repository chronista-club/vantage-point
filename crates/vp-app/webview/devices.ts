import { mountMidiUse } from "./midi-use";
import type { DeviceSnapshot } from "./src/generated/DeviceSnapshot";
/**
 * Devices pane: lnx の機材単位の使用設定（`mountMidiUse`）を表示する。
 * 使用権の正本は lnx-server。OS の生ポート一覧は持たない（lnx 一本化で撤去）。
 * Rust は daemon の `gears` event / webview 誕生時の replay で window.vpDevices.renderDevices を呼ぶ。
 */

export type { DeviceSnapshot };

/** Devices pane body の DOM target. main_area.rs HTML 側で `id="device-list"` を保証. */
const TARGET_SELECTOR = "#device-list";

/**
 * Devices pane に lnx の機材設定を mount する（冪等 — 2 回目以降は no-op）。
 * 引数の機材要約は mount の合図として受けるだけで、pane 側は自前で lnx の状態を polling する。
 */
export function renderDevices(_gears: DeviceSnapshot[]): void {
	const target = document.querySelector<HTMLElement>(TARGET_SELECTOR);
	if (!target) {
		console.warn(
			"[vpDevices] renderDevices: target not found:",
			TARGET_SELECTOR,
		);
		return;
	}
	mountMidiUse(target);
}

/**
 * sidebar の Devices badge（`held/present`）。lnx 上で present な機材のうち、VP が lease 中の台数。
 * present が 0 台（lnx 未接続を含む）なら null = badge を出さない。
 */
export function gearBadge(
	gears: readonly DeviceSnapshot[],
): { held: number; present: number } | null {
	const present = gears.filter((g) => g.present);
	if (present.length === 0) return null;
	return { held: present.filter((g) => g.held).length, present: present.length };
}
