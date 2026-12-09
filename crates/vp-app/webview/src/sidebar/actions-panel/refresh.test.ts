// mem_1ChqoofcbYDsDyKddNiNrJ — 手動リロードの失敗表示は、daemon の正常な取得が届いたら消える。
import { beforeEach, describe, expect, it, vi } from "vitest";

type Refresh = typeof import("./refresh");

describe("actionsRefreshError", () => {
	let refresh: Refresh;
	let flush: () => void;
	let sent: string[];

	beforeEach(async () => {
		vi.resetModules();
		sent = [];
		window.ipc = { postMessage: (msg: string) => sent.push(msg) };
		refresh = await import("./refresh");
		// resetModules 後の solid-js を使わないと、別実体の flush になり反映されない。
		({ flush } = await import("solid-js"));
	});

	function failManualRefresh(rev: number, error = "Creo が HTTP 500 を返しました（/api/labels）"): void {
		refresh.noteActionsSnapshot(rev, "");
		refresh.refreshActions();
		const req = JSON.parse(sent.at(-1) ?? "{}").req as string;
		refresh.receiveActionsRefresh({ req, error });
		flush();
		expect(refresh.actionsRefreshError()).toBe(error);
	}

	it("clears once a newer healthy snapshot arrives from the daemon", () => {
		failManualRefresh(4);
		refresh.noteActionsSnapshot(5, "");
		flush();
		expect(refresh.actionsRefreshError()).toBe("");
	});

	it("keeps the error for re-pushes of the same version or failing snapshots", () => {
		failManualRefresh(4);
		refresh.noteActionsSnapshot(4, "");
		refresh.noteActionsSnapshot(5, "Creo に接続できません");
		refresh.noteActionsSnapshot(0, "");
		flush();
		expect(refresh.actionsRefreshError()).not.toBe("");
	});
});
