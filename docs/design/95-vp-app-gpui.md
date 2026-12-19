# 95. `vp-app` の GPUI + `creo-ui-gpui` ネイティブ化設計

> **Status**: Active
> **Date**: 2026-12-10
> **Memory**: `mem_1ChsrGz6pp1Nb9ZGa9i8Vr`（親計画: `mem_1Chsq4M9tGVCfQYz1MAbwv` `[[vp-app-gpui-feasibility]]` / Wave 4: `mem_1Cht9jhXfAoTDkYUPJNwUy`）
> **Related**: [doc 60](60-vp-app-layout.md)、`creo-ui` repo `docs/design/04-gpui-native-layer.md`
> **対象**: `crates/vp-app/**`

## 1. 背景と 4 本柱

従来の `crates/vp-app` は `tao` + `wry`（macOS WKWebView / Windows WebView2）上に SolidJS + xterm.js を載せて構成していた。WebView バンドル（bun / npm / TypeScript codegen）の二重管理コストと、ネイティブ GPU 描画・高頻度会話ストリーム・OS 視差効果・日本語 IME の一貫性を解決するため、公式 **`gpui 0.3.0`**（Apache-2.0）と **`creo-ui-gpui`** を基盤とした純 Rust GPU ネイティブ GUI へ直接置換する。

設計の 4 本柱:

1. **`crates/vp-app` 直接置換（二重クレート禁止）**: 旧 WebView フロントエンドは git 履歴に残るため並列クレートは作らず、`crates/vp-app` を直接置換する。純粋 Rust コア資産（`daemon/*`, `lane/*`, `flows/*`, `voice/*`, `file_explorer.rs`, `gear.rs`, `app/persist.rs`, `app/sidebar_ipc.rs` 等）はそのまま継承する。
2. **Chat + Sidebar の純 GPUI 実装（Wave 1〜2）**: Lrail・Repo/Lane アコーディオン・Status/Usage Strip・Main Workspace・Chat・World・Actions・Devices・Settings を `creo-ui-gpui` プリミティブと DTCG 8 テーマで純 Rust 描画する。
3. **Board の遅延子 WebView 方式（Wave 3 実装済）**: 任意の HTML / SVG / Mermaid を描画する Board ペイン（`src/ui/board_pane.rs`）は、Markdown / Text 系を純 GPUI（`render_markdown` + `CreoSelectableText`）で描画して子 WebView メモリ消費 0 を維持し、`html` / `svg` / `mermaid`（および ` ```mermaid ` を含む Markdown）の時だけ `gpui::Window`（`raw_window_handle::HasWindowHandle`）を親にして `wry::WebViewBuilder::build_as_child` で遅延マウントする。`gpui::canvas` から毎フレーム取得するウィンドウ相対論理矩形を量子化して `set_bounds` を差分同期し、`with_navigation_handler` / `with_new_window_req_handler` で `http(s)://`・`mailto:` を OS 外部ブラウザへ逃がし任意リモート遷移を遮断する。Board 閉鎖・ネイティブ描画への切替・別 Lrail セクション移動・Workspace の `+` ポップオーバー展開時は即座に `set_visible(false)` を呼び、OS 子 View の重なり貫通を防ぐ。ウィンドウクローズ（`on_window_should_close`）と `Quit` 時には子 WebView を確実に teardown / drop する。
4. **Console（PTY）の組み込みネイティブ統合（Wave 4 実装済）**: `crates/vp-app/src/terminal/` に `alacritty_terminal 0.26`（Apache-2.0）+ `base64 0.22` を用いたクリーンルーム実装のネイティブ GPUI ターミナルコンソールを搭載。`repo/terminal/data/{lane_tilde}/out` の Base64 ストリームを `TerminalEmulator` へ流し、live 時の DSR/DA/OSC 4・10・11・12/CSI 14t 応答の即時書き戻し・OSC 52 クリップボード連携・OSC 9/99 通知（replay 時は副作用抑止）・`EntityInputHandler` 日本語 IME 変換オーバーレイ・背景 Quad バッチング・CJK セルスナップ描画・マウス範囲選択・スクロールバック・`Cmd/Ctrl+Click` URL オープン・Windows/Linux `Ctrl+D` EOF 衝突回避（`!TerminalPane` コンテキスト）を実装（実 OS ウィンドウでの IME・描画確認は dogfood で継続検証）。外部ターミナル併用用の「Open in Terminal」ボタンも維持する。

## 2. スレッド・非同期境界

```mermaid
flowchart LR
    subgraph Main["Main Thread (GPUI UI Loop)"]
        APP["gpui_platform::application()"]
        SHELL["VpShell (Entity / Render)"]
        STATE["UiState + Persist"]
        INPUT["CreoInput (EntityInputHandler / IME)"]
        APP --> SHELL
        SHELL --> STATE
        SHELL --> INPUT
    end

    subgraph Tokio["Dedicated Background Thread (vp-tokio-rt)"]
        RT["tokio::runtime::Runtime (multi_thread)"]
        CONN["SharedDaemonConn (単一再接続所有者)"]
        SUBS["subscriptions (repos / lanes / canvas / device / usage)"]
        POLL["pollers (activity / titles / actions_persist)"]
        SESS["LaneConversation / LaneTerminal"]
        RT --> CONN
        CONN --> SUBS
        CONN --> POLL
        CONN --> SESS
    end

    Tokio -- "EventLoopProxy::send_event -> async_channel (0ms reactive)" --> SHELL
    SHELL -- "rt_handle.spawn / spawn_blocking + cmd_tx" --> Tokio
```

### 不変条件（doc 60 からの継承）

