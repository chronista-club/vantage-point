import { createEffect, createSignal, flush } from 'solid-js'
import { collapseSidebar, expandSidebar, sidebarForm } from "./form";
import {
	type RouteState,
	type ShellRailId,
	type ShellScene,
	closeSettings,
	initialRouteState,
	navigate,
	onWorkspaceSelected,
	railClick,
	railOf,
	restoreAfterTransient,
	sceneOf,
} from "./route";
import { sidebar } from "./store";

const [routeState, setRouteState] = createSignal<RouteState>(initialRouteState());

export function currentRoute(): string {
	return routeState().route;
}

export function currentScene(): ShellScene {
	return sceneOf(routeState().route);
}

export function currentRail(): ShellRailId | undefined {
	return railOf(routeState().route);
}

export function navigateTo(route: string): void {
	setRouteState((s) => navigate(s, route));
}

export function leaveSettings(): void {
	setRouteState((s) => closeSettings(s));
}

function activeLane(): string | null {
	if (sidebar.devices_active) return null;
	return sidebar.active_lane_address ?? null;
}

function applyForm(next: "full" | "slim"): void {
	if (next === sidebarForm()) return;
	if (next === "full") expandSidebar();
	else collapseSidebar();
}

export function clickRail(rail: ShellRailId): void {
	const r = railClick(routeState(), sidebarForm(), rail, activeLane());
	setRouteState(r.state);
	applyForm(r.form);
}

export function showRail(rail: ShellRailId): void {
	if (railOf(routeState().route) !== rail) {
		setRouteState(railClick(routeState(), "full", rail, activeLane()).state);
	}
	expandSidebar();
	// 呼び手が直後に表示された rail を検索・focus するため、ここで確定する。
	flush();
}

export interface TransientRoute {
	saved: RouteState;
	placed: string;
	selection: string;
}

export function enterTransientRoute(rail: ShellRailId): TransientRoute {
	const saved = routeState();
	const selection = workspaceSelection();
	showRail(rail);
	return { saved, placed: routeState().route, selection };
}

export function leaveTransientRoute(t: TransientRoute): boolean {
	const current = routeState();
	const changed = workspaceSelection() !== t.selection;
	setRouteState(restoreAfterTransient(current, t.saved, t.placed, activeLane(), changed));
	return current.route === t.placed;
}

export function workspaceSelection(): string {
	return JSON.stringify([
		sidebar.active_lane_address ?? null,
		sidebar.devices_active,
	]);
}

export function useRouteSync(): void {
	createEffect(workspaceSelection, () => {
		setRouteState((s) => onWorkspaceSelected(s, activeLane()));
	});
	createEffect(() => ({ route: currentRoute(), scene: currentScene() }), ({ route, scene }) => {
		const shell = document.getElementById("app-shell");
		if (!shell) return;
		shell.dataset.route = route;
		shell.dataset.scene = scene;
	});
}

