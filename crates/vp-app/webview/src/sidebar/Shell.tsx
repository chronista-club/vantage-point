import { MidiPins, MIDI_PINS_CSS } from './MidiPins';
import { requestingLaneCount } from './lane-progress';
import { For, Show, createEffect, createMemo, type Component } from 'solid-js'
import { CreoIcon } from "@chronista-club/creo-ui-icons-web";
import { sidebar } from "./store";
import { sendIpc } from "./ipc";
import { sidebarError, reportSidebarError } from "./feedback";
import { sidebarForm } from "./form";
import { laneAddressKey } from "./lane";
import { resolveRepoOrder } from "./dnd";
import { ContextMenu } from "./ContextMenu";
import {
	deleteHintLabel,
	deleteHintVisible,
	laneSelectHintLabel,
	laneSelectHintVisible,
} from "./keybindings";
import { captureHintLabel, captureHintVisible } from "./directive-state";
import { WirePanel, WIRE_PANEL_CSS } from "./WirePanel";
import { SettingsPanel, SettingsPeek, SETTINGS_PANEL_CSS } from "./SettingsPanel";
import { LanePicker, LANE_PICKER_CSS } from "./LanePicker";
import { CommandPalette, COMMAND_PALETTE_CSS } from "./CommandPalette";
import { isRunningProcess } from "./classify";
import { LaneRow, SessionRow } from "./LaneRow";
import { RepoAccordion } from "./RepoAccordion";
import { MachineStrip } from "./DaemonWidget";
import { ACTIVITY_POINT_CSS } from "./ResponsePoint";
import { BucketList, ACTIONS_CSS } from "./actions-panel/BucketList";
import type { RepoPaneState } from "../generated/RepoPaneState";
import type { RailDef } from "@chronista-club/creo-ui/shells";
import { ShellRail, SHELL_RAIL_CSS } from "./ShellRail";
import { gearBadge, type DeviceSnapshot } from "../../devices";
import { SHELL_RAILS, type ShellRailId } from "./route";
import { clickRail, currentRail, currentRoute, showRail, useRouteSync } from "./route-store";

function flashProject(path: string): void {
	requestAnimationFrame(() => {
		const target = Array.from(
			document.querySelectorAll<HTMLElement>(".vp-proj"),
		).find((el) => el.getAttribute("data-path") === path);
		if (!target) return;
		target.scrollIntoView({ block: "nearest", behavior: "smooth" });
		target.classList.remove("vp-proj-flash");
		// reflow を挟んで animation を確実に再スタートさせる。
		void target.offsetWidth;
		target.classList.add("vp-proj-flash");
	});
}

export function Shell() {
	useRouteSync();

	const runningOrdered = createMemo(() =>
		resolveRepoOrder(sidebar.processes, sidebar.currents_order).filter(isRunningProcess),
	);

	// key に owner の展開と名簿の可視を含める: hidden の間は寄せられないので、見えた瞬間にもう 1 度寄せるため。
	const followKey = createMemo(() => {
		const addr = sidebar.active_lane_address;
		if (!addr) return "";
		const owner = sidebar.processes.find((p) =>
			sidebar.lanes_by_repo[p.path]?.some((l) => laneAddressKey(l) === addr),
		);
		const rosterShown = currentRail() === "lanes" && sidebarForm() === "full";
		return `${addr}|${owner?.expanded ? 1 : 0}|${rosterShown ? 1 : 0}`;
	});
	createEffect(followKey, (key) => {
			if (!key || key.endsWith("|0")) return;
			// 接尾辞は常に `|展開|名簿` の 4 文字。address 側を split しない（`|` を含んでも割れない）
			const addr = key.slice(0, -4);
			Array.from(document.querySelectorAll<HTMLElement>(".vp-lane-row"))
				.find((el) => el.getAttribute("data-address") === addr)
				?.scrollIntoView?.({ block: "nearest" });
		});

	let prevPaths = new Set<string>();
	let sawProjects = false;
	createEffect(() => sidebar.processes.map(p => ({ path: p.path })), procs => {
		const cur = new Set(procs.map((p) => p.path));
		if (!sawProjects) {
			if (cur.size > 0) sawProjects = true;
			prevPaths = cur;
			return;
		}
		const added = procs.filter((p) => !prevPaths.has(p.path));
		prevPaths = cur;
		if (added.length === 0) return;
		flashProject(added[added.length - 1].path);
	});

	return (
		<div class="vp-sidebar-shell">
      <Show when={sidebarError()}>
        <div role="alert" class="vp-operation-error">
          {sidebarError()}
          <button aria-label="エラーを閉じる" onClick={() => reportSidebarError(null)}>×</button>
        </div>
      </Show>
			<ShellRail
				registry={SHELL_RAIL_REGISTRY}
				pathname={currentRoute()}
				peekOpen={sidebarForm() === "full"}
				onSelect={(id) => clickRail(id as ShellRailId)}
				columnCenter={
					<Show when={sidebarForm() === "slim"}>
						<SlimBadges ordered={runningOrdered()} />
					</Show>
				}
				columnBottom={
					<Show when={sidebarForm() === "slim"}>
						<div
							class={["vp-slim-foot", { online: sidebar.activity.node_online }]}

							title={`daemon: ${sidebar.activity.node_online ? "online" : "offline"}`}
						/>
					</Show>
				}
				peekFooter={
					<MachineStrip />
				}
			/>

			<ContextMenu />


			<WirePanel />

			<SettingsPanel />

			<LanePicker />

			<CommandPalette />

			<Show when={deleteHintVisible()}>
				<div class="vp-delete-hint">
					<span class="vp-delete-hint-icon">⚠️</span>
					<span class="vp-delete-hint-label">{deleteHintLabel()}</span>
				</div>
			</Show>

			<Show when={laneSelectHintVisible()}>
				<div class="vp-lane-select-hint">
					<span class="vp-lane-select-hint-icon">🔢</span>
					<span class="vp-lane-select-hint-label">{laneSelectHintLabel()}</span>
					<span class="vp-lane-select-hint-help">Esc to cancel</span>
				</div>
			</Show>

			<Show when={captureHintVisible()}>
				<div class="vp-lane-select-hint">
					<span class="vp-lane-select-hint-icon">📝</span>
					<span class="vp-lane-select-hint-label">{captureHintLabel()}</span>
					<span class="vp-lane-select-hint-help">Esc to cancel</span>
				</div>
			</Show>
		</div>
	);
}

function repoLanes() {
	return sidebar.processes.flatMap(p => sidebar.lanes_by_repo[p.path] ?? []);
}

function worldLanes() {
	const path = sidebar.activity.world_path;
	return path ? sidebar.lanes_by_repo[path] ?? [] : [];
}

function WorldRailIcon() {
	const needsYou = () => requestingLaneCount(worldLanes()) > 0 ||
		worldLanes().some(l => sidebar.awaiting_input[laneAddressKey(l)]);
	return (
		<>
			<CreoIcon name="ph:globe-hemisphere-west" size={16} />
			<Show when={needsYou()}><span class="vp-rail-flag" aria-hidden="true" /></Show>
		</>
	);
}

function WorldPeek() {
	return (
		<>
			<header class="vp-sidebar-header">
				<span class="vp-sidebar-title"><CreoIcon name="ph:globe-hemisphere-west" size={12} /> WORLD</span>
			</header>
			<div class="vp-sidebar-list">
				<Show when={worldLanes().length} fallback={<div class="vp-hub-empty">World の接続を待っています</div>}>
					<For each={worldLanes()}>{lane => <>
						<LaneRow lane={lane} repoPath={sidebar.activity.world_path!} projectName="World" />
						<For each={lane.sessions?.sessions.filter(s => s.key !== lane.sessions?.root) ?? []}>{session =>
							<SessionRow lane={lane} repoPath={sidebar.activity.world_path!} session={session} />
						}</For>
					</>}</For>
				</Show>
				<div class="vp-sidebar-section-title">Connected Worlds</div>
				<div class="vp-hub-nodes">
					<Show when={sidebar.activity.hub_nodes.length} fallback={<div class="vp-hub-empty">接続先はありません</div>}>
						<For each={sidebar.activity.hub_nodes}>{peer => <div class="vp-hub-daemon">
							<span class={["vp-hub-daemon-dot", { offline: !peer.connected }]} title={peer.connected ? "online" : "offline"} />
							<span class="k">{peer.handle}</span>
						</div>}</For>
					</Show>
				</div>
			</div>
		</>
	);
}

