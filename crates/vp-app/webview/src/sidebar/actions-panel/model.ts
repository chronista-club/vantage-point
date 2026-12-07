// 実行時 import を持たない: creo-ui/controls は module 評価時に delegateEvents() を呼ぶので、node 環境の vitest で import した瞬間に落ちる。
import type { OutlinerNode } from "@chronista-club/creo-ui/controls";

export type BucketId = "currents" | "nexts" | "waits" | "ideas" | "events" | "todos";

export interface BucketDef {
	id: BucketId;
	label: string;
	hint: string;
	/** IDEAs / EVENTs は task ではないので status を付けない（active にすると creo の todo 一覧が埋まる）。 */
	creoStatus: "active" | null;
}

export const BUCKETS: readonly BucketDef[] = [
	{ id: "currents", label: "CURRENTs", hint: "着手中", creoStatus: "active" },
	{ id: "nexts", label: "NEXTs", hint: "次にやる", creoStatus: "active" },
	{ id: "waits", label: "WAITs", hint: "待ち（人 / CI / 返事）", creoStatus: "active" },
	{ id: "ideas", label: "IDEAs", hint: "思いつき", creoStatus: null },
	{ id: "events", label: "EVENTs", hint: "予定", creoStatus: null },
	{ id: "todos", label: "TODOs", hint: "雑務", creoStatus: "active" },
] as const;

export const PANEL_BUCKETS: readonly BucketDef[] = BUCKETS.filter(
	(b) => b.id !== "currents",
);

export type ActionsFetchState =
	| "ready"
	| "loading"
	| "disconnected";

export function actionsFetchState(
	rev: number,
	creoAuth: string | undefined,
): ActionsFetchState {
	// auth を先に見る: daemon の refresh() は未ログインを検出すると cache を空にして rev を上げるので、
	// rev 優先だと「本当に空」と誤答する。
	if (creoAuth !== "valid") return "disconnected";
	// 「前回より大きいか」で見ない: daemon 再起動で rev は 1 に戻る。
	return rev > 0 ? "ready" : "loading";
}

export function bucketOf(raw: unknown): BucketId {
	return BUCKETS.some((b) => b.id === raw) ? (raw as BucketId) : "todos";
}

export interface ActionItem extends OutlinerNode {
	id: string;
	atlas_id?: string | null;
	kind?: string | null;
	locked?: boolean;
	client_id?: string;
	text: string;
	done?: boolean;
	bucket: BucketId;
	order: string;
}

/** Rust の creo::client::is_local_id と対の述語。片側だけ変えると同じ Action の memory が書くたびに増える。 */
export function isLocalId(id: string): boolean {
	return id.startsWith("act-");
}

export function titleOf(item: Pick<ActionItem, "text">): string {
	const nl = item.text.indexOf("\n");
	return (nl === -1 ? item.text : item.text.slice(0, nl)).trim();
}

export function bodyOf(item: Pick<ActionItem, "text">): string {
	const nl = item.text.indexOf("\n");
	return nl === -1 ? "" : item.text.slice(nl + 1).replace(/^\n+/, "");
}

export interface ChecklistEntry {
	checked: boolean;
	label: string;
}

export function parseChecklist(body: string): ChecklistEntry[] {
	const out: ChecklistEntry[] = [];
	for (const line of body.split("\n")) {
		const m = /^\s*[-*]\s+\[([ xX])\]\s?(.*)$/.exec(line);
		if (m) out.push({ checked: m[1] !== " ", label: m[2].trim() });
	}
	return out;
}

export function remainingOf(item: Pick<ActionItem, "text" | "done">): number | null {
	if (item.done) return null;
	const entries = parseChecklist(bodyOf(item));
	if (entries.length === 0) return null;
	return entries.filter((e) => !e.checked).length;
}

export function countUndone(items: readonly ActionItem[], bucket: BucketId): number {
	return items.filter(
		(i) => i.bucket === bucket && !i.done && titleOf(i) !== "",
	).length;
}

