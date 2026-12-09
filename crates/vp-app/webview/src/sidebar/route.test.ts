// @vitest-environment happy-dom
// ⚠️ happy-dom なのは route.ts が `@chronista-club/creo-ui/shells` の `selectRailId` を借りるため。
// shells の index は module 評価時に Solid の delegateEvents（window 参照）を走らせるので、
// 純関数だけ使う場合でも window が要る。
/**
 * pseudo-route（doc 87 §3）— 左 rail の選択と center の Scene を 1 本の文字列から導く。
 *
 * ## ⚠️ ここで守るのは「選択の SSOT が 1 本」であること
 *
 * VP に router は無い。かわりに `/lanes/<addr>` / `/actions` / `/settings/<section>` の文字列を
 * 1 本だけ持ち、rail の選択（aria-current）も「設定を開いているか」もここから導く。
 * 旧形は `SettingsPanel` の `visible` signal と sidebar の描画分岐が別々に「今どこか」を持っていた
 * — 2 本あると片方だけ進む状態（設定を開いたのに rail が Lanes のまま等）が作れてしまう。
 */
import { describe, expect, it } from "vitest";
import {
	DEFAULT_ROUTE,
	SHELL_RAILS,
	closeDevices,
	closeSettings,
	devicesReturnLane,
	initialRouteState,
	laneOf,
	laneRoute,
	navigate,
	normalizeRoute,
	onWorkspaceSelected,
	railClick,
	railOf,
	restoreAfterTransient,
	sceneOf,
	sectionOf,
	settingsRoute,
} from "./route";

describe("rail の導出（route = 唯一の SSOT、PL-4）", () => {
	it("各 rail の主 route はその rail を選ぶ", () => {
		expect(railOf("/lanes")).toBe("lanes");
		expect(railOf("/actions")).toBe("actions");
		expect(railOf("/devices")).toBe("devices");
		expect(railOf("/settings")).toBe("settings");
	});

	it("下位の path も同じ rail（最長 prefix 一致）", () => {
		expect(railOf("/lanes/vantage-point/lane/shell-3x3-slice1")).toBe("lanes");
		expect(railOf("/settings/updates")).toBe("settings");
	});

	it("⚠️ segment 境界で判定する（`/lanesx` は Lanes ではない）", () => {
		expect(railOf("/lanesx")).toBeUndefined();
		expect(railOf("/settingsfoo")).toBeUndefined();
	});

	it("どの rail にも当たらなければ未選択", () => {
		expect(railOf("/")).toBeUndefined();
		expect(railOf("")).toBeUndefined();
	});

	it("registry は上段 = Agents 群（Lanes）、下段 = ユーザツール（Actions / Devices / Settings）", () => {
		expect(SHELL_RAILS.map((r) => r.id)).toEqual(["lanes", "world", "actions", "devices", "settings"]);
		expect(SHELL_RAILS.filter((r) => r.anchor === "top").map((r) => r.id)).toEqual(["lanes", "world"]);
		expect(
			[...SHELL_RAILS]
				.filter((r) => r.anchor === "bottom")
				.sort((a, b) => a.order - b.order)
				.map((r) => r.id),
		).toEqual(["actions", "devices", "settings"]);
	});
});

