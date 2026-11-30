/**
 * lane-panes — lane 内 tiling を creo-ui-layout の場に写す（doc 49 LE-P4 PR2 → doc 51 §1 A1）。
 *
 * 旧 pane-shell.ts（doc 46 P1 の PaneLayout / LaneLayouts / PaneShell）の後継。
 * lane ごとの独立状態は engine の **scope**（`lane:<addr>`）がそのまま担う — 旧
 * LaneLayouts（lane → PaneLayout の Map）は scope key に畳まれて消える。
 *
 * ## 層の分離（CLAUDE.md: data / calculations / actions）
 *
 * - **data**: session 由来の動的 refs（`lanePaneRefs`）。静的 refs は board だけ（A6 で term も session 単位に）
 * - **calculations**: `lanePaneRefs` / `syncPaneColumns` / `newPaneChoices` — 純関数（vitest で固定）
 * - **actions**: `installLanePanes` — engine 購読 + DOM への反映（display / rect / class）
 *
 * ## 投影規則
 *
 * - 非表示 pane は **display:none**（旧 `.pane-minimized` と同じ畳み方）。lane-host の
 *   xterm は今日までこの隠し方で運用されてきた実績に合わせ、app-panes（全面透明方式）
 *   とは意図的に流儀を変えない
 * - keyboard focus は protocol の関心外（LE-20）— focus ring は本 module の状態で持つ
 * - **表示は既定 tiling**（doc 51 §1、mako 2026-07-24 — 同時注視）。session pane は既定で
 *   並び、新しい pane は可視 raw 平均の share で入場する（creo-ui-layout `admit` と同じ
 *   入場規則）。「畳んで取っておく」中間状態と下端の帯（pane chip）は退役 —
 *   旧「1 枚ずつ = showOnly」（mako 2026-07-21）は doc 47 §1 決着までの暫定だった
 *
 * ## pane の顔ぶれ（roster）と Mode の関係（doc 50 §4.6 A6）
 *
 * **roster = session 一覧 × 各 session の mode**。1 session = 1 Pane（doc 46 §1.5）で、
 * mode がその Pane の kind（term = tui の PTY 面 / chat = gui の構造化面）を決める。
 *
 * 同じ session の term / chat 同時 2 枚は**原理的に不可**（1 往復路 = Active な化身 高々 1。
 * tui = TUI 常駐、gui = headless stream-json、切替 = resume handoff）。roster が
 * session ごとに 1 枚しか作らないので、この不変条件は構造で保たれる。
 *
 * > pre-A6 は xterm が lane に 1 枚しか無く、term になれるのは root だけだった。そのため
 * > roster は lane 単位の console_mode で決まっていた（mode==tui なら Console 1 枚 + 非 root の
 * > chat、mode==chat なら全部 chat）。A6 で xterm が (lane, session) へ re-key され、この
 * > 制約と lane 単位 mode の概念は消えた。
 */

import { readPaneStowState, type PaneStowState } from "./pane-stow-state";
import { repoOfAddress, subNameOfAddress } from "./lane-address";
import { diveDirection, replayMotion } from "./spatial-motion";
import {
	type Layout,
	resolve,
	setShare,
} from "@chronista-club/creo-ui-layout";
import { boardKey } from "./board-handler";
import { layoutEngine } from "./layout-host";
import { installPaneResizers } from "./pane-resize";
import { focusedOf } from "./console";
import { sessionChipPrefix } from "./LaneHeader";

/** lane に並ぶ Pane の 1 参照（id = host 要素の DOM id）。 */
export type PaneRef = {
	id: string;
	label: string;
	/** session pane なら session key（doc 46 §1.5 session ↔ Pane 1:1）。board pane は無し。
	 *  ⚠️ **kind の代用にしないこと** — A6 以前は「session を持つ = chat pane」が成り立ち、
	 *  `session !== undefined` が判別に使えたが、A6 で term pane も session を持つように
	 *  なったのでこの対応は壊れた。種類は `kind` を見る。 */
	session?: number;
	/** この pane の種類（doc 50 §4.6 A6）。host を誰が作るか / 何を mount するかが変わる:
	 *  - `term`: host は World A（xterm）が所有。SolidJS は名札だけを差し込む
	 *  - `chat`: host も中身も SolidJS が作る
	 *  - `board`: lane に 1 枚の静的 host（session と直交）
	 *  - `code`: コードブラウザ（P1）。board と同族の lane に 1 枚・session 直交の静的 host。
	 *    中身は SolidJS（CodePane.tsx）、開閉 SSOT は code-view.ts */
	kind: "term" | "chat" | "board" | "code";
	/** session pane の engine 名（rail にしまったときのアイコン用）。 */
	agent?: string;
};

/** roster の入力になる session の最小形（'vp:conversation-sessions' bus の 1 要素）。
 *  doc 50 §4.6 A6: `mode` がこの session の見え方（term / chat）を決める **唯一の入力**。
 *  欠落（旧 SP）は "tui" に倒す（従来の既定 = tui）。 */
export type PaneSession = {
	key: number;
	agent: string;
	root?: boolean;
	mode?: "tui" | "gui";
};

/**
 * term pane の host DOM id（World A の `ensureTermHost` と対）。
 *
 * **身元は session**（root も例外にしない）。初版は root だけ静的 `#lane-host` を使っていたが、
 * それは host を **role** に縛る形で、root 付け替えで id が session 間で入れ替わる → World A は
 * 生成時の host を握り続けるので **DOM 位置と focus が旧 root に残留**した
 * （team-b 7 回目 2026-07-25）。role で識別子を決めない、が守る不変条件。
 */
export function termHostId(session: number): string {
	return `term-session-${session}`;
}

/** term host の class（World A `ensureTermHost` が付ける値と対。roster 外の掃除に使う）。 */
export const TERM_HOST_CLASS = "term-session-host";

