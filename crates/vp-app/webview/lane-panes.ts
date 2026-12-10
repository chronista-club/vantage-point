import { readPaneStowState, type PaneStowState } from "./pane-stow-state";
import { repoOfAddress, subNameOfAddress } from "./lane-address";
import { diveDirection, replayMotion } from "./spatial-motion";
import {
	type Layout,
	resolve,
	setShare,
} from "@chronista-club/creo-ui-layout";
import { boardKey } from "./board-handler";
import { layoutEngine } from "./layout-host";
import { installPaneResizers } from "./pane-resize";
import { focusedOf } from "./console";
import {
	DEFAULT_NEW_PANE_PREFS,
	isHiddenSlot,
	isQuickSlot,
	sortByEngineOrder,
	type NewPanePrefs,
} from "./new-pane-prefs";
import { sessionChipPrefix } from "./LaneHeader";

export type PaneRef = {
	id: string;
	label: string;
	/** session pane なら session key。term pane も session を持つので kind の代用にしないこと（種類は `kind` を見る）。 */
	session?: number;
	kind: "term" | "chat" | "board" | "code";
	agent?: string;
};

export type PaneSession = {
	key: number;
	agent: string;
	root?: boolean;
	mode?: "tui" | "gui";
};

/** term pane の host DOM id。身元は session（role で決めない）— World A は生成時の host を握り続けるので、root 付け替えで DOM 位置と focus が旧 host に残留する。 */
export function termHostId(session: number): string {
	return `term-session-${session}`;
}

export const TERM_HOST_CLASS = "term-session-host";

export function hostIdForMode(
	session: number,
	mode: "tui" | "gui" | undefined,
): string {
	return mode === "gui" ? chatHostId(session) : termHostId(session);
}

export const BOARD_PANE_REF: PaneRef = {
	id: "lane-board",
	label: "Board",
	kind: "board",
};

export const CODE_PANE_REF: PaneRef = {
	id: "lane-code",
	label: "Code",
	kind: "code",
};

export function chatHostId(session: number): string {
	return `chat-session-${session}`;
}

export function sessionOfHostId(id: string): number | null {
	const m = id.match(/^chat-session-(\d+)$/);
	return m ? Number(m[1]) : null;
}

/** lane address → board のキー。合成は `boardKey` 1 本（二重に持つと board の中身と view 状態が無音で別の箱になる）。repo 次元を落とさない — 全 repo の root lane は同名。 */
export function boardKeyOf(address: string): string {
	return boardKey(repoOfAddress(address), subNameOfAddress(address));
}

export function lanePaneRefs(
	sessions: readonly PaneSession[],
	boardInTiling = false,
	codeInTiling = false,
): PaneRef[] {
	const sessionPanes = sessions.map((v): PaneRef => {
		const label = `${sessionChipPrefix(v.agent)}#${v.key}`;
		const kind = v.mode === "gui" ? "chat" : "term";
		return { id: hostIdForMode(v.key, v.mode), label, session: v.key, kind, agent: v.agent };
	});
	return [
		...sessionPanes,
		...(codeInTiling ? [CODE_PANE_REF] : []),
		...(boardInTiling ? [BOARD_PANE_REF] : []),
	];
}

export function enterShare(layout: Layout): number {
	const vis = Object.values(layout.attention).filter((v) => v > 0);
	if (vis.length === 0) return 1;
	return vis.reduce((a, b) => a + b, 0) / vis.length;
}

export function syncPaneColumns(layout: Layout, ids: readonly string[]): Layout {
	const want = new Set(ids);
	const columns = layout.structure.columns
		.map((c) => ({ panes: c.panes.filter((v) => want.has(v)) }))
		.filter((c) => c.panes.length > 0);
	const present = new Set(columns.flatMap((c) => c.panes));
	const enter = enterShare(layout);
	const attention: Record<string, number> = {};
	for (const id of ids) {
		if (!present.has(id)) columns.push({ panes: [id] });
		attention[id] = layout.attention[id] ?? enter;
	}
	return { structure: { columns }, attention };
}