describe("rail registry の契約 — 表を反復する（PL §5.2: 表に 1 行足すと、その行の検査も増える）", () => {
	it("id / route / order は表の中で重複しない（選択が 1 つに決まる）", () => {
		for (const values of [
			SHELL_RAILS.map((r) => r.id),
			SHELL_RAILS.map((r) => r.route),
			SHELL_RAILS.map((r) => String(r.order)),
		]) {
			expect(new Set(values).size, values.join(",")).toBe(values.length);
		}
	});

	it("order は段をまたいだ通し番号 — 上段の行は下段のどの行より小さい（列の並び = order の並び）", () => {
		const top = SHELL_RAILS.filter((r) => r.anchor === "top").map((r) => r.order);
		const bottom = SHELL_RAILS.filter((r) => r.anchor === "bottom").map((r) => r.order);
		expect(Math.max(...top)).toBeLessThan(Math.min(...bottom));
	});

	for (const rail of SHELL_RAILS) {
		it(`${rail.id}: 主 route とその下位で選ばれる`, () => {
			expect(railOf(rail.route)).toBe(rail.id);
			expect(railOf(`${rail.route}/x/y`)).toBe(rail.id);
			expect(normalizeRoute(rail.route)).toBe(rail.route);
		});

		it(`${rail.id}: Scene は Settings rail の下だけが設定`, () => {
			expect(sceneOf(rail.route)).toBe(rail.id === "settings" ? "settings" : "dev");
		});

		it(`${rail.id}: 別の rail から押すとこの rail へ移り、peek を開く`, () => {
			const from = SHELL_RAILS.find((r) => r.id !== rail.id)!;
			const start = navigate(initialRouteState(), from.route);
			const { state, form } = railClick(start, "slim", rail.id, "vp/lane/lead");
			expect(railOf(state.route)).toBe(rail.id);
			expect(form).toBe("full");
		});

		it(`${rail.id}: 選択中に押すと peek の開閉だけ（route は動かない）`, () => {
			const start = navigate(initialRouteState(), rail.route);
			const once = railClick(start, "full", rail.id, null);
			expect(once).toEqual({ state: start, form: "slim" });
			expect(railClick(once.state, once.form, rail.id, null).form).toBe("full");
		});
	}
});

describe("Scene の導出（開発 ⇄ 設定）", () => {
	it("Settings rail の下は設定、それ以外は開発", () => {
		expect(sceneOf("/settings")).toBe("settings");
		expect(sceneOf("/settings/updates")).toBe("settings");
		expect(sceneOf("/lanes")).toBe("dev");
		expect(sceneOf("/lanes/vp/root")).toBe("dev");
		expect(sceneOf("/actions")).toBe("dev");
	});

	it("未知の route は開発に倒す（設定は明示して入る場所）", () => {
		expect(sceneOf("/nowhere")).toBe("dev");
	});
});

describe("route の組み立てと分解", () => {
	it("lane address は `/` を含んだまま `/lanes/` の後ろに載る", () => {
		expect(laneRoute("vantage-point/lane/shell-3x3-slice1")).toBe(
			"/lanes/vantage-point/lane/shell-3x3-slice1",
		);
		expect(laneOf("/lanes/vantage-point/lane/shell-3x3-slice1")).toBe(
			"vantage-point/lane/shell-3x3-slice1",
		);
	});

	it("lane 未選択は `/lanes` だけ", () => {
		expect(laneRoute(null)).toBe("/lanes");
		expect(laneRoute(undefined)).toBe("/lanes");
		expect(laneRoute("")).toBe("/lanes");
		expect(laneOf("/lanes")).toBeUndefined();
	});

	it("lanes 以外の route から lane は取れない", () => {
		expect(laneOf("/actions")).toBeUndefined();
		expect(laneOf("/settings/vp/root")).toBeUndefined();
	});

	it("設定の section", () => {
		expect(settingsRoute()).toBe("/settings");
		expect(settingsRoute("updates")).toBe("/settings/updates");
		expect(sectionOf("/settings/updates")).toBe("updates");
		expect(sectionOf("/settings")).toBeUndefined();
		expect(sectionOf("/lanes/x")).toBeUndefined();
	});

	it("未知の route は既定（Lanes）に正規化する", () => {
		expect(DEFAULT_ROUTE).toBe("/lanes");
		expect(normalizeRoute("/nowhere")).toBe("/lanes");
		expect(normalizeRoute("")).toBe("/lanes");
		expect(normalizeRoute("/actions")).toBe("/actions");
		expect(normalizeRoute("/settings/updates")).toBe("/settings/updates");
	});
});

