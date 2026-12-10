import { resolve, visibleIds, type Layout } from "@chronista-club/creo-ui-layout";
import { describe, expect, it } from "vitest";
import {
	boardKeyOf,
	chatHostId,
	enterShare,
	initialLaneLayout,
	lanePaneRefs,
	laneScope,
	newPaneChoices,
	renamePane,
	sessionOfHostId,
	hostIdForMode,
	stowPane,
	stowedIds,
	syncPaneColumns,
	termHostId,
	unstowPane,
} from "./lane-panes";
import { boardKey } from "./board-handler";
import { layoutEngine } from "./layout-host";

const TERM = termHostId(1);
const CHAT = chatHostId(1);

describe("initialLaneLayout（A6: boot は空 — host の身元が session になった）", () => {
	it("pane ゼロ（session 一覧の到着まで id を作れない = 覆う host も存在しない）", () => {
		const r = resolve(initialLaneLayout());
		expect(Object.keys(r)).toEqual([]);
		expect(r["lane-host"]).toBeUndefined();
	});
});

describe("lanePaneRefs（roster = session 一覧 × 各 mode、doc 50 §4.6 A6）", () => {
	it("mode ごとに kind が決まる（root=tui は Console、非 root=chat は chat pane）", () => {
		expect(
			lanePaneRefs([
				{ key: 1, agent: "claude", root: true, mode: "tui" },
				{ key: 3, agent: "codex", mode: "gui" },
			]),
		).toEqual([
			{ id: "term-session-1", label: "cc#1", session: 1, kind: "term" },
			{ id: "chat-session-3", label: "cdx#3", session: 3, kind: "chat" },
		].map((v) => expect.objectContaining(v)));
	});

	it("全 session が chat（root も chat = 旧 mode==chat 相当）", () => {
		expect(
			lanePaneRefs([
				{ key: 1, agent: "claude", root: true, mode: "gui" },
				{ key: 3, agent: "codex", mode: "gui" },
			]),
		).toEqual([
			{ id: "chat-session-1", label: "cc#1", session: 1, kind: "chat" },
			{ id: "chat-session-3", label: "cdx#3", session: 3, kind: "chat" },
		].map((v) => expect.objectContaining(v)));
	});

	it("A6 の核心: 非 root も term になれる（term が 2 枚並ぶ = 旧実装では不可能だった形）", () => {
		expect(
			lanePaneRefs([
				{ key: 1, agent: "claude", root: true, mode: "tui" },
				{ key: 2, agent: "claude", mode: "tui" },
				{ key: 3, agent: "codex", mode: "gui" },
			]).map((p) => p.id),
		).toEqual(["term-session-1", "term-session-2", "chat-session-3"]);
	});

	it("mode 欠落（旧 SP）は tui に倒す（従来の既定 = tui）", () => {
		expect(
			lanePaneRefs([{ key: 1, agent: "claude", root: true }]).map((p) => p.id),
		).toEqual([TERM]);
	});

	it("session なし = 空 roster（board 無しなら pane ゼロ）", () => {
		expect(lanePaneRefs([]).map((p) => p.id)).toEqual([]);
	});

	it("board が open × docked: mode を問わず末尾に board pane が並ぶ（doc 55 §5.1）", () => {
		expect(
			lanePaneRefs([{ key: 1, agent: "claude", root: true, mode: "tui" }], true).map(
				(p) => p.id,
			),
		).toEqual([TERM, "lane-board"]);
		expect(
			lanePaneRefs([{ key: 1, agent: "claude", root: true, mode: "gui" }], true).map(
				(p) => p.id,
			),
		).toEqual(["chat-session-1", "lane-board"]);
	});

	it("board が閉 or float（既定）は tiling に board pane を出さない（doc 55 §5.1）", () => {
		const s = [{ key: 1, agent: "claude", root: true, mode: "tui" as const }];
		expect(lanePaneRefs(s, false).map((p) => p.id)).toEqual([TERM]);
		expect(lanePaneRefs(s).map((p) => p.id)).toEqual([TERM]);
	});

	it("code pane は session 群の後・board の前（コードブラウザ P1）", () => {
		const s = [{ key: 1, agent: "claude", root: true, mode: "tui" as const }];
		expect(lanePaneRefs(s, true, true).map((p) => p.id)).toEqual([
			TERM,
			"lane-code",
			"lane-board",
		]);
		expect(lanePaneRefs(s, false, true).map((p) => p.id)).toEqual([
			TERM,
			"lane-code",
		]);
		expect(lanePaneRefs(s).map((p) => p.id)).toEqual([TERM]);
	});

	it("kind が pane の種類を運ぶ（session の有無では判別できない）", () => {
		const refs = lanePaneRefs(
			[
				{ key: 1, agent: "claude", root: true, mode: "tui" },
				{ key: 3, agent: "codex", mode: "gui" },
			],
			true,
		);
		expect(refs.map((p) => p.kind)).toEqual(["term", "chat", "board"]);
		expect(refs.filter((p) => p.session !== undefined).map((p) => p.kind)).toEqual([
			"term",
			"chat",
		]);
	});
});

