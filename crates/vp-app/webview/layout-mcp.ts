/**
 * MCP layout bridge の scope 振り分け。lane scope（`lane:<addr>`）は意図的に非公開 — 公開する時は
 * apply policy 既定を "write"（人間の承認まで適用しない）にすること。
 */

import { type ResolvedMap, type SettleEntry, resolve } from "@chronista-club/creo-ui-layout";
import { APP_SCOPE, applyAppLayoutFromAi } from "./app-panes";
import {
	type LayoutSpec,
	applyLayoutSpec,
	layoutNotation,
	layoutSnapshot,
	takeRecent,
} from "./gallery";
import { layoutEngine } from "./layout-host";

export interface LayoutScopeMcp {
	get(): unknown;
	set(spec: LayoutSpec): unknown;
	history(opts?: { limit?: number } | null): unknown;
}

const handlers = new Map<string, LayoutScopeMcp>();

const DEFAULT_SCOPE = "gallery";

export function registerLayoutScope(scope: string, handler: LayoutScopeMcp): void {
	handlers.set(scope, handler);
}

function handlerFor(scope: unknown): LayoutScopeMcp | null {
	const key = typeof scope === "string" && scope.length > 0 ? scope : DEFAULT_SCOPE;
	return handlers.get(key) ?? null;
}

function unknownScope(scope: unknown): { error: string } {
	return {
		error: `unknown scope: ${String(scope)} — available: ${[...handlers.keys()].join(", ")}`,
	};
}

export const layoutHostMcp = {
	get(body?: { scope?: string } | null): unknown {
		const h = handlerFor(body?.scope);
		return h ? h.get() : unknownScope(body?.scope);
	},
	set(spec?: (LayoutSpec & { scope?: string }) | null): unknown {
		const { scope, ...rest } = spec ?? {};
		const h = handlerFor(scope);
		return h ? h.set(rest) : unknownScope(scope);
	},
	history(opts?: { scope?: string; limit?: number } | null): unknown {
		const h = handlerFor(opts?.scope);
		return h ? h.history(opts) : unknownScope(opts?.scope);
	},
};

if (typeof window !== "undefined") {
	(window as unknown as { vpLayoutHost?: unknown }).vpLayoutHost = { mcp: layoutHostMcp };
}

function sharesFrom(resolvedMap: ResolvedMap): Record<string, number> {
	const out: Record<string, number> = {};
	for (const [id, pane] of Object.entries(resolvedMap)) {
		out[id] = pane.attention;
	}
	return out;
}

export function historyEntries(
	log: readonly SettleEntry[],
	limit: number,
): { entries: { author: string; at: number; notation: string }[] } {
	return {
		entries: takeRecent(log, limit).map((e) => ({
			author: e.author,
			at: e.at,
			notation: layoutNotation(e.layout),
		})),
	};
}

registerLayoutScope(APP_SCOPE, {
	get() {
		return layoutSnapshot(
			APP_SCOPE,
			layoutEngine.current(APP_SCOPE),
			sharesFrom(layoutEngine.resolved(APP_SCOPE)),
		);
	},
	set(spec) {
		try {
			const next = applyLayoutSpec(layoutEngine.current(APP_SCOPE), spec);
			applyAppLayoutFromAi(next);
			return layoutSnapshot(APP_SCOPE, next, sharesFrom(resolve(next)));
		} catch (e) {
			return { error: e instanceof Error ? e.message : String(e) };
		}
	},
	history(opts) {
		return historyEntries(layoutEngine.history(APP_SCOPE), opts?.limit ?? 10);
	},
});