- **専用 Tokio スレッドの分離**: `app::boot::TokioThread` が専用 OS スレッド（`vp-tokio-rt`）上で multi-thread Tokio Runtime を所有し、その `Handle` を `AppRuntime` / `WindowRuntime` へ渡す。`crates/vp-app/clippy.toml` による `tokio::spawn` / `tokio::task::spawn` 禁止ルールは GPUI 移行後も維持する。
- **0ms リアクティブ配信（ポーリング禁止）**: `EventLoopProxy<AppEvent>` は `tao` 非依存となり、`async_channel::unbounded()` を内包する。`VpShell::new` は `cx.spawn` 内で `event_rx.recv().await` を直接待ち受け、到着したバーストを `try_recv()` でまとめて `dispatch_routed_event` へ流し 1 回の `cx.notify()` で再描画する。
- **再接続の単一所有者**: `SharedDaemonConn` のみが daemon 再接続を所有する。`repos` / `lanes` / `canvas` / `device` / `usage` / `conversation` / `terminal` の各購読ループは自前の再接続ロジックを持たず、`LaneConversation` / `LaneTerminal` の `cmd_tx` は再接続越しに保持する。
- **会話購読と可視性の契約**: `app::lane_view::keeps_conversation_subscription` の通り、展開中の repo 配下の lane と、折り畳み中 repo であっても active lane であるものは購読を維持し、初回・再接続ともに `conversation_demand_start` を発行する。
- **永続化の所有権**: ウィンドウ矩形・折り畳み状態・active lane 復元カーソル・ウィンドウ個別テーマ上書き（`SessionState.theme`）は引き続き `app::persist::Persist` が単独所有し、GPUI の `observe_window_bounds` / `on_window_should_close` / `Quit` から論理 px ベースの `WindowMetrics` を渡して保存する。

## 3. `crates/vp-app/src/ui/*` のモジュール責務分割

Wave 2〜4 の並列開発（複数 Neon sub-lane による同時実装）でファイル競合を避けるため、UI 層を以下の境界で分割する。

| モジュール | 責務 | 現行状態 (Wave 4) | 担当 Wave |
|---|---|---|---|
| `src/ui/mod.rs` | `VpShell` ルート View、骨格レイアウト（Lrail + Sidebar Peek + Main Area + Rrail + Status Strip）、`async_channel` 受信ループ、ショートカット（`Cmd+Q`, `Cmd+[`, `Cmd+]`, `Cmd+Shift+B`（Board）/ `Cmd+Shift+T`（Open in Terminal）/ `Cmd+Shift+O`（Lane Summary）— 鍵と Center 右上の案内表示は `workspace::HeaderShortcut` が正本、`Cmd+D` / 非 macOS `!TerminalPane` 分離 + `Ctrl+Shift+D`）、`Persist` 接続、クローズ時の子 WebView teardown | **実働** | 共通フレーム |
| `src/ui/lrail.rs` | v0.99.0 準拠 2 段 Lrail（上段 Agents: `Lanes` 未読ドット付 / `World` 要注目ドット付、下段 User Tools: `Actions` / `Devices` / `Settings` + 開閉トグル） | **実働** | Wave 1〜2-B |
| `src/ui/lanes_panel.rs` | Repo アコーディオン展開/折畳（`process:toggle`）、並べ替え・Start/Stop/Restart/Remove、`+ Sub` 作成、`lead` + sub-lane 一覧、`LocalUrls` プローブ・Wire Inbox・Active Lane 切替（`lane:select`） | **実働** | Wave 2-B (`#1344`) |
| `src/ui/status_strip.rs` | 左下（共有状態）: Daemon 接続・Creo Memories・Hub 接続・`usage.rs` エンジンクォータメーター。右下（Window 個別エリア）: Chains の地ステータス・パレットアイコンによる Window テーマ切替（`session.<N>.json` 永続化） | **実働** | Wave 1〜2-B |
| `src/ui/workspace.rs` | Active Lane ヘッダ（Repo・Branch・Address・Engine・Board トグル・「Open in Terminal」ボタン）、セッション一覧タブ・Chat⇄TUI 切替・`+` 新規セッションポップオーバー、Agent Chat / 組み込みネイティブ GPUI Terminal Console と Board ペインの分割・最大化レイアウト | **実働** | Wave 2-A (`#1343`) / Wave 3 / Wave 4 |
| `src/terminal/` | `alacritty_terminal 0.26` 純 Rust VT エミュレータ（`emulator.rs`: Base64 Unison PTY ブリッジ・`CreoTheme` ダーク/ライト調和パレット・スクロールバック 10,000 行・セル選択・`WRAPLINE` URL 検出・OSC 52/9/99）、キー＆ブラケットペーストエンコーダ（`input.rs`: `TermMode` 準拠・`\x1b[201~` 反復サニタイズ）、GPUI `TerminalSessionView`（`view.rs`: `EntityInputHandler` 日本語 IME・背景 Quad バッチング・CJK セルスナップ描画） | **実働** | Wave 4 |
| `src/ui/board_pane.rs` | Board ペイン本体（アイテム履歴の横 1 列フィルムストリップ — 136×46 の横長サムネに構造シルエット（Diff / Table / Diagram / UI / Code / Document）のミニ図版と種別サブラベル、brand 色を使わない中立色の選択 Cursor と非選択の減光、選択の変化でカードを見える位置へ寄せる — ・cursor 切替・個別削除・Clear・Copy・外部ブラウザエクスポート・50%/65%/最大化幅切替）。Markdown/Text は純 GPUI、HTML/SVG/Mermaid/draw.io は `gpui::canvas` 矩形同期による遅延 `wry::build_as_child` 子 WebView + CSP/ナビゲーションガード + 重なり回避 `set_visible(false)`。draw.io はページ切替・ズーム・外部起動・保存追従（[design 102](102-drawio-board.md)） | **実働** | Wave 3 |
| `src/ui/rrail.rs` | Right EdgeRail（36px スリムバー + `Cmd+]` ドロワー）。Board 未読バッジ付きトグルボタン + PRs / Code / Logs 3 タブ | **実働** | Wave 2-A (`#1343`) / Wave 3 |
| `src/ui/rpeek_host/` | R-Peek Plugin Host（`vp-rpeek` v1）。KDL マニフェストの自動発見（`discovery.rs`）、純粋計算（`model.rs`）、`PaneNode` 10 種の creo-ui-gpui 描画（`render.rs`）、接続ワーカーと操作送信（`mod.rs`）。詳細は §5 | **実働** | `vp-rpeek-plugin-host` |
| `src/ui/editor_host.rs` | `CreoEditorHost` (`vp-app#0`) による `/link` ライブレイアウト・密度・`terminal.font_size` 調整統合 | **実働** | Wave 2-B (`#1344`) / Wave 4 |
| `src/ui/world_panel.rs` | World 拠点・Hub ノード一覧と World Lane 選択・接続操作 | **実働** | Wave 2-B (`#1344`) |
| `src/ui/actions_panel.rs` | Actions（Todo / Atlas）一覧・編集・同期面 | **実働** | Wave 2-B (`#1344`) |
| `src/ui/devices_panel.rs` | MIDI / LNX Gear 状態カード（`Held` / `Present` / `Offline`、所有者・revision、`.glb`/`.json` マニフェスト検証、Lease ON/OFF `CreoSwitch` + 他プロセス所有時の Takeover 確認。ただし `ROTO` / `LPD8` は Inspect 専用で Lease トグルを出さず `Inspect 専用` バッジと「Inspect を開く」だけを置き、旧設定で VP が握っていれば「VP から解放して Inspect へ渡す」で OFF + Inspect を開く）、MIDI Lane Pins（#1〜#8、`midi-pins.json`）、Luau スクリプト・接続ポート・直近 HW 制御フィードバック | **実働** | Wave 3 |
| `src/ui/lane_rack.rs` | Devices パネルの `Lane` Rack（`CreoRack` 縦 + `LaneRack` / `ChannelRackLabels::vp_lane()`）。`#1..#8` ピンを 8 strip に投影し、`S` / `R` / `LANE ◀ ▶` / `SESSION ◀ ▶` / `SET` / `CYC` を VP のピン・Lane・Session・Inspector 操作へ戻す。基準の Lane は Devices に入る直前の Lane。nanoKONTROL2 の LNX 状態から Link（`Linked` / `Standby` / `Virtual`）と 1U 折りたたみを決める純粋計算を持つ | **実働** | `vp-creo-rack-integration` |
| `src/ui/settings_panel.rs` | 開発者モード・Repo Root・Daemon 設定・アップデート確認・ユーザ既定の Creo 8 テーマ選択（`vp-app.kdl`、旧 `vp-app.toml` は自動移行） | **実働** | Wave 2-B (`#1344`) |

