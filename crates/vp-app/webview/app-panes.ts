import {
	type Layout,
	type ResolvedMap,
	type Scene,
	cloneLayout,
	resolve,
} from "@chronista-club/creo-ui-layout";
import { APP_PANE_REGISTRY, appPaneById, appScenesOf, presetCycleOf } from "./app-pane-registry";
import { layoutEngine } from "./layout-host";
import { replayMotion } from "./spatial-motion";

export const APP_SCOPE = "app";

export const APP_SCENES: readonly Scene[] = appScenesOf(APP_PANE_REGISTRY);

const APP_SCENE_BY_ID = new Map(APP_SCENES.map((s) => [s.id, s]));

export const PRESET_CYCLE: readonly string[] = presetCycleOf(APP_PANE_REGISTRY);

export function primaryAppPane(resolved: ResolvedMap): string | null {
	let best: string | null = null;
	let bestKey = Number.NEGATIVE_INFINITY;
	for (const [id, p] of Object.entries(resolved)) {
		if (p.rect.w <= 0 || p.rect.h <= 0) continue;
		const key = (p.floating ? 10 : 0) + p.attention;
		if (key >= bestKey) {
			best = id;
			bestKey = key;
		}
	}
	return best;
}

let currentSceneId: string | null = null;

export function currentAppSceneId(): string | null {
	return currentSceneId;
}

function applySceneToEngine(scene: Scene): void {
	layoutEngine.applyScene(APP_SCOPE, scene);
}

export function applyAppLayoutFromAi(next: Layout): void {
	layoutEngine.update(APP_SCOPE, () => cloneLayout(next));
	layoutEngine.settle(APP_SCOPE, "ai");
	currentSceneId = null;
	transientVisit = false;
	beforeVisit = null;
}

export function applyAppScene(id: string): boolean {
	transientVisit = false;
	const scene = APP_SCENE_BY_ID.get(id);
	if (!scene) {
		console.warn(`[app-panes] unknown scene: ${id}`);
		return false;
	}
	applySceneToEngine(scene);
	currentSceneId = id;
	return true;
}

let transientVisit = false;
let beforeVisit: { layout: Layout; sceneId: string | null } | null = null;

export function visitAppPane(paneId: string): boolean {
	const sceneId = appPaneById(APP_PANE_REGISTRY, paneId)?.scene.id;
	if (!sceneId) {
		console.warn(`[app-panes] unknown pane to visit: ${paneId}`);
		return false;
	}
	if (!transientVisit) {
		beforeVisit = {
			layout: cloneLayout(layoutEngine.current(APP_SCOPE)),
			sceneId: currentSceneId,
		};
	}
	const scene = APP_SCENE_BY_ID.get(sceneId);
	if (!scene) {
		console.warn(`[app-panes] unknown scene: ${sceneId}`);
		transientVisit = false;
		return false;
	}
	// ⚠️ 訪問の印は engine 適用の前に立てる（notify が同期で renderAppPanes を呼ぶため）。
	transientVisit = true;
	applySceneToEngine(scene);
	currentSceneId = sceneId;
	return true;
}

export function pushedBackAppPane(): string | null {
	return transientVisit && beforeVisit ? primaryAppPane(resolve(beforeVisit.layout)) : null;
}

export function closeAppPaneVisit(): void {
	if (transientVisit && beforeVisit) {
		applySceneToEngine({
			id: "visit-return",
			name: "Visit return",
			layout: beforeVisit.layout,
		});
		currentSceneId = beforeVisit.sceneId;
		transientVisit = false;
		beforeVisit = null;
		return;
	}
	transientVisit = false;
	beforeVisit = null;
	applyAppScene("lane-focus");
}

export function cycleAppScene(direction: 1 | -1): boolean {
	const idx = currentSceneId ? PRESET_CYCLE.indexOf(currentSceneId) : -1;
	const next = PRESET_CYCLE[(idx + direction + PRESET_CYCLE.length) % PRESET_CYCLE.length];
	return applyAppScene(next);
}

export function appLayoutReady(): boolean {
	return layoutEngine.history(APP_SCOPE).length > 0;
}

export function isAppPaneVisible(id: string): boolean {
	const p = layoutEngine.resolved(APP_SCOPE)[id];
	return !!p && p.rect.w > 0 && p.rect.h > 0;
}

const laneStates = new Map<string, { layout: Layout; sceneId: string | null }>();

