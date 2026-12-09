import { type RailDef, selectRailId } from "@chronista-club/creo-ui/shells";
import type { SidebarForm } from "./form";
import { SHELL_RAILS, type ShellRailId } from "./shell-rails";

export { SHELL_RAILS, type ShellRailId, type ShellRailSpec } from "./shell-rails";
export type ShellScene = "dev" | "settings";

export const DEFAULT_ROUTE = "/lanes";

export const WORLD_LANE = "world/lane/lead";
export const WORLD_ROUTE = "/world";

const LANES = "/lanes";
const SETTINGS = "/settings";
export const DEVICES_ROUTE = "/devices";

const NOTHING = () => null;
const ROUTE_TABLE: readonly RailDef[] = SHELL_RAILS.map((r) => ({
	id: r.id,
	route: r.route,
	order: r.order,
	labelKey: r.label,
	icon: NOTHING,
	peek: NOTHING,
}));

export function railOf(route: string): ShellRailId | undefined {
	return selectRailId(route, ROUTE_TABLE) as ShellRailId | undefined;
}

export function sceneOf(route: string): ShellScene {
	return railOf(route) === "settings" ? "settings" : "dev";
}

/** 作業から離れて訪れる場所（設定 = 上に被せる面、Devices = Main Canvas を機材に替える）。戻り先を持ち越す。 */
function isAway(route: string): boolean {
	const rail = railOf(route);
	return rail === "settings" || rail === "devices";
}

export function laneOf(route: string): string | undefined {
	if (railOf(route) === "world") return WORLD_LANE;
	if (railOf(route) !== "lanes") return undefined;
	const rest = route.slice(LANES.length + 1);
	return rest.length > 0 ? rest : undefined;
}

export function sectionOf(route: string): string | undefined {
	if (railOf(route) !== "settings") return undefined;
	const rest = route.slice(SETTINGS.length + 1);
	return rest.length > 0 ? rest : undefined;
}

export function laneRoute(addr: string | null | undefined): string {
	return addr === WORLD_LANE ? WORLD_ROUTE : addr ? `${LANES}/${addr}` : LANES;
}

export function settingsRoute(section?: string): string {
	return section ? `${SETTINGS}/${section}` : SETTINGS;
}

export function normalizeRoute(route: string): string {
	return railOf(route) === undefined ? DEFAULT_ROUTE : route;
}

/** 不変条件: 作業の rail（Lanes / Actions）にいる間は `devReturn === route`。設定・Devices に入った時だけ分かれる。 */
export interface RouteState {
	route: string;
	devReturn: string;
}

export function initialRouteState(): RouteState {
	return { route: DEFAULT_ROUTE, devReturn: DEFAULT_ROUTE };
}

export function navigate(state: RouteState, to: string): RouteState {
	const route = normalizeRoute(to);
	if (route === state.route) return state;
	if (isAway(route)) return { route, devReturn: state.devReturn };
	return { route, devReturn: route };
}

/** ⚠️ Devices を開いたまま設定に入っていたら Devices に戻る — Main Canvas は Rust 側で Devices のまま。 */
export function closeSettings(state: RouteState, devicesActive = false): RouteState {
	if (sceneOf(state.route) !== "settings") return state;
	if (devicesActive) return { route: DEVICES_ROUTE, devReturn: state.devReturn };
	return { route: state.devReturn, devReturn: state.devReturn };
}

/** Devices から作業へ戻る lane。「戻り先 route の lane」→「Devices 直前に Rust が active にしていた lane」の順。 */
export function devicesReturnLane(state: RouteState, lastLane: string | null): string | null {
	return laneOf(state.devReturn) ?? lastLane ?? null;
}

/** Devices を閉じた後の route（✕ / Devices が lane 無しで解けた）。戻り先が Lanes なら戻る lane を載せる。 */
export function closeDevices(state: RouteState, lane: string | null): RouteState {
	if (railOf(state.route) !== "devices") return state;
	const back = railOf(state.devReturn) === "lanes" ? laneRoute(lane) : state.devReturn;
	return { route: back, devReturn: back };
}

/**
 * 作業の選択（Rust の active lane / devices_active）が変わった時の route。
 * - Devices が選ばれた: 作業の rail・設定から `/devices` へ。Actions は peek だけの rail なので奪わない。
 * - Devices が解けた: lane があればその lane へ、無ければ戻り先へ。
 */
export function onWorkspaceSelected(
	state: RouteState,
	addr: string | null,
	devices = false,
): RouteState {
	const rail = railOf(state.route);
	if (devices) {
		if (rail === "devices" || rail === "actions") return state;
		return navigate(state, DEVICES_ROUTE);
	}
	if (rail === "devices") {
		return addr ? navigate(state, laneRoute(addr)) : closeDevices(state, null);
	}
	if (sceneOf(state.route) === "settings") {
		if (addr) return navigate(state, laneRoute(addr));
		const back = closeSettings(state);
		return railOf(back.route) === "lanes" ? navigate(back, laneRoute(null)) : back;
	}
	if (rail === "lanes" || rail === "world") return navigate(state, laneRoute(addr));
	return state;
}

export function restoreAfterTransient(
	current: RouteState,
	saved: RouteState,
	placed: string,
	activeLane: string | null,
	selectionChanged: boolean,
	devices = false,
): RouteState {
	if (current.route !== placed) return current;
	return selectionChanged ? onWorkspaceSelected(saved, activeLane, devices) : saved;
}

export function railClick(
	state: RouteState,
	form: SidebarForm,
	rail: ShellRailId,
	activeLane: string | null | undefined,
): { state: RouteState; form: SidebarForm } {
	if (railOf(state.route) === rail) {
		return { state, form: form === "full" ? "slim" : "full" };
	}
	const target = rail === "lanes" ? laneRoute(activeLane) : railRouteOf(rail);
	return { state: navigate(state, target), form: "full" };
}

function railRouteOf(rail: ShellRailId): string {
	return SHELL_RAILS.find((r) => r.id === rail)?.route ?? DEFAULT_ROUTE;
}
