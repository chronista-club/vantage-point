import { navigationFeedback, type NavigationFeedback } from './midi-pins';
import {
	type ApplyPolicy,
	type DominanceDirection,
	type DriverRun,
	type Layout,
	type PaneRef,
	type ResolvedMap,
	type TransitionDriver,
	cloneLayout,
	createTimeDriver,
	equalize,
	jumpDriver,
	memberIds,
	moveDominance,
	proposeLayout,
	resolve,
	setShare,
	settleRelease,
} from "@chronista-club/creo-ui-layout";
import { PaneStage, useEngineResolved } from "@chronista-club/creo-ui-layout/solid";
import { onCleanup, onSettled } from "solid-js";
import { render } from "@solidjs/web";
import { type EditorFeedback, type FleetOp, type FleetPayload, computeFeedback, mapControl, mapScriptAction } from "./fleet";
import { layoutEngine } from "./layout-host";
import { registerLayoutScope } from "./layout-mcp";
import {
	GALLERY_CSS,
	type LayoutSpec,
	STORIES,
	applyLayoutSpec,
	isGalleryHash,
	layoutNotation,
	layoutSnapshot,
	storyPaneHtml,
	takeRecent,
	toggleGalleryHash,
} from "./gallery";

const SCOPE = "gallery";

const RAISE_SHARE = 0.55;

const engine = layoutEngine;
engine.update(SCOPE, () => initialLayout());
engine.settle(SCOPE, "human");

function initialLayout(): Layout {
	const attention: Record<string, number> = {};
	for (const s of STORIES) attention[s.id] = 1;
	return { structure: { columns: STORIES.map((s) => ({ panes: [s.id] })) }, attention };
}

const PANE_REFS: readonly PaneRef[] = STORIES.map((s) => ({ id: s.id, label: s.title }));
const PANE_HTML = new Map(STORIES.map((s) => [s.id, storyPaneHtml(s)]));

const ARROW_TO_DIR: Record<string, DominanceDirection> = {
	ArrowLeft: "left",
	ArrowRight: "right",
	ArrowUp: "up",
	ArrowDown: "down",
};

function isEditableTarget(t: EventTarget | null): boolean {
	if (!(t instanceof HTMLElement)) return false;
	return (
		t.isContentEditable ||
		t.tagName === "INPUT" ||
		t.tagName === "TEXTAREA" ||
		t.tagName === "SELECT"
	);
}

function GalleryPanes() {
	const resolved = useEngineResolved(engine, SCOPE);

	const notation = () => {
		resolved();
		return layoutNotation(engine.current(SCOPE));
	};

	const gesture = (fn: (l: Layout) => Layout) => {
		seizeDrive();
		engine.update(SCOPE, fn);
		engine.settle(SCOPE, "human");
	};

	onSettled(() => {
		const onKeydown = (e: KeyboardEvent) => {
			if (e.ctrlKey || e.metaKey || e.altKey || e.shiftKey) return;
			if (isEditableTarget(e.target)) return;
			const dir = ARROW_TO_DIR[e.key];
			if (dir) {
				e.preventDefault();
				gesture((l) => moveDominance(l, dir));
			} else if (e.key === "e") {
				e.preventDefault();
				gesture((l) => equalize(l));
			}
		};
		window.addEventListener("keydown", onKeydown);
		return () => window.removeEventListener("keydown", onKeydown);
	});

	return (
		<>
			<header class="g-header">
				<h1>Component Gallery</h1>
				<p class="g-note">
					Ctrl+Shift+G で戻る / Ctrl+Shift+E で Editor Mode / click = 引き上げ・←→↑↓ =
					主役移動・e = 等分（layout = creo-ui-layout の場）
				</p>
				<p class="g-note g-notation">{notation()}</p>
			</header>
			<div class="gp-stage">
				<PaneStage
					resolved={resolved()}
					panes={PANE_REFS}
					onFloatMove={(id, pos) => {
						seizeDrive();
						engine.moveFloat(SCOPE, id, pos);
					}}
					renderPane={(pane) => (
						// biome-ignore lint/security/noDangerouslySetInnerHtml: story は compile-time 定数（gallery.ts）のみ
						<div
							class="gp-pane"
							innerHTML={PANE_HTML.get(pane.id) ?? ""}
							onClick={() => gesture((l) => setShare(l, pane.id, RAISE_SHARE))}
						/>
					)}
				/>
			</div>
		</>
	);
}