## 4. やってはいけない

- **GPUI タスク（`cx.spawn` / `background_executor`）内で Tokio 非同期関数を直接呼ぶ**: GPUI の executor には Tokio reactor が無いため panic する。Tokio I/O（Unison / reqwest / `tokio::time` 等）は必ず `runtime.rt_handle.spawn(...)` または `spawn_blocking(...)` へ委譲し、結果を `EventLoopProxy`（`async_channel`）経由で返す。
- **`creo_ui::Scale` を掛けてから `gpui::px()` / `logical_px()` へ渡す**: `gpui::Pixels` は論理 px であり GPUI が内部で `scale_factor()` 倍するため、二重拡大になる。必ず `creo_ui_gpui::logical_px(tokens::*)` を直接使う。
- **手書き 16 進カラー定数（`rgb(0x...)`）を UI コードに書く**: すべての色は `cx.creo_theme()` および `creo_ui::tokens::*` + `to_rgba` / `readable_brand_text` から導出する。
- **`CreoInput` 以外で生の `Enter` キーをフックして送信する**: 日本語 IME 変換確定の `Enter` で誤送信する。テキスト入力の確定は必ず `CreoInput::on_submit`（`InputBuffer::can_submit()` ガード付き）を使う。
- **`gpui-pre` fork 依存クレート（`gpui-component` 等）や `zed-industries/zed` モノレポへの git 依存を混ぜる**: 型二重化と GPL-3.0 / AGPL-3.0 混入を防ぐため、crates.io の公式 `gpui 0.3.0` + `gpui_platform 0.3.0`（Apache-2.0）と `creo-ui-gpui` のみを使う。
- **開発環境で `runtime_shaders` 無しの `gpui_platform` を使う**: Xcode `MetalToolchain` が未導入の macOS 環境で `xcrun metal` 不在によりビルドが止まるため、`gpui_platform` には `features = ["font-kit", "runtime_shaders"]` を維持する。
- **長文（エラー文・通知・質問文・選択肢）を `CreoPill` / `CreoButton` に入れる、横並び flex 行の長文に `min_w_0` を付けない**: どちらも 1 行のまま縮まないため、長文がカード右端を突き抜け、隣の `✕` やボタンも画面外へ押し出される（GPUI の flex item は既定 `min-width: auto`）。Chat では `chat/view.rs` の layout ヘルパ（行 = `wrap_row`、長文 = `wrap_text_slot`、縮ませない部品 = `fixed_slot`、カード面 = `bounded_block`、長文メッセージ = `wrapping_banner`、長い選択肢 = `wrapping_choice_button`）と `chat/markdown.rs` の `md_block` を使う。横のはみ出しを切るのは `overflow_x_hidden()` に限る（`overflow_hidden()` は y も Hidden にし、flex item の自動最小高さが 0 になって、高さが確定したスクロール列の中で縦に潰れる）。1 行で切る契約のラベル（status / Thinking / Tool / ActivityGroup のヘッダ、コードブロックの言語名など、横並び行の中の要素）は従来どおり `.whitespace_nowrap().truncate()`（行の中なので縦潰れは起きない）。