function LanesPeek() {
	const ordered = createMemo(() =>
		resolveRepoOrder(sidebar.processes, sidebar.currents_order),
	);
	return (
		<>
			<header class="vp-sidebar-header">
				<span class="vp-sidebar-title"><CreoIcon name="ph:tree-structure" size={12} /> CURRENTs</span>
				<Show when={requestingLaneCount(repoLanes()) > 0}>
					<span class="vp-sidebar-requests" role="status">◆ 要求中 {requestingLaneCount(repoLanes())}</span>
				</Show>
				<button
					class="vp-sidebar-add"
					title="repo を登録"
					onClick={() => sendIpc({ t: "repo:add" })}
				>
					<CreoIcon name="ph:plus" size={13} />
				</button>
			</header>
			<MidiPins />

			<div class="vp-sidebar-list">
				<Show
					when={sidebar.processes.length > 0}
					fallback={
						/* repo 0 件では rail ごと隠れるので、この CTA が GUI から repo を登録する最後の入口になる。 */
						<button
							type="button"
							class="vp-sidebar-empty-cta"
							onClick={() => sendIpc({ t: "repo:add" })}
						>
							+ repo を登録
						</button>
					}
				>
					<section data-section="currents" aria-label="CURRENTs">
						<For each={ordered().filter(isRunningProcess)}>{proc => <RepoAccordion proc={proc} />}</For>
					</section>
					<Show when={ordered().some(p => !isRunningProcess(p))}>
						<details data-section="stopped" aria-label="PAUSED">
							<summary class="vp-sidebar-section-title"><CreoIcon name="ph:caret-right" size={10} class="vp-stopped-caret" />PAUSED {ordered().filter(p => !isRunningProcess(p)).length}</summary>
							<For each={ordered().filter(p => !isRunningProcess(p))}>{proc => <RepoAccordion proc={proc} />}</For>
						</details>
					</Show>
				</Show>
			</div>
		</>
	);
}

function ActionsPeek() {
	return (
		<div class="vp-creo-zone vp-actions-peek">
			<BucketList />
		</div>
	);
}

function LanesRailIcon() {
	const needsYou = () => {
		const lanes = repoLanes();
		return (
			requestingLaneCount(lanes) > 0 ||
			lanes.some((l) => sidebar.awaiting_input[laneAddressKey(l)])
		);
	};
	return (
		<>
			<CreoIcon name="ph:tree-structure" size={16} />
			<Show when={needsYou()}>
				<span class="vp-rail-flag" aria-hidden="true" />
			</Show>
		</>
	);
}

type GearState = "held" | "present" | "absent";

function gearState(g: DeviceSnapshot): GearState {
	if (g.held) return "held";
	return g.present ? "present" : "absent";
}

const GEAR_STATE_TITLE: Record<GearState, string> = {
	held: "VP で使用中",
	present: "lnx に接続中（VP では未使用）",
	absent: "未接続（既知の機材）",
};

/** Devices pane（main area の #device-list）の該当 Gear 行へ寄せる。同じ document（単一 WebView）にある。 */
function revealGear(gearId: string): void {
	Array.from(document.querySelectorAll<HTMLElement>("#device-list [data-midi-row]"))
		.find((el) => el.dataset.midiRow === gearId)
		?.scrollIntoView?.({ block: "nearest" });
}

/** Devices rail の peek — 設定の索引と同じリズムの静かな一覧。操作（使用の切替）は Devices pane 側に置く。 */
function DevicesPeek() {
	const gears = () => sidebar.devices ?? [];
	return (
		<>
			<header class="vp-sidebar-header">
				<span class="vp-sidebar-title"><CreoIcon name="ph:magnet" size={12} /> Devices</span>
				<Show when={gearBadge(gears())}>
					{(badge) => (
						<span
							class="vp-gear-count"
							title={`VP で使用中 ${badge().held} 台（lnx に接続中の ${badge().present} 台のうち）`}
						>
							{badge().held}/{badge().present}
						</span>
					)}
				</Show>
			</header>
			<div class="vp-sidebar-list vp-gear-list">
				<Show
					when={gears().length > 0}
					fallback={<div class="vp-sidebar-empty">機材はまだ見つかっていません</div>}
				>
					<For each={gears()}>
						{(g) => (
							<button
								type="button"
								class="vp-gear-row"
								data-gear={g.gear_id}
								data-gear-state={gearState(g)}
								title={`${g.name} — ${GEAR_STATE_TITLE[gearState(g)]}`}
								onClick={() => revealGear(g.gear_id)}
							>
								<span class="vp-gear-dot" aria-hidden="true" />
								<span class="vp-gear-name">{g.name}</span>
								<span class="vp-gear-state">{gearState(g)}</span>
							</button>
						)}
					</For>
				</Show>
			</div>
		</>
	);
}

const RAIL_VIEW: Record<ShellRailId, { icon: Component; peek: Component }> = {
	lanes: { icon: LanesRailIcon, peek: LanesPeek },
	world: { icon: WorldRailIcon, peek: WorldPeek },
	actions: { icon: () => <CreoIcon name="ph:tray" size={16} />, peek: ActionsPeek },
	devices: { icon: () => <CreoIcon name="ph:magnet" size={16} />, peek: DevicesPeek },
	settings: { icon: () => <CreoIcon name="ph:gear-six" size={16} />, peek: SettingsPeek },
};

export const SHELL_RAIL_REGISTRY: readonly RailDef[] = SHELL_RAILS.map((r) => ({
	id: r.id,
	route: r.route,
	order: r.order,
	labelKey: r.label,
	anchor: r.anchor,
	...RAIL_VIEW[r.id],
}));

function SlimBadges(props: { ordered: RepoPaneState[] }) {
	const awaiting = (path: string): boolean => {
		const lanes = sidebar.lanes_by_repo[path] ?? [];
		return lanes.some((l) => sidebar.awaiting_input[laneAddressKey(l)]);
	};
	return (
		<For each={props.ordered}>
			{(proc) => (
				<button
					class={["vp-slim-badge", {
						connected:
							(sidebar.activity.presence?.[proc.path] ?? "unregistered") ===
							"connected",
						awaiting: awaiting(proc.path),
					}]}

					title={proc.name}
					onClick={() => {
						showRail("lanes");
						flashProject(proc.path);
					}}
				>
					{/* 頭 1 文字。spread は surrogate pair (絵文字名の repo) を割らないため。 */}
					{([...proc.name.trim()][0] ?? "?").toUpperCase()}
				</button>
			)}
		</For>
	);
}