describe("renamePane（in-place 変身 — doc 50 §4.6 A6 ②）", () => {
	const base = () => ({
		structure: {
			columns: [
				{ panes: ["a"] },
				{ panes: ["chat-session-16"] },
				{ panes: ["term-session-21"] },
			],
		},
		attention: { a: 0.2, "chat-session-16": 0.5, "term-session-21": 0.3 },
	});

	it("列の位置と share を保ったまま id だけ差し替える", () => {
		const out = renamePane(base(), "chat-session-16", "term-session-16");
		expect(out.structure.columns.map((c) => c.panes)).toEqual([
			["a"],
			["term-session-16"],
			["term-session-21"],
		]);
		expect(out.attention["term-session-16"]).toBe(0.5);
		expect(out.attention["chat-session-16"]).toBeUndefined();
		expect(out.attention.a).toBe(0.2);
		expect(out.attention["term-session-21"]).toBe(0.3);
	});

	it("居ない id / 同一 id は layout を触らない（冪等）", () => {
		const b = base();
		expect(renamePane(b, "not-there", "x")).toBe(b);
		expect(renamePane(b, "a", "a")).toBe(b);
	});

	it("往復すると元に戻る（chat→tui→chat で位置が漂わない）", () => {
		const once = renamePane(base(), "chat-session-16", "term-session-16");
		const back = renamePane(once, "term-session-16", "chat-session-16");
		expect(back).toEqual(base());
	});
});

describe("boardKeyOf（address → board キーの写像。'vp:board-view' / 'vp:board-presence' 突合の seam）", () => {
	it("⚠️ board-handler の boardKey と同じ文字列を作る（対の写像を往復で固定）", () => {
		expect(boardKeyOf("vantage-point/root")).toBe(boardKey("vantage-point", null));
		expect(boardKeyOf("vantage-point/lead")).toBe(boardKey("vantage-point", null));
		expect(boardKeyOf("vantage-point/sub/foo")).toBe(
			boardKey("vantage-point", "foo"),
		);
		expect(boardKeyOf("vantage-point/wing/bar")).toBe(boardKey("vantage-point", "bar"));
	});
	it("⚠️ repo が違えば別のキー（root lane は全 repo が 'main' を名乗る）", () => {
		expect(boardKeyOf("vantage-point/root")).not.toBe(boardKeyOf("nexus/root"));
		expect(boardKeyOf("repo-a/sub/stack-land")).not.toBe(
			boardKeyOf("repo-b/sub/stack-land"),
		);
	});
	it("同じ repo の同じ lane は同じキー（address の綴り違いを吸収する）", () => {
		expect(boardKeyOf("vp/root")).toBe(boardKeyOf("vp/lead"));
		expect(boardKeyOf("vp/sub/x")).toBe(boardKeyOf("vp/wing/x"));
	});
	it("未知形は その repo の main に倒す（board は最悪 main board に出す側）", () => {
		expect(boardKeyOf("weird")).toBe(boardKey("weird", null));
	});
});

describe("chatHostId / sessionOfHostId（往復）", () => {
	it("往復が恒等", () => {
		expect(sessionOfHostId(chatHostId(7))).toBe(7);
	});
	it("term pane / 未知 id は null", () => {
		expect(sessionOfHostId(termHostId(1))).toBeNull();
		expect(sessionOfHostId("chat-session-x")).toBeNull();
	});
});

