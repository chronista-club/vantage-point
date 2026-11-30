//! Main area — 単一 wry WebView 内で複数 Pane kind の content を切替表示
//!
//! ## VP-94 Phase 2 / VP-100
//!
//! Phase 1 (VP-95) では sidebar accordion + Pane state を Rust 側に整備した。
//! Phase 2 では main area を **canvas + terminal の 2 WebView から、単一 WebView** に
//! 統合する (β 戦略)。
//!
//! 単一 WebView 内に各 PaneKind の content を全部 mount しておき、
//! `window.setActivePane({kind, paneId, previewUrl})` で表示切替する。
//! 非表示 pane は `display:none` で隠すだけなので、xterm.js + PTY 接続は維持される。
//!
//! ## レイアウト
//! ```text
//! ┌──────────────────────────────────────────┐
//! │ pane-host (relative container)            │
//! │ ┌──────────────────────────────────────┐ │
//! │ │ pane-lane (xterm.js, agent/shell) │ │
//! │ │ ────────────────────────────────────  │ │
//! │ │ pane-preview  (iframe)                │ │
//! │ │ ────────────────────────────────────  │ │
//! │ │ pane-empty    (no selection)          │ │
//! │ └──────────────────────────────────────┘ │
//! └──────────────────────────────────────────┘
//! ```
//!
//! 同時に表示されるのは 1 つの pane のみ (Phase 2)。
//! 複数 pane の同時表示 (split / overlay / tab) は Phase 3 で。
//!
//! ## IPC contract
//! - **Rust → main**: `window.setActivePane({kind, paneId, previewUrl})`
//! - **main → Rust**: 既存の terminal IPC (`{t:'in'/'resize'/'ready'/'copy'/'debug'}`) のみ
//!
//! ## PTY 接続
//! Phase 2 時点では xterm.js 1 instance が PTY 1 つに接続。複数 agent/shell pane を
//! 作っても全部同じ PTY を共有する。pane ごとの PTY 分離は Phase 3 で。

use serde::{Deserialize, Serialize};

/// Rust から main area JS に渡す active pane の payload
#[derive(Debug, Clone, Serialize)]
pub struct ActivePaneInfo<'a> {
    /// Pane kind ("lane" | "preview" | "board" | "runner" | "devices" | "empty" | null)
    /// null = 何も active でない (空状態を表示)。
    /// VP-142 cleanup (PR-ε-4): legacy "canvas" kind 削除 (PR-ε-3 で board body が Smart Canvas surface 物理化)
    pub kind: Option<&'a str>,
    pub pane_id: Option<&'a str>,
    /// Preview kind の URL (preview kind 以外では None)
    pub preview_url: Option<&'a str>,
    /// この Lane が gui (root mode="gui"、sessions 由来 — doc 53 R1) か。terminal kind でのみ意味を持つ。
    ///
    /// chat lane は engine-less (pid=None) が正常形で **xterm instance を持たない**ため、
    /// JS の `showLane` が「xterm が無い = 表示すべき内容が無い」と誤判定して
    /// `#lane-empty` placeholder を ChatView の上に被せてしまう。 本 flag で
    /// 「xterm は無いが ChatView が内容を持つ」を伝え、 placeholder を抑止する。
    pub chat: bool,
    /// Conversation 共通ヘッダ (操縦席) の cwd chip 用: この lane の cwd (絶対 path)。
    /// header は `~` 短縮 + 中略で表示し、click で full path を clipboard copy する。
    /// terminal kind でのみ意味を持つ。None = lane 不明 / 非 lane pane (chip 非表示)。
    ///
    /// cwd は address (pane_id) から導出できない唯一の lane 情報なので、setActivePane に
    /// 相乗りさせて運ぶ (新しい配信チャネルは増やさない — 既存 lane 状態配信経路)。
    pub cwd: Option<&'a str>,
    /// Conversation 共通ヘッダの branch chip 用: sub lane の git branch
    /// (`sub_status.branch` 由来、「安価に取れる場合のみ」)。
    /// main / 取得不能時は None (chip 非表示)。
    pub branch: Option<&'a str>,
    /// Conversation 共通ヘッダの lane 名 chip 用: `LaneInfo.name`（表示名）。
    /// 現状 server 側は常に None のため JS 側は addr 由来の短縮名に fallback するが、
    /// 将来 name が populate された時にヘッダだけ古い表示に取り残されないよう
    /// cwd / branch と同じ経路で供給しておく（JS 側 entry.tsx は受け取り済み）。
    pub lane_name: Option<&'a str>,
    /// Conversation 共通ヘッダの session chip 用: active engine の session id
    /// （`LaneInfo.engine_session_id` 由来）。tui は ConversationEvent が流れないため
    /// event 経路では供給されず、この setActivePane 相乗りが唯一の供給路になる
    /// （gui では event 由来の真値が上書きする — LaneHeader 側で OR merge）。
    pub session_id: Option<&'a str>,
    /// Conversation 共通ヘッダの chip prefix 用: **root session の agent**（= slot に載る engine 種別、
    /// "claude" / "codex" / "grok" 等）。session chip の engine 別 prefix 導出に使う。doc 39 P4-C:
    /// 供給値は `LaneInfo.agent_name`（root の engine）優先で、無ければ lane 固定 `agent` に
    /// fallback（push_active_view が解決済み — cross-engine root で chip prefix が正しく点く）。
    pub agent: Option<&'a str>,
}

/// `window.setActivePane(info)` を呼ぶ JS スニペットを生成
pub fn build_set_active_pane_script(info: &ActivePaneInfo<'_>) -> String {
    let json = serde_json::to_string(info).unwrap_or_else(|_| "null".into());
    format!("window.setActivePane({})", json)
}

/// Pane slot の矩形 (CSS pixel、main area 左上原点)
///
/// VP-100 γ-light: HTML grid の slot 矩形を JS の ResizeObserver から
/// IPC で Rust に push する。Phase 2 時点では store するだけ、Phase 4+ で
/// native overlay が追加された時にこの値で `tao::Window::set_position` を
/// 同期する。詳細は memory:vp_app_native_overlay_resize_ghost.md。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SlotRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// 統合 HTML から外部 script 化した SolidJS bundle (doc 48 Phase 1)。
/// `MAIN_VIEW_ASSETS` (app.rs) が `vp-asset://app/*.bundle.js` として baked 配信し、
/// `VP_WEBVIEW_DEV=<assets dir>` 設定時は `web_assets::serve` の disk-read が優先される
/// (= cargo build なしの bundle 差替え = HMR)。vendor 静的 JS/CSS は inline のまま
/// (dev loop で変わるのは bundle だけ)。
pub const EDITOR_HOST_BUNDLE_JS: &str = include_str!("../../assets/editor-host.bundle.js");
pub const SIDEBAR_BUNDLE_JS: &str = include_str!("../../assets/sidebar.bundle.js");

/// Main area の HTML (xterm.js + canvas placeholder + preview iframe + empty state)
///
/// 旧 `terminal::TERMINAL_HTML` を発展させたもの。xterm.js 周りの copy/paste / OSC 52 /
/// Creo tokens 統一は維持。kind 切替を window.setActivePane で行う。
pub const MAIN_AREA_HTML: &str = concat!(
    r#"<!doctype html>
<html lang="en" data-theme="contrast-dark">
<head>
<meta charset="utf-8">
<title>vp-app main</title>
<style>
"#,
    include_str!("../../assets/creo-tokens.css"),
    r#"
</style>
<style>
"#,
    include_str!("../../assets/vp-tokens.css"),
    r#"
</style>
<style>
"#,
    include_str!("../../assets/creo-components.css"),
    r#"
</style>
<style>
"#,
    // xterm.css は生成物 — build.mjs が node_modules/@xterm/xterm から複写する
    // (*.bundle.js と同じ扱い、build.rs が存在を guard)。bundle 側から head へ注入せず
    // ここに焼くのは、直後に続く app 側の上書き規則 (.xterm-viewport::-webkit-scrollbar 等) が
    // **同じ <style> の後ろ**に来る cascade 順を保つため。
    include_str!("../../assets/xterm.css"),
    r#"
html,body{margin:0;padding:0;height:100%;width:100%;background:var(--color-surface-bg-base);color:var(--color-text-primary);font-family:var(--vp-font-sans),var(--typography-family-sans);font-weight:300;}
body{overflow:hidden;}
/* 額縁 = Principal Layout の 3x3（doc 87 §2 / §7）。creo-ui の CUEdgeShell と同じ area 名の grid に
   region を載せる（位置語彙 data-region、PL-2）: leftEdge = #sidebar-root / center = #host /
   rightEdge = #right-sidebar。up / down の track は枠だけ用意し、**中身の無い edge は DOM を描かない**
   （CUEdgeShell の <Show> と同じ — auto の track は 0 に畳まれる）。境界の取っ手（.shell-resizer）は
   region ではないので、left と center / center と right の間に専用の track を持つ。
   ⚠️ CUEdgeShell の component 自体は mount しない — それには #host を Solid の中へ移す（reparent）
   必要があり、doc 49 R1（DOM を reparent しない — xterm は再生成できず、iframe は読み直しになる）を破る。額縁は属性と CSS だけで揃える。
   editor-root は額縁の外（floating overlay）。 */
#app-shell{display:grid;width:100%;height:100%;
  grid-template-columns:auto auto minmax(0,1fr) auto auto;
  grid-template-rows:auto minmax(0,1fr) auto;
  grid-template-areas:
    "up up up up up"
    "left left-handle center right-handle right"
    "down down down down down";}
/* 左 edge = rail 列 + peek（doc 87 §8 slice 1）。中身は sidebar bundle の ShellRail.tsx（creo-ui の
   CURail）が描き、#sidebar-root は**中身の幅**（列 48px + peek）になる。peek の幅は shell-layout.ts が
   drag / 復元で --vp-peek-w に書き（180〜640px、永続）、CURail が peekWidth で受ける。slim (`Cmd+[`) は
   CURail が peek を畳む（幅 0）ので列だけになる。⚠️ ここで width を決めない — 幅の動き（slim ⇄ full の
   transition）は CURail の peek の 1 か所が持つ（#sidebar-root にも transition を置くと 2 つの動きが
   ずれて、peek が一瞬はみ出す / 隙間が出る）。min-width は sidebar bundle が描く前の列の席。 */
#sidebar-root{grid-area:left;--vp-rail-w:48px;--vp-peek-w:280px;min-width:var(--vp-rail-w);
  height:100%;overflow:hidden;}
#host{grid-area:center;position:relative;height:100%;min-width:0;min-height:0;}
#shell-resizer-left{grid-area:left-handle;}
#shell-resizer-right{grid-area:right-handle;}
/* R sidebar (`Cmd+]`): 右の帯 (edge rail) の伸びた形 (doc 82)。既定は閉 (rail 形)。
   開閉 class (body.rsb-open) は right-sidebar.ts が書く。開くと right の track が幅を持ち #host が縮む —
   doc 55 の reflow 規律どおり user 操作起点の reflow のみ。 */