/**
 * session の mode から pane host id を決める **唯一の写像**。
 *
 * この写像は roster 導出 / mode 切替の rename / focus 解決の 3 箇所で要る。各所で
 * `mode === "gui" ? … : …` を書くと**片方だけ古くなる** — 実際 focus 側 2 箇所が chat 決め打ちの
 * まま残り、term が focused の lane で focus ring が別 pane に付いていた（team-b 8 回目
 * 2026-07-25）。mode 不明（旧 SP wire）は tui に倒す = 従来の既定。
 */
export function hostIdForMode(
	session: number,
	mode: "tui" | "gui" | undefined,
): string {
	return mode === "gui" ? chatHostId(session) : termHostId(session);
}

/** board（board）の pane。lane-host と同じく **lane に 1 枚の静的 host**（board は lane-scoped で
 *  1 lane 1 枚、表示 lane は常に 1 つ = xterm と同じ性質。動的生成は不要、位置決めだけ動く）。
 *  roster（tiling）に載るのは **user が開いて docked のときだけ**（doc 55 §5.1 — presence
 *  駆動は item 永続化で退役。float 投影のときは tiling の外で board-view.ts が rect を書く）。 */
export const BOARD_PANE_REF: PaneRef = {
	id: "lane-board",
	label: "Board",
	kind: "board",
};

/** code pane（コードブラウザ P1）。board と同じく **lane に 1 枚の静的 host**・session 直交。
 *  roster 参加は「user が開いているとき」（float form は無いので board より単純 — open 1 bit）。 */
export const CODE_PANE_REF: PaneRef = {
	id: "lane-code",
	label: "Code",
	kind: "code",
};

/** chat session pane の host DOM id。表示中 lane の host にだけ使う（lane 切替で作り直すため
 *  lane を id に含めない — DOM には常に 1 lane 分しか存在しない） */
export function chatHostId(session: number): string {
	return `chat-session-${session}`;
}

/** host DOM id → session key（chatHostId の逆写像。term pane / 未知 id は null）。 */
export function sessionOfHostId(id: string): number | null {
	const m = id.match(/^chat-session-(\d+)$/);
	return m ? Number(m[1]) : null;
}

/** lane address（`<repo>/root` | `<repo>/sub/<name>`）→ board のキー。
 *
 *  ⚠️ **キーの合成は `boardKey` 1 本に畳んである**。ここは「address という別の入力形」から
 *  同じキー空間へ写す薄い adapter でしかない。合成を 2 箇所に持つと、board の中身（board-handler）
 *  と view 状態（board-view / 本 module）が**無音で別々の箱**を使い始める（`board_key_round_trip`
 *  の test がこの一致を固定している）。
 *
 *  ⚠️ **repo 次元を落とさない**（2026-08-04 の board 混線と同じ穴）。全 repo の root lane は
 *  同じ `'main'` を名乗るので、lane 名だけで持つと「repo A で board を開いたまま B へ移ると
 *  B でも開いていて、位置まで共有される」になる。 */
export function boardKeyOf(address: string): string {
	// ⚠️ 分解は `lane-address.ts` の 1 箇所（旧実装は `/sub/` を探す形で、canonical では
	// 全 lane が lead のキーに集約されていた）。
	return boardKey(repoOfAddress(address), subNameOfAddress(address));
}

/** lane の pane の顔ぶれ（純関数、doc 50 §4.6 A6）。
 *
 *  **各 session の mode がその session の Pane kind を決める** — 1 session = 1 Pane
 *  （doc 46 §1.5）で、term / chat は同じ往復路の見え方違い。同じ session が 2 枚になることは
 *  原理的に無い（1 往復路 = Active な化身 高々 1）ので、旧実装の「mode で排他にする」規則は
 *  不要になった（あれは「term になれるのは root だけ」という物理制約の投影だった）。
 *
 *  board pane は engine session と直交する lane-level の面なので、mode を問わず
 *  **user が開いて docked のとき**末尾に足す（doc 55 §5.1 — 旧「非空なら自動」は item
 *  永続化で退役。開いていても float 投影なら tiling には入らない = board-view.ts の領分）。 */
export function lanePaneRefs(
	sessions: readonly PaneSession[],
	boardInTiling = false,
	codeInTiling = false,
): PaneRef[] {
	const sessionPanes = sessions.map((v): PaneRef => {
		const label = `${sessionChipPrefix(v.agent)}#${v.key}`;
		const kind = v.mode === "gui" ? "chat" : "term";
		return { id: hostIdForMode(v.key, v.mode), label, session: v.key, kind, agent: v.agent };
	});
	// 並び = sessions → code → board。code（コードブラウザ）は作業対象に近いので
	// session 群の直後、board（掲示板）は従来どおり末尾。
	return [
		...sessionPanes,
		...(codeInTiling ? [CODE_PANE_REF] : []),
		...(boardInTiling ? [BOARD_PANE_REF] : []),
	];
}

/** 入場 share = 可視 pane の raw 平均（creo-ui-layout `admit` の既定と同じ規則。
 *  可視 pane が居なければ 1）。tiling 既定の実体 — 新 pane は畳まれず、並んで生まれる。 */
export function enterShare(layout: Layout): number {
	const vis = Object.values(layout.attention).filter((v) => v > 0);
	if (vis.length === 0) return 1;
	return vis.reduce((a, b) => a + b, 0) / vis.length;
}

/** layout の列を refs に同期する（純関数）。
 *  - refs に居るが structure に無い pane: 右端に列 append、**可視で入場**（enterShare —
 *    tiling 既定。旧「attention 0 = chip に生えるだけ」は帯とともに退役）
 *  - structure に居るが refs から消えた pane（closed session / roster 除外）: 列から除去
 *  往復（sync → sync）は不動点 = 冪等 */
