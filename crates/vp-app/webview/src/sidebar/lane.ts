import type { IconName } from "@chronista-club/creo-ui-icons-web";
import type { LaneInfo } from "../generated/LaneInfo";
import { isLeadLaneName } from "../../lane-address";

const COMPONENT_ICON: Record<string, { default: IconName; active: IconName }> = {
	claude: { default: "mingcute:claude-line", active: "mingcute:claude-fill" },
	codex: { default: "mingcute:openai-line", active: "mingcute:openai-fill" },
	muse: { default: "ph:meta-logo", active: "ph:meta-logo-fill" },
	grok: { default: "mingcute:grok-line", active: "mingcute:grok-fill" },
	opencode: { default: "ph:code", active: "ph:code-fill" },
	agy: {
		default: "material-symbols:antigravity-outline",
		active: "material-symbols:antigravity",
	},
	shell: { default: "ph:terminal-window", active: "ph:terminal-window-fill" },
	devices: { default: "ph:magnet", active: "ph:magnet-fill" },
	vpcode: { default: "ph:flask", active: "ph:flask-fill" },
};

export function agentIcon(agent: string, active: boolean): IconName | null {
	const set = COMPONENT_ICON[agent];
	if (!set) return null;
	return active ? set.active : set.default;
}

export function agentDisplayName(agent: string): string {
	switch (agent) {
		case "claude":
			return "Claude";
		case "codex":
			return "Codex";
		case "grok":
			return "Grok";
		case "opencode":
			return "OpenCode";
		case "muse":
			return "Muse";
		case "agy":
			return "Antigravity";
		case "shell":
			return "Shell";
		case "vpcode":
			return "vpcode";
		case "devices":
			return "Devices";
		default:
			return agent;
	}
}

/** 判定は lane-address.ts の isLeadLaneName に一本化する（独自定数を持つと予約名の変更で全 lane が Sub 誤判定される）。 */
export function isSubLane(lane: LaneInfo): boolean {
	return !isLeadLaneName(lane.address.name);
}

export function rootModeOf(lane: LaneInfo): string {
	const reg = lane.sessions;
	if (!reg) return "tui";
	return reg.sessions.find((s) => s.key === reg.root)?.mode ?? "tui";
}

/** chat lane は engine-less（pid=null）が正常形なので pid だけで生死を測らない。dim 表示と context menu はこの述語を共有する。 */
export function isLaneAlive(lane: LaneInfo): boolean {
	return lane.pid != null || rootModeOf(lane) === "gui";
}

/** `branch` 欠落時は旧 daemon 互換で `sub_status.branch` に fallback する。 */
export function laneBranch(lane: LaneInfo): string | null {
	return lane.branch ?? lane.sub_status?.branch ?? null;
}

export function laneLabel(lane: LaneInfo): string {
	if (!isSubLane(lane)) return "";
	return lane.address.name;
}

export function laneCwdLabel(cwd: string, repoPath: string): string {
	if (!cwd) return "";
	if (cwd === repoPath) return "";
	if (repoPath && cwd.startsWith(`${repoPath}/`)) {
		return cwd.slice(repoPath.length + 1).replace(/^\.vp\/(?=lanes\/)/, "");
	}
	return cwd.replace(/^\/(?:Users|home)\/[^/]+(?=\/|$)/, "~");
}

/** daemon が発行した address をそのまま返し、client では組み立てない。`key` が空（旧 daemon）の時だけ旧 2 分節へ縮退する。 */
export function laneAddressKey(lane: LaneInfo): string {
	const a = lane.address;
	return a.key !== "" ? a.key : `${a.repo}/${a.name}`;
}

export function laneConnector(lane: LaneInfo, awaitingInput: boolean): string {
	const fs = lane.flow_state;
	if (!isSubLane(lane) && fs == null && !awaitingInput) return "conn-root";
	if (fs === "awaiting_user") return "conn-hitl";
	if (awaitingInput) return "conn-hitl";
	if (fs != null) {
		if (fs === "working" || fs === "hitl_pending" || fs === "stuck") {
			return "conn-auto";
		}
		return "conn-dead";
	}
	// flow_state 未投影の旧 daemon は pid heuristic に fallback
	if (lane.pid == null) return "conn-dead";
	return "conn-auto";
}
