/**
 * 代表の枠の選び方は Rust の `usage::tray_title` / `tray_line` と同じ規則に揃える。
 * 部分枠（モデル別等）は全体枠が無い時だけ使う — 混ぜると engine 全体が 100% に見えて判断を誤らせる。
 */
import type { EngineUsage } from "../generated/EngineUsage";
import type { UsageSnapshot } from "../generated/UsageSnapshot";
import type { UsageWindow } from "../generated/UsageWindow";

export type UsageSeverity = "normal" | "warning" | "critical";

export const WARNING_PCT = 80;
export const CRITICAL_PCT = 95;

export function usageShortName(engine: string): string {
	switch (engine) {
		case "claude":
			return "CC";
		case "codex":
			return "Cdx";
		case "agy":
			return "Gem";
		case "muse":
			return "Muse";
		case "grok":
			return "Grk";
		default:
			return engine;
	}
}

export function severityOf(window: Pick<UsageWindow, "severity" | "used_pct">): UsageSeverity {
	if (
		window.severity === "normal" ||
		window.severity === "warning" ||
		window.severity === "critical"
	) {
		return window.severity;
	}
	if (window.used_pct >= CRITICAL_PCT) return "critical";
	if (window.used_pct >= WARNING_PCT) return "warning";
	return "normal";
}

export function summaryWindow(usage: EngineUsage): UsageWindow | null {
	const worst = (scoped: boolean) =>
		usage.windows
			.filter((w) => (w.scope !== null && w.scope !== undefined) === scoped)
			.reduce<UsageWindow | null>(
				(acc, w) => (acc === null || w.used_pct > acc.used_pct ? w : acc),
				null,
			);
	return worst(false) ?? worst(true);
}

export function engineUsageOf(
	snapshot: UsageSnapshot | null | undefined,
	engine: string,
): EngineUsage | null {
	return snapshot?.engines.find((e) => e.engine === engine) ?? null;
}

export function pctText(usedPct: number): string {
	return `${Math.round(usedPct)}`;
}

export function agentOptionLabel(
	name: string,
	snapshot: UsageSnapshot | null | undefined,
): string {
	const usage = engineUsageOf(snapshot, name);
	const window = usage ? summaryWindow(usage) : null;
	return window ? `${name} (${pctText(window.used_pct)}%)` : name;
}

export function agentOptionDetail(
	name: string,
	snapshot: UsageSnapshot | null | undefined,
	nowMs: number,
): string | null {
	const usage = engineUsageOf(snapshot, name);
	const window = usage ? summaryWindow(usage) : null;
	if (!window) return null;
	const reset =
		window.resets_at_ms !== null && window.resets_at_ms !== undefined
			? ` · あと ${formatResetIn(window.resets_at_ms, nowMs)} でリセット`
			: "";
	return `${window.label} ${pctText(window.used_pct)}% 使用${reset}`;
}

export function formatResetIn(resetsAtMs: number, nowMs: number): string {
	const min = Math.max(0, Math.floor((resetsAtMs - nowMs) / 60_000));
	if (resetsAtMs > nowMs && min === 0) return "<1m";
	const d = Math.floor(min / 1440);
	const h = Math.floor((min % 1440) / 60);
	const m = min % 60;
	if (d > 0) return `${d}d ${h}h`;
	if (h > 0) return `${h}h ${m}m`;
	return `${m}m`;
}

export type UsageGauge = {
	engine: string;
	short: string;
	pct: number | null;
	severity: UsageSeverity;
};

export function usageGauges(snapshot: UsageSnapshot | null | undefined): UsageGauge[] {
	return (snapshot?.engines ?? []).map((e) => {
		const w = summaryWindow(e);
		return {
			engine: e.engine,
			short: usageShortName(e.engine),
			pct: w ? w.used_pct : null,
			severity: w ? severityOf(w) : "normal",
		};
	});
}

export function worstGauge(snapshot: UsageSnapshot | null | undefined): UsageGauge | null {
	return usageGauges(snapshot).reduce<UsageGauge | null>(
		(acc, g) => (g.pct !== null && (acc === null || g.pct > (acc.pct ?? -1)) ? g : acc),
		null,
	);
}
