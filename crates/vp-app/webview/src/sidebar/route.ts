import { type RailDef, selectRailId } from "@chronista-club/creo-ui/shells";
import type { SidebarForm } from "./form";
import { SHELL_RAILS, type ShellRailId } from "./shell-rails";

export { SHELL_RAILS, type ShellRailId, type ShellRailSpec } from "./shell-rails";
export type ShellScene = "dev" | "settings";

export const DEFAULT_ROUTE = "/lanes";

const LANES = "/lanes";
const SETTINGS = "/settings";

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

export function laneOf(route: string): string | undefined {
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
	return addr ? `${LANES}/${addr}` : LANES;
}

export function settingsRoute(section?: string): string {
	return section ? `${SETTINGS}/${section}` : SETTINGS;
}

export function normalizeRoute(route: string): string {
	return railOf(route) === undefined ? DEFAULT_ROUTE : route;
}

/** 不変条件: 開発 Scene にいる間は `devReturn === route`。設定に入った時だけ分かれる。 */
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
	if (sceneOf(route) === "settings") return { route, devReturn: state.devReturn };
	return { route, devReturn: route };
}

export function closeSettings(state: RouteState): RouteState {
	if (sceneOf(state.route) !== "settings") return state;
	return { route: state.devReturn, devReturn: state.devReturn };
}

export function onWorkspaceSelected(state: RouteState, addr: string | null): RouteState {
	if (sceneOf(state.route) === "settings") {
		if (addr) return navigate(state, laneRoute(addr));
		const back = closeSettings(state);
		return railOf(back.route) === "lanes" ? navigate(back, laneRoute(null)) : back;
	}
	if (railOf(state.route) === "lanes") return navigate(state, laneRoute(addr));
	return state;
}

export function restoreAfterTransient(
	current: RouteState,
	saved: RouteState,
	placed: string,
	activeLane: string | null,
	selectionChanged: boolean,
): RouteState {
	if (current.route !== placed) return current;
	return selectionChanged ? onWorkspaceSelected(saved, activeLane) : saved;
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
