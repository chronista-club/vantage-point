import { beforeEach, describe, expect, it, vi } from "vitest";

import type { PushEventEnvelope } from "./src/generated/Push";
import { installDispatch, openDispatch, type PushHandlers } from "./dispatch";

function recordingHandlers(): { calls: string[]; handlers: PushHandlers } {
	const calls: string[] = [];
	return {
		calls,
		handlers: {
			ensureLane: (lane, session, isRoot) =>
				calls.push(`ensure:${lane}#${session}:${isRoot}`),
			showLane: (lane, isChat) => calls.push(`show:${lane}:${isChat}`),
			removeLane: (lane) => calls.push(`removeLane:${lane}`),
			removeLaneSession: (lane, session) =>
				calls.push(`removeSession:${lane}#${session}`),
			deliverPaste: (text) => calls.push(`paste:${text}`),
			renderDevices: (devices) =>
				calls.push(`devices:${devices.length}`),
			handleBoardMessage: (message) =>
				calls.push(`board:${(message as { type?: string }).type}`),
			consoleSessionList: (lane, _payload) => calls.push(`roster:${lane}`),
			consoleEvent: (lane, _event, session) =>
				calls.push(`ev:${lane}#${session}`),
			consoleModeApplied: (lane, session, mode) =>
				calls.push(`mode:${lane}#${session}:${mode}`),
			consoleAgents: (lane, _payload, req) =>
				calls.push(`agents:${lane}:${req}`),
			inkSnapshot: (path) => calls.push(`ink:${path}`),
			inkSnapshotError: (message) => calls.push(`inkErr:${message}`),
			voiceText: (lane, session, text) =>
				calls.push(`voiceText:${lane}#${session}:${text}`),
			voiceError: (lane, session, message) =>
				calls.push(`voiceErr:${lane}#${session}:${message}`),
			codeEntries: (lane, entries, truncated) =>
				calls.push(`codeEntries:${lane}:${entries.length}:${truncated}`),
			codeFile: (lane, relPath, _payload) =>
				calls.push(`codeFile:${lane}:${relPath}`),
			codeToggle: () => calls.push("codeToggle"),
			debugLogLines: (source, reset, lines) =>
				calls.push(`debuglog:${source}:${reset}:${lines.length}`),
			lanePrs: (lane, _payload) => calls.push(`prs:${lane}`),
			applyShellLayout: (l) =>
				calls.push(
					`shell:${l.sidebar_width}:${l.sidebar_form}:${l.right_sidebar_open}`,
				),
		},
	};
}

const dispatch = (msg: PushEventEnvelope): void => {
	(window as unknown as { vpDispatch: (m: PushEventEnvelope) => void }).vpDispatch(
		msg,
	);
};

