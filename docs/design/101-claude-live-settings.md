# 101. Claude Chat の無再起動設定変更・カタログ投影・セッション名同期・Context 内訳

> **Status**: Draft
> **Related**: `mem_1Ci4SZf1LzuvRDKGDLWnKq`、`mem_1Ci4cNy8NQtjh7e7Yy9kmR`
> **対象**: `crates/vantage-point/src/conversation/claude_settings.rs`、`crates/vantage-point/src/conversation/claude_context.rs`、`crates/vantage-point/src/conversation/claude_title_sync.rs`、`crates/vantage-point/src/conversation/host.rs`、`crates/vantage-point/src/repo/conversation_ops.rs`、`crates/vantage-point/src/repo/lane/`

## Abstract

GUI の Claude chat（`ClaudeHost`）における model / effort の変更を、子プロセスの再 spawn ではなく `stream-json` の `control_request`（`set_model` / `apply_flag_settings`）で行う。あわせて、VP 側の固定候補表（旧 `EngineKind::Claude` の 5 モデル固定表および `EFFORTS`）を廃止し、`initialize` 応答の `models[]` と `supportedEffortLevels` から候補を動的に投影する。

## 背景と課題

1. **再 spawn による背景タスクの切断**: 従来の `conversation_set_settings` は `ClaudeSettings` を registry に保存した後、`drop_chat_engine` → `ensure_chat_engine_reported` で `claude -p` プロセスを作り直していた。稼働中の subagent や背景タスクがその時点で強制終了する実害が生じていた。
2. **固定表と実機能力の乖離**: Claude CLI 2.1.346 の `initialize` 応答は各モデルの `displayName`、`supportsEffort`、`supportedEffortLevels` を返すが、従来はその応答を捨てて固定 5 段階を出していた。`Opus 4.6`（`xhigh` 非対応）や `Haiku 4.5`（effort 非対応）などモデルごとの制約を表現できず、将来の語彙追加にも追従できなかった。
3. **切替失敗時の不整合**: engine 側の受理確認前に設定を保存すると、存在しない model や非対応 effort が拒否されても GUI 上は切り替わったように見える。

## Architecture

### 1. `initialize` カタログの取得と投影（Data / Calculations）

- `ClaudeHost` は起動直後に送る `initialize`（`request_id = "vp-init-1"`）の `control_response`（`subtype == "success"`）から `response.models` を読み取り、`ClaudeCatalog` を構築する。
- カタログの各要素は `is_valid_model` および先頭ハイフンを除いた effort トークン構文検査（`[a-z0-9_][a-z0-9_-]{0,31}`）を通した値だけを保持する（TUI 起動時の shell 引数・CLI オプション注入に対する安全境界を維持する）。
- `LanePool` は当該 lane の稼働中 `ClaudeHost` が持つカタログを優先しつつ、repo 共通の最新 `ClaudeCatalog` キャッシュを保持し、カタログ到着時に `projection_notify` で lane 投影を更新する。これにより、`ClaudeHost` がアイドル休眠した後や同一 repo 内の未起動 Claude session でも直近に観測した CLI カタログから候補を描画でき、テスト間では `LanePool` 単位で隔離される。
- `enrich::apply_claude_catalog` が Claude session ごとに選択中の `ClaudeSettings.model` を参照し、`LaneSessionView` の `model_choices` / `effort_choices` を埋める:
  - `value == "default"` のエントリは既存の `ClaudeSettings` 契約（未指定 = 空文字 `""`）に合わせて `Choice { value: "", label: displayName }` に写す。
  - カタログ外のカスタム model ID が既に設定されている場合は、選択肢先頭（Default）への誤表示を防ぐため、その ID 自体を選択肢末尾に保持する。
  - 選択中モデル（`value` または `resolvedModel` で照合）が `supportsEffort == false` または `supportedEffortLevels` 空なら `effort_choices` を空配列とし、GPUI の Engine Control Strip は Effort チップを出さない。

### 2. 無再起動のライブ設定反映（Actions）