describe("遷移 — 設定を解くと前の開発に戻る（doc 87 §3）", () => {
	it("初期状態は Lanes の開発 Scene", () => {
		const s = initialRouteState();
		expect(s.route).toBe("/lanes");
		expect(s.devReturn).toBe("/lanes");
	});

	it("開発の中の移動は戻り先も一緒に進む", () => {
		const s = navigate(initialRouteState(), "/actions");
		expect(s).toEqual({ route: "/actions", devReturn: "/actions" });
	});

	it("設定に入っても戻り先は直前の開発 route のまま", () => {
		const dev = navigate(initialRouteState(), "/lanes/vp/root");
		const inSettings = navigate(dev, "/settings");
		expect(inSettings.route).toBe("/settings");
		expect(inSettings.devReturn).toBe("/lanes/vp/root");
		const section = navigate(inSettings, "/settings/updates");
		expect(section.devReturn).toBe("/lanes/vp/root");
	});

	it("Devices に入っても戻り先は直前の開発 route のまま（設定と同じ）", () => {
		const dev = navigate(initialRouteState(), "/lanes/vp/root");
		const inDevices = navigate(dev, "/devices");
		expect(inDevices).toEqual({ route: "/devices", devReturn: "/lanes/vp/root" });
		const toSettings = navigate(inDevices, "/settings");
		expect(toSettings.devReturn).toBe("/lanes/vp/root");
		expect(navigate(toSettings, "/devices").devReturn).toBe("/lanes/vp/root");
	});

	it("⚠️ Devices を開いたまま設定を閉じると Devices に戻る（Main Canvas は Devices のまま）", () => {
		const inSettings = navigate(navigate(navigate(initialRouteState(), "/lanes/vp/root"), "/devices"), "/settings");
		expect(closeSettings(inSettings, true)).toEqual({ route: "/devices", devReturn: "/lanes/vp/root" });
		expect(closeSettings(inSettings, false)).toEqual({ route: "/lanes/vp/root", devReturn: "/lanes/vp/root" });
	});

	it("設定を閉じると直前の開発 route に戻る", () => {
		const s = closeSettings(navigate(navigate(initialRouteState(), "/actions"), "/settings"));
		expect(s).toEqual({ route: "/actions", devReturn: "/actions" });
	});

	it("開発中に閉じても何も変わらない", () => {
		const dev = navigate(initialRouteState(), "/lanes/vp/root");
		expect(closeSettings(dev)).toBe(dev);
	});

	it("未知の route への navigate は既定に正規化される", () => {
		expect(navigate(initialRouteState(), "/nowhere").route).toBe("/lanes");
	});
});