const APPLY_POLICY: ApplyPolicy = "read";

function chooseDriver(): TransitionDriver {
	const reduced =
		typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;
	return reduced ? jumpDriver : createTimeDriver();
}

let activeDrive: DriverRun | null = null;
function seizeDrive(): void {
	activeDrive?.cancel();
	activeDrive = null;
}

function sharesFrom(resolvedMap: ResolvedMap): Record<string, number> {
	const out: Record<string, number> = {};
	for (const [id, pane] of Object.entries(resolvedMap)) {
		out[id] = pane.attention;
	}
	return out;
}

const layoutMcp = {
	get(): unknown {
		return layoutSnapshot(SCOPE, engine.current(SCOPE), sharesFrom(engine.resolved(SCOPE)));
	},
	set(spec: LayoutSpec): unknown {
		try {
			const next = applyLayoutSpec(engine.current(SCOPE), (spec ?? {}) as LayoutSpec);
			seizeDrive();
			const result = proposeLayout(engine, SCOPE, next, {
				policy: APPLY_POLICY,
				driver: chooseDriver(),
			});
			if (!result.accepted) {
				return { error: "apply policy = off — 提案は受けられない" };
			}
			activeDrive = result.drive ?? null;
			return layoutSnapshot(SCOPE, next, sharesFrom(resolve(next)));
		} catch (e) {
			return { error: e instanceof Error ? e.message : String(e) };
		}
	},
	history(opts?: { limit?: number } | null): unknown {
		const entries = takeRecent(engine.history(SCOPE), opts?.limit ?? 10);
		return {
			entries: entries.map((e) => ({
				author: e.author,
				at: e.at,
				notation: layoutNotation(e.layout),
			})),
		};
	},
};
registerLayoutScope(SCOPE, layoutMcp);

const sceneSlots = new Map<number, Layout>();
const padPressAt = new Map<number, number>();
const PAD_HOLD_MS = 400;
/** 保持中の touch センサー（knob 8 本 + fader は独立なので bool では足りない）。settle は最後の 1 本を手放した時だけ刻む */
const fleetTouches = new Set<string>();
let fleetSettleTimer: number | null = null;

function scheduleFleetSettle(): void {
	if (fleetSettleTimer != null) clearTimeout(fleetSettleTimer);
	fleetSettleTimer = window.setTimeout(() => {
		fleetSettleTimer = null;
		if (fleetTouches.size === 0) engine.settle(SCOPE, "human");
	}, 500);
}

function applyFleetOp(op: FleetOp): void {
	switch (op.op) {
		case "share": {
			const id = memberIds(engine.current(SCOPE).structure)[op.paneIndex];
			if (!id) return;
			seizeDrive();
			engine.update(SCOPE, (l) => setShare(l, id, op.share));
			scheduleFleetSettle();
			return;
		}
		case "touch": {
			if (op.pressed) {
				fleetTouches.add(op.source);
				seizeDrive();
				return;
			}
			fleetTouches.delete(op.source);
			// engine.settle は notify しない（log 追記のみ）ので、release 後の motor feedback は手動で押し出す
			scheduleFleetFeedback();
			if (fleetTouches.size > 0) return;
			const handle = engine.transition(SCOPE);
			if (handle) {
				activeDrive = settleRelease(handle, chooseDriver());
			} else {
				engine.settle(SCOPE, "human");
			}
			return;
		}
		case "scrub": {
			const handle = engine.transition(SCOPE);
			if (!handle) return;
			seizeDrive();
			handle.scrub(op.t);
			return;
		}
		case "pad": {
			if (op.pressed) {
				padPressAt.set(op.slot, performance.now());
				return;
			}
			const pressedAt = padPressAt.get(op.slot);
			padPressAt.delete(op.slot);
			const held = pressedAt != null && performance.now() - pressedAt >= PAD_HOLD_MS;
			if (held) {
				sceneSlots.set(op.slot, cloneLayout(engine.current(SCOPE)));
				// capture は engine を通らない（notify なし）ので pad LED の点灯を手動で押し出す
				scheduleFleetFeedback();
			} else {
				const layout = sceneSlots.get(op.slot);
				if (layout) {
					engine.applyScene(SCOPE, {
						id: `pad-${op.slot}`,
						name: `Pad ${op.slot + 1}`,
						layout,
					});
				}
			}
			return;
		}
	}
}

