import { createEffect, createSignal, flush, onCleanup } from 'solid-js'
import { onDevicesClose } from "../../devices-bridge";
import { collapseSidebar, expandSidebar, sidebarForm } from "./form";
import { sendIpc } from "./ipc";
import { laneAddressKey } from "./lane";
import {
	type RouteState,
	type ShellRailId,
	type ShellScene,
	closeDevices,
	closeSettings,
	devicesReturnLane,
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

/** Devices に入る直前まで Rust が active にしていた lane。devices:select が active lane を消すので、ここで覚える。 */
let lastLane: string | null = null;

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
	setRouteState((s) => closeSettings(s, sidebar.devices_active));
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

/** 戻る lane のうち、今も名簿に居るもの（消えた lane へ lane:select を送ると Rust が黙って捨てる）。 */
function returnLaneTarget(): { lane: string; path: string } | null {
	const lane = devicesReturnLane(routeState(), lastLane);
	if (!lane) return null;
	for (const [path, lanes] of Object.entries(sidebar.lanes_by_repo)) {
		if (lanes?.some((l) => laneAddressKey(l) === lane)) return { lane, path };
	}
	return null;
}

/** Rust の Devices を解く。戻る lane があれば lane:select（activate_lane が Devices を解く）、無ければ devices:close。 */
function releaseDevices(): string | null {
	const target = returnLaneTarget();
	sendIpc(target ? { t: "lane:select", path: target.path, address: target.lane } : { t: "devices:close" });
	return target?.lane ?? null;
}

/**
 * Devices の rail に着いたのに Rust がまだ Devices でなければ、Main Canvas を Devices に替えてもらう。
 * ⚠️ 着いた route は引数で受ける — Solid 2 の signal は flush まで書き込み前の値を返すので、set 直後に読めない。
 */
function syncDevicesSelection(next: RouteState): void {
	if (railOf(next.route) === "devices" && !sidebar.devices_active) {
		sendIpc({ t: "devices:select" });
	}
}

export function clickRail(rail: ShellRailId): void {
	// Lanes を押したら Main Canvas も作業に戻す — Rust が Devices のままだと route だけ lane に進んで #pane-devices が残る。
	const lane = rail === "lanes" && sidebar.devices_active ? releaseDevices() : activeLane();
	const r = railClick(routeState(), sidebarForm(), rail, lane);
	setRouteState(r.state);
	syncDevicesSelection(r.state);
	applyForm(r.form);
}

export function showRail(rail: ShellRailId): void {
	if (railOf(routeState().route) !== rail) {
		const lane = rail === "lanes" && sidebar.devices_active ? releaseDevices() : activeLane();
		const next = railClick(routeState(), "full", rail, lane).state;
		setRouteState(next);
		syncDevicesSelection(next);
	}
	expandSidebar();
	// 呼び手が直後に表示された rail を検索・focus するため、ここで確定する。
	flush();
}

/** Devices pane の ✕（editor-host → devices-bridge）。Devices に入る前の route へ戻し、Rust の Devices も解く。 */
export function leaveDevices(): void {
	if (!sidebar.devices_active) {
		// Rust は Devices でない（scene の切替で出た Devices pane 等）。route が食い違っていれば揃えるだけ。
		setRouteState((s) => closeDevices(s, activeLane()));
		return;
	}
	const lane = releaseDevices();
	setRouteState((s) => closeDevices(s, lane));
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
	setRouteState(
		restoreAfterTransient(current, t.saved, t.placed, activeLane(), changed, sidebar.devices_active),
	);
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
		const lane = activeLane();
		if (lane) lastLane = lane;
		setRouteState((s) => onWorkspaceSelected(s, lane, sidebar.devices_active));
	});
	createEffect(() => ({ route: currentRoute(), scene: currentScene() }), ({ route, scene }) => {
		const shell = document.getElementById("app-shell");
		if (!shell) return;
		shell.dataset.route = route;
		shell.dataset.scene = scene;
	});
	onCleanup(onDevicesClose(leaveDevices));
}