describe("dispatch", () => {
  it("Lane 削除で検出履歴と未確定 PTY を消し、同名の再作成へ持ち越さない", async () => {
    vi.useFakeTimers();
    try {
      const mod = await import("./dispatch");
      const { discoveredLaneUrls: history, observeTerminalUrls } = await import("./lane-link-discovery");
      mod.openDispatch();
      mod.installDispatch(recordingHandlers().handlers);
      history.feed('vp/reused', 'chat:1', 'http://localhost:3000/', true);
      history.feed('vp/other', 'chat:1', 'http://localhost:4000/', true);
      observeTerminalUrls('vp/reused', 1, new TextEncoder().encode('http://localhost:5000/'));
      dispatch({ t: 'term:remove_lane', lane: 'vp/reused' });
      expect(history.get('vp/reused')).toEqual([]);
      vi.runAllTimers();
      history.feed('vp/reused', 'chat:1', 'http://localhost:6000/', true);
      expect(history.get('vp/reused')).toEqual(['http://localhost:6000/']);
      expect(history.get('vp/other')).toEqual(['http://localhost:4000/']);
    } finally { vi.useRealTimers(); }
  });
	beforeEach(() => {
		(globalThis as unknown as { window: unknown }).window = globalThis;
		vi.resetModules();
	});

	it("install 前に届いた push を到着順で流す", async () => {
		const mod = await import("./dispatch");
		mod.openDispatch();

		dispatch({ t: "term:ensure_lane", lane: "vp/root", session: 1, is_root: true });
		dispatch({ t: "term:show_lane", lane: "vp/root", is_chat: false });
		dispatch({ t: "term:paste", text: "hi" });

		const { calls, handlers } = recordingHandlers();
		expect(calls).toEqual([]);

		mod.installDispatch(handlers);
		expect(calls).toEqual([
			"ensure:vp/root#1:true",
			"show:vp/root:false",
			"paste:hi",
		]);
	});

	it("install 後は保留を経由せず直通で呼ばれる", async () => {
		const mod = await import("./dispatch");
		mod.openDispatch();
		const { calls, handlers } = recordingHandlers();
		mod.installDispatch(handlers);

		dispatch({ t: "term:remove_lane", lane: "vp/root" });
		expect(calls).toEqual(["removeLane:vp/root"]);

		dispatch({ t: "term:remove_session", lane: "vp/root", session: 7 });
		expect(calls).toEqual(["removeLane:vp/root", "removeSession:vp/root#7"]);
	});

	it("保留分と直通分が 1 本の順序に並ぶ", async () => {
		const mod = await import("./dispatch");
		mod.openDispatch();
		dispatch({ t: "term:paste", text: "queued" });

		const { calls, handlers } = recordingHandlers();
		mod.installDispatch(handlers);
		dispatch({ t: "term:paste", text: "live" });

		expect(calls).toEqual(["paste:queued", "paste:live"]);
	});

	it("lane 省略は null として渡る（lane 未選択）", async () => {
		const mod = await import("./dispatch");
		mod.openDispatch();
		const { calls, handlers } = recordingHandlers();
		mod.installDispatch(handlers);

		dispatch({ t: "term:show_lane", is_chat: false });
		expect(calls).toEqual(["show:null:false"]);
	});

	it("catch-up pull で埋めていた 2 面も保留される", async () => {
		const mod = await import("./dispatch");
		mod.openDispatch();

		dispatch({ t: "devices:render", devices: [{}, {}] });
		dispatch({ t: "board:message", message: { type: "show" } });

		const { calls, handlers } = recordingHandlers();
		expect(calls).toEqual([]);

		mod.installDispatch(handlers);
		expect(calls).toEqual(["devices:2", "board:show"]);
	});

	it("optional field の省略は null として渡る（agents の相関 id）", async () => {
		const mod = await import("./dispatch");
		mod.openDispatch();
		const { calls, handlers } = recordingHandlers();
		mod.installDispatch(handlers);

		dispatch({ t: "console:agents", lane: "vp/root", payload: {} });
		dispatch({ t: "console:agents", lane: "vp/root", payload: {}, req: "r1" });
		expect(calls).toEqual(["agents:vp/root:null", "agents:vp/root:r1"]);
	});

	it("成功と失敗が別 arm に分かれる（ink の snapshot 往復）", async () => {
		const mod = await import("./dispatch");
		mod.openDispatch();
		const { calls, handlers } = recordingHandlers();
		mod.installDispatch(handlers);

		dispatch({ t: "ink:snapshot", path: "/tmp/a.png" });
		dispatch({ t: "ink:snapshot_error", message: "書けない" });
		expect(calls).toEqual(["ink:/tmp/a.png", "inkErr:書けない"]);
	});

	it("音声入力の結果は、押した入力欄（lane + session）の宛先つきで届く", async () => {
		const mod = await import("./dispatch");
		mod.openDispatch();
		const { calls, handlers } = recordingHandlers();
		mod.installDispatch(handlers);

		dispatch({ t: "voice:text", lane: "vp/root", session: 2, text: "こんにちは" });
		dispatch({ t: "voice:error", lane: "vp/root", session: 2, message: "モデルが無い" });
		expect(calls).toEqual([
			"voiceText:vp/root#2:こんにちは",
			"voiceErr:vp/root#2:モデルが無い",
		]);
	});

	it("install 前に届いた分は二重に流れない", async () => {
		const mod = await import("./dispatch");
		mod.openDispatch();
		dispatch({ t: "term:paste", text: "once" });

		const { calls, handlers } = recordingHandlers();
		mod.installDispatch(handlers);
		expect(calls).toEqual(["paste:once"]);

		mod.installDispatch(handlers);
		expect(calls).toEqual(["paste:once"]);
	});
});