## 5. R-Peek Plugin Host（`vp-rpeek` v1）と `Lnx` タブ

外部ツールが R-Peek にネイティブ GPUI のペインを足すための受け口。契約（マニフェスト文法・Unison `vp-rpeek` チャネル・`PaneSnapshot` / `DispatchAction` の型）の正本は lnx の spec 04 / design 06 で、型は `lnx_client::rpeek`（= `lnx-vp-plugin`）をそのまま使う。`lnx-client` の rev は `crates/vantage-point` と同一に保つ（`Cargo.lock` に rev を増やさない）。

- **発見**（`rpeek_host/discovery.rs`）: `vp_paths::vp_config_dir()/rpeek-plugins/*.kdl`（XDG と `VP_PROFILE` の規約は `vp_paths` が正本）と、macOS App Group `~/Library/Group Containers/3EQKG4B352.tech.anycreative.lnx/vp-rpeek/*.kdl` を `PluginManifest::from_kdl` で読む。同一 `plugin_id` は「`endpoint-file` が実在する方 → `mtime` が新しい方 → パスの辞書順」で 1 つにする。壊れた KDL は捨てずに理由を残し、未検出時の空表示に出す。読み直すのは起動時・R-Peek を開いたとき（`toggle_rrail`）・`Plugins` タブを表示したとき・⇧⌘D のとき（数個の小さな KDL なので同期で読む）。
- **タブ**: `RrailTab::Plugins`（index 7、slug `plugins`）を 1 枠だけ足す。固定の `Copy` enum と配列前提の `Stack` / `focus` を保つため、plugin ごとに `RrailTab` を増やさない。発見 0 件ならレールに出さず（スタックからも外す）、1 件ならマニフェストの `title` / `icon` をそのまま見出しに使い（`icon` は Phosphor 名 → `CreoIconName`、無ければ `PlugsConnected`）、複数なら見出しは `Plugins` で本文に plugin ごとに縦に積む。見出しの 1 行表示は `PaneBadge.count` と接続状態。
- **⇧⌘D**: `shortcut` が `cmd-shift-d`（修飾の順序・大小は正規化して比較）を名乗る plugin があれば、R-Peek の `Plugins` を開く（複数なら `lnx` 優先、次に id 昇順）。無ければ従来どおり L-Rail `Devices` を開く。L-Rail の `Devices` ボタンのクリックは変わらない。それ以外の `shortcut` は v1 ではキーに割り当てない（任意のキーを plugin に奪わせない）。
- **接続**（`rpeek_host/mod.rs`）: `Plugins` タブを初めて表示したときに plugin ごとの接続ワーカー（tokio）を起こす。開かなければ何も接続しない。接続後は `PaneChanged` を待つだけ（待機中は CPU を使わない）。`DispatchAction` は別 task で送り、返答待ちで event 受信を止めない（Unison の event は受信キューから読むのでキャンセルしても取りこぼさない）。切れたら 1s から倍々・30s 上限で再接続し、毎回 `connect_manifest` が `endpoint.json` を読み直すので lnx-server の再起動（port / token の更新）に追従する。再接続待ちの間は snapshot を捨てて「N 秒後に再接続」と最後のエラー・endpoint のパスを出す。マニフェストが消える / 変わると、そのワーカーは command channel が閉じて止まる。
- **描画**（`rpeek_host/render.rs`）: `PaneNode` 10 種（`Chips` / `Card` / `ConfirmBanner` / `Segmented` / `Slider` / `Toggle` / `ButtonRow` / `PromptInput` / `HostSlot` / `KeyValue`）を `CreoButton` / `CreoSurface` / `CreoSwitch` / `CreoSegmented` / `CreoSlider` / `CreoInput` / `CreoPill` / `PresenceDot` だけで描く。色は CreoTheme のトークンだけで、plugin が送る `accent` は使わない。`Card` の `1U → 2U–4U` 展開は server 側の状態（`gear.toggle_expand`）なので、VP は `children` があれば中に積むだけ。`PaneSection` と `HostSlot` の開閉は VP ローカル（`FoldState`、`(plugin_id, id)` 単位。触っていないものは server の `default_collapsed` に従い、snapshot 差し替え・再接続でも保つ）。
- **操作**: すべて `DispatchActionRequest { action_id, value }`。返答の `pane` は revision が古くなければ即時反映し、`error` / `notice` はペイン上部の Pill に出す（次の操作で消える）。スライダーは同じ `action_id` の送信中は最新値だけ保留し、返答が来たら 1 回だけ送る（`LatestWins`）。`PromptInput` は Enter（IME 変換中は発火しない `CreoInput::on_submit`）か送信ボタンで `ActionValue::Text` を送り、欄を空にする。
- **`HostSlot { slot_id: "vp.midi_navigation" }`**: Devices パネルと同じ `devices_panel::render_midi_navigation_sections`（Lane Rack・MIDI Lane Pins `#1..#8`・Luau Scripts）を埋め込む（描画元は 1 つ）。マニフェストが宣言していない slot、VP が知らない slot は理由だけを表示する。`Plugins` タブ表示時に Devices と同じ LNX snapshot を取り直す。

## Status log

