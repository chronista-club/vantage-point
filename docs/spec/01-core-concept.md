# VP-SPEC-001: Vantage Point コアコンセプト

> **Status**: Active
> **Created**: 2025-12-16
> **Updated**: 2026-12-08

## 目的

Vantage Point（VP）は repo を起点に AI と協働する開発環境。
複数 engine の対話、worktree lane、情報を貼る board、外部コントローラーを一つの作業環境にまとめる。
セッションの再開と agent 間の thread 通信により、作業を別の人・session へ引き継げるようにする。

## スコープ

| 領域 | 要件と実装の入口 |
|---|---|
| repo / lane | daemon が repo runtime を保持し、worktree 単位で作業を隔離する。`vp repos start` / `vp lane new` |
| session / engine | lane に複数 session を持ち、engine ごとの履歴・再開経路を使う |
| console / chat | PTY の TUI と native WebView の GUI chat。対応面は engine の能力表で決める |
| board | Markdown / HTML 等を MCP `show` から貼り、`read_board` / `update` / `clear` で扱う |
| wire | thread に message を蓄積し、未読 cursor と処理済み ack を別に管理する |
| 外部操作 | CLI / MCP / Unison から操作を受け、MIDI Gear は lnx-server 経由で接続する |
| platform | macOS を主軸に Windows 対応。Linux の実行は未検証 |

VP は専用エディタや独立したクラウド AI サービスを提供するものではない。
編集・実行は engine の道具やユーザーの shell と連携する。

## 要件

### repo と session

- `vp repos` で登録・起動・停止、`vp ps` で稼働状態を確認できる。
- repo runtime は daemon と同一プロセスに同居し、repo ごとの port は割り当てない。
- lane は worktree の作業台、session は会話や console の単位とする。
- session の engine は identity、mode（TUI / GUI）は表示面として扱う。
  `claude` / `codex` / `grok` / `opencode` / `agy` / `muse` は両面に対応する。
  内部 engine `vpcode` は GUI 専用、`shell` は TUI のみ。

### 対話と可視化

- PTY console と GUI chat を native app `vp-app` 内で表示する。
- board は会話とは別の情報面として表示・更新する。
- engine ごとの承認・質問・応答を共通 chat UI に接続し、未対応機能を対応済みとして見せない。
- `vp lane capture` は console のテキスト、MCP `capture_window` は GUI の screenshot を取得する。

### agent 間連携

- `wire_send` の `reply_to` で thread を保ち、`wire_recv` で未読を取得する。
- 取得と処理完了を分け、実際に処理した command は `wire_ack` する。
- `vp flow handoff` / `progress` / `classify` で task 委譲・進行・出荷時の段を扱う。

### MIDI Gear

- 使用権・物理ポート所有は lnx-server に委ね、VP は lease 専用仮想ポートだけを使う。
- 機材ごとの使用切替、入力処理、LED 投影を提供する。Luau script の拡張は `vp-midi-script` が担う。
- デバイス未接続や script エラーを、正常な使用状態と区別して表示する。

## アーキテクチャ

```text
vp-app / vp CLI / MCP
          │ Unison 制御・購読（HTTP は health・更新確認など）
       daemon
          ├ repo runtime（Arc<RepoState>）
          │   ├ lane / session → PTY / chat engine
          │   └ board / conversation / DB
          ├ wire store / delivery
          └ devices → lnx-server → Gear
```

実装入口:

- [repo runtime](../../crates/vantage-point/src/repo/server.rs)
- [engine 能力表](../../crates/vantage-point/src/conversation/engine.rs)
- [MCP](../../crates/vantage-point/src/mcp.rs)
- [devices](../../crates/vantage-point/src/devices.rs)

## 設計原則と参照

1. repo をコンテキストの起点とし、lane で作業を隔離する。
2. CLI / MCP / GUI が同じ状態と操作の入口を使う。
3. engine の違いを共通 UI で扱いつつ、能力と権限の違いを隠さない。
4. 実装・テストの証拠と、実機での使用感を別に確かめる。

詳細は [design 44](../design/44-world-one-process.md)、[design 46](../design/46-lane-pane-model.md)、
[Capability / MIDI](02-capability.md)、[messaging](../guide/messaging.md) を参照。
