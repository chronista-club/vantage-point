# Vantage Point Documentation

repo・lane・session を起点に AI と協働する開発環境のドキュメント。
仕様は What / Why、設計は How、ガイドは Usage を扱う。

## Spec — 全仕様

| 文書 | 内容 |
|---|---|
| [01-core-concept.md](spec/01-core-concept.md) | VP-SPEC-001: Vantage Point コアコンセプト |
| [02-capability.md](spec/02-capability.md) | VP-SPEC-002: Capability / MIDI 仕様 |
| [03-update.md](spec/03-update.md) | VP-SPEC-003: セルフアップデート |
| [chat-image-input.md](spec/chat-image-input.md) | Chat の画像入力 |
| [wire-address-v3.md](spec/wire-address-v3.md) | Wire address v3.1 — federated identity + simple syntax |

## Design — 現行実装を読む入口

設計書には提案・未実装の後続案や過去の記録も含む。Status / Status log と実コードを併せて読む。
以下は主要な入口であり、文書内の全項目が実装済みという意味ではない。

| 文書 | 対象 |
|---|---|
| [33-console-unification.md](design/33-console-unification.md) | 33. Console 統合 — Act I/II 交通整理 |
| [44-world-one-process.md](design/44-world-one-process.md) | doc 44 — World 一枚化と Project Host（SP の転生・slot 語彙・conductor の再定義） |
| [45-transport-consolidation.md](design/45-transport-consolidation.md) | doc 45 — control plane transport の Unison 統一（HTTP route の棚卸し） |
| [46-lane-pane-model.md](design/46-lane-pane-model.md) | doc 46 — Lane Pane Model（lane 内を tiling にする） |
| [50-pane-chrome-and-session-panes.md](design/50-pane-chrome-and-session-panes.md) | doc 50 — Pane の額縁（縦軸）と session = Pane |
| [52-board-redesign.md](design/52-board-redesign.md) | 52. board 再設計 — 貼る台と描く層のゼロベース |
| [53-lane-reconcile.md](design/53-lane-reconcile.md) | doc 53 — lane の中を reconcile で合わせる（intent と実体の 2 層） |
| [59-settings-page.md](design/59-settings-page.md) | doc 59 — 設定ページ: 「好み」に置き場所を与える |
| [60-vp-app-layout.md](design/60-vp-app-layout.md) | doc 60 — vp-app の module 配置と依存 rule（app / daemon / lane / webview / flows） |
| [61-repo-runtime-layout.md](design/61-repo-runtime-layout.md) | doc 61 — repo runtime の受付と所有領域（`repo/unison_server.rs` の分離） |
| [73-lane-branch-step.md](design/73-lane-branch-step.md) | Design 73: lane のブランチ命名 — prefix が段、`wip/<slug>`（branch-step の適用） |
| [75-single-app-windows.md](design/75-single-app-windows.md) | 75. 単一アプリ・複数ウィンドウ |
| [76-settings-main-area.md](design/76-settings-main-area.md) | 76. 設定をメイン領域で開く |
| [77-manual-update-check.md](design/77-manual-update-check.md) | 77. 設定の「今すぐ確認」 |
| [77-sidebar-hierarchy.md](design/77-sidebar-hierarchy.md) | サイドバーの階層と開閉 |
| [80-lane-url-api.md](design/80-lane-url-api.md) | 80. Lane の永続リンクを CLI・MCP・UI で共有する |
| [83-swap-detached.md](design/83-swap-detached.md) | 83. lane からの detached swap |
| [84-roto-midi-setup.md](design/84-roto-midi-setup.md) | 84. ROTO MIDI モード連携 — pin から「VP」setup を作る |
| [85-build-priority.md](design/85-build-priority.md) | 85. Build の実行優先度 |
| [86-editor-link-hub.md](design/86-editor-link-hub.md) | 86. Editor Link hub — daemon が面を受け、AI と机の機材に写す |
| [86-shared-agent-chat.md](design/86-shared-agent-chat.md) | 86. VP / GFP の共有チャット基盤 |
| [87-shell-3x3.md](design/87-shell-3x3.md) | 87. 額縁を creo-ui の 3x3 に載せる — Shell / Layout / Frame と 2 つの Scene |
| [88-agy-acp-host.md](design/88-agy-acp-host.md) | doc 88 — Antigravity (agy) AcpHost: ACP 常駐統合 |
| [89-engine-usage-meter.md](design/89-engine-usage-meter.md) | 89 — engine usage meter（5 エンジンのサブスク usage を machine scope で集約して表示する） |
| [90-diff-tier-classifier.md](design/90-diff-tier-classifier.md) | 90. 実物の diff による出荷時の段 |
| [91-muse-acp-host.md](design/91-muse-acp-host.md) | 91. Muse Code の ACP / TUI host |
| [92-midi-luau-surface.md](design/92-midi-luau-surface.md) | 92. Daemon MIDI Luau Surface (`vp-midi-script`) & LNX 経由 KORG nanoKONTROL2 SysEx |
| [93-wire-native-delivery.md](design/93-wire-native-delivery.md) | 93. Hook 非依存の Wire ネイティブ配送 |
| [94-world-agent.md](design/94-world-agent.md) | 94. World Agent — daemon 固有の対話拠点 |
| [95-vp-app-gpui.md](design/95-vp-app-gpui.md) | 95. `vp-app` の GPUI + `creo-ui-gpui` ネイティブ化設計 |
| [96-repo-tidy.md](design/96-repo-tidy.md) | 96. 整理整頓の基盤 — scratch の TTL GC・`.vp/` の純化・軽量 worktree・`vp tidy` |
| [97-lanes-four-layers.md](design/97-lanes-four-layers.md) | 97. Lanes サイドバーの層 — 1×8 ピン / ATLASES / PROCs（Selected 展開）/ PAUSED |
| [98-rrail-chains-luau-fsm.md](design/98-rrail-chains-luau-fsm.md) | 98. Chains — 明示 `.luau` の決定論的 FSM と R-Peek / Bottom Edge |
| [99-vp-bokka.md](design/99-vp-bokka.md) | 99. 歩荷くん (`vp-bokka` / `Bokka Base`) — 常駐ローカル推論・役割管理・直置き荷揚げ |
| [101-claude-live-settings.md](design/101-claude-live-settings.md) | 101. Claude Chat の無再起動設定変更・カタログ投影・セッション名同期・Context 内訳・入力補完・MCP・状態と背景 Bash |
| [102-drawio-board.md](design/102-drawio-board.md) | 102. draw.io（`.drawio`）対応 — R-Rail `Code` の XML 表示と Board の図版閲覧 |
| [103-remote-world-auth.md](design/103-remote-world-auth.md) | 103. Remote World — LAN / Tailscale からの認証付き接続（`unison.auth`・`cert_sha256`・ペアリング） |
| [104-vp-apple-couch-cockpit.md](design/104-vp-apple-couch-cockpit.md) | 104. iOS Couch Cockpit（`apps/vp-apple`）— ソファーから会話・決定・Board を回す |
| [105-hub-room-machine-reply.md](design/105-hub-room-machine-reply.md) | 105. Hub Room の `@` 宛てに Machine Agent で返信する（`rooms.SubscribeRoom` → wire → `SendMessage(as_machine)`） |