- 2026-12-10: Wave 1-A（`#1342`）完了 — Rust `1.100.1` 統一、旧 WebView フロントエンド撤去、`EventLoopProxy` の `async-channel` 化、実 `vp-daemon` 接続の GPUI `VpShell` 基盤構築。
- 2026-12-10: Wave 2-A（`#1343`, `gpui-chat-core`）完了 — 純 Rust 会話状態機械（`src/chat/model.rs`）、選択コピー可能な GFM Markdown レンダラ（`src/chat/markdown.rs` + `CreoSelectableText` + コードブロック Copy ボタン）、対話カード一式（`ask_question` / Permission / `ExitPlanMode` / Codex 対話・MCP elicitation・Queue）・Engine 設定バー・`CreoTextarea` 複数行 Composer + 画像添付（5MB 上限 / 純 Rust RFC 4648 base64）+ 音声入力（`VoiceStart`/`VoiceStop`/`VoiceResult`）、Workspace ヘッダ強化（セッションタブ開閉・Chat⇄TUI 切替・`+` ポップオーバー・`⌘D` / `Ctrl+D`）、Right EdgeRail（`src/ui/rrail.rs`: 36px スリムバー + `⌘]` / `Ctrl+]` 開閉ドロワー、PRs / Code / Logs 3 タブ）を実装。
- 2026-12-10: Wave 2-B（`#1344`）完了 — Sidebar 全パネル（Lanes の `+ Repo` / `+ Sub` / LocalUrls / Wire Inbox、World、Actions、Settings）と `CreoEditorHost`（`vp-app#0`、`src/ui/editor_host.rs`）ライブ調整統合を実装。
- 2026-12-10: Wave 3（`gpui-board-and-devices`）完了 — 普段使い MVP 完成：
  - Board ペイン（`src/ui/board_pane.rs`, `src/app/on_board.rs`, `src/ui/workspace.rs`, `src/ui/rrail.rs`）: 純 GPUI Markdown/Text 描画（子 WebView メモリ 0）と、`html` / `svg` / `mermaid` / ` ```mermaid ` 含有 Markdown 専用の遅延 `wry 0.56` `build_as_child` 子 WebView のハイブリッド切替を実装。`gpui::canvas` によるウィンドウ相対論理矩形同期、Creo テーマ同期 CSS 変数＆CSP 注入、`http(s)://`・`mailto:` クリックの外部ブラウザ委譲（任意リモート遷移遮断）、Board 閉鎖・ネイティブ切替・別セクション移動・`+` ポップオーバー表示時の即時 `set_visible(false)` 重なり保護、ウィンドウクローズ/`Quit` 時の確実な drop を完備。
  - Devices パネル（`src/ui/devices_panel.rs`, `src/app/on_misc.rs`）: `devices/midi-use` RPC 連携による Gear 稼働カード（`Held` / `Present` / `Offline`、所有者・revision、`.glb`/`.json` マニフェスト検証、Lease ON/OFF `CreoSwitch` と他クライアント所有時の明示的 Takeover 確認）、`midi-pins.json` 連携の MIDI Lane Pins（#1〜#8 割当・ジャンプ・解除）、Luau スクリプト状態・接続ポート・直近 HW 制御フィードバック表示を本実装。
- 2026-12-10: Wave 4（`gpui-terminal-console`）完了 — 組み込みネイティブ GPUI PTY Console 統合：
  - `crates/vp-app/src/terminal/`（`mod.rs`, `emulator.rs`, `input.rs`, `view.rs`）: `alacritty_terminal 0.26`（Apache-2.0）+ `base64 0.22` によるクリーンルーム実装。Base64 Unison PTY 出力の VTE 反映、live 時の DSR/DA/OSC 10・11/CSI 14t 即時応答・OSC 52 クリップボード・OSC 9/99 通知（replay 時は副作用抑止）、`CreoTheme` ダーク/ライト両対応パレット、10,000 行スクロールバック、セル範囲選択（`WRAPLINE` 結合・末尾空白トリム）・`Cmd/Ctrl+Click` URL 検出、`TermMode` 準拠キー＆反復サニタイズ付ブラケットペーストエンコード、`EntityInputHandler` 日本語 IME インライン変換オーバーレイ、背景 Quad バッチング＆CJK セルスナップ描画を実装。
  - `src/ui/workspace.rs` / `src/ui/mod.rs` / `src/ui/editor_host.rs` / `src/app/on_terminal.rs` / `src/app/on_conversation.rs` / `src/app/on_lanes.rs`: TUI プレースホルダをネイティブコンソール＋コンパクトツールバー（タイトル・スクロール中ジャンプ・Copy/Paste/Clear・Chat 切替）へ置換。Chat 専用 lane への初回 `shell`/TUI 追加時の `terminal_sessions` 自動起動＆新規 slot 自動フォーカス、lane/session 削除時のエミュレータ・Entity 破棄、非 macOS の `!TerminalPane` コンテキストによる `Ctrl+D` EOF 衝突回避、`CreoEditorHost` の `terminal.font_size` ライブ調整ノブを統合。