export function saveAppStateFor(lane: string): void {
	if (transientVisit && beforeVisit) {
		const primary = primaryAppPane(resolve(beforeVisit.layout));
		if (primary === null || primary === "empty") return;
		laneStates.set(lane, {
			layout: cloneLayout(beforeVisit.layout),
			sceneId: beforeVisit.sceneId,
		});
		return;
	}
	const primary = primaryAppPane(layoutEngine.resolved(APP_SCOPE));
	if (primary === null || primary === "empty") return;
	laneStates.set(lane, {
		layout: cloneLayout(layoutEngine.current(APP_SCOPE)),
		sceneId: currentSceneId,
	});
}

export function restoreAppStateFor(lane: string): void {
	transientVisit = false;
	const saved = laneStates.get(lane);
	if (!saved) {
		applyAppScene("lane-focus");
		return;
	}
	applySceneToEngine({ id: `lane:${lane}`, name: `Lane ${lane}`, layout: saved.layout });
	currentSceneId = saved.sceneId;
}

/**
 * Rust が lane を指した時の配置。lane が変われば記憶から戻し、同じ lane なら訪問（Devices 等）だけ閉じる。
 * ⚠️ 同じ lane でも訪問は閉じる — Devices は active lane を消すので、Lrail の Lanes で同じ lane に戻ると
 * 「lane は変わっていない」になり、閉じないと Main Canvas が #pane-devices に取り残される。
 * 訪問していない同じ lane の配り直し（header refresh）では何もしない（hotkey で選んだ配置を巻き戻さない）。
 */
export function settleLaneArrival(lane: string, laneChanged: boolean): void {
	if (laneChanged) restoreAppStateFor(lane);
	else if (transientVisit) closeAppPaneVisit();
}

export function _resetForTest(): void {
	currentSceneId = null;
	laneStates.clear();
	transientVisit = false;
	beforeVisit = null;
}

const ARRIVE_CLEAR_MS = 1500;

const ABSENT = { rect: { x: 0, y: 0, w: 0, h: 0 }, attention: 0, floating: false } as const;

export function installAppPanes(root: ParentNode = document): () => void {
	return layoutEngine.subscribe((scope, resolved) => {
		if (scope === APP_SCOPE) renderAppPanes(root, resolved);
	});
}

function renderAppPanes(root: ParentNode, resolved: ResolvedMap): void {
	const primary = primaryAppPane(resolved);
	const pushedId = pushedBackAppPane();
	const elements = root.querySelectorAll<HTMLElement>(".pane[data-app-pane]");
	elements.forEach((el) => {
		const id = el.dataset.appPane;
		if (!id) return;
		const p = resolved[id] ?? ABSENT;
		const visible = p.rect.w > 0 && p.rect.h > 0;
		const wasVisible = el.style.visibility === "visible";
		const wasPushed = el.dataset.depthPushed === "true";
		// 非表示は「全面サイズ + 透明」。面積 0 を書くと xterm の container が 0×0 になり PTY resize が走る。
		el.style.left = visible ? `${p.rect.x * 100}%` : "0%";
		el.style.top = visible ? `${p.rect.y * 100}%` : "0%";
		el.style.width = visible ? `${p.rect.w * 100}%` : "100%";
		el.style.height = visible ? `${p.rect.h * 100}%` : "100%";
		el.style.opacity = visible ? "1" : "0";
		el.style.pointerEvents = visible ? "auto" : "none";
		// ⚠️ visibility:hidden は必須: opacity:0 + pointer-events:none でも pane 内の iframe が WebKit compositor の
		// scroll hit-test に残り、wheel だけを吸い込む。
		el.style.visibility = visible ? "visible" : "hidden";
		el.style.zIndex = p.floating ? String(100 + Math.round(p.attention * 100)) : "0";
		el.classList.toggle("active", id === primary);
		// 退いた出発点は見せない（見える pane は compositor の scroll hit-test に残る）。印は戻る時の keyframe 選択にだけ使う。
		if (!visible && id === pushedId && id !== primary) el.dataset.depthPushed = "true";
		else delete el.dataset.depthPushed;
		// transition でなく animation にするのは、静止時の transform を `none` に保つため（fixed popup の containing block、spatial-motion.ts 参照）。
		if (visible && !wasVisible) replayMotion(el, "arrive", wasPushed ? "depth" : "stage", ARRIVE_CLEAR_MS);
	});
}
