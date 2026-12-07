import { beforeEach, describe, expect, it, vi } from "vitest";

type Store = typeof import("./store");

function raw(id: string, text: string) {
	return { id, text, done: false, bucket: "nexts" as const, order: "a" };
}

describe("applyActionsFromDaemon", () => {
	let store: Store;

	beforeEach(async () => {
		vi.resetModules();
		store = await import("./store");
	});

	it("keeps a submitted capture until its native receipt arrives", () => {
		store.commitActions([{ id: "act-capture", text: "保存待ち", bucket: "ideas", order: "a", atlas_id: "atlas-other", kind: null }]);
		store.applyActionsFromDaemon([raw("mem-existing", "既存")], 1);
		expect(store.actions().some(i => i.id === "act-capture")).toBe(true);
		store.applyActionsFromDaemon([{ ...raw("mem-created", "保存待ち"), client_id: "act-capture", atlas_id: "atlas-other", kind: null }], 2);
		expect(store.actions().map(i => i.id)).toEqual(["mem-created"]);
	});

	it("isolates pending captures when the Creo account changes", () => {
		store.applyActionsFromDaemon([], 1, "account-a");
		store.commitActions([{id:"act-a", text:"A のメモ", atlas_id:"atlas-a", bucket:"ideas", order:"a"}]);
		store.applyActionsFromDaemon([], 1, "account-b");
		expect(store.actions()).toEqual([]);
		store.applyActionsFromDaemon([], 2, "account-a");
		expect(store.actions().map(i => i.text)).toEqual(["A のメモ"]);
	});

	it("keeps one editable row when its capture receipt arrives", () => {
		store.commitActions([{id:"act-a",text:"最初",atlas_id:"atlas-a",bucket:"ideas",order:"a"}]);
		store.beginEditing("act-a");
		store.commitActions(store.setActionText("act-a", "編集中"));
		store.applyActionsFromDaemon([{id:"mem-a",client_id:"act-a",text:"最初",atlas_id:"atlas-a",bucket:"ideas",order:"a"}], 1);
		expect(store.actions()).toHaveLength(1);
		expect(store.actions()[0]).toMatchObject({id:"mem-a",text:"編集中"});
	});

	it("moves against visible neighbors across legacy buckets", () => {
		store.commitActions([{...raw("mem-a","A"),order:"a"},{...raw("mem-b","B"),bucket:"ideas",order:"b"},{...raw("mem-c","C"),order:"c"}]);
		store.commitActions(store.moveAction("mem-a",1));
		expect([...store.actions()].sort((a,b)=>a.order.localeCompare(b.order)).map(i=>i.id)).toEqual(["mem-b","mem-a","mem-c"]);
	});

	it("rev 0（未取得 / 未ログイン / 旧 daemon）では触らない", () => {
		store.commitActions([
			{ id: "act-local", text: "手元の思いつき", bucket: "ideas", order: "a" },
		]);
		store.applyActionsFromDaemon([raw("mem_1", "creo 側")], 0);
		expect(store.actions().map((i) => i.id)).toEqual(["act-local"]);
	});

	it("rev が上がったら当てる", () => {
		store.applyActionsFromDaemon([raw("mem_1", "一件目")], 1);
		expect(store.actions().map((i) => i.text)).toEqual(["一件目"]);

		store.applyActionsFromDaemon([raw("mem_1", "書き換えた")], 2);
		expect(store.actions().map((i) => i.text)).toEqual(["書き換えた"]);
	});

	it("⚠️ 同じ rev の再 push は当てない（編集中の行を撃ち返さない）", () => {
		store.applyActionsFromDaemon([raw("mem_1", "creo の内容")], 7);
		store.commitActions(store.setActionText("mem_1", "打鍵した途中"));
		store.applyActionsFromDaemon([raw("mem_1", "creo の内容")], 7);
		expect(store.actions()[0].text).toBe("打鍵した途中");
	});

	it("⚠️ daemon 再起動で rev が戻っても当てる（単調増加を仮定しない）", () => {
		store.applyActionsFromDaemon([raw("mem_1", "古い")], 9);
		store.applyActionsFromDaemon([raw("mem_1", "新しい")], 1);
		expect(store.actions()[0].text).toBe("新しい");
	});

	it("rev が数でない（版ズレ / 壊れた push）は未取得と同じ扱い", () => {
		store.commitActions([{ id: "act-local", text: "残る", bucket: "todos", order: "a" }]);
		store.applyActionsFromDaemon([raw("mem_1", "x")], undefined);
		store.applyActionsFromDaemon([raw("mem_1", "x")], "3");
		store.applyActionsFromDaemon([raw("mem_1", "x")], Number.NaN);
		expect(store.actions().map((i) => i.id)).toEqual(["act-local"]);
	});

	it("creo が空を返したら空になる（logout / 全消しが伝わる）", () => {
		store.applyActionsFromDaemon([raw("mem_1", "x")], 1);
		expect(store.actions()).toHaveLength(1);
		store.applyActionsFromDaemon([], 2);
		expect(store.actions()).toHaveLength(0);
	});

	it("creo 側の欠損（bucket / order なし）は normalizeActions が丸める", () => {
		store.applyActionsFromDaemon([{ id: "mem_1", text: "手で引き取った" }], 1);
		expect(store.actions()[0]).toMatchObject({
			id: "mem_1",
			bucket: "todos",
			order: "z",
		});
	});

	it("⚠️ 編集中の行は daemon push で上書きされない", () => {
		store.applyActionsFromDaemon([raw("mem_1", "creo の内容")], 1);
		store.beginEditing("mem_1");
		store.commitActions(store.setActionText("mem_1", "打鍵した途中"));
		store.applyActionsFromDaemon([raw("mem_1", "creo の内容")], 2);
		expect(store.actions()[0].text).toBe("打鍵した途中");
		store.endEditing("mem_1");
		store.applyActionsFromDaemon([raw("mem_1", "creo の内容")], 3);
		expect(store.actions()[0].text).toBe("creo の内容");
	});

	it("⚠️ 書きかけの新規行が push で消えない（creo にまだ居ないので incoming に無い）", () => {
		store.applyActionsFromDaemon([raw("mem_1", "既存")], 1);
		store.commitActions([
			...store.actions(),
			{ id: "act-new", text: "捕まえた途中", bucket: "ideas", order: "b" },
		]);
		store.beginEditing("act-new");
		store.applyActionsFromDaemon([raw("mem_1", "既存")], 2);
		expect(store.actions().map((i) => i.id)).toEqual(["mem_1", "act-new"]);
	});
});

