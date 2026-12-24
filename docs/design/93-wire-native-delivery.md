# 93. Hook 非依存の Wire ネイティブ配送

> **Status**: Active（2026-12-06 実機検証・`v0.96.0` 出荷）
> **Related**: `mem_1ChjLFxYXR2UFsnKqjwkQf`（Spec）、`mem_1ChjLJ38QACdi9F1hMJFcz`（Todo）、[messaging guide](../guide/messaging.md)、[design/34-wire-act2-delivery](./34-wire-act2-delivery.md)
> **対象**: `crates/vantage-point/src/daemon/wire_ops.rs`, `crates/vantage-point/src/flow.rs`, `crates/vantage-point/src/commands/wire.rs`, `crates/vantage-point/src/repo/conversation_ops.rs`, `crates/vantage-point/src/repo/conversation_pump.rs`, `crates/vantage-point/src/repo/conversation_replay.rs`, `crates/vantage-point/src/conversation/transcript.rs`

## 背景と目的

2026-12-06 の実運用で、以下の 3 点が重なり Sub lane からの完了報告 wire が Lead（`agy`）に自動でも入力時でも届かない事象が起きた:

1. 送信側が `{"category": "task", "kind": "command"}` のように `category` と `kind` を取り違えたケースがあった。
2. Sub lane が完了報告を `{"category": "event", "kind": "completion"}` で送ったため、`DeliveryActor` が非 `command` とみなして Push 起床（`conversation_nudge`）せず、`flow.rs` の `derive_flow_state` も `"complete"` 完全一致しか見ないため `Completed` に遷移しなかった。
3. ユーザー発話時に未読 wire を拾う `UserPromptSubmit` → `vp wire hook-check` はレガシー TUI Claude の `--settings` 専用であり、Chat モード（全 7 エンジン: `Claude` / `Codex` / `Grok` / `OpenCode` / `Agy` / `Muse` / `Vpcode`）には存在しなかった。

外部 CLI の hook 機構はエンジンごとに仕様が異なり、そもそも hook を持たない / 仕様が変わるエンジンに依存するのは脆い。そこで外部 CLI hook に頼らず、VP 本体側の **2 層ネイティブ配送** で全エンジン共通に完結させる:

1. **第 1 層（Push 漏れゼロ）**: 送信境界 `normalize_wire_body` での `kind` / `category` 正規化とアクション要求 `kind` の `command` 自動昇格、および CLI `vp wire send` の既定 `command` 統一。
2. **第 2 層（Pull セーフティネット・UI 非汚染）**: Chat 送信時（`conversation_submit` / 休眠 Codex 起床時の `conversation_codex_input`）のインプロセス未読合流と、UI / Replay 境界（`conversation_pump` / `conversation_replay` / `transcript`）での `<system-reminder>` 透過除去。

`vendor/agent-chat` サブモジュールは一切変更せず、VP 本体クレートの境界だけで完結させる。

---

## 第 1 層: 送信境界での `kind` / `category` 正規化（Push）

単一境界は `daemon/wire_ops.rs` の `coerce_wire_body` → `normalize_wire_body`（純粋関数）。`wire_send_store_inner` が 1 回だけ正規化し、SQL へ保存される `body.category`、`woken` 判定、`dispatch_wire_with_lanes` での `delivery_notify.notify_one()` 起床判定が 100% 一致する構造とする（federation relay inbound も同じ `dispatch_wire("send")` を通る）。

### 語彙定義

- **既知の配送ポリシー `category`（5 値）**: `command` / `event` / `state` / `data` / `log`（前後空白除去 + ASCII 小文字比較）
- **アクション・応答要求 `kind`（8 値）**: `task` / `complete` / `question` / `needs_user` / `request` / `approve` / `modify` / `clarify`
- **完了 `kind` の表記ゆれ同義語**: `completion` / `done` / `ready`（前後空白・大小文字吸収）→ canonical な `complete`
- **既知の非アクション `kind`**: `ack` / `decision` / `progress` / `status` / `info` / `fyi`（`log` は配送ポリシー語彙と重複するためスワップ対象には含めない）

### `normalize_wire_body` 変換表

