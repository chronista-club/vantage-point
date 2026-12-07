// @vitest-environment happy-dom
import { afterEach, expect, it, vi } from "vitest";
import { gearBadge, renderDevices } from "./devices";

afterEach(() => {
	document.body.innerHTML = "";
	vi.useRealTimers();
});

const gear = (gear_id: string, present: boolean, held: boolean) => ({
	gear_id,
	name: gear_id.toUpperCase(),
	present,
	held,
});

it("mounts the lnx device settings exactly once and renders no raw port list", () => {
	vi.useFakeTimers();
	document.body.innerHTML = '<div id="device-list"></div>';
	renderDevices([]);
	expect(document.querySelectorAll(".midi-use-settings")).toHaveLength(1);
	renderDevices([gear("roto", true, true)]);
	expect(document.querySelectorAll(".midi-use-settings")).toHaveLength(1);
	expect(document.querySelector("#device-list details")).toBeNull();
	expect(document.body.textContent).not.toContain("接続ポート詳細");
});

it("does not throw when the pane target is missing", () => {
	expect(() => renderDevices([])).not.toThrow();
	expect(document.querySelector(".midi-use-settings")).toBeNull();
});

it("counts held over present gears and hides the badge when nothing is present", () => {
	expect(gearBadge([])).toBeNull();
	expect(gearBadge([gear("xtouch", false, false)])).toBeNull();
	expect(
		gearBadge([
			gear("roto", true, true),
			gear("lpd8", true, false),
			gear("nk2", false, false),
		]),
	).toEqual({ held: 1, present: 2 });
	expect(gearBadge([gear("roto", false, true), gear("lpd8", true, false)])).toEqual({
		held: 0,
		present: 1,
	});
});
