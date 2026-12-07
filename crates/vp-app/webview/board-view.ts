export type BoardForm = "float" | "docked";

export type FloatRect = { x: number; y: number; w: number; h: number };

export type BoardViewState = {
	open: boolean;
	form: BoardForm;
	rect: FloatRect | null;
};

export const DEFAULT_BOARD_VIEW: BoardViewState = {
	open: false,
	form: "float",
	rect: null,
};

export const FLOAT_MIN_W = 260;
export const FLOAT_MIN_H = 160;
const FLOAT_MARGIN = 12;

export function toggleOpen(s: BoardViewState): BoardViewState {
	return { ...s, open: !s.open };
}

export function toggleForm(s: BoardViewState): BoardViewState {
	const next: BoardForm = s.form === "float" ? "docked" : "float";
	return { ...s, open: true, form: next };
}

const clampN = (v: number, lo: number, hi: number): number =>
	Math.min(Math.max(v, lo), Math.max(lo, hi));

export function clampRect(
	r: FloatRect,
	wb: { w: number; h: number },
): FloatRect {
	const w = clampN(r.w, FLOAT_MIN_W, wb.w);
	const h = clampN(r.h, FLOAT_MIN_H, wb.h);
	const x = clampN(r.x, 0, wb.w - w);
	const y = clampN(r.y, 0, wb.h - h);
	return { x, y, w, h };
}

export function initialFloatRect(wb: { w: number; h: number }): FloatRect {
	const h = Math.round(wb.h * 0.92);
	const w = Math.round(h * Math.SQRT1_2);
	return clampRect(
		{ x: wb.w - w - FLOAT_MARGIN, y: Math.round((wb.h - h) / 2), w, h },
		wb,
	);
}

export function moveRect(
	r: FloatRect,
	dx: number,
	dy: number,
	wb: { w: number; h: number },
): FloatRect {
	return clampRect({ ...r, x: r.x + dx, y: r.y + dy }, wb);
}

export type ResizeDir = "w" | "s" | "e" | "sw" | "se";

export function resizeRect(
	r: FloatRect,
	dir: ResizeDir,
	dx: number,
	dy: number,
	wb: { w: number; h: number },
): FloatRect {
	let { x, y, w, h } = r;
	if (dir.includes("w")) {
		const right = x + w;
		w = clampN(w - dx, FLOAT_MIN_W, right);
		x = right - w;
	} else if (dir.includes("e")) {
		w = clampN(w + dx, FLOAT_MIN_W, wb.w - x);
	}
	if (dir.includes("s")) {
		h = clampN(h + dy, FLOAT_MIN_H, wb.h - y);
	}
	return clampRect({ x, y, w, h }, wb);
}

const states = new Map<string, BoardViewState>();
const badges = new Set<string>();

function stateOf(key: string): BoardViewState {
	return states.get(key) ?? DEFAULT_BOARD_VIEW;
}

export interface BoardViewDeps {
	board: HTMLElement;
	workbench: HTMLElement;
	handle: HTMLElement;
	formBtn: HTMLElement;
}

interface BoardViewController {
	setActiveLane(key: string | null): void;
	toggleOpen(): void;
	toggleForm(): void;
}

let controller: BoardViewController | null = null;

export function toggleBoardOpen(): void {
	controller?.toggleOpen();
}

export function toggleBoardForm(): void {
	controller?.toggleForm();
}