describe("hostIdForMode（mode → host id の唯一の写像）", () => {
	it("chat は chat host、それ以外（tui / 不明）は term host", () => {
		expect(hostIdForMode(5, "gui")).toBe(chatHostId(5));
		expect(hostIdForMode(5, "tui")).toBe(termHostId(5));
		expect(hostIdForMode(5, undefined)).toBe(termHostId(5));
	});

	it("**tui を chat に倒さない**（focus 側 2 箇所が chat 決め打ちだった退行の固定）", () => {
		for (const mode of ["tui", undefined] as const) {
			expect(hostIdForMode(9, mode)).not.toBe(chatHostId(9));
		}
	});
});

describe("syncPaneColumns（layout 列 ↔ roster の同期、tiling 既定）", () => {
	it("新しい pane は右端に列 append、**可視で入場**（enterShare = 可視 raw 平均）", () => {
		const l = syncPaneColumns(initialLaneLayout(), [TERM, CHAT]);
		expect(l.structure.columns.map((c) => c.panes)).toEqual([[TERM], [CHAT]]);
		expect(l.attention[CHAT]).toBe(1);
		expect(l.attention[TERM]).toBe(1);
		const r = resolve(l);
		expect(r[CHAT]?.rect.w).toBeCloseTo(0.5);
	});

	it("消えた pane の列は除去される（既存の attention は保たれる）", () => {
		const grown = syncPaneColumns(initialLaneLayout(), [TERM, CHAT, chatHostId(2)]);
		const shrunk = syncPaneColumns(grown, [TERM, CHAT]);
		expect(shrunk.structure.columns.map((c) => c.panes)).toEqual([[TERM], [CHAT]]);
		expect(chatHostId(2) in shrunk.attention).toBe(false);
	});

	it("冪等（sync → sync は不動点）", () => {
		const once = syncPaneColumns(initialLaneLayout(), [TERM, CHAT]);
		expect(syncPaneColumns(once, [TERM, CHAT])).toEqual(once);
	});

	it("再入場も可視（roster から外れた pane が戻る = attention 記録は消えている → enterShare）", () => {
		const noTerm = syncPaneColumns(initialLaneLayout(), [CHAT]);
		expect(TERM in noTerm.attention).toBe(false);
		const back = syncPaneColumns(noTerm, [TERM, CHAT]);
		expect(back.attention[TERM]).toBeGreaterThan(0);
	});

	it("term pane は ids に含める限り常在（refs 側が必ず先頭に置く前提の裏）", () => {
		const l = syncPaneColumns(initialLaneLayout(), [TERM]);
		expect(l.structure.columns).toEqual([{ panes: [TERM] }]);
	});
});

describe("enterShare（入場 share = 可視 raw 平均、creo-ui-layout admit と同じ規則）", () => {
	it("可視 pane が居なければ 1", () => {
		expect(enterShare({ structure: { columns: [] }, attention: {} })).toBe(1);
	});
	it("可視 pane の raw 平均（非可視 0 は数えない）", () => {
		expect(
			enterShare({
				structure: { columns: [{ panes: ["a", "b", "c"] }] },
				attention: { a: 1, b: 0.5, c: 0 },
			}),
		).toBeCloseTo(0.75);
	});
});

describe("lane scope（doc 47 §3: 構成は lane ごと）", () => {
	it("scope key は lane ごとに分かれ、配置は独立に動く", () => {
		const a = laneScope("proj/root");
		const b = laneScope("proj/sub/w1");
		expect(a).not.toBe(b);

		layoutEngine.update(a, () => syncPaneColumns(initialLaneLayout(), [TERM, CHAT]));
		layoutEngine.update(b, () => syncPaneColumns(initialLaneLayout(), [TERM, CHAT]));
		layoutEngine.update(a, (l) => syncPaneColumns(l, [TERM]));

		expect(visibleIds(layoutEngine.current(a))).toEqual([TERM]);
		expect(visibleIds(layoutEngine.current(b)).sort()).toEqual([CHAT, TERM].sort());
	});
});

