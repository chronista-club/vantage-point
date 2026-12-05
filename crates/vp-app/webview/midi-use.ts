import { isDeviceSupported } from "./midi-device-layout";
import { createMidiDeviceView, type MidiDeviceView } from "./midi-device-view";

/** daemon の `midi_service_status()` が返す 1 機材分の Luau スクリプト状態 */
export interface ScriptStatusSummary {
	gear_id: string;
	path: string;
	source: "user" | "builtin";
	error?: string | null;
}

/** Per-device use settings. The daemon owns the client and all MIDI I/O. */
export interface Device {
	gear_id: string;
	profile_id: string;
	name: string;
	present: boolean;
	phase: string;
	assignment: { client_id?: string | null; revision: number };
	lease?: { session_id: string } | null;
	error?: string | null;
}
export interface MidiUseStatus {
	enabled?: boolean;
	connected?: boolean;
	error?: string | null;
	request_error?: string;
	snapshot?: { sequence: number; session_id: string; gears: Device[] } | null;
	supported_gears?: string[];
	scripts?: ScriptStatusSummary[];
	scripts_dir?: string;
}
type Send = (payload: Record<string, unknown>) => void;
let root: HTMLElement | null = null;
let information: HTMLElement | null = null;
let tabs: HTMLElement | null = null;
let ports: HTMLElement | null = null;
let deviceView: MidiDeviceView | undefined;
let selected: string | null = null;
let send: Send = () => {};
let status: MidiUseStatus = {};
let statusSignature = "";
let confirmation: Device | null = null;
let failure = "";
let pending = false;
let sentAt = 0;
let timer: ReturnType<typeof setInterval> | undefined;
function request(payload: Record<string, unknown>) {
	pending = true;
	sentAt = Date.now();
	send(payload);
}
export function mountMidiUse(
	before: Element,
	sender: Send = (payload) => {
		window.ipc?.postMessage(JSON.stringify({ t: "midi:use", payload }));
	},
): void {
	if (root?.isConnected) return;
	if (timer) clearInterval(timer);
	deviceView?.dispose();
	root = document.createElement("section");
	root.className = "midi-use-settings";
	before.before(root);
	const top = document.createElement("div");
	top.dataset.deviceArea = "top";
	const middle = document.createElement("div");
	middle.dataset.deviceArea = "middle";
	middle.id = "midi-device-panel";
	middle.setAttribute("role", "tabpanel");
	const bottom = document.createElement("div");
	bottom.dataset.deviceArea = "bottom";
	information = document.createElement("div");
	information.className = "midi-use-information";
	deviceView = createMidiDeviceView(selectDevice);
	middle.append(deviceView.element);
	tabs = document.createElement("div");
	tabs.className = "midi-device-tabs";
	tabs.setAttribute("role", "tablist");
	tabs.setAttribute("aria-label", "表示する機材");
	ports = before as HTMLElement;
	bottom.append(tabs, information, before);
	root.append(top, middle, bottom);
	selected = null;
	send = sender;
	status = {};
	statusSignature = "";
	confirmation = null;
	failure = "";
	pending = false;
	draw();
	request({});
	timer = setInterval(() => {
		if (!root?.isConnected) {
			deviceView?.dispose();
			deviceView = undefined;
			clearInterval(timer);
			timer = undefined;
			return;
		}
		if (!pending || Date.now() - sentAt > 12000) request({});
	}, 1000);
}
export function renderMidiUse(next: MidiUseStatus): void {
	pending = false;
	if (next.request_error) failure = next.request_error;
	else {
		const comparable = (value: MidiUseStatus) =>
			JSON.stringify({
				...value,
				snapshot: value.snapshot
					? { ...value.snapshot, sequence: 0 }
					: value.snapshot,
			});
		const signature = comparable(next);
		if (statusSignature === signature) return;
		statusSignature = signature;
		status = next;
	}
	draw();
}
function element<K extends keyof HTMLElementTagNameMap>(
	tag: K,
	text = "",
): HTMLElementTagNameMap[K] {
	const node = document.createElement(tag);
	node.textContent = text;
	return node;
}
function stateLabel(device: Device): string {
	if (device.error) return `接続エラー: ${device.error}`;
	if (!status.connected) return "状態未確認（サービス未接続）";
	if (device.phase === "releasing") return "切り替え中…";
	if (!device.present)
		return device.assignment.client_id === "vp"
			? "使用 ON・未接続（接続すると再開）"
			: "未接続";
	if (!isDeviceSupported(device, status)) return "VP の操作割り当て未対応";
	if (!status.enabled && device.assignment.client_id === "vp")
		return "全体 OFF・使用設定は保持";
	if (
		device.phase === "active" &&
		device.lease?.session_id === status.snapshot?.session_id
	)
		return "VP で使用中";
	return device.assignment.client_id
		? `${device.assignment.client_id} に割り当て済み`
		: "使用 OFF";
}
function change(device: Device, enabled: boolean, takeover = false) {
	confirmation = null;
	failure = "";
	request({
		set: {
			gear_id: device.gear_id,
			enabled,
			expected_revision: device.assignment.revision,
			takeover,
		},
	});
	draw();
}
function draw() {
	const root = information;
	if (!root) return;
	root.replaceChildren();
	const focusedTab = tabs?.contains(document.activeElement)
		? (document.activeElement as HTMLElement).dataset.midiTab : undefined;
	tabs?.replaceChildren();
	for (const [id, name] of [["", "全体"], ...(status.snapshot?.gears ?? []).map(d => [d.gear_id, d.name])]) {
		const tab = element("button", name);
		tab.type = "button";
		tab.id = `midi-tab-${encodeURIComponent(id)}`;
		tab.dataset.midiTab = id;
		tab.setAttribute("role", "tab");
		tab.setAttribute("aria-controls", "midi-device-panel");
		tab.onclick = () => selectDevice(id || null);
		tab.onkeydown = event => {
			const buttons = Array.from(tabs!.querySelectorAll<HTMLButtonElement>("button"));
			const index = buttons.indexOf(tab);
			const next = event.key === "Home" ? 0 : event.key === "End" ? buttons.length - 1
				: event.key === "ArrowRight" ? (index + 1) % buttons.length
				: event.key === "ArrowLeft" ? (index + buttons.length - 1) % buttons.length : -1;
			if (next < 0) return;
			event.preventDefault();
			buttons[next].click();
			buttons[next].focus();
		};
		tabs?.append(tab);
	}
	const css = element(
		"style",
		`.midi-use-settings{min-width:0}.midi-device-tabs{display:flex;gap:4px;overflow-x:auto;border-bottom:1px solid #ffffff24}.midi-device-tabs button{flex-shrink:0;padding:10px 14px;border:0;border-bottom:2px solid transparent;background:none;color:inherit;font:inherit;cursor:pointer}.midi-device-tabs button[aria-selected=true]{color:#81e6d9;border-bottom-color:#81e6d9;background:#81e6d90a}.midi-device-tabs button:focus-visible{outline:2px solid #81e6d9;outline-offset:-3px}.midi-use-row[hidden]{display:none}.midi-use-information{padding:14px 0}.midi-use-settings h3{margin:0 0 12px;font:inherit;font-weight:600}.midi-use-settings p{font-size:12px;opacity:.8;margin:8px 0}.midi-use-row{display:flex;gap:16px;align-items:center;padding:10px 8px;border-bottom:1px solid #ffffff18;border-left:2px solid transparent}.midi-use-row[data-selected=true]{border-left-color:#81e6d9;background:#81e6d911}.midi-use-row label{margin-left:auto;display:flex;gap:8px;align-items:center;min-height:36px;cursor:pointer}.midi-use-master{display:flex;align-items:center;gap:12px}.midi-use-master button{font:inherit;color:inherit;padding:8px 14px;border:1px solid #809bbd;border-radius:6px;background:#45648b55;cursor:pointer}.midi-use-master button:disabled{opacity:.5;cursor:wait}.midi-use-row input{width:18px;height:18px;accent-color:#80b9e8}.midi-use-row label:has(input:disabled){opacity:.4;cursor:not-allowed}.devices-port-details summary{cursor:pointer;padding:8px 0;opacity:.7}.midi-use-name{min-width:0;overflow-wrap:anywhere}.midi-use-name button{font:inherit;color:inherit;background:none;border:0;padding:0;text-align:left;cursor:pointer}.midi-use-name button:focus-visible{outline:2px solid #81e6d9;outline-offset:3px}.midi-use-caption{display:block;font-size:12px;opacity:.7;margin-top:4px}.midi-use-confirm{padding:12px;background:#8a66152b;border-radius:6px;margin:12px 0}.midi-use-confirm button{margin-right:8px}.midi-use-error{color:#eda47c}
		.midi-device-viewport{position:relative;height:clamp(260px,48vh,520px);overflow:hidden;background:#141b22;border-radius:6px;isolation:isolate}.midi-device-viewport canvas{display:block;width:100%;height:100%;touch-action:none}.midi-device-labels{position:absolute;inset:0;pointer-events:none}.midi-device-labels button{position:absolute;transform:translate(-50%,-50%);max-width:160px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;pointer-events:auto;background:#141b22dc;color:#c6d4df;border:1px solid #44515b;border-radius:4px;padding:4px 7px;font:inherit;font-size:11px;cursor:pointer}.midi-device-labels button[aria-pressed=true]{border-color:#81e6d9;color:#b9f6e8}.midi-device-toolbar{display:flex;align-items:center;justify-content:space-between;gap:8px;padding:8px 0;font-size:11px;color:var(--text-secondary,#a1adb8)}.midi-device-toolbar button{flex-shrink:0;font:inherit;color:inherit;background:none;border:1px solid var(--border-subtle,#454545);border-radius:4px;padding:4px 8px;cursor:pointer}.midi-device-notice{position:absolute;inset:45% 16px auto;text-align:center;pointer-events:none}.midi-device-notice:empty{display:none}`,
	);
	root.append(css, element("h3", "このアプリで使う MIDI 機材"));
	const master = element("div");
	master.className = "midi-use-master";
	const toggle = element("button", status.enabled ? "MIDI を停止する" : "MIDI を有効にする");
	toggle.type = "button";
	toggle.disabled = status.enabled === undefined;
	toggle.dataset.midiMaster = "";
	toggle.onclick = () => {
		failure = "";
		request({ master_enabled: !status.enabled });
	};
	master.append(
		toggle,
		document.createTextNode(
			status.enabled ? "全体 ON" : "全体 OFF",
		),
	);
	root.append(master);
	root.append(
		element(
			"p",
			status.enabled
				? "使う機材の「使用」を ON にしてください。別アプリから切り替えるときは確認します。"
				: "機材の「使用」を操作するには、先に MIDI を有効にしてください。",
		),
	);
	if (!status.connected)
		root.append(
			element("p", status.error || "MIDI サービスに接続していません"),
		);
	if (failure) {
		const error = element("p", failure);
		error.className = "midi-use-error";
		root.append(error);
	}
	if (confirmation) {
		const d = confirmation;
		const box = element("div");
		box.className = "midi-use-confirm";
		box.append(
			element(
				"p",
				`${d.name} は ${d.assignment.client_id} に割り当て済みです。VP に切り替えますか？`,
			),
		);
		const confirm = element("button", "VP に切り替える");
		confirm.dataset.midiConfirm = "";
		confirm.onclick = () => change(d, true, true);
		const cancel = element("button", "キャンセル");
		cancel.onclick = () => {
			confirmation = null;
			draw();
		};
		box.append(confirm, cancel);
		root.append(box);
	}
	for (const d of status.snapshot?.gears ?? []) {
		const row = element("div");
		row.className = "midi-use-row";
		row.dataset.midiRow = d.gear_id;
		row.onclick = (event) => {
			if (!(event.target as Element).closest("input,label")) selectDevice(d.gear_id);
		};
		const name = element("div");
		name.className = "midi-use-name";
		const select = element("button", d.name);
		select.type = "button";
		select.dataset.midiSelect = d.gear_id;
		name.append(select);
		const detail = element("span", stateLabel(d));
		const script = status.scripts?.find(
			(s) => s.gear_id === d.gear_id || s.gear_id === d.profile_id,
		);
		if (script) {
			if (script.error) {
				const errSpan = element("span", ` · Luau エラー: ${script.error}`);
				errSpan.className = "midi-use-error";
				detail.append(errSpan);
			} else if (script.source === "user") {
				detail.append(` · Luau スクリプト適用中 (${script.path})`);
			} else {
				detail.append(" · Luau スクリプト適用中 (builtin)");
			}
		}
		detail.className = "midi-use-caption";
		name.append(detail);
		const label = element("label");
		const input = element("input");
		input.type = "checkbox";
		input.checked = d.assignment.client_id === "vp";
		input.dataset.midiDevice = d.gear_id;
		input.setAttribute("aria-label", `${d.name} を VP で使用`);
		input.disabled =
			!status.enabled ||
			!status.connected ||
			!isDeviceSupported(d, status) ||
			d.phase === "releasing";
		input.onchange = () => {
			if (
				input.checked &&
				d.assignment.client_id &&
				d.assignment.client_id !== "vp"
			) {
				confirmation = d;
				draw();
			} else change(d, input.checked);
		};
		label.append(input, document.createTextNode("使用"));
		row.append(name, label);
		root.append(row);
	}
	deviceView?.update(status);
	selectDevice(selected);
	if (focusedTab !== undefined) {
		const buttons = Array.from(tabs?.querySelectorAll<HTMLButtonElement>("button") ?? []);
		(buttons.find(t => t.dataset.midiTab === focusedTab) ?? buttons[0])?.focus();
	}
}

function selectDevice(id: string | null): void {
	const next = status.snapshot?.gears.some((d) => d.gear_id === id) ? id : null;
	if (selected !== next && confirmation) {
		confirmation = null;
		information?.querySelector(".midi-use-confirm")?.remove();
	}
	selected = next;
	for (const tab of tabs?.querySelectorAll<HTMLButtonElement>("[data-midi-tab]") ?? []) {
		const active = (tab.dataset.midiTab || null) === selected;
		tab.setAttribute("aria-selected", String(active));
		tab.tabIndex = active ? 0 : -1;
		if (active) root?.querySelector('[role="tabpanel"]')?.setAttribute("aria-labelledby", tab.id);
	}
	if (ports) ports.hidden = selected !== null;
	for (const row of root?.querySelectorAll<HTMLElement>("[data-midi-row]") ?? []) {
		const active = row.dataset.midiRow === selected;
		row.dataset.selected = String(active);
		row.hidden = selected !== null && !active;
		row.querySelector("[data-midi-select]")?.setAttribute("aria-pressed", String(active));
	}
	deviceView?.select(selected);
}
