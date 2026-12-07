import { sidebar } from "../store";
import { resolveRepoOrder } from "../dnd";
import { sendIpc } from "../ipc";
import {
	collapseSidebar,
	formToRestoreOnExit,
	sidebarForm,
	toggleSidebarForm,
} from "../form";
import type { SidebarForm } from "../form";
import {
	type TransientRoute,
	enterTransientRoute,
	leaveTransientRoute,
	showRail,
} from "../route-store";
import { isSubLane, laneAddressKey } from "../lane";
import { pinTargetOf } from "../../../midi-pins";
import type { LaneTarget } from "../../../midi-navigation";
import { pins } from "../midi-pin-store";
import { PANEL_BUCKETS } from "../actions-panel/model";
import {
	openAddSubFor,
	setCaptureHintLabel,
	setCaptureHintVisible,
	setDeleteHintLabel,
	setDeleteHintVisible,
	setLaneSelectHintLabel,
	setLaneSelectHintVisible,
} from "../directive-state";

export function resolveRepoPathFromAddress(
	address: string,
): string | undefined {
	const map = sidebar.lanes_by_repo ?? {};
	for (const [repoPath, lanes] of Object.entries(map)) {
		if (
			Array.isArray(lanes) &&
			lanes.some((l) => laneAddressKey(l) === address)
		) {
			return repoPath;
		}
	}
	return undefined;
}

function findLaneByAddress(address: string) {
	const map = sidebar.lanes_by_repo ?? {};
	for (const lanes of Object.values(map)) {
		if (Array.isArray(lanes)) {
			const lane = lanes.find((l) => laneAddressKey(l) === address);
			if (lane) return lane;
		}
	}
	return null;
}

function activeRepoPath(): string | undefined {
	if (sidebar.active_lane_address) {
		return resolveRepoPathFromAddress(sidebar.active_lane_address);
	}
	return undefined;
}

const DELETE_CONFIRM_WINDOW_MS = 1000;

type PendingDeleteTarget = { path: string; address: string };

let pendingDelete: { target: PendingDeleteTarget; expireAt: number } | null =
	null;
let pendingDeleteTimer: ReturnType<typeof setTimeout> | null = null;

function clearPendingDelete(): void {
	pendingDelete = null;
	if (pendingDeleteTimer !== null) {
		clearTimeout(pendingDeleteTimer);
		pendingDeleteTimer = null;
	}
	setDeleteHintVisible(false);
}

function targetMatches(
	a: PendingDeleteTarget,
	b: PendingDeleteTarget,
): boolean {
	return a.path === b.path && a.address === b.address;
}

const LANE_SELECT_MODE_MS = 5000;

interface VisibleLane {
	path: string;
	address: string;
	label: string;
	number: number;
}

let laneSelectModeTimer: ReturnType<typeof setTimeout> | null = null;
let laneSelectModeTargets: VisibleLane[] = [];

export function pinLabel(pin: LaneTarget): string {
	const lane = sidebar.lanes_by_repo[pin.path]?.find(
		(l) => laneAddressKey(l) === pin.address,
	);
	return lane && !isSubLane(lane)
		? (sidebar.processes.find((p) => p.path === pin.path)?.name ?? pin.address)
		: (pin.address.split("/").at(-1) ?? pin.address);
}

function pinAvailable(pin: LaneTarget): boolean {
	return !!sidebar.lanes_by_repo[pin.path]?.some(
		(l) => laneAddressKey(l) === pin.address,
	);
}

export function collectVisibleLanes(): VisibleLane[] {
	const out: VisibleLane[] = [];
	for (let number = 1; number <= 8; number++) {
		const pin = pinTargetOf(pins(), number);
		if (!pin || !pinAvailable(pin)) continue;
		out.push({ ...pin, label: pinLabel(pin), number });
	}
	return out;
}

function exitLaneSelectMode(): void {
	setLaneSelectHintVisible(false);
	setLaneSelectHintLabel("");
	laneSelectModeTargets = [];
	if (laneSelectModeTimer !== null) {
		clearTimeout(laneSelectModeTimer);
		laneSelectModeTimer = null;
	}
	window.removeEventListener("keydown", laneNumberHandler, true);
}

