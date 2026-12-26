# 101. Claude Chat の無再起動設定変更・カタログ投影・セッション名同期・Context 内訳・入力補完・MCP・状態と背景 Bash・次の発話の候補・送信の待ち行列・ファイルの巻き戻し

> **Status**: Draft
> **Related**: `mem_1Ci4SZf1LzuvRDKGDLWnKq`、`mem_1Ci4cNy8NQtjh7e7Yy9kmR`、`mem_1Ci62rUYVfY2SnLLxUaKfJ`、`mem_1Ci62rZQwNYKNzB2GSXaXG`
> **対象**: `crates/vantage-point/src/conversation/claude_settings.rs`、`crates/vantage-point/src/conversation/claude_context.rs`、`crates/vantage-point/src/conversation/claude_title_sync.rs`、`crates/vantage-point/src/conversation/host.rs`、`crates/vantage-point/src/conversation/claude_queries.rs`、`crates/vantage-point/src/conversation/claude_shells.rs`、`crates/vantage-point/src/conversation/claude_suggestion.rs`、`crates/vantage-point/src/conversation/claude_queue.rs`、`crates/vantage-point/src/conversation/claude_rewind.rs`、`crates/vantage-point/src/repo/conversation_ops.rs`、`crates/vantage-point/src/repo/claude_control_ops.rs`、`crates/vantage-point/src/repo/lane/`、`crates/vp-app/src/chat/`（`at_mention.rs` / `claude_control.rs` / `claude_queue.rs` / `claude_tasks.rs` / `mcp_panel.rs` / `prompt_suggestion.rs` / `slash.rs` / `engine_strip.rs`）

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
  3. 差分に応じて `set_model`（未指定時は `"default"`）と `apply_flag_settings`（変わった key だけ。`{"effortLevel": <level|null>, "outputStyle": <name|null>}`）を送り、`subtype == "success"`（欠落・他値はエラー扱い）を確認する。タイムアウトは Claude CLI 2.1.307+ の API 確認・リトライ窓（15〜18 秒）を上回る 25 秒とする。後段の `apply_flag_settings` が失敗した場合は `set_model` のベストエフォート巻き戻しを試み、失敗時は警告ログを残す。カタログ未着（旧版 CLI または `initialize` 待機タイムアウト）時は静的候補表へは戻さず `ClaudeSettings::normalized` と engine 側の応答検査に委ねる。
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

### 5. `/` command の一覧

`initialize` 応答の `commands[]` を候補の正本にする（Claude Code 2.1.355 で実測）。

| 項目 | 実測 |
|---|---|
| `name` / `description` / `argumentHint` | 全件にある。`argumentHint` は空文字のことがある。plugin は `plugin:name` |
| `aliases` | ある時だけ付く（`clear` → `reset` / `new`、`chronista-style:tdd` → `tdd`） |
| `menuDescription` | 組み込み skill の一部にだけ付く人向けの短文。`description` が model 向けの長文なので、あればこちらを使う |
| `system/init` の `slash_commands` | 最初の turn まで届かない。件数は `commands[]` と同じで、一部の名前だけが修飾名（`anthropic-skills:docs` と `docs`）。両方を混ぜると重複する |
| `{"type":"system","subtype":"commands_changed","commands":[…]}` | command ファイルを足すと、turn を待たずに全件が届く |

- 一覧は `ClaudeCatalog.commands` に持つ。大きいので lane 投影には載せず、GUI が `/` を開いた時に RPC
  `conversation_commands` で取る。眠っている session でも、同じ repo で直近に観測した一覧を返す。
- 一覧が空（未観測・旧版 CLI・取得の失敗）なら、従来の `slash_commands` → FS スキャンの順に倒す。
- 別名は絞り込みにだけ使い、確定時は正式名を入れる。

### 6. `@` ファイル補完

`control_request` `{"subtype":"file_suggestions","query":<string>}` →
`{"suggestions":[{"path":…}],"cwd":…}`（2.1.355 で実測）。

