/**
 * ③ 内側 3x3（#lane-panes）の空間の動き — lead ⇄ sub の Fractal Dive と、rail から戻した pane の展開。
 * spec mem_1ChYVN1uqfTbkG5DyUgTSx。
 *
 * 見た目は CSS（main_area.rs）が持つので、ここで固定するのは「いつ・どの印が付くか」と、
 * **印を付けても DOM の親子と配置を動かさない**こと（doc 49 R1）。下地は pane-stow-persist.test.ts と同じ。
 */
import { afterEach, expect, it } from "vitest";
import { build } from "esbuild";
import { solidTestPlugin as solidPlugin, evalDom } from "./test-utils/solid";
import { Window, type ErrorEvent } from "happy-dom";

const setup = `
import {installLanePanes, laneScope} from './lane-panes'
import {layoutEngine} from './layout-host'
const container=document.createElement('div'); container.id='lane-panes'; document.body.append(container)
window.container=container
window.ipc={postMessage:()=>{}}
window.api=installLanePanes({container,hostOf:id=>document.getElementById(id),mountChat:()=>()=>{},mountTermPlate:()=>()=>{}})
window.roster=(lane,keys=[1,2])=>document.dispatchEvent(new CustomEvent('vp:conversation-sessions',{detail:{lane,sessions:keys.map(key=>({key,agent:'codex',mode:'gui'}))}}))
window.current=lane=>layoutEngine.current(laneScope(lane))
`;

const windows: Window[] = [];
afterEach(async () => {
	for (const w of windows.splice(0)) await w.happyDOM.close();
});

async function boot() {
	const r = await build({
		stdin: { contents: setup, resolveDir: process.cwd(), loader: "tsx" },
		bundle: true,
		write: false,
		format: "iife",
		conditions: ["browser"],
		preserveSymlinks: true,
		plugins: [solidPlugin()],
	});
	const w = new Window();
	windows.push(w);
	w.addEventListener("error", (e) => {
		throw (e as ErrorEvent).error;
	});
	evalDom(w, r.outputFiles[0].text);
	(w as any).vpDispatch?.({ t: "pane:stow_restore", payload: {} });
	return w;
}

const dive = (w: Window) => (w as any).container.dataset.dive as string | undefined;

it("lead → sub は in、sub → lead は out、sub → sub は lateral。最初の lane では鳴らさない", async () => {
	const w = await boot();
	evalDom(w, `api.setActiveLane('a/root')`);
	expect(dive(w)).toBeUndefined();
	evalDom(w, `api.setActiveLane('a/feat')`);
	expect(dive(w)).toBe("in");
	evalDom(w, `api.setActiveLane('a/fix')`);
	expect(dive(w)).toBe("lateral");
	evalDom(w, `api.setActiveLane('a/root')`);
	expect(dive(w)).toBe("out");
}, 20000);

it("同じ lane の再指定では鳴らさない（印は前の回のまま、上書きしない）", async () => {
	const w = await boot();
	evalDom(w, `api.setActiveLane('a/root'); api.setActiveLane('a/feat'); container.dataset.dive='probe'; api.setActiveLane('a/feat')`);
	expect(dive(w)).toBe("probe");
}, 20000);

it("rail から戻した pane には data-unstowing が付き、⚠️ 親（#lane-panes）は変わらない", async () => {
	const w = await boot();
	evalDom(w, `roster('a/root'); api.setActiveLane('a/root'); api.stowPane('chat-session-2')`);
	const host = () => w.document.getElementById("chat-session-2") as unknown as HTMLElement | null;
	evalDom(w, `api.unstowPane('chat-session-2')`);
	expect(host()?.dataset.unstowing).toBe("true");
	expect(host()?.parentElement?.id).toBe("lane-panes");
	expect((w as any).current("a/root").attention["chat-session-2"]).toBeGreaterThan(0);
}, 20000);

it("しまっていない pane の unstow（無効な指示）には印を付けない", async () => {
	const w = await boot();
	evalDom(w, `roster('a/root'); api.setActiveLane('a/root'); api.unstowPane('no-such-pane')`);
	expect(w.document.querySelector("[data-unstowing]")).toBeNull();
}, 20000);