- 2026-12-14: Chat の長文横溢れを修正（`chat-text-overflow`）— Notice バナー・送信失敗/Codex/Composer のエラーを `CreoPill` から折り返しバナーへ、Question / Permission / Plan / Codex 対話カードの横並び行と選択肢を幅拘束・折り返し対応にし、Markdown ブロックに `min_w_0` を徹底。layout 契約は `StyleRefinement` を直接調べる単体テストで固定。
- 2026-12-14: Chat をフラット・ストリーム化（`chat-flat-stream`）— 外側 18px（`SPACING_M`）の左右ガターとタイムライン・各 Dock の角丸 `CreoSurface` カードを撤去し、役割を「図と地」で表す。地（Assistant 本文・ActivityGroup / Thinking / Tool の 1 行ヘッダ・回答済みの帯）は枠なし、図は左右エッジまで届く面 + 左端 2px のアクセント線（`brand_primary` / `semantic_warning` / `semantic_error`）。User 帯は薄い帯 + 左アクセントのみ、未回答 HITL・Error・送信失敗はさらに上下 1px hairline を持つ。作業の節の展開は入れ子の箱をやめ、左の縦ガイド線 + インデントのみ（左マージン 12px による右溢れを防ぐため幅 auto で残り幅に追従）。Status Header・Notices・Plan・Jump bar・各 Dock・Engine Strip・Composer の左右 padding を `CHAT_CONTENT_PAD_X_PX`（12px。`tokens::SPACING_M` は 18px・`SPACING_S` は 8px で使えないため実値を定数化）に揃え、テキスト開始の縦ラインを 1 本に通した。左アクセント線を持つ User 帯は線幅ぶん左 padding を詰めて 12px に乗せ、図の線は枠色が 1 色しか持てないため絶対配置の `accent_bar` で hairline と色を分離。横溢れ防止契約（`min_w_0` + `overflow_x_hidden`、y は `None`）と 1 行ヘッダ契約はそのまま。layout 契約は `chat/view.rs` の `StyleRefinement` 単体テストで固定。
- 2026-12-16: Bottom Edge 右下を Window 個別エリアに整理しテーマを 2 段永続化（`bottom-edge-theme`）— `status_strip.rs` 右下から `Usage` 手動リロードと `Inspector` クラスターを撤去し（R-Rail の Inspector とメニューバートレイ Refresh に一本化、MIDI `toggle_editor` の判定は `midi_navigation.rs` に移設）、テーマ切替の `"Theme"` ラベルを Phosphor `palette` アイコンに変更。テーマは `SessionState.theme`（`session.<N>.json` = Window 個別上書き）→ `Settings.theme`（`vp-app.kdl` = 新規/未設定 Window の既定）→ `mint-dark` の順で解決し、右下パレットは当該 Window の `session.<N>.json` を、設定画面（`表示` → `Theme`）は `vp-app.kdl` 既定を更新しつつ当該 Window の上書きを解除する。
- 2026-12-17: `creo-ui` を `8e61d784`（PR #252）へ上げ、`CreoRack` を VP に統合（`vp-creo-rack-integration`）:
  - R-Peek Inspector（`src/ui/rrail_inspector.rs`）: `InspectorPane` は `show_embedded_header: false` で作り、最上部は `InspectRack`（ROTO ⇄ LPD8）が ROOT として固定され、その下にカテゴリタブとパラメータ一覧が続く（creo-ui PR #254）。Rack ヘッダは `[● Live / ○ Idle]` と `[⚙]`（LNX 接続・VP Hub・Deck 構成の書き出し）を持ち、独立した Inspector テーマ切替は無く Window のテーマに従う。LPD8 単体環境では `AKAI LPD8` のフェイスが自動で選ばれる。対象アプリは `rrail.rs` の R-Peek `Inspect` 見出しの右隣に `[● app ▾]` チップとして出す（`inspect_target_chip` が表示内容を決める。未接続は「待機中」、Live は brand 色のドット）。picker を開けるのは `can_open_target_picker`（接続 surface が 2 つ以上、または外部 Local URL 候補あり）のときだけで、その時だけ `ChevronDown` を添えてクリックで `toggle_surface_picker` を呼ぶ。単一ターゲット、および Inspect を畳んでいる間は静的チップ。ただし pane が接続 surface 数を公開しないため、VP は「active surface があれば 1」で数え、surface が複数あるだけで外部候補が無い場合は chevron が出ない。VP は faceplate の役割名 `INSPECT` と縦 Peek 用の `2×4` 配置（`vp_inspect_rack_layout`）を明示して渡す（上流の既定値も同じ）。機材ごとの lease（Select で選ぶと lease を取りに行く・「接続/解除」）は pane が `GearBridge` へ直接送り、VP の hardware toggle handler に届くのは `[⚙]` 内の `[● LNX]` バッジ（OFF）と、bridge が無い時の ON スイッチ（Live ON を含む）だけ。lazy hub・bridge の起動と終了時の同期解放・`DiskProbeState` は変えていない。
  - Devices パネル（`src/ui/lane_rack.rs`）: `CreoRack::vertical` に `LaneRack` を 1 unit 載せる。Devices 表示中は `devices:select` が `active_lane_address` を消すので、Rack の基準の Lane は「Devices に入る直前の Lane」（`last_active_lane`）。投影は「ピン → strip」（題名 = Lane 短縮名、accent = ピン色、`S` と selected = 基準の Lane、`M` = その Lane を今は開けない（repo 停止・Lane 削除）、`R` = 入力待ち）。knob / fader は投影しない（実機 nK2 の builtin Luau では pane share と Editor のノブに使われ、ピンとは別の意味のため）。
  - 操作のうち `S` = そのピンへ移る（`select_pin_by_number`）、`LANE ◀ ▶` = 基準の Lane から CURRENTs 順に前後（`resolve_step_lane_from`、端で止まる。基準の Lane が CURRENTs に無ければ先頭か末尾へ）、`CYC` = Inspector の開閉（`toggle_editor_mode`）は実機 nK2 の builtin Luau に揃える。builtin に無い VP 独自の操作として `R` = そのピンへ移る（入力待ちの点灯を見て移る。割り当てると上書き事故になるため移動だけ）、`SESSION ◀ ▶` = 基準の Lane 内の Session 移動（タブの通常クリックと同じ `click_session_tab(.., Solo)`。実機の MARKER ◀ ▶ は Editor のタブ移動）、`SET` = 基準の Lane を空きピンへ（既にピンにいれば動かさない）。ピンへ移る・Lane 移動は `select_lane` を通るので Lanes 表示へ移る（Devices のピン行のジャンプと同じ）。`M`・`◀◀` `▶▶` `■` `▶` `●` は受けない。なお Devices 表示中、実機 nK2 への投影（`build_fleet_feedback`）は active Lane を持たず、実機の `TRACK ◀ ▶` も起点なしの `resolve_step_lane` を使うので、直前の Lane を基準にするのは画面の Rack だけ。
  - Link は nanoKONTROL2 だけを見る: Devices の lease session が持つ = `Linked`、接続済みでそれ以外 = `Standby`、未接続 = `Virtual`。LNX snapshot が無い時は sidebar の device 一覧で判定する。1U 折りたたみは `Virtual` の時だけ自動で畳む。手で開閉した指定は Devices を表示している間、かつその時の Link 種別の間だけ効く。event の処理（`reconcile_lane_rack_fold`）で種別の変化を見つけた時点と、Devices を開き直した時（`select_section`。表示していない間は LNX snapshot が更新されず抜き差しを拾えないため）に捨てて自動に戻す。transport は `CYC` だけを Editor Mode が On の間に点ける（実機の CYCLE LED と同じ条件。押した時の開閉は `toggle_editor_mode` の判定）。
  - 語彙: VP が渡す値・VP が足した表示は `Inspect`（ROTO / LPD8）と `Lane` / `Session`（nK2）だけ。上流の `TuneRack` / `TrackRack` / `ChannelRackLabels::audio_track()` は使わない。