- `ClaudeHost` は `request_id` 単位の `pending_controls` マップを持ち、stdout ポンプで受信した `control_response` を待機中の呼び出しへ配送する（`set_model` と `apply_flag_settings` は CLI 内部で非同期に完了順序が入れ替わり得るため、`request_id` 照合を必須とする）。stdout EOF 時は未決の待機を即座にエラーで解放する。
- 稼働中の `ClaudeHost`（`!is_finished()`）が存在する状態で `conversation_set_settings` が呼ばれた場合:
  1. `lane_pool` のロックを解放した上で `ClaudeConfigHandle::lock_apply`（host 単位の非同期 Mutex）を獲得し、同一 session への並行呼び出しに対して `current` 読取・`apply_settings`・`session_registry` 保存を一貫して直列化する。
  2. モデル変更に伴い、前のモデルから持ち越された `effort` が新モデルで非対応になった場合は `effort: None` に正規化する。同一モデルに対する非対応 `effort` の明示指定、およびモデル変更と同時に新しく指定された非対応 `effort` は送信前にエラーで拒否する。
  3. 差分に応じて `set_model`（未指定時は `"default"`）と `apply_flag_settings`（`{"effortLevel": <level|null>}`）を送り、`subtype == "success"`（欠落・他値はエラー扱い）を確認する。タイムアウトは Claude CLI 2.1.307+ の API 確認・リトライ窓（15〜18 秒）を上回る 25 秒とする。後段の `apply_flag_settings` が失敗した場合は `set_model` のベストエフォート巻き戻しを試み、失敗時は警告ログを残す。カタログ未着（旧版 CLI または `initialize` 待機タイムアウト）時は静的候補表へは戻さず `ClaudeSettings::normalized` と engine 側の応答検査に委ねる。
  4. `claude -p` はプロセス起動後に一度しか `system/init` を出さないため、`set_model` 応答の解決済み `response.model` で保持中の `SessionInit.model` を更新し、稼働中の `conversation_progress` や `in_flight` をリセットしないよう `topic_router` へ直接 `SessionInit` を再配信する（GPUI の `ChatState.header_model`・サイドバー表示・再接続 replay を即座に追従させる）。
  5. 成功した設定だけを `session_registry` に保存し、`emit_lane_update` で投影を配信する。`drop_chat_engine` は呼ばず、同一 PID を維持する。
  6. engine が `subtype == "error"`・`subtype` 欠落・タイムアウト・終了を返した場合は `Err` を返し、`session_registry` の既存設定を上書きしない。
- `ClaudeSettings::validate_shape` は Default 選択肢が投影する空文字 `""` を許容し、`ClaudeSettings::normalized` で空文字および `"default"` を `None` に畳む（`flag_pairs` は引き続き非空の有効トークンのみを出力する）。`ClaudeHost` が未起動または既に終了している場合（TUI session や休眠後）も、保持済みカタログがあれば整合検査を、無ければ `ClaudeSettings::normalized` を通した上で registry を更新し、終了済みスロットがあれば従来どおり再起動を試みる。

### 3. セッション名の双方向同期

正は VP の `session_registry`。稼働中の `ClaudeHost` とは次の frame で揃える（Claude Code 2.1.355 で実測）。

| 向き | frame | 観測した挙動 |
|---|---|---|
| VP → engine | `control_request` `{"subtype":"rename_session","title":<string>}` | キーは `title`。`name` は `title must be a string`、空文字は `title must be non-empty` で拒否。成功応答に `response` は付かない |
| engine → VP | `{"type":"system","subtype":"session_title_changed","title":…,"session_id":…}` | rename 1 回につき 1 通で、`control_response` より前に届く。同名でも毎回届く。`/rename` でも届く。CLI の AI 生成 title では出ない（CLI 内の schema 説明） |
| engine → VP（起動時） | 同上 | 名前を持つ会話を `--resume` すると、`initialize` の応答より前に現在値が届く |

- **VP → engine は reconcile**（`ClaudeConfigHandle::spawn_title_sync`）。変更した値を渡すのではなく、送る直前に registry を読み、engine が最後に名乗った名前と違うときだけ `rename_session` を送る。呼ぶのは、registry の名前を書いた後（`session_set_title` / 自動命名 / handoff の種まき）と、`ClaudeHost` の起動時（休眠中の変更を渡す）。host ごとに直列化し、結果を待たずに裏で行うので、休眠中・終了済み・拒否でも `session_set_title` 等の registry 更新は成功する。timeout は置かない（先に諦めると、遅れて届く echo を人の改名と取り違える）。応答待ちは process の終了でも解ける。
- **engine → VP** は registry に `Manual` として書き、`projection_notify` で lane 投影を配信する（自動命名の完了と同じ通知口）。engine の別名は人が `/rename` で付けたものなので、既存の Manual 名も上書きする。
- **収束の規則**（`TitleSync`、純粋関数）:
  - 送信中に届いた frame では何も書かない。名前の文字列だけでは自分の echo と人の改名を区別できないため、応答で送信が閉じた時に、最後に見えた名前だけで決める。送った名前なら何もしない。違う名前（echo の後の改名、または拒否された送信の間に届いた別名）なら registry に書く。
  - 同じ名前は書き直さない。`Auto` を `Manual` に変えると自動命名が止まる。
  - engine が前回名乗った名前と同じ frame は変更ではない。
  - `initialize` の応答より前の frame は、覚えるだけで registry に書かない。書くと、休眠中に VP で変えた名前や解除した名前が古い名前に戻る。
  - engine から受けた名前をきっかけに `rename_session` を送ることはない。