describe("作業の選択（lane / component）が route に及ぼすもの", () => {
	it("Lanes にいれば選んだ lane が route に載る", () => {
		const s = onWorkspaceSelected(initialRouteState(), "vp/sub/x");
		expect(s).toEqual({ route: "/lanes/vp/sub/x", devReturn: "/lanes/vp/sub/x" });
	});

	it("⚠️ 設定中に作業を選んだら設定を抜けてその lane へ（旧 SettingsPanel の dismiss と同じ）", () => {
		const inSettings = navigate(initialRouteState(), "/settings");
		const s = onWorkspaceSelected(inSettings, "vp/root");
		expect(s.route).toBe("/lanes/vp/root");
		expect(sceneOf(s.route)).toBe("dev");
	});

	it("設定中に lane 以外（devices 等）を選んだら、直前の開発 route へ戻る", () => {
		const inSettings = navigate(navigate(initialRouteState(), "/actions"), "/settings");
		const s = onWorkspaceSelected(inSettings, null);
		expect(s.route).toBe("/actions");
	});

	it("⚠️ 設定中に lane 以外を選んで Lanes に戻る時は、古い lane を route に残さない", () => {
		const inSettings = navigate(navigate(initialRouteState(), "/lanes/vp/root"), "/settings");
		const s = onWorkspaceSelected(inSettings, null);
		expect(s.route).toBe("/lanes");
	});

	it("Actions にいる間は lane を選んでも Actions のまま（peek を奪わない）", () => {
		const onActions = navigate(initialRouteState(), "/actions");
		expect(onActions).toBe(onWorkspaceSelected(onActions, "vp/root"));
	});

	it("Devices が選ばれたら（外部・初期 state でも）Lanes から /devices へ。戻り先は今の lane", () => {
		const lanes = navigate(initialRouteState(), "/lanes/vp/root");
		expect(onWorkspaceSelected(lanes, null, true)).toEqual({
			route: "/devices",
			devReturn: "/lanes/vp/root",
		});
		expect(onWorkspaceSelected(initialRouteState(), null, true).route).toBe("/devices");
	});

	it("設定中に Devices が選ばれたら設定を抜けて /devices（戻り先は設定前の開発 route）", () => {
		const inSettings = navigate(navigate(initialRouteState(), "/lanes/vp/root"), "/settings");
		expect(onWorkspaceSelected(inSettings, null, true)).toEqual({
			route: "/devices",
			devReturn: "/lanes/vp/root",
		});
	});

	it("Actions にいる間は Devices が選ばれても Actions のまま（peek を奪わない）", () => {
		const onActions = navigate(initialRouteState(), "/actions");
		expect(onWorkspaceSelected(onActions, null, true)).toBe(onActions);
	});

	it("Devices 中の配り直しは identity を保つ", () => {
		const inDevices = navigate(navigate(initialRouteState(), "/lanes/vp/root"), "/devices");
		expect(onWorkspaceSelected(inDevices, null, true)).toBe(inDevices);
	});

	it("⚠️ Devices 中に lane が選ばれたら（Devices が解けたら）その lane へ", () => {
		const inDevices = navigate(navigate(initialRouteState(), "/actions"), "/devices");
		expect(onWorkspaceSelected(inDevices, "vp/sub/x", false)).toEqual({
			route: "/lanes/vp/sub/x",
			devReturn: "/lanes/vp/sub/x",
		});
	});

	it("⚠️ Devices が lane 無しで解けたら戻り先へ（Lanes なら古い lane を残さない）", () => {
		const fromLanes = navigate(navigate(initialRouteState(), "/lanes/vp/root"), "/devices");
		expect(onWorkspaceSelected(fromLanes, null, false).route).toBe("/lanes");
		const fromActions = navigate(navigate(initialRouteState(), "/actions"), "/devices");
		expect(onWorkspaceSelected(fromActions, null, false).route).toBe("/actions");
	});

	it("同じ選択の配り直しでは状態を作り直さない（identity が保たれる）", () => {
		const s = onWorkspaceSelected(initialRouteState(), "vp/root");
		expect(onWorkspaceSelected(s, "vp/root")).toBe(s);
	});
});

describe("rail の icon click（route と peek の開閉）", () => {
	const lanes = navigate(initialRouteState(), "/lanes/vp/root");

	it("別の rail を押す → その rail へ移り、peek を開く", () => {
		const r = railClick(lanes, "slim", "actions", "vp/root");
		expect(r.state.route).toBe("/actions");
		expect(r.form).toBe("full");
	});

	it("選択中の rail を full で押す → peek を畳む（route は動かない）", () => {
		const r = railClick(lanes, "full", "lanes", "vp/root");
		expect(r.state).toBe(lanes);
		expect(r.form).toBe("slim");
	});

	it("選択中の rail を slim で押す → peek を開く", () => {
		const r = railClick(lanes, "slim", "lanes", "vp/root");
		expect(r.state).toBe(lanes);
		expect(r.form).toBe("full");
	});

	it("Lanes rail に移るときは今の active lane を route に載せる", () => {
		const onActions = navigate(initialRouteState(), "/actions");
		const r = railClick(onActions, "full", "lanes", "vp/sub/x");
		expect(r.state.route).toBe("/lanes/vp/sub/x");
	});

	it("Settings の歯車 → 設定 Scene。戻り先は押す前の開発 route", () => {
		const r = railClick(lanes, "full", "settings", "vp/root");
		expect(sceneOf(r.state.route)).toBe("settings");
		expect(r.state.devReturn).toBe("/lanes/vp/root");
		expect(r.form).toBe("full");
	});

	it("設定中に Actions を押す → 設定を抜けて Actions（Scene は開発）", () => {
		const inSettings = railClick(lanes, "full", "settings", "vp/root").state;
		const r = railClick(inSettings, "full", "actions", "vp/root");
		expect(r.state.route).toBe("/actions");
		expect(sceneOf(r.state.route)).toBe("dev");
	});
});

