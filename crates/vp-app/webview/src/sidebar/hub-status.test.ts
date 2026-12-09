/**
 * 足元の hub 行（daemon 行と同じ層の 2 行目）の 1 行サマリ。
 *
 * ## ⚠️ ここで守るのは「dot は接続、文字は今いちばん知りたいこと」
 *
 * dot は接続の有無だけを語る（connected / 切断 / 未設定）。文字は接続中なら相手（peer 名や台数）、
 * 匿名接続なら「未ログイン」、切れていれば disconnected。daemon が落ちている間は hub を語らない。
 */
import { describe, expect, it } from "vitest";
import { hubSummary } from "./hub-status";

const node = (handle: string, connected: boolean) => ({
	handle,
	node_id: `${handle}-id`,
	endpoints_count: 1,
	connected,
});
const base = { node_online: true, hub: "connected", hub_auth: "credentialed", hub_nodes: [] as ReturnType<typeof node>[] };

describe("hubSummary", () => {
	it("daemon が offline の間は hub を語らない", () => {
		expect(hubSummary({ ...base, node_online: false })).toEqual({ tone: "off", text: "—" });
	});

	it("hub を使わない設定（空 / disabled）は「未設定」", () => {
		expect(hubSummary({ ...base, hub: "" })).toEqual({ tone: "off", text: "未設定" });
		expect(hubSummary({ ...base, hub: "disabled" })).toEqual({ tone: "off", text: "未設定" });
	});

	it("切断と接続中", () => {
		expect(hubSummary({ ...base, hub: "disconnected" })).toEqual({ tone: "down", text: "disconnected" });
		expect(hubSummary({ ...base, hub: "connecting" })).toEqual({ tone: "pending", text: "connecting…" });
	});

	it("匿名の接続は dot は接続、文字は「未ログイン」", () => {
		expect(hubSummary({ ...base, hub_auth: "anonymous", hub_nodes: [node("mito-mac.local", true)] })).toEqual({
			tone: "connected",
			text: "未ログイン",
		});
	});

	it("認証の判定前（hub_auth が空 = Unknown）は「未ログイン」と決めつけず、接続中として語る", () => {
		expect(hubSummary({ ...base, hub_auth: "", hub_nodes: [node("a", true), node("b", true)] })).toEqual({
			tone: "connected",
			text: "2/2",
		});
	});

	it("接続中は相手を語る — 1 台だけ届くならその名前と台数、複数なら台数", () => {
		expect(hubSummary(base)).toEqual({ tone: "connected", text: "connected" });
		expect(
			hubSummary({ ...base, hub_nodes: [node("mito-mac.local", true), node("old-mac", false)] }),
		).toEqual({ tone: "connected", text: "mito-mac.local · 1/2" });
		expect(hubSummary({ ...base, hub_nodes: [node("a", true), node("b", true), node("c", false)] })).toEqual({
			tone: "connected",
			text: "2/3",
		});
		expect(hubSummary({ ...base, hub_nodes: [node("a", false)] })).toEqual({ tone: "connected", text: "0/1" });
	});

	it("知らない状態名はそのまま出す（握りつぶさない）", () => {
		expect(hubSummary({ ...base, hub: "draining" })).toEqual({ tone: "pending", text: "draining" });
	});
});