export const SHELL_CSS = `
/* sidebar Live Token (--sb-*) の定義は :root に置く。 適用 (use site) は #sidebar-root
   以下に閉じているので他 pane を汚染しない。 :root 定義にする理由 = creo-ui Editor Mode
   (editor-host) の cssVarTarget が document.documentElement.style.setProperty で書くため:
   #sidebar-root 側に定義があると「近い祖先の定義が勝つ」で :root への書き込みがマスクされ、
   Ctrl+Shift+E の slider が効かなくなる (2026-07-11 Editor Mode 作業台化)。
   text scale 4 段 (Live Token): base=行タイトル/summary、 hint=行本文/menu/input、
   meta=ラベル/ヘッダ/stats、 micro=badge/kbd/footer/git meta。
   connector 系 (--sb-conn-*) は state dot の演奏 knob: slot=dot gutter 幅、
   flow-beat=HITL pulse の 1 beat (= creo-ui timeline BPM 82.7)、 glow=発光半径。
   ⚠️ width / dash / photon-period は doc 58 の spine/tap/photon 撤去で参照ゼロだが、
   Editor Mode gallery (gallery.ts) が swatch 表示に使うため定義だけ残す —
   掃除は editor bind オミット (doc 58 外の pending) と同 PR で 1 対 1 に。
   色 (hitl/auto) は Light Grid palette (Editor Mode picker で演奏可)。

   Light Grid palette (--lg-*, Step 7 = Direction B「Light Grid / TRON origin」再スキン):
   sidebar スコープ専用の静的 palette。 app 全体の paradox-violet テーマは変えない —
   適用は #sidebar-root 以下に封じ込める (定義が :root なのは Editor Mode の書き込み先と
   揃えるため。 定義自体は inert)。 視覚仕様の SSOT = artifact c203944c (mako 承認済)。
   2026-07-22: conn 2 hue を magenta/cyan → coral/yellow に更新 (doc 48 editor bridge の
   初回 dogfood で mako × CC が live 調整して確定 — auto=mako picker / hitl=CC editor_set)。

   補助色も palette の token から引く (doc 87 §8.3 — 直書きは Editor で地や文字の色を変えても動かず、
   それだけが浮いて残る):
   - --lg-veil = 地に重ねる薄い光の素 (Light Grid では白)。 --lg-veil-1〜4 はそれを旧 #ffffff04 / 06 /
     08 / 0c と同じ alpha で混ぜた段 (8 bit に丸めると旧値と同じ = 既定の見た目は変わらない)。
     1 = repo の地、 2 = 静かな hover、 3 = hover・輪郭・badge の地、 4 = 一段強い hover (URL ボタン、
     Atlas の候補のカーソル位置 = 矢印キー・pointer が指している行)。 creo-ui の
     --surface-veil-* (components.css) と同じ考え方で、 Light Grid 以外のプリセットでは文字の色に従う
     (editor/styles.ts — 明るい地では暗い重ねになる)
   - --lg-cyan-deep = 切れた接続の丸の地 (旧 #123039)
   - --lg-shadow = context menu の影 (旧 rgba(0,0,0,.4))。 creo-ui の --color-shadow-base を直に引かないのは、
     起動時の data-theme が mint-dark (sidebar.tsx が書く) で、 そこでは 0.3 になるため
   - --lg-cyan = 選んでいる Atlas の明るい cyan (AtlasPicker が未定義のまま引いていて、 fallback の
     #40d9ec が描かれていた。 定義して同じ色のまま palette に入れた)
   literal の色を持つ --lg-* は editor/styles.ts でプリセットの creo-ui token に写す
   (src/sidebar/sidebar-palette.test.ts が写し忘れを止める)。 */
:root{--sb-text-base:13px;--sb-text-hint:12px;--sb-text-meta:11px;--sb-text-micro:10px;
  --sb-conn-width:2px;--sb-conn-slot:22px;--sb-conn-dash:4px;--sb-conn-flow-beat:0.7255s;
  --sb-photon-period:1800ms;--sb-glow:6px;
  --sb-conn-hitl:#FF4A2D;
  --sb-conn-auto:#FFF76B;
  --sb-selection-bg:#151c27;--sb-selection-border:#68758b;--sb-selection-width:1px;
  --lg-void:#05070A;--lg-void-2:#080B11;--lg-panel:#0A0E15;
  --lg-grid:#0E2A33;--lg-hairline:#12222b;
  --lg-cyan-dim:#1C6C7C;--lg-hot:#EAFBFF;--lg-mute:#5C7A85;--lg-mute-2:#38525b;
  --lg-cyan-deep:#123039;--lg-cyan:#40d9ec;--lg-shadow:rgba(0,0,0,.4);
  --lg-veil:#fff;
  --lg-veil-1:color-mix(in srgb,var(--lg-veil) 1.5686%,transparent);
  --lg-veil-2:color-mix(in srgb,var(--lg-veil) 2.3529%,transparent);
  --lg-veil-3:color-mix(in srgb,var(--lg-veil) 3.1373%,transparent);
  --lg-veil-4:color-mix(in srgb,var(--lg-veil) 4.7059%,transparent);}
html,body{margin:0;height:100%;overflow:hidden;}
/* SolidJS mount point。 height chain (html→body→#sidebar-root→shell) を繋ぐ。
   この規則が無いと shell が content 高さに collapse し、 window 下部に gap が出る。
   脱 TUI (2026-07): font / color / bg を #sidebar-root スコープに閉じる。 旧 html,body
   直書きは単一 WebView の document 全体を汚染し、 pane header まで 'VPMono' 12px に
   mono 化していた。 サイドバーを sans 全面化しつつ pane header への波及を断つ。 */
/* ── creo-sidenav bridge (doc 58 2b-ii) ──────────────────────────────────
   名簿の構造 class は creo (creo-sidenav-group/-title/-list/-link)、見た目の SSOT は
   Light Grid — この token 差し替えブロックが「Light Grid = creo の 1 theme」を宣言する。
   creo 既定のうち Light Grid 規約と衝突する 3 点だけ殺す:
   - aria-current の左 indicator bar → 幅 0 (mako 019f5114: ブラケット/ブロック/バー等ゼロ)
   - title の brand rail (::before) → presence dot と役割重複
   - hover / current の文字色変化 → 光り物は state dot の専有 (色は inherit 固定)。 */
#sidebar-root{
  --color-brand-primary:var(--sb-conn-auto,#FFF76B);
  --color-surface-bg-subtle:var(--lg-veil-2);
  --_sidenav__indicator-width:0px;
  --_sidenav__link-radius:8px;
  /* ⚠️ 0px にしない: creo の .creo-sidenav-group + .creo-sidenav-group は (0,2,0) で
     .vp-proj の margin-top (0,1,0) に**必ず勝つ**ため、0 だと 2 個目以降の repo group の
     縦 gap が潰れる (moody-blues 指摘 2026-08-19)。gap 8px はこの token が SSOT で、
     .vp-proj の margin-top:8px は 1 個目 (sibling rule が効かない行) の分。 */
  --_sidenav__group-gap:8px;}
#sidebar-root .creo-sidenav-title{margin:0;}
#sidebar-root .creo-sidenav-title::before{display:none;}
#sidebar-root .creo-sidenav-link{margin:0;color:inherit;}
#sidebar-root .creo-sidenav-link:hover{color:inherit;}
#sidebar-root .creo-sidenav-link[aria-current="page"]{
  color:inherit;font-weight:inherit;
  /* .vp-proj 内に収まる 4 辺閉じた角丸ハイライト（右端へ繋げないため、スクロールバー常時表示環境でも欠けない）。 */
  border-radius:8px;background:var(--sb-selection-bg);}
#sidebar-root .creo-sidenav-link[aria-current="page"]::after{
  content:"";position:absolute;inset:0;pointer-events:none;
  border:var(--sb-selection-width) solid var(--sb-selection-border);
  border-radius:inherit;}
/* 面の色は選択行とメインで共有。輪郭は選択状態だけに属し、Editor の検査枠とは別。
   枠を疑似要素に重ねることで線幅変更・選択切替が行高を変えない。 */
#host{--color-bg:var(--sb-selection-bg);background:var(--sb-selection-bg);}
/* 左境界の取っ手は掴み幅 5px（margin:0 -2px → grid track 1px）。静止時は左右 2px を透明のまま残し、
   peek 右端の縦境界線を塗り潰さず中央 1px の隙間だけを --sb-selection-bg で埋める。
   :hover / .dragging ではこの規則が外れ、main_area.rs の 5px 全幅ハイライトがそのまま効く。 */
#shell-resizer-left:not(:hover):not(.dragging){box-sizing:border-box;padding:0 2px;
  background-color:var(--sb-selection-bg);background-clip:content-box;}
#sidebar-root{height:100%;position:relative;
  /* Light Grid: 地は void。 sidebar スコープの再スキンはここから下の .vp-* 系にのみ効く。 */
  background:var(--lg-void,#05070A);color:var(--lg-hot,#EAFBFF);
  /* サイドバー全面 sans (font zero-start: --vp-font-sans = 'Gen Interface JP')。 var() 2 段
     fallback は vp-tokens.css 規約 (WKWebView が var() chain を invalidate するため use site
     で並べる)。 未 install 環境でも creo sans stack に縮退し proper sans で描画される。 */
  font-family:var(--vp-font-sans),var(--typography-family-sans);
  /* sidebar 内の font-size は全て --sb-text-* 4 token を参照する (glyph 一点物 9px/14px を
     除く)。 定義は上の :root ブロック (Editor Mode の書き込み先と揃えるため)。 */
  font-size:var(--sb-text-base,13px);line-height:1.45;}
/* TRON grid ambience — sidebar 背景に 1 枚だけ (course-correction 2026-07-11: repo
   カード上の grid は行を横切る scanline ノイズになるため撤去、 ambience はここに集約)。
   2 軸 grid + radial mask で上部中央から溶ける。 opacity 5% = 気配だけ。 */
#sidebar-root::before{content:"";position:absolute;inset:0;pointer-events:none;
  background-image:
    linear-gradient(var(--lg-grid,#0E2A33) 1px,transparent 1px),
    linear-gradient(90deg,var(--lg-grid,#0E2A33) 1px,transparent 1px);
  background-size:44px 44px;
  -webkit-mask-image:radial-gradient(340px 480px at 50% 16%,#000 0%,transparent 76%);
  mask-image:radial-gradient(340px 480px at 50% 16%,#000 0%,transparent 76%);
  opacity:.05;}
/* position:relative は overlay 系 (WirePanel / LanePicker 等) の inset:0 を sidebar 領域に
   閉じるために必要。 無いと overlay が viewport 基準になり sidebar 外に描画される
   (PR #439 dogfood feedback — 当時は FileExplorer で踏んだ。 picker は code pane 化で退役)。
   (+ Light Grid: ::before の ambience grid より上に content を置く役も担う) */
.vp-operation-error{color:var(--color-status-error,#f0a3a3);padding:8px;overflow-wrap:anywhere;font-size:12px;}
/* 右端の縦境界線は ShellRail.tsx の peek（[data-expanded="true"]）側で 1px border-right 描画する（slim 時の二重線防止）。 */
.vp-sidebar-shell{position:relative;display:flex;flex-direction:column;height:100%;}
/* 横線ゼロ方針 (mako 019f50fe): 画面に残ってよい横線は session tap だけ。
   header 下線 / Daemon・Hub 上線 / detail 破線は全削除、 区切りは spacing で。 */
.vp-sidebar-header{flex:0 0 auto;display:flex;align-items:center;gap:6px;
  padding:12px 12px 8px;font-size:var(--sb-text-micro,10px);letter-spacing:.14em;
  text-transform:uppercase;font-weight:var(--typography-weight-semibold,600);
  color:var(--lg-mute,#5C7A85);user-select:none;}
.vp-sidebar-title{overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
.vp-sidebar-add{margin-left:auto;display:inline-flex;align-items:center;padding:2px;
  border:none;background:transparent;color:var(--lg-mute,#5C7A85);cursor:pointer;
  border-radius:3px;flex:0 0 auto;transition:background .12s ease,color .12s ease;}
.vp-sidebar-add:hover{background:var(--lg-veil-3);
  color:var(--sb-conn-auto,#FFF76B);}
/* min-height は ACTIONS（doc 57）が伸びたときの床。scroll container の自動最小サイズは 0 なので、
   これが無いと下の区画が repo list を高さ 0 まで潰せる。 */
.vp-sidebar-list{flex:1;min-height:96px;overflow-y:auto;padding:0 0 10px;}
/* 左 peek 内のスクロール領域（名簿 / ACTIONS / 設定索引）を細身・透明トラックに揃える。
   macOS の常時スクロールバー環境でも 15px の太帯が出ず、4 辺閉じた選択枠・右端 1px 縦境界線と調和する。 */
.vp-sidebar-list::-webkit-scrollbar,
.vp-settings-index::-webkit-scrollbar,
.vp-actions-peek::-webkit-scrollbar,
.vp-act-buckets::-webkit-scrollbar,
.vp-act-list::-webkit-scrollbar{width:6px;height:6px;}
.vp-sidebar-list::-webkit-scrollbar-track,
.vp-settings-index::-webkit-scrollbar-track,
.vp-actions-peek::-webkit-scrollbar-track,
.vp-act-buckets::-webkit-scrollbar-track,
.vp-act-list::-webkit-scrollbar-track{background:transparent;}
.vp-sidebar-list::-webkit-scrollbar-thumb,
.vp-settings-index::-webkit-scrollbar-thumb,
.vp-actions-peek::-webkit-scrollbar-thumb,
.vp-act-buckets::-webkit-scrollbar-thumb,
.vp-act-list::-webkit-scrollbar-thumb{
  background:color-mix(in srgb,var(--lg-mute-2,#38525b),transparent 45%);border-radius:3px;}
.vp-sidebar-list::-webkit-scrollbar-thumb:hover,
.vp-settings-index::-webkit-scrollbar-thumb:hover,
.vp-actions-peek::-webkit-scrollbar-thumb:hover,
.vp-act-buckets::-webkit-scrollbar-thumb:hover,
.vp-act-list::-webkit-scrollbar-thumb:hover{
  background:color-mix(in srgb,var(--lg-mute,#5C7A85),transparent 20%);}
.vp-sidebar-list::-webkit-scrollbar-corner,
.vp-settings-index::-webkit-scrollbar-corner,
.vp-actions-peek::-webkit-scrollbar-corner,
.vp-act-buckets::-webkit-scrollbar-corner,
.vp-act-list::-webkit-scrollbar-corner{background:transparent;}
.vp-sidebar-empty{padding:var(--spacing-sm,8px);color:var(--lg-mute,#5C7A85);
  font-size:var(--sb-text-meta,11px);}
.vp-sidebar-empty-cta{margin:var(--spacing-sm,8px);padding:6px 10px;display:inline-flex;
  border:1px dashed var(--lg-hairline,#12222b);border-radius:8px;background:transparent;
  color:var(--lg-mute,#5C7A85);font-size:var(--sb-text-meta,11px);cursor:pointer;
  transition:color .12s ease,border-color .12s ease;}
.vp-sidebar-empty-cta:hover{color:var(--lg-hot,#EAFBFF);
  border-color:var(--lg-mute-2,#38525b);}

/* Repo accordion — Light Grid: repo = 地 (ground)。 発光させず void に沈む静かな地形。
   faint fill (--lg-veil-1) + inset hairline ring (--lg-veil-3) のみ (course-correction 2026-07-11:
   カード上の grid テクスチャは行が透明なため文字を横切る scanline ノイズになる → 撤去、
   ambience は #sidebar-root::before の 1 枚に集約)。
   glow なし — 図 (= session の state dot) を引き立てるため必ず後退させる。 */
.vp-proj{margin:8px 8px 0;border-radius:11px;
  background:var(--lg-veil-1);
  box-shadow:inset 0 0 0 1px var(--lg-veil-3);
  padding:2px 4px 6px;}
/* spine (repo 所有の縦ライン) と photon は doc 58 台帳で撤去 — 場所の包含は
   proj 見出しが語るので、線で繋がない。state の視覚は行頭の .vp-lane-dot に集約。 */
.vp-proj + .vp-proj{border-top:none;}
/* repo ラベル = 地の目印 (quiet ground marker)。 muted uppercase の小さい tab、 発光なし。
   course-correction 2026-07-11: 「地なのに図として主張」しないようさらに小さく (10px)、
   tracking も .15em に詰める。 weight は明示 400 (body の 300 継承より一段だけ立てる)。 */
.vp-proj-summary{list-style:none;display:flex;align-items:center;gap:7px;
  padding:7px 8px 5px;cursor:pointer;user-select:none;
  font-size:10px;letter-spacing:.14em;text-transform:uppercase;font-weight:400;
  color:var(--lg-mute-2,#38525b);
  transition:color .12s ease;}
.vp-proj-summary::-webkit-details-marker{display:none;}
.vp-proj-summary:hover{color:var(--lg-mute,#5C7A85);}
.vp-proj-name{overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
.vp-proj-hint{padding:6px 12px 6px 20px;font-size:var(--sb-text-meta,11px);
  color:var(--lg-mute,#5C7A85);font-style:italic;}
/* 新規追加 repo の reveal flash — auto tab-switch と併用して見失わせない
   (Shell の createEffect が対象に .vp-proj-flash を付与)。summary 背景を一瞬 brand 色に。 */
@keyframes vp-proj-flash{0%{background:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 92%);}
  100%{background:transparent;}}
.vp-proj-flash > .vp-proj-summary{animation:vp-proj-flash 1.3s ease-out;}

/* Repo D&D 並べ替え (#124) — summary を掴んで他 Repo の上下に落とす。
   draggable は details 要素 (.vp-proj) に付く (WebKit の summary 活性化対策)。
   dragging = 掴み中を半透明、 drop-before/after = 挿入先を brand 色の線で示す。 */
.vp-proj-summary{cursor:grab;}
.vp-proj.dragging{opacity:.4;}
/* drop marker は cyan。 ground の inset ring (box-shadow 単一 property) を失わないよう併記。 */
.vp-proj.drop-before{box-shadow:inset 0 2px 0 0 var(--sb-conn-auto,#FFF76B),
  inset 0 0 0 1px var(--lg-veil-3);}
.vp-proj.drop-after{box-shadow:inset 0 -2px 0 0 var(--sb-conn-auto,#FFF76B),
  inset 0 0 0 1px var(--lg-veil-3);}

/* Lane 行 */
/* ミニマム 1 行 (2026-05-30): icon + session title + 右端 block (meta/awaiting/files/mailbox)。
   2 段目 / "—" placeholder / Main ラベルは廃止、 nowrap で 1 行固定。 */
/* state dot — doc 58 台帳: connector (tap+node) から tap (横線) を引いた残り = node が
   行頭の dot になる。「形/色 = control surrender FSM」の意味論は glyph 時代 (2026-05-30)
   から連続:
   - working (conn-auto): ベタ塗り小径 dot (glow なし — 光量の主張は needs-you に譲る)
   - idle (conn-dead): 中空 dot (縁 dim、 ほぼ消える)
   - needs-you (conn-hitl): diamond が downbeat (725ms) で 1 回 pulse → 静的 glow
   - main (conn-root): cyan-dim の diamond (状態ではなく幹の印)
   slot 幅は旧 connector と同じ 22px = 位置 parity (2b の sidenav 化で整える)。 */
.vp-lane-dot{position:relative;flex:0 0 var(--sb-conn-slot,22px);align-self:stretch;
  user-select:none;}
.vp-lane-dot::after{content:"";position:absolute;right:2px;top:50%;
  width:8px;height:8px;margin-top:-4px;border-radius:50%;}
.vp-lane-dot.conn-auto::after{width:6px;height:6px;margin-top:-3px;
  background:var(--sb-conn-auto,#FFF76B);}
/* conn-run は FSM 上 dead path (working は conn-auto に集約) — 保険で working と同扱い */
.vp-lane-dot.conn-run::after{width:6px;height:6px;margin-top:-3px;
  background:var(--sb-conn-auto,#FFF76B);}
/* idle = ほぼ消える (quiet pass): 中空 dot。 */
.vp-lane-dot.conn-dead::after{background:var(--lg-cyan-deep);
  border:1px solid color-mix(in srgb,var(--lg-cyan-dim,#1C6C7C),transparent 40%);}
/* needs-you / HITL = diamond。 唯一 glow を許される状態 (quiet pass)。
   pulse は「needs-you に入った瞬間に 1 回だけ」 (one-shot、 常時 pulse 禁止 019f50ff)。
   data source は既存 awaiting_input (laneConnector が conn-hitl を導出済) — 配線済み。 */
.vp-lane-dot.conn-hitl::after{width:9px;height:9px;margin-top:-4.5px;
  background:var(--sb-conn-hitl,#FF4A2D);border-radius:2px;transform:rotate(45deg);
  box-shadow:0 0 var(--sb-glow,6px) 1px
    color-mix(in srgb,var(--sb-conn-hitl,#FF4A2D),transparent 55%);
  animation:lg-hitl var(--sb-conn-flow-beat,.7255s) steps(1,end) var(--sb-hitl-loop,1);}
@keyframes lg-hitl{
  0%,60%{opacity:1;box-shadow:0 0 calc(var(--sb-glow,6px) * 1.4) 2px
    color-mix(in srgb,var(--sb-conn-hitl,#FF4A2D),transparent 40%);}
  61%,100%{opacity:.55;box-shadow:0 0 calc(var(--sb-glow,6px) * .6) 1px
    color-mix(in srgb,var(--sb-conn-hitl,#FF4A2D),transparent 67%);}}
@media (prefers-reduced-motion:reduce){
  .vp-lane-dot.conn-hitl::after{animation:none;}}
/* main = 幹の印。 ⚠️ selector は laneConnector が返す **conn-root** (#1003 の rename で
   旧 conn-main が取り残され、 main の頭石は無色 = 不可視になっていた。 dot 化で修正)。 */
.vp-lane-dot.conn-root::after{width:9px;height:9px;margin-top:-4.5px;
  border-radius:2px;transform:rotate(45deg);
  background:var(--lg-cyan-dim,#1C6C7C);}
/* flex-wrap:wrap = cwd (地) を 2 行目へ折り返すため。 multi-line flex では align-items /
   align-self が flex line 単位で効くので、 1 行目の内部整列 (icon/title の縦位置、 connector の
   tap/node が title 中央を指すこと) は不変。 title は min-width:0 で縮むので意図せぬ折返しは起きない。 */
.vp-lane-row{position:relative;display:flex;flex-wrap:wrap;align-items:center;
  gap:4px;padding:8px var(--spacing-sm,8px) 8px 8px;font-size:var(--sb-text-hint,12px);cursor:pointer;
  border-radius:8px;transition:background .1s ease;}
/* row 間の旧 border は撤去 — 地は無地 (行を横切る線は作らない)。 */
.vp-lane-row + .vp-lane-row{border-top:none;}
/* active (= 選択中) lane — 4 辺閉じた角丸ハイライト（mem_1CheEv2UjtQH929Mzx16ir）。
   光や state 色は増やさず、落ち着いた面と全周の輪郭で現在地を表す。 */
/* active 背景は bridge の [aria-current="page"] が担う (LaneRow が属性を付与)。
   .active class は shortcut/cwd/icon の従属 selector 用に残る。 */
.vp-lane-row.inactive{color:var(--lg-mute,#5C7A85);cursor:default;}
/* root session (= main、 spine の頭)。 quiet pass (019f5100): cyan wash / glyph glow は
   撤去、 weight 600 だけで静かに立たせる (行 tint と glyph 彩色は光の総量を増やすため落とす)。 */
.vp-lane-row:not(.sub){font-weight:600;letter-spacing:-.01em;margin-top:2px;}
/* Main / Sub の indent 差は connector (縦棒 + 横枝) が担うため padding override 不要。 */
.vp-lane-icon{display:inline-flex;width:18px;justify-content:center;flex:0 0 auto;}
.vp-lane-row.inactive .vp-lane-icon{opacity:0.55;}
/* Lane D&D 並べ替え (doc 44 §12) — repo 側 (.vp-proj) と同じ語彙で揃える:
   dragging = 掴み中を半透明、 drop-before/after = 挿入先を brand 色の線。
   落とせるのは同じ repo の lane 同士だけ (帳簿は repo ごとに 1 本)。 */
.vp-lane-row.dragging{opacity:.4;}
.vp-lane-row.drop-before{box-shadow:inset 0 2px 0 0 var(--sb-conn-auto,#FFF76B);}
.vp-lane-row.drop-after{box-shadow:inset 0 -2px 0 0 var(--sb-conn-auto,#FFF76B);}
/* session title (= icon の右、 flex:1 で伸びて右端 block を押し出す)。 */
.vp-lane-title{flex:1 1 auto;min-width:0;overflow:hidden;text-overflow:ellipsis;
  white-space:nowrap;color:color-mix(in srgb,var(--lg-hot,#EAFBFF),transparent 18%);}
/* fallback (= session title 未設定で proj 名 / sub 名を出す時) は dimmed で控えめに。 */
.vp-lane-title.is-fallback{color:var(--lg-mute,#5C7A85);}
.vp-lane-row.inactive .vp-lane-title{color:var(--lg-mute,#5C7A85);}
.vp-lane-row.active .vp-lane-title{color:var(--lg-hot,#EAFBFF);}
/* 地 (ground): lane の cwd。 図 (title / state) の後ろに沈める層。 mute-2 / micro / mono =
   git meta と同じ最も引っ込んだ層で、 光らせない (光 = 注意は needs-you の専有)。
   indent は connector slot + icon + gap 分 = title の左端に揃える。 */
.vp-lane-ground{flex:0 0 100%;box-sizing:border-box;min-width:0;display:flex;gap:8px;
  align-items:center;padding-left:calc(var(--sb-conn-slot,22px) + 18px + 8px);
  font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-size:var(--sb-text-micro,10px);color:var(--lg-mute-2,#38525b);}
.vp-lane-cwd{flex:0 1 auto;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
/* ブランチ (2026-10-02): 地の層に cwd と並べる。 icon + 名前、 長ければ省略。 */
.vp-lane-branch{flex:0 1 auto;min-width:0;display:inline-flex;align-items:center;gap:3px;
  overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
.vp-lane-row.active .vp-lane-ground{color:var(--lg-mute,#5C7A85);}
/* ── 下部 2 段 (doc 58 ③) ──
   creo 段 = cloud scope の器。上辺の hairline で名簿と区切る。 */
.vp-creo-zone{border-top:1px solid var(--lg-hairline,#12222b);}
/* Actions rail の peek では ACTIONS が peek の全高を使う（名簿と分け合わない）。上の区切り線は
   名簿との境界の線なので、ここでは引かない。 */
.vp-actions-peek{flex:1 1 auto;min-height:0;display:flex;flex-direction:column;border-top:none;}
.vp-actions-peek > .vp-act-buckets{flex:1 1 auto;}
/* machine 帯のサマリ行に出す非健康 signal (畳んでいても見える) */
.vp-machine-flag{flex:0 0 auto;font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-size:var(--sb-text-micro,10px);letter-spacing:.04em;text-transform:uppercase;
  color:var(--sb-conn-hitl,#FF4A2D);}
.vp-machine-flag.update{color:var(--sb-conn-auto,#FFF76B);display:inline-flex;align-items:center;}
/* engine usage meter (spec mem_1ChMLKCMUvC73JHTLjG3xg) — 畳んだ 1 行の「最も逼迫しているエンジン」。
   normal は地の muted、warning (>=80%) は auto の黄、critical (>=95%) は hitl の赤。 */
.vp-usage-chip{flex:0 0 auto;font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-size:var(--sb-text-micro,10px);letter-spacing:.02em;font-variant-numeric:tabular-nums;
  color:var(--lg-mute,#5C7A85);}
.vp-usage-chip.warning,.vp-usage-pct.warning,.vp-usage-window .v.warning{color:var(--sb-conn-auto,#FFF76B);}
.vp-usage-chip.critical,.vp-usage-pct.critical,.vp-usage-window .v.critical{color:var(--sb-conn-hitl,#FF4A2D);}
.vp-usage{padding:2px var(--spacing-sm,8px) 6px;font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-size:var(--sb-text-meta,11px);}
.vp-usage-head{display:flex;align-items:center;justify-content:space-between;padding:1px 0 3px;}
.vp-usage-head .k{color:var(--lg-mute-2,#38525b);}
.vp-usage-empty{color:var(--lg-mute-2,#38525b);}
.vp-usage-engine{padding:2px 0;}
.vp-usage-row{display:flex;align-items:center;gap:6px;}
.vp-usage-name{flex:0 0 28px;color:var(--lg-mute,#5C7A85);}
.vp-usage-bar{flex:1 1 auto;height:4px;border-radius:2px;overflow:hidden;
  background:color-mix(in srgb,var(--lg-mute-2,#38525b),transparent 60%);}
.vp-usage-fill{display:block;height:100%;background:var(--lg-mute,#5C7A85);}
.vp-usage-fill.warning{background:var(--sb-conn-auto,#FFF76B);}
.vp-usage-fill.critical{background:var(--sb-conn-hitl,#FF4A2D);}
.vp-usage-pct{flex:0 0 34px;text-align:right;color:var(--lg-mute,#5C7A85);font-variant-numeric:tabular-nums;}
.vp-usage-window{display:flex;justify-content:space-between;gap:6px;padding-left:34px;
  font-size:var(--sb-text-micro,10px);}
.vp-usage-window .k{color:var(--lg-mute-2,#38525b);overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
.vp-usage-window .v{flex:0 0 auto;color:var(--lg-mute,#5C7A85);font-variant-numeric:tabular-nums;}
.vp-usage-window.scoped{opacity:.7;}
.vp-usage-error{padding-left:34px;font-size:var(--sb-text-micro,10px);color:var(--lg-mute-2,#38525b);
  overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}

/* 相部屋の非 root session 行 (doc 58 ②-b) — 場所ラベル省略、root 行より 1 段静か。
   dot slot は空 span が indent だけ揃える (state データが無いものを描かない)。 */
.vp-session-row{font-weight:300;}
.vp-session-close{font:inherit;color:inherit;background:transparent;border:1px solid var(--color-surface-border,#ffffff20);border-radius:4px;cursor:pointer;padding:1px 5px}
.vp-session-row .vp-lane-title.is-session{color:color-mix(in srgb,var(--lg-hot,#EAFBFF),transparent 28%);}

/* 「今なにを」(doc 58 ②-a) — 進行の本体なので地 (cwd = mute-2) より 1 段読める mute。 */
.vp-lane-now{flex:0 0 100%;box-sizing:border-box;min-width:0;overflow:hidden;
  text-overflow:ellipsis;white-space:nowrap;
  padding-left:calc(var(--sb-conn-slot,22px) + 18px + 8px);
  font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-size:var(--sb-text-micro,10px);color:var(--lg-mute,#5C7A85);}
/* 沈黙 (quiet): 進行を名乗ったまま活動が無い (activity-freshness)。text は地 (mute-2) に
   引かせ、経過だけ mute に残す。光らせない — 注意の光 (magenta) は needs-you の専有
   (quiet は「見に行く価値あり」止まりで、断定はしない)。 */
.vp-lane-now.is-quiet{color:var(--lg-mute-2,#38525b);}
.vp-lane-now-quiet{color:var(--lg-mute,#5C7A85);margin-right:4px;}
/* active 行だけ僅かに持ち上げる (可読性)。 glow は足さない — 地は地のまま。 */
.vp-lane-row.active .vp-lane-cwd{color:var(--lg-mute,#5C7A85);}
/* state 文字 (working / needs you) — 右端、 mono micro uppercase。 quiet pass (019f5100):
   muted 一色、 needs-you だけ magenta。 idle は文字ごと出さない (stateLabel が null)。 */
.vp-lane-state{flex:0 0 auto;font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-size:var(--sb-text-micro,10px);letter-spacing:.04em;text-transform:uppercase;
  color:var(--lg-mute-2,#38525b);font-variant-numeric:tabular-nums;white-space:nowrap;}
.vp-lane-dot.conn-hitl ~ .vp-lane-right .vp-lane-state{
  color:var(--sb-conn-hitl,#FF4A2D);}
/* Index badge — root lane だけが持つショートカット番号（⌘ hold l で打つ）。
   state 文字と同じ mono micro の語彙に揃え、番号であることを tabular-nums で示す。
   ⚠️ 常時出す小さな部品なので彩度は上げない — 目印であって通知ではない。 */
.vp-lane-shortcut{flex:0 0 auto;font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-size:var(--sb-text-micro,10px);color:var(--lg-mute-2,#38525b);
  font-variant-numeric:tabular-nums;white-space:nowrap;opacity:.75;}
.vp-lane-row:hover .vp-lane-shortcut,.vp-lane-row.active .vp-lane-shortcut{
  color:var(--lg-mute,#5C7A85);opacity:1;}
/* 右端 block: meta / awaiting / files / mailbox を右寄せで横並び。 */
.vp-lane-right{display:flex;align-items:center;gap:5px;flex:0 0 auto;margin-left:auto;}
/* files / mailbox は hover 時のみ表示 (= noise 減)。 ただし mailbox unread と
   awaiting dot は signal なので常時表示。 */
.vp-lane-msg{display:inline-flex;color:var(--lg-mute,#5C7A85);opacity:0;
  transition:opacity .1s ease;}
.vp-lane-row:hover .vp-lane-msg{opacity:0.55;}
.vp-lane-msg.unread{color:var(--lg-cyan-dim,#1C6C7C);opacity:1;}
.vp-lane-row:hover .vp-lane-msg.unread{opacity:1;}
/* git meta (IDs & counts) は mono 面 (UDEV Gothic NF)。 ahead=cyan-dim / behind・dirty=magenta 系。 */
.vp-lane-meta{display:flex;gap:5px;font-size:var(--sb-text-micro,10px);color:var(--lg-mute-2,#38525b);
  font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-variant-numeric:tabular-nums;white-space:nowrap;}
.vp-lane-meta .ahead{color:var(--lg-cyan-dim,#1C6C7C);}
.vp-lane-meta .behind{color:color-mix(in srgb,var(--sb-conn-hitl,#FF4A2D),transparent 30%);}
.vp-lane-meta .dirty{color:color-mix(in srgb,var(--sb-conn-hitl,#FF4A2D),transparent 30%);
  font-weight:500;}
/* awaiting dot — needs-you 言語 (magenta) に従属。 diamond node と同源の信号。 */
.vp-lane-awaiting{width:6px;height:6px;border-radius:50%;
  background:var(--sb-conn-hitl,#FF4A2D);flex:0 0 auto;}
/* canvas 着信 (D) — board に絵が届いた info 信号。 needs-you(magenta glow)とは別語彙。
   Light Grid「光=注意」に従い bright(--lg-hot)で目を引くが glow(pulse)は付けない
   (glow は needs-you 専用)。 easel icon は bundled subset 外で不可視だったため pure-CSS の
   小 square (canvas/frame メタファ) に。 awaiting の円 / mailbox の封筒と形で区別。 */
.vp-lane-canvas{width:7px;height:7px;border-radius:2px;
  background:var(--lg-hot,#EAFBFF);flex:0 0 auto;}

/* Add Sub「+」(active repo) / Start「▶」(一時停止中 repo) — summary 右端の
   action ボタン。 レイアウトは共通、 Start は起動 affordance として常時 brand 色。 */
.vp-proj-addsub,.vp-proj-start{margin-left:auto;display:inline-flex;align-items:center;
  padding:2px;border:none;background:transparent;color:var(--lg-mute,#5C7A85);
  cursor:pointer;border-radius:3px;flex:0 0 auto;
  transition:background .12s ease,color .12s ease;}
.vp-proj-addsub:hover,.vp-proj-addsub.open,.vp-proj-start:hover{
  background:var(--lg-veil-3);color:var(--sb-conn-auto,#FFF76B);}
/* Start ▶ も quiet: 定常は muted、 hover 時のみ cyan (interaction feedback)。 */
.vp-proj-start{color:var(--lg-mute,#5C7A85);}
.vp-add-sub-form{display:flex;flex-direction:column;gap:5px;
  padding:4px var(--spacing-sm,8px) 6px 14px;}
.vp-add-sub-input{padding:5px 8px;border:1px solid var(--lg-hairline,#12222b);
  background:var(--lg-panel,#0A0E15);color:var(--lg-hot,#EAFBFF);
  border-radius:var(--radius-sm,6px);font-family:inherit;font-size:var(--sb-text-meta,11px);
  box-sizing:border-box;}
.vp-add-sub-input:focus{outline:none;border-color:var(--sb-conn-auto,#FFF76B);}
.vp-add-sub-agent{cursor:pointer;appearance:none;-webkit-appearance:none;
  background-image:linear-gradient(45deg,transparent 50%,var(--lg-hot,#EAFBFF) 50%),
    linear-gradient(135deg,var(--lg-hot,#EAFBFF) 50%,transparent 50%);
  background-position:calc(100% - 12px) center,calc(100% - 8px) center;
  background-size:4px 4px,4px 4px;background-repeat:no-repeat;padding-right:22px;}
.vp-add-sub-actions{display:flex;justify-content:flex-end;gap:6px;}
.vp-add-sub-actions button{padding:3px 10px;
  border:1px solid var(--lg-hairline,#12222b);background:transparent;
  color:color-mix(in srgb,var(--lg-hot,#EAFBFF),transparent 25%);border-radius:var(--radius-sm,6px);cursor:pointer;
  font-size:var(--sb-text-micro,10px);font-family:inherit;transition:background .12s ease,color .12s ease;}
.vp-add-sub-actions button:hover{background:var(--lg-veil-3);
  color:var(--lg-hot,#EAFBFF);}
.vp-add-sub-actions button.primary{background:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 92%);
  color:var(--sb-conn-auto,#FFF76B);border-color:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 82%);}

/* Daemon widget (sidebar 最下部) — Light Grid foot: mono 面、 muted、 dot は cyan-dim。
   地の一部なので発光させない (online の緑 dot 廃止)。 offline だけ僅かに magenta。 */
/* 足元の計器盤 = daemon 行と hub 行の兄弟 2 行（doc 87 §8.5）。行の間は線で区切らず、同じ mono micro の
   リズムで並べる（横線ゼロ）。2 行になった分、1 行の上下の余白は 8px → 6px に詰める。 */
.vp-machine-strip{flex:0 0 auto;padding:4px 0 2px;}
.vp-daemon{flex:0 0 auto;background:transparent;}
.vp-machine-strip .vp-daemon-summary{padding-top:6px;padding-bottom:6px;}
.vp-daemon-summary{list-style:none;display:flex;align-items:center;gap:8px;
  padding:8px var(--spacing-sm,10px);cursor:pointer;
  font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-size:var(--sb-text-meta,11px);color:var(--lg-mute-2,#38525b);user-select:none;}
.vp-daemon-summary::-webkit-details-marker{display:none;}
.vp-daemon-summary:hover{color:var(--lg-mute,#5C7A85);}
.vp-daemon-dot{width:6px;height:6px;border-radius:50%;flex:0 0 auto;
  background:var(--lg-cyan-dim,#1C6C7C);}
.vp-daemon-dot.offline{background:color-mix(in srgb,var(--sb-conn-hitl,#FF4A2D),transparent 40%);}
/* hub 行の dot: 接続待ちは mute（pulse しない — 光らせない）、未設定 / daemon 不在は中空で沈める。 */
.vp-daemon-dot.pending{background:var(--lg-mute,#5C7A85);}
.vp-daemon-dot.unset{background:transparent;box-sizing:border-box;border:1px solid var(--lg-mute-2,#38525b);}
/* L1 lifecycle: repo 行の repo presence dot。 Light Grid では repo = 地なので発光させない
   (「発光ドット無し」)。 semantics は残しつつ muted 表現に落とす: connected = mute-2 定常、
   connecting = mute pulse、 disconnected = magenta 60% (要注意だけが僅かに彩度を持つ)、
   unregistered = mute-2 40%。 */
.vp-proj-presence-dot{width:5px;height:5px;border-radius:50%;flex:0 0 auto;
  background:var(--lg-mute-2,#38525b);opacity:.4;}
.vp-proj-presence-dot.connected{background:var(--lg-mute-2,#38525b);opacity:1;}
.vp-proj-presence-dot.connecting{background:var(--lg-mute,#5C7A85);opacity:1;
  animation:vp-presence-pulse 1.1s ease-in-out infinite;}
.vp-proj-presence-dot.disconnected{background:var(--sb-conn-hitl,#FF4A2D);opacity:.6;}
.vp-proj-presence-dot.unregistered{background:var(--lg-mute-2,#38525b);opacity:.4;}
@keyframes vp-presence-pulse{0%,100%{opacity:1;}50%{opacity:.35;}}
.vp-daemon-line{flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;
  font-variant-numeric:tabular-nums;}
.vp-daemon-detail{padding:2px var(--spacing-sm,8px) 6px;}
.vp-daemon-stat{display:flex;justify-content:space-between;font-size:var(--sb-text-meta,11px);
  font-family:var(--vp-font-mono),var(--typography-family-mono);padding:1px 0;}
.vp-daemon-stat .k{color:var(--lg-mute-2,#38525b);}
.vp-daemon-stat .v{color:var(--lg-mute,#5C7A85);font-weight:500;
  font-variant-numeric:tabular-nums;}
/* Hub available nodes — hub 行を開いた中身。地の一部なので発光なし、muted mono。per-daemon dot = hub v0.6.0 の connected liveness（presence dot と同じ muted 語彙:
   connected = mute-2 定常 / offline = magenta 60% — registry に居るが relay 不達の stale）。 */
/* hub 行の 1 行: 「hub」は daemon 行の「daemon」と同じ見出しの語、続くサマリ（相手 / 未ログイン / 切断）は右の余白まで。 */
.vp-hub-label{flex:0 0 auto;}
/* 開いた中身 — node 一覧の dot は summary の dot の列に載る（detail の左 8px + 3px = summary の 10px + 1px 中心合わせ）。 */
.vp-hub-nodes{padding:0 0 4px 3px;}
.vp-hub-empty{padding:1px 0 4px 3px;font-size:var(--sb-text-meta,11px);
  font-family:var(--vp-font-mono),var(--typography-family-mono);color:var(--lg-mute-2,#38525b);}
.vp-hub-auth{display:flex;justify-content:flex-end;padding-top:2px;}
.vp-hub-daemon{display:flex;align-items:center;gap:8px;
  font-size:var(--sb-text-meta,11px);font-family:var(--vp-font-mono),var(--typography-family-mono);
  padding:1px 0;}
.vp-hub-daemon-dot{width:5px;height:5px;border-radius:50%;flex:0 0 auto;
  background:var(--lg-mute-2,#38525b);}
.vp-hub-daemon-dot.offline{background:var(--sb-conn-hitl,#FF4A2D);opacity:.6;}
.vp-hub-daemon .k{flex:1 1 auto;color:var(--lg-mute,#5C7A85);overflow:hidden;text-overflow:ellipsis;
  white-space:nowrap;}
.vp-hub-daemon .v{color:var(--lg-mute-2,#38525b);flex:0 0 auto;
  font-variant-numeric:tabular-nums;}
/* hub 行を開いた中身の Login / Logout ボタン（Creo ID 行・usage の「更新」とも共有）。地の muted 語彙のまま置き、hover でだけ持ち上げる
   (頻度の低い操作なので常時アクセントは付けない)。 */
.vp-hub-auth-btn{flex:0 0 auto;padding:1px 8px;border-radius:4px;cursor:pointer;
  font-size:var(--sb-text-meta,11px);font-family:var(--vp-font-mono),var(--typography-family-mono);
  color:var(--lg-mute,#5C7A85);background:transparent;
  border:1px solid color-mix(in srgb,var(--lg-mute-2,#38525b),transparent 50%);}
.vp-hub-auth-btn:hover{color:var(--lg-mute,#5C7A85);border-color:var(--lg-cyan-dim,#1C6C7C);
  background:color-mix(in srgb,var(--lg-cyan-dim,#1C6C7C),transparent 88%);}
/* in-app update: 新しい release 検知時のみ Daemon widget 直下に出る CTA 行。
   地の muted 語彙から一段持ち上げて「押せる」ことを示す (cyan accent + hover)。 */
.vp-daemon-update{display:flex;align-items:center;gap:8px;margin:2px var(--spacing-sm,10px) 6px;
  padding:6px 10px;cursor:pointer;border-radius:6px;
  font-size:var(--sb-text-hint,12px);font-family:var(--vp-font-mono),var(--typography-family-mono);
  color:var(--sb-conn-auto,#FFF76B);
  background:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 90%);
  border:1px solid color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 78%);
  user-select:none;}
.vp-daemon-update:hover{background:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 82%);}
/* 適用中: 押せない見た目に落とし、ゆっくり明滅で「進行中」を示す (2 beat ≈ 1.45s @ BPM82.7)。 */
.vp-daemon-update.applying{cursor:default;animation:vp-daemon-update-pulse 1.45s ease-in-out infinite;}
.vp-daemon-update.applying:hover{background:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 90%);}
@keyframes vp-daemon-update-pulse{0%,100%{opacity:1;}50%{opacity:.55;}}
.vp-daemon-update-label{flex:1 1 auto;font-weight:600;}
.vp-daemon-update-ver{flex:0 0 auto;color:var(--lg-mute,#5C7A85);
  font-variant-numeric:tabular-nums;}

/* LaneRow の engine icon（行頭）。旧 Devices 行（machine 帯）と共有していた class の残り。 */
.vp-agent-icon{display:flex;align-items:center;flex:0 0 auto;}

/* Devices rail の peek — 設定の索引と同じ静かなリズム。dot は地の muted 語彙（光らせない — 光 = 注意は
   needs-you の専有）: held = cyan-dim のベタ、present = 中空、absent = mute-2 で沈める。状態文字は mono micro。 */
.vp-gear-count{margin-left:auto;font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-size:var(--sb-text-micro,10px);letter-spacing:.02em;text-transform:none;
  color:var(--lg-mute,#5C7A85);font-variant-numeric:tabular-nums;}
.vp-gear-list{padding:0 8px 10px;}
.vp-gear-row{display:flex;align-items:center;gap:8px;width:100%;box-sizing:border-box;
  padding:6px 8px;border:none;border-radius:8px;background:transparent;cursor:pointer;
  font:inherit;font-size:var(--sb-text-hint,12px);text-align:left;
  color:color-mix(in srgb,var(--lg-hot,#EAFBFF),transparent 18%);transition:background .1s ease;}
.vp-gear-row:hover{background:var(--lg-veil-2);}
.vp-gear-row:focus-visible{outline:1px solid var(--sb-selection-border);outline-offset:-1px;}
.vp-gear-dot{width:6px;height:6px;border-radius:50%;flex:0 0 auto;box-sizing:border-box;
  border:1px solid var(--lg-cyan-dim,#1C6C7C);}
.vp-gear-row[data-gear-state="held"] .vp-gear-dot{background:var(--lg-cyan-dim,#1C6C7C);}
.vp-gear-row[data-gear-state="absent"] .vp-gear-dot{border-color:var(--lg-mute-2,#38525b);}
.vp-gear-name{flex:1 1 auto;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
.vp-gear-row[data-gear-state="absent"] .vp-gear-name{color:var(--lg-mute,#5C7A85);}
.vp-gear-state{flex:0 0 auto;font-family:var(--vp-font-mono),var(--typography-family-mono);
  font-size:var(--sb-text-micro,10px);letter-spacing:.04em;text-transform:uppercase;
  color:var(--lg-mute-2,#38525b);}

/* Lane 行 右クリック context menu (VP-204 PR-1、 singleton popup) */
.vp-ctx-backdrop{position:fixed;inset:0;z-index:9998;}
.vp-ctx-menu{position:fixed;z-index:9999;min-width:180px;
  background:var(--lg-panel,#0A0E15);
  border:1px solid var(--lg-hairline,#12222b);
  border-radius:var(--radius-md,6px);box-shadow:0 8px 24px var(--lg-shadow);
  padding:4px 0;font-size:var(--sb-text-hint,12px);user-select:none;}
.vp-ctx-header{padding:4px 14px 6px;font-size:var(--sb-text-micro,10px);
  color:var(--lg-mute,#5C7A85);
  border-bottom:1px solid var(--lg-hairline,#12222b);
  margin-bottom:4px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
.vp-ctx-item{padding:6px 14px;cursor:pointer;display:flex;align-items:center;
  gap:8px;color:color-mix(in srgb,var(--lg-hot,#EAFBFF),transparent 25%);
  transition:background .1s ease,color .1s ease;}
.vp-ctx-item:hover{background:var(--lg-veil-3);
  color:var(--lg-hot,#EAFBFF);}
.vp-ctx-item.danger:hover{background:var(--color-status-error,#d4444c);color:#fff;}
.vp-ctx-item.danger.confirming{background:var(--color-status-error,#d4444c);
  color:#fff;}

/* slim（[ directive、peek を畳んだ形）の列の中身: 中央 slot の repo badge と下端 slot の daemon dot。
   幅（列 48px / full = 列 + peek）は webview/main_area.rs の #sidebar-root が司る。 */
.vp-slim-badge{position:relative;width:28px;height:28px;flex:none;border-radius:8px;
  border:1px solid var(--lg-hairline,#12222b);background:var(--lg-panel,#0A0E15);
  color:var(--lg-mute,#5C7A85);cursor:pointer;
  font-size:var(--sb-text-hint,12px);font-weight:600;line-height:1;
  transition:color .12s ease,border-color .12s ease;}
.vp-slim-badge:hover{color:var(--lg-hot,#EAFBFF);border-color:var(--lg-cyan-dim,#1C6C7C);}
.vp-slim-badge.connected{color:var(--lg-hot,#EAFBFF);border-color:var(--lg-cyan-dim,#1C6C7C);}
/* 用事 dot: フル形の awaiting 黄 dot (--sb-conn-hitl) と同じ語彙で「repo 内に input 待ちの lane」。 */
.vp-slim-badge.awaiting::after{content:"";position:absolute;top:-2px;right:-2px;
  width:7px;height:7px;border-radius:50%;background:var(--sb-conn-hitl,#FF4A2D);}
.vp-slim-foot{width:8px;height:8px;flex:none;border-radius:50%;margin:4px 0;
  background:var(--lg-mute-2,#38525b);}
.vp-slim-foot.online{background:var(--lg-cyan-dim,#1C6C7C);}
/* Hierarchy: root is the project header; children stay mounted while folded. */
.vp-proj-content[hidden]{display:none;}
.vp-proj-summary{padding:0;display:block;text-transform:none;letter-spacing:normal;}
.vp-lane-title{flex-basis:0;}
.vp-lane-ground,.vp-lane-now{padding-left:0;}
.vp-proj-summary .vp-lane-ground,.vp-proj-summary .vp-lane-now{padding-left:16px;}
.vp-proj-summary::before{display:none;}
#sidebar-root .vp-proj-summary .vp-lane-row{margin-left:4px;}
#sidebar-root .vp-proj-content .vp-lane-row{margin-left:36px;}
.vp-proj-placeholder{display:flex;align-items:center;gap:6px;padding:8px 10px;}
/* lead 行の開閉 caret (mem_1ChNtdQKHrSB78Ppek2etg)。旧形は 8px の活動ドットだけが toggle で、
   押せることも開閉の状態も見えなかった。caret は行の最左 (.vp-lane-disclosure = 木の開閉の定位置)、
   16×18px のヒットエリア + hover で面を僅かに起こして「押せる」を伝える。icon と 90° 回転は R sidebar の
   .rsb-chevron と同じ (回転の契機はこちらは aria-expanded="true")。PAUSED 見出しの .vp-stopped-caret も同じ icon。 */
/* 280px 既定の peek では lead 名の幅が効くので、caret の溝を少しでも名前に返す:
   左 -4px = 行の左 padding に寄せる (glyph は箱の内側 2px の位置)。上下 -2px = 18px 高の箱で
   行が高くならないように (ヒットエリアは 18px のまま、行の高さは従来どおり)。 */
.vp-lane-disclosure{display:inline-flex;align-items:center;flex:0 0 auto;margin:-2px 0 -2px -4px;}
/* hint の行 (repo 停止中など) も同じ箱。左は placeholder の padding 10px に対して -2px で、lead 行の caret と列を揃える。 */
.vp-proj-placeholder > .vp-proj-toggle{margin:-2px 0 -2px -2px;}
.vp-proj-toggle{border:0;background:transparent;color:var(--lg-mute,#5C7A85);cursor:pointer;padding:0;
  display:inline-flex;align-items:center;justify-content:center;flex:none;
  width:16px;height:18px;border-radius:5px;
  transition:color .12s ease,background-color .12s ease,opacity .12s ease;}
.vp-proj-toggle:hover{color:var(--lg-hot,#EAFBFF);
  background:color-mix(in srgb,var(--lg-hot,#EAFBFF),transparent 90%);}
.vp-proj-toggle:focus-visible{outline:1px solid var(--lg-cyan-dim,#1C6C7C);outline-offset:1px;}
.vp-proj-caret{transition:transform .12s ease;}
.vp-proj-toggle[aria-expanded="true"] .vp-proj-caret{transform:rotate(90deg);}
/* 畳む中身が無い (lead 1 本だけ) 時は控えめに — 押しても何も変わらない caret でノイズを作らない。
   消しはしない (hover で戻る): 次に sub を産んだ時に場所が動かない。 */
.vp-proj-toggle.is-empty{opacity:.35;}
.vp-proj-toggle.is-empty:hover{opacity:.8;}
@media (prefers-reduced-motion:reduce){.vp-proj-caret,.vp-proj-toggle,.vp-stopped-caret{transition:none;}}
/* lead 行の 2 段目 (now / branch) は caret の溝 (16px + 行の gap 4px - 寄せた 4px) だけ下げ、status 列に揃える。 */
.vp-proj-summary .vp-lane-detail{box-sizing:border-box;padding-left:16px;}
/* 畳んでいる間 (.vp-proj.folded = 隠れている lane / セッションがある): lane 数を hairline の chip にして
   「中に畳まれている」を読ませ、sub の状態ドットを chip の中に並べる。光らせない (注意の光は needs-you の専有)。
   余白は最小限 (0 5px) — 右端の block は縮まないので、chip の幅はそのまま lead 名の幅から引かれる。
   ⚠️ sub が 9 本以上だとドットが 2 段に折り返す (5px + 間隔 3px で 64px に入るのは 8 個。max-width は従来どおり)。 */
.vp-proj.folded .vp-lane-count{display:inline-flex;align-items:center;gap:4px;padding:0 5px;
  border-radius:999px;border:1px solid var(--lg-mute-2,#38525b);
  color:var(--lg-mute,#5C7A85);font-weight:400;}
.vp-proj.folded .vp-lane-count .vp-sub-points{gap:3px;}
.vp-proj.folded .vp-lane-count .vp-sub-point{width:5px;height:5px;}
.vp-sidebar-title{text-transform:none;display:flex;align-items:center;gap:6px;}
.vp-sidebar-section-title{padding:16px 12px 6px;font-size:var(--sb-text-micro,10px);color:var(--lg-mute,#5C7A85);}
.vp-sidebar-section-title{list-style:none;display:flex;align-items:center;gap:6px;cursor:pointer;user-select:none;}
.vp-sidebar-section-title::-webkit-details-marker{display:none;}
.vp-stopped-caret{display:inline-block;transition:transform .12s ease;}
[data-section="stopped"][open] > summary .vp-stopped-caret{transform:rotate(90deg);}
.vp-sub-points{display:flex;flex-wrap:wrap;gap:4px;max-width:64px;align-items:center;}
.vp-sub-point{width:4px;height:4px;border-radius:50%;background:var(--lg-mute,#5C7A85);}
.vp-sub-point.conn-auto{background:var(--sb-conn-auto,#FFF76B);}
.vp-sub-point.conn-hitl{background:var(--sb-conn-hitl,#FF4A2D);}
.vp-lane-state.conn-auto{color:var(--sb-conn-auto,#FFF76B);}
.vp-lane-state.conn-hitl{color:var(--sb-conn-hitl,#FF4A2D);}
.vp-lane-notice{font-size:var(--sb-text-micro,10px);color:var(--lg-hot,#EAFBFF);}
${WIRE_PANEL_CSS}
${SETTINGS_PANEL_CSS}
${LANE_PICKER_CSS}
${MIDI_PINS_CSS}
${COMMAND_PALETTE_CSS}
${ACTIONS_CSS}
${ACTIVITY_POINT_CSS}
${SHELL_RAIL_CSS}
.vp-lane-status{width:14px;flex:0 0 14px;text-align:center;font-size:12px;color:var(--lg-mute,#5C7A85);}
.vp-lane-status[data-lane-state="requesting"],.vp-sidebar-requests,.vp-repo-requests{color:var(--sb-conn-hitl,#f28dd3);}
.vp-lane-status[data-lane-state="working"]{color:var(--sb-conn-auto,#e8c46c);animation:vp-lane-spin 2s linear infinite;}
.vp-lane-status[data-lane-state="unread"]{color:var(--sb-activity-completed,#78a7ed);}
.vp-lane-status.has-error{color:var(--sb-activity-error,#ef777d);}
.vp-lane-leading{display:inline-flex;align-items:center;width:12px;flex:0 0 12px;}
.vp-lane-elapsed{width:3ch;flex:0 0 3ch;text-align:right;font:var(--sb-text-micro,10px) monospace;color:var(--lg-mute,#5C7A85);}
.vp-lane-detail{flex:0 0 100%;min-width:0;display:flex;align-items:center;gap:8px;height:17px;overflow:hidden;}
.vp-lane-summary{flex:1 1 45%;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-size:var(--sb-text-micro,10px);color:var(--color-text-secondary);}
.vp-lane-detail .vp-lane-ground{flex:0 1 50%;padding:0;overflow:hidden;white-space:nowrap;}
.vp-lane-count,.vp-repo-requests,.vp-sidebar-requests{font-size:var(--sb-text-micro,10px);white-space:nowrap;}
.vp-lane-unread{border:0;border-radius:4px;padding:0 3px;background:var(--color-surface-bg-emphasis);color:var(--sb-activity-completed,#78a7ed);font:inherit;font-size:10px;cursor:pointer;}
@keyframes vp-lane-spin{to{transform:rotate(360deg);}}
/* ④ 3D Prism Flip: 状態が変わった瞬間だけ縦に 1 回転して知らせる（flip-signal.ts）。回転中は working の
   spin より優先する。transform は animation の間だけ（静止中は none）。 */
.vp-lane-status.is-flipping{animation:vp-prism-flip 460ms cubic-bezier(.34,1.56,.64,1);}
@keyframes vp-prism-flip{
  0%{transform:perspective(240px) rotateX(0deg) scale(1);}
  45%{transform:perspective(240px) rotateX(180deg) scale(1.22);}
  100%{transform:perspective(240px) rotateX(360deg) scale(1);}}
@media(prefers-reduced-motion:reduce){.vp-lane-status{animation:none!important;}}
`;
