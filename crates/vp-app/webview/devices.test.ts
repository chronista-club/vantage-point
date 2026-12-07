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

// Watch-out ①: Devices pane の本体（lnx の機材設定 = mountMidiUse）は renderDevices が mount する。
// 生ポート一覧は lnx 一本化で撤去したので、mount 以外の DOM は作らない。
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

// sidebar の Devices badge = lnx 上で present な機材のうち VP が lease 中の台数（held/present）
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
	// present でない held（遅れた snapshot 等）は数えない — 分子が分母を超えない
	expect(gearBadge([gear("roto", false, true), gear("lpd8", true, false)])).toEqual({
		held: 0,
		present: 1,
	});
});
