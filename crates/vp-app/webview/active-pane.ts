import {
	APP_PANE_REGISTRY,
	type AppPaneId,
	EMPTY_APP_PANE,
	appPaneOfKind,
} from "./app-pane-registry";

export interface ActivePaneInfo {
	kind?: string | null;
	pane_id?: string | null;
	chat?: boolean;
	lane_name?: string | null;
	cwd?: string | null;
	branch?: string | null;
	session_id?: string | null;
	agent?: string | null;
}

export type ActivePaneRoute =
	| { to: "empty" }
	| { to: "lane"; address: string }
	| { to: "visit"; paneId: AppPaneId }
	| { to: "unknown"; kind: string };

export function activePaneRouteOf(info: ActivePaneInfo | null): ActivePaneRoute {
	const kind = info?.kind;
	if (!kind) return { to: "empty" };
	const pane = appPaneOfKind(APP_PANE_REGISTRY, kind);
	if (!pane) return { to: "unknown", kind };
	if (pane.id === "empty") return { to: "empty" };
	if (pane.id === "lane" && info?.pane_id) return { to: "lane", address: info.pane_id };
	return { to: "visit", paneId: pane.id };
}

export function applyPaneSwitch(info: ActivePaneInfo | null): void {
	const pane = appPaneOfKind(APP_PANE_REGISTRY, info?.kind) ?? EMPTY_APP_PANE;
	const targetId = pane.domId;
	for (const el of document.querySelectorAll(".pane")) {
		const isActive = el.id === targetId;
		el.classList.toggle("active", isActive);
	}
	if (pane.id === "lane") {
		// showLane は term.ts の installTerm の closure にあるので window 経由で呼ぶ。
		// chat lane は xterm を持たないので isChat を渡して placeholder を抑止する。
		try {
			(
				window as unknown as {
					showLane?: (a: string | null, isChat: boolean) => void;
				}
			).showLane?.(info?.pane_id ?? null, !!info?.chat);
		} catch (_) {}
	}
}

export function installBundleProbe(): void {
	(window as unknown as { vpBundleProbe: () => unknown }).vpBundleProbe = () => {
		const w = window as unknown as Record<string, unknown>;
		const paneTerminal = document.querySelector("#pane-lane");
		return {
			bundleStatus: w.vpBundleStatus,
			vpAppLayoutDefined: typeof w.vpAppLayout !== "undefined",
			setActivePaneDefined: typeof w.setActivePane === "function",
			vpDispatchDefined: typeof w.vpDispatch === "function",
			showLaneDefined: typeof w.showLane === "function",
			laneInstancesSize:
				w.__vpLanes instanceof Map ? w.__vpLanes.size : "no __vpLanes",
			paneCount: document.querySelectorAll("[data-app-pane]").length,
			paneTerminalOpacity: paneTerminal
				? getComputedStyle(paneTerminal).opacity
				: null,
		};
	};
	console.info(
		"[vp-bundle] vpBundleProbe registered (call window.vpBundleProbe() in console)",
	);
}
