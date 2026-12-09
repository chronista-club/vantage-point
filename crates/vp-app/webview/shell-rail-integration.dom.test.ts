import { testPath } from './test-utils/paths'
import { afterEach, beforeAll, describe, expect, it } from "vitest";
import { build } from "esbuild";
import { solidTestPlugin as solidPlugin, callDom, flushDom, evalDom, clickDom, dispatchDom } from './test-utils/solid'
import { Window } from "happy-dom";
import { fileURLToPath } from "node:url";

type Probe = Window & {
	vpSettings: { handleResult(s: unknown): void };
	runCaptureMode(): void;
	runNewSub(): void;
	sent: { t: string }[];
	selectLane(addr: string): void;
	setAwaiting(addr: string): void;
	setProcesses(procs: { path: string; name: string; state?: string; expanded: boolean }[]): void;
	push(patch: Record<string, unknown>): void;
	selectDevices(): void;
	emitDevicesClose(): void;
	SHELL_RAILS: { id: string; label: string; order: number; anchor: string }[];
};

let bundle: string;
const windows: Window[] = [];

beforeAll(async () => {
	const result = await build({
		stdin: {
			contents: `
        import { render } from '@solidjs/web';
        import { createComponent } from 'solid-js';
        import { Shell } from './src/sidebar/Shell';
        import { applySidebarState, emptyState } from './src/sidebar/store';
        import { runCaptureMode, runNewSub } from './src/sidebar/actions/handlers';
        import { SHELL_RAILS } from './src/sidebar/route';
        import { emitDevicesClose } from './devices-bridge';
        window.SHELL_RAILS = SHELL_RAILS;
        window.emitDevicesClose = emitDevicesClose;
        window.runCaptureMode = runCaptureMode;
        window.runNewSub = runNewSub;
        window.sent = [];
        window.ipc = { postMessage: m => window.sent.push(JSON.parse(m)) };
        const base = (addr, awaiting) => ({ ...emptyState(),
          processes: [
            { path: '/vp', name: 'vantage-point', state: 'running', expanded: true },
            { path: '/creo', name: 'creo', state: 'running', expanded: false },
          ],
          lanes_by_repo: { '/vp': [
            { address: { repo: 'vp', name: 'lead', key: 'vp/lane/lead' }, sessions: { sessions: [] } },
          ] },
          awaiting_input: awaiting ? { [awaiting]: true } : {},
          active_lane_address: addr });
        window.selectLane = addr => applySidebarState(base(addr, null));
        window.setAwaiting = addr => applySidebarState(base('vp/lane/lead', addr));
        window.setProcesses = procs => applySidebarState({ ...base('vp/lane/lead', null), processes: procs });
        window.push = patch => applySidebarState({ ...base('vp/lane/lead', null), ...patch });
        // Rust の devices:select は active lane を消して devices_active を立てる（sidebar_ipc.rs）。
        window.selectDevices = () => window.push({ active_lane_address: null, devices_active: true });
        window.selectLane('vp/lane/lead');
        render(() => createComponent(Shell, {}), document.getElementById('sidebar-root'));
      `,
			resolveDir: testPath(import.meta.url),
			loader: "tsx",
		},
		bundle: true,
		write: false,
		format: "iife",
		platform: "browser",
		preserveSymlinks: true,
		plugins: [solidPlugin()],
		define: { "process.env.NODE_ENV": '"production"' },
	});
	bundle = result.outputFiles[0].text;
});

function fixture(): Probe {
	const win = new Window({
		settings: {
			enableJavaScriptEvaluation: true,
			suppressInsecureJavaScriptEnvironmentWarning: true,
		},
	}) as unknown as Probe;
	windows.push(win);
	win.document.body.innerHTML =
		'<div id="app-shell"><div id="sidebar-root" data-region="leftEdge"></div>' +
		'<div id="host" data-region="center"><div id="work"></div></div></div>';
	evalDom(win, bundle);
	return win;
}