- 絞り込みと並び順は CLI のものをそのまま使う。空の `query` は cwd 直下の一覧。ディレクトリは末尾が `/`。
  `~/.claude/` 配下の絶対 path が混ざることがある。`limit` は無視される。
- 空白を含む path は `@"…"` と書くと CLI が展開する。`@` は文頭か空白の直後だけで開く。
- 操作: `↑` / `↓` で選び、`Tab` / `Enter` / クリックで確定、`Esc` でその `@` を離れるまで閉じる。ディレクトリを
  選ぶと中へ進み、同じ行をもう一度選ぶとディレクトリ自体の指定として閉じる。IME の変換中はキーを奪わない。
- 開くのは、直前の変更がその語の中で起きた時（= 打鍵）だけ。確定した後、書き終えた語へ caret を移した時、文ごと
  貼り付け・復元した時は開かない（`Enter` と `↑` / `↓` を奪わないため）。打鍵に候補が追いつくまでは前の候補を
  見せるが、`Enter` / `Tab` では確定も送信もしない。
  `@path` だけを貼った時は、打鍵と区別しない。
- **キーを奪うのは候補が見えている間だけ**。最初の候補を待つ間の `Enter` はそのまま送信する（engine が詰まった時に、
  理由が見えないまま送信できなくなるのを避ける）。
- **caret の後ろは置き換えない**（閉じ引用符も含む）。後ろの文字が path の残りか、`@` を差し込んだ先の本文かは
  文字列から決められない。書き終えた `@path` や `@"…"` の途中を編集して確定すると残りが後ろに残るが、利用者の文を
  消すよりよい。
- 問い合わせは pane ごとに同時に 1 つ。待つ間の打鍵は、応答の後に最後の語だけを問い合わせる。
- 眠っている engine は起こさない（起こすと中断した turn が再開し得る）。候補の代わりに理由を 1 行で出す。

### 7. Output style

`initialize` 応答の `available_output_styles`（名前の配列。独自 style を含む）と `output_style`（今の値）を使う。
変更は `apply_flag_settings` の `{"outputStyle": <name|null>}` で、次の turn から効く（独自 style の出力で確認）。

- **CLI は存在しない名前も success で受ける**。VP が一覧と照合して拒否する。保存後に style のファイルが消えた
  場合は、その名前を選択肢に残し、ほかの設定の変更を止めない。
- **起動引数で渡さない**。`null` は「上書きをやめる」だが、`--settings` で渡した値には戻ってしまい、既定へ戻せない。
  保存済みの style は、起動時に `initialize` の直後・最初の発話より前に同じ frame で送る。
  応答は待たない: CLI は届いた順に処理し、`initialize` → style → 発話を続けて書いても最初の turn から効いた
  （2.1.355 で 7 回中 7 回）。CLI がこの順序を守らなくなれば、最初の turn だけ既定の style になる。
- 選択肢は、空文字 = `Default (<設定ファイルの style>)`、`default` = `Standard`（CLI 標準の明示）、その他は名前のまま。
- TUI の session には渡さない（`flag_pairs` に含めない）。

### 8. MCP の状態と操作

| request | 応答（2.1.355 で実測） |
|---|---|
| `{"subtype":"mcp_status"}` | `mcpServers[]`: `name` / `status`（`connected` / `failed` / `needs-auth` / `pending` / `disabled`）/ `error` / `scope` / `tools[]` / `config` ほか |
| `{"subtype":"mcp_reconnect","serverName":<string>}` | 成功に中身は無い。接続できなければ理由つきの error。応答しない server は 30 秒で error。`disabled` の server は拒否 |
| `{"subtype":"mcp_toggle","serverName":<string>,"enabled":<bool>}` | 成功に中身は無い。`~/.claude.json` の project ごとの `disabledMcpServers` に保存され、次の起動にも効く |

