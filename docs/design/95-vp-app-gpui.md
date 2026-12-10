# 95. `vp-app` の GPUI + `creo-ui-gpui` ネイティブ化設計

> **Status**: Draft
> **Date**: 2026-12-10
> **Memory**: `mem_1ChsrGz6pp1Nb9ZGa9i8Vr`（親計画: `mem_1Chsq4M9tGVCfQYz1MAbwv` `[[vp-app-gpui-feasibility]]`）
> **Related**: [doc 60](60-vp-app-layout.md)、`creo-ui` repo `docs/design/04-gpui-native-layer.md`
> **対象**: `crates/vp-app/**`

## 1. 背景と 4 本柱

従来の `crates/vp-app` は `tao` + `wry`（macOS WKWebView / Windows WebView2）上に SolidJS + xterm.js を載せて構成していた。WebView バンドル（bun / npm / TypeScript codegen）の二重管理コストと、ネイティブ GPU 描画・高頻度会話ストリーム・OS 視差効果・日本語 IME の一貫性を解決するため、公式 **`gpui 0.3.0`**（Apache-2.0）と **`creo-ui-gpui`** を基盤とした純 Rust GPU ネイティブ GUI へ直接置換する。

設計の 4 本柱:

1. **`crates/vp-app` 直接置換（二重クレート禁止）**: 旧 WebView フロントエンドは git 履歴に残るため並列クレートは作らず、`crates/vp-app` を直接置換する。純粋 Rust コア資産（`daemon/*`, `lane/*`, `flows/*`, `voice/*`, `file_explorer.rs`, `gear.rs`, `app/persist.rs`, `app/sidebar_ipc.rs` 等）はそのまま継承する。
2. **Chat + Sidebar の純 GPUI 実装（Wave 1〜2）**: Lrail・Repo/Lane アコーディオン・Status/Usage Strip・Main Workspace・Chat・World・Actions・Devices・Settings を `creo-ui-gpui` プリミティブと DTCG 8 テーマで純 Rust 描画する。
3. **Board の遅延子 WebView 方式（Wave 3 予定）**: 任意の HTML/CSS/SVG/Canvas を描画する Board ペインのみ、`gpui::Window` の `HasWindowHandle`（`raw-window-handle`）を親にして `wry::WebViewBuilder::build_as_child` で遅延マウントする構成を採る。Wave 1-A では `wry` 依存を一旦外し、純 GPUI 基盤の疎通と Mac/Win CI を先に固める。
4. **Console（PTY）の最終段（Wave 4 予定）**: Wave 1〜3 の間は Workspace ヘッダの「Open in Terminal」ボタンから OS ネイティブ端末を直接開く導線を提供し、最終段で組み込みネイティブ端末（PTY レンダラ）を統合する。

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
- **永続化の所有権**: ウィンドウ矩形・折り畳み状態・active lane 復元カーソルは引き続き `app::persist::Persist` が単独所有し、GPUI の `observe_window_bounds` / `on_window_should_close` / `Quit` から論理 px ベースの `WindowMetrics` を渡して保存する。

## 3. `crates/vp-app/src/ui/*` のモジュール責務分割

Wave 2〜4 の並列開発（複数 Neon sub-lane による同時実装）でファイル競合を避けるため、UI 層を以下の境界で分割する。