function laneNumberHandler(e: KeyboardEvent): void {
	const target = e.target as HTMLElement | null;
	if (target) {
		const tag = target.tagName;
		if (tag === "INPUT" || tag === "TEXTAREA" || target.isContentEditable) {
			exitLaneSelectMode();
			return;
		}
	}
	if (e.key === "Escape") {
		e.preventDefault();
		exitLaneSelectMode();
		return;
	}
	if (e.key >= "1" && e.key <= "9") {
		e.preventDefault();
		// 配列 index ではなくピン番号で引く（空席があるので targets[2] が #3 とは限らない）。
		const n = parseInt(e.key, 10);
		if (laneSelectModeTargets.some((t) => t.number === n)) {
			selectLaneByNumber(n);
		}
		exitLaneSelectMode();
		return;
	}
	if (
		e.key === "Meta" ||
		e.key === "Control" ||
		e.key === "Shift" ||
		e.key === "Alt"
	) {
		return;
	}
	exitLaneSelectMode();
}

export function selectLaneByNumber(n: number): void {
	const pin = pinTargetOf(pins(), n);
	if (!pin || !pinAvailable(pin)) {
		console.debug(`[lane #${n}] 該当なし（未登録 or 不在）`);
		return;
	}
	if (!sidebar.processes.find((p) => p.path === pin.path)?.expanded) {
		sendIpc({ t: "process:toggle", path: pin.path, expanded: true });
	}
	sendIpc({ t: "lane:select", path: pin.path, address: pin.address });
}

function enterLaneSelectMode(): void {
	const targets = collectVisibleLanes();
	if (targets.length === 0) {
		console.debug("[directive l] visible lane なし、 mode skip");
		return;
	}
	laneSelectModeTargets = targets;
	// ⚠️ ヒントも **`t.number`** で書く。`i + 1` に戻すと空席のある並びでずれる。
	const label = targets.map((t) => `${t.number}. ${t.label}`).join("   ");
	setLaneSelectHintLabel(label);
	setLaneSelectHintVisible(true);

	if (laneSelectModeTimer !== null) clearTimeout(laneSelectModeTimer);
	window.removeEventListener("keydown", laneNumberHandler, true);

	window.addEventListener("keydown", laneNumberHandler, true);
	laneSelectModeTimer = setTimeout(exitLaneSelectMode, LANE_SELECT_MODE_MS);
}

export function runCodePane(): void {
	if (window.vpCodePane) {
		window.vpCodePane.toggle();
	} else {
		console.debug("[directive f] vpCodePane 未到着（bundle 評価前）、 toggle skip");
	}
}


export function runRestart(): void {
	const addr = sidebar.active_lane_address;
	if (addr) {
		const path = resolveRepoPathFromAddress(addr);
		if (path) {
			sendIpc({ t: "lane:restart", path, address: addr });
		} else {
			console.warn(
				"[directive r] active lane address の repo 不明、 skip:",
				addr,
			);
		}
		return;
	}
	console.debug("[directive r] active lane なし、 skip");
}

export function runNewSub(): void {
	const path = activeRepoPath();
	if (!path) {
		console.warn("[directive n] active repo 不明、 form open skip");
		return;
	}
	// 先に Lanes の peek を出す: RepoAccordion が mount 時に setter を登録するので、slim のままだと登録が無い。
	showRail("lanes");
	const opened = openAddSubFor(path);
	if (!opened) {
		console.warn("[directive n] AddSub setter not registered for", path);
	}
}