- `config` は env・ヘッダ・起動引数を含み得るので、daemon の外へ出さない（`McpServerStatus` に写した項目だけを返す）。
- Engine Control Strip の MCP チップ（接続中 / 有効な数）を押すとパネルが開き、その時に状態を取る。手当てが要る
  server（失敗・要ログイン）を先に並べ、操作は pane ごとに 1 つずつ。操作の後は成否によらず取り直す。
- 再接続の待ちは CLI の 30 秒を上回る 40 秒（GUI は 45 秒）。ログインは扱わない（Console の `/mcp` で行う）。

### 9. いまの状態と turn の結果

共有語彙（`vendor/agent-chat`）の `EngineStatus` / `ThinkingTokens` / `TurnOutcome` で運ぶ。元の行は 2.1.355 で実測。

| 行 | 実測 |
|---|---|
| `system` / `status` | `status` は `requesting`（API 要求ごと）、`compacting`（`/compact`）、`null`（圧縮の終わり、permission mode の変更時） |
| `system` / `thinking_tokens` | `estimated_tokens`（累計）と `estimated_tokens_delta`。API 要求ごとに数え直す |
| `result` | `terminal_reason`（通常は `completed`、tool の途中で停止すると `aborted_tools`、`/compact` では無い）、`stop_reason`、`duration_ms`、`permission_denials[]`（`tool_name` / `tool_use_id` / `tool_input`） |
| `keep_alive` | `{"type":"keep_alive"}` だけの行。stdin を閉じて背景 Bash を待つ間に 30 秒ごとに届いた。静かに捨てる |

- どれも揮発の表示で、replay log に記録しない（再生すると、終わったことを今のこととして見せる）。
- `permission_denials` の `tool_input` は秘密値を含み得るので運ばない。
- Status 行は、思考の概算 → 状態 → 直前の turn の要約（所要時間・拒否した tool・通常と違う終わり方）の順に 1 つだけ出す。
  要約は次の turn が動き出したら消す。
- 本文を出さない思考でも `thinking_tokens` は届くので、活動語を `thinking` にする。

### 10. 背景 Bash

背景の Bash は `system` の `task_*` 行で届き、共有語彙の `ShellTask` で運ぶ（2.1.355 で実測）。

| 行 | 実測 |
|---|---|
| `task_started` | `task_id` / `tool_use_id` / `description` / `is_backgrounded` / `task_type: "local_bash"`。subagent は `task_type: "local_agent"` と `subagent_type` を持つ。`Monitor` も `local_bash` |
| `task_updated` | `patch` だけ。`{"status":"completed" / "failed" / "killed","end_time":…}`、前景から背景へ移った時は `{"is_backgrounded":true}`。種別は持たない |
| `task_notification` | `status`（`completed` / `failed` / `stopped`）、`summary`（背景 Bash の完了・失敗では終了コードを含む文、停止と前景では `description` と同じ）、`duration_ms`、`output_file` |
| `task_progress` | Bash では届かなかった |
| `background_tasks_changed` | 走っている背景 task の全件。個別の行と重複するので使わない |

- 前景の Bash も数秒続くと `task_started`（`is_backgrounded: false`）が出る。dock には背景のものだけを出す。
- 終わると CLI が自分から turn を始めて結果を読む（`result.origin.kind` が `task-notification`）。

| request | 応答 |
|---|---|
| `{"subtype":"get_task_output","task_id":<string>}` | `output` / `total_bytes` / `truncated`。末尾 8 KiB で、行の途中から始まることがある。終わった後も読める。知らない id は error |
| `{"subtype":"stop_task","task_id":<string>}` | 成功に中身は無い。**知らない id・終わった id も成功**。止まったことは `task_*` 行で届く |

- **表示**: Composer の上に 1 行のチップを出し、押すと一覧・出力・停止が開く。終わった shell は直近 5 件まで残し、
  走っているものが無く、一覧も閉じていれば何も出さない。出力は端末の制御列を落として見せる。
- **開き直し**: 走っている shell は transcript に無いので、host が持つ一覧を replay の後に配り直す。配る間に終わると
  終わりの event が先に届き得るため、GUI は終わった task を `running` に戻さない。
