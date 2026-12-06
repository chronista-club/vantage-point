/**
 * fleet — 物理艦隊の入力を gallery layout engine への操作に写す mapping registry
 * （doc 49 LE-19: 機材 → 面の対応は consumer 供給）。
 *
 * 入力経路: Devices 🧲 (Daemon) → daemon-device channel → app.rs `fleet_dispatch_js`
 * → `window.vpFleet.dispatch(payload)` → mapControl（本 module、純 calculation）
 * → gallery-panes.tsx の action 層が engine に適用する。
 *
 * 型が対応を予言する（LE-19）:
 *   多本の連続値（場）→ knob 群（ROTO / LPD8） / 1 本のスカラー（t）→ fader（X-Touch 1 番）
 *   / 離散の選択肢（Scene）→ button（nanoKONTROL）。構造は演奏対象ではない（画面と AI の領分）。
 *
 * 机上の 3 台（2026-07-23 mako 確定）: ROTO-CONTROL / X-Touch / LPD8 mk2。
 */

/** ControlEvent の wire 形（midistage-profiles `device_input.rs` の serde tag 形式） */
export interface FleetControlEvent {
	type: string;
	index: number;
	value?: number;
	pressed?: boolean;
	velocity?: number;
}

/** Luau MIDI スクリプト（`DeviceEvent::ScriptAction`）が発行するアクション形 */
export type ScriptAction =
	| { type: "select_pin"; slot: number }
	| { type: "step_lane"; delta: number }
	| { type: "select_lane"; address: string }
	| { type: "set_pane_share"; pane_index: number; share: number }
	// VP Editor（editor/VpEditor.tsx が拾う）。slot はノブ番号バッジと同じ 1-based、value は 0..1
	| { type: "toggle_editor" }
	| { type: "step_editor_tab"; delta: number }
	| { type: "step_editor_bank"; delta: number }
	| { type: "set_editor_knob"; slot: number; value: number };

/** Editor 系の ScriptAction か（sidebar / gallery は拾わず Editor に任せる）。 */
export function isEditorScriptAction(action: ScriptAction | undefined): boolean {
	return (
		action?.type === "toggle_editor" ||
		action?.type === "step_editor_tab" ||
		action?.type === "step_editor_bank" ||
		action?.type === "set_editor_knob"
	);
}

/** DeviceEvent::ControlEvent / ScriptAction の payload（editor_bridge.rs `fleet_dispatch_js` が転送する形） */
export interface FleetPayload {
	kind?: string;
	port_name?: string;
	event?: FleetControlEvent;
	action?: ScriptAction;
}

/**
 * mapping の出力 = gallery engine への論理操作。
 * - share: knob 値 = share 指定（§2 の二重読み。pane は structure 順の index 対応）
 * - touch: 触れた/離した（LE-16 Touch — press = 奪取、release = 着地/settle）
 * - scrub: t の hand driver（進行中 transition の t を直接持つ）
 * - pad: Scene slot（tap = apply / 長押し = capture。時間判定は action 層）
 */
export type FleetOp =
	| { op: "share"; paneIndex: number; share: number }
	| { op: "touch"; source: string; pressed: boolean }
	| { op: "scrub"; t: number }
	| { op: "pad"; slot: number; pressed: boolean };

export type FleetDevice = "roto" | "xtouch" | "lpd8";

/** port 名 → 機材種別（Devices の port pattern と同じ部分一致規約） */
export function deviceOf(portName: string): FleetDevice | null {
	if (portName.includes("Roto")) return "roto";
	if (portName.includes("X-Touch")) return "xtouch";
	if (portName.includes("LPD8")) return "lpd8";
	return null;
}

/** share の上限（gallery slider の max と同値 — 1 独占は click/solo の領分に残す） */
const MAX_KNOB_SHARE = 0.95;

const clamp01 = (n: number): number => Math.min(1, Math.max(0, n));

// ---------- フィードバック方向（場 → 機材の投影、LE-19） ----------

/** wire 形（daemon/protocol.rs `FleetFeedback` と一致 — 正規化 0..1） */
export interface FleetFeedback {
	knobs: { index: number; value: number }[];
	fader: number | null;
	pads: { index: number; filled: boolean; color?: number[] }[];
	active_lane?: string | null;
	currents?: { path: string; address: string }[];
	editor?: EditorFeedback;
}

/** VP Editor の状態（daemon `vp_midi_script::EditorSnapshot` と同じ形 — Luau の `state.editor`）。 */
export interface EditorFeedback {
	open: boolean;
	section: string | null;
	/** 1-based。数値フィールドが 0 件、または閉じていれば 0 */
	bank_index: number;
	bank_count: number;
	has_prev_bank: boolean;
	has_next_bank: boolean;
}

/** Scene slot 数（nanoKONTROL の button 8 個。LPD8 の pad は Lane ピン — doc 81） */
const PAD_COUNT = 8;

/**
 * 場の状態 → 機材への投影指示（純 calculation）。
 * - knobs: structure 順の member share。**touch 保持中の knob は省く**（Touch 中 = 指定、
 *   release 後 = 表示 — §9。手とモーターを戦わせない）
 * - fader: 進行中 transition の t。無し / fader touch 中は null（動かさない）
 * - pads: Scene slot の占有状態（filled = 点灯）
 */
export function computeFeedback(opts: {
	memberOrder: readonly string[];
	shares: Readonly<Record<string, number>>;
	transitionT: number | null;
	filledSlots: ReadonlySet<number>;
	touched: ReadonlySet<string>;
}): FleetFeedback {
	const knobs: { index: number; value: number }[] = [];
	const fader =
		opts.transitionT != null && !opts.touched.has("xtouch:fader0")
			? clamp01(opts.transitionT)
			: null;
	const pads = Array.from({ length: PAD_COUNT }, (_, index) => ({
		index,
		filled: opts.filledSlots.has(index),
	}));
	return { knobs, fader, pads };
}

/** Luau スクリプト由来の `ScriptAction` → gallery 操作（純 calculation）。 */
export function mapScriptAction(action: ScriptAction): FleetOp | null {
	if (
		action.type === "set_pane_share" &&
		Number.isInteger(action.pane_index) &&
		action.pane_index >= 0 &&
		action.pane_index < 8 &&
		typeof action.share === "number" &&
		Number.isFinite(action.share)
	) {
		return {
			op: "share",
			paneIndex: action.pane_index,
			share: Math.min(clamp01(action.share), MAX_KNOB_SHARE),
		};
	}
	return null;
}

/** 物理入力 1 件 → 論理操作（対応が無ければ null = 無視）。純 calculation */
export function mapControl(portName: string, event: FleetControlEvent): FleetOp | null {
	const device = deviceOf(portName);
	if (!device) return null;

	switch (device) {
		case "roto":
			// ROTO belongs to app-wide pin navigation and push-to-talk.
			return null;
		case "xtouch":
			// t は 1 本のスカラー — fader 1 番（index 0）だけが scrub を持つ
			if (event.type === "fader" && event.index === 0 && typeof event.value === "number") {
				return { op: "scrub", t: clamp01(event.value) };
			}
			if (event.type === "fader_touch" && event.index === 0) {
				return { op: "touch", source: "xtouch:fader0", pressed: event.pressed === true };
			}
			return null;
		case "lpd8":
			if (event.type === "knob" && typeof event.value === "number") {
				return {
					op: "share",
					paneIndex: event.index,
					share: Math.min(clamp01(event.value), MAX_KNOB_SHARE),
				};
			}
			// pad 1〜8 は sidebar の Lane ピン #1〜#8（doc 81）。gallery の Scene slot には写さない。
			return null;
	}
}