/* shell layout の取っ手（L|main と main|R の境界、shell-layout.ts が配線）。
   幅 5px の帯。VS Code / Finder と同じく「境界そのものを掴む」作法にした（専用グリップを
   常時出すと、装飾が 1 つ増えるわりに学習の助けにならない）。 */
.shell-resizer{flex:none;width:5px;height:100%;cursor:col-resize;
  background:transparent;transition:background .12s ease;
  /* 掴みやすさのため見た目より広く当たる。負 margin で隣の pane に食い込ませる。 */
  margin:0 -2px;z-index:5;position:relative;}
.shell-resizer:hover{background:color-mix(in srgb,var(--color-brand-primary),transparent 70%);}
/* ⚠️ 掴んでいる間は **ゆっくり明滅**する（周期・沈み込みは下の :root token）。
   目的は 2 つ — ①いま動かせる状態だと把握しやすい ②明滅そのものが「ドラッグで動く」
   ことを暗に伝える。速い点滅は警告の語彙になるので、脈拍より遅いところまで落としてある。 */
.shell-resizer.dragging{background:var(--color-brand-primary);
  animation:shell-resizer-breathe var(--vp-resizer-breathe-ms)
    var(--vp-resizer-breathe-easing) infinite;}
@keyframes shell-resizer-breathe{
  0%,100%{opacity:1;}
  50%{opacity:var(--vp-resizer-breathe-dip);}}
/* drag 中は iframe（board の html item / preview）に pointer を奪わせない。
   奪われると drag が途中で死ぬ（透明 iframe が wheel を吸った #899 と同じ性質）。 */
body.shell-resizing iframe{pointer-events:none;}
body.shell-resizing{cursor:col-resize;user-select:none;}
@media (prefers-reduced-motion:reduce){
  .shell-resizer{transition:none;}
  .shell-resizer.dragging{animation:none;}}

/* R sidebar = edge rail の伸びた形 (doc 82)。幅は shell の 25% (min 320px) が既定で、drag で
   変えた値も % のまま shell-layout.ts が --vp-rsb-pct に書いて永続化する。中身は 3 起点の縦 accordion
   (上 = Lane / 中央 = Pull Requests / 下 = Debug Log — .tri-anchor の規約)。
   ⚠️ 幅は item の width ではなく **right の track** に持たせる。grid item の % 幅は container ではなく
   track に対して解決され、auto の track では循環して効かない（flex 時代の width:25% は使えない）。
   track の % は grid container（= shell）の幅に対して解決されるので、旧来と同じ「shell の 25%」になる。 */
body.rsb-open #app-shell{grid-template-columns:auto auto minmax(0,1fr) auto max(320px, var(--vp-rsb-pct, 25%));}
#right-sidebar{grid-area:right;display:none;min-width:0;height:100%;box-sizing:border-box;
  background:var(--color-surface-bg-subtle);
  border-left:1px solid var(--color-surface-border,#1f2233);-webkit-app-region:no-drag;}
body.rsb-open #right-sidebar{display:flex;}
.rsb-section.rsb-absent{display:none !important;}
.rsb-section{display:flex;flex-direction:column;min-height:0;}
.rsb-sec-head{display:flex;align-items:center;gap:8px;padding:7px 12px;flex:none;cursor:pointer;user-select:none;
  border-top:1px solid var(--color-surface-border,#1f2233);}
.anchor-top>.rsb-section:first-child .rsb-sec-head{border-top:0;}
.rsb-sec-head:hover{background:var(--color-surface-bg-emphasis);}
.rsb-chevron{flex:none;color:var(--color-text-tertiary);transition:transform .12s ease;}
.rsb-section.open .rsb-chevron{transform:rotate(90deg);}
.rsb-title{font-size:11px;letter-spacing:.08em;color:var(--color-text-secondary);text-transform:uppercase;}
.rsb-count{font-size:10px;color:var(--color-text-tertiary);font-family:var(--vp-font-mono),var(--typography-family-mono);}
.rsb-sec-tools{display:flex;gap:4px;margin-left:auto;align-items:center;}
.rsb-sec-body{display:none;min-height:0;}
.rsb-section.open>.rsb-sec-body{display:flex;flex-direction:column;}
/* 中央 (PR) は溢れたら中で scroll。下 (Log) は開いた時に高さを持つ (tail は高さが無いと読めない) */
#rsb-sec-prs.open{min-height:0;}
#rsb-prs-body{flex:1 1 auto;min-height:0;overflow:auto;padding:2px 4px 6px;}
#rsb-sec-log.open>.rsb-sec-body{height:38vh;}
.rsb-icon-btn{display:flex;align-items:center;justify-content:center;width:22px;height:20px;padding:0;
  border:1px solid transparent;border-radius:5px;background:transparent;color:var(--color-text-tertiary);cursor:pointer;}
.rsb-icon-btn:hover{color:var(--color-text-primary);border-color:var(--color-surface-border-subtle);}
/* Lane 節 = rail の住人が付け替わってくる先。同じ .rail-btn を label 付きの行で見せる
   (hover で滑り出していた data-label を常時の文字にする)。 */
#rsb-lane-body{padding:4px 8px 8px;gap:2px;max-height:40vh;overflow:auto;}
#rsb-lane-body #edge-rail-stow-host{align-items:stretch;overflow:visible;}
#rsb-lane-body .rail-btn{width:100%;height:28px;justify-content:flex-start;gap:8px;padding:0 8px;flex:none;}
#rsb-lane-body .rail-btn::after{position:static;transform:none;opacity:1;padding:0;border:0;background:none;
  font-size:11.5px;color:inherit;overflow:hidden;text-overflow:ellipsis;transition:none;}
#rsb-lane-body .rail-btn:hover::after{transform:none;}
.rsb-tabs{display:flex;gap:4px;}
.rsb-tab{padding:2px 10px;border:1px solid var(--color-surface-border-subtle);border-radius:6px;
  background:transparent;color:var(--color-text-tertiary);cursor:pointer;font-size:10.5px;
  font-family:var(--vp-font-mono),var(--typography-family-mono);}
.rsb-tab.active{color:var(--color-text-primary);background:var(--color-surface-bg-emphasis);}
#rsb-log{flex:1;margin:0;padding:8px 10px;overflow:auto;white-space:pre-wrap;word-break:break-all;
  font-family:var(--vp-font-mono),var(--typography-family-mono);font-size:10.5px;line-height:1.5;
  color:var(--color-text-secondary);user-select:text;}
/* VP-140 (PR-ε-1): 3D Frame Layout Engine 化。 旧 `.pane{display:none} + .pane.active{display:block}`
   による visibility gating を廃止、 left/top/width/height/opacity を JS (Frame Engine renderer.ts) で
   制御する形に inversion。 Pane は分割で生まれるのではなく、 frame 全体に対する transform を持つ
   独立 portable object として配置される (LSCM 公理 A1 と同型構造)。
   `.active` class は legacy 互換 (sendSlotRect / showLane gate) のため renderer が primary pane に
   付け替える、 表示制御自体は opacity が司る。 transition 速度は creo-ui-editor-host の token として
   `--frame-transition-ms` で runtime 編集可能 (Ctrl+Shift+E)。 */
:root{
  --frame-transition-ms:220ms;
  --frame-transition-easing:cubic-bezier(.2,.8,.2,1);
  /* shell の取っ手（L|main / main|R の境界）を掴んでいる間の明滅。
     ⚠️ **直値で keyframes に埋めない** — `Ctrl+Shift+E`（creo-ui-editor-host）で
     runtime 編集できるよう token にする（`--frame-transition-ms` と同じ流儀）。
     ⚠️ 値は **実機で掴みながら Editor で決めたもの**（mako 2026-08-06）。机上で置いた
     初期値（789ms / dip 0.675 = 76 BPM 相当）は実際に触ると速く・強すぎた。
     - 周期 1694ms ≒ 35 BPM。脈拍より更に遅く、「呼吸」に近い
     - 底の不透明度 0.775（振れ幅 0.225）。存在は判るが視線を引っ張らない */
  --vp-resizer-breathe-ms:1694ms;
  --vp-resizer-breathe-dip:0.775;
  --vp-resizer-breathe-easing:ease-in-out;
  /* Pane の名札（上段）token。「上 = この pane が何であるか（居る間 変わらない素性）」を
     載せる帯の見た目を、実装 2 本（静的 .pane-header と SolidJS の #lane-header）で共有する。
     doc 29/30 の Edge Ring（上 = global / 下 = local）を pane スケールへ再適用した縦軸に基づく。
     以前は 28px（.pane-header）と 30px（#lane-header）で高さが割れており、隣り合うと段差が
     見えていた（2026-07-23 の実機比較）。値の SSOT はここ 1 箇所。 */
  --vp-nameplate-h:28px;
  --vp-nameplate-pad-x:10px;
  --vp-nameplate-font-size:12px;
  --vp-nameplate-bg:var(--color-surface-surface);
  --vp-nameplate-border:1px solid var(--color-surface-border-subtle);
  /* VP-143: Conversation terminal (xterm.js) の Live Token 群。 creo-ui-editor-host (Ctrl+Shift+E)
     で runtime 調整可能。 JS 側 createLaneInstance が値を読んで `new Terminal({...})` を構築、
     MutationObserver が documentElement style 変更を捕捉して全 terminal に setter +
     fitAddon.fit() + WS resize 通知で伝播 → 既存 lane terminal も即時反映。
     default は旧 hardcoded 値と同じなので既存挙動への regression なし。 */
  --terminal-font-size:16;
  --terminal-line-height:1.27;
  --terminal-letter-spacing:0;
  /* font zero-start (2026-07-11): Conversation terminal は principal mono ('UDEV Gothic NF'、
     Nerd Font glyph 込み) のみ。 bundle はせず local (OS install 済) font を名前参照、
     未 install 環境は末尾 monospace に縮退するのでどの OS でも描画は壊れない。 */
  --terminal-font-family:'UDEV Gothic NF', monospace;
  --terminal-cursor-style:bar; /* "bar" / "block" / "underline" */
  /* 二重 3x3 Frame の 3D 空間の動き（spec mem_1ChYVN1uqfTbkG5DyUgTSx）。Editor（Ctrl+Shift+E）の
     「3D 空間の動き」で runtime 編集できる token（editor/app-fields.ts）。
     ⚠️ どれも **animation の間だけ**使う — 静止中の要素の transform / perspective は `none` に保つ
     （`none` 以外は position:fixed の子孫の containing block になり、#pane-lane 内の popup
     `.eh-root-picker`（#pane-lane へ portal）/ `.er-menu`（#edge-rail の中）が pane の原点ぶんずれる）。
     だから perspective も #host の property でなく、keyframe の transform の perspective() に入れる。 */
  --vp-stage-perspective:1400px;
  --vp-scene-depth-z:-72px;
  --vp-scene-tilt-deg:1.5deg;
  --vp-rail-hinge-deg:14deg;
}
.pane{
  position:absolute;
  left:0;top:0;width:100%;height:100%;
  opacity:0;
  pointer-events:none;
  /* wheel 吸い込み根治（2026-07-24）: opacity:0 でも iframe が compositor の scroll
     hit-test に残るため、投影前の boot 窓も含めて hit-test から外す（app-panes.ts の
     投影が visible 時に inline visibility:visible で上書きする）。 */
  visibility:hidden;
  transition:
    top var(--frame-transition-ms) var(--frame-transition-easing),
    left var(--frame-transition-ms) var(--frame-transition-easing),
    width var(--frame-transition-ms) var(--frame-transition-easing),
    height var(--frame-transition-ms) var(--frame-transition-easing),
    opacity calc(var(--frame-transition-ms) * 0.82) ease;
  will-change:top,left,width,height,opacity;
}
.pane.active{pointer-events:auto;}
.pane.terminal{padding:0;}
/* ① 中央ステージの奥行き（Z-Depth、spec mem_1ChYVN1uqfTbkG5DyUgTSx）。app-panes.ts が「隠れていた
   pane が現れた瞬間」だけ data-arrive を付け、1 回きりの keyframe で奥から手前へ来る。
   - stage: 訪問先など、浅い所（-28px）から
   - depth: ✕ で戻る訪問の出発点。訪問中は data-depth-pushed で「奥へ退いた」扱いになっていて、
     退いた深さ（--vp-scene-depth-z）と傾き（--vp-scene-tilt-deg）から戻る
   settings の場面（#app-shell[data-scene="settings"]）で作業面を退かせる形は入れない — 静止中も傾けて
   おく必要があり、上の containing block の罠と xterm の文字の滲みを常時抱えるため。
   hit-test の投影（visibility / pointer-events / 全面サイズ）は app-panes.ts のまま変えない —
   ここで動かすのは transform だけで、layout を動かさないので xterm の fit は走らない。 */
.pane[data-arrive]{animation:vp-pane-arrive var(--frame-transition-ms) var(--frame-transition-easing);}
.pane[data-arrive="depth"]{animation-name:vp-pane-return;
  animation-duration:calc(var(--frame-transition-ms) * 1.3);}
@keyframes vp-pane-arrive{
  from{transform:perspective(var(--vp-stage-perspective)) translate3d(0,6px,-28px) scale(.98);}
  to{transform:perspective(var(--vp-stage-perspective)) translate3d(0,0,0) scale(1);}}
@keyframes vp-pane-return{
  from{transform:perspective(var(--vp-stage-perspective)) translate3d(0,6px,var(--vp-scene-depth-z))
    scale(.96) rotateX(var(--vp-scene-tilt-deg));}
  to{transform:perspective(var(--vp-stage-perspective)) translate3d(0,0,0) scale(1) rotateX(0deg);}}
/* 退いた pane の iframe を compositor の scroll hit-test から確実に外す（pane 自体も visibility:hidden
   だが、iframe 側に visibility:visible が書かれても wheel を吸わないよう二重にする — 2026-07-24 の根治）。 */
.pane[data-depth-pushed="true"] iframe{visibility:hidden!important;pointer-events:none!important;}
@media (prefers-reduced-motion:reduce){.pane[data-arrive]{animation:none;}}
/* Conversation 共通ヘッダ (操縦席、mem `vp-pane-common-header`): tui(xterm)/gui(chat) を跨いで
   載り続ける lane-local な情報 + 操作の strip。DOM の器だけを World A が用意し、中身は
   editor-host bundle の LaneHeader component が #lane-header に mount する
   (chat session host と同じ mount 点パターン)。
   高さ 0 が default = header 不在時は xterm/chat が全高 (既存挙動、regression なし)。
   header が内容を持つ時だけ World B が #pane-lane に .lane-header-active を付け、
   strip を開いて session host 群 (#term-session-<n> / .chat-session-host) と lane-empty を
   その分だけ押し下げる
   (= xterm 表示領域を header 分だけ譲る。押し下げ後の container 縮小を ResizeObserver が
   捕捉して fitAddon.fit() が再計算する — 「xterm を圧迫しない」検証点)。 */
/* doc 87 §8.4: lane も CUEdgeShell と同じ位置語彙の 3x3。right は名札の横まで全高。
   空の left/down と、非表示の header/rail は auto track が畳む。DOM の親は変えない (R1)。 */
#pane-lane{--lane-header-h:0px;display:grid;
  grid-template-areas:"up up right" "left center right" "down down right";
  grid-template-columns:auto minmax(0,1fr) auto;
  grid-template-rows:auto minmax(0,1fr) auto;}
