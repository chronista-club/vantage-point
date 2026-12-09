import { renderMidiUse } from "./midi-use";

console.info("[vp-bundle] booting (VP-140 diagnostic)");
(
	window as unknown as { vpBundleStatus?: Record<string, boolean> }
).vpBundleStatus = {
	booted: true,
	importsResolved: false,
	vpFrameSet: false,
};
// ⚠️ window.ipc は console 呼び出しのたびに引く — module-eval の時点では wry の window.ipc が未注入のことがあり、
// install 時に capture すると永久に無効になる。
(() => {
	const levels = ["log", "info", "warn", "error", "debug"] as const;
	for (const level of levels) {
		const orig = console[level].bind(console);
		console[level] = (...args: unknown[]) => {
			orig(...args);
			const ipc = (
				window as unknown as { ipc?: { postMessage(m: string): void } }
			).ipc;
			if (!ipc) return;
			try {
				const text = args
					.map((a) => {
						if (typeof a === "string") return a;
						try {
							return JSON.stringify(a);
						} catch {
							return "[unserializable]";
						}
					})
					.join(" ");
				ipc.postMessage(JSON.stringify({ t: "console", level, text }));
			} catch {
			}
		};
	}
})();

window.addEventListener("error", (e) => {
	console.error(
		"[vp-bundle] window.error",
		e.message,
		e.filename,
		e.lineno,
		e.error,
	);
});
window.addEventListener("unhandledrejection", (e) => {
	console.error("[vp-bundle] unhandledrejection", e.reason);
});

import { subNameOfAddress } from "./lane-address";
import { render } from "@solidjs/web";
import { VpEditor } from "./editor/VpEditor";
import {
	applyAppScene,
	closeAppPaneVisit,
	installAppPanes,
	saveAppStateFor,
	settleLaneArrival,
	visitAppPane,
} from "./app-panes";
import { emitDevicesClose } from "./devices-bridge";
import { layoutEngine } from "./layout-host";
import { installGallery } from "./gallery-panes";
import { attachKeybindings } from "./keybindings";
import { installBoardView } from "./board-view";
import { installCodeView, toggleCodeOpen } from "./code-view";
import { CODE_PANE_CSS, type FilePayload, mountCodePane } from "./CodePane";
import type { Entry as CodeEntry } from "./CodePane";
import { mountEdgeRail, EDGE_RAIL_CSS } from "./EdgeRail";
import { installRightSidebar } from "./right-sidebar";
import { EDGE_RESIDENT_REGISTRY, relocatedResidentHostIds } from "./edge-residents";
import { PR_SECTION_CSS } from "./right-sidebar-prs";
import { applyShellLayout, installShellLayout } from "./shell-layout";
import { renderBoard, clearBoard, appendBoard } from "./board-render";
import { installConsole, focusedOf, sessionModeOf } from "./console";
import type {
	SessionMode,
	ConversationEvent,
	ConversationSessionListPayload,
	AgentsPayload,
} from "./console";
import {
	boardKeyOf,
	BOARD_PANE_REF,
	chatHostId,
	hostIdForMode,
	installLanePanes,
	TERM_HOST_CLASS,
} from "./lane-panes";
import { installChatView, CHATVIEW_CSS, handoffKey } from "./chatview";
import {
	mountLaneHeader,
	LANE_HEADER_CSS,
	type LaneHeaderApi,
} from "./LaneHeader";
import { renderDevices as renderDeviceList } from "./devices";
import {
	handleMessage as handleBoardMessage,
	setActiveBoard,
	clearActiveBoard,
	getCanvasState,
} from "./board-handler";
import { installInk } from "./ink";
import { deliverVoiceError, deliverVoiceText } from "./voice";
import { mountHistoryStrip, HISTORY_STRIP_CSS } from "./HistoryStrip";
import { mountResyncLoader, RESYNC_LOADER_CSS } from "./resync-loader";
import { installTerm } from "./term";
import { installDispatch, openDispatch } from "./dispatch";
import {
	type ActivePaneInfo,
	activePaneRouteOf,
	applyPaneSwitch,
	installBundleProbe,
} from "./active-pane";

console.info("[vp-bundle] imports resolved");
(window as unknown as { vpBundleStatus?: Record<string, boolean> })
	.vpBundleStatus!.importsResolved = true;

// ⚠️ 受け口は module body の最初に生やす。末尾だと bundle 評価中の押し込みが Rust の `window.vpDispatch &&` guard で
// 黙って捨てられ、保留箱に入らない。
openDispatch();