| 入力例 | 正規化後 | 配送 (`delivery_notify` / `unacked_commands`) |
|---|---|---|
| `{"category": "task", "kind": "command"}` | `{"category": "command", "kind": "task"}` | **Push 対象**（取り違え救済） |
| `{"category": "completion", "kind": "event"}` | `{"category": "command", "kind": "complete"}` | **Push 対象**（取り違え救済 + 同義語 + 自動昇格） |
| `{"category": "ack", "kind": "event"}` | `{"category": "event", "kind": "ack"}` | **静かな通知のまま**（取り違え救済しても非アクション） |
| `{"category": "task"}`（`kind` 省略/空） | `{"category": "command", "kind": "task"}` | **Push 対象**（非ポリシー `category` を `kind` へ移動後に昇格） |
| `{"category": "fyi"}`（`kind` 省略） | `{"kind": "fyi"}` | 非 `command`（`mcp.rs` 経由なら省略時既定 `command` が補われる） |
| `{"category": "event", "kind": "Completion"}` / `" done "` / `"READY"` | `{"category": "command", "kind": "complete"}` | **Push 対象**（同義語正規化 + 自動昇格） |
| `{"kind": "question"}` / `{"category": "log", "kind": "needs_user"}` | `{"category": "command", "kind": "..."}` | **Push 対象**（アクション要求 `kind` は必ず `command`） |
| `{"category": "event", "kind": "ack", "message": "build start"}` | `{"category": "event", "kind": "ack", "message": "build start"}` | **静かな通知のまま**（昇格しない） |
| `{"category": "event", "text": "swap in 30s"}` | `{"category": "event", "text": "swap in 30s"}` | **静かな通知のまま**（昇格しない） |
| `{"category": " EVENT ", "kind": "log"}` | `{"category": "event", "kind": "log"}` | **静かな通知のまま**（大小文字・空白のみ正規化） |

### 防御的 FSM 同義語対応 & CLI 既定統一

- `flow.rs` の `derive_flow_state` でも（過去の DB レコードや未正規化経路に対する防御として）、`m.body_kind` を trim + ASCII 小文字化し `"complete" | "completion" | "done" | "ready"` を `FlowState::Completed` として扱う。
- CLI `vp wire send`（`commands/wire.rs`）は `--category` 省略時に MCP `wire_send` と同じ `"command"` を既定にする（`--category event` 等の明示指定はそのまま尊重）。

---

## 第 2 層: Chat 送信時インプロセス未読合流 & UI 非汚染（Pull）

### 注入経路と Root Session ガード

`repo/conversation_ops.rs` の `handle_conversation_submit`（および休眠中の Codex を `ensure_and_submit_chat` で起こす `handle_conversation_codex_input` の `add` / `steer` 新規ターン経路）で、engine へ渡す直前に `maybe_inject_wire_unread` を通す:

1. **Root session ガード**: `session_registry::load` から対象 session key（`session = None` は `reg.focused`）を引き、`target_key == reg.root` かつ `mode == SessionMode::Gui` のときだけ照会する。非 root の補助タブでの会話には root の wire 通知を混ぜない。
2. **canonical wire address 導出**: `commands/wire.rs` の `wire_address_from_env` と同一規則（lead → `agent@<repo>`、sub → `agent@<repo>/<sub>`）。
3. **並列・有界・fail-open 照会**: `/api/wire/unread-count` と `/api/delegation/poll` を `tokio::join!` で並列呼び出しし、各々に `500ms` の `tokio::time::timeout` をかける。daemon 未接続・エラー・片方タイムアウトでも Chat 送信を失敗・遅延させない（片方が成功すればその結果を活かす）。
4. **注入フォーマット**: `unread_total > 0` または `deleg_summary.is_some()` のときだけ、以下を元の `prompt` の前に前置する:
   ```text
   <system-reminder>
   [VP wire] 未読の wire メッセージが {total} 件あります。mcp__vantage-point__wire_recv で受信し、command メッセージは処理後に mcp__vantage-point__wire_ack してください。
   </system-reminder>

   {original_prompt}
   ```
   未配達 delegation がある場合は同じ `<system-reminder>...</system-reminder>` 内に改行区切りで含める。
5. **transcript-less 記録の分離**: `record_user_message_if_transcriptless`（Vpcode 用 `replay_log::append`）には必ず注入前の **元の `prompt`** を渡す。

### 自動注入は `isSynthetic: true`（Claude）

VP が Claude chat に代理で流し込む発話には、`stream-json` の user frame の**トップレベル**に `"isSynthetic": true` を付ける。engine へ渡す口（`ensure_and_submit_chat` 以下）は `SubmitOrigin` を必須の引数に取り、呼び手がどちらかを選ぶ。

| 経路 | `SubmitOrigin` |
|---|---|
| `conversation_submit`（Composer）、`conversation_codex_input` | `Human`（frame に `isSynthetic` を書かない） |
| `conversation_nudge`（`DeliveryActor` の wire 配送） | `Synthetic` |
| `lane_nudge` の GUI session 宛（`vp lane nudge` / MCP / `vp flow handoff` の着手合図） | `Synthetic` |

