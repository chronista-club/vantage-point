//! Native GPUI Agent Chat subsystem (Wave 2-A):
//! - [`model`]: pure Rust conversation state machine folding `ConversationEvent`s,
//!   interactive requests, subagent/plan/activity projections, image base64 encoding,
//!   and `+` pane choice resolution.
//! - [`markdown`]: pure Rust GFM Markdown block parser + GPUI renderer backed by
//!   `Entity<CreoSelectableText>` and one-click code block copy.
//! - [`view`]: full GPUI Agent Chat UI (status header, plan widget, timeline, interactive cards,
//!   subagent dock, Codex queue, multi-line `CreoTextarea` composer, image attachment, voice).
//! - `attachments`: 添付（画像・PDF・音声・動画）の形式・大きさの判定とチップの補助（純粋ロジック）。
//! - `agy_quota`: agy の枠切れ（別系統のモデルへの切り替え）と未ログインの案内。
//! - [`user_icon`]: ユーザー発言ヘッダーの「自分」アイコンのプリセット（Settings で選ぶ）。
//! - [`slash`]: Composer 先頭 `/` の Slash Commands 補完（純粋ロジック）。
//! - [`at_mention`]: Composer の `@` ファイル補完（純粋ロジック）。
//! - [`claude_control`]: 稼働中の Claude への問い合わせ（`@` / `/` の候補、MCP）と `@` 補完の描画。
//! - [`claude_tasks`]: Claude の状態行・turn の要約・背景 Bash の dock。
//! - [`mcp_panel`]: Engine Control Strip の MCP パネル。
//! - [`engine_strip`]: Composer 直上の Engine Control Strip（Context スピードメーター +
//!   engine 設定チップ + その場で上に開く選択肢）。
//! - [`composer_input`]: Pattern B の 2 段デッキ上段（`CreoTextarea`）の高さ計算と動的 `max_rows` 適用。
//! - [`guided_button`]: Pattern B の 2 段デッキ下段で使うアウトライン着地タクタイルボタン（中空アウトライン + 押せる本体）。
//! - [`interaction_cards`]: Chat 対話カード 4 系統で共有する選択肢テキスト解析・縦選択肢行・アクションバー・詳細枠。
//! - [`media`]: 本文のローカルファイル参照（`file://` / `![](path)`）の抽出・分類と、メディア棚・
//!   ライトボックス・Board ピン・外部で開く、の計算と I/O。
//! - [`agy_artifacts`]: agy の Artifact（計画書・Blueprint）のカードと Board への投影、承認・フィードバック。
//! - [`plan_checklist`]: 常駐ステップ表示（agy の `update_steps` / Claude の `TodoWrite`）。
//! - [`claude_queue`]: 応答中に送って、Claude の中で順番を待っている発話（表示・取り消し・編集）。
//! - [`claude_rewind`]: 発話を送る前の状態へファイルを戻す、Claude の `rewind_files` の下見と確認。
//! - [`prompt_suggestion`]: Composer 直上の「次の発話の候補」チップ（Claude）。
//! - [`thumb_cache`]: 添付画像の縮小サムネイル生成（展開爆弾ガード付き）と `scratch/chat-thumbs` 軽量キャッシュ。

pub mod agy_artifacts;
pub(crate) mod agy_quota;
pub mod at_mention;
pub mod attachments;
pub(crate) mod claude_control;
pub mod claude_queue;
pub mod claude_rewind;
pub mod claude_tasks;
pub mod composer_input;
pub mod engine_strip;
pub mod guided_button;
pub mod interaction_cards;
pub mod markdown;
pub mod mcp_panel;
pub mod media;
pub mod media_view;
pub mod model;
pub mod plan_checklist;
pub(crate) mod prompt_suggestion;
pub mod slash;
pub mod thumb_cache;
pub mod user_icon;
pub mod view;