afterEach(async () => {
	for (const win of windows.splice(0)) await win.happyDOM.abort();
});

const q = (win: Probe, sel: string) => win.document.querySelector(sel) as unknown as HTMLElement | null;
const click = (win: Probe, rail: string) => clickDom(q(win, `button[data-rail="${rail}"]`)!);
const current = (win: Probe) =>
	q(win, 'button[data-rail][aria-current="page"]')?.getAttribute("data-rail") ?? null;
const shown = (win: Probe) =>
	Array.from(win.document.querySelectorAll("[data-peek]"))
		.filter((el) => !el.hasAttribute("hidden"))
		.map((el) => el.getAttribute("data-peek"));

describe("rail registry（doc 87 §8.2）— 本物の Shell の列は SHELL_RAILS と 1:1", () => {
	it("列の icon は表の order 順で、各 rail は自分の起点に label 付きで居る", () => {
		const win = fixture();
		const rails = [...win.SHELL_RAILS].sort((a, b) => a.order - b.order);
		const buttons = Array.from(win.document.querySelectorAll("nav[aria-label=\"Rail\"] button[data-rail]"));
		expect(buttons.map((b) => b.getAttribute("data-rail"))).toEqual(rails.map((r) => r.id));
		for (const r of rails) {
			const btn = q(win, `nav[aria-label="Rail"] .anchor-${r.anchor} button[data-rail="${r.id}"]`);
			expect(btn, `${r.id} が ${r.anchor} 起点に無い`).not.toBeNull();
			expect(btn!.getAttribute("aria-label")).toBe(r.label);
		}
	});

	it("peek は表の rail ごとに 1 枚（keepPeeksMounted — 選択外は hidden で残る）", () => {
		const win = fixture();
		expect(
			Array.from(win.document.querySelectorAll("[data-peek]")).map((el) => el.getAttribute("data-peek")),
		).toEqual([...win.SHELL_RAILS].sort((a, b) => a.order - b.order).map((r) => r.id));
	});
});

describe("開発 Scene — Lanes / Actions", () => {
	it("起動直後は Lanes が選ばれ、peek に名簿、route に active lane が載る", () => {
		const win = fixture();
		expect(current(win)).toBe("lanes");
		expect(shown(win)).toEqual(["lanes"]);
		expect(q(win, '[data-peek="lanes"] .vp-sidebar-list')).not.toBeNull();
		const shell = q(win, "#app-shell")!;
		expect(shell.dataset.route).toBe("/lanes/vp/lane/lead");
		expect(shell.dataset.scene).toBe("dev");
	});

	it("Actions を押すと peek が ACTIONS に替わり、名簿は mount されたまま隠れる", () => {
		const win = fixture();
		const roster = q(win, ".vp-sidebar-list");
		click(win, "actions");
		expect(current(win)).toBe("actions");
		expect(shown(win)).toEqual(["actions"]);
		expect(q(win, '[data-peek="actions"] .vp-act-buckets')).not.toBeNull();
		expect(q(win, ".vp-sidebar-list")).toBe(roster);
		expect(q(win, "#app-shell")!.dataset.route).toBe("/actions");
	});

	it("machine 帯はどの rail でも peek の下端に居る", () => {
		const win = fixture();
		const strip = q(win, "[data-expanded] > .vp-machine-strip");
		expect(strip).not.toBeNull();
		click(win, "actions");
		expect(q(win, "[data-expanded] > .vp-machine-strip")).toBe(strip);
		// Devices は Lrail の下段へ移った — 足元の計器盤には入口を残さない。
		expect(q(win, ".vp-machine-strip .vp-agent-row")).toBeNull();
	});

	it("旧 sidebar 下部の ⚙ 行は無い（rail の歯車が入口）", () => {
		const win = fixture();
		expect(q(win, ".vp-settings-entry")).toBeNull();
		expect(q(win, '.anchor-bottom button[data-rail="settings"]')).not.toBeNull();
	});
});