export function syncPaneColumns(layout: Layout, ids: readonly string[]): Layout {
	const want = new Set(ids);
	const columns = layout.structure.columns
		.map((c) => ({ panes: c.panes.filter((v) => want.has(v)) }))
		.filter((c) => c.panes.length > 0);
	const present = new Set(columns.flatMap((c) => c.panes));
	const enter = enterShare(layout);
	const attention: Record<string, number> = {};
	for (const id of ids) {
		if (!present.has(id)) columns.push({ panes: [id] });
		attention[id] = layout.attention[id] ?? enter;
	}
	return { structure: { columns }, attention };
}

/** pane の id を **その場で**差し替える（純関数、doc 50 §4.6 A6 ② の in-place 変身の実体）。
 *
 *  mode 切替は「同じ往復路の見え方が変わる」だけなのに、host id は変わる
 *  （`chat-session-16` ⇄ `lane-host` / `term-session-16`）。素直に roster 同期に任せると
 *  **1 枚消えて 1 枚が右端に入場**する扱いになり、列の位置と share を失う
 *  （2026-07-25 実機: chat→tui で pane が右端の細い列に飛んだ = 「立ち上がっていない」ように見えた）。
 *  列の中で id だけ書き換えれば、位置・幅・並び順が保たれて「その場で変身」に見える。
 *
 *  `fromId` が居ない（既に置換済 / boot 窓）ときは layout を触らない = 冪等。 */
export function renamePane(layout: Layout, fromId: string, toId: string): Layout {
	if (fromId === toId) return layout;
	if (!layout.structure.columns.some((c) => c.panes.includes(fromId))) return layout;
	const columns = layout.structure.columns.map((c) => ({
		panes: c.panes.map((v) => (v === fromId ? toId : v)),
	}));
	const attention = { ...layout.attention };
	if (fromId in attention) {
		attention[toId] = attention[fromId] as number;
		delete attention[fromId];
	}
	return { structure: { columns }, attention };
}

/**
 * Pane をしまう（純関数、creo mem_1CfbF4m1sGusje8oMouTu8）。
 *
 * attention を 0 にするだけ — 構造（列）は保つので、戻したとき同じ位置に帰る。可視の投影は
 * 既存の規律（attention 0 = display:none、残りが再配分）に乗る。doc 55 §3「畳む欲求は
 * layout の関心」: data 層（session / board）には触れない view 層の状態。
 * 構造に居ない id / 既に 0 の id は layout を返すだけ（冪等）。
 */
export function stowPane(layout: Layout, id: string): Layout {
	if (!layout.structure.columns.some((c) => c.panes.includes(id))) return layout;
	if ((layout.attention[id] ?? 0) <= 0) return layout;
	return { ...layout, attention: { ...layout.attention, [id]: 0 } };
}

/**
 * しまった Pane を戻す（純関数）。`share` = しまう前の attention（呼び手が覚えている）。
 * 覚えていなければ入場 share（可視 raw 平均 = 新 pane と同じ規則）。
 */
export function unstowPane(layout: Layout, id: string, share: number | undefined): Layout {
	if (!layout.structure.columns.some((c) => c.panes.includes(id))) return layout;
	const next = share !== undefined && share > 0 ? share : enterShare(layout);
	// attention は生の重み — しまう前の値をそのまま戻せば元の比率に帰る（setShare は比率を
	// 再計算する別の操作なので使わない）
	return { ...layout, attention: { ...layout.attention, [id]: next } };
}

/** しまってある Pane の id（構造に居て attention 0 のもの。roster 外は含めない）。 */
export function stowedIds(layout: Layout): string[] {
	return layout.structure.columns
		.flatMap((c) => c.panes)
		.filter((id) => (layout.attention[id] ?? 0) <= 0);
}

/**
 * ③ の 1 回きりの印（`data-dive` / `data-unstowing`）を消すまでの時間。keyframe（200〜220ms）より
 * 長くとる — 印は animation の再生には要らず、消すのは次の回に頭から鳴らし直すため。
 */
const MOTION_CLEAR_MS = 260;

/** 要件 3: フォーカスの視認 ring（CSS は main_area.rs `#lane-panes > .pane-focused`） */
export const CLASS_FOCUSED = "pane-focused";

/** lane → engine scope key（doc §12: scope 分離で app 全体 engine と入れ子両立） */
export function laneScope(lane: string): string {
	return `lane:${lane}`;
}

/**
 * 初期配置: **空**（pane は session 一覧の到着後に `syncPaneColumns` で生える）。
 *
 * doc 50 §4.6 A6 で host の身元が session になったため、**boot 時点では id を作れない**
 * （root の session key を知るのが session 一覧の到着後）。旧実装は静的 `#lane-host` を
 * 1 枚全面で置いていたが、それは role ベース命名の産物だった。
 *
 * 空で困らないのは、host が無い間は**覆うものが無い**から（boot 窓に空の chat host が xterm を
 * 覆う #880 系と同じ「無い host は覆えない」の形）。World A が `ensureLane` で host を作った
 * 時点では inline rect が未設定 = CSS の `inset:0` で全面 — 1 枚構成なら結果は旧既定と同じで、
 * 2 枚以上でも roster 到着で即座に並ぶ。
 */
export function initialLaneLayout(): Layout {
	return { structure: { columns: [] }, attention: {} };
}

/** 消えていた Pane に focus を当て直す時の share（2 枚構成なら等分に戻る） */
const RESTORE_SHARE = 0.5;

/** 新 Pane の選択肢 1 つ（doc 46 P2 要件 4: Engine × Mode）。 */
export type NewPaneChoice = {
	/** agent 名（`conversation` / `codex` / `grok` …）。 */
	engine: string;
	/** 表示名（engine の人間可読名）。 */
	engineLabel: string;
	mode: "tui" | "gui";
};