Composer の発話に前置する `<system-reminder>`（未読合流）は人の発話の一部なので `Human` のまま。Claude 以外の engine にはこの区別を運ぶ欄が無く、挙動は変わらない。

Claude Code 2.1.355 での実測（API は手元の偽 server）:

- `message` の中に置いた `isSynthetic` は無視される。
- model に届く本文の先頭に `[MESSAGE FROM NON-USER SOURCE - NOT USER INPUT]` の行が付く。model は「ユーザーの入力ではない」と告げられて読むことになるので、**ユーザーの承認を nudge で代行しない**（実 model の振る舞いの差は未計測）。
- `UserPromptSubmit` hook は通常の発話と同じく発火し、`/cost` のような slash command も実行される。
- transcript には `isMeta: true`・`origin.kind: "unclassified"` で、上の目印行ごと書かれる。`transcript.rs` は `isMeta` を捨てるため、目印行で始まるものだけを目印を外して `UserMessage` に戻す（nudge は replay に残る、という下記の不変条件を保つ）。目印の文言が CLI 側で変わった場合は、nudge が replay に出なくなる。

### UI / Replay での `<system-reminder>` 透過除去（UI 非汚染の不変条件）

`conversation/transcript.rs` の `strip_injected_blocks` / `clean_user_message_text` を `pub(crate)` 化し、`conversation_pump.rs` の `sanitize_conversation_event` を通して全 7 エンジンの UI 配信・Replay 境界を統一する:

- `UserMessage { text }`: `clean_user_message_text(&text)` で `<system-reminder>...</system-reminder>` 等を剥がして trim。空ならイベント自体をスキップ（`None`）、非空なら元のユーザー発話テキストに正規化。
- `CodexHistory { events, .. }`: 内包する全イベントへ再帰適用（`user_message_ids` は変更しない）。
- 適用箇所:
  - `conversation_pump.rs` の live `received` ルート（`observe_engine` / `ReplayTap` / `topic_router.route` のすべてより前）→ Codex live emit / CodexHistory / ACP live を網羅
  - `conversation_pump.rs` の `replay_batch`（`deliver_replay`）→ ACP 4 エンジン（`Grok` / `OpenCode` / `Agy` / `Muse`）の `attach()` 控え replay を網羅
  - `conversation_replay.rs` の `route_conversation` および Vpcode `replay_log::load` → Vpcode の防御的除去を網羅
  - `conversation/transcript.rs` の `user_text_event` → Claude の transcript replay を網羅

既存の `conversation_nudge`（`📨 wire: command が届いています...`）は `<system-reminder>` タグを持たない素テキストであるため、このフィルタで壊れない。

---

## やってはいけない

- **進捗 `ack` / 予告 `event` を勝手に `command` 化しない**: `app:swap` の 30 秒前予告（`{"category": "event", "text": "..."}`）やビルド開始/終了報告（`{"category": "event", "kind": "ack"}`）を `command` に昇格させると、不要な nudge と未 ack 蓄積で全 lane が騒がしくなる。自動昇格はアクション要求 `kind` 8 種（+ 完了同義語）に厳密に限定する。
- **非 root セッションに root の wire を混ぜない**: `session = None` は `focused` を指す。補助タブで作業中に root 宛の wire 通知を注入すると、別コンテキストの AI に無関係な作業を誤実行させる。
- **`daemon_wire` 障害で Chat 送信を止めない**: 未読合流はあくまで Pull セーフティネット。daemon 停止・タイムアウト・エラーはすべて 500ms 以内で fail-open し、素の `prompt` で通常送信する。
- **`record_user_message_if_transcriptless` に注入済みプロンプトを渡さない**: Vpcode の `replay_log` に `<system-reminder>` を書き込まない（読み込み側でも防御的除去は行うが、書き込み元を汚さないのが第一）。
- **`vendor/agent-chat` に VP 固有の wire ロジックを持ち込まない**: 未読合流も `<system-reminder>` 除去も VP 本体クレートの境界で完結させる。

## Status log

- 2026-12-06: Draft 作成・実装（`wire-native-delivery` lane）。
- 2026-12-06 (`v0.96.0`): PR #1321 マージ・`app:swap` 後、実機 `nk2-editor-knobs` サブレーンからの完了報告 wire が自動正規化・起床配送されることを確認し Active 化。
- 2026-12-24: Claude への自動注入に `isSynthetic: true` を付与（`mem_1Ci62rLYn5kbffxLjZVSGq`）。
