/**
 * L の peek 幅は `#sidebar-root` の `--vp-peek-w` に当てる（inline width だと slim でも幅が残る）。R の % は grid track が読む
 * `--vp-rsb-pct` に書く（grid item の % は auto track で効かない）。Editor の `:root` 書き込みは inline 変数に負けるので幅は setPeekWidth / setRightPct を通す。
 */

export const SIDEBAR_MIN = 180;
export const SIDEBAR_MAX = 640;
export const RIGHT_MIN = 240;
export const RIGHT_MAX = 900;
export const RIGHT_MIN_PCT = 15;
export const RIGHT_MAX_PCT = 60;
export const DEFAULT_RIGHT_PCT = 25;

export const DEFAULT_SIDEBAR = 280;

const PERSIST_DELAY_MS = 300;

export const RAIL_WIDTH = 48;

export interface ShellLayoutState {
	sidebarWidth: number;
	rightSidebarPct: number;
	sidebarForm: string;
	rightSidebarOpen: boolean;
}

const state: ShellLayoutState = {
	sidebarWidth: DEFAULT_SIDEBAR,
	rightSidebarPct: DEFAULT_RIGHT_PCT,
	sidebarForm: "full",
	rightSidebarOpen: false,
};

export function clampRightPct(pct: number): number {
	return Math.round(Math.min(RIGHT_MAX_PCT, Math.max(RIGHT_MIN_PCT, pct)) * 10) / 10;
}

/** 範囲に丸める。Rust 側の clamp と同じ端を持つ（片方だけ変えるとずれる）。 */
export function clampWidth(px: number, min: number, max: number): number {
	if (!Number.isFinite(px)) return min;
	return Math.round(Math.min(max, Math.max(min, px)));
}

export function nextWidth(
	side: "left" | "right",
	pointerX: number,
	shellRect: { left: number; right: number },
	railWidth = 0,
): number {
	return side === "left"
		? clampWidth(pointerX - shellRect.left - railWidth, SIDEBAR_MIN, SIDEBAR_MAX)
		: clampWidth(shellRect.right - pointerX, RIGHT_MIN, RIGHT_MAX);
}

export function nextRightPct(
	pointerX: number,
	shellRect: { left: number; right: number },
): number {
	const width = shellRect.right - shellRect.left;
	if (!(width > 0)) return DEFAULT_RIGHT_PCT;
	const pct = ((shellRect.right - pointerX) / width) * 100;
	if (!Number.isFinite(pct)) return DEFAULT_RIGHT_PCT;
	return clampRightPct(pct);
}

function el<T extends HTMLElement>(sel: string): T | null {
	return document.querySelector<T>(sel);
}

function applyWidths(): void {
	const left = el("#sidebar-root");
	if (left) left.style.setProperty("--vp-peek-w", `${state.sidebarWidth}px`);
	el("#app-shell")?.style.setProperty("--vp-rsb-pct", `${state.rightSidebarPct}%`);
	const lh = el("#shell-resizer-left");
	if (lh) lh.style.display = state.sidebarForm === "slim" ? "none" : "";
	const rh = el("#shell-resizer-right");
	if (rh) rh.style.display = state.rightSidebarOpen ? "" : "none";
}

function sendIpc(payload: Record<string, unknown>): void {
	const ipc = (globalThis as unknown as { ipc?: { postMessage(m: string): void } }).ipc;
	if (!ipc || typeof ipc.postMessage !== "function") return;
	try {
		ipc.postMessage(JSON.stringify(payload));
	} catch (e) {
		console.warn("[shell-layout] ipc failed", e);
	}
}

function persist(): void {
	clearTimeout(persistTimer);
	persistTimer = undefined;
	sendIpc({
		t: "shell:layout",
		sidebar_width: state.sidebarWidth,
		sidebar_form: state.sidebarForm,
		right_sidebar_open: state.rightSidebarOpen,
		right_sidebar_pct: state.rightSidebarPct,
	});
}

let persistTimer: ReturnType<typeof setTimeout> | undefined;

function persistSoon(): void {
	clearTimeout(persistTimer);
	persistTimer = setTimeout(persist, PERSIST_DELAY_MS);
}

type ShellLayoutListener = (state: Readonly<ShellLayoutState>) => void;
const listeners = new Set<ShellLayoutListener>();

function notify(): void {
	for (const fn of [...listeners]) fn(state);
}

export function onShellLayoutChange(fn: ShellLayoutListener): () => void {
	listeners.add(fn);
	return () => {
		listeners.delete(fn);
	};
}