describe("設定 Scene（doc 87 §3）", () => {
	it("歯車 → center に設定面、rail は Settings、戻ると直前の開発 route", () => {
		const win = fixture();
		click(win, "actions");
		click(win, "settings");
		expect(current(win)).toBe("settings");
		expect(q(win, "#app-shell")!.dataset.scene).toBe("settings");
		expect(q(win, "#host .vp-settings-panel")).not.toBeNull();
		expect(win.sent.filter((m) => m.t === "settings:fetch")).toHaveLength(1);
		expect(shown(win)).toEqual(["settings"]);
		dispatchDom(win.document, new win.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
		expect(q(win, ".vp-settings-panel")).toBeNull();
		expect(current(win)).toBe("actions");
		expect(q(win, "#app-shell")!.dataset.scene).toBe("dev");
	});

	it("設定の peek は項目の索引。押すと route に section が載る", () => {
		const win = fixture();
		click(win, "settings");
		const items = Array.from(
			win.document.querySelectorAll('[data-peek="settings"] [data-setting-link]'),
		) as unknown as HTMLElement[];
		expect(items.length).toBeGreaterThan(0);
		clickDom(items[1]);
		expect(q(win, "#app-shell")!.dataset.route).toBe(
			`/settings/${items[1].getAttribute("data-setting-link")}`,
		);
		expect(items[1].getAttribute("aria-current")).toBe("page");
	});

	it("索引の同じ項目をもう一度押しても、その行へ寄せ直す（手で scroll して離れた後の戻り道）", () => {
		const win = fixture();
		const calls: string[] = [];
		(win as unknown as { HTMLElement: { prototype: { scrollIntoView(): void } } }).HTMLElement.prototype.scrollIntoView =
			function (this: { dataset: { setting?: string } }) {
				if (this.dataset?.setting) calls.push(this.dataset.setting);
			};
		click(win, "settings");
		callDom(win, () => win.vpSettings.handleResult({ developerMode: false, developerModeLocked: false, defaultRepoRoot: "", resolvedRepoRoot: "/repos", daemonReachable: true, logLevel: "", idleTimeoutMinutes: 5, defaultAgent: "", defaultModel: "", defaultAgentTakesModel: true }));
		const item = q(win, '[data-setting-link="update"]')!;
		const count = () => calls.filter((id) => id === "update").length;
		clickDom(item);
		const first = count();
		expect(first).toBeGreaterThan(0);
		clickDom(item);
		expect(count()).toBeGreaterThan(first);
	});

	it("設定中に lane を選ぶと設定を抜けてその lane へ", () => {
		const win = fixture();
		click(win, "settings");
		callDom(win, () => win.selectLane("vp/lane/other"));
		expect(q(win, ".vp-settings-panel")).toBeNull();
		expect(current(win)).toBe("lanes");
		expect(q(win, "#app-shell")!.dataset.route).toBe("/lanes/vp/lane/other");
	});
});

describe("Devices rail（下段 = ユーザツール）", () => {
	const ipc = (win: Probe, t: string) => win.sent.filter((m) => m.t === t);
	const route = (win: Probe) => q(win, "#app-shell")!.dataset.route;
	const LEAD = { t: "lane:select", path: "/vp", address: "vp/lane/lead" };

	it("上段は Lanes → World、下段は Actions → Devices → 設定 の順", () => {
		const win = fixture();
		const ids = (sel: string) =>
			Array.from(win.document.querySelectorAll(sel)).map((b) => b.getAttribute("data-rail"));
		expect(ids('nav[aria-label="Rail"] .anchor-top button[data-rail]')).toEqual(["lanes", "world"]);
		expect(ids('nav[aria-label="Rail"] .anchor-bottom button[data-rail]')).toEqual([
			"actions",
			"devices",
			"settings",
		]);
	});

	it("Devices を押すと /devices、devices:select を 1 回送り、peek に機材の索引", () => {
		const win = fixture();
		click(win, "devices");
		expect(current(win)).toBe("devices");
		expect(route(win)).toBe("/devices");
		expect(shown(win)).toEqual(["devices"]);
		expect(ipc(win, "devices:select")).toHaveLength(1);
		expect(q(win, '[data-peek="devices"] .vp-sidebar-header')).not.toBeNull();
	});

	it("Devices 中にもう一度押すと peek の開閉だけ（devices:select を重ねない）", () => {
		const win = fixture();
		click(win, "devices");
		callDom(win, () => win.selectDevices());
		win.sent.length = 0;
		click(win, "devices");
		expect(q(win, "#sidebar-root")!.classList.contains("slim")).toBe(true);
		expect(route(win)).toBe("/devices");
		click(win, "devices");
		expect(q(win, "#sidebar-root")!.classList.contains("slim")).toBe(false);
		expect(win.sent).toEqual([]);
	});

	it("⚠️ 外部（初期 state 等）から devices_active が来ても /devices に揃う", () => {
		const win = fixture();
		callDom(win, () => win.selectDevices());
		expect(current(win)).toBe("devices");
		expect(route(win)).toBe("/devices");
		expect(ipc(win, "devices:select")).toHaveLength(0);
	});

	it("導線 A: Devices 中に Lanes を押すと、戻る lane へ lane:select を送り route も lane へ", () => {
		const win = fixture();
		click(win, "devices");
		callDom(win, () => win.selectDevices());
		win.sent.length = 0;
		click(win, "lanes");
		expect(win.sent).toContainEqual(LEAD);
		expect(route(win)).toBe("/lanes/vp/lane/lead");
		// Rust の返り（devices_active が解け、lane が active に戻る）でも route は動かない。
		callDom(win, () => win.selectLane("vp/lane/lead"));
		expect(route(win)).toBe("/lanes/vp/lane/lead");
		expect(q(win, "#sidebar-root")!.classList.contains("slim")).toBe(false);
	});

	it("導線 A: Actions を経由して Devices に来ても、戻る lane は Devices 直前の lane", () => {
		const win = fixture();
		click(win, "actions");
		click(win, "devices");
		callDom(win, () => win.selectDevices());
		win.sent.length = 0;
		click(win, "lanes");
		expect(win.sent).toContainEqual(LEAD);
		expect(route(win)).toBe("/lanes/vp/lane/lead");
	});

	it("導線 A: 戻る lane が無ければ devices:close で Devices を閉じて /lanes", () => {
		const win = fixture();
		click(win, "devices");
		callDom(win, () => win.push({ lanes_by_repo: {}, active_lane_address: null, devices_active: true }));
		win.sent.length = 0;
		click(win, "lanes");
		expect(win.sent).toEqual([{ t: "devices:close" }]);
		expect(route(win)).toBe("/lanes");
	});

	it("導線 B: ✕（vp:devices-close）で戻り先の lane へ。Rust にも lane:select を送る", () => {
		const win = fixture();
		click(win, "devices");
		callDom(win, () => win.selectDevices());
		win.sent.length = 0;
		callDom(win, () => win.emitDevicesClose());
		expect(win.sent).toEqual([LEAD]);
		expect(current(win)).toBe("lanes");
		expect(route(win)).toBe("/lanes/vp/lane/lead");
	});

	it("導線 B: Actions から来た Devices の ✕ は Actions に戻り、Main Canvas は lane に戻す", () => {
		const win = fixture();
		click(win, "actions");
		click(win, "devices");
		callDom(win, () => win.selectDevices());
		win.sent.length = 0;
		callDom(win, () => win.emitDevicesClose());
		expect(win.sent).toEqual([LEAD]);
		expect(route(win)).toBe("/actions");
		callDom(win, () => win.selectLane("vp/lane/lead"));
		expect(route(win)).toBe("/actions");
	});

	it("✕ は Devices を開いていない時は何も送らない（scene の切替で出た Devices pane）", () => {
		const win = fixture();
		callDom(win, () => win.emitDevicesClose());
		expect(win.sent).toEqual([]);
		expect(route(win)).toBe("/lanes/vp/lane/lead");
	});

	it("Devices 中に Actions を押しても Main Canvas は Devices のまま（lane:select / devices:close を送らない）", () => {
		const win = fixture();
		click(win, "devices");
		callDom(win, () => win.selectDevices());
		win.sent.length = 0;
		click(win, "actions");
		expect(route(win)).toBe("/actions");
		expect(win.sent).toEqual([]);
	});

	it("Devices から設定を開いて閉じると Devices に戻る", () => {
		const win = fixture();
		click(win, "devices");
		callDom(win, () => win.selectDevices());
		click(win, "settings");
		expect(current(win)).toBe("settings");
		dispatchDom(win.document, new win.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
		expect(current(win)).toBe("devices");
		expect(route(win)).toBe("/devices");
	});

	it("peek は Gear の名前と状態を一望し、行を押すと Devices pane の該当行へ寄せる", () => {
		const win = fixture();
		const list = win.document.createElement("div");
		list.id = "device-list";
		list.innerHTML = '<div data-midi-row="nk2"></div><div data-midi-row="lp"></div>';
		win.document.body.appendChild(list);
		const calls: string[] = [];
		(win as unknown as { HTMLElement: { prototype: { scrollIntoView(o?: unknown): void } } }).HTMLElement.prototype.scrollIntoView =
			function (this: { getAttribute(n: string): string | null }, opts?: unknown) {
				const id = this.getAttribute("data-midi-row");
				if (id) calls.push(`${id}:${JSON.stringify(opts)}`);
			};
		callDom(win, () =>
			win.push({
				devices: [
					{ gear_id: "nk2", name: "nanoKONTROL2", present: true, held: true },
					{ gear_id: "lp", name: "Launchpad", present: true, held: false },
					{ gear_id: "old", name: "Old Synth", present: false, held: false },
				],
			}),
		);
		click(win, "devices");
		const rows = Array.from(win.document.querySelectorAll('[data-peek="devices"] [data-gear]'));
		expect(rows.map((r) => r.getAttribute("data-gear"))).toEqual(["nk2", "lp", "old"]);
		expect(rows.map((r) => r.querySelector(".vp-gear-name")?.textContent)).toEqual([
			"nanoKONTROL2",
			"Launchpad",
			"Old Synth",
		]);
		expect(rows.map((r) => r.getAttribute("data-gear-state"))).toEqual(["held", "present", "absent"]);
		clickDom(rows[1] as unknown as HTMLElement);
		expect(calls).toEqual(['lp:{"block":"nearest"}']);
	});

	it("Gear が 0 件なら静かな空状態", () => {
		const win = fixture();
		click(win, "devices");
		expect(q(win, '[data-peek="devices"] [data-gear]')).toBeNull();
		expect(q(win, '[data-peek="devices"] .vp-sidebar-empty')).not.toBeNull();
	});
});

describe("slim（peek を畳む）", () => {
	it("選択中の rail を押すと slim、もう一度押すと full", () => {
		const win = fixture();
		click(win, "lanes");
		expect(q(win, "#sidebar-root")!.classList.contains("slim")).toBe(true);
		expect(q(win, "[data-expanded]")!.getAttribute("data-expanded")).toBe("false");
		expect(current(win)).toBe("lanes");
		click(win, "lanes");
		expect(q(win, "#sidebar-root")!.classList.contains("slim")).toBe(false);
		expect(shown(win)).toEqual(["lanes"]);
	});

	it("slim では列の中央に repo badge、下端に daemon dot（旧 slim 帯と同じ監視の形）", () => {
		const win = fixture();
		click(win, "lanes");
		const badges = win.document.querySelectorAll(
			'nav[aria-label="Rail"] .anchor-center .vp-slim-badge',
		);
		expect(Array.from(badges).map((b) => b.textContent)).toEqual(["V", "C"]);
		expect(q(win, 'nav[aria-label="Rail"] .anchor-bottom .vp-slim-foot')).not.toBeNull();
	});

	it("PAUSED（stopped / error / state 未設定）の非稼働 repo は slim の .vp-slim-badge に出ない", () => {
		const win = fixture();
		callDom(win, () =>
			win.setProcesses([
				{ path: "/alpha", name: "alpha", state: "running", expanded: true },
				{ path: "/paused", name: "paused", state: "stopped", expanded: false },
				{ path: "/boot", name: "boot", state: "starting", expanded: false },
				{ path: "/broken", name: "broken", state: "error", expanded: false },
				{ path: "/closing", name: "closing", state: "stopping", expanded: false },
				{ path: "/unknown", name: "unknown", expanded: false },
			]),
		);
		click(win, "lanes");
		const badges = Array.from(
			win.document.querySelectorAll('nav[aria-label="Rail"] .anchor-center .vp-slim-badge'),
		);
		expect(badges.map((b) => b.getAttribute("title"))).toEqual(["alpha", "boot", "closing"]);
		expect(badges.map((b) => b.textContent)).toEqual(["A", "B", "C"]);

		callDom(win, () =>
			win.setProcesses([
				{ path: "/paused", name: "paused", state: "stopped", expanded: false },
			]),
		);
		expect(
			win.document.querySelectorAll('nav[aria-label="Rail"] .anchor-center .vp-slim-badge'),
		).toHaveLength(0);
	});

	it("full では badge 列を出さない（名簿と二重にしない）", () => {
		const win = fixture();
		expect(q(win, ".vp-slim-badge")).toBeNull();
	});

	it("slim の badge を押すと Lanes の peek を開いて戻る", () => {
		const win = fixture();
		click(win, "actions");
		click(win, "actions");
		expect(q(win, "#sidebar-root")!.classList.contains("slim")).toBe(true);
		clickDom((win.document.querySelectorAll(".vp-slim-badge")[0] as unknown as HTMLElement));
		expect(q(win, "#sidebar-root")!.classList.contains("slim")).toBe(false);
		expect(current(win)).toBe("lanes");
	});

	it("別の rail を slim で押すと、その rail で peek が開く", () => {
		const win = fixture();
		click(win, "lanes");
		click(win, "actions");
		expect(q(win, "#sidebar-root")!.classList.contains("slim")).toBe(false);
		expect(shown(win)).toEqual(["actions"]);
	});
});

describe("選択行への追随（mako 2026-11-06「サイドバーも、表示されるように追随する」）", () => {
	it("⚠️ Actions を見ている間に選んだ lane へ、Lanes に戻った時に寄せる", () => {
		const win = fixture();
		const calls: string[] = [];
		(win as unknown as { HTMLElement: { prototype: { scrollIntoView(): void } } }).HTMLElement.prototype.scrollIntoView =
			function (this: { getAttribute(n: string): string | null }) {
				const addr = this.getAttribute("data-address");
				if (addr) calls.push(addr);
			};
		click(win, "actions");
		callDom(win, () => win.selectLane("vp/lane/lead"));
		calls.length = 0;
		click(win, "lanes");
		expect(calls).toContain("vp/lane/lead");
	});
});

describe("Lanes rail の用事 dot", () => {
	it("input 待ちの lane が在る間だけ Lanes の icon に dot が付く", () => {
		const win = fixture();
		expect(q(win, 'button[data-rail="lanes"] .vp-rail-flag')).toBeNull();
		callDom(win, () => win.setAwaiting("vp/lane/lead"));
		expect(q(win, 'button[data-rail="lanes"] .vp-rail-flag')).not.toBeNull();
	});
});

describe("directive が rail に追随する", () => {
	// body から撃つ — window の capture 段と document の bubble 段（SettingsPanel の Esc）の両方を通すため。
	const key = (win: Probe, k: string) =>
		dispatchDom(win.document.body, new win.KeyboardEvent("keydown", { key: k, bubbles: true }));

	it("`b`（ACTIONS capture）は Actions の peek を開き、取り消すと元の rail と形に戻る", () => {
		const win = fixture();
		click(win, "lanes");
		callDom(win, () => win.runCaptureMode());
		expect(current(win)).toBe("actions");
		expect(shown(win)).toEqual(["actions"]);
		expect(q(win, "#sidebar-root")!.classList.contains("slim")).toBe(false);
		key(win, "Escape");
		expect(current(win)).toBe("lanes");
		expect(q(win, "#app-shell")!.dataset.route).toBe("/lanes/vp/lane/lead");
		expect(q(win, "#sidebar-root")!.classList.contains("slim")).toBe(true);
	});

	it("`b` で区画を選んだら Actions に留まる（これから打ち込むので畳まない）", () => {
		const win = fixture();
		callDom(win, () => win.runCaptureMode());
		key(win, "1");
		expect(current(win)).toBe("actions");
		expect(shown(win)).toEqual(["actions"]);
	});

	it("`b` を設定から打つと設定を抜け、取り消すと設定に戻る", () => {
		const win = fixture();
		click(win, "settings");
		callDom(win, () => win.runCaptureMode());
		expect(current(win)).toBe("actions");
		expect(q(win, ".vp-settings-panel")).toBeNull();
		key(win, "Escape");
		expect(current(win)).toBe("settings");
		expect(q(win, "#host .vp-settings-panel")).not.toBeNull();
	});

	it("⚠️ capture 中に user が別の rail へ移ったら、取り消し（timeout / Esc）で巻き戻さない", () => {
		const win = fixture();
		callDom(win, () => win.runCaptureMode());
		click(win, "settings");
		key(win, "Escape");
		expect(current(win)).toBe("settings");
		expect(q(win, "#host .vp-settings-panel")).not.toBeNull();
	});

	it("⚠️ 設定から capture に入り、その間に lane を選んで取り消すと、設定ではなくその lane へ", () => {
		const win = fixture();
		click(win, "settings");
		callDom(win, () => win.runCaptureMode());
		callDom(win, () => win.selectLane("vp/lane/other"));
		key(win, "Escape");
		expect(current(win)).toBe("lanes");
		expect(q(win, ".vp-settings-panel")).toBeNull();
		expect(q(win, "#app-shell")!.dataset.route).toBe("/lanes/vp/lane/other");
	});

	it("Lanes から capture に入り、その間に lane を選んで取り消すと、route は今の lane", () => {
		const win = fixture();
		callDom(win, () => win.runCaptureMode());
		callDom(win, () => win.selectLane("vp/lane/other"));
		key(win, "Escape");
		expect(q(win, "#app-shell")!.dataset.route).toBe("/lanes/vp/lane/other");
	});

	it("capture 中に ACTIONS の入力欄へ打ち始めたら、Actions に留まる（打っている面を奪わない）", () => {
		const win = fixture();
		callDom(win, () => win.runCaptureMode());
		const memo = win.document.querySelector('[data-peek="actions"] textarea')!;
		dispatchDom(memo, new win.KeyboardEvent("keydown", { key: "x", bubbles: true }));
		expect(current(win)).toBe("actions");
		expect(shown(win)).toEqual(["actions"]);
	});

	it("`n`（New Sub）は Actions にいても Lanes の peek を開いてから form を出す", () => {
		const win = fixture();
		click(win, "actions");
		callDom(win, () => win.runNewSub());
		expect(current(win)).toBe("lanes");
		expect(shown(win)).toEqual(["lanes"]);
		expect(q(win, '[data-peek="lanes"] .vp-add-sub-form')).not.toBeNull();
	});
});