- 2026-12-18: R-Peek を「出しっぱなし＋フォーカス優先拡大」に変え、最上部に地側の共通ヘッダを常設（`rpeek-focus-layout-header`）:
  - 状態はこれまでどおり `Stack`（レール順の `Hidden` / `Line` / `Full`）と `active_tab`（フォーカス = 専用幅の持ち主）だけで、`RrailUiState.solo`（保存しない）を足した。フォーカスの正本は 1 つで、`finish_stack_change` が毎回 `active_tab` を描画上のフォーカス（`fill_target`）へ揃える（ずれると巡回・R-Rail の押下・幅ピンが見えていないツールを基準にしてしまう）。遷移と高さの決め方は純粋計算 `src/ui/rrail/focus.rs` に置き、`render_drawer` と `VpShell` の action はそれを呼ぶだけ。
  - 高さ（`plan_panes` → `RrailPaneSizing`）: 展開が 1 つ、または Solo のときはその 1 つが `Fill { min_h: 0 }`（R-Peek の縦を全部使う）。2 つ以上なら、フォーカス中（畳まれていればレール順で最初の展開中 = `fill_target`）が `Fill { min_h: 360 }`、他は `NaturalCapped { max_h: 220 }`。後者の枠は `flex_none` + `max_h` + `overflow_y_scroll` で、高さが不定な親の中では本文ルートの `flex_1` が内容の高さに倒れるので、短い一覧（0 件の Agents 等）は空白を持たず、長い一覧は 220px で止まって枠の中でスクロールする。Solo は描画を 1 つにするだけで、他のツールの `Stack` は変えない（ON にした時、フォーカスが畳まれていれば展開する）。
  - R-Rail のアイコン（`select_rrail_tab` → `rail_click`）: 外すのは「R-Peek が開いていて、フォーカス中で、展開中」をもう一度押したときだけ。それ以外（閉じている・スタックに無い・非フォーカス・畳み中）はスタックに入れて展開しフォーカスを移す（`reveal_tool`）。外すとフォーカスは展開中のツールをレール順で次（無ければ前）へ、展開中が無ければ畳み中を同じ順で選び、空になれば閉じる（`focus_after_remove`。見た目のフォーカス `fill_target` とずらさない）。MIDI の Inspector 停止は旧 toggle 頼みだったので `remove_rrail_tool` を直接呼ぶ。
  - 各ツールの見出し: 左端のシェブロンが折りたたみ（フォーカス中を畳んだら残りの展開中へ譲る = `focus_after_fold`）、タイトル帯がフォーカス移動（畳み中なら展開も）、右端の `Close` アイコンが外す。非フォーカスの本文を押してもその Pane へフォーカスが移る（mouse up の `focus_rrail_pane`。中の `on_click` が先に走ってから配置が変わる。フォーカスと専用幅だけを移し、`stack_scroll` の追従や Chains / Inspector の「表示された」再読込は走らせない）。展開中が 1 つも無くなる（全部畳む・最後の展開中を外す・スタックが空になって R-Peek が閉じる）と、`finish_stack_change` が開閉どちらの経路でも Solo を外す（`keep_solo`）。`⌘]` で閉じただけなら展開中が残るので Solo も保つ。
  - 共通ヘッダ（28px、`surface_bg_subtle` + `border_b_1`、単色 Phosphor のみ）: 左に出しっぱなしのツールのアイコン（フォーカス中だけ `text_primary` + 薄いハイライト、押すと `reveal_tool`）、右に巡回（`ChevronUp` / `ChevronDown`）・Solo（`Crosshair` ⇄ `List`）・幅ピン（各見出しから集約）。巡回は `cycle_focus` でスタック全体をレール順にループし、畳んでいれば展開、`stack_scroll` は見出しへ追従する。ショートカットは macOS `⌥⌘[` / `⌥⌘]`（Terminal 内でも効く）、Windows / Linux `Ctrl+Alt+PageUp` / `Ctrl+Alt+PageDown`（Terminal には渡す。`Ctrl+Alt` は AltGr を兼ねる配列があるので、`[` / `]` のような文字を生むキーは避けた）。既存の `⌘]` / `Ctrl+]`（R-Peek 開閉）と衝突しないことは `rrail_focus_keybindings_resolve_uniquely_and_keep_toggle_rrail` が keymap で確かめる。