(window as unknown as { vpFleet?: unknown }).vpFleet = {
	dispatch(payload: unknown): void {
		const p = (payload ?? {}) as FleetPayload;
		if (p.kind === "script_action" && p.action) {
			const op = mapScriptAction(p.action);
			if (op) applyFleetOp(op);
			return;
		}
		if (!p.port_name || !p.event) return;
		const op = mapControl(p.port_name, p.event);
		if (op) applyFleetOp(op);
	},
};

const FEEDBACK_THROTTLE_MS = 50;
let feedbackTimer: number | null = null;
let lastFeedbackJson = "";
let navigationPads: NavigationFeedback = (window as unknown as {__vpMidiPads?:NavigationFeedback}).__vpMidiPads ?? {enabled:false,pads:[]};
window.addEventListener('vp:midi-pads', e => {
  navigationPads = (e as CustomEvent<NavigationFeedback>).detail;
  lastFeedbackJson = ''; // target changes must repaint even when the values match
  scheduleFleetFeedback();
});

let editorFeedback: EditorFeedback | null = (window as unknown as {__vpMidiEditor?:EditorFeedback}).__vpMidiEditor ?? null;
window.addEventListener('vp:midi-editor', e => {
  editorFeedback = (e as CustomEvent<EditorFeedback>).detail;
  scheduleFleetFeedback();
});

function sendFleetFeedback(): void {
	const gallery = computeFeedback({
		transitionT: engine.transition(SCOPE)?.t ?? null,
		filledSlots: new Set(sceneSlots.keys()),
		touched: fleetTouches,
	});
	const editor = document.documentElement.dataset.midiTarget === 'false' ? null : editorFeedback;
	const fb = navigationFeedback(gallery, navigationPads, editor);
	if (!fb) return;
	const json = JSON.stringify(fb);
	if (json === lastFeedbackJson) return;
	lastFeedbackJson = json;
	const ipc = (globalThis as unknown as { ipc?: { postMessage(m: string): void } }).ipc;
	ipc?.postMessage(JSON.stringify({ t: "fleet:feedback", feedback: fb }));
}

function scheduleFleetFeedback(): void {
	if (feedbackTimer != null) return;
	feedbackTimer = window.setTimeout(() => {
		feedbackTimer = null;
		sendFleetFeedback();
	}, FEEDBACK_THROTTLE_MS);
}

engine.subscribe((scope) => {
	if (scope === SCOPE) scheduleFleetFeedback();
});

let disposeGallery: (() => void) | null = null;

export function syncGalleryDom(): void {
	const active = isGalleryHash(location.hash);
	const existing = document.getElementById("gallery-root");
	const appShell = document.getElementById("app-shell");
	if (active && !existing) {
		const style = document.createElement("style");
		style.id = "gallery-style";
		style.textContent = GALLERY_CSS;
		document.head.appendChild(style);
		const root = document.createElement("div");
		root.id = "gallery-root";
		document.body.appendChild(root);
		disposeGallery = render(() => <GalleryPanes />, root);
		if (appShell) appShell.style.display = "none";
	} else if (!active && existing) {
		disposeGallery?.();
		disposeGallery = null;
		existing.remove();
		document.getElementById("gallery-style")?.remove();
		if (appShell) appShell.style.display = "";
	}
}

export function installGallery(): void {
	window.addEventListener("hashchange", syncGalleryDom);
	// capture phase: xterm 等の下位 listener に stopPropagation されても拾えるようにする
	window.addEventListener(
		"keydown",
		(e) => {
			if (e.ctrlKey && e.shiftKey && !e.metaKey && !e.altKey && e.code === "KeyG") {
				e.preventDefault();
				location.hash = toggleGalleryHash(location.hash);
			}
		},
		true,
	);
	syncGalleryDom();
}
