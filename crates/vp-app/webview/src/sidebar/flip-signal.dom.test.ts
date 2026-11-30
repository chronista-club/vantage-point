import { testPath } from '../../test-utils/paths'
/**
 * ④ createFlip — 状態が変わった直後の一定時間だけ真になる signal。
 */
import { afterEach, beforeAll, expect, it } from "vitest";
import { build } from "esbuild";
import { solidTestPlugin as solidPlugin, callDom, evalDom } from '../../test-utils/solid'
import { Window } from "happy-dom";

type Probe = Window & { set(v: string): void; flipping(): boolean };

let bundle: string;
const windows: Window[] = [];

beforeAll(async () => {
	const result = await build({
		stdin: {
			contents: `
        import { createRoot, createSignal, flush } from 'solid-js';
        import { createFlip } from './flip-signal';
        createRoot(() => {
          const [state, setState] = createSignal(window.initial === undefined ? 'running' : window.initial);
          const flipping = createFlip(state, 100);
          window.set = (v) => { setState(v); flush(); };
          window.flipping = flipping;
        });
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

afterEach(async () => {
	for (const win of windows.splice(0)) await win.happyDOM.abort();
});

function fixture(initial?: string | null): Probe {
	const win = new Window({
		settings: { enableJavaScriptEvaluation: true, suppressInsecureJavaScriptEnvironmentWarning: true },
	}) as unknown as Probe;
	windows.push(win);
	if (initial !== undefined) (win as unknown as { initial: unknown }).initial = initial;
	evalDom(win, bundle);
	return win;
}

const wait = (win: Window, ms: number) => new Promise((r) => win.setTimeout(r, ms));

it("最初の値（mount）では回らない", async () => {
	const win = fixture();
	await wait(win, 0);
	expect(callDom(win, () => win.flipping())).toBe(false);
});

it("値が変わると一定時間だけ真、時間が来たら偽に戻る", async () => {
	const win = fixture();
	await wait(win, 0);
	callDom(win, () => win.set("awaiting_user"));
	expect(callDom(win, () => win.flipping())).toBe(true);
	await wait(win, 130);
	expect(callDom(win, () => win.flipping())).toBe(false);
});

it("同じ値の再設定では回らない", async () => {
	const win = fixture();
	await wait(win, 0);
	callDom(win, () => win.set("running"));
	expect(callDom(win, () => win.flipping())).toBe(false);
});

it("回転中の次の変化は回転を延ばす（前の timer で途中に止まらない）", async () => {
	const win = fixture();
	await wait(win, 0);
	callDom(win, () => win.set("a"));
	await wait(win, 70);
	callDom(win, () => win.set("b"));
	await wait(win, 60); // 1 回目の期限（100ms）は過ぎた
	expect(callDom(win, () => win.flipping())).toBe(true);
	await wait(win, 70);
	expect(callDom(win, () => win.flipping())).toBe(false);
});

it("値が無い所（null）から最初の値が入っても回らない。値 → null → 同じ値 でも回らない", async () => {
	const win = fixture(null);
	await wait(win, 0);
	callDom(win, () => win.set("vp/lane/a"));
	expect(callDom(win, () => win.flipping())).toBe(false);
	callDom(win, () => (win.set as (v: string | null) => void)(null));
	callDom(win, () => win.set("vp/lane/a"));
	expect(callDom(win, () => win.flipping())).toBe(false);
	callDom(win, () => win.set("vp/lane/b"));
	expect(callDom(win, () => win.flipping())).toBe(true);
});