- 2026-12-18: Chat のローカルファイル参照を開けるようにし、メディア棚・ライトボックス・Board 連携を足す（`chat-media-preview-and-board`）:
  - 原因: `VpShell::open_markdown_link` は `file://` を「アクティブ lane の workdir 配下の通常ファイル」だけ受け、Code ビューアへ送っていた。workdir の外（`<state>/scratch/shots/` のスクショ等）は debug ログだけ出して捨て、workdir 内の画像は Code ビューアに渡って画像として見えなかった。
  - クリック時の振り分け（`src/ui/mod.rs`）: 画像（png / jpg / jpeg / webp / svg）は実在すれば VP 内のライトボックスで拡大。workdir 配下は従来どおり（`.drawio` は Board、それ以外は Code）。workdir の外は、実在する draw.io（行フラグメント無し）を Board へ、`#L..` 付き draw.io および HTML を OS の既定アプリへ渡す。それ以外の種類は開かない（`.command` / `.app` 等を Chat の 1 クリックで実行させない）。パーセントデコード・`#L..` 除去・UNC / NUL / 遠隔 host の拒否は既存の `buffer::classify_markdown_link` を唯一の正本にし、二重に持たない。
  - 計算（`src/chat/media.rs`）: `extract_local_file_refs` が `[..](file://..)`・`![..](file://.. | /abs/path)`・本文中の素の `file:///..` を出現順・path 重複は先勝ちで集める（通常リンクはクリック側と同じ `file://` のみ、画像構文は素の絶対 path も受理、リンクラベル内の裸 URL やコードブロック / インラインコード内は除外）。素の URL は描画側と同じく `TextMergeStream` で Text を結合してから `find_bare_file_urls`（`ui/buffer/markdown.rs`、自動リンクと同じ境界規則）で拾う（結合しないと `_` / `[` を含む path が途中で切れる）。`media_shelf_entries` が実在する Image / Drawio / Html だけを最大 12 件に絞る（実在確認は呼び出し側から差し込む）。
  - 描画とキャッシュ（`src/chat/media_view.rs` / `src/chat/thumb_cache.rs`）: User / Assistant 本文の直下に棚。画像は幅 200px・高さ約 172px のカードで、GPUI の永久 path キャッシュ（`img(PathBuf)`）を避け、`thumb_cache::build_scaled_png`（8192px・256 MiB の爆弾ガード付き）により UI スレッド外で長辺 320px へ縮小した `Arc<gpui::Image>` を上限 64 件の `MediaThumbCache` に保持する。1 セッション内で 64 枚を超える画像がある場合は新しい順に最大 64 パスだけをサムネイルロード対象とし（古いカードはプレースホルダ表示のままクリックで原寸ライトボックス表示）、追い出しと再読込のスラッシングを構造的に防ぐ。`(path, mtime, len)` の `ImageFileKey` を 2 秒間隔で非同期に再照合し、同パスへ撮り直した画像も自動で更新する。追い出し・差し替え・ウィンドウ終了時は古い `Arc<gpui::Image>` に `gpui::Image::remove_asset(cx)` を呼び、GPUI 側のデコード済みアセットキャッシュ（`App::loading_assets`）からも確実に解放する。ヘッダ帯に Board（Center 右上と同じ `board_icon_svg`）と外部で開く（`ExternalLink`）を常時表示し、hover では背景色だけ変える（レイアウトを動かさない）。draw.io / HTML はファイル名 + 同じ 2 アイコンのチップ。棚は本文の hash が変わった時だけ取り直す（`media_shelf_cache`）。
  - 添付画像タイルの 2 段階ズーム: User 帯の添付サムネイル（64px）を押すたびに `Tile` → `Medium`（幅 480 / 高さ 360 まで）→ `Full`（Chat 横幅いっぱい）→ `Tile` と巡回拡大する。送信時の元画像は `OriginalImageStore` に最大 8 件・合計 32 MiB 上限で保持し（上限超過で追い出した元画像も `remove_asset(cx)` で解放）、保持外・再起動後は縮小版を拡大する。
  - ライトボックス: Shell の最前面の scrim（lane switcher と同じ型）。画像本体 + ファイル名 + `Board へ送る` / `外部で開く` / `閉じる`。開いている間だけ blocking pool で元ファイルを原寸読み込みして `Arc<gpui::Image>` として描画し、閉じたり別の画像へ差し替えた時は `remove_asset(cx)` を呼んで GPUI デコードキャッシュごと即座に解放する。Esc（開く時に専用 focus を当てる）・背景クリックで閉じ、閉じたら Shell へ focus を戻す。開いている間は Board の native 子 WebView を隠す（`overlay_open` に含める）。
  - Board へ送る・Board での画像描画（`crates/vantage-point` + `src/ui/board_pane.rs`）: draw.io は既存の `pin_drawio_file_to_board`（`content_type = drawio` + `source_path`）。HTML と画像は canonicalize 後に拡張子種別を再確認して symlink 越しの任意ファイル読み出しを拒否し、HTML は中身（4 MiB まで）を `html` で送る。画像は protocol に `Content::Image { source_path, thumb }` を追加し、元ファイルの絶対 path（UNC / 制御文字拒否）と長辺 1280px 縮小版 data URI（目標 384 KiB・protocol 厳格上限 1 MiB、SVG は生 768 KiB 上限で事前拒否、PNG 超過時は JPEG へ段階縮小）を送る。daemon は 1 lane の wire 送出時に `image` thumb 合計を 4 MiB 以内へ収め（超過分の古い item は `sourcePath` を保って thumb を落とす）、複数画像ピンでも Unison 8 MiB 上限を絶対に超えない。MCP `read_board` は `image` item の base64 `thumb` を返さず `sourcePath` だけを返す。Board ペインは `image` item を子 WebView ではなく純 GPUI で直接描き、表示中の 1 枚だけ元ファイルがあれば原寸をロード（`(path, mtime, len)` と item 署名で上書き・`board_update` に追従し、item 切替・閉鎖・別 Lrail セクション移動・active lane 不在・終了時は `remove_asset(cx)` で即解放）、無ければ `thumb` へフォールバックする。ピン失敗や daemon エラー（旧 daemon の `Invalid RepoMessage` を含む）は Board 上部のインライン通知バナーで表示する。
- 2026-12-19: R-Peek Plugin Host（`vp-rpeek` v1）を追加（§5、`mem_1Ci22EfJdByiBi5Ybr1Zga`）。lnx-server のマニフェストを自動発見して R-Rail の `Plugins` 枠（1 件なら `Lnx` 見出し）に出し、⇧⌘D で開く。`PaneNode` 10 種を creo-ui-gpui で描き、`HostSlot` `vp.midi_navigation` に Devices の Lane Rack / Pins / Luau Scripts を共有ヘルパで埋め込む。