- [全設計の一覧](design/) — 上表以外の設計もここから辿れる。
- [初期 architecture](design/01-architecture.md) は歴史資料。現行のプロセス境界は設計 44 / 45 を読む。
- [旧 MIDI handoff](design/midi-device-handoff.md) は設計 92 に置換済み。
- 古い文書に残る stand 系の UI 名は当時の呼称。現行の Devices 面は設計 92 を参照。

## Guide — 全ガイド

| 文書 | 内容 |
|---|---|
| [dev-flow-primitives.md](guide/dev-flow-primitives.md) | Guide: dev-flow primitives (`flow_handoff` / `flow_progress`) |
| [editor-theme.md](guide/editor-theme.md) | Editor で見た目を整える |
| [grok-settings.md](guide/grok-settings.md) | Grok の会話設定 |
| [lane-local-urls.md](guide/lane-local-urls.md) | Lane のローカル URL |
| [messaging.md](guide/messaging.md) | Guide: VP メッセージング (wire / dev-flow FSM / federation) |
| [midi-luau-scripts.md](guide/midi-luau-scripts.md) | Guide: MIDI Luau スクリプトでコントローラーをカスタマイズする |
| [release.md](guide/release.md) | リリースフロー |
| [repo-actions.md](guide/repo-actions.md) | Repo から Actions を開いて追加・Chat に取り込む |
| [repo-proxy.md](guide/repo-proxy.md) | repo-proxy から session を作成・削除し、表示を切り替える |
| [setup.md](guide/setup.md) | 開発環境セットアップ |
| [stand-smoke-matrix.md](guide/stand-smoke-matrix.md) | Engine スモーク行列 — エンジン横断の動作チェック |
| [testing.md](guide/testing.md) | テスト戦略 |
| [webview.md](guide/webview.md) | webview（vp-app GUI の JS 層）開発ガイド |
| [wire-address-usage.md](guide/wire-address-usage.md) | Guide: Wire address v3.1 — Usage |

