/**
 * app pane（Conversation / Devices / empty）の **DOM 切替**。
 *
 * doc 53 §6.5 の World A 畳み込みで `main_area.rs` の inline `<script>` から移設した。
 *
 * ## この module が持つもの / 持たないもの
 *
 * 持つのは「kind → どの DOM pane を active にするか」まで。
 * **`window.setActivePane` は持たない** — 配置（app-panes）・LaneHeader・board を含む
 * 完全な切替は `entry.tsx` が 1 本の関数として組み立て、window に載せる。
 *
 * 旧構成では ここが `window.setActivePane` を定義し、`entry.tsx` が **wrap** して layout を
 * 足す 2 段だった。あれは「DOM 切替は World A、layout は World B」という**世界の分断が理由**の
 * 形で、World A が消えた（#921）時点で意味を失っていた。2 段は wrap 側の install を
 * DOMContentLoaded まで遅らせる必要（= 被 wrap 側が後から定義される順序依存）も生んでいた。
 */
import {
	APP_PANE_REGISTRY,
	type AppPaneId,
	EMPTY_APP_PANE,
	appPaneOfKind,
} from "./app-pane-registry";

/**
 * Rust `push_active_view` が運ぶ payload。
 *
 * `kind` / `pane_id` / `chat` は本 module（DOM 切替）が読み、残りは
 * `entry.tsx` 側（LaneHeader の lane 文脈）が読む。1 つの payload を 2 つの関心が
 * 分けて読む形なので、型はここに 1 つ置いて両方から参照する。
 */
export interface ActivePaneInfo {
	kind?: string | null;
	pane_id?: string | null;
	/** doc 33: chat lane (gui) フラグ。xterm を持たない lane の placeholder 抑止に使う。 */
	chat?: boolean;
	// ↓ Conversation 共通ヘッダ用 lane 文脈（setActivePane 相乗り、creo memo `vp-pane-common-header`）
	lane_name?: string | null;
	cwd?: string | null;
	branch?: string | null;
	/** active engine の session id（tui の session chip 供給路。gui は event が上書き）。 */
	session_id?: string | null;
	/** root session の agent（= slot に載る engine 種別、chip prefix 導出用: "claude" / "codex" /
	 *  "grok" 等）。doc 39 P4-C: Rust push_active_view が agent_name（root の engine）優先で解決
	 *  済み（cross-engine root でも chip prefix が slot の engine を映す）。無ければ lane 固定 agent。 */
	agent?: string | null;
}

// ========= Architecture v4: Lane / Agent 切替 API =========
// Rust → JS で active Lane / component を切替。kind が null の場合は empty 状態を表示。
// doc 52 §10 wave 0: board は app pane を退役（board pane = lane tiling へ）。
//
// kind の解決は pane kind registry（app-pane-registry.ts、doc 87 §8.2）1 枚から引く。
// ここが読むのは `domId`（"pane-lane" 等 = 可視性の gate）、entry.tsx の配置が読むのは
// `id`（"lane" 等 = `data-app-pane` = 配置の座標系）— 顔ぶれは同じ表の同じ行から引く。

/**
 * setActivePane の行き先（純関数。entry.tsx の `applyActivePane` が分岐に使う）。
 *
 * - `empty`: 何も選んでいない（info 無し / kind 無し / empty）
 * - `lane`: lane の切替（lane pane の kind + lane address）。配置の記憶と LaneHeader が追従する
 * - `visit`: lane 以外の pane の訪問（一時 view。✕ で出発点の配置へ戻る）。address の無い lane も
 *   ここ — lane pane を出し、lane が無い時の placeholder を見せる
 * - `unknown`: 表に無い kind（退役した board 等）。呼び手が警告して empty に倒す
 */
export type ActivePaneRoute =
	| { to: "empty" }
	| { to: "lane"; address: string }
	| { to: "visit"; paneId: AppPaneId }
	| { to: "unknown"; kind: string };

export function activePaneRouteOf(info: ActivePaneInfo | null): ActivePaneRoute {
	const kind = info?.kind;
	if (!kind) return { to: "empty" };
	const pane = appPaneOfKind(APP_PANE_REGISTRY, kind);
	if (!pane) return { to: "unknown", kind };
	if (pane.id === "empty") return { to: "empty" };
	if (pane.id === "lane" && info?.pane_id) return { to: "lane", address: info.pane_id };
	return { to: "visit", paneId: pane.id };
}

/**
 * kind に対応する DOM pane を active にし、showLane を追随させる。
 *
 * `entry.tsx` が組み立てる `window.setActivePane` の **前半**（DOM の可視性）。後半（配置・
 * LaneHeader・board）は entry.tsx 側が続けて行う。
 */
export function applyPaneSwitch(info: ActivePaneInfo | null): void {
	// kind 無し・表に無い kind は empty の pane に落ちる（DOM は「何か 1 枚」が active である必要がある）
	const pane = appPaneOfKind(APP_PANE_REGISTRY, info?.kind) ?? EMPTY_APP_PANE;
	const targetId = pane.domId;
	for (const el of document.querySelectorAll(".pane")) {
		const isActive = el.id === targetId;
		el.classList.toggle("active", isActive);
	}
	if (pane.id === "lane") {
		// per-(lane, session) instance を切替 (= showLane(address))。 pane_id は Lane address。
		// showLane が空なら lane-empty placeholder を出す。 chat (gui) lane は xterm を
		// 持たない (ChatView が内容) ので、 その旨を渡して placeholder 抑止させる。
		//
		// window 経由なのは、この API が Rust からも名前で呼ばれる契約だから（term.ts 参照）。
		try {
			(
				window as unknown as {
					showLane?: (a: string | null, isChat: boolean) => void;
				}
			).showLane?.(info?.pane_id ?? null, !!info?.chat);
		} catch (_) {}
	}
}

/**
 * bundle 到達 stage の runtime 検査（VP-140 diagnostic）。
 * DevTools console から `window.vpBundleProbe()` で呼ぶ。
 */
export function installBundleProbe(): void {
	(window as unknown as { vpBundleProbe: () => unknown }).vpBundleProbe = () => {
		const w = window as unknown as Record<string, unknown>;
		const paneTerminal = document.querySelector("#pane-lane");
		return {
			bundleStatus: w.vpBundleStatus,
			vpAppLayoutDefined: typeof w.vpAppLayout !== "undefined",
			setActivePaneDefined: typeof w.setActivePane === "function",
			// Rust → JS の押し込みは envelope 1 本（`window.vpDispatch`）に集約された。
			// ⚠️ 旧 `ensureLaneDefined` はここで消した — `window.ensureLane` は
			// `installTerm()` の戻り値経由になり window から外れたので、**bundle が完全に
			// 正常でも常に false** を返す状態だった（診断ツール自身が嘘をつく）。
			vpDispatchDefined: typeof w.vpDispatch === "function",
			showLaneDefined: typeof w.showLane === "function",
			laneInstancesSize:
				w.__vpLanes instanceof Map ? w.__vpLanes.size : "no __vpLanes",
			paneCount: document.querySelectorAll("[data-app-pane]").length,
			paneTerminalOpacity: paneTerminal
				? getComputedStyle(paneTerminal).opacity
				: null,
		};
	};
	console.info(
		"[vp-bundle] vpBundleProbe registered (call window.vpBundleProbe() in console)",
	);
}