// ⚠️ data-app-pane は静的な住所 — 動的に書き換えると配置 lookup が undefined になり pane が見えなくなる。

installAppPanes(document);
attachKeybindings(window);

let activeLaneAddress: string | null = null;

let laneHeader: LaneHeaderApi | null = null;

function laneNameFromAddress(addr: string | null): string | null {
	return addr ? subNameOfAddress(addr) : null;
}
const applyActivePane = (info: ActivePaneInfo | null): void => {
	try {
		applyPaneSwitch(info);
	} catch (e) {
		console.warn("[app-panes] pane switch error", e);
	}
	const route = activePaneRouteOf(info);
	if (route.to === "empty" || !info) {
		applyAppScene("empty");
		// 何も選ばれていない = lane も無い。覚えたままだと、同じ address の lane が戻った時（devices:close の後など）に
		// 「lane は変わっていない」となり、配置を戻さず #pane-empty に残る。
		activeLaneAddress = null;
		laneHeader?.setLane(null);
		boardView?.setActiveLane(null);
		codeView.setActiveLane(null);
		codePane?.setLane(null);
		edgeRail?.setLane(null);
		rightSidebar?.setLane(null);
		return;
	}
	if (route.to === "lane") {
		const newLane = route.address;
		// ⚠️ restore は lane が本当に変わった時だけ — header refresh で同一 lane に再送されるので、無条件だと hotkey で選んだ配置が巻き戻る。
		const laneChanged = activeLaneAddress !== newLane;
		if (activeLaneAddress && laneChanged) {
			saveAppStateFor(activeLaneAddress);
		}
		activeLaneAddress = newLane;
		laneHeader?.setLane({
			addr: newLane,
			name: info.lane_name ?? null,
			cwd: info.cwd ?? null,
			branch: info.branch ?? null,
			chat: !!info.chat,
			sessionId: info.session_id ?? null,
			agent: info.agent ?? null,
		});
		settleLaneArrival(newLane, laneChanged);
		if (laneChanged) applyLaneView(newLane);
		// ⚠️ repo も渡す — 全 repo の root lane が同じ予約名を名乗るので、lane 名だけだと前の repo の board が出続ける。
		const laneName = laneNameFromAddress(newLane);
		setActiveBoard(newLane.split("/")[0] ?? null, laneName);
		// ⚠️ laneName でなく boardKeyOf を渡す — null は「lane 不在」扱いで取っ手ごと消え、repo を含めないと別 repo の roster に残る。
		boardView?.setActiveLane(boardKeyOf(newLane));
		codePane?.setLane(newLane);
		codeView.setActiveLane(newLane);
		edgeRail?.setLane(newLane);
		rightSidebar?.setLane(newLane);
		return;
	}
	if (route.to === "unknown") {
		console.warn("[app-panes] unknown kind for setActivePane:", route.kind);
		applyAppScene("empty");
		return;
	}
	visitAppPane(route.paneId);
};

// Rust は HTML load 完了を待たずに `push_active_view` を撃つことがあるので、DOM 未 ready の間の呼びは DOMContentLoaded まで buffer する。
let pendingPane: ActivePaneInfo | null = null;
let domReady = false;
const setActivePane = (info: ActivePaneInfo | null): void => {
	if (!domReady) {
		pendingPane = info;
		return;
	}
	applyActivePane(info);
};
(
	window as unknown as {
		setActivePane: (info: ActivePaneInfo | null) => void;
	}
).setActivePane = setActivePane;
window.addEventListener("DOMContentLoaded", () => {
	domReady = true;
	if (pendingPane !== null) {
		const flush = pendingPane;
		pendingPane = null;
		setActivePane(flush);
	}
});

(
	window as unknown as {
		vpBoard: { handleMessage: typeof handleBoardMessage };
	}
).vpBoard = {
	handleMessage: handleBoardMessage,
};

const historyStripStyle = document.createElement("style");
historyStripStyle.textContent = HISTORY_STRIP_CSS;
document.head.appendChild(historyStripStyle);

const resyncLoaderStyle = document.createElement("style");
resyncLoaderStyle.textContent = RESYNC_LOADER_CSS;
document.head.appendChild(resyncLoaderStyle);