export function renamePane(layout: Layout, fromId: string, toId: string): Layout {
	if (fromId === toId) return layout;
	if (!layout.structure.columns.some((c) => c.panes.includes(fromId))) return layout;
	const columns = layout.structure.columns.map((c) => ({
		panes: c.panes.map((v) => (v === fromId ? toId : v)),
	}));
	const attention = { ...layout.attention };
	if (fromId in attention) {
		attention[toId] = attention[fromId] as number;
		delete attention[fromId];
	}
	return { structure: { columns }, attention };
}

export function stowPane(layout: Layout, id: string): Layout {
	if (!layout.structure.columns.some((c) => c.panes.includes(id))) return layout;
	if ((layout.attention[id] ?? 0) <= 0) return layout;
	return { ...layout, attention: { ...layout.attention, [id]: 0 } };
}

export function unstowPane(layout: Layout, id: string, share: number | undefined): Layout {
	if (!layout.structure.columns.some((c) => c.panes.includes(id))) return layout;
	const next = share !== undefined && share > 0 ? share : enterShare(layout);
	// attention は生の重み — しまう前の値をそのまま戻せば元の比率に帰る（setShare は比率を再計算するので使わない）
	return { ...layout, attention: { ...layout.attention, [id]: next } };
}

export function stowedIds(layout: Layout): string[] {
	return layout.structure.columns
		.flatMap((c) => c.panes)
		.filter((id) => (layout.attention[id] ?? 0) <= 0);
}

const MOTION_CLEAR_MS = 260;

export const CLASS_FOCUSED = "pane-focused";

export function laneScope(lane: string): string {
	return `lane:${lane}`;
}

export function initialLaneLayout(): Layout {
	return { structure: { columns: [] }, attention: {} };
}

const RESTORE_SHARE = 0.5;

export type NewPaneChoice = {
	engine: string;
	engineLabel: string;
	mode: "tui" | "gui";
	/** ⌘D（非 Mac は Ctrl+Shift+D）の起動先か。行の右端にショートカットを出す。 */
	quick: boolean;
};

/** `prefs` 省略 = 設定が届いていない（既定 = 全枠を出し、shell · Console が ⌘D）。 */
export function newPaneChoices(
	agents: readonly { name: string; label?: string; chat_capable?: boolean }[],
	prefs: NewPanePrefs = DEFAULT_NEW_PANE_PREFS,
): NewPaneChoice[] {
	const out: NewPaneChoice[] = [];
	const push = (engine: string, engineLabel: string, mode: "tui" | "gui") => {
		const slot = { engine, mode };
		if (isHiddenSlot(prefs, slot)) return;
		out.push({ engine, engineLabel, mode, quick: isQuickSlot(prefs, slot) });
	};
	for (const s of sortByEngineOrder(agents, (a) => a.name, prefs.order)) {
		if (!s.name) continue;
		const engineLabel = s.label && s.label.length > 0 ? s.label : s.name;
		push(s.name, engineLabel, "tui");
		if (s.chat_capable) push(s.name, engineLabel, "gui");
	}
	return out;
}

export interface LanePanesController {
	setActiveLane(lane: string): void;
	focusPane(paneId: string, reveal?: boolean): void;
	stowPane(paneId: string): void;
	unstowPane(paneId: string): void;
}

export interface LanePanesDeps {
	hostOf: (id: string) => HTMLElement | null;
	container: HTMLElement;
	mountChat: (host: HTMLElement, lane: string, session: number) => () => void;
	mountTermPlate: (host: HTMLElement, lane: string, session: number) => () => void;
}

