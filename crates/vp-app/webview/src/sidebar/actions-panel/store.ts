import { createSignal, flush } from "solid-js";
import {
	type ActionItem,
	type BucketId,
	isLocalId,
	normalizeActions,
	orderBetween,
	itemsIn,
} from "./model";

const [actions, setActionsSignal] = createSignal<ActionItem[]>([]);

export { actions };
export const [actionMoveError, setActionMoveError] = createSignal("");

const [openBuckets, setOpenBuckets] = createSignal<ReadonlySet<BucketId>>(
	new Set<BucketId>(),
);
export { openBuckets };

export function toggleBucket(id: BucketId): void {
	const next = new Set(openBuckets());
	if (!next.delete(id)) next.add(id);
	setOpenBuckets(next);
}

/** creo-ui の createNodeId は使わない: secure context 外で crypto.randomUUID が無いと連番に縮退し、再起動後に永続 id と衝突する。 */
export function newActionId(): string {
	const c = globalThis.crypto;
	if (c?.randomUUID) return `act-${c.randomUUID()}`;
	return `act-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
}

export interface ActionsPersistPayload {
	scope?: string;
	import_legacy?: boolean;
	items: readonly ActionItem[];
	/** user が明示的に消した id。不在から削除を推論しない（起動直後の短い一覧で全消しになる）。 */
	removed: readonly string[];
}

let persist: ((payload: ActionsPersistPayload) => void) | null = null;

export function setActionPersist(
	fn: ((payload: ActionsPersistPayload) => void) | null,
): void {
	persist = fn;
}

const [editingId, setEditingId] = createSignal<string | null>(null);

export function beginEditing(id: string): void {
	setEditingId(id);
	flush();
}

export function endEditing(id: string): void {
	if (editingId() !== id) return;
	setEditingId(null);
	flush();
	pushPersist(actions());
}

/** 消した id の控え。Rust 側の coalesce が途中の値を捨てるので毎回まるごと載せ、incoming から消えた時だけ降ろす。 */
const pendingRemovals = new Set<string>();

function pushPersist(items: readonly ActionItem[]): void {
	if (!persist) return;
	const editing = editingId();
	persist({
		...(activeScope ? { scope: activeScope } : {}),
		...(importingLegacy() ? { import_legacy: true } : {}),
		// 書きかけの新規行は送らない: creo が id を採番し、次の push で編集中の行の id が差し替わる。blur の endEditing が送る。
		items: items.filter((i) => !(i.id === editing && isLocalId(i.id))),
		removed: [...pendingRemovals],
	});
}

export function commitActions(next: readonly ActionItem[]): boolean {
	if (next === actions()) return false;
	const items = next as ActionItem[];
	setActionsSignal(items);
	flush();
	pushPersist(items);
	return true;
}

/** 版が変わった時だけ当てる（5s ごとの push で編集中の値が書き戻され caret が飛ぶため）。
 rev は !== で比べる — daemon 再起動で 1 に戻る。 */
let appliedRev = 0;

let activeScope = "";
export const [importingLegacy, setImportingLegacy] = createSignal(false);
export function importLegacyActions(): void {
	setImportingLegacy(true);
	flush();
	pushPersist(actions());
}
const scopedPending = new Map<string, {items: ActionItem[]; removed: string[]}>();

export function applyActionsFromDaemon(items: unknown, rev: unknown, scope?: string, imported = false): void {
	if (scope !== undefined && scope !== activeScope) {
		scopedPending.set(activeScope, {items: actions().filter(i => isLocalId(i.id)), removed: [...pendingRemovals]});
		activeScope = scope;
		setImportingLegacy(false);
		const pending = scopedPending.get(scope);
		setActionsSignal(pending?.items ?? []);
	flush();
		pendingRemovals.clear();
		for (const id of pending?.removed ?? []) pendingRemovals.add(id);
		setEditingId(null);
	flush();
		appliedRev = 0;
	}
	if (imported) setImportingLegacy(false);
	const r = typeof rev === "number" && Number.isFinite(rev) ? rev : 0;
	if (r === 0) return;
	if (r === appliedRev) return; // 同じ版 = 内容も同じ。編集中の行を撃ち返さない
	appliedRev = r;

	const incoming = normalizeActions(items, newActionId);

	for (const id of [...pendingRemovals]) {
		if (!incoming.some((i) => i.id === id)) pendingRemovals.delete(id);
	}
	const next = incoming.filter((i) => !pendingRemovals.has(i.id));
	for (const mine of actions()) {
		if (isLocalId(mine.id) && mine.atlas_id &&
			!incoming.some(i => i.id === mine.id || i.client_id === mine.id)) next.push(mine);
	}

	// 編集中の行は手元を優先する。未送信の新規行は incoming に居ないので、足し戻さないと打っている最中に消える。
	const editing = editingId();
	if (editing !== null) {
		const mine = actions().find((i) => i.id === editing);
		if (mine) {
			const at = next.findIndex((i) => i.id === editing || i.client_id === editing);
			if (at >= 0) {
				const receipt = next[at];
				next[at] = {...mine, id: receipt.id, client_id: receipt.client_id};
				setEditingId(receipt.id);
			}
			else next.push(mine);
		}
	}
	setActionsSignal(next);
	flush();
}

export function appendAction(bucket: BucketId, after?: string): string {
	const inBucket = itemsIn(actions(), bucket);
    const at = after ? inBucket.findIndex((i) => i.id === after) : -1;
	const prev = at >= 0 ? inBucket[at] : inBucket[inBucket.length - 1];
	const next = at >= 0 ? inBucket[at + 1] : undefined;
	const created: ActionItem = {
		id: newActionId(),
		text: "",
		bucket,
		order: orderBetween(prev?.order ?? null, next?.order ?? null),
	};
	commitActions([...actions(), created]);
	return created.id;
}

export function moveAction(id: string, dir: -1 | 1): readonly ActionItem[] {
	setActionMoveError("");
	const cur = actions();
	const self = cur.find((i) => i.id === id);
	if (!self) return cur;
	const inBucket = [...cur].sort((a,b) => a.order.localeCompare(b.order) || a.id.localeCompare(b.id));
	const at = inBucket.findIndex((i) => i.id === id);
	const swapAt = at + dir;
	if (swapAt < 0 || swapAt >= inBucket.length) return cur;
	if (inBucket.some((item, index) => index > 0 && item.order === inBucket[index - 1].order)) {
		if (inBucket.some(item => item.locked)) {
			setActionMoveError("旧一覧の順序を整理するには、先に Creo でメモのロックを解除してください。");
			return cur;
		}
		[inBucket[at], inBucket[swapAt]] = [inBucket[swapAt], inBucket[at]];
		let previous: string | null = null;
		return inBucket.map(item => {
			const order = orderBetween(previous, null);
			previous = order;
			return { ...item, order };
		});
	}

	const target = inBucket[swapAt];
	const beyond = inBucket[swapAt + dir];
	const order =
		dir === -1
			? orderBetween(beyond?.order ?? null, target.order)
			: orderBetween(target.order, beyond?.order ?? null);
	return cur.map((i) => (i.id === id ? { ...i, order } : i));
}

export function moveToBucket(
	id: string,
	bucket: BucketId,
): readonly ActionItem[] {
	const cur = actions();
	const self = cur.find((i) => i.id === id);
	if (!self || self.bucket === bucket) return cur;
	const last = itemsIn(cur, bucket).at(-1);
	const order = orderBetween(last?.order ?? null, null);
	return cur.map((i) => (i.id === id ? { ...i, bucket, order } : i));
}

export function removeAction(id: string): readonly ActionItem[] {
	const cur = actions();
	if (!cur.some((i) => i.id === id)) return cur;
	if (!isLocalId(id)) pendingRemovals.add(id);
	return cur.filter((i) => i.id !== id);
}

export function setActionText(id: string, text: string): readonly ActionItem[] {
	const cur = actions();
	const self = cur.find((i) => i.id === id);
	if (!self || self.text === text) return cur;
	return cur.map((i) => (i.id === id ? { ...i, text } : i));
}

export function setActionDone(id: string, done: boolean): readonly ActionItem[] {
	const cur = actions();
	const self = cur.find((i) => i.id === id);
	if (!self || (self.done ?? false) === done) return cur;
	return cur.map((i) => (i.id === id ? { ...i, done } : i));
}