export function itemsIn(
	items: readonly ActionItem[],
	bucket: BucketId,
): ActionItem[] {
	return items
		.filter((i) => i.bucket === bucket)
		.sort((a, b) => (a.order === b.order ? cmp(a.id, b.id) : cmp(a.order, b.order)));
}

function cmp(a: string, b: string): number {
	return a < b ? -1 : a > b ? 1 : 0;
}

const ORDER_DIGITS = "0123456789abcdefghijklmnopqrstuvwxyz";

/** prev < 戻り値 < next の order を作る。next が prev + "0" の形だと間が存在しないので、
 その時は next の後ろに置く（ソート不変条件は壊さない）。 */
export function orderBetween(prev: string | null, next: string | null): string {
	const mid = midpoint(prev ?? "", next);
	const okLow = prev === null || mid > prev;
	const okHigh = next === null || mid < next;
	if (okLow && okHigh) return mid;
	return next === null ? midpoint(prev ?? "", null) : midpoint(next, null);
}

function midpoint(a: string, b: string | null): string {
	if (b !== null && a >= b) return midpoint(a, null);

	if (b !== null) {
		let n = 0;
		while ((a[n] ?? "0") === b[n]) n++;
		if (n > 0) return b.slice(0, n) + midpoint(a.slice(n), b.slice(n));
	}

	const digitA = a ? ORDER_DIGITS.indexOf(a[0]) : 0;
	const digitB = b !== null ? ORDER_DIGITS.indexOf(b[0]) : ORDER_DIGITS.length;

	if (digitB - digitA > 1) {
		return ORDER_DIGITS[Math.round(0.5 * (digitA + digitB))];
	}
	if (b !== null && b.length > 1) return b.slice(0, 1);
	return ORDER_DIGITS[digitA] + midpoint(a.slice(1), null);
}

export function normalizeActions(
	raw: unknown,
	newId: () => string,
): ActionItem[] {
	if (!Array.isArray(raw)) return [];
	const seen = new Set<string>();
	const out: ActionItem[] = [];
	for (const entry of raw) {
		if (typeof entry !== "object" || entry === null) continue;
		const e = entry as Record<string, unknown>;
		let id = typeof e.id === "string" && e.id !== "" ? e.id : newId();
		if (seen.has(id)) id = newId();
		seen.add(id);
		out.push({
			id,
			...(typeof e.atlas_id === "string" || e.atlas_id === null ? { atlas_id: e.atlas_id } : {}),
			...(typeof e.kind === "string" || e.kind === null ? { kind: e.kind } : {}),
			...(typeof e.locked === "boolean" ? { locked: e.locked } : {}),
			...(typeof e.client_id === "string" ? { client_id: e.client_id } : {}),
			text: typeof e.text === "string" ? e.text : "",
			done: e.done === true,
			bucket: bucketOf(e.bucket),
			order: typeof e.order === "string" && e.order !== "" ? e.order : "z",
		});
	}
	return out;
}

export type ActIntent =
	| "newline"
	| "move-up"
	| "move-down"
	| "focus-prev"
	| "focus-next"
	| "remove"
	| "commit";

export interface ActKeyInput {
	key: string;
	metaKey: boolean;
	ctrlKey: boolean;
	altKey: boolean;
	shiftKey: boolean;
	empty: boolean;
	atStart: boolean;
	atEnd: boolean;
	composing: boolean;
}

export function actKeyIntent(e: ActKeyInput, isMac: boolean): ActIntent | null {
	// ⚠️ 変換中はどのキーも IME のもの。ここを通すと変換確定の Enter で入力が終わる。
	if (e.composing) return null;
	const mod = isMac ? e.metaKey : e.ctrlKey;

	switch (e.key) {
		case "Enter":
			return mod ? "newline" : "commit";
		case "ArrowUp":
			// ⌥↑ で入れ替え。⌘↑ は行頭移動として OS に残す。
			if (e.altKey) return "move-up";
			return e.atStart ? "focus-prev" : null;
		case "ArrowDown":
			if (e.altKey) return "move-down";
			return e.atEnd ? "focus-next" : null;
		case "Backspace":
			return e.empty && e.atStart ? "remove" : null;
		case "Escape":
			return "commit";
		default:
			return null;
	}
}