- **揃わないもの**: CLI が拒否した名前は VP にだけ残る。VP での改名は engine の都合で取り消さず、自動でも再送しない（次の改名か host の起動時に改めて送る）。VP での解除は engine に伝わらない（CLI に名前を消す口が無い）。TUI で `/rename` した名前は、その会話を GUI で起こしても VP に取り込まない。engine 側で付いた 80 文字超の名前は、VP では先頭 80 文字になる（engine へは送り返さない）。

### 4. Context メーターと内訳

`control_request` `{"subtype":"get_context_usage"}` は turn を起こさずに今の使用量を返す（Claude Code 2.1.355 で実測。
`--resume` の直後、turn の途中、turn の後のいずれでも 1 秒未満で応答した）。

| 応答の項目 | 使い方 |
|---|---|
| `totalTokens` | ゲージの分子。turn 直後は `TurnCompleted.context_tokens`（input + cache）と一致した |
| `rawMaxTokens` | ゲージの分母。CLI の `percentage` の分母で、圧縮の方針により model の上限より小さいことがある |
| `categories[]` の `id` / `name` / `tokens` / `kind` | hover の内訳。`kind` は `used`（合計が `totalTokens`）/ `deferred`（未ロードで合計外）/ `buffer` / `free` |

- **取り直す時**: `initialize` の応答、turn の終わり（`TurnCompleted` / `Error`）、`set_model` の成功、GUI の開き直し。
  合図は容量 1 の channel にまとめ、1 本の task が順に問い合わせる。応答を待つ間に次の合図が来ていたら、
  その応答は捨てる（turn の前の値が、turn の後のゲージを戻さない）。
- **運び方**: 値は既存の `ConversationEvent::ContextUsage`、内訳は `RepoMessage::ConversationEvent` の補助 field
  `context_breakdown` に載せる。共有語彙（`vendor/agent-chat`）には Claude 固有の内訳を足さない。
  vp-app は受信時に内訳を event の中へ移し、`ChatState` が合計と一緒に畳む。
- **開き直し**: replay の列を流し終えた後に host へ取り直しを頼む（`ReplayStart` が内訳を消すため）。保持した値を
  別の経路で再送しないので、live の値と順序が入れ替わらない。
- **分母を揃える**: `TurnCompleted.context_window`（`modelUsage.contextWindow`）は、直前に取れた値があればその分母に
  置き換える。揃えないと turn のたびに針が動く。`set_model` の成功で直前の値を捨て、前の model の分母を使わない。
- **未対応の CLI / 失敗**: 応答待ちは 5 秒。取れなければ従来どおり `TurnCompleted` の値だけで動く（内訳は出ない）。

## やってはいけない

- `EngineKind::Claude` にモデルや effort の固定候補表を復活させない。
- `control_response` の `subtype == "success"` を確認する前に `session_registry` へ新しい `ClaudeSettings` を永続化しない。
- 稼働中の `ClaudeHost` があるときに設定変更で `drop_chat_engine` を呼ばない（背景 agent が落ちる）。
- `control_request` の応答待ち中に `RepoState::lane_pool` のロックを保持しない。
- `session_title_changed` を受けた処理から `rename_session` を送らない。また、echo を `session_registry::set_title` で保存しない（`Auto` が `Manual` に変わる）。

## Status log

- 2026-12-16: Claude Code 2.1.346 の `initialize` / `set_model` / `apply_flag_settings` 実測（`mem_1Ci4SZf1LzuvRDKGDLWnKq`）に基づき初版設計・実装を作成。次ターン API 要求への実反映と稼働中背景 subagent の継続は実機確認項目として分離。
- 2026-12-24: §3 セッション名の双方向同期を追加（`mem_1Ci62rLYn5kbffxLjZVSGq`、2.1.355 で frame を実測）。GUI での反映は実機確認待ち。
- 2026-12-24: §4 Context メーターと内訳を追加（`mem_1Ci62rQRBrARyuDGPAE4Ug`、2.1.355 で応答を実測）。GUI での表示は実機確認待ち。