export function installLanePanes(deps: LanePanesDeps): LanePanesController {
	let activeLane: string | null = null;
	let sidebarSelection: { lane: string; session: number } | null = null;
	const revealSidebarSelection = () => {
		const selected = sidebarSelection;
		if (!selected || selected.lane !== activeLane) return;
		const session = sessionsByLane.get(selected.lane)?.find(s => s.key === selected.session);
		if (!session) return;
		sidebarSelection = null;
		queueMicrotask(() => {
			if (activeLane === selected.lane) controller.focusPane(hostIdForMode(session.key, session.mode));
		});
	};
	document.addEventListener("vp:session-select", e => {
		const selected = (e as CustomEvent<{lane: string; session: number}>).detail;
		if (!selected?.lane || !Number.isInteger(selected.session) || selected.session < 1) return;
		sidebarSelection = selected;
		revealSidebarSelection();
	});

	const resizers = installPaneResizers(deps.container, next => {
		if (activeLane) layoutEngine.update(laneScope(activeLane), () => next);
	}, () => {
		if (activeLane) {
			layoutEngine.settle(laneScope(activeLane), "human");
			persistStow();
		}
	});
	const focusById = new Map<string, string>();
	const stowedShare = new Map<string, Map<string, number>>();
	const pendingRestore = new Map<string, PaneStowState>();
	let restoreReady = false;
	let restoring = false;
	const lastSaved = new Map<string, string>();
	const persistStow = (): void => {
		if (!restoreReady || restoring || !activeLane || pendingRestore.has(activeLane)) return;
		const layout = layoutEngine.current(laneScope(activeLane));
		const ids = new Set(stowedIds(layout));
		const shares = Object.fromEntries(
			[...(stowedShare.get(activeLane) ?? [])].filter(([id]) => ids.has(id)),
		);
		stowedShare.set(activeLane, new Map(Object.entries(shares)));
		const state: PaneStowState = { version: 1, layout, shares };
		const serialized = JSON.stringify(state);
		if (lastSaved.get(activeLane) === serialized) return;
		const ipc = (globalThis as unknown as { ipc?: { postMessage(m: string): void } }).ipc;
		if (!ipc) return;
		ipc.postMessage(JSON.stringify({ t: "pane:stow", lane: activeLane, state }));
		lastSaved.set(activeLane, serialized);
	};
	const lastStowedPush = new Map<string, string>();
	const sessionsByLane = new Map<string, PaneSession[]>();
	const boardViewByLane = new Map<
		string,
		{ open: boolean; form: "float" | "docked" }
	>();
	const codeViewByLane = new Map<string, { open: boolean }>();
	const dynDisposers = new Map<string, () => void>();
	let pendingFocus: string | null = null;

	const paneExists = (scope: string, id: string): boolean =>
		layoutEngine.current(scope).structure.columns.some((c) => c.panes.includes(id));

	const refsOf = (lane: string): PaneRef[] => {
		const key = boardKeyOf(lane);
		const v = boardViewByLane.get(key);
		const c = codeViewByLane.get(key);
		return lanePaneRefs(
			sessionsByLane.get(lane) ?? [],
			!!v && v.open && v.form === "docked",
			!!c && c.open,
		);
	};

	const boardFloating = (): boolean => {
		if (!activeLane) return false;
		const v = boardViewByLane.get(boardKeyOf(activeLane));
		return !!v && v.open && v.form === "float";
	};

	const ensure = (lane: string): string => {
		const scope = laneScope(lane);
		if (layoutEngine.current(scope).structure.columns.length === 0) {
			layoutEngine.update(scope, () => initialLaneLayout());
		}
		return scope;
	};

	const syncRoster = (lane: string): void => {
		const scope = ensure(lane);
		// roster 未着の空配列で保存済みの列を消さない。
		const saved = pendingRestore.get(lane);
		if (saved && sessionsByLane.has(lane)) {
			pendingRestore.delete(lane);
			layoutEngine.update(scope, () => saved.layout);
		}
		layoutEngine.update(scope, (l) =>
			syncPaneColumns(
				l,
				refsOf(lane).map((v) => v.id),
			),
		);
		layoutEngine.settle(scope, "scene");
	};

	const syncDynHosts = (lane: string, refs: PaneRef[]): void => {
		const want = new Map(
			refs
				.filter((v) => v.session !== undefined && v.kind !== "board")
				.map((v) => [v.id, v]),
		);
		for (const [id, dispose] of [...dynDisposers]) {
			if (want.has(id)) continue;
			dispose();
			dynDisposers.delete(id);
			// chat host は SolidJS 製なので除去する。term host は World A（xterm）の持ち物なので残す。
			const host = deps.hostOf(id);
			if (host?.classList.contains("chat-session-host")) host.remove();
		}
		for (const [id, ref] of want) {
			if (dynDisposers.has(id)) continue;
			const session = ref.session as number;
			if (ref.kind === "chat") {
				const host = document.createElement("div");
				host.id = id;
				host.className = "chat-session-host";
				host.style.display = "none";
				deps.container.appendChild(host);
				dynDisposers.set(id, deps.mountChat(host, lane, session));
			} else {
				const host = deps.hostOf(id);
				if (!host) continue;
				dynDisposers.set(id, deps.mountTermPlate(host, lane, session));
			}
		}
	};

	const visibleOf = (scope: string, refs: PaneRef[]): string[] => {
		const resolved = layoutEngine.resolved(scope);
		return refs
			.filter((v) => {
				const r = resolved[v.id];
				return !!r && r.rect.w > 0 && r.rect.h > 0;
			})
			.map((v) => v.id);
	};

	const render = (): void => {
		if (!activeLane) return;
		const lane = activeLane;
		const refs = refsOf(lane);
		syncDynHosts(lane, refs);
		const scope = laneScope(lane);
		const resolved = layoutEngine.resolved(scope);
		const visible = visibleOf(scope, refs);
		resizers.sync(scope, layoutEngine.current(scope));
		const stored = focusById.get(lane);
		const focused = stored && visible.includes(stored) ? stored : (visible[0] ?? null);

		for (const p of refs) {
			const el = deps.hostOf(p.id);
			if (!el) continue;
			const r = resolved[p.id];
			const isVisible = visible.includes(p.id);
			el.style.display = isVisible ? "" : "none";
			if (isVisible && r) {
				el.style.left = `${r.rect.x * 100}%`;
				el.style.top = `${r.rect.y * 100}%`;
				el.style.width = `${r.rect.w * 100}%`;
				el.style.height = `${r.rect.h * 100}%`;
			}
			el.classList.toggle(CLASS_FOCUSED, isVisible && p.id === focused);
		}
		// roster 外の host は明示的に隠す（DOM からは消さない）。残すと WebKit の async-scroll hit-test が奥の見えない
		// viewport に wheel を奪い、手前の pane が「wheel 不動 / PgDn は動く」になる。term host は DOM 上を全数走査する。
		const strays: HTMLElement[] = [];
		// board は float 投影中は隠さない（display / rect は board-view.ts が所有 — 二重書き手になる）。
		const board = deps.hostOf(BOARD_PANE_REF.id);
		if (
			board &&
			!refs.some((p) => p.id === BOARD_PANE_REF.id) &&
			!boardFloating()
		)
			strays.push(board);
		const code = deps.hostOf(CODE_PANE_REF.id);
		if (code && !refs.some((p) => p.id === CODE_PANE_REF.id)) strays.push(code);
		for (const el of deps.container.querySelectorAll<HTMLElement>(
			`.${TERM_HOST_CLASS}`,
		)) {
			if (!refs.some((p) => p.id === el.id)) strays.push(el);
		}
		for (const el of strays) {
			el.style.display = "none";
			el.classList.toggle(CLASS_FOCUSED, false);
		}
		const ids = new Set(stowedIds(layoutEngine.current(scope)));
		const panes = refs
			.filter((p) => ids.has(p.id))
			.map((p) => ({ id: p.id, kind: p.kind, label: p.label, session: p.session, agent: p.agent }));
		const fp = JSON.stringify(panes);
		if (lastStowedPush.get(lane) !== fp) {
			lastStowedPush.set(lane, fp);
			document.dispatchEvent(new CustomEvent("vp:stowed-panes", { detail: { lane, panes } }));
		}
	};

	layoutEngine.subscribe((scope) => {
		if (activeLane && scope === laneScope(activeLane)) render();
	});

	document.addEventListener("vp:pane-stow-restore", (e) => {
		const payload = (e as CustomEvent<Record<string, unknown>>).detail;
		if (!payload || typeof payload !== "object") return;
		restoring = true;
		for (const [lane, value] of Object.entries(payload)) {
			const saved = readPaneStowState(value);
			if (!saved) continue;
			pendingRestore.set(lane, saved);
			const key = boardKeyOf(lane);
			if (saved.shares[BOARD_PANE_REF.id]) boardViewByLane.set(key, { open: true, form: "docked" });
			if (saved.shares[CODE_PANE_REF.id]) codeViewByLane.set(key, { open: true });
			stowedShare.set(lane, new Map(Object.entries(saved.shares)));
			document.dispatchEvent(new CustomEvent("vp:restore-stowed-views", {
				detail: { lane: boardKeyOf(lane), ids: Object.keys(saved.shares) },
			}));
			if (lane === activeLane) {
				syncRoster(lane);
				render();
			}
		}
		restoring = false;
		restoreReady = true;
	});

	document.addEventListener("vp:conversation-sessions", (e) => {
		const d = (
			e as CustomEvent<{ lane: string; sessions?: PaneSession[] }>
		).detail;
		if (!d?.lane) return;
		sessionsByLane.set(d.lane, d.sessions ?? []);
		revealSidebarSelection();
		if (d.lane !== activeLane) return;
		syncRoster(d.lane);
		if (pendingFocus !== null) {
			let target = pendingFocus;
			const refs = refsOf(d.lane);
			if (!refs.some((v) => v.id === target)) {
				const focused = focusedOf(d.lane);
				const mode = sessionsByLane
					.get(d.lane)
					?.find((v) => v.key === focused)?.mode;
				target = hostIdForMode(focused, mode);
			}
			if (refs.some((v) => v.id === target)) {
				pendingFocus = null;
				focusById.set(d.lane, target);
			}
		}
		render();
		persistStow();
	});

	document.addEventListener("vp:session-mode", (e) => {
		const d = (
			e as CustomEvent<{ lane: string; session: number; mode: "tui" | "gui" }>
		).detail;
		if (!d?.lane || !d.session) return;
		const list = sessionsByLane.get(d.lane);
		const entry = list?.find((v) => v.key === d.session);
		if (entry) entry.mode = d.mode;
		if (d.lane !== activeLane) return;
		const prevId = hostIdForMode(d.session, d.mode === "gui" ? "tui" : "gui");
		const nextId = hostIdForMode(d.session, d.mode);
		// roster 同期より先に列の中で id を差し替える。逆順だと syncPaneColumns が退場 + 入場と解釈し、pane が右端の細い列に飛ぶ。
		const shares = stowedShare.get(d.lane);
		const share = shares?.get(prevId);
		if (shares && share !== undefined) {
			shares.delete(prevId);
			shares.set(nextId, share);
		}
		layoutEngine.update(ensure(d.lane), (cur) => renamePane(cur, prevId, nextId));
		if (focusById.get(d.lane) === prevId) focusById.set(d.lane, nextId);
		syncRoster(d.lane);
		render();
		persistStow();
	});

	document.addEventListener("vp:board-view", (e) => {
		const d = (
			e as CustomEvent<{ lane: string; open: boolean; form: "float" | "docked" }>
		).detail;
		if (!d?.lane) return;
		boardViewByLane.set(d.lane, { open: d.open, form: d.form });
		if (!activeLane || boardKeyOf(activeLane) !== d.lane) return;
		syncRoster(activeLane);
		render();
		persistStow();
	});

	document.addEventListener("vp:code-view", (e) => {
		const d = (e as CustomEvent<{ lane: string; open: boolean }>).detail;
		if (!d?.lane) return;
		codeViewByLane.set(d.lane, { open: d.open });
		if (!activeLane || boardKeyOf(activeLane) !== d.lane) return;
		syncRoster(activeLane);
		render();
		persistStow();
	});

	document.addEventListener("vp:board-presence", (e) => {
		const d = (
			e as CustomEvent<{ lane: string; present: boolean; fresh?: boolean }>
		).detail;
		if (!d?.lane || !d.fresh) return;
		if (!activeLane || boardKeyOf(activeLane) !== d.lane) return;
		if (!refsOf(activeLane).some((p) => p.id === BOARD_PANE_REF.id)) return;
		if (stowedIds(layoutEngine.current(laneScope(activeLane))).includes(BOARD_PANE_REF.id)) {
			document.dispatchEvent(
				new CustomEvent("vp:pane-activity", {
					detail: { lane: activeLane, id: BOARD_PANE_REF.id },
				}),
			);
			return;
		}
		controller.focusPane(BOARD_PANE_REF.id);
	});

	document.addEventListener("vp:pane-stow", (e) => {
		const d = (e as CustomEvent<{ lane?: string; id: string }>).detail;
		if (!d?.id || (d.lane && d.lane !== activeLane)) return;
		controller.stowPane(d.id);
	});
	document.addEventListener("vp:stowed-panes-demand", (e) => {
		const d = (e as CustomEvent<{ lane: string }>).detail;
		if (!d?.lane || d.lane !== activeLane) return;
		lastStowedPush.delete(d.lane);
		render();
	});
	document.addEventListener("vp:pane-unstow", (e) => {
		const d = (e as CustomEvent<{ lane?: string; id: string }>).detail;
		if (!d?.id || (d.lane && d.lane !== activeLane)) return;
		controller.unstowPane(d.id);
	});

	const controller: LanePanesController = {
		setActiveLane(lane) {
			if (activeLane === lane) return;
			// 除去してよいのは chat host だけ。term host は World A（xterm）の持ち物なので残す（消すと lane 往復で pane ごと失われる）。
			for (const [id, dispose] of dynDisposers) {
				dispose();
				const host = deps.hostOf(id);
				if (host?.classList.contains("chat-session-host")) host.remove();
			}
			dynDisposers.clear();
			pendingFocus = null;
			const dive = diveDirection(activeLane, lane, (a) => subNameOfAddress(a) !== null);
			if (dive) replayMotion(deps.container, "dive", dive, MOTION_CLEAR_MS);
			activeLane = lane;
			revealSidebarSelection();
			lastStowedPush.delete(lane);
			syncRoster(lane);
			render();
		},
		stowPane(paneId) {
			if (!activeLane) return;
			const scope = ensure(activeLane);
			const cur = layoutEngine.current(scope);
			if (!paneExists(scope, paneId) || (cur.attention[paneId] ?? 0) <= 0) return;
			const mem = stowedShare.get(activeLane) ?? new Map<string, number>();
			mem.set(paneId, cur.attention[paneId] as number);
			stowedShare.set(activeLane, mem);
			layoutEngine.update(scope, (l) => stowPane(l, paneId));
			layoutEngine.settle(scope, "human");
			render();
			persistStow();
		},
		unstowPane(paneId) {
			if (!activeLane) return;
			const scope = ensure(activeLane);
			if (!paneExists(scope, paneId)) return;
			const mem = stowedShare.get(activeLane);
			const share = mem?.get(paneId);
			mem?.delete(paneId);
			layoutEngine.update(scope, (l) => unstowPane(l, paneId, share));
			layoutEngine.settle(scope, "human");
			focusById.set(activeLane, paneId);
			render();
			const host = deps.hostOf(paneId);
			if (host) replayMotion(host, "unstowing", "true", MOTION_CLEAR_MS);
			persistStow();
		},
		focusPane(paneId, reveal = true) {
			if (!activeLane) return;
			const scope = ensure(activeLane);
			if (!paneExists(scope, paneId)) {
				pendingFocus = paneId;
				return;
			}
			if (!reveal && (stowedShare.get(activeLane)?.has(paneId) ||
				(layoutEngine.current(scope).attention[paneId] ?? 0) <= 0)) return;
			if (stowedShare.get(activeLane)?.has(paneId)) {
				controller.unstowPane(paneId);
				return;
			}
			if ((layoutEngine.current(scope).attention[paneId] ?? 0) <= 0) {
				layoutEngine.update(scope, (l) => setShare(l, paneId, RESTORE_SHARE));
				layoutEngine.settle(scope, "human");
			}
			focusById.set(activeLane, paneId);
			render();
		},
	};
	return controller;
}