- **restart / reset**: engine を意図して落とすと pump も止まり、`EngineExited` は GUI に届かない。一緒に終わった shell は、
  落とす側が `stopped` として配る。
- **休眠**: 背景 Bash は無音で走る。走っている間は、購読が無くても idle の engine を寝かせない。
- **interrupt**: turn の外で送った `interrupt` は、背景 Bash も止めた（実測）。turn の途中では、背景 Bash は残った。
- **`CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS`**: stdin が閉じた後の待ちの上限で、背景 Bash には掛からない（5000 を指定しても、
  25 秒の job は最後まで走った。公式 docs も同じ）。VP は stdin を開いたまま使うので、稼働中の会話には効かない。
  daemon が落ちて process だけが残った時に、subagent などを待ち続けないよう 600000（10 分）を明示する。利用者が daemon の
  環境で決めた値は変えない。

### 11. 次の発話の候補

`--prompt-suggestions` を付けると、turn の後に `{"type":"prompt_suggestion","suggestion":<string>,"uuid":…,"session_id":…}` が届く。

| 観点 | 実測（2.1.355） |
|---|---|
| 届く時 | `result` の約 0.9〜1.3 秒後。**毎 turn ではない**（新しい会話の 1〜2 turn 目には届かなかった） |
| 生成中に次の発話を送る | 前の turn の候補は届かず、次の turn の後に新しい候補が届いた |
| 未対応の CLI | 知らない option として起動に失敗する。daemon ごとに最初の host 起動で 1 回だけ調べ、対応する時だけ渡す |

- **運び方**: 共有語彙（`vendor/agent-chat`）には足さず、`RepoMessage::PromptSuggestion` で会話と同じ topic に流す。
  `suggestion` の `null` は取り下げ。`event` を持たないので、知らない client は読み飛ばす。会話の活動・進捗・turn の状態・
  replay log には触れない。
- **受ける時**: host は、turn が終わってから次が始まるまでに届いた候補だけを受ける。発話の送信（別の client や wire の注入も
  含む）、CLI が自分から始めた turn、engine の終了、lane の restart / reset で取り下げる。
- **開き直し**: 出していた候補は `ReplayStart` で消え、配り直さない。直前の turn の候補がまだ届いていなければ、replay の後に届いた時に出す。
- **表示**: Composer の上に 1 行のチップを出す。押すと入力欄に入るだけで、送信はしない。応答中・入力や添付がある間・
  未回答のカードがある間は隠す。`ChatState` が session ごとに持つので、別の session には出ない。

### 12. 送信の待ち行列

応答中に「今すぐ送信」した発話は、すぐには Claude に渡らず、CLI の中で作業の区切りを待つ。`--replay-user-messages` を付け、
発話に `uuid` を付けて送ると、その行方が届く。

| 観点 | 実測（2.1.355） |
|---|---|
| 行方 | `{"type":"command_lifecycle","command_uuid":…,"state":"queued"\|"started"\|"completed"\|"cancelled"}` |
| エコー | 渡る前後に `{"type":"user","uuid":…,"isReplay":true}`。`started` との前後で turn の始まりを見分けられる（§13） |
| 渡る時 | ツールの結果の後など、今の turn の区切り。turn が先に終われば次の turn になる |
| 取り消し | `cancel_async_message`（`message_uuid`）。待っていれば `cancelled: true`、渡った後や知らない id は `false`（どちらも `success`） |
| 中断 | 待っている発話は残り、すぐ次の turn として始まる。**実行中だった発話にも `cancelled` が付く** |
| `priority: "later"` | turn の終わりまで待つ。複数あると 1 つの turn にまとめて実行される |

- **id**: GUI は Claude への発話の id を UUID にし、daemon はそれをそのまま `uuid` として渡す（UUID でなければ daemon が作る）。
  この GUI で送った吹き出しの `client_id` が CLI の `uuid` と同じ値になり、`rewind_files` の `user_message_id` に使える（§13）。