export function runDelete(): void {
	const addr = sidebar.active_lane_address;
	if (!addr) {
		console.debug("[directive d] active lane なし、 skip");
		return;
	}
	const lane = findLaneByAddress(addr);
	const path = resolveRepoPathFromAddress(addr);
	if (!lane || !path || !isSubLane(lane)) {
		console.debug("[directive d] target が Sub でない or path 不明、 skip");
		return;
	}
	const target: PendingDeleteTarget = { path, address: addr };

	if (
		pendingDelete &&
		Date.now() < pendingDelete.expireAt &&
		targetMatches(pendingDelete.target, target)
	) {
		const t = pendingDelete.target;
		clearPendingDelete();
		sendIpc({ t: "lane:delete", path: t.path, address: t.address });
		return;
	}

	if (pendingDeleteTimer !== null) clearTimeout(pendingDeleteTimer);
	pendingDelete = { target, expireAt: Date.now() + DELETE_CONFIRM_WINDOW_MS };
	setDeleteHintLabel(`⌘d again to delete sub: ${target.address}`);
	setDeleteHintVisible(true);
	pendingDeleteTimer = setTimeout(clearPendingDelete, DELETE_CONFIRM_WINDOW_MS);
}

export function runSwitcher(): void {
	window.vpLanePicker?.open?.();
}

export function runLaneSelectMode(): void {
	enterLaneSelectMode();
}

export function runSidebarForm(): void {
	toggleSidebarForm();
}

const CAPTURE_MODE_MS = 5000;

let captureModeTimer: ReturnType<typeof setTimeout> | null = null;

/** 一時展開する前の形。mode に入るときだけ書く（連打で上書きすると slim を失う）。 */
let formBeforeCapture: SidebarForm | null = null;

let captureRoute: TransientRoute | null = null;

function exitCaptureMode(selected = false): void {
	setCaptureHintVisible(false);
	setCaptureHintLabel("");
	if (captureModeTimer !== null) {
		clearTimeout(captureModeTimer);
		captureModeTimer = null;
	}
	window.removeEventListener("keydown", captureNumberHandler, true);
	const next = formToRestoreOnExit(formBeforeCapture, selected);
	const transient = captureRoute;
	formBeforeCapture = null;
	captureRoute = null;
	const restored = !selected && transient !== null && leaveTransientRoute(transient);
	if (restored && next === "slim") collapseSidebar();
}

function captureNumberHandler(e: KeyboardEvent): void {
	const target = e.target as HTMLElement | null;
	if (target) {
		const tag = target.tagName;
		if (tag === "INPUT" || tag === "TEXTAREA" || target.isContentEditable) {
			exitCaptureMode(target.closest('[data-peek="actions"]') !== null);
			return;
		}
	}
	if (e.key === "Escape") {
		e.preventDefault();
		// 取り消しの Esc は mode が消費する: 後段の SettingsPanel の Esc が、設定へ戻した直後に設定を閉じてしまうため。
		e.stopPropagation();
		exitCaptureMode();
		return;
	}
	const n = Number.parseInt(e.key, 10);
	if (Number.isInteger(n) && n >= 1 && n <= PANEL_BUCKETS.length) {
		e.preventDefault();
		exitCaptureMode(true);
		const actions = document.querySelector<HTMLDetailsElement>('details.vp-act-buckets');
		if (actions) actions.open = true;
		document.querySelector<HTMLTextAreaElement>('[aria-label="メモ"]')?.focus();
		return;
	}
	if (
		e.key === "Meta" ||
		e.key === "Control" ||
		e.key === "Shift" ||
		e.key === "Alt"
	) {
		return;
	}
	exitCaptureMode();
}

export function runCaptureMode(): void {
	if (formBeforeCapture === null) {
		formBeforeCapture = sidebarForm();
		captureRoute = enterTransientRoute("actions");
	} else {
		showRail("actions");
	}
	setCaptureHintLabel(
		PANEL_BUCKETS.map((b, i) => `${i + 1}. ${b.label}`).join("   "),
	);
	setCaptureHintVisible(true);

	if (captureModeTimer !== null) clearTimeout(captureModeTimer);
	window.removeEventListener("keydown", captureNumberHandler, true);

	window.addEventListener("keydown", captureNumberHandler, true);
	// ⚠️ 関数を直接渡さない — timer は callback に引数を足せるので、`selected` が
	// 意図せず真になる形に将来変わりうる。取り消し扱いであることを明示する。
	captureModeTimer = setTimeout(() => exitCaptureMode(), CAPTURE_MODE_MS);
}

export function runRightSidebarToggle(): void {
	document.dispatchEvent(new CustomEvent("vp:right-sidebar-toggle"));
}