describe("Devices から作業へ戻る（導線 A = Lanes rail / 導線 B = ✕）", () => {
	const fromLanes = navigate(navigate(initialRouteState(), "/lanes/vp/root"), "/devices");
	const fromActions = navigate(navigate(initialRouteState(), "/actions"), "/devices");

	it("戻る lane は「戻り先 route の lane」→「Devices 直前の lane」の順", () => {
		expect(devicesReturnLane(fromLanes, "vp/other")).toBe("vp/root");
		expect(devicesReturnLane(fromActions, "vp/other")).toBe("vp/other");
		expect(devicesReturnLane(fromActions, null)).toBeNull();
	});

	it("✕ は戻り先へ。戻り先が Lanes なら戻る lane を route に載せる", () => {
		expect(closeDevices(fromLanes, "vp/root")).toEqual({
			route: "/lanes/vp/root",
			devReturn: "/lanes/vp/root",
		});
		expect(closeDevices(fromLanes, null).route).toBe("/lanes");
		expect(closeDevices(fromActions, "vp/root")).toEqual({ route: "/actions", devReturn: "/actions" });
	});

	it("Devices にいなければ何も変わらない", () => {
		const dev = navigate(initialRouteState(), "/lanes/vp/root");
		expect(closeDevices(dev, "vp/x")).toBe(dev);
	});

	it("Lanes rail は戻る lane を route に載せる（active lane が Devices で消えていても）", () => {
		const r = railClick(fromActions, "full", "lanes", devicesReturnLane(fromActions, "vp/root"));
		expect(r.state.route).toBe("/lanes/vp/root");
		expect(r.form).toBe("full");
	});

	it("Devices の rail → /devices。戻り先は押す前の開発 route", () => {
		const lanes = navigate(initialRouteState(), "/lanes/vp/root");
		const r = railClick(lanes, "slim", "devices", "vp/root");
		expect(r.state).toEqual({ route: "/devices", devReturn: "/lanes/vp/root" });
		expect(r.form).toBe("full");
	});
});

describe("一時遷移（`b` の capture）からの戻り", () => {
	const lanes = navigate(initialRouteState(), "/lanes/vp/root");
	const placed = navigate(lanes, "/actions");

	it("capture が置いた route のままなら、入る前に戻す", () => {
		expect(restoreAfterTransient(placed, lanes, "/actions", null, false)).toBe(lanes);
	});

	it("⚠️ その間に user が別の場所へ移っていたら、戻さない（後から打ち消さない）", () => {
		const moved = navigate(placed, "/settings");
		expect(restoreAfterTransient(moved, lanes, "/actions", null, false)).toBe(moved);
	});

	it("⚠️ その間に作業の選択が変わっていたら、戻り先にも同じ規則を当てる", () => {
		expect(restoreAfterTransient(placed, lanes, "/actions", "vp/sub/x", true).route).toBe(
			"/lanes/vp/sub/x",
		);
		const inSettings = navigate(lanes, "/settings");
		const fromSettings = navigate(inSettings, "/actions");
		const back = restoreAfterTransient(fromSettings, inSettings, "/actions", "vp/sub/x", true);
		expect(sceneOf(back.route)).toBe("dev");
		expect(back.route).toBe("/lanes/vp/sub/x");
	});
});

// Action Memory: mem_1ChqEmwUBZ3HRR1VvdvffT
describe("World workspace", () => {
 it("World 選択は /world、Actions の peek は奪わない", () => {
  expect(laneRoute("world/lane/lead")).toBe("/world");
  expect(onWorkspaceSelected(initialRouteState(), "world/lane/lead").route).toBe("/world");
  const actions = navigate(initialRouteState(), "/actions");
  expect(onWorkspaceSelected(actions, "world/lane/lead")).toBe(actions);
 });
 it("World から設定・Devices を経て元の World へ戻る", () => {
  const world = navigate(initialRouteState(), "/world");
  expect(closeSettings(navigate(world, "/settings")).route).toBe("/world");
  const devices = navigate(world, "/devices");
  expect(devicesReturnLane(devices, null)).toBe("world/lane/lead");
  expect(closeDevices(devices, "world/lane/lead").route).toBe("/world");
  expect(onWorkspaceSelected(devices, "world/lane/lead").route).toBe("/world");
  expect(onWorkspaceSelected(world, "repo/lane/lead").route).toBe("/lanes/repo/lane/lead");
 });
});
