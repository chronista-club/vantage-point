import type { HubNode } from "../generated/HubNode";

/** dot の語彙: connected = 接続中、pending = 接続待ち、down = 切断、off = 未設定 / daemon 不在。 */
export type HubTone = "connected" | "pending" | "down" | "off";

export interface HubActivity {
	node_online: boolean;
	hub: string;
	hub_auth: string;
	hub_nodes: readonly HubNode[];
}

/** 足元の hub 行の 1 行サマリ。dot は接続、文字は「今いちばん知りたいこと」（相手 / 未ログイン / 切断）。 */
export function hubSummary(a: HubActivity): { tone: HubTone; text: string } {
	if (!a.node_online) return { tone: "off", text: "—" };
	const hub = a.hub ?? "";
	const nodes = a.hub_nodes ?? [];
	switch (hub) {
		case "":
		case "disabled":
			return { tone: "off", text: "未設定" };
		case "connecting":
			return { tone: "pending", text: "connecting…" };
		case "disconnected":
			return { tone: "down", text: "disconnected" };
		case "connected": {
			// 空（Unknown = 認証の判定前・古い daemon）は未ログインと決めつけない。
			if (a.hub_auth === "anonymous") return { tone: "connected", text: "未ログイン" };
			const total = nodes.length;
			if (total === 0) return { tone: "connected", text: "connected" };
			const online = nodes.filter((n) => n.connected);
			const count = `${online.length}/${total}`;
			return { tone: "connected", text: online.length === 1 ? `${online[0].handle} · ${count}` : count };
		}
		default:
			return { tone: "pending", text: hub };
	}
}

/** hub が設定されていて、daemon 越しに操作できる（ログイン操作・node 一覧を出してよい）。 */
export function hubConfigured(a: Pick<HubActivity, "node_online" | "hub">): boolean {
	const hub = a.hub ?? "";
	return a.node_online && hub !== "" && hub !== "disabled";
}
