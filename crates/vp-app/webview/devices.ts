import { mountMidiUse } from "./midi-use";
import type { DeviceSnapshot } from "./src/generated/DeviceSnapshot";

export type { DeviceSnapshot };

const TARGET_SELECTOR = "#device-list";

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

export function gearBadge(
	gears: readonly DeviceSnapshot[],
): { held: number; present: number } | null {
	const present = gears.filter((g) => g.present);
	if (present.length === 0) return null;
	return { held: present.filter((g) => g.held).length, present: present.length };
}