- **エコーは translator に渡さない**: 親の user 行は transcript の commit 境界に数えるので、渡すと生成中の本文が replay から落ちる。
  発話が渡った合図としてだけ読む。
- **取り消しの見分け**: 待っている発話に付いた `cancelled` だけを取り消しとして扱う。
- **運び方**: `RepoMessage::ClaudeSendQueue` に今の一覧を丸ごと載せ、会話と同じ topic に流す（§11 と同じ理由で、共有語彙には足さない）。
  `queued` から消えた発話は、`withdrawn` にあれば取り消し、無ければ渡ったか、engine と一緒に終わった（GUI はどちらも会話へ戻す）。
  本文は VP の前置き（wire の未読など）を足す前の原文。replay の後に配り直し、engine の終了と lane の
  restart / reset では空にする。VP の自動注入（wire など）は載せない。
- **表示**: 待っている間は会話から外して Composer の上に出し、渡った時に会話の末尾へ戻す。「編集」は取り消せた時だけ入力欄へ戻す。
  取り消しは `cancel_async_message` の応答と `withdrawn` のどちらでも成立する。応答を受け取れないまま後から成立した時と、
  待つ間に足した添付があって戻せない時は、戻すボタンを出して本文と添付を残す。
  添付の中身が手元に無い発話（開き直した GUI・別の client）は、取り消しだけができる。
- **「応答後に送信」は GUI 側の待ちのまま**: `priority: "later"` に置き換えると、1 件ずつ別の turn で答える今の挙動と並べ替えが失われる。
- **未対応の CLI**: 旗も `uuid` も付けず、待ち行列も出さない（従来どおり送るだけ）。

### 13. ファイルの巻き戻し

発話を送る前の状態へファイルを戻す。会話は変えず、engine も再起動しない。

| 観点 | 実測（2.1.355） |
|---|---|
| 前提 | 起動時の `CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING=1`。戻す先は §12 の発話の `uuid` で指す |
| 下見 | `rewind_files`（`user_message_id`、`dry_run: true`）→ `canRewind`、`filesChanged`（絶対パス）、`insertions`、`deletions` |
| 実行 | `dry_run: false` → `canRewind`、`skippedLinks`。**`filesChanged` は無い** |
| 戻せない時 | `subtype: "success"` のまま `canRewind: false` と `error`（`No file checkpoint found for this message.`）。知らない id も同じ |
| 戻る範囲 | その発話より後の turn の変更もまとめて戻る。新しく作られたファイルは消える |
| 利用者の編集 | Claude が触ったファイルなら、後から人が加えた編集も失われる |
| シェルの変更 | Bash が変えたファイルは控えに入らず、戻らない |
| 再開 | `--resume` で起こし直した process でも、前の process の発話へ戻せる |

- **戻せるのは turn を始めた発話だけ**: turn の途中に入った発話と VP の自動注入（`isSynthetic`）には控えが無い。待っていた複数の発話が
  1 つの turn にまとめられた時は、最後の発話だけにある。
- **live での見分け**: turn を始めた発話は `started` がエコーより先に届き、それ以外はエコーが先に届く。観測した発話すべてで、
  控えの有無と一致した。`ClaudeSendQueue` の `turn_starts` に載せ、GUI はその発話にだけ操作を出す。
- **replay での見分け**: CLI は控えを取った発話ごとに、transcript へ `file-history-snapshot`（`messageId` が発話の `uuid`）を書く。
  その発話の `user_message` に `checkpoint` を添える。共有語彙（event）には足さず、§4 の内訳と同じく `RepoMessage` の外側に置く。
  稼働中の CLI が `uuid` を受け付けない時は添えない。
- **RPC**: `conversation_rewind_files`（`user_message_id`、`dry_run`）。`dry_run` の省略は断る。確認を出した後に wire などが turn を
  始めることがあるので、作業中の実行は daemon が `can_rewind: false` で断る。最初の出力が届くまでの間は作業中と数えないが、
  まだファイルに触れていない。下見の応答に `filesChanged` が無ければ失敗とし、「変更なし」と読まない。