export function installBoardView(deps: BoardViewDeps): BoardViewController {
	let activeKey: string | null = null;
	let liveRect: FloatRect | null = null;

	const wbSize = (): { w: number; h: number } => ({
		w: deps.workbench.clientWidth,
		h: deps.workbench.clientHeight,
	});

	const viewRect = (s: BoardViewState): FloatRect => {
		const wb = wbSize();
		return s.rect ? clampRect(s.rect, wb) : initialFloatRect(wb);
	};

	const writeRect = (r: FloatRect): void => {
		deps.board.style.left = `${r.x}px`;
		deps.board.style.top = `${r.y}px`;
		deps.board.style.width = `${r.w}px`;
		deps.board.style.height = `${r.h}px`;
	};

	const dispatchView = (key: string): void => {
		const s = stateOf(key);
		document.dispatchEvent(
			new CustomEvent("vp:board-view", {
				detail: { lane: key, open: s.open, form: s.form },
			}),
		);
	};

	const project = (): void => {
		const key = activeKey;
		deps.handle.style.display = key ? "" : "none";
		if (!key) return;
		const s = stateOf(key);
		const floating = s.open && s.form === "float";
		deps.board.classList.toggle("board-floating", floating);
		if (floating) {
			writeRect(liveRect ?? viewRect(s));
			deps.board.style.display = "";
		} else if (!s.open) {
			// display:none で hit-test から外す（透明 iframe の wheel 吸いを防ぐ）。
			deps.board.style.display = "none";
		} else {
			deps.board.style.left = "";
			deps.board.style.top = "";
			deps.board.style.width = "";
			deps.board.style.height = "";
		}
		deps.handle.classList.toggle("has-badge", badges.has(key));
		deps.formBtn.textContent = s.form === "float" ? "Dock" : "Float";
	};

	const mutate = (
		key: string,
		fn: (s: BoardViewState) => BoardViewState,
	): void => {
		const next = fn(stateOf(key));
		states.set(key, next);
		if (next.open) badges.delete(key);
		liveRect = null;
		project();
		dispatchView(key);
	};

	/** pointer 操作の共通配線。setPointerCapture で iframe 上でも追跡が切れない（保険で .board-interacting が iframe の pointer-events を落とす）。 */
	const wireDrag = (
		el: HTMLElement,
		apply: (r: FloatRect, dx: number, dy: number) => FloatRect,
		guard?: (e: PointerEvent) => boolean,
	): void => {
		el.addEventListener("pointerdown", (e) => {
			const key = activeKey;
			if (!key) return;
			const s = stateOf(key);
			if (!(s.open && s.form === "float")) return;
			if (guard && !guard(e)) return;
			e.preventDefault();
			const start = liveRect ?? viewRect(s);
			const sx = e.clientX;
			const sy = e.clientY;
			el.setPointerCapture(e.pointerId);
			deps.board.classList.add("board-interacting");
			/** drag 中に lane・form が変わったら以降の書き込みを捨てる（別 lane への rect 上書き / docked 後の px 直書きを防ぐ）。 */
			const dragAlive = (): boolean => {
				const cur = stateOf(key);
				return activeKey === key && cur.open && cur.form === "float";
			};
			const onMove = (ev: PointerEvent): void => {
				if (!dragAlive()) return;
				liveRect = apply(start, ev.clientX - sx, ev.clientY - sy);
				writeRect(liveRect);
			};
			const onUp = (): void => {
				el.removeEventListener("pointermove", onMove);
				el.removeEventListener("pointerup", onUp);
				el.removeEventListener("pointercancel", onUp);
				deps.board.classList.remove("board-interacting");
				if (liveRect && dragAlive()) {
					states.set(key, { ...stateOf(key), rect: liveRect });
				}
				liveRect = null;
			};
			el.addEventListener("pointermove", onMove);
			el.addEventListener("pointerup", onUp);
			el.addEventListener("pointercancel", onUp);
		});
	};

	const plate = deps.board.querySelector<HTMLElement>(".board-plate");
	if (plate) {
		wireDrag(
			plate,
			(r, dx, dy) => moveRect(r, dx, dy, wbSize()),
			(e) => !(e.target as HTMLElement | null)?.closest("button, input"),
		);
	}

	for (const dir of ["w", "s", "e", "sw", "se"] as const) {
		const rs = document.createElement("div");
		rs.className = `board-rs board-rs-${dir}`;
		deps.board.appendChild(rs);
		wireDrag(rs, (r, dx, dy) => resizeRect(r, dir, dx, dy, wbSize()));
	}

	deps.handle.addEventListener("click", () => {
		if (activeKey) mutate(activeKey, toggleOpen);
	});
	deps.formBtn.addEventListener("click", () => {
		if (activeKey) mutate(activeKey, toggleForm);
	});

	document.addEventListener("vp:board-presence", (e) => {
		const d = (
			e as CustomEvent<{ lane: string; present: boolean; fresh?: boolean }>
		).detail;
		if (!d?.lane || !d.fresh) return;
		if (stateOf(d.lane).open) return;
		badges.add(d.lane);
		if (d.lane === activeKey) project();
	});

	new ResizeObserver(() => {
		const key = activeKey;
		if (!key) return;
		const s = stateOf(key);
		if (s.open && s.form === "float" && !liveRect) writeRect(viewRect(s));
	}).observe(deps.workbench);

	document.addEventListener("vp:restore-stowed-views", e => {
		const d = (e as CustomEvent<{ lane: string; ids: string[] }>).detail;
		if (d?.ids.includes("lane-board")) mutate(d.lane, s => ({ ...s, open: true, form: "docked" }));
	});

	const ctl: BoardViewController = {
		setActiveLane(key) {
			if (activeKey === key) return;
			activeKey = key;
			liveRect = null;
			project();
			if (key) dispatchView(key);
		},
		toggleOpen() {
			if (activeKey) mutate(activeKey, toggleOpen);
		},
		toggleForm() {
			if (activeKey) mutate(activeKey, toggleForm);
		},
	};
	controller = ctl;
	return ctl;
}