/**
 * Engine × Mode の総当たりを作る（doc 46 P2 要件 4、純関数）。
 *
 * `chatCapable` が false の engine は **gui（chat）を出さない** — chat host を持たない
 * engine で chat Pane を作ると「作れるが submit がエラーになるだけ」の行き止まりになる
 * （doc 38 Phase 3 が tab の「+」で同じ判断をしている）。tui（tui）は login shell に
 * 流し込むだけなのでどの engine でも成立する。
 */
export function newPaneChoices(
	agents: readonly { name: string; label?: string; chat_capable?: boolean }[],
): NewPaneChoice[] {
	const out: NewPaneChoice[] = [];
	for (const s of agents) {
		if (!s.name) continue;
		const engineLabel = s.label && s.label.length > 0 ? s.label : s.name;
		out.push({ engine: s.name, engineLabel, mode: "tui" });
		if (s.chat_capable) out.push({ engine: s.name, engineLabel, mode: "gui" });
	}
	return out;
}

/** 表示中 lane に対する操作面（lane の指定は setActiveLane に一本化）。 */
export interface LanePanesController {
	/** 表示 lane を切り替え、その lane の配置を DOM へ写し直す（doc 47 §3） */
	setActiveLane(lane: string): void;
	/** focus を当てる。消えていた Pane を指したら復元も行う（旧 PaneLayout.focus）。
	 *  まだ生えていない pane（boot 窓）は保留し、session 一覧の到着時に当て直す。
	 *  reveal=false は lane 切替時の自動 focus（しまった pane は開かない）。 */
	focusPane(paneId: string, reveal?: boolean): void;
	/** Pane をしまう（rail の縦中央へ。残りが広がる）。'vp:pane-stow' の受け口でもある。 */
	stowPane(paneId: string): void;
	/** しまった Pane を中央に戻す（しまう前の share。忘れていれば入場 share）。 */
	unstowPane(paneId: string): void;
}

export interface LanePanesDeps {
	/** Pane host 要素の解決（id → 要素）。テストから差し替え可能にするため関数で受ける */
	hostOf: (id: string) => HTMLElement | null;
	/** chat session host を生やす親（#lane-panes）。動的 pane は render が生成/破棄する */
	container: HTMLElement;
	/** chat session pane の中身を host に mount する（chatview.mountSession）。返り値 = dispose */
	mountChat: (host: HTMLElement, lane: string, session: number) => () => void;
	/** term pane の名札を host に差し込む（doc 50 §4.6 A6 ②）。返り値 = dispose。
	 *
	 *  host（`#lane-host` / `#term-session-<n>`）と中の xterm は World A の持ち物なので、
	 *  **名札 DOM を足すだけ**にとどめる（xterm container には触れない — doc 33 §8）。
	 *  xterm を名札の高さぶん下げるのは World A 側の CSS（`.has-term-plate`）。 */
	mountTermPlate: (host: HTMLElement, lane: string, session: number) => () => void;
}

/**
 * lane panes を DOM に配線する（actions）。engine の notify（将来の AI / MCP 駆動も
 * 含む）で表示 lane の scope が動けば再描画される。
 */