describe("永続 payload", () => {
	let store: Store;
	let sent: { items: readonly unknown[]; removed: readonly string[] }[];

	beforeEach(async () => {
		vi.resetModules();
		store = await import("./store");
		sent = [];
		store.setActionPersist((p) => sent.push({ items: p.items, removed: p.removed }));
	});

	const last = () => sent[sent.length - 1];

	it("commit のたびに全件を載せる（差分ではない）", () => {
		store.applyActionsFromDaemon([raw("mem_1", "a"), raw("mem_2", "b")], 1);
		store.commitActions(store.setActionText("mem_1", "書き換え"));
		expect(last().items).toHaveLength(2);
		expect(last().removed).toEqual([]);
	});

	it("旧区画の並びキーが重複しても上下へ移動できる", () => {
		store.applyActionsFromDaemon([raw("A", "a0"), raw("B", "a0"), raw("C", "a0")], 1);
		store.commitActions(store.moveAction("C", -1));
		expect([...store.actions()].sort((a, b) => a.order.localeCompare(b.order) || a.id.localeCompare(b.id)).map(a => a.id)).toEqual(["A", "C", "B"]);
	});

	it("重複順序の再採番でロック行を書き換えない", () => {
		store.applyActionsFromDaemon([{...raw("A", "a"), locked: true}, raw("B", "b"), raw("C", "c")], 1);
		const before = store.actions();
		expect(store.moveAction("C", -1)).toBe(before);
	});

	it("⚠️ 消した id は `removed` に明示して載る（不在からは推論させない）", () => {
		store.applyActionsFromDaemon([raw("mem_1", "a"), raw("mem_2", "b")], 1);
		store.commitActions(store.removeAction("mem_2"));
		expect(last().removed).toEqual(["mem_2"]);
		expect(last().items.map((i) => (i as { id: string }).id)).toEqual(["mem_1"]);
	});

	it("⚠️ 削除は daemon の一覧から消えるまで載り続ける（coalesce で落ちない）", () => {
		store.applyActionsFromDaemon([raw("mem_1", "a"), raw("mem_2", "b")], 1);
		store.commitActions(store.removeAction("mem_2"));
		store.applyActionsFromDaemon([raw("mem_1", "a"), raw("mem_2", "b")], 2);
		expect(store.actions().map((i) => i.id)).toEqual(["mem_1"]);
		store.commitActions(store.setActionText("mem_1", "x"));
		expect(last().removed).toEqual(["mem_2"]);

		store.applyActionsFromDaemon([raw("mem_1", "a")], 3);
		store.commitActions(store.setActionText("mem_1", "y"));
		expect(last().removed).toEqual([]);
	});

	it("creo に無い行（local id）の削除は要求を出さない", () => {
		store.commitActions([{ id: "act-1", text: "手元だけ", bucket: "ideas", order: "a" }]);
		store.commitActions(store.removeAction("act-1"));
		expect(last().removed).toEqual([]);
	});

	it("⚠️ 編集中の新規行は送らない（id が差し替わって足元が入れ替わるのを防ぐ）", () => {
		store.commitActions([{ id: "act-1", text: "捕", bucket: "ideas", order: "a" }]);
		store.beginEditing("act-1");
		store.commitActions(store.setActionText("act-1", "捕まえ"));
		expect(last().items).toHaveLength(0);

		store.endEditing("act-1");
		expect(last().items.map((i) => (i as { id: string }).id)).toEqual(["act-1"]);
	});

	it("編集中でも既存行（creo id）は送る（id は変わらないので安全）", () => {
		store.applyActionsFromDaemon([raw("mem_1", "a")], 1);
		store.beginEditing("mem_1");
		store.commitActions(store.setActionText("mem_1", "書き換え"));
		expect(last().items).toHaveLength(1);
	});
});