const ppFontStyle = document.createElement("style");
ppFontStyle.textContent = `
/* board body の base font-size を 1 段上げる (= creoui token chain: base → l)。
   fallback で 1.125em (= 16→18px 相当)。 #board-content scope 内のみ override し
   sidebar 等の別 webview には波及しない。 marked-based revert (#477) で .creo-md
   wrapper 廃止に伴い selector を #board-content 直に向け直し (= 2528097 の復活)。 */
#board-content {
  font-size: var(--typography-size-l, 1.125em);
}
/* mermaid SVG wrapper の余白 — code block 置換後の見栄え */
#board-content .creo-md-mermaid { margin: 1em 0; }
#board-content .creo-md-mermaid svg { max-width: 100%; height: auto; }
#board-content .creo-md-mermaid-error {
  font-family: var(--vp-font-mono),var(--typography-family-mono);
  color: var(--color-text-secondary, #c66);
  background: var(--color-surface-bg-subtle, #1a1a22);
  padding: 8px; border-radius: 4px; white-space: pre-wrap;
}
`;
document.head.appendChild(ppFontStyle);

const applyDefaultScene = (): void => {
	const ok = applyAppScene("lane-focus");
	const paneCount = document.querySelectorAll("[data-app-pane]").length;
	console.info(
		`[app-panes] applied default scene = lane-focus (ok=${ok}); panes detected = ${paneCount}`,
	);
	mountHistoryStrip();
	mountResyncLoader();
};
if (document.readyState === "loading") {
	document.addEventListener("DOMContentLoaded", applyDefaultScene, {
		once: true,
	});
} else {
	applyDefaultScene();
}
(window as unknown as { vpAppLayout: unknown }).vpAppLayout = {
	engine: layoutEngine,
	applyScene: applyAppScene,
};
// vpFrameSet は main_area.rs の boot 診断 field 名（Rust 側の名前に合わせて据え置く）。
(window as unknown as { vpBundleStatus?: Record<string, boolean> })
	.vpBundleStatus!.vpFrameSet = true;
console.info("[vp-bundle] vpAppLayout attached to window — bundle init complete");

(
	window as unknown as {
		vpBoardRender: {
			renderBoard: typeof renderBoard;
			clearBoard: typeof clearBoard;
			appendBoard: typeof appendBoard;
		};
	}
).vpBoardRender = {
	renderBoard,
	clearBoard,
	appendBoard,
};

const vpConsole = installConsole();

const inkHandlers = installInk({
	getItemId: () => getCanvasState().cursor,
	getLaneAddress: () => activeLaneAddress,
	getFocusedSession: (laneAddr) => focusedOf(laneAddr),
	getSessionMode: (laneAddr, session) => sessionModeOf(laneAddr, session),
});

const chatStyle = document.createElement("style");
chatStyle.textContent = CHATVIEW_CSS;
document.head.appendChild(chatStyle);
const chatView = installChatView(vpConsole);

const headerStyle = document.createElement("style");
headerStyle.textContent = LANE_HEADER_CSS;
document.head.appendChild(headerStyle);
const railStyle = document.createElement("style");
railStyle.textContent = EDGE_RAIL_CSS;
document.head.appendChild(railStyle);
const edgeRail = (() => {
	const root = document.getElementById("edge-rail");
	return root ? mountEdgeRail(root, (id) => document.getElementById(id)) : null;
})();

const prStyle = document.createElement("style");
prStyle.textContent = PR_SECTION_CSS;
document.head.appendChild(prStyle);
const rightSidebar = (() => {
	const byId = (id: string) => document.getElementById(id);
	const log = byId("rsb-log");
	const laneBody = byId("rsb-lane-body");
	const prsBody = byId("rsb-prs-body");
	if (!log || !laneBody || !prsBody) return null;
	return installRightSidebar({
		log,
		tabs: Array.from(
			document.querySelectorAll<HTMLElement>("#right-sidebar .rsb-tab"),
		),
		sections: Array.from(
			document.querySelectorAll<HTMLElement>("#right-sidebar .rsb-section"),
		),
		laneBody,
		residents: relocatedResidentHostIds(EDGE_RESIDENT_REGISTRY)
			.map(byId)
			.filter((el): el is HTMLElement => el !== null),
		prsBody,
		prsCount: byId("rsb-prs-count"),
		prsRefresh: byId("rsb-prs-refresh"),
	});
})();

const laneHeaderHost = document.getElementById("lane-header");
if (laneHeaderHost) {
	laneHeader = mountLaneHeader(laneHeaderHost, vpConsole);
} else {
	console.warn(
		"[vp-bundle] #lane-header が見つかりません — 共通ヘッダ mount をスキップ",
	);
}