export function installLanePanes(deps: LanePanesDeps): LanePanesController {
	let activeLane: string | null = null;
	let sidebarSelection: { lane: string; session: number } | null = null;
	const revealSidebarSelection = () => {
		const selected = sidebarSelection;
		if (!selected || selected.lane !== activeLane) return;
		const session = sessionsByLane.get(selected.lane)?.find(s => s.key === selected.session);
		if (!session) return; // roster がまだ届いていない。
		sidebarSelection = null;
		// Lane 切替の既定 focus が済んだ後に、明示選択を適用する。
		queueMicrotask(() => {
			if (activeLane === selected.lane) controller.focusPane(hostIdForMode(session.key, session.mode));
		});
	};
	document.addEventListener("vp:session-select", e => {
		const selected = (e as CustomEvent<{lane: string; session: number}>).detail;
		if (!selected?.lane || !Number.isInteger(selected.session) || selected.session < 1) return;
		sidebarSelection = selected;
		revealSidebarSelection();
	});

	const resizers = installPaneResizers(deps.container, next => {
		if (activeLane) layoutEngine.update(laneScope(activeLane), () => next);
	}, () => {
		if (activeLane) {
			layoutEngine.settle(laneScope(activeLane), "human");
			persistStow();
		}
	});
	/** lane → focus を持つ pane id（LE-20: focus は場の外 = module 状態） */
	const focusById = new Map<string, string>();
	/** lane → (pane id → しまう前の attention)。instance ごとの session.json に永続化。 */
	const stowedShare = new Map<string, Map<string, number>>();
	const pendingRestore = new Map<string, PaneStowState>();
	let restoreReady = false;
	let restoring = false;
	const lastSaved = new Map<string, string>();
	const persistStow = (): void => {
		if (!restoreReady || restoring || !activeLane || pendingRestore.has(activeLane)) return;
		const layout = layoutEngine.current(laneScope(activeLane));
		const ids = new Set(stowedIds(layout));
		const shares = Object.fromEntries(
			[...(stowedShare.get(activeLane) ?? [])].filter(([id]) => ids.has(id)),
		);
		stowedShare.set(activeLane, new Map(Object.entries(shares)));
		const state: PaneStowState = { version: 1, layout, shares };
		const serialized = JSON.stringify(state);
		if (lastSaved.get(activeLane) === serialized) return;
		const ipc = (globalThis as unknown as { ipc?: { postMessage(m: string): void } }).ipc;
		if (!ipc) return;
		ipc.postMessage(JSON.stringify({ t: "pane:stow", lane: activeLane, state }));
		lastSaved.set(activeLane, serialized);
	};
	/** lane → 直近に rail へ流した stowed 一覧の指紋（変化時だけ dispatch）。 */
	const lastStowedPush = new Map<string, string>();
	/** lane → session 一覧（'vp:conversation-sessions' の鏡。roster は各 session の mode から導出）。
	 *  doc 50 §4.6 A6: lane 単位 console_mode の鏡（旧 `modeByLane`）は退役 — 見え方は
	 *  session の属性になったので、lane 単位の mode を持つ理由が無くなった。 */
	const sessionsByLane = new Map<string, PaneSession[]>();
	/** board flat key（'main' / sub 名）→ view 状態（'vp:board-view' の鏡、doc 55）。
	 *  board-view.ts が user 操作（開閉 / form 切替）で dispatch する。roster に入るのは
	 *  open && docked のときだけ。float は tiling の外（rect は board-view が書く）。
	 *  キーは `(repo, lane)` の合成なので、lookup は boardKeyOf(address) で写して引く。 */
	const boardViewByLane = new Map<
		string,
		{ open: boolean; form: "float" | "docked" }
	>();
	/** code pane（コードブラウザ）の view 状態。SSOT は code-view.ts、ここは roster 判定用の
	 *  写し（`vp:code-view` 購読で追随）。キーは board と同じ `(repo, lane)` 合成。 */
	const codeViewByLane = new Map<string, { open: boolean }>();
	/** 表示中 lane の動的 host の dispose（host id → SessionChatView の unmount） */
	const dynDisposers = new Map<string, () => void>();
	/** focusPane が「まだ生えていない pane」を指した時の保留先（boot 窓: applyConsoleMode は
	 *  session 一覧の到着前に走る）。到着時に 1 回だけ当てて消費する。 */
	let pendingFocus: string | null = null;

	/** pane が layout の構造に居るか（focus の前提確認）。 */
	const paneExists = (scope: string, id: string): boolean =>
		layoutEngine.current(scope).structure.columns.some((c) => c.panes.includes(id));

	const refsOf = (lane: string): PaneRef[] => {
		const key = boardKeyOf(lane);
		const v = boardViewByLane.get(key);
		const c = codeViewByLane.get(key);
		return lanePaneRefs(
			sessionsByLane.get(lane) ?? [],
			!!v && v.open && v.form === "docked",
			!!c && c.open,
		);
	};

	/** 表示中 lane の board が float 投影中か（stray 掃除の除外判定に使う）。 */
	const boardFloating = (): boolean => {
		if (!activeLane) return false;
		const v = boardViewByLane.get(boardKeyOf(activeLane));
		return !!v && v.open && v.form === "float";
	};

	// boot 既定の同期描画（旧 PaneShell.dock() 相当）は退役 — A6 で host が session 単位に
	// なり、boot 時点に描く相手（静的 host）が存在しなくなった。host は World A が
	// `ensureLane` で作り、位置は session 一覧の到着で `syncPaneColumns` が書く。

	/** scope の初期化（未訪問 lane は Console 全面で始める）。戻り値は scope key */
	const ensure = (lane: string): string => {
		const scope = laneScope(lane);
		if (layoutEngine.current(scope).structure.columns.length === 0) {
			layoutEngine.update(scope, () => initialLaneLayout());
		}
		return scope;
	};

	/** roster を layout 列へ写す（sessions / mode どちらの変化でも通る一本道）。
	 *  構造の同期は「人の配置」でも「AI の提案」でもないデータ追従 = author は 'scene' */
	const syncRoster = (lane: string): void => {
		const scope = ensure(lane);
		// roster 未着の空配列で保存済みの列を消さない。
		const saved = pendingRestore.get(lane);
		if (saved && sessionsByLane.has(lane)) {
			pendingRestore.delete(lane);
			layoutEngine.update(scope, () => saved.layout);
		}
		layoutEngine.update(scope, (l) =>
			syncPaneColumns(
				l,
				refsOf(lane).map((v) => v.id),
			),
		);
		layoutEngine.settle(scope, "scene");
	};

	/** 表示中 lane の session pane を refs に同期する（doc 50 §4.6 A6 で term も対象に）。
	 *
	 *  kind で扱いが分かれる:
	 *  - **chat**: host も中身も SolidJS。無ければ生成 + mount、消えたら dispose + DOM 除去。
	 *    生成直後は display:none（render が可視性を決めるまで何も覆わない — #880 の教訓）
	 *  - **term**: host は World A（xterm）の持ち物なので**作らない・消さない**。名札だけを
	 *    host に差し込み、消えたら名札だけ外す（xterm 本体には触れない = doc 33 §8 の境界）
	 */
	const syncDynHosts = (lane: string, refs: PaneRef[]): void => {
		const want = new Map(
			refs
				.filter((v) => v.session !== undefined && v.kind !== "board")
				.map((v) => [v.id, v]),
		);
		// 消えた pane の後始末（chat は host ごと、term は名札だけ）
		for (const [id, dispose] of [...dynDisposers]) {
			if (want.has(id)) continue;
			dispose();
			dynDisposers.delete(id);
			// chat host は SolidJS が作ったものなので除去する。term host は World A の
			// 持ち物なので残す（dispose 側が名札 DOM だけを片付ける）。
			const host = deps.hostOf(id);
			if (host?.classList.contains("chat-session-host")) host.remove();
		}
		// 足りない pane の mount
		for (const [id, ref] of want) {
			if (dynDisposers.has(id)) continue;
			const session = ref.session as number;
			if (ref.kind === "chat") {
				const host = document.createElement("div");
				host.id = id;
				host.className = "chat-session-host";
				host.style.display = "none";
				deps.container.appendChild(host);
				dynDisposers.set(id, deps.mountChat(host, lane, session));
			} else {
				// term: host は World A が ensureLane で用意する。まだ無ければ次の同期に回す
				// （boot 窓 — session 一覧が先に届き、xterm 生成が後になることがある）。
				const host = deps.hostOf(id);
				if (!host) continue;
				dynDisposers.set(id, deps.mountTermPlate(host, lane, session));
			}
		}
	};

	const visibleOf = (scope: string, refs: PaneRef[]): string[] => {
		const resolved = layoutEngine.resolved(scope);
		return refs
			.filter((v) => {
				const r = resolved[v.id];
				return !!r && r.rect.w > 0 && r.rect.h > 0;
			})
			.map((v) => v.id);
	};

	const render = (): void => {
		if (!activeLane) return;
		const lane = activeLane;
		const refs = refsOf(lane);
		syncDynHosts(lane, refs);
		const scope = laneScope(lane);
		const resolved = layoutEngine.resolved(scope);
		const visible = visibleOf(scope, refs);
		resizers.sync(scope, layoutEngine.current(scope));
		// focus が消えた Pane を指していたら残った先頭へ（focus を失わせない）
		const stored = focusById.get(lane);
		const focused = stored && visible.includes(stored) ? stored : (visible[0] ?? null);

		for (const p of refs) {
			const el = deps.hostOf(p.id);
			if (!el) continue;
			const r = resolved[p.id];
			const isVisible = visible.includes(p.id);
			// 投影規則: 非表示 = display:none（旧 .pane-minimized と同じ畳み方 — 冒頭 doc）
			el.style.display = isVisible ? "" : "none";
			if (isVisible && r) {
				el.style.left = `${r.rect.x * 100}%`;
				el.style.top = `${r.rect.y * 100}%`;
				el.style.width = `${r.rect.w * 100}%`;
				el.style.height = `${r.rect.h * 100}%`;
			}
			el.classList.toggle(CLASS_FOCUSED, isVisible && p.id === focused);
		}
		// ⚠️ roster **外**の host を明示的に隠す。上のループは roster しか触らないため、roster
		// から外れた host は「見えないのに display のまま」他 host の下に残る。DOM から消して
		// はいけない（term host は World A の xterm を保持する境界規律、doc 33 §8。#lane-board も
		// 静的 host を作り直さない）が、隠さないと中身の viewport（xterm の overflow-y:scroll +
		// 巨大 scrollback / board の overflow-y:auto）が同じ矩形に残り、WebKit の async-scroll
		// hit-test が**奥の見えない viewport に wheel を奪う** — 手前の pane が「wheel 不動 /
		// PgDn は動く」になる（2026-07-24 実機再現）。
		//
		// A6 で term host が session 単位（動的）になったので、**静的 id 1 つでは足りない**
		// （旧 `#lane-host` だけ見ていた）。DOM に居る term host を全数走査して roster 外を畳む。
		const strays: HTMLElement[] = [];
		// board: roster 外でも **float 投影中は隠さない**（doc 55 — display / rect は
		// board-view.ts が所有。ここで display:none を書くと二重書き手の競合になる）。
		const board = deps.hostOf(BOARD_PANE_REF.id);
		if (
			board &&
			!refs.some((p) => p.id === BOARD_PANE_REF.id) &&
			!boardFloating()
		)
			strays.push(board);
		// code pane: roster 外なら無条件で畳む（board と違い float が無いので例外なし）。
		// ⚠️ 漏れると roster 外の透明 viewport が hit-test に残り wheel を奪う（#899 と同型）。
		const code = deps.hostOf(CODE_PANE_REF.id);
		if (code && !refs.some((p) => p.id === CODE_PANE_REF.id)) strays.push(code);
		for (const el of deps.container.querySelectorAll<HTMLElement>(
			`.${TERM_HOST_CLASS}`,
		)) {
			if (!refs.some((p) => p.id === el.id)) strays.push(el);
		}
		for (const el of strays) {
			el.style.display = "none";
			el.classList.toggle(CLASS_FOCUSED, false);
		}
		// しまった pane の一覧を rail へ（変化時だけ）。roster に居て attention 0 のもの
		const ids = new Set(stowedIds(layoutEngine.current(scope)));
		const panes = refs
			.filter((p) => ids.has(p.id))
			.map((p) => ({ id: p.id, kind: p.kind, label: p.label, session: p.session, agent: p.agent }));
		const fp = JSON.stringify(panes);
		if (lastStowedPush.get(lane) !== fp) {
			lastStowedPush.set(lane, fp);
			document.dispatchEvent(new CustomEvent("vp:stowed-panes", { detail: { lane, panes } }));
		}
	};

	// 表示 lane の scope が外（AI / MCP / fleet / layout_set）から動いた時も追従する
	layoutEngine.subscribe((scope) => {
		if (activeLane && scope === laneScope(activeLane)) render();
	});

	document.addEventListener("vp:pane-stow-restore", (e) => {
		const payload = (e as CustomEvent<Record<string, unknown>>).detail;
		if (!payload || typeof payload !== "object") return;
		restoring = true;
		for (const [lane, value] of Object.entries(payload)) {
			const saved = readPaneStowState(value);
			if (!saved) continue;
			pendingRestore.set(lane, saved);
			const key = boardKeyOf(lane);
			if (saved.shares[BOARD_PANE_REF.id]) boardViewByLane.set(key, { open: true, form: "docked" });
			if (saved.shares[CODE_PANE_REF.id]) codeViewByLane.set(key, { open: true });
			stowedShare.set(lane, new Map(Object.entries(saved.shares)));
			// 静的 pane の所有者も復元する（次の lane 切替で閉状態に戻されない）。
			document.dispatchEvent(new CustomEvent("vp:restore-stowed-views", {
				detail: { lane: boardKeyOf(lane), ids: Object.keys(saved.shares) },
			}));
			if (lane === activeLane) {
				syncRoster(lane);
				render();
			}
		}
		restoring = false;
		restoreReady = true;
	});

	// session 一覧（repo truth の鏡、chatview.installChatView が dispatch）→ pane の顔ぶれを同期。
	// doc 46 §1.5 の実装点: session が増減すると pane / layout 列が追従する。
	document.addEventListener("vp:conversation-sessions", (e) => {
		const d = (
			e as CustomEvent<{ lane: string; sessions?: PaneSession[] }>
		).detail;
		if (!d?.lane) return;
		sessionsByLane.set(d.lane, d.sessions ?? []);
		revealSidebarSelection();
		if (d.lane !== activeLane) return; // 非表示 lane は一覧だけ更新（DOM は表示時に作る）
		syncRoster(d.lane);
		// 保留中の focus を消費する（boot 窓の救済）。保留先が「もう存在しない session の
		// host」なら、意図（= focused の chat pane を見せる）に読み替えて現 focused に当てる
		//（applyConsoleMode 時点の focusedOf は一覧未着で 1 に化けている事があるため）。
		if (pendingFocus !== null) {
			let target = pendingFocus;
			const refs = refsOf(d.lane);
			if (!refs.some((v) => v.id === target)) {
				// 保留先が現 roster に無い = 一覧未着で当てた id が古い。意図（focused
				// session の pane を見せる）に読み替える。⚠️ **その session の mode** で host が
				// 決まる — chat 決め打ちだと term が focused の lane で永久に解決しない
				// （pendingFocus が残り、focus ring が挿入順の先頭に誤爆する）。
				const focused = focusedOf(d.lane);
				const mode = sessionsByLane
					.get(d.lane)
					?.find((v) => v.key === focused)?.mode;
				target = hostIdForMode(focused, mode);
			}
			if (refs.some((v) => v.id === target)) {
				pendingFocus = null;
				focusById.set(d.lane, target);
			}
		}
		render();
		persistStow();
	});

	// session mode（見え方）の変化 → roster を同期（doc 50 §4.6 A6、旧 'vp:console-mode' の後継）。
	// 名札の kind badge → session_set_mode → repo → SessionModeApplied → vpConsole.setSessionMode が
	// この bus を撃つ。**当該 session の Pane kind が in-place で入れ替わる**（§4.6 ②）。
	document.addEventListener("vp:session-mode", (e) => {
		const d = (
			e as CustomEvent<{ lane: string; session: number; mode: "tui" | "gui" }>
		).detail;
		if (!d?.lane || !d.session) return;
		const list = sessionsByLane.get(d.lane);
		const entry = list?.find((v) => v.key === d.session);
		if (entry) entry.mode = d.mode;
		if (d.lane !== activeLane) return;
		// 見え方が変わると host id も変わる（chat-session-N ⇄ term-session-N）。
		// 変身の前後 = 反対の mode の host ⇄ 新しい mode の host。
		const prevId = hostIdForMode(d.session, d.mode === "gui" ? "tui" : "gui");
		const nextId = hostIdForMode(d.session, d.mode);
		// ⚠️ **roster 同期より先に**列の中で id を差し替える。順序を逆にすると
		// syncPaneColumns が「旧 id が消えた / 新 id が入場した」と解釈し、pane が右端の
		// 細い列に飛ぶ（2026-07-25 実機: chat→tui で「立ち上がっていない」ように見えた真因）。
		// 位置・幅・並び順を保ってこそ「その場で変身」になる。
		const shares = stowedShare.get(d.lane);
		const share = shares?.get(prevId);
		if (shares && share !== undefined) {
			shares.delete(prevId);
			shares.set(nextId, share);
		}
		layoutEngine.update(ensure(d.lane), (cur) => renamePane(cur, prevId, nextId));
		// focus も新しい host へ引き継ぐ（視線の連続性）。
		if (focusById.get(d.lane) === prevId) focusById.set(d.lane, nextId);
		syncRoster(d.lane);
		render();
		persistStow();
	});

	// board の view 状態（open / form）の変化 → roster を同期（doc 55 §5.1）。
	// board-view.ts が user 操作（Ctrl+Shift+B/N・取っ手・名札ボタン）で dispatch する。
	// dock 入場は enterShare、dock 退場は列除去 — reflow が起きるのはこの user 操作のときだけ
	// （doc 55 の reflow 規律）。
	document.addEventListener("vp:board-view", (e) => {
		const d = (
			e as CustomEvent<{ lane: string; open: boolean; form: "float" | "docked" }>
		).detail;
		if (!d?.lane) return;
		boardViewByLane.set(d.lane, { open: d.open, form: d.form });
		if (!activeLane || boardKeyOf(activeLane) !== d.lane) return;
		syncRoster(activeLane);
		render();
		persistStow();
	});

	// code pane（コードブラウザ）: code-view.ts の open 変化を roster に反映する
	// （vp:board-view の購読と同型。form が無いぶん detail は open だけ）。
	document.addEventListener("vp:code-view", (e) => {
		const d = (e as CustomEvent<{ lane: string; open: boolean }>).detail;
		if (!d?.lane) return;
		codeViewByLane.set(d.lane, { open: d.open });
		if (!activeLane || boardKeyOf(activeLane) !== d.lane) return;
		syncRoster(activeLane);
		render();
		persistStow();
	});

	// fresh（live 新着）の純化（doc 55 §5.2）: 表示は起こさない。docked で開いている
	// （= roster に居る）ときだけ現行の focus 寄せを継承する。float は常に最前面で focus の
	// 概念が無く、閉は取っ手 badge（board-view.ts）が知らせる。presence（非空）が roster を
	// 動かしていた旧経路は item 永続化で退役（doc 55 §5 — この event は通知 signal に転生）。
	document.addEventListener("vp:board-presence", (e) => {
		const d = (
			e as CustomEvent<{ lane: string; present: boolean; fresh?: boolean }>
		).detail;
		if (!d?.lane || !d.fresh) return;
		if (!activeLane || boardKeyOf(activeLane) !== d.lane) return;
		if (!refsOf(activeLane).some((p) => p.id === BOARD_PANE_REF.id)) return;
		// しまってある board は **戻さない**（AI 起点で reflow を起こさない — doc 55 の規律）。
		// rail のアイコンに badge を出すだけ
		if (stowedIds(layoutEngine.current(laneScope(activeLane))).includes(BOARD_PANE_REF.id)) {
			document.dispatchEvent(
				new CustomEvent("vp:pane-activity", {
					detail: { lane: activeLane, id: BOARD_PANE_REF.id },
				}),
			);
			return;
		}
		controller.focusPane(BOARD_PANE_REF.id);
	});

	// 名札（SessionPlate / code / board）の「しまう」と rail の「戻す」。lane 省略は表示 lane。
	document.addEventListener("vp:pane-stow", (e) => {
		const d = (e as CustomEvent<{ lane?: string; id: string }>).detail;
		if (!d?.id || (d.lane && d.lane !== activeLane)) return;
		controller.stowPane(d.id);
	});
	// rail からの一覧の要求（lane 切替時）。指紋を消して render で流し直す
	document.addEventListener("vp:stowed-panes-demand", (e) => {
		const d = (e as CustomEvent<{ lane: string }>).detail;
		if (!d?.lane || d.lane !== activeLane) return;
		lastStowedPush.delete(d.lane);
		render();
	});
	document.addEventListener("vp:pane-unstow", (e) => {
		const d = (e as CustomEvent<{ lane?: string; id: string }>).detail;
		if (!d?.id || (d.lane && d.lane !== activeLane)) return;
		controller.unstowPane(d.id);
	});

	const controller: LanePanesController = {
		setActiveLane(lane) {
			if (activeLane === lane) return;
			// 前 lane の動的 host を畳む。**除去してよいのは chat host だけ**（再 render が
			// 安価で、保持すると全 lane × 全 session ぶん DOM に堆積する）。
			//
			// ⚠️ term host は World A（xterm）の持ち物なので**残す** — 消すと lane 往復で
			// pane ごと失われる（doc 53 §6.5.0 ②、2026-07-26 実機）。`syncDynHosts` の
			// 後始末は種類を判別しているのに、こちらは A6（session = Pane で term も
			// `dynDisposers` に入った）以降も**旧前提のまま一律 remove** していた。
			// dispose 自体は両方に要る（term 側は名札 DOM だけを片付ける）。
			for (const [id, dispose] of dynDisposers) {
				dispose();
				const host = deps.hostOf(id);
				if (host?.classList.contains("chat-session-host")) host.remove();
			}
			dynDisposers.clear();
			pendingFocus = null; // 保留は旧 lane の意図 — 新 lane は applyConsoleMode が当て直す
			// ③ lead ⇄ sub の Fractal Dive。印を付けるのは器（#lane-panes）だけで、子の pane の親子と
			// 配置は動かさない（R1）。見た目は main_area.rs の keyframe
			const dive = diveDirection(activeLane, lane, (a) => subNameOfAddress(a) !== null);
			if (dive) replayMotion(deps.container, "dive", dive, MOTION_CLEAR_MS);
			activeLane = lane;
			revealSidebarSelection();
			lastStowedPush.delete(lane); // rail は lane 切替で空にする — 流し直す
			syncRoster(lane);
			render();
		},
		stowPane(paneId) {
			if (!activeLane) return;
			const scope = ensure(activeLane);
			const cur = layoutEngine.current(scope);
			if (!paneExists(scope, paneId) || (cur.attention[paneId] ?? 0) <= 0) return;
			const mem = stowedShare.get(activeLane) ?? new Map<string, number>();
			mem.set(paneId, cur.attention[paneId] as number);
			stowedShare.set(activeLane, mem);
			layoutEngine.update(scope, (l) => stowPane(l, paneId));
			layoutEngine.settle(scope, "human");
			render();
			persistStow();
		},
		unstowPane(paneId) {
			if (!activeLane) return;
			const scope = ensure(activeLane);
			if (!paneExists(scope, paneId)) return;
			const mem = stowedShare.get(activeLane);
			const share = mem?.get(paneId);
			mem?.delete(paneId);
			layoutEngine.update(scope, (l) => unstowPane(l, paneId, share));
			layoutEngine.settle(scope, "human");
			focusById.set(activeLane, paneId); // 戻した pane に視線を移す
			render();
			// ③ 右端の rail から回り込んで開く（render の後 — 動的 host はここで生えている）
			const host = deps.hostOf(paneId);
			if (host) replayMotion(host, "unstowing", "true", MOTION_CLEAR_MS);
			persistStow();
		},
		focusPane(paneId, reveal = true) {
			if (!activeLane) return;
			const scope = ensure(activeLane);
			if (!paneExists(scope, paneId)) {
				// まだ生えていない pane（boot 窓）— session 一覧の到着時に当てる
				pendingFocus = paneId;
				return;
			}
			if (!reveal && (stowedShare.get(activeLane)?.has(paneId) ||
				(layoutEngine.current(scope).attention[paneId] ?? 0) <= 0)) return;
			if (stowedShare.get(activeLane)?.has(paneId)) {
				controller.unstowPane(paneId);
				return;
			}
			if ((layoutEngine.current(scope).attention[paneId] ?? 0) <= 0) {
				// 消えていた pane を指したら復元も行う（旧 PaneLayout.focus と同じ）
				layoutEngine.update(scope, (l) => setShare(l, paneId, RESTORE_SHARE));
				layoutEngine.settle(scope, "human");
			}
			focusById.set(activeLane, paneId);
			render();
		},
	};
	return controller;
}