#pane-lane.lane-header-active{--lane-header-h:var(--vp-nameplate-h);}
#lane-header{grid-area:up;min-width:0;height:var(--lane-header-h);
  overflow:hidden;z-index:2;}
/* doc 49 LE-P4 PR2: lane 内 tiling は creo-ui-layout の lane scope が担い、JS
   (lane-panes.ts) が resolved rect を inline style (left/top/width/height %) で書く。
   子 Pane (.term-session-host / .chat-session-host) は中身を変えず位置づけだけ absolute。
   inset:0 は JS が走る前の既定 — inline の width/height が入れば over-constraint
   解決 (LTR) で right/bottom が無視され、inline の rect が勝つ。 */
/* 下端の帯（#pane-tabs）は退役（doc 51 §1 A1）— pane chip は tiling 既定で存在理由が
   消え、+ New / Mode 切替は LaneHeader（lane の名札）へ移設した。 */
/* center が header / rail の残りを受け持ち、子 pane の absolute rect の基準になる。 */
#lane-panes{grid-area:center;position:relative;min-width:0;min-height:0;
  background:var(--color-border,#2a3040);}
/* outline は隣接 Pane との区切り線 (旧 flex gap:1px の後継 — layout に影響しない描画のみの線)。 */
#lane-panes > *{position:absolute;inset:0;background:var(--color-bg,#0f1115);
  outline:1px solid var(--color-border,#2a3040);outline-offset:-1px;}
/* 要件 3: フォーカスが**視認できる**。内側 ring なので幅を食わず、区切り線とも干渉しない。 */
/* ③ 注目 pane の Elevation: 隣より一段手前に浮く（外側の影）。z-index は resizer（20）と浮いた board
   （30）より下 — 境界の取っ手を覆わない。spec memory の translateZ(4px) は採らない — 静止中の transform は
   pane 内の fixed popup の containing block になる（:root の 3D token の注記）。focus していない pane を
   沈める演出も入れない — 並べた console を読み比べる時に、読んでいる側の文字が暗くなるため。 */
#lane-panes > .pane-focused{z-index:2;
  box-shadow:inset 0 0 0 1px var(--sb-conn-auto,#22E0FF),0 10px 28px rgba(0,0,0,.42);}
/* ③ lead ⇄ sub の Fractal Dive（lane-panes.ts の setActiveLane が data-dive を 1 回付ける）。
   lead → sub は奥から（in）、sub → lead は手前から（out）、同格は横から（lateral）。 */
#lane-panes[data-dive]{animation:vp-lane-dive-in 200ms cubic-bezier(.2,.8,.2,1);}
#lane-panes[data-dive="out"]{animation-name:vp-lane-dive-out;}
#lane-panes[data-dive="lateral"]{animation-name:vp-lane-dive-lateral;}
@keyframes vp-lane-dive-in{
  from{opacity:.55;transform:perspective(var(--vp-stage-perspective)) translate3d(0,6px,-32px) scale(.975);}
  to{opacity:1;transform:perspective(var(--vp-stage-perspective)) translate3d(0,0,0) scale(1);}}
@keyframes vp-lane-dive-out{
  from{opacity:.55;transform:perspective(var(--vp-stage-perspective)) translate3d(0,-6px,24px) scale(1.02);}
  to{opacity:1;transform:perspective(var(--vp-stage-perspective)) translate3d(0,0,0) scale(1);}}
@keyframes vp-lane-dive-lateral{
  from{opacity:.7;transform:perspective(var(--vp-stage-perspective)) translate3d(14px,0,-12px) scale(.99);}
  to{opacity:1;transform:perspective(var(--vp-stage-perspective)) translate3d(0,0,0) scale(1);}}
/* ③ 右端の rail から pane を戻す（unstow）と、rail 側から回り込んで開く。 */
#lane-panes > [data-unstowing="true"]{animation:vp-pane-unstow 220ms cubic-bezier(.2,.8,.2,1);}
@keyframes vp-pane-unstow{
  from{opacity:.3;transform:perspective(900px) translate3d(28px,0,-28px) rotateY(-14deg) scale(.94);}
  to{opacity:1;transform:perspective(900px) translate3d(0,0,0) rotateY(0deg) scale(1);}}
@media (prefers-reduced-motion:reduce){
  #lane-panes[data-dive],#lane-panes > [data-unstowing="true"]{animation:none;}}
#lane-panes > .pane-resizer{inset:0 auto 0 auto;width:8px;transform:translateX(-50%);
  z-index:20;background:transparent;cursor:col-resize;touch-action:none;outline:none;}
#lane-panes > .pane-resizer::after{content:"";position:absolute;inset:0 3px;background:transparent;}
#lane-panes > .pane-resizer:hover::after,
#lane-panes > .pane-resizer:focus-visible::after,
#lane-panes > .pane-resizer.dragging::after{background:var(--sb-conn-auto,#22E0FF);}
body.pane-resizing,body.pane-resizing *{cursor:col-resize!important;user-select:none!important;}
body.pane-resizing iframe{pointer-events:none;}
/* Phase 2.5: per-Lane instance container。各 .lane-pane が absolute で重なり active のみ表示。 */
.lane-pane{position:absolute;inset:0;display:none;}
.lane-pane.active{display:block;}
/* doc 50 §4.6 A6 ②: term pane にも名札が載る。名札の DOM と中身は World B（SolidJS の
   SessionPlate）が host に差し込むが、**xterm を下げる責務は World A 側**に置く —
   `.lane-pane` は World A の持ち物なので、その位置決めも World A が持つ（World B は
   host に `.has-term-plate` を付けるだけ = DOM 所有の境界を跨がない、doc 33 §8）。
   名札は絶対配置で上端に載せ、xterm はその分だけ top を下げる。 */
.has-term-plate > .lane-pane{top:var(--vp-nameplate-h);}
.term-plate{position:absolute;top:0;left:0;right:0;height:var(--vp-nameplate-h);
  z-index:1;overflow:hidden;}
/* doc 33 §9: 切替 progress overlay。center を覆い、resume 確定まで表示 (= switch lock)。
   grid-area で header / rail を避け、switch 中も lane identity を見せ続ける（doc 87 §8.4）。 */
#console-switching{grid-area:center;position:absolute;inset:0;display:none;z-index:20;
  align-items:center;justify-content:center;
  background:color-mix(in srgb, var(--color-bg,#0f1115) 82%, transparent);backdrop-filter:blur(2px);}
#console-switching.active{display:flex;}
.console-switching-card{display:flex;flex-direction:column;align-items:center;gap:14px;
  color:var(--color-text-secondary,#a8b0c0);font-size:13px;
  font-family:var(--vp-font-sans),var(--typography-family-sans);}
.console-switching-spinner{width:26px;height:26px;border-radius:50%;
  border:2.5px solid var(--color-border,#2a3040);border-top-color:var(--color-accent,#3b82f6);
  animation:console-spin .7s linear infinite;}
@keyframes console-spin{to{transform:rotate(360deg);}}
@media (prefers-reduced-motion:reduce){.console-switching-spinner{animation-duration:1.6s;}}
.lane-pane .lane-term{padding:0;height:100%;width:100%;box-sizing:border-box;}
/* どの Lane も無い時の placeholder (active class で表示制御、 default は表示)。
   center に重ねる — header / rail 不在時は空の track が畳まれて全面になる。 */
#lane-empty{grid-area:center;position:absolute;inset:0;display:none;place-items:center;color:var(--color-text-tertiary);text-align:center;}
#lane-empty.active{display:grid;}
#lane-empty .lane-empty-icon{width:44px;height:44px;display:block;margin:0 auto .75rem;opacity:.55;}
#lane-empty h1{font-weight:400;font-size:1.1rem;margin:0;}
#lane-empty p{margin:.25rem 0 0;font-size:.85rem;}
/* VP-141 (PR-ε-2): Pane header chrome — pane に「ヘッダ + body」 構造を持たせる共通 chrome。
   icon + agent 名 + breadcrumb + actions (Clear 等) を提供。 terminal pane (Conversation、 xterm.js
   full-bleed) は header なしで除外。 .pane-header と .pane-body は両方 position:absolute なので
   .pane.agent/empty の display:grid context から opt-out される (centering は body 側の
   `.center` modifier で個別制御)。 */
.pane-header{
  position:absolute;
  top:0;left:0;right:0;height:var(--vp-nameplate-h);
  display:flex;
  align-items:center;
  gap:8px;
  padding:0 var(--vp-nameplate-pad-x);
  font-size:var(--vp-nameplate-font-size);
  background:var(--vp-nameplate-bg);
  border-bottom:var(--vp-nameplate-border);
  user-select:none;
  -webkit-app-region:drag;
  z-index:1;
  /* 名札は 1 行きり。溢れは折り返さず省略する（board の "Board" が 2 行に割れて
     隣の pane と高さが揃わなくなっていた実機バグ、2026-07-23）。 */
  white-space:nowrap;
  overflow:hidden;
}
.pane-header .pane-title{
  flex:1;
  display:flex;
  align-items:center;
  gap:6px;
  color:var(--color-text-primary);
  min-width:0;
  overflow:hidden;
}
/* glyph は Phosphor (iconify-icon)。sidebar は既に CreoIcon で統一済で、額縁だけ絵文字が
   残っていたのを揃えた (2026-07-23)。iconify-icon の既定サイズは 1em なので、寸法は
   font-size で決まる = 周囲の文字と自然に揃う。 */
iconify-icon{display:inline-flex;align-items:center;flex-shrink:0;vertical-align:-0.125em;}
.pane-header .pane-icon{flex-shrink:0;font-size:14px;display:inline-flex;align-items:center;}
/* 名前は最優先で残し、breadcrumb（従属情報）から先に削る。 */
.pane-header .pane-name{font-weight:500;flex-shrink:0;}
.pane-header .pane-breadcrumb{color:var(--color-text-tertiary);font-size:11px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
.pane-header .pane-actions{
  display:flex;
  gap:4px;
  -webkit-app-region:no-drag;
  /* doc 50 §2: ツール（Clear / ×）は名札に常設しない — 縦軸に乗らない操作は hover で
     召喚する（mako 決定 2026-07-23 の暫定形。恒久の home は右 edge 構想 = 棚上げ中）。
     focus-within はキーボード到達性の保険（Tab で入れば見える）。 */
  opacity:0;
  transition:opacity .12s ease;
}
.pane-header:hover .pane-actions,
.pane-header:focus-within .pane-actions{opacity:1;}
.pane-header .pane-action-btn{
  cursor:pointer;
  padding:2px 8px;
  font-size:11px;
  background:transparent;
  border:1px solid var(--color-surface-border-subtle);
  border-radius:4px;
  color:var(--color-text-secondary);
  font-family:inherit;
}
.pane-header .pane-action-btn:hover{background:var(--color-surface-bg-emphasis);color:var(--color-text-primary);}
.pane-body{
  position:absolute;
  top:var(--vp-nameplate-h);left:0;right:0;bottom:0;
  overflow:auto;
}
.pane-body.center{display:grid;place-items:center;}
.pane-body iframe{width:100%;height:100%;border:0;background:#fff;}
/* board (board) pane — doc 52 §10 wave 0: lane tiling の 1 枚。#lane-panes > * の absolute inset を
   受けた上で、中身を plate / content / history-strip の縦並びにする。solid surface で載せて
   背後の xterm が透けないようにする（旧 pp-overlay の可読性対策の後継）。 */
#lane-board{display:flex;flex-direction:column;background:var(--color-surface-bg-base);
  font-family:var(--vp-font-sans),var(--typography-family-sans);font-weight:300;}
/* code pane（コードブラウザ P1）— positioning は board の鏡写し（solid surface で背後の
   xterm を透けさせない）。中身の見た目は CodePane.tsx の CODE_PANE_CSS 側。 */
#lane-code{display:flex;flex-direction:column;background:var(--color-surface-bg-base);
  font-family:var(--vp-font-sans),var(--typography-family-sans);font-weight:300;}
/* board の名札 — 台の中で「これは Board の board」と読める最小 chrome + Clear。 */
.board-plate{flex:0 0 auto;display:flex;align-items:center;justify-content:space-between;
  gap:8px;padding:4px 10px;border-bottom:1px solid var(--color-surface-border,#1f2233);
  background:var(--color-surface-bg-subtle);}
.board-plate-name{display:inline-flex;align-items:center;gap:6px;font-size:12px;
  color:var(--color-text-secondary);letter-spacing:.02em;}
/* 鮮度（doc 52 §5 計器盤）: cursor item の最終更新時刻。name の右に寄せ、控えめに。 */
.board-freshness{margin-left:auto;margin-right:10px;font-size:11px;
  color:var(--color-text-tertiary,#8a8fa3);font-variant-numeric:tabular-nums;
  font-family:var(--typography-family-mono);white-space:nowrap;}
.board-clear-btn{border:1px solid var(--color-surface-border,#1f2233);background:transparent;
  color:var(--color-text-tertiary);font-size:11px;padding:1px 8px;border-radius:4px;cursor:pointer;
  font-family:inherit;transition:color .1s ease,border-color .1s ease,background .1s ease;}
.board-clear-btn:hover{color:var(--color-text-primary);background:var(--color-surface-bg-emphasis);}
/* doc 55: board float 投影 — 右側余白に浮かぶ層。rect (px) は board-view.ts が inline で書く
   (#lane-panes > * の inset:0 / outline を specificity で上書き)。他 pane は 1px も動かない。 */
#lane-board.board-floating{inset:auto;z-index:30;outline:none;
  border:1px solid var(--color-surface-border,#1f2233);border-radius:10px;
  box-shadow:0 12px 40px rgba(0,0,0,.45);overflow:hidden;}
#lane-board.board-floating .board-plate{cursor:grab;user-select:none;}
#lane-board.board-floating.board-interacting .board-plate{cursor:grabbing;}
/* drag / resize 中は下の iframe に pointer を食わせない (doc 55 実装留意 — setPointerCapture の保険)。 */
#lane-board.board-interacting iframe{pointer-events:none;}
/* resize の取っ手 (float 時のみ出す)。左右の縁 + 下辺 + 両下角。「いつもの挙動」の
   本命は右下 (se) — 実機 dogfood (2026-07-30) で右系の不在が「横は動かせない」に見えた。
   overflow:hidden で外側は切れるため、当たりは内側に広めに取る。 */
#lane-board .board-rs{display:none;position:absolute;z-index:6;}
#lane-board.board-floating .board-rs{display:block;}
.board-rs-w{left:-3px;top:0;bottom:0;width:10px;cursor:ew-resize;}
.board-rs-e{right:-3px;top:0;bottom:0;width:10px;cursor:ew-resize;}
.board-rs-s{left:0;right:0;bottom:-3px;height:10px;cursor:ns-resize;}
.board-rs-sw{left:-4px;bottom:-4px;width:18px;height:18px;cursor:nesw-resize;}
.board-rs-se{right:-4px;bottom:-4px;width:18px;height:18px;cursor:nwse-resize;}
/* edge rail（doc 56 prototype）: 右端の帯 = lane 級動詞の家。B 形（帯）が既定 —
   「lane に対して何ができるか」を初見にも見せ切る（mako 2026-07-30）。grid の right track を
   占有し、R sidebar 展開時 / lane 不在時は display:none で track ごと畳む（doc 87 §8.4）。 */
/* 3 起点の規約（doc 82 §規約）: 縦の帯の要素は上詰めで積まない。起点は上 / 中央 / 下の
   3 箇所で、各要素はどれかの slot に属する。上は上端から下へ、下は下端から上へ伸び、
   中央は残りの中で中央に置かれる。上下 slot は同じ伸び率（flex-grow 1）で余白を分け合うので、
   上下の中身が同じ高さなら中央は正確に中央 — 片方が大きく開いても上端 / 下端の anchor は崩れない
   （中央が押される）。中央だけが縮む（min-height:0）= 中身が溢れたら中央の中で scroll する。 */
.tri-anchor{display:flex;flex-direction:column;min-height:0;}
.tri-anchor>.anchor-top{flex:1 0 auto;display:flex;flex-direction:column;justify-content:flex-start;}
.tri-anchor>.anchor-center{flex:0 1 auto;display:flex;flex-direction:column;justify-content:center;min-height:0;}
.tri-anchor>.anchor-bottom{flex:1 0 auto;display:flex;flex-direction:column;justify-content:flex-end;}
#edge-rail{grid-area:right;position:relative;width:36px;z-index:25;
  padding:10px 0;box-sizing:border-box;
  background:var(--color-surface-bg-subtle);
  border-left:1px solid var(--color-surface-border,#1f2233);}
#edge-rail .vrail-slot{align-items:center;gap:8px;}
/* R sidebar 展開中は rail を隠す — rail ⇄ R sidebar は同じ住人の 2 態 (doc 82)。住人は
   R の Lane 節へ付け替わっているので、帯が消えても動詞は失われない。
   EdgeRail.setLane が inline display を書くため !important でのみ上書きできる。 */
body.rsb-open #edge-rail{display:none !important;}
#edge-rail-new-host{display:contents;}
/* しまった pane の置き場 = 帯の中央の slot */
#edge-rail-stow-host{display:flex;flex-direction:column;align-items:center;gap:6px;min-height:0;overflow:auto;}
/* PR ボタン（doc 82）: open 件数 badge は右上の小さな数字 */
.rail-pr .rail-pr-count{position:absolute;top:-3px;right:-4px;min-width:14px;height:14px;padding:0 3px;
  box-sizing:border-box;border-radius:7px;background:var(--color-brand-primary,#3b82f6);color:#fff;
  font-size:9px;line-height:14px;text-align:center;font-family:var(--vp-font-mono),var(--typography-family-mono);}
.rail-stowed .rail-stowed-badge{display:none;position:absolute;top:2px;right:2px;width:7px;height:7px;border-radius:50%;background:var(--color-accent,#e2b96f);}
.rail-stowed.has-badge .rail-stowed-badge{display:block;animation:board-badge-pulse 1.6s ease-in-out infinite;}
.rail-stowed.has-badge{color:var(--color-text-primary);}
@media (prefers-reduced-motion:reduce){.rail-stowed.has-badge .rail-stowed-badge{animation:none;}}
/* rail の住人の共通の見た目（New / board 取っ手 / 将来の lane 級動詞） */
.rail-btn{position:relative;display:flex;align-items:center;justify-content:center;
  width:28px;height:28px;padding:0;border:1px solid transparent;border-radius:8px;
  background:transparent;color:var(--color-text-tertiary);cursor:pointer;font-size:15px;}
.rail-btn:hover{color:var(--color-text-primary);background:var(--color-surface-bg-emphasis);
  border-color:var(--color-surface-border,#1f2233);}
/* hover label: 帯の左に滑り出す（発見性 — 初見が「何ができるか」を読める） */
.rail-btn::after{content:attr(data-label);position:absolute;right:calc(100% + 10px);top:50%;
  transform:translateY(-50%) translateX(4px);white-space:nowrap;padding:3px 10px;
  border-radius:6px;background:var(--color-surface-bg-emphasis);
  border:1px solid var(--color-surface-border,#1f2233);color:var(--color-text-secondary);
  font-size:11px;opacity:0;pointer-events:none;transition:opacity .12s ease,transform .12s ease;}
.rail-btn:hover::after{opacity:1;transform:translateY(-50%) translateX(0);}
/* board 取っ手の新着 badge（doc 55） */
#board-handle-badge{display:none;position:absolute;top:2px;right:2px;width:7px;height:7px;
  border-radius:50%;background:var(--color-brand-primary,#3b82f6);}
#board-handle.has-badge #board-handle-badge{display:block;animation:board-badge-pulse 1.6s ease-in-out infinite;}
/* 新着点灯中は取っ手自体も持ち上げる (dogfood 発見 2026-07-30: 暗色 on 暗色の取っ手は
   存在を知らないと気づけない)。常時は控えめのまま、知らせたい瞬間だけ光る。 */
#board-handle.has-badge{color:var(--color-text-primary);
  border-color:var(--color-brand-primary,#3b82f6);
  box-shadow:0 0 10px color-mix(in srgb, var(--color-brand-primary,#3b82f6) 55%, transparent);}
@keyframes board-badge-pulse{50%{opacity:.35;}}
@media (prefers-reduced-motion:reduce){#board-handle.has-badge #board-handle-badge{animation:none;}}
/* Devices 🧲 pane: device 一覧の行。名前と IN/OUT バッジが素の連結で「Roto-ControlIN · OUT」に
   見えていた（2026-07-23 実機）— gap + バッジの弱色化で読めるように。 */
.device-list{display:flex;flex-direction:column;gap:2px;padding:10px 16px;}
.devices-device{display:flex;align-items:baseline;gap:10px;}
.devices-device-io{color:var(--color-text-tertiary,#8a8fa3);font-size:.78em;letter-spacing:.06em;}
/* 計器: 掴んでいるか（● 掴んでいる / ◌ 譲渡中 / ○ 対応外）と、最後に触られた時刻。
   name を伸ばして状態は右寄せにする — 一覧を縦に走査したとき dot が縦一列に揃う。 */
.devices-device-name{flex:1 1 auto;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
.devices-device-hold{flex:0 0 auto;display:inline-flex;align-items:baseline;gap:4px;
  font-size:.78em;color:var(--color-text-tertiary,#8a8fa3);}
.devices-device-dot{font-size:.9em;line-height:1;}
.devices-device-touch{flex:0 0 auto;min-width:5.5em;text-align:right;
  font-size:.78em;color:var(--color-text-tertiary,#8a8fa3);font-variant-numeric:tabular-nums;}
/* 掴んでいる = 生きている色。譲渡中は「user が意図してそうした」ので警告色にはしない
   （壊れていない — 貸しているだけ）。対応外は最も静かに置く。 */
.devices-device[data-hold="held"] .devices-device-hold{color:var(--lg-cyan-dim,#1C6C7C);}
.devices-device[data-hold="released"] .devices-device-hold{color:var(--sb-conn-auto,#FFF76B);}
.devices-device[data-hold="unsupported"] .devices-device-hold{opacity:.55;}
.devices-empty{color:var(--color-text-tertiary,#8a8fa3);padding:10px 16px;margin:0;}
/* board markdown render 領域 (PR-ε-3 で mcp__show 経由 markdown が流れ込む rendering target)。
   font zero-start (2026-07-11): 旧 Mizolet/みぞれ 直指定を principal token に置換 (2 書体統一)。 */
/* ink stage（doc 52 §3）: #board-content を充填 + overlay / palette の位置決め基準。 */
#ink-stage{position:relative;flex:1 1 auto;min-height:0;display:flex;flex-direction:column;}
.board-content{flex:1 1 auto;min-height:0;overflow:auto;
  padding:16px 20px;color:var(--color-text-primary);font-size:13px;line-height:1.6;
  font-family:var(--vp-font-sans),var(--typography-family-sans);font-weight:300;}
/* ink 赤: shottr と同じ 1 色固定（意図的に単色 — 描くのは「場所と関係を指す指」）。 */
#ink-stage{--vp-ink-color:#ff5b4d;}
/* 透明レイヤー: 道具未選択（.ink-off）時は pointer-events:none で下の item を素通し
   （text 選択 / Clear ボタンが生きる）。道具選択で auto に切り替え描画を捕まえる。
   overlay は div（HTML box 全体を捕まえる）。空白部分を透過させないため svg には委ねない。 */
#ink-overlay{position:absolute;inset:0;pointer-events:none;touch-action:none;z-index:4;
  user-select:none;-webkit-user-select:none;}
#ink-overlay:not(.ink-off){pointer-events:auto;cursor:crosshair;}
/* 描画キャンバス: div いっぱいの svg。pointer は div が捕まえるので自身は none。 */
#ink-canvas{position:absolute;inset:0;width:100%;height:100%;pointer-events:none;
  overflow:visible;}
#ink-canvas .ink-note{font:600 14px var(--vp-font-sans),var(--typography-family-sans);
  fill:var(--vp-ink-color);paint-order:stroke;stroke:rgba(0,0,0,.55);stroke-width:3px;
  stroke-linejoin:round;}
/* text 注釈の入力ボックス（配置は ink.ts が left/top を絶対指定）。 */
#ink-text{position:absolute;display:none;transform:translate(-2px,-50%);z-index:6;
  background:rgba(12,14,22,.92);color:var(--vp-ink-color);border:1px dashed var(--vp-ink-color);
  border-radius:4px;font:600 14px var(--vp-font-sans),var(--typography-family-sans);
  padding:2px 6px;outline:none;min-width:120px;}
/* 道具パレット: stage 下端中央に浮かす。撮影時は ink.ts が visibility:hidden にする。 */
#ink-palette{position:absolute;left:50%;bottom:12px;transform:translateX(-50%);z-index:8;
  display:flex;align-items:center;gap:3px;padding:5px;
  background:var(--color-surface-bg-subtle);border:1px solid var(--color-surface-border,#1f2233);
  border-radius:10px;box-shadow:0 6px 22px rgba(0,0,0,.4);}
#ink-palette button{background:none;border:1px solid transparent;border-radius:7px;
  width:36px;height:32px;color:var(--color-text-tertiary);cursor:pointer;
  display:grid;place-items:center;padding:0;font-family:inherit;transition:color .1s,border-color .1s,background .1s;}
#ink-palette button:hover{color:var(--color-text-primary);background:var(--color-surface-bg-emphasis);}
#ink-palette button.ink-active{color:var(--vp-ink-color);border-color:var(--vp-ink-color);
  background:color-mix(in srgb,var(--vp-ink-color) 12%,transparent);}
#ink-palette button:disabled{opacity:.35;cursor:default;}
#ink-palette .ink-sep{width:1px;height:20px;background:var(--color-surface-border,#1f2233);margin:0 3px;}
#ink-palette svg{display:block;pointer-events:none;}
#ink-send{width:auto!important;padding:0 14px!important;font-weight:600;font-size:13px;
  color:var(--color-surface-bg-base)!important;background:var(--vp-ink-color)!important;
  border-color:var(--vp-ink-color)!important;}
#ink-send:hover:not(:disabled){filter:brightness(1.08);}
#ink-send:disabled{opacity:.4;background:var(--vp-ink-color)!important;}
/* 送信結果の一時トースト（成功/失敗）。ink.ts が textContent + .show を付ける。 */
#ink-toast{position:absolute;left:50%;bottom:54px;transform:translateX(-50%);z-index:9;
  max-width:80%;padding:5px 12px;border-radius:6px;font-size:12px;pointer-events:none;
  background:var(--color-surface-bg-emphasis);color:var(--color-text-primary);
  border:1px solid var(--color-surface-border,#1f2233);opacity:0;transition:opacity .15s;}
#ink-toast.show{opacity:1;}
#ink-toast.ink-error{color:var(--vp-ink-color);border-color:var(--vp-ink-color);}
.board-content h1{font-size:1.6rem;font-weight:500;margin:0 0 .5rem;color:var(--color-text-primary);}
.board-content h2{font-size:1.3rem;font-weight:500;margin:1.2rem 0 .5rem;}
.board-content h3{font-size:1.1rem;font-weight:500;margin:1rem 0 .4rem;}
.board-content p{margin:.5rem 0;color:var(--color-text-secondary);}
.board-content code{background:var(--color-surface-surface);padding:1px 5px;border-radius:3px;font-family:var(--typography-family-mono);font-size:.9em;}
.board-content pre{background:var(--color-surface-surface);padding:12px;border-radius:6px;overflow-x:auto;}
.board-content pre code{background:transparent;padding:0;}
.board-content a{color:var(--color-brand-primary);}
.board-content ul,.board-content ol{padding-left:1.5em;margin:.5rem 0;}
.board-content blockquote{border-left:3px solid var(--color-brand-primary-subtle);margin:.5rem 0;padding:0 1em;color:var(--color-text-tertiary);}
.board-content table{border-collapse:collapse;margin:.5rem 0;}
.board-content th,.board-content td{border:1px solid var(--color-surface-border-subtle);padding:4px 8px;}
.board-content hr{border:0;border-top:1px solid var(--color-surface-border-subtle);margin:1rem 0;}
.pp-placeholder{color:var(--color-text-tertiary);font-style:italic;}
/* content_type=html: sandbox iframe を board pane いっぱいに広げる。
   renderBoard が container に .board-content-html を付与し full-bleed に切り替える。 */
.board-content.board-content-html{padding:0;height:100%;}
/* html item の iframe。⚠️ 背景を白で塗らない — 土台（board-render の boardHtmlPrelude）が
   body に --color-surface-bg-base を敷くので、白を残すと素の HTML が読み込まれるまでの
   一瞬だけ白く光る。全部入りで書かれた既存 item は自分で背景を塗るので影響しない。 */
.board-html-frame{width:100%;height:100%;border:0;display:block;
  background:var(--color-surface-bg-base);}
/* VP-140: display:none/active gate 廃止、 always display:grid。 visibility は opacity (Frame Engine) が司る. */
/* VP-142 cleanup: .pane.canvas rules 削除 (pane-canvas HTML element 削除に伴い)。
   board body が Smart Canvas surface を物理化したため pane-canvas は vestigial。 */
.pane.preview iframe{width:100%;height:100%;border:0;background:#fff;}
/* Phase 5-A: Repo-scope Agent placeholder panes (board/runner ほか) */
.pane.agent{display:grid;place-items:center;}
.pane.agent main{text-align:center;max-width:520px;padding:0 24px;}
.pane.agent h1{font-weight:500;font-size:1.6rem;margin:0 0 .5rem;color:var(--color-text-primary);}
.pane.agent p{color:var(--color-text-tertiary);margin:.25rem 0;font-size:.95rem;}
.pane.agent .sub{font-size:.85rem;color:var(--color-text-tertiary);opacity:.85;margin-top:1rem;line-height:1.6;}
.pane.agent .brand{color:var(--color-brand-primary);}
.pane.empty{display:grid;place-items:center;}
.pane.empty main{text-align:center;color:var(--color-text-tertiary);}
.pane.empty h1{font-weight:400;font-size:1.1rem;margin:0;}
.pane.empty p{margin:.25rem 0 0;font-size:.85rem;}
/* xterm 内 scrollbar を Creo tokens で統一 */
.xterm-viewport::-webkit-scrollbar{width:8px;}
.xterm-viewport::-webkit-scrollbar-track{background:transparent;}
.xterm-viewport::-webkit-scrollbar-thumb{background:var(--color-surface-border);border-radius:4px;}
.xterm-viewport::-webkit-scrollbar-thumb:hover{background:var(--color-brand-primary-subtle);}
/* contrast-dark の terminal ANSI 16 色 — creo-ui に red/green/yellow/blue/cyan が無いので
   いつもの色空間メソッド (OKLCH) で hue rotation して role に合った色を synthesize。
   chroma は brand と同等 (~0.16)、L=0.65 (normal) / 0.78 (bright) で
   背景 (L=0.16) との contrast を WCAG AA 以上確保。
   関連: mem_1CaSmvKgsX2AQxRYFYgNM3 (Main pane shell), creo-ui contrast-dark theme. */
:root[data-theme="contrast-dark"]{
  --terminal-ansi-black:oklch(0.20 0.02 280);
  --terminal-ansi-red:oklch(0.65 0.18 25);
  --terminal-ansi-green:oklch(0.70 0.15 145);
  --terminal-ansi-yellow:oklch(0.78 0.13 90);
  --terminal-ansi-blue:oklch(0.65 0.16 255);
  --terminal-ansi-magenta:oklch(0.70 0.18 320);
  --terminal-ansi-cyan:oklch(0.72 0.13 195);
  --terminal-ansi-white:var(--color-text-secondary);
  --terminal-ansi-bright-black:var(--color-text-tertiary);
  --terminal-ansi-bright-red:oklch(0.78 0.20 25);
  --terminal-ansi-bright-green:oklch(0.82 0.18 145);
  --terminal-ansi-bright-yellow:oklch(0.88 0.15 90);
  --terminal-ansi-bright-blue:oklch(0.78 0.18 255);
  --terminal-ansi-bright-magenta:oklch(0.82 0.20 320);
  --terminal-ansi-bright-cyan:oklch(0.85 0.15 195);
  --terminal-ansi-bright-white:var(--color-text-primary);
}
</style>
</head>
<body>
<div id="app-shell">
<!-- WebView 統合 (step 3a): sidebar bundle (SolidJS) の mount 先。bundle は外部 script
     (sidebar.bundle.js、doc 48 Phase 1 で inline → 外部化) が mount する。 -->
<div id="sidebar-root" data-region="leftEdge"></div>
<!-- shell layout: L sidebar と main の境界。掴んで幅を変える（shell-layout.ts が配線）。
     slim のときは shell-layout.ts が display:none にする（掴めないものに取っ手を見せない）。 -->
<div id="shell-resizer-left" class="shell-resizer" role="separator" aria-orientation="vertical"
     aria-label="サイドバーの幅"></div>
<div id="host" data-region="center">
  <!-- 各 .pane の attribute 規約 (VP-141 で 2 attribute に分離):
       - data-kind="..."     : 静的 (HTML hardcode、 「lane」「preview」 等の kind classification)
       - data-app-pane="..." : 静的 (HTML hardcode、 app scope の creo-ui-layout が配置を引く pane id、
                               app-pane-registry.ts の APP_PANE_REGISTRY と 1:1 — id / data-kind も同じ行が持つ。
                               pane を足す時は表とここの両方に置く (shell-registries.dom.test.ts が 1:1 を固定、
                               doc 87 §8.2)。旧 frame-engine の data-frame-id を doc 87 §1.1 で改名 —
                               「frame」は motion 層の語に残す、doc 49 §5)
       - data-pane-id="..."  : 動的 (active pane 切替時に active-pane.ts が Lane address 等で
                               setAttribute、 VP-100 γ-light native overlay sync 用 / Phase 4+ 同期 target)
       配置の住所と legacy native overlay sync の attribute を分離しているのは、 Lane click で
       legacy 側 setAttribute が静的な住所を hijack して配置の lookup が undefined
       → 非表示投影 → pane が見えなくなる回帰を防ぐため (VP-141 fix)。 ⚠️ だから data-app-pane を
       data-pane-id に寄せてはいけない。
       VP-100 γ-light: ResizeObserver が slot rect を IPC で送る (Phase 4+ で native overlay 同期に使う)。 -->
  <!-- Phase 2.5 (per-Lane instance) → doc 50 §4.6 A6: pane-lane 内の #lane-panes に
       (lane, session) ごとの xterm.js instance を mount。 active な instance だけ display:block。 -->
  <!-- VP-140 fail-safe: pane-lane は Frame Engine が apply される前から visible にしておく。
       inline opacity:1 を CSS .pane{opacity:0} default より優先させ、 Frame Engine 不在 / 起動失敗時も
       少なくとも Conversation terminal は見える状態を保つ (= conversation が default visible 約束)。
       Frame Engine 起動後は inline style.opacity を engine が上書きする (main-focus:1 / pp-focus:0)。 -->
  <div class="pane terminal" id="pane-lane" data-kind="lane" data-app-pane="lane" style="opacity:1;pointer-events:auto;visibility:visible;">
    <!-- Conversation 共通ヘッダ (操縦席) の mount 点。器だけ World A が置き、editor-host bundle の
         LaneHeader が中身を render する。lane 切替で内容だけ差し替わる (帰属は lane の Conversation、
         tui/gui を跨いで同一 header が載り続ける)。default 高さ 0、内容がある時だけ開く。 -->
    <div id="lane-header" data-region="upEdge"></div>
    <!-- doc 46 P1 → doc 49 LE-P4 PR2 → doc 50 P1: lane の表示領域 = N 枚の Pane を並べる
         tiling の器。配置は creo-ui-layout の lane scope (lane-panes.ts) が resolved rect を
         inline で書く。子は **session ごとの host 群**を動的に生やす:
         `#term-session-<n>`（tui xterm、World A 所有・中身に触れない）と
         `#chat-session-<n>`（World B の lane-panes が生やす）。どちらも 1 session = 1 Pane。
         旧 #console-chat-host 固定 1 枚 / 静的 #lane-host（root 専用の term host）は退役 —
         host の身元を role でなく session に紐づけた（doc 50 §4.6 A6、`ensureTermHost`）。
         下端の帯 (#pane-tabs) は doc 51 §1 A1 で退役 — 表示は既定 tiling、
         + New / Mode 切替は LaneHeader (lane の名札) へ移設。 -->
    <div id="lane-panes" data-region="center">
      <!-- board (board) pane — doc 52 §10 wave 0: app 層の #pane-board から lane tiling へ
           引っ越した「貼る台」。**lane に 1 枚の静的 host**（board は lane-scoped、
           表示 lane は常に 1 つ = xterm と同じ性質）。roster に載るのは board 非空のときだけで、
           位置決めは lane-panes.ts が担う。中身の #board-content / #board-history-strip は移設のみで
           id 不変 = board-render.ts / HistoryStrip / board-handler の render 先は変わらない。 -->
      <div id="lane-board">
        <div class="board-plate">
          <span class="board-plate-name"><iconify-icon icon="ph:compass"></iconify-icon> Board</span>
          <!-- 鮮度: cursor item の updatedAt を board-handler が「更新 HH:MM:SS」で書く（doc 52 §5 計器盤）。
               出力元は repo の updatedAt 一箇所（content 手書きに依存しない）。 -->
          <span id="board-freshness" class="board-freshness"></span>
          <!-- doc 55 §7: form 切替（float ⇄ dock）。文言は「これから行ける先」を board-view.ts が書く。 -->
          <button class="board-clear-btn" id="board-form-btn" title="float ⇄ dock (Ctrl+Shift+N)">Float</button>
          <!-- しまう（Pane のしまうモード）: rail の縦中央へ。docked のときだけ意味がある（float は float のまま） -->
          <button class="board-clear-btn" id="board-stow-btn" title="この pane をしまう（右の rail に移す）">→|</button>
          <button class="board-clear-btn" data-action="clear" data-target="board" title="board を空にする">Clear</button>
        </div>
        <!-- ink（対話面、doc 52 §3）: #board-content の上に透明レイヤーを重ねて描く。renderBoard は
             #board-content の innerHTML を差し替えるので overlay は sibling（stage 直下）に置く。
             stage = 描画対象 = snapshot 矩形。overlay / palette / text input の挙動は ink.ts。 -->
        <div id="ink-stage">
          <div class="board-content" id="board-content"></div>
          <!-- overlay は **div**（HTML box 全体で pointer を捕まえる）。中の svg で描く。
               svg root を直に armed にすると、SVG の pointer-events 既定 visiblePainted の
               ため空白部分が透過し pointerdown が下の文字に落ちて text 選択に吸われる。 -->
          <div id="ink-overlay" class="ink-off" aria-label="対話面 描画レイヤー">
            <svg id="ink-canvas">
              <defs>
                <marker id="ink-arrowhead" markerWidth="9" markerHeight="8" refX="7" refY="4" orient="auto">
                  <path d="M0,0 L8,4 L0,8 z" fill="var(--vp-ink-color)"></path>
                </marker>
              </defs>
            </svg>
          </div>
          <input id="ink-text" type="text" placeholder="文字を入力 → Enter" aria-label="ink text 注釈の入力" />
          <div id="ink-palette" role="toolbar" aria-label="対話面 描画道具"></div>
          <div id="ink-toast" role="status"></div>
        </div>
        <div class="board-history-strip" id="board-history-strip"></div>
      </div>
      <!-- code pane（コードブラウザ P1）: board と同族の **lane に 1 枚の静的 host**・session
           直交。中身は CodePane.tsx（SolidJS mount）、開閉 SSOT は code-view.ts、display を
           書くのは lane-panes（roster render + stray 掃除）**一本**。初期 display:none は
           boot〜初 render の窓で lane-panes 以外の書き手を作らないための初期値（board は
           board-view が display を所有するため不要だが、code に float は無い）。 -->
      <div id="lane-code" style="display:none"></div>
    </div>
    <!-- edge rail（doc 56 prototype、2026-07-30）: lane 級動詞の家 = 右端の帯。原理は
         「動詞の級 = 住所」— New（生成）が上、board 取っ手が続く。pane 級は各 pane の名札、
         app 級（⚙ 設定）はサイドバー下部でここには置かない。B 形（帯）が既定、A 形（浮遊）は
         将来の設定トグル。lane 不在時は EdgeRail.setLane(null) が帯ごと隠す。 -->
    <!-- 3 起点（doc 82 §規約）: 帯の要素は上詰めで積まず、上 / 中央 / 下の slot に属する。
         R sidebar を開いている間、上・中央の host と board 取っ手は R の Lane 節へ付け替わる
         （right-sidebar.ts — 同じ住人の見え方の切替）。
         住人の顔ぶれ・起点・並び・付け替えの有無は edge-residents.ts の EDGE_RESIDENT_REGISTRY が持つ。
         住人を足す時は表とここの両方に置く（shell-registries.dom.test.ts が 1:1 を固定、doc 87 §8.2）。 -->
    <div id="edge-rail" data-region="rightEdge" class="tri-anchor" style="display:none">
      <div class="anchor-top vrail-slot">
        <!-- + New（EdgeRail.tsx が render。machinery は LaneHeader から移設 — 動線一本化） -->
        <div id="edge-rail-new-host"></div>
      </div>
      <div class="anchor-center vrail-slot">
        <!-- しまった pane の置き場（Pane のしまうモード、creo mem_1CfbF4m1sGusje8oMouTu8）: 帯の
             縦中央に kind のアイコンが並ぶ。EdgeRail.tsx が render（'vp:stowed-panes' の鏡）。
             click で中央へ戻す。中身は view 層の状態だけ（AI は書けない）。 -->
        <div id="edge-rail-stow-host"></div>
      </div>
      <div class="anchor-bottom vrail-slot">
        <!-- board の取っ手（doc 55）— 開閉の入口 + 新着 badge。表示状態は user 専有で
             board-view.ts が持つ（AI は書けない）。lane 不在時は board-view も個別に隠す。 -->
        <button id="board-handle" class="rail-btn" data-label="Board (Ctrl+Shift+B)" title="Board を開く / 閉じる (Ctrl+Shift+B)" style="display:none">
          <iconify-icon icon="ph:compass"></iconify-icon>
          <span id="board-handle-badge"></span>
        </button>
        <!-- PR ボタン（doc 82）: 押す = R sidebar を開いて PR 節へ。badge = 最後に取った open 件数。
             EdgeRail.tsx が render。rail 専用（R 側では PR 節そのものが伸びた形）なので付け替えない。 -->
        <div id="rail-pr-host"></div>
      </div>
    </div>
    <!-- doc 33 §9: tui⇄II 切替中の progress overlay (World B)。toggle 押下で .active、
         resume 確定 (session_init) / mode 適用で clear。切替を resume 確定まで見せる + lock。 -->
    <div id="console-switching">
      <div class="console-switching-card">
        <div class="console-switching-spinner"></div>
        <div class="console-switching-msg">セッションを引き継ぎ中…</div>
      </div>
    </div>
    <!-- empty placeholder: どの Lane も無い時に出す -->
    <div id="lane-empty" class="lane-empty active">
      <main>
        <!-- Lane を象徴する Codicon "git-merge" (user 指定、vscode-codicons より)。
             Lane (特に Sub) は git branch ベースの隔離環境なので branch graph
             アイコンが概念に合う。main_view は vp-asset:// 未登録で Nerd Font を
             load できないため、font glyph ではなく自己完結 inline SVG を使う。
             currentColor で text-tertiary に追従。 -->
        <svg class="lane-empty-icon" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true"><path d="M11.5 5.99998C10.9265 6.00006 10.3704 6.19736 9.92505 6.55877C9.47971 6.92018 9.17217 7.42373 9.05402 7.98498C7.17202 7.85998 5.46602 6.96298 5.08102 5.93098C5.67998 5.78724 6.20478 5.42744 6.55479 4.92058C6.9048 4.41373 7.05538 3.7955 6.97763 3.18446C6.89989 2.57343 6.5993 2.0126 6.13352 1.60954C5.66774 1.20648 5.06956 0.989562 4.45369 1.00039C3.83782 1.01121 3.24763 1.24902 2.7963 1.6682C2.34497 2.08738 2.06428 2.65842 2.00806 3.27181C1.95184 3.8852 2.12404 4.49776 2.49165 4.992C2.85925 5.48624 3.39638 5.82737 4.00002 5.94998V10.05C3.393 10.1739 2.85361 10.5188 2.48642 11.0178C2.11923 11.5168 1.95041 12.1343 2.01268 12.7507C2.07495 13.3671 2.36387 13.9385 2.82344 14.3539C3.28301 14.7694 3.88048 14.9995 4.50002 14.9995C5.11956 14.9995 5.71703 14.7694 6.1766 14.3539C6.63616 13.9385 6.92509 13.3671 6.98736 12.7507C7.04963 12.1343 6.88081 11.5168 6.51362 11.0178C6.14643 10.5188 5.60704 10.1739 5.00002 10.05V7.46598C6.15462 8.38805 7.57188 8.92022 9.04802 8.98598C9.1401 9.4506 9.36227 9.8795 9.68867 10.2227C10.0151 10.566 10.4323 10.8094 10.8917 10.9248C11.3511 11.0401 11.8338 11.0225 12.2836 10.8741C12.7334 10.7257 13.1318 10.4526 13.4324 10.0865C13.733 9.72047 13.9234 9.27655 13.9815 8.80647C14.0395 8.33639 13.9629 7.85948 13.7604 7.43128C13.5579 7.00308 13.238 6.64122 12.8378 6.38782C12.4376 6.13442 11.9737 5.99992 11.5 5.99998ZM3.00002 3.49998C3.00002 3.20331 3.08799 2.9133 3.25282 2.66662C3.41764 2.41995 3.65191 2.22769 3.92599 2.11416C4.20008 2.00063 4.50168 1.97092 4.79265 2.0288C5.08363 2.08668 5.3509 2.22954 5.56068 2.43932C5.77046 2.6491 5.91332 2.91637 5.9712 3.20734C6.02908 3.49831 5.99937 3.79991 5.88584 4.074C5.77231 4.34809 5.58005 4.58236 5.33337 4.74718C5.0867 4.912 4.79669 4.99998 4.50002 4.99998C4.10219 4.99998 3.72066 4.84194 3.43936 4.56064C3.15805 4.27933 3.00002 3.8978 3.00002 3.49998ZM6.00002 12.5C6.00002 12.7966 5.91205 13.0867 5.74722 13.3333C5.5824 13.58 5.34813 13.7723 5.07404 13.8858C4.79996 13.9993 4.49836 14.029 4.20738 13.9712C3.91641 13.9133 3.64914 13.7704 3.43936 13.5606C3.22958 13.3509 3.08672 13.0836 3.02884 12.7926C2.97096 12.5016 3.00067 12.2 3.1142 11.926C3.22773 11.6519 3.41999 11.4176 3.66666 11.2528C3.91334 11.088 4.20335 11 4.50002 11C4.89784 11 5.27938 11.158 5.56068 11.4393C5.84198 11.7206 6.00002 12.1022 6.00002 12.5ZM11.5 9.99998C11.2033 9.99998 10.9133 9.91201 10.6667 9.74718C10.42 9.58236 10.2277 9.34809 10.1142 9.074C10.0007 8.79991 9.97096 8.49831 10.0288 8.20734C10.0867 7.91637 10.2296 7.6491 10.4394 7.43932C10.6491 7.22954 10.9164 7.08668 11.2074 7.0288C11.4984 6.97092 11.8 7.00063 12.074 7.11416C12.3481 7.22769 12.5824 7.41995 12.7472 7.66662C12.912 7.9133 13 8.20331 13 8.49998C13 8.8978 12.842 9.27933 12.5607 9.56064C12.2794 9.84194 11.8978 9.99998 11.5 9.99998Z"/></svg>
        <h1>Lane が選択されていません</h1>
        <p>左のサイドバーから Lane を選んでください</p>
      </main>
    </div>
  </div>
  <!-- VP-142 cleanup (PR-ε-4): legacy `pane-canvas` placeholder を削除済。
       VP-42 era の「汎用 Canvas surface」 placeholder だったが、 PR-ε-3 で board body
       (`pane-board` 内 `<div id="board-content">`) が Smart Canvas surface を物理化
       したため vestigial。 doc 13 §10 Q-3 (= Smart Canvas 配置) も PR-ε-3 で確定済。 -->

  <div class="pane preview" id="pane-preview" data-kind="preview" data-app-pane="preview">
    <div class="pane-header">
      <div class="pane-title">
        <span class="pane-icon"><iconify-icon icon="ph:magnifying-glass"></iconify-icon></span>
        <span class="pane-name">Preview</span>
        <span class="pane-breadcrumb" id="preview-breadcrumb">about:blank</span>
      </div>
    </div>
    <div class="pane-body">
      <iframe id="preview-frame" src="about:blank" sandbox="allow-same-origin allow-scripts"></iframe>
    </div>
  </div>
  <!-- doc 52 §10 wave 0: Board は app 層の pane を退役し、lane tiling の board pane
       （#lane-board、上方 #lane-panes 内）へ引っ越した。runner / Devices / Preview は app pane のまま。 -->
  <div class="pane agent" id="pane-runner" data-kind="runner" data-app-pane="runner">
    <div class="pane-header">
      <div class="pane-title">
        <span class="pane-icon"><iconify-icon icon="ph:plant"></iconify-icon></span>
        <span class="pane-name">Runner</span>
        <span class="pane-breadcrumb">Code Runner</span>
      </div>
      <div class="pane-actions">
        <button class="pane-action-btn" data-action="close-pane" title="閉じる — 元の配置に戻る"><iconify-icon icon="ph:x"></iconify-icon></button>
      </div>
    </div>
    <div class="pane-body center">
      <main>
        <p>動的生命注入エンジン</p>
        <p class="sub">Phase 6+ で <span class="brand">Ruby eval / process_runner</span> 結合、 inline result preview を実装予定</p>
      </main>
    </div>
  </div>
  <div class="pane agent" id="pane-devices" data-kind="devices" data-app-pane="devices">
    <div class="pane-header">
      <div class="pane-title">
        <span class="pane-icon"><iconify-icon icon="ph:magnet"></iconify-icon></span>
        <span class="pane-name">Devices</span>
        <span class="pane-breadcrumb">Device Registry</span>
      </div>
      <div class="pane-actions">
        <button class="pane-action-btn" data-action="close-pane" title="閉じる — 元の配置に戻る"><iconify-icon icon="ph:x"></iconify-icon></button>
      </div>
    </div>
    <div class="pane-body">
      <div class="device-list" id="device-list">
        <p class="devices-empty">No devices connected</p>
      </div>
    </div>
  </div>
  <!-- VP-140: 旧 active class を削除 (Frame Engine の empty Scene が opacity 制御するため)。 -->
  <div class="pane empty" id="pane-empty" data-kind="empty" data-app-pane="empty">
    <main>
      <h1>No pane selected</h1>
      <p>sidebar から pane を選択してください</p>
    </main>
  </div>
</div>
<!-- sidebar view modes (2026-08-01) → doc 82: R sidebar = 右の帯 (edge rail) の伸びた形。
     開閉 (`Cmd+]`) / 節の開閉 / 住人の付け替え / tail と PR の購読は right-sidebar.ts。 -->
<!-- shell layout: main と R sidebar の境界。R が閉じている間は shell-layout.ts が隠す。 -->
<div id="shell-resizer-right" class="shell-resizer" role="separator" aria-orientation="vertical"
     aria-label="R sidebar の幅"></div>
<!-- R sidebar（doc 82）= edge rail の伸びた形。3 起点の縦 accordion — 上 = Lane（rail の住人が
     付け替わってくる）/ 中央 = Pull Requests / 下 = Debug Log。開閉と付け替えは right-sidebar.ts。 -->
<div id="right-sidebar" class="tri-anchor" data-region="rightEdge" aria-label="R sidebar">
  <div class="anchor-top">
    <section id="rsb-sec-lane" class="rsb-section" data-section="lane">
      <div class="rsb-sec-head" role="button" aria-expanded="true">
        <iconify-icon class="rsb-chevron" icon="ph:caret-right"></iconify-icon>
        <span class="rsb-title">Lane</span>
      </div>
      <div class="rsb-sec-body" id="rsb-lane-body"></div>
    </section>
  </div>
  <div class="anchor-center">
    <section id="rsb-sec-prs" class="rsb-section" data-section="prs">
      <div class="rsb-sec-head" role="button" aria-expanded="true">
        <iconify-icon class="rsb-chevron" icon="ph:caret-right"></iconify-icon>
        <span class="rsb-title">Pull Requests</span>
        <span class="rsb-count" id="rsb-prs-count"></span>
        <div class="rsb-sec-tools">
          <button class="rsb-icon-btn" id="rsb-prs-refresh" title="取り直す">
            <iconify-icon icon="ph:arrow-clockwise"></iconify-icon>
          </button>
        </div>
      </div>
      <div class="rsb-sec-body" id="rsb-prs-body"></div>
    </section>
  </div>
  <div class="anchor-bottom">
    <section id="rsb-sec-log" class="rsb-section" data-section="log">
      <div class="rsb-sec-head" role="button" aria-expanded="false">
        <iconify-icon class="rsb-chevron" icon="ph:caret-right"></iconify-icon>
        <span class="rsb-title">Debug Log</span>
        <div class="rsb-sec-tools rsb-tabs">
          <button class="rsb-tab active" data-src="app" title="vp-app のログ (app.kdl.log)">App</button>
          <button class="rsb-tab" data-src="daemon" title="daemon のログ (daemon.kdl.log)">Daemon</button>
        </div>
      </div>
      <div class="rsb-sec-body"><pre id="rsb-log"></pre></div>
    </section>
  </div>
</div>
</div><!-- /#app-shell (WebView 統合 step 3a) -->
<!-- VP-101 Phase A2: creo-ui-editor-host (SolidJS) の mount 先。
     Ctrl+Shift+E で activate される floating overlay (font / theme / token を runtime 編集)。 -->
<div id="editor-root"></div>
<!-- VP-101 Phase A2: creo-ui-editor-host bundle (SolidJS + EditorLayer + tokens auto-discover).
     Ctrl+Shift+E で activate、font / theme / spacing 等を runtime 編集。
     Build: cd crates/vp-app/webview && bun install && bun run build。
     doc 48 Phase 1: inline をやめ外部 script 化。page は custom protocol で load される
     (origin = vp-asset://app) ため相対 src が vp-asset://app/*.bundle.js に解決される。
     旧「with_html は null origin で inline 一択」の制約は with_url 化で失効済。
     classic script (defer/async なし) は文書順 blocking 実行なので inline 時と実行順は不変。 -->
<script src="editor-host.bundle.js"></script>
<!-- WebView 統合 (step 3a): sidebar bundle (SolidJS)。#sidebar-root に mount。 -->
<script src="sidebar.bundle.js"></script>
<!-- 旧 World A（inline xterm JS 976 行）はここにあった。doc 53 §6.5 の畳み込みで
     webview bundle へ移設（`webview/term.ts` = xterm 配線 / `webview/active-pane.ts` =
     pane 切替 + slot rect）。install は `entry.tsx` の module body 末尾で、実行順は
     inline 時と同じ（bundle は classic blocking script なので文書順で走る）。
     Rust → JS の制御面は単一受け口 `window.vpDispatch` の envelope（SSOT = schema/vp-push.kdl、
     型は codegen が両側に出す）。受け側は webview/dispatch.ts。

     xterm.js + addon は npm 依存として term.ts が直 import する（#920 で vendored asset 8 本
     ≈938KB の include_str! を撤去、window global 経由の橋渡しも本 PR で不要になった）。
     CSS だけは cascade 順を保つため上の <style> に焼いたまま（build.mjs が node_modules から複写）。 -->
</body>
</html>"#
);

#[cfg(test)]
mod tests {
    use super::*;

    /// doc 33: chat lane (gui) は `chat: true` で JS に伝わる。
    ///
    /// これが落ちると `showLane` が「xterm instance 無し = 内容無し」と誤判定し、
    /// `#lane-empty` placeholder が ChatView を覆って「Lane が選択されていません」で
    /// 固着する（gui が選べない体感バグ）。
    #[test]
    fn active_pane_script_carries_chat_flag_for_gui_lane() {
        let script = build_set_active_pane_script(&ActivePaneInfo {
            kind: Some("lane"),
            pane_id: Some("vp/root"),
            preview_url: None,
            chat: true,
            cwd: None,
            branch: None,
            lane_name: None,
            session_id: None,
            agent: None,
        });
        assert!(script.contains("\"chat\":true"), "script={script}");
        assert!(script.contains("\"pane_id\":\"vp/root\""));
    }

    /// tui (tui) lane と非 terminal kind は `chat: false`（従来の xterm 判定に従う）。
    #[test]
    fn active_pane_script_chat_false_for_tui_and_stand() {
        let tui = build_set_active_pane_script(&ActivePaneInfo {
            kind: Some("lane"),
            pane_id: Some("vp/sub/x"),
            preview_url: None,
            chat: false,
            cwd: Some("/Users/mako/repos/vp/.vp/lanes/x"),
            branch: Some("mako/x"),
            lane_name: Some("x"),
            session_id: Some("0196-abcd-ef01"),
            agent: Some("claude"),
        });
        assert!(tui.contains("\"chat\":false"), "script={tui}");
        // cwd / branch chip の供給が setActivePane 経由で JS に届くこと（header の情報源）。
        assert!(
            tui.contains("\"cwd\":\"/Users/mako/repos/vp/.vp/lanes/x\""),
            "script={tui}"
        );
        assert!(tui.contains("\"branch\":\"mako/x\""), "script={tui}");
        // tui の session chip 供給路（engine_session_id 相乗り + engine 種別）。
        // tui は ConversationEvent が流れないため、この経路が欠けると chip が出ない
        //（bug mem_1Cd3icsvKiGsQ8TtX8t1FR の再発防止）。
        assert!(
            tui.contains("\"session_id\":\"0196-abcd-ef01\""),
            "script={tui}"
        );
        assert!(tui.contains("\"agent\":\"claude\""), "script={tui}");

        let agent = build_set_active_pane_script(&ActivePaneInfo {
            kind: Some("devices"),
            pane_id: None,
            preview_url: None,
            chat: false,
            cwd: None,
            branch: None,
            lane_name: None,
            session_id: None,
            agent: None,
        });
        assert!(agent.contains("\"chat\":false"), "script={agent}");
        // 非 lane pane は cwd/branch を持たない（chip 非表示）。
        assert!(agent.contains("\"cwd\":null"), "script={agent}");
    }

    // ⚠️ 旧「HTML 文字列に対する assert」4 本（`embedded_show_lane_takes_is_chat_arg` /
    // `embedded_terminal_api_is_session_keyed` / `term_host_is_keyed_by_session_and_never_static` /
    // `xterm_globals_are_supplied_by_the_bundle`）は World A 畳み込みで撤去した。
    // 対象の JS が HTML から消えたので assert が空振りするだけになったため。
    //
    // これらは doc 53 §6.5.1 が言う「**境界に型が無い**ので検証を HTML 文字列に対する assert で
    // 代替している」状態そのものだった。
    //
    // Rust → JS の名前呼びも **制御面は型で塞いだ**（`schema/vp-push.kdl` を SSOT に codegen が
    // 両側へ enum / union を出し、受け口は `window.vpDispatch` 1 本）。引数の数が食い違えば
    // TS のコンパイルが落ちる。残るは高頻度 stream の `vpTerminal.handleOutput` だけで、
    // これは buffer 方針を別に決める必要があるため移行は別 PR。
}