| モジュール | 責務 | Wave 1-A 状態 | 後続 Wave 担当 |
|---|---|---|---|
| `src/ui/mod.rs` | `VpShell` ルート View、骨格レイアウト（Lrail + Sidebar Peek + Main Area + Status Strip）、`async_channel` 受信ループ、ショートカット（`Cmd+Q`, `Cmd+[`）、`Persist` 接続 | 実働 | 共通フレーム |
| `src/ui/lrail.rs` | v0.99.0 準拠 2 段 Lrail（上段 Agents: `Lanes` 未読ドット付 / `World`、下段 User Tools: `Actions` / `Devices` / `Settings` + 開閉トグル） | 実働 | Wave 2 でアイコン・バッジ精緻化 |
| `src/ui/lanes_panel.rs` | Repo アコーディオン展開/折畳（`process:toggle`）、`lead` + sub-lane 一覧、`PresenceDot` + `CreoPill`（`flow_state` / 未読）・`now` 行、Active Lane 切替（`lane:select`） | **実データ完全動作** | Wave 2 で DnD・sub 作成フォーム・context 操作追加 |
| `src/ui/status_strip.rs` | Daemon 接続 `PresenceDot`、Hub 接続、`usage.rs` 5 エンジンのクォータ表示・手動 Refresh、Creo テーマ切替 | **実データ完全動作** | Wave 2 で詳細ポップオーバー追加 |
| `src/ui/workspace.rs` | Active Lane ヘッダ（Repo・Branch・Address・Engine・「Open in Terminal」ボタン）、セッション一覧タブ、ライブ会話プレビュー＋`CreoInput` 単一行送信 | 骨格 + 疎通 | Wave 2 で完全 Chat UI、Wave 3 で Board 子 WebView、Wave 4 で PTY 統合 |
| `src/ui/world_panel.rs` | World 拠点・Hub ノード一覧 | 集計 View | Wave 2 独立 lane |
| `src/ui/actions_panel.rs` | Actions（Todo / Atlas）一覧・編集面 | 集計 View | Wave 2 独立 lane |
| `src/ui/devices_panel.rs` | MIDI / LNX Gear 状態・割当面 | 集計 View | Wave 2〜3 独立 lane |
| `src/ui/settings_panel.rs` | 開発者モード・Repo Root・Daemon 設定・Creo 8 テーマ選択 | 集計 + テーマ切替 | Wave 2 独立 lane |

## 4. やってはいけない

- **GPUI タスク（`cx.spawn` / `background_executor`）内で Tokio 非同期関数を直接呼ぶ**: GPUI の executor には Tokio reactor が無いため panic する。Tokio I/O（Unison / reqwest / `tokio::time` 等）は必ず `runtime.rt_handle.spawn(...)` または `spawn_blocking(...)` へ委譲し、結果を `EventLoopProxy`（`async_channel`）経由で返す。
- **`creo_ui::Scale` を掛けてから `gpui::px()` / `logical_px()` へ渡す**: `gpui::Pixels` は論理 px であり GPUI が内部で `scale_factor()` 倍するため、二重拡大になる。必ず `creo_ui_gpui::logical_px(tokens::*)` を直接使う。
- **手書き 16 進カラー定数（`rgb(0x...)`）を UI コードに書く**: すべての色は `cx.creo_theme()` および `creo_ui::tokens::*` + `to_rgba` / `readable_brand_text` から導出する。
- **`CreoInput` 以外で生の `Enter` キーをフックして送信する**: 日本語 IME 変換確定の `Enter` で誤送信する。テキスト入力の確定は必ず `CreoInput::on_submit`（`InputBuffer::can_submit()` ガード付き）を使う。
- **`gpui-pre` fork 依存クレート（`gpui-component` 等）や `zed-industries/zed` モノレポへの git 依存を混ぜる**: 型二重化と GPL-3.0 / AGPL-3.0 混入を防ぐため、crates.io の公式 `gpui 0.3.0` + `gpui_platform 0.3.0`（Apache-2.0）と `creo-ui-gpui` のみを使う。
- **開発環境で `runtime_shaders` 無しの `gpui_platform` を使う**: Xcode `MetalToolchain` が未導入の macOS 環境で `xcrun metal` 不在によりビルドが止まるため、`gpui_platform` には `features = ["font-kit", "runtime_shaders"]` を維持する。

## Status log

- 2026-12-10: Wave 1-A 着手・初版作成（Rust `1.100.1` 統一、旧 WebView フロントエンド撤去、`EventLoopProxy` の `async-channel` 化、実 `vp-daemon` 接続の GPUI `VpShell` 基盤構築）。
- 2026-12-10: Wave 2-A（`gpui-chat-core`）実装完了 — 純 Rust 会話状態機械（`src/chat/model.rs`）、選択コピー可能な GFM Markdown レンダラ（`src/chat/markdown.rs` + `CreoSelectableText` + コードブロック Copy ボタン）、対話カード一式（`ask_question` / Permission / `ExitPlanMode` / Codex 対話・MCP elicitation・Queue）・Engine 設定バー・`CreoTextarea` 複数行 Composer + 画像添付（5MB 上限 / 純 Rust RFC 4648 base64）+ 音声入力（`VoiceStart`/`VoiceStop`/`VoiceResult`）、Workspace ヘッダ強化（セッションタブ開閉・Chat⇄TUI 切替・`+` ポップオーバー・`⌘D` / `Ctrl+D`）、Right EdgeRail（`src/ui/rrail.rs`: 36px スリムバー + `⌘]` / `Ctrl+]` 開閉ドロワー、PRs / Code / Logs 3 タブ）を実装。