- **GUI**: 必ず下見を先に呼び、変わるファイルと行数、失われるものを Composer の上に出す。「戻す」を押した時だけ 1 回実行する。
  押した後にもう一度下見を取り、見せた内容と違えば実行せずに確認し直す（別の client・切れていた間の turn・利用者の編集など、
  下見が古くなる道筋は数え上げられない）。turn が始まるか、その pane が画面から外れると確認を閉じる。質問や許可の確認に答えた後も
  turn の途中とみなす。「戻す」を押した後は自動では閉じず、結果は利用者が閉じるか次の下見を始めるまで残す。
  応答を受け取れなければ、戻ったとも戻らなかったとも言わない。
- **未対応の CLI**: `--replay-user-messages` が無ければ控えを取らせず、操作も出さない。

## やってはいけない

- `EngineKind::Claude` にモデルや effort の固定候補表を復活させない。
- `control_response` の `subtype == "success"` を確認する前に `session_registry` へ新しい `ClaudeSettings` を永続化しない。
- 稼働中の `ClaudeHost` があるときに設定変更で `drop_chat_engine` を呼ばない（背景 agent が落ちる）。
- `control_request` の応答待ち中に `RepoState::lane_pool` のロックを保持しない。
- output style を `--settings` などの起動引数で渡さない（稼働中に既定へ戻せなくなる）。
- `mcp_status` の応答をそのまま GUI やログへ流さない（`config` に秘密値が入り得る）。
- `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS` を `0`（無制限）にしない（daemon が落ちた後の process が居残り得る）。
- `stop_task` の成功を「止まった」と扱わない（知らない id でも成功が返る）。
- `command_lifecycle` の `cancelled` を、それだけで「取り消された」と読まない（中断した実行中の発話にも付く）。
- `rewind_files` を `dry_run` の確認なしに実行しない。`dry_run` の省略を実行と読まない。
- `session_title_changed` を受けた処理から `rename_session` を送らない。また、echo を `session_registry::set_title` で保存しない（`Auto` が `Manual` に変わる）。

## Status log

- 2026-12-16: Claude Code 2.1.346 の `initialize` / `set_model` / `apply_flag_settings` 実測（`mem_1Ci4SZf1LzuvRDKGDLWnKq`）に基づき初版設計・実装を作成。次ターン API 要求への実反映と稼働中背景 subagent の継続は実機確認項目として分離。
- 2026-12-24: §3 セッション名の双方向同期を追加（`mem_1Ci62rLYn5kbffxLjZVSGq`、2.1.355 で frame を実測）。GUI での反映は実機確認待ち。
- 2026-12-24: §4 Context メーターと内訳を追加（`mem_1Ci62rQRBrARyuDGPAE4Ug`、2.1.355 で応答を実測）。GUI での表示は実機確認待ち。
- 2026-12-24: §5〜§8 入力補完・output style・MCP を追加（`mem_1Ci62rUYVfY2SnLLxUaKfJ`、2.1.355 で契約を実測）。GUI での表示と操作は実機確認待ち。
- 2026-12-25: §9 状態と turn の結果、§10 背景 Bash を追加（`mem_1Ci62rZQwNYKNzB2GSXaXG`、2.1.355 で契約を実測）。GUI での表示と操作は実機確認待ち。
- 2026-12-26: §11 次の発話の候補を追加（`mem_1CiPgSyeGvQLB3zLcTHupw`、2.1.355 で契約を実測）。GUI での表示と操作は実機確認待ち。
- 2026-12-26: §12 送信の待ち行列を追加（`mem_1CiPkm8FRb42wAdbjZmPEX`、2.1.355 で契約を実測）。GUI での表示と操作は実機確認待ち。
- 2026-12-26: §13 ファイルの巻き戻しを追加（`mem_1CiPqN9F8ptpjwhTAZJv4N`、2.1.355 で契約を実測）。GUI での表示と操作は実機確認待ち。
