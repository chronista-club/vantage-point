import { createEffect, createSignal, flush, onCleanup } from 'solid-js'
import { onDevicesClose } from "../../devices-bridge";
import { collapseSidebar, expandSidebar, sidebarForm } from "./form";
import { sendIpc } from "./ipc";
import { laneAddressKey } from "./lane";
import {
	WORLD_LANE,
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
// World の選択は通常 repo の戻り先を更新しない。
const LAST_REPO_LANE_KEY = "vp:last-repo-lane";
// 同じ WebView の reload をまたぐ戻り先。保存不可の環境では通常の名簿へフォールバックする。
function readLastRepoLane(): string | null {
	try { return sessionStorage.getItem(LAST_REPO_LANE_KEY); } catch { return null; }
}
let lastRepoLane: string | null = readLastRepoLane();
type WorkspaceRail = "lanes" | "world";
let pendingWorkspace: WorkspaceRail | null = null;
let sentWorkspaceLane: string | null = null;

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
	if (target && pendingWorkspace) sentWorkspaceLane = target.lane;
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

/** 履歴の lane が消えた場合は、到着済みの名簿から戻り先を選ぶ。 */
function workspaceTarget(rail: WorkspaceRail): { path: string; lane: string } | undefined {
	const worldPath = sidebar.activity.world_path;
	const preferred = rail === "world" ? WORLD_LANE : lastRepoLane;
	const found = Object.entries(sidebar.lanes_by_repo)
		.filter(([path]) => rail === "world" ? path === worldPath : path !== worldPath)
		.flatMap(([path, lanes]) => (lanes ?? []).map(l => ({ path, lane: laneAddressKey(l) })))
		.filter(t => rail === "world" ? t.lane === WORLD_LANE : t.lane !== WORLD_LANE);
	return found.find(t => t.lane === preferred) ?? found[0];
}

/** Lanes / World の明示選択を応答まで保持する。Settings / Devices は戻り先を持つ訪問先。 */
function selectRailWorkspace(rail: ShellRailId): string | null {
	if (rail !== "lanes" && rail !== "world") {
		if (rail === "actions") pendingWorkspace = null;
		return activeLane();
	}
	const previousPending = pendingWorkspace;
	pendingWorkspace = rail;
	sentWorkspaceLane = null;
	const target = workspaceTarget(rail);
	if (target) {
		// 前の選択の応答を待たず往復できるよう、rail が変わる時は同じ active lane でも送る。
		if (currentRail() !== rail || sidebar.devices_active || activeLane() !== target.lane) {
			sentWorkspaceLane = target.lane;
			sendIpc({ t: "lane:select", path: target.path, address: target.lane });
		}
		if (!previousPending && !sidebar.devices_active && activeLane() === target.lane) pendingWorkspace = null;
		return target.lane;
	}
	if (rail === "lanes" && sidebar.devices_active) sendIpc({ t: "devices:close" });
	return null;
}

export function clickRail(rail: ShellRailId): void {
	const lane = selectRailWorkspace(rail);
	const r = railClick(routeState(), sidebarForm(), rail, lane);
	setRouteState(r.state);
	syncDevicesSelection(r.state);
	applyForm(r.form);
}

export function showRail(rail: ShellRailId): void {
	if (railOf(routeState().route) !== rail) {
		const lane = selectRailWorkspace(rail);
		const next = railClick(routeState(), "full", rail, lane).state;
		setRouteState(next);
		syncDevicesSelection(next);
	}
	expandSidebar();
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
	// 両方向の明示選択を名簿の到着まで待つ。訪問先にいる間は Main Canvas を奪わない。
	createEffect(() => {
		const rail = currentRail();
		return { rail, target: rail === "world" || rail === "lanes" ? workspaceTarget(rail) : undefined };
	}, ({ rail, target }) => {
		if (pendingWorkspace === rail && target && sentWorkspaceLane !== target.lane) {
			sentWorkspaceLane = target.lane;
			sendIpc({ t: "lane:select", path: target.path, address: target.lane });
		}
	});
	createEffect(workspaceSelection, () => {
		const lane = activeLane();
		if (lane) {
			lastLane = lane;
			if (lane !== WORLD_LANE) {
				lastRepoLane = lane;
				try { sessionStorage.setItem(LAST_REPO_LANE_KEY, lane); } catch { /* 保存できない WebView でも選択は続ける。 */ }
			}
		}
		const pending = pendingWorkspace;
		const fulfilled = pending !== null && sentWorkspaceLane !== null && lane === sentWorkspaceLane;
		if (fulfilled) pendingWorkspace = null;
		// 応答より後に開いた Settings / Devices と、応答待ちの作業 rail を保つ。
		if (pending && !sidebar.devices_active) {
			const rail = currentRail();
			if (rail === "settings" || rail === "devices" || (rail === pending && !fulfilled)) return;
		}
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
