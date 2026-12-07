export interface FleetControlEvent {
	type: string;
	index: number;
	value?: number;
	pressed?: boolean;
	velocity?: number;
}

export type ScriptAction =
	| { type: "select_pin"; slot: number }
	| { type: "step_lane"; delta: number }
	| { type: "select_lane"; address: string }
	| { type: "set_pane_share"; pane_index: number; share: number }
	| { type: "toggle_editor" }
	| { type: "step_editor_tab"; delta: number }
	| { type: "step_editor_bank"; delta: number }
	| { type: "set_editor_knob"; slot: number; value: number };

export function isEditorScriptAction(action: ScriptAction | undefined): boolean {
	return (
		action?.type === "toggle_editor" ||
		action?.type === "step_editor_tab" ||
		action?.type === "step_editor_bank" ||
		action?.type === "set_editor_knob"
	);
}

export interface FleetPayload {
	kind?: string;
	port_name?: string;
	event?: FleetControlEvent;
	action?: ScriptAction;
}

export type FleetOp =
	| { op: "share"; paneIndex: number; share: number }
	| { op: "touch"; source: string; pressed: boolean }
	| { op: "scrub"; t: number }
	| { op: "pad"; slot: number; pressed: boolean };

export type FleetDevice = "roto" | "xtouch" | "lpd8";

export function deviceOf(portName: string): FleetDevice | null {
	if (portName.includes("Roto")) return "roto";
	if (portName.includes("X-Touch")) return "xtouch";
	if (portName.includes("LPD8")) return "lpd8";
	return null;
}

const MAX_KNOB_SHARE = 0.95;

const clamp01 = (n: number): number => Math.min(1, Math.max(0, n));

export interface FleetFeedback {
	fader: number | null;
	pads: { index: number; filled: boolean; color?: number[] }[];
	active_lane?: string | null;
	currents?: { path: string; address: string }[];
	editor?: EditorFeedback;
}

export interface EditorFeedback {
	open: boolean;
	section: string | null;
	bank_index: number;
	bank_count: number;
	has_prev_bank: boolean;
	has_next_bank: boolean;
}

const PAD_COUNT = 8;

export function computeFeedback(opts: {
	transitionT: number | null;
	filledSlots: ReadonlySet<number>;
	touched: ReadonlySet<string>;
}): FleetFeedback {
	const fader =
		opts.transitionT != null && !opts.touched.has("xtouch:fader0")
			? clamp01(opts.transitionT)
			: null;
	const pads = Array.from({ length: PAD_COUNT }, (_, index) => ({
		index,
		filled: opts.filledSlots.has(index),
	}));
	return { fader, pads };
}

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

export function mapControl(portName: string, event: FleetControlEvent): FleetOp | null {
	const device = deviceOf(portName);
	if (!device) return null;

	switch (device) {
		case "roto":
			return null;
		case "xtouch":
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
			return null;
	}
}