export function setPeekWidth(px: number): void {
	if (!Number.isFinite(px)) return;
	const next = clampWidth(px, SIDEBAR_MIN, SIDEBAR_MAX);
	if (next === state.sidebarWidth) return;
	state.sidebarWidth = next;
	applyWidths();
	notify();
	persistSoon();
}

export function setRightPct(pct: number): void {
	if (!Number.isFinite(pct)) return;
	const next = clampRightPct(pct);
	if (next === state.rightSidebarPct) return;
	state.rightSidebarPct = next;
	applyWidths();
	notify();
	persistSoon();
}

export function applyShellLayout(l: {
	sidebar_width: number;
	sidebar_form: string;
	right_sidebar_open: boolean;
	right_sidebar_pct?: number;
}): void {
	state.sidebarWidth = clampWidth(l.sidebar_width, SIDEBAR_MIN, SIDEBAR_MAX);
	state.rightSidebarPct =
		typeof l.right_sidebar_pct === "number" && Number.isFinite(l.right_sidebar_pct)
			? Math.min(RIGHT_MAX_PCT, Math.max(RIGHT_MIN_PCT, l.right_sidebar_pct))
			: DEFAULT_RIGHT_PCT;
	state.sidebarForm = l.sidebar_form === "slim" ? "slim" : "full";
	state.rightSidebarOpen = !!l.right_sidebar_open;
	applyWidths();
	notify();
	publishRestore();
}

/** 復元を持ち主へ配り、保持もする。sidebar bundle（form.ts）は main bundle より後に評価され、CustomEvent は保持されないので、遅れた受け口は install 時に [`retainedShellRestore`] を引く。 */
function publishRestore(): void {
	const detail = { form: state.sidebarForm, rightOpen: state.rightSidebarOpen };
	(globalThis as unknown as { __vpShellRestore?: unknown }).__vpShellRestore =
		detail;
	document.dispatchEvent(new CustomEvent("vp:shell-restore", { detail }));
}

export function retainedShellRestore(): {
	form: string;
	rightOpen: boolean;
} | null {
	const v = (
		globalThis as unknown as {
			__vpShellRestore?: { form: string; rightOpen: boolean };
		}
	).__vpShellRestore;
	return v ?? null;
}

export function shellLayoutState(): Readonly<ShellLayoutState> {
	return state;
}

/** 境界の取っ手を配線する。drag 中は body に `shell-resizing` を付け、iframe が pointer を奪って drag が死ぬのを CSS で防ぐ。 */
function wireHandle(handle: HTMLElement, side: "left" | "right"): void {
	handle.addEventListener("pointerdown", (e) => {
		const shell = el("#app-shell");
		if (!shell) return;
		e.preventDefault();
		handle.setPointerCapture(e.pointerId);
		document.body.classList.add("shell-resizing");
		handle.classList.add("dragging");

		const railWidth =
			el('#sidebar-root nav[aria-label="Rail"]')?.getBoundingClientRect().width || RAIL_WIDTH;
		const onMove = (ev: PointerEvent) => {
			const rect = shell.getBoundingClientRect();
			if (side === "left") state.sidebarWidth = nextWidth(side, ev.clientX, rect, railWidth);
			else state.rightSidebarPct = nextRightPct(ev.clientX, rect);
			applyWidths();
		};
		const onUp = () => {
			handle.removeEventListener("pointermove", onMove);
			handle.removeEventListener("pointerup", onUp);
			handle.removeEventListener("pointercancel", onUp);
			document.body.classList.remove("shell-resizing");
			handle.classList.remove("dragging");
			persist();
			notify();
		};
		handle.addEventListener("pointermove", onMove);
		handle.addEventListener("pointerup", onUp);
		handle.addEventListener("pointercancel", onUp);
	});
}

export function installShellLayout(): void {
	const lh = el<HTMLElement>("#shell-resizer-left");
	const rh = el<HTMLElement>("#shell-resizer-right");
	if (lh) wireHandle(lh, "left");
	if (rh) wireHandle(rh, "right");

	document.addEventListener("vp:sidebar-form", (e) => {
		const d = (e as CustomEvent<{ form?: string }>).detail;
		if (!d?.form) return;
		state.sidebarForm = d.form === "slim" ? "slim" : "full";
		applyWidths();
		persist();
	});
	document.addEventListener("vp:right-sidebar-state", (e) => {
		const d = (e as CustomEvent<{ open?: boolean }>).detail;
		if (typeof d?.open !== "boolean") return;
		state.rightSidebarOpen = d.open;
		applyWidths();
		persist();
	});

	applyWidths();
}