const paneFrame = document.getElementById("pane-lane");
const lanePanesEl = document.getElementById("lane-panes");
const lanePanes =
	paneFrame && lanePanesEl
		? installLanePanes({
				hostOf: (id: string) => document.getElementById(id),
				container: lanePanesEl,
				mountChat: (host, lane, session) =>
					chatView.mountSession(host, lane, session),
				mountTermPlate: (host, lane, session) =>
					chatView.mountTermPlate(host, lane, session),
			})
		: null;
const boardView = (() => {
	const board = document.getElementById("lane-board");
	const handle = document.getElementById("board-handle");
	const formBtn = document.getElementById("board-form-btn");
	if (!board || !lanePanesEl || !handle || !formBtn) return null;
	return installBoardView({ board, workbench: lanePanesEl, handle, formBtn });
})();
document.getElementById("board-stow-btn")?.addEventListener("click", () => {
	document.dispatchEvent(
		new CustomEvent("vp:pane-stow", { detail: { id: BOARD_PANE_REF.id } }),
	);
});
const codeView = installCodeView();
const codePane = (() => {
	const host = document.getElementById("lane-code");
	return host ? mountCodePane(host) : null;
})();
const codeStyle = document.createElement("style");
codeStyle.textContent = CODE_PANE_CSS;
document.head.appendChild(codeStyle);
window.vpCodePane = {
	toggle: toggleCodeOpen,
	openFor: (address: string) => codeView.openFor(address),
};

if (lanePanes && paneFrame) {
	paneFrame.addEventListener(
		"click",
		(e) => {
			// term host は session ごとの `.term-session-host` — `#lane-host` だけ見ると非 root の term pane で focus が移らない。
			const host = (e.target as HTMLElement | null)?.closest(
				`.${TERM_HOST_CLASS}, .chat-session-host`,
			);
			if (host?.id) lanePanes.focusPane(host.id);
		},
		true,
	);
}

const applyLaneView = (lane: string): void => {
	// `showLane` は必ず呼ぶ（renderer attach）。
	chatView.showLane(lane);
	lanePanes?.setActiveLane(lane);
	const focused = focusedOf(lane);
	lanePanes?.focusPane(hostIdForMode(focused, sessionModeOf(lane, focused)), false);
	chatView.clearReplaying(lane);
};

const switchingOverlay = document.getElementById("console-switching");
const switchingMsg = switchingOverlay?.querySelector(
	".console-switching-msg",
) as HTMLElement | undefined;
// 進行中の handoff は pane（(lane, session)）ごとに持つ — 単一 slot だと無関係な pane の badge click を無言で落とす。
const handoffPending = new Map<string, "tui" | "gui">();
// stuck 防止の timer も pane ごと — 単一 timer だと後発が先発の締切を押し流し、連続切替で一度も発火せず、無関係な pane まで畳む。
const handoffTimers = new Map<string, number>();

const beginHandoff = (
	lane: string,
	session: number,
	target: "tui" | "gui",
): void => {
	const key = handoffKey(lane, session);
	handoffPending.set(key, target);
	if (switchingMsg) {
		switchingMsg.textContent =
			target === "gui"
				? "gui にセッションを引き継ぎ中…"
				: "tui にセッションを引き継ぎ中…";
	}
	switchingOverlay?.classList.add("active");
	const prev = handoffTimers.get(key);
	if (prev) clearTimeout(prev);
	handoffTimers.set(
		key,
		window.setTimeout(() => {
			handoffTimers.delete(key);
			handoffPending.delete(key);
			endHandoffIfIdle();
		}, 30000),
	);
};
const endHandoff = (lane: string, session: number): void => {
	const key = handoffKey(lane, session);
	handoffPending.delete(key);
	const timer = handoffTimers.get(key);
	if (timer) {
		clearTimeout(timer);
		handoffTimers.delete(key);
	}
	endHandoffIfIdle();
};
const endHandoffIfIdle = (): void => {
	if (handoffPending.size > 0) return;
	switchingOverlay?.classList.remove("active");
};

// chat 行きも session_init を待たず mode 適用（'vp:session-mode'）で overlay を畳む — engine 起動待ちで固まらない。
document.addEventListener("vp:session-mode", (e) => {
	const d = (
		e as CustomEvent<{ lane: string; session: number; mode: "tui" | "gui" }>
	).detail;
	if (!d?.lane || !d.session) return;
	if (handoffPending.get(handoffKey(d.lane, d.session)) === d.mode) {
		endHandoff(d.lane, d.session);
	}
});
// ⚠️ この event は lane しか運ばないので、当該 lane の chat 行きの handoff だけを畳む。
document.addEventListener("vp:console-ready", (e) => {
	const detail = (e as CustomEvent<{ lane: string }>).detail;
	if (!detail?.lane) return;
	for (const [key, target] of [...handoffPending]) {
		if (target === "gui" && key.startsWith(`${detail.lane}#`)) {
			handoffPending.delete(key);
		}
	}
	endHandoffIfIdle();
});