開発規約・アーキテクチャ・検証コマンドの正本は [AGENTS.md](../AGENTS.md)。[CLAUDE.md](../CLAUDE.md) は `@AGENTS.md` で正本を参照する。

## Archive — 履歴・置換済み文書

[archive/](archive/) は当時の前提を保存する場所。現行 API やコマンドの仕様には使わない。
SDG 以前の単発プラン・ADR・戦略メモは git 履歴に保全している。

| 文書 | 当時の題 |
|---|---|
| [02-capability-evolution.md](archive/02-capability-evolution.md) | Capability Evolution 設計書 |
| [03-agent-protocol-unification.md](archive/03-agent-protocol-unification.md) | Agent Protocol Unification Design |
| [03-msgbox-vs-ccwire.md](archive/03-msgbox-vs-ccwire.md) | Msgbox vs ccwire — 役割分離 (2026-04-19) |
| [04-ag-ui-requirements.md](archive/04-ag-ui-requirements.md) | AG-UI プロトコル基盤 要件定義 |
| [04-ccwire-redesign.md](archive/04-ccwire-redesign.md) | ccwire リデザイン仕様 (2026-04-19) |
| [08-viewport-semantic-split.md](archive/08-viewport-semantic-split.md) | Viewport Semantic Split (VP-83 Phase 2) |
| [16-worker-lane-msgbox-recv.md](archive/16-worker-lane-msgbox-recv.md) | 16. worker-lane msgbox: recv 経路 + box 構造（per-stand）+ whoami |
| [18-msg-lifecycle-state.md](archive/18-msg-lifecycle-state.md) | 18. msg lifecycle state — forwarded / consumed flag による cross-process 重複再配信遮断 |
| [19-msgbox-whitesnake-primary.md](archive/19-msgbox-whitesnake-primary.md) | doc 19: msgbox Whitesnake-primary refactor (mpsc 廃止 + audit moat 強化) |
| [20-spike-report.md](archive/20-spike-report.md) | doc 20: VP-170 Phase 1 spike report — SurrealDB LIVE Query feasibility (Q1-Q3 結果) |
| [cursor-engine.md](archive/cursor-engine.md) | cursor engine — cursor-agent を Act I lane エンジンとして追加 |
| [dogfooding-v0.13.0.md](archive/dogfooding-v0.13.0.md) | v0.13.0 Dogfooding チェックリスト |
| [vp-app-hd-bridge.md](archive/vp-app-hd-bridge.md) | vp-app ↔ HD bridge 設計 |
| [vp-native-app.md](archive/vp-native-app.md) | VP ネイティブアプリ化 設計書 |

## repo 情報

- version と license の正本: [Cargo.toml](../Cargo.toml) の workspace package。
- 配布とリリース: [release guide](guide/release.md)。
