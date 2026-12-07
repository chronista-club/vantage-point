// 保留箱が救うのは「bundle 評価済みだが受け手が未 install」の窓まで。bundle 評価前の押し込みは Rust の
// `window.vpDispatch &&` guard で落ちるので、その窓は `ready`（Rust `AppEvent::WebviewReady`）で状態を丸ごと撃ち直させる。
import type { PushEventEnvelope } from "./src/generated/Push";
import { discoveredLaneUrls } from "./lane-link-discovery";

let pending: PushEventEnvelope[] | null = [];

export interface PushHandlers {
	ensureLane(lane: string, session: number, isRoot: boolean): void;
	showLane(lane: string | null, isChat: boolean): void;
	removeLane(lane: string): void;
	removeLaneSession(lane: string, session: number): void;
	deliverPaste(text: string): void;
	renderDevices(devices: unknown[]): void;
	applyShellLayout(layout: {
		sidebar_width: number;
		sidebar_form: string;
		right_sidebar_open: boolean;
		right_sidebar_pct?: number;
	}): void;
	handleBoardMessage(message: unknown): void;
	codeEntries(lane: string, entries: unknown[], truncated: boolean): void;
	codeFile(lane: string, relPath: string, payload: unknown): void;
	codeToggle(): void;
	consoleSessionList(lane: string, payload: unknown): void;
	consoleEvent(lane: string, event: unknown, session: number): void;
	consoleModeApplied(lane: string, session: number, mode: string): void;
	consoleAgents(lane: string, payload: unknown, req: string | null): void;
	inkSnapshot(path: string): void;
	inkSnapshotError(message: string): void;
	voiceText(lane: string, session: number, text: string): void;
	voiceError(lane: string, session: number, message: string): void;
	debugLogLines(source: string, reset: boolean, lines: string[]): void;
	lanePrs(lane: string, payload: unknown): void;
}

export type InkPushHandlers = Pick<
	PushHandlers,
	"inkSnapshot" | "inkSnapshotError"
>;

export type TermPushHandlers = Pick<
	PushHandlers,
	| "ensureLane"
	| "showLane"
	| "removeLane"
	| "removeLaneSession"
	| "deliverPaste"
>;

let handlers: PushHandlers | null = null;

function apply(msg: PushEventEnvelope): void {
	if (!handlers) return;
	switch (msg.t) {
		case "term:ensure_lane":
			handlers.ensureLane(msg.lane, msg.session, msg.is_root);
			break;
		case "term:show_lane":
			handlers.showLane(msg.lane ?? null, msg.is_chat);
			break;
		case "term:remove_lane":
			discoveredLaneUrls.remove(msg.lane);
			handlers.removeLane(msg.lane);
			break;
		case "term:remove_session":
			handlers.removeLaneSession(msg.lane, msg.session);
			break;
		case "term:paste":
			handlers.deliverPaste(msg.text);
			break;
		case "devices:render":
			handlers.renderDevices(msg.devices);
			break;
		case "pane:stow_restore":
			document.dispatchEvent(new CustomEvent("vp:pane-stow-restore", { detail: msg.payload }));
			break;
		case "shell:layout":
			handlers.applyShellLayout(msg);
			break;
		case "board:message":
			handlers.handleBoardMessage(msg.message);
			break;
		case "code:entries":
			handlers.codeEntries(msg.lane, msg.entries, msg.truncated);
			break;
		case "code:file":
			handlers.codeFile(msg.lane, msg.rel_path, msg.payload);
			break;
		case "code:toggle":
			handlers.codeToggle();
			break;
		case "ink:snapshot":
			handlers.inkSnapshot(msg.path);
			break;
		case "ink:snapshot_error":
			handlers.inkSnapshotError(msg.message);
			break;
		case "voice:text":
			handlers.voiceText(msg.lane, msg.session, msg.text);
			break;
		case "voice:error":
			handlers.voiceError(msg.lane, msg.session, msg.message);
			break;
		case "console:session_list":
			handlers.consoleSessionList(msg.lane, msg.payload);
			break;
		case "console:event":
			handlers.consoleEvent(msg.lane, msg.event, msg.session);
			break;
		case "console:mode_applied":
			handlers.consoleModeApplied(msg.lane, msg.session, msg.mode);
			break;
		case "console:agents":
			handlers.consoleAgents(msg.lane, msg.payload, msg.req ?? null);
			break;
		case "debuglog:lines":
			handlers.debugLogLines(msg.source, msg.reset, msg.lines);
			break;
		case "lane:prs":
			handlers.lanePrs(msg.lane, msg.payload);
			break;
		default: {
			// 網羅していれば `never`。Rust 側が新しい event を撃ってきた（版ズレ）ときだけ来る。
			const unknown: never = msg;
			console.warn("[vp-dispatch] 未知の push", unknown);
		}
	}
}

/** module 評価時に呼ぶこと — 早く載るほど Rust の押し込みを取りこぼす窓が狭い。 */
export function openDispatch(): void {
	(
		window as unknown as { vpDispatch: (m: PushEventEnvelope) => void }
	).vpDispatch = (msg) => {
		if (pending) {
			pending.push(msg);
			return;
		}
		apply(msg);
	};
}

export function installDispatch(h: PushHandlers): void {
	handlers = h;
	const queued = pending ?? [];
	pending = null;
	for (const msg of queued) apply(msg);
	if (queued.length > 0) {
		console.info(`[vp-dispatch] 保留 ${queued.length} 件を流した`);
	}
}