describe("newPaneChoices（doc 46 P2 要件 4: Engine × Mode）", () => {
	it("chat 非対応 engine は gui を出さない（行き止まりを作らない）", () => {
		const choices = newPaneChoices([
			{ name: "claude", label: "Claude", chat_capable: true },
			{ name: "shell", label: "Shell", chat_capable: false },
		]);
		expect(choices).toEqual([
			{ engine: "claude", engineLabel: "Claude", mode: "tui", quick: false },
			{ engine: "claude", engineLabel: "Claude", mode: "gui", quick: false },
			{ engine: "shell", engineLabel: "Shell", mode: "tui", quick: true },
		]);
	});

	it("設定で隠した枠は出さない・⌘D の起動先には quick の印を付ける", () => {
		const choices = newPaneChoices(
			[
				{ name: "claude", chat_capable: true },
				{ name: "shell", chat_capable: false },
			],
			{
				order: [],
				hidden: [
					{ engine: "claude", mode: "tui" },
					{ engine: "shell", mode: "tui" },
				],
				quick: { engine: "claude", mode: "gui" },
			},
		);
		expect(choices).toEqual([
			{ engine: "claude", engineLabel: "claude", mode: "gui", quick: true },
		]);
	});

	it("割り当てなし（quick: null）ならどの行にも印を付けない", () => {
		const choices = newPaneChoices([{ name: "shell", chat_capable: false }], {
			order: [],
			hidden: [],
			quick: null,
		});
		expect(choices.map((c) => c.quick)).toEqual([false]);
	});

	it("設定の並び（order）で engine を並べ替える — agents_list の配列そのものは触らない", () => {
		const agents = [
			{ name: "claude", chat_capable: true },
			{ name: "shell", chat_capable: false },
		];
		const choices = newPaneChoices(agents, { order: ["shell", "claude"], hidden: [], quick: null });
		expect(choices.map((c) => `${c.engine}/${c.mode}`)).toEqual(["shell/tui", "claude/tui", "claude/gui"]);
		expect(agents.map((a) => a.name)).toEqual(["claude", "shell"]);
	});

	it("label 未設定なら agent 名をそのまま出す", () => {
		const choices = newPaneChoices([{ name: "codex", chat_capable: true }]);
		expect(choices.map((c) => c.engineLabel)).toEqual(["codex", "codex"]);
	});

	it("name が空の entry は捨てる（送っても解決できない）", () => {
		expect(newPaneChoices([{ name: "", chat_capable: true }])).toEqual([]);
	});

	it("chat_capable 未指定は非対応扱い（不明なら行き止まりを作らない側に倒す）", () => {
		const choices = newPaneChoices([{ name: "unknown" }]);
		expect(choices.map((c) => c.mode)).toEqual(["tui"]);
	});
});

describe("stowPane / unstowPane（Pane のしまうモード — creo mem_1CfbF4m1sGusje8oMouTu8）", () => {
	const two = (): Layout =>
		syncPaneColumns(initialLaneLayout(), [TERM, CHAT]);

	it("しまう = attention 0。構造は保ち、残りの 1 枚が全面になる", () => {
		const l = stowPane(two(), CHAT);
		expect(l.attention[CHAT]).toBe(0);
		expect(l.structure.columns.flatMap((c) => c.panes)).toEqual([TERM, CHAT]);
		expect(visibleIds(l)).toEqual([TERM]);
		expect(resolve(l)[TERM]?.rect.w).toBeCloseTo(1);
	});

	it("しまってある pane の一覧 = 構造に居て attention 0 のもの（roster 外は含めない）", () => {
		const l = stowPane(two(), CHAT);
		expect(stowedIds(l)).toEqual([CHAT]);
		expect(stowedIds(two())).toEqual([]);
	});

	it("戻す = しまう前の share に戻る（2 枚なら等分）。share を忘れていれば入場 share", () => {
		const before = two();
		const share = before.attention[CHAT] as number;
		const back = unstowPane(stowPane(before, CHAT), CHAT, share);
		expect(back.attention[CHAT]).toBe(share);
		expect(visibleIds(back)).toEqual([TERM, CHAT]);
		const fallback = unstowPane(stowPane(before, CHAT), CHAT, undefined);
		expect(fallback.attention[CHAT]).toBeGreaterThan(0);
	});

	it("roster 同期（session 増減）をまたいでも、しまった状態は保たれる", () => {
		const l = stowPane(two(), CHAT);
		const synced = syncPaneColumns(l, [TERM, CHAT, chatHostId(2)]);
		expect(synced.attention[CHAT]).toBe(0);
		expect(stowedIds(synced)).toEqual([CHAT]);
	});

	it("構造に居ない id / 既にしまってある id は冪等", () => {
		const l = two();
		expect(stowPane(l, "nope")).toEqual(l);
		expect(stowPane(stowPane(l, CHAT), CHAT)).toEqual(stowPane(l, CHAT));
	});
});
