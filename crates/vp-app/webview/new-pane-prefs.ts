/**
 * Rrail `+` メニューの非表示枠と ⌘D（非 Mac は Ctrl+Shift+D）の起動先。
 *
 * 値の正本は daemon（settings.kdl の `new-pane`）で、daemon は**実効値**を返す。
 * ここは届いた値を安全な形に揃えるだけで、既定は「daemon が答えられない時」の代役に限る
 * （未取得・旧 daemon）。sidebar / editor-host の両 bundle から import する純粋関数。
 */

export interface PaneSlot {
	engine: string;
	/** `tui` = Console / `gui` = Chat */
	mode: string;
}

export interface NewPanePrefs {
	/** 全 engine の並び（daemon が末尾補完済み）。空 = 旧 daemon で並べ替えない。 */
	order: string[];
	hidden: PaneSlot[];
	/** `null` = 割り当てなし（⌘D を押しても何もしない）。 */
	quick: PaneSlot | null;
}

export const DEFAULT_QUICK_PANE: PaneSlot = { engine: "shell", mode: "tui" };

export const DEFAULT_NEW_PANE_PREFS: NewPanePrefs = {
	order: [],
	hidden: [],
	quick: DEFAULT_QUICK_PANE,
};

function slotOf(raw: unknown): PaneSlot | null {
	if (!raw || typeof raw !== "object") return null;
	const { engine, mode } = raw as { engine?: unknown; mode?: unknown };
	if (typeof engine !== "string" || typeof mode !== "string" || !engine || !mode) return null;
	return { engine, mode };
}

export function normalizeNewPanePrefs(raw: unknown): NewPanePrefs {
	if (!raw || typeof raw !== "object" || Array.isArray(raw)) return DEFAULT_NEW_PANE_PREFS;
	const r = raw as { order?: unknown; hidden?: unknown; quick?: unknown };
	const order = Array.isArray(r.order)
		? r.order.filter((e): e is string => typeof e === "string" && e.length > 0)
		: [];
	const hidden = Array.isArray(r.hidden)
		? r.hidden.map(slotOf).filter((s): s is PaneSlot => s !== null)
		: [];
	const quick = r.quick === null ? null : (slotOf(r.quick) ?? DEFAULT_QUICK_PANE);
	return { order, hidden, quick };
}

export function sameSlot(a: PaneSlot, b: PaneSlot): boolean {
	return a.engine === b.engine && a.mode === b.mode;
}

export function isHiddenSlot(prefs: NewPanePrefs, slot: PaneSlot): boolean {
	return prefs.hidden.some((h) => sameSlot(h, slot));
}

export function isQuickSlot(prefs: NewPanePrefs, slot: PaneSlot): boolean {
	return prefs.quick !== null && sameSlot(prefs.quick, slot);
}

/** `order` の順に並べる。order に無いものは元の順のまま末尾（安定ソート）。 */
export function sortByEngineOrder<T>(items: readonly T[], engineOf: (item: T) => string, order: readonly string[]): T[] {
	const rank = new Map(order.map((e, i) => [e, i]));
	const tail = Number.MAX_SAFE_INTEGER;
	return [...items].sort((a, b) => (rank.get(engineOf(a)) ?? tail) - (rank.get(engineOf(b)) ?? tail));
}

/** 設定の表の ↑（-1）/ ↓（+1）。端や見つからない engine は動かさない。 */
export function moveEngine(order: readonly string[], engine: string, delta: -1 | 1): string[] {
	const i = order.indexOf(engine);
	const j = i + delta;
	if (i < 0 || j < 0 || j >= order.length) return [...order];
	const next = [...order];
	[next[i], next[j]] = [next[j], next[i]];
	return next;
}

export function isMacPlatform(): boolean {
	return typeof navigator !== "undefined" && navigator.platform.toUpperCase().includes("MAC");
}

/** 非 Mac は Ctrl+Shift+D: 素の Ctrl+D は Console の EOF（^D）なので奪わない。 */
export function quickShortcutLabel(isMac: boolean): string {
	return isMac ? "⌘D" : "Ctrl+Shift+D";
}