document.addEventListener("vp:mode-switch-request", (e) => {
	const d = (
		e as CustomEvent<{ lane: string; session: number; target: "tui" | "gui" }>
	).detail;
	if (!d?.lane || !d.session || !d.target) return;
	if (handoffPending.has(handoffKey(d.lane, d.session))) return;
	beginHandoff(d.lane, d.session, d.target);
	const ipc = (
		window as unknown as { ipc?: { postMessage(m: string): void } }
	).ipc;
	ipc?.postMessage(
		JSON.stringify({
			t: "session:set_mode",
			lane: d.lane,
			session: d.session,
			mode: d.target,
		}),
	);
});

(
	window as unknown as {
		vpDevices: {
			renderDevices: typeof renderDeviceList;
            renderMidiUse: typeof renderMidiUse;
		};
	}
).vpDevices = {
    renderMidiUse,
	renderDevices: renderDeviceList,
};

document.addEventListener(
	"click",
	(event) => {
		const target = event.target as HTMLElement | null;
		const btn = target?.closest("[data-action]") as HTMLElement | null;
		if (!btn) return;
		const action = btn.dataset.action;
		const dataTarget = btn.dataset.target;
		if (action === "close-pane") {
			closeAppPaneVisit();
			// Devices の ✕ は Rust の devices_active と sidebar の route も戻す（戻り先を知る sidebar に渡す）。
			if (btn.closest("#pane-devices")) emitDevicesClose();
			return;
		}
		if (action === "clear") {
			if (dataTarget === "board") {
				// `clearBoard()` 直叩きだと canvasState（items / cursor）が残り strip だけ表示され続けるので、handleMessage 経路で全 reset する。
				clearActiveBoard();
			} else {
				console.warn("[vp-bundle] clear: unknown target", dataTarget);
			}
		}
	},
	false,
);

const root = document.getElementById("editor-root");
if (root) {
	render(() => <VpEditor />, root);
} else {
	console.warn(
		"[vp-app] #editor-root が見つかりません — VpEditor mount をスキップ",
	);
}

installGallery();

// 順序に意味がある: 受け口と実処理を全部生やしてから `ready` を名乗る（Rust はそれを受けて現在の状態を丸ごと撃ち直す）。
// 新しい面を足してもここに pull を足す必要は無い。
installShellLayout();
installBundleProbe();
installDispatch({
	...installTerm(),
	renderDevices: renderDeviceList,
	applyShellLayout,
	handleBoardMessage,
	consoleSessionList: (lane, payload) =>
		vpConsole.handleSessionList(lane, payload as ConversationSessionListPayload),
	consoleEvent: (lane, event, session) =>
		vpConsole.handleEvent(lane, event as ConversationEvent, session),
	consoleModeApplied: (lane, session, mode) =>
		vpConsole.setSessionMode(lane, session, mode as SessionMode),
	consoleAgents: (lane, payload, req) =>
		vpConsole.handleAgents(lane, payload as AgentsPayload, req),
	inkSnapshot: (path) => inkHandlers?.inkSnapshot(path),
	inkSnapshotError: (message) => inkHandlers?.inkSnapshotError(message),
	voiceText: deliverVoiceText,
	voiceError: deliverVoiceError,
	debugLogLines: (source, reset, lines) =>
		rightSidebar?.handleLines(source, reset, lines),
	lanePrs: (lane, payload) => rightSidebar?.handlePrs(lane, payload),
	codeEntries: (lane, entries, truncated) =>
		codePane?.handleEntries(lane, entries as CodeEntry[], truncated),
	codeFile: (lane, relPath, payload) =>
		codePane?.handleFile(lane, relPath, payload as FilePayload),
	codeToggle: () => toggleCodeOpen(),
});
const bootIpc = (window as unknown as { ipc?: { postMessage(m: string): void } })
	.ipc;
bootIpc?.postMessage(JSON.stringify({ t: "ready" }));
// ⚠️ この 1 行は `mise run app:swap` の `wait_app_ready` が GUI の準備完了として待っている信号 — 消すなら task も直す。
console.info("[vp-bundle] ready");
