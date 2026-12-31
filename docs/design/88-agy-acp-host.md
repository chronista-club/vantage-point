# doc 88 — Antigravity (agy) AcpHost: ACP 常駐統合

> **status**: Step 1・Step 2 実装済み（2026-11-17）。実機の GUI での確認は未（§7）。
> permission の要求の形（§1-6）は未実測
> **2026-11-20 更新**: host の実装を、VP の手書き（JSON-RPC を手で組む）から共有 crate
> `agent-chat-acp` の `AcpClientHost`（公式 SDK）に切り替えた（§8）。§1〜§6 の実測は当時の記録として
> 残す。実装の置き場が変わった所（§0 の翻訳、§6.2 の表の当て直しの行と細部、§6.3）と、履歴の扱いが
> 変わった所（§1-5、§5 の見出し）には、§8 への案内か今の置き場を書いてある
> **2026-12-24 更新**: 題の採用・使用量の途中経過・tier を足した（§11、agy 1.6.4 の実測）
> **2026-12-24 更新**: 会話の分岐・身元の追記・追加の作業 root・会話ごとの MCP を足した（§12、agy 1.6.4 の実測）
> **2026-12-24 更新**: PDF・音声・動画の添付を足した（§13、agy 1.6.4 の実測）
> **2026-12-24 更新**: Artifact のカードと Board・常駐ステップの整理・再開する subagent を足した（§14、agy 1.6.4 の実測）
> **2026-12-25 更新**: 枠切れの時のモデル切り替えと、未ログインの案内を足した（§15）
> **関連 memory**: `mem_1Ch7Ka5RWFt8kdRtvyqprD`（指示書）/ `mem_1Ch7JP6WKoFk7BprEUzqrM`（事前調査）

## 0. 一言で

**Google Antigravity CLI（`agy`）を `AcpAgentHost` の 3 本目の ACP 常駐 engine として復帰させる。**
2026-07（doc 39 §7、PR #807）に「会話 id 供給なし・常駐路なし」で一度撤去したが、agy 1.5.0 以降で
`agy acp`（ACP protocolVersion 1）と `--conversation <id>` が揃い、TUI（console）と GUI（chat）で
同じ会話 id を行き来する VP の常駐一枚岩モデルにそのまま乗ることを実測で確認した。

Step 1 では ACP コア統合に加え、`agy acp` が標準応答で返す **model / mode / slash commands /
context usage / edit diff** を `AcpAgentHost`・`AcpTranslator` で接続する（翻訳は 2026-11-20 から
共有 crate の `translate` → §8）。Step 2 で設定パネル
（`session/set_config_option` による Model・Thinking Level・Mode 切替）と画像入力を積む（§6）。
目標は Grok / Codex の chat と同じ水準で日常に使えること（mako 2026-11-17: agy は平易な文章を
書くので、ドキュメントまわりで使う）。

## 1. 実測 wire 事実（2026-11-17、agy 1.5.9、`/opt/homebrew/bin/agy`）

1. **入口**: `agy acp`（JSONL over stdio、`jsonrpc: "2.0"` 付き ACP protocolVersion 1）。
   `agentInfo`: `{"name": "Antigravity ACP Server", "version": "1.5.9"}`。
2. **capabilities**:
   - `loadSession: true`、`sessionCapabilities: {resume, close, load, list, additionalDirectories}`
   - `promptCapabilities: {image: true, audio: false, embeddedContext: true}`（1.6.4 では `audio` も true → §13）
3. **`session/new` / `session/load` 応答**:
   - `sessionId`: UUID v4 形式（例: `"29fa9ed4-cd23-429f-9a63-a5d490b0d9b3"`）
   - `models`: `currentModelId`（例: `"gemini-4-argon-medium"`）+ `availableModels`
   - `modes`: `currentModeId`（`"default"` / `"accept-edits"` / `"auto"` / `"plan"`）+ `availableModes`
   - `configOptions`: `model` / `thought_level` / `mode` の 3 軸 select
4. **`session/update` 通知**:
   - `available_commands_update`: `availableCommands: [{name, description}]`（builtin slash command + skill 一覧）
   - `usage_update`: `{used: 9546, size: 1048576}`（現在の context tokens と window 総量）
   - `user_message_chunk`: 投入プロンプトの echo（`AcpTranslator` は無視するため ChatView の optimistic bubble と二重にならない）
   - `session_info_update`: `{title: "..."}`（自動生成タイトル）
   - `tool_call` / `tool_call_update`:
     - コマンド実行（`run_command`）は `content: [{type: "content", content: {type: "text", text: "..."}}]`
     - ファイル編集（`write_file` / `edit_file`）は `content: [{type: "diff", path: "...", oldText?: "...", newText: "..."}]`
5. **`session/load` の過去通知順序**:
   - `session/load` 要求後、`result` 応答の**前**に過去ターンの `user_message_chunk` / `tool_call` / `agent_message_chunk` が流れる。当初の `AcpAgentHost` は `loading = true`（`result` 到着まで）の間の `session/update` を捨てて、`replay_log` と二重再生されないようにしていた。**2026-11-20 から、この流れを捨てずに履歴の正にする（→ §8）。**
   - `result` 応答の**直後**に `available_commands_update`・`usage_update`・`session_info_update` が届く。
6. **permission と起動フラグ**:
   - `~/.gemini/antigravity-cli/settings.json` の `"toolPermission": "always-proceed"` 環境では素の `agy acp` でも承認要求なしで tool が走る。
   - 未設定環境での停止を防ぐため、Grok（`--always-approve`）と同様に **`agy acp --dangerously-skip-permissions` + `AcpAgentHost` の `session/request_permission` 自動 allow の二段防御**で揃える。
   - ⚠️ **未実測**: 測った Mac が always-proceed だったため、flag の有無で要求が来るかを区別できていない。
     自動 allow が agy の要求の形（options の kind / optionId）で通るかも未確認。flag が `agy acp` の後ろで
     受理されることは `agy help acp` で確認した
7. **TUI との会話 ID 共用**:
   - ACP で採番した `sessionId` を `agy --conversation '<id>'` に渡すと同一会話を再開できる。

## 2. 設計 — AcpEngine::Agy と EngineKind::Agy（Step 1）

| 項目 | grok | opencode | agy |
|---|---|---|---|
| spawn | `grok agent --always-approve stdio` | `opencode acp` | `agy acp --dangerously-skip-permissions` |
| CLI パス解決 | PATH → `~/.grok/bin/grok` | PATH → `/opt/homebrew/bin/opencode` | PATH → `/opt/homebrew/bin/agy` |
| 会話 id 形式 | UUID（英数+ハイフン） | `ses_` + 英数字 | UUID（英数+ハイフン） |
| TUI resume | `grok -r '<id>' \|\| grok` | `opencode -s '<id>' \|\| opencode` | `agy --conversation '<id>' \|\| agy` |
| chip prefix | `grok` | `oc` | `agy` |
| Sidebar / Pane icon | `mingcute:grok-line` / `-fill` | `ph:code` / `-fill` | `material-symbols:antigravity-outline` / `antigravity` |

## 3. ACP Wire メタ情報の接続（Step 1）

1. **`SessionInit` の充実と replay 保持**:
   - `session/new`・`session/load` の `result` から `models.currentModelId`（fallback: `configOptions[id=="model"].currentValue`）と `modes.currentModeId` を抽出し、`SessionInit { model, permission_mode, .. }` に載せる。
   - `available_commands_update` 到着時に `slash_commands` と `command_docs` を更新して `SessionInit` を再送し（turn 中は終わりまで保留 — §6.3）、`AcpAgentHost::session_init()` に保持する（GUI 再接続時の `splice_session_init` で `/` 補完と実測 model 表示が復元される）。
2. **Context ゲージ**:
   - `usage_update` の `{used, size}` を `AcpState` に記録し、turn 完了時の `TurnCompleted { context_tokens, context_window, .. }` に渡す（**2026-12-24 から**は turn の途中と load の直後にも届く → §11）。
   - 実測（Gemini 3.8 Flash、2026-11-17）: その turn の `usage_update`（`used: 9264`）は prompt の応答の
     **前**に届く → `TurnCompleted` にはその turn の値が載る。prompt の応答の result にも
     `usage`（inputTokens / outputTokens / thoughtTokens / totalTokens …）が入るが、VP は使っていない
3. **Edit diff 結果の翻訳**:
   - `AcpTranslator` の `tool_call_update` で `type: "diff"` ブロック（`path` / `oldText` / `newText`）もテキスト化し、ファイル編集ツールの詳細展開で変更内容を読めるようにする。

## 4. TUI（console）側の起動

`agent_spawner::build_agent_command_for_session` に `EngineKind::Agy` arm（`agy_command`）を追加する:

```
agy --conversation '<id>' || agy    # conversation 有り（指名 resume + 消失時 fallback）
agy                                 # 無し（新規会話）
```

ACP 側で採番・記録された `sessionId`（UUID v4）を `session_registry` 経由でそのまま引き継ぐ。

## 5. GUI（chat）の会話復元 = replay_log tap（2026-11-20 まで。今は §8）

`agy acp` の `session/load` は過去履歴を `session/update` 通知で再送するが（§1-5）、doc 42 §3・doc 43 §5 と同じ規律で `load` 完了まで翻訳を繋げず、VP 自前の `replay_log` を唯一の GUI 復元源にする（`pool.rs` / `conversation_replay.rs` / `conversation_ops.rs` / `replay_log.rs` の 4 点同時更新）。

## 6. Step 2 — 設定パネルと画像（2026-11-17）

### 6.1 実測（agy 1.5.9、prompt は送らずに測った）

- `configOptions` は 3 軸。どれも `type: "select"`:
  - `model`（例 `gemini-4-argon`。`models.currentModelId` の `gemini-4-argon-medium` とは粒度が違う —
    model × thought_level の組が `models` 側の id）
  - `thought_level`（`low` / `medium` / `high`）
  - `mode`（`default` / `accept-edits` / `auto` / `plan`、`description` 付き）
- `session/set_config_option` `{sessionId, configId, value}` の result は **configOptions の全体**。
  続けて `session/update` の `config_option_update`（全体）、mode なら `current_mode_update`、
  さらに同じ `available_commands_update` が届く
- 不正値は JSON-RPC error `-32602`、文は `Thinking level "…" is not offered for model "…"`
  — **thought_level の候補は model で変わる**:
  - `gemini-4-hydrogen` は `xhigh` が増える
  - `gemini-pro-orchestrator-g1-pro` と `gpt-oss-120b-medium` は **thought_level の軸ごと無い**
  - 軸の無い model を経由して別の model に替えると、thought_level は既定（medium）に戻った。
    argon → hydrogen では low のまま残った。新しい session で argon → `gemini-3.8-flash` に替えると `high` になった
- 応答を待たずに 2 本続けて送っても、1 回の測定では順に処理された（保証は無いので、VP は頼らない）
- **切り替えた値は `session/load` の後に残らない**（別プロセスで load すると thought_level と mode が
  既定に戻った）

### 6.2 設計

| 要素 | 置き場 | 役割 |
|---|---|---|
| `AgySettings { model?, thought_level?, mode? }` | `conversation/agy_settings.rs` | user が選んだ値だけを registry（`{"agy": …}`）に残す。未選択の軸は engine 既定 |
| `AcpConfigView`（configOptions を写した型） | `conversation/acp_config.rs` | engine が出す軸と候補。VP は固定の表を持たない |
| 当て直し | 共有 crate の host（`HostOptions::config_intent`。2026-11-20 までは `AcpAgentHost::adopt_session` → `AcpState::next_reapply`） | session 確定後、registry の意図を **1 軸ずつ**送る。応答のたびに最新の configOptions で次の要否を決め直す（軸が消えた / 既定に戻った、を拾う）。**終わるまで prompt を送らない**。15 秒で打ち切る見張り付き |
| user の切替 | `conversation_set_settings` の `Agy` の腕 → `AcpConfigHandle::set` | 軸ごとに送り、engine の応答を待ってから registry に足す。pool の lock は待つ前に離す。registry は `update_settings`（読みと書きを 1 回の lock の中で）で書く |
| GUI への配送 | roster（`LaneSessionView.acp_config`） | `ConversationEvent` は共有の agent-chat にあるので種類を増やさない。roster は状態なので GUI を開き直しても復元される |
| panel | `webview/agy-settings-panel.tsx` | 軸ごとの select。現在値は engine の実測（応答を待ってから roster が返るので intent 優先は要らない） |

細部:

- model を先に当てる（thought_level の候補が model で変わるため）。user の切替の後は、選んである軸を
  engine の現在値に揃える（`AgySettings::follow_engine` — model の切替で thought_level が既定に戻った時、
  registry が古い値のままだと次の spawn で「勝手に変わる」）。engine に軸が無い時は意図を残す
- 失敗（engine のエラー文）は `acp_config.error` に残り、panel に ⚠ として出る（全文は title）。次の成功で消える
- **当て直しの失敗は registry から消さない**。使える model は契約や枠で変わり得る
  （`initialize` の `_meta.antigravity.tier`）ので、一時的に出ない値を自動で消すと user の選択が黙って
  失われる。⚠ に「選び直すと解消します」と出し、選び直しで上書きする
  （**2026-11-20 から**: ⚠ の文は共有 host の `<軸>=<値>: <engine の文>` で、「選び直すと解消します」は
  付かない → §8.3）
- user の切替が 15 秒以内に返らなければ失敗として返し、遅れて届いた応答は捨てる（registry に書かずに
  engine だけ進む食い違いを作らない。engine が実際に変えた値は `config_option_update` で roster に出る）
  （**2026-11-20 から**: 失敗として返すのは同じ。遅れて届いた応答は、共有 host が設定面と意図に
  取り込む。時間切れは `acp_config.error` に残らない → §8.3）
- panel の「送信中」は、この session の設定面の**中身**が変わった時に解く（roster は全 lane 共有の
  signal なので、別 lane の更新で解かない）。中身が変わらない失敗の繰り返しは 20 秒で解く
- roster の供給は既存の 2 点（`build_lanes_snapshot` / `emit_lane_update`）。どちらも
  `LanePool::acp_configs` を `apply_acp_configs` で投影する。vp-app は `settings` と同じく透過する
- engine が動いていない session への切替は Err（候補は engine が出すので、開いてからでないと検証できない
  — Codex の `configure_codex` と同じ）。panel は engine が動いている間しか出ない

### 6.3 slash command の更新を turn の終わりへ回す

`available_commands_update` は SessionInit を出し直す（§3-1）。ただし GUI は SessionInit を
「engine が立った」合図として扱い、活動表示を idle に戻す（`session-activity-bridge.ts`、
`console.ts` の `vp:console-ready`）。新しい lane の最初の送信では、溜めた prompt を送った直後に
この通知が来る。そこで **turn の途中に来た変更は保留し、`TurnCompleted` の直前に 1 回だけ出す**
（当時は `AcpState::note_commands` / `take_deferred_init`。2026-11-20 からは共有 host が同じ保留を持つ。
一覧が変わらなくても出し直す点が違う → §8.3）。実機の E2E で、event の並びが
SessionInit → MessageChunk → SessionInit（保留分）→ TurnCompleted になることを確かめた。

### 6.4 画像

`promptCapabilities.image: true` に合わせ、`EngineKind::image_capable` に agy を入れた。prompt は
text の後ろに ACP の image block `{type: "image", mimeType, data}` を並べる。VP は画像を保存しない
（`docs/spec/chat-image-input.md` の規律のまま）。

**実機で確認済み**（2026-11-17、Gemini 3.8 Flash）: 8×8 の赤 PNG を添えて色を聞くと `"red"` と答えた。

- agy の**使用枠は model ごとに別**だった。既定の Gemini 4 Argon は枠切れ（`Individual quota reached …`。
  枠切れの文は `agent_message_chunk` で届き、prompt の応答は `end_turn` — error にはならない）、Flash は応答した
- 実機 E2E の model は `VP_AGY_E2E_MODEL` で選べる（registry の意図と同じ経路 = spawn 後の当て直しで
  切り替わり、終わるまで prompt を待たせる。その経路の確認も兼ねる）:
  `VP_AGY_E2E_MODEL=gemini-3.8-flash cargo test -p vantage-point --lib -- e2e_real_agy_image_prompt e2e_real_agy_acp_turn_roundtrip --ignored`

設定まわりは `e2e_real_agy_config_set_and_reapply`（prompt を送らない）で実機の agy に当ててある:
切替 → 不正値の失敗 → model と thought_level の切替 → 別プロセスの load で 2 軸とも当て直される。

> 上の 3 本（`e2e_real_agy_image_prompt` / `e2e_real_agy_acp_turn_roundtrip` /
> `e2e_real_agy_config_set_and_reapply`）と grok の `e2e_real_grok_acp_turn_roundtrip` の計 4 本は、
> 手書きの host と一緒に 2026-11-20 に消えた。agy の場面は
> 共有 crate の側の実機 E2E（`vendor/agent-chat/crates/acp/tests/agy_e2e.rs` — 新規 → load →
> 立て直し / 中断 / tool / 設定と画像）が持つ。VP の側には §8.6 の実機 E2E を新しく足した（engine ごとに 2 本 + agy に 1 本、計 7 本）。

## 7. 実機で見る手順（dev build）

1. agy の lane を作り、chat を開いて 1 往復する
2. 入力欄の下に Model / Thinking Level / Mode の select が出る。Thinking Level を替える → 表示が替わる
3. Model を替える → Thinking Level の候補が model に合わせて変わるか（Orchestrator / GPT-OSS では
   Thinking Level の select が消える）
4. chat ⇄ console を行き来する / daemon を再起動する → 選んだ値が戻っているか（当て直し）
5. 画像を貼って送る（Argon の枠が切れていたら Model を Gemini 3.8 Flash に替えてから）
6. 新しい lane の最初の送信で、応答中のサイドバーが idle に戻らないか（§6.3）

## 8. host を共有 crate に切り替えた（2026-11-20、Stage 2）

task `mem_1ChDFn6LxUfPDFsqeXvcyr`。設計の正は agent-chat の `docs/design/01-acp-client-host.md`
（`vendor/agent-chat`、revision `9516b29`）。ここには VP の側で決めたことだけを書く。grok と opencode
も同じ host なので、同時に切り替えた（doc 43 §5 の「片方だけは作らない」）。

### 8.1 何が変わったか

| 面 | 2026-11-20 まで | 今 |
|---|---|---|
| 接続・要求と応答・順序 | VP の `acp_host.rs` が JSON-RPC を手で組む | 共有 crate `agent-chat-acp` の `AcpClientHost`（公式 SDK `agent-client-protocol`） |
| `session/update` の翻訳 | VP の `acp_translate.rs` | 共有 crate の `translate`（VP の code を移したもの）。`acp_translate.rs` は削除 |
| 設定面の解釈と当て直し | VP の `acp_config.rs` の純関数と `AcpState` | 共有 crate の `config` と host。VP の `acp_config.rs` は roster の wire の型だけ（ts-rs の export のため。crate の型から `From` で写す） |
| **履歴** | `session/load` の流れを捨て、VP の `replay_log` から戻す | `session/load` の流れを host が控えに持ち、pump が配る（§8.2）。`replay_log` は使わない |
| VP の `acp_host.rs` | host の本体（1948 行） | 注入だけの薄い adapter: engine の表（CLI の path・引数・名乗り）、identity env、registry への会話 id の書き込み、load の失敗の方針、permission の方針、設定の意図、stderr の log |

結果として、**console（TUI）で進めた分が chat の画面に出る**作りになった（今までは `replay_log` に
載らないので出なかった。mako が 2026-11-17 に実機で確認した症状）。出るのは、chat の engine が
立ち直って `session/load` する時 — 同じ session で chat → console → chat と切り替えると、console に
替えた時に chat の engine が畳まれ（`repo/lane/reconcile.rs`）、chat に戻った時に立ち直る。
**実機の GUI では未確認**（§8.6 の手順 1）。

### 8.2 履歴の配り方 — engine の出力と履歴は pump だけが流す

共有 host の `attach()` は「控え」と「その続きの受け口」を同じ lock の中で返す。控えに入った event は
受け口に出ず、控えに無い event は必ず受け口に出る。

VP は pump が engine の出力を topic に流している（同じ topic には、`vp now` の自己申告と、起動の失敗の
`Error` も別の経路から流れるが、会話の本文と履歴を流すのは pump だけ）。`conversation_replay` が横から控えを読んで topic に
流すと、控えを取ってから `ReplayStart` が届くまでの間に pump が流した event が、消えるか重なる。
そこで **配り直しも pump がやる**（`repo/conversation_pump.rs`、型は `conversation/replay_source.rs`）:

1. chat を開く（`conversation_demand_start`）→ `replay_once` は pump に「配り直して」と頼むだけ
2. pump が `attach()` を呼ぶ（会話の確定を待つ間も、続きの event は流し続ける）
3. pump が `ReplayStart` → `SessionInit` → 控え → `ReplayEnd { in_flight }` を流す
4. pump が受け口を `attach()` の返したものに差し替える

細部:

- 配送は別の task に預けて終わりまで待つ。pump は engine を畳む時に abort されるので、直接流すと
  `ReplayStart` の後で止められて `ReplayEnd` が出ないことがある（長い履歴では tokio が途中で譲らせる）
- pump が取りこぼした時（broadcast の lag）も、同じ口で控えから配り直す
- 溜まった依頼は 1 回の配り直しにまとめる（起動時に demand が 3 つ重なっても、全量を 3 回は配らない）
- 配り直しの後、turn の状態（idle の判定に使う）を控えの `in_flight` に合わせる。受け口を差し替える
  時に、控えに入らない event（`TurnCompleted` など）を古い受け口と一緒に落とすことがあるため
  （最後に読んでから控えを取るまでの間に出た分。daemon は multi-thread の runtime）
- **履歴を取れなかった時（会話を確定できなかった）と、engine を起動できなかった時は、`ReplayStart` を
  送らない** — GUI はあれを見て会話表示を消すので、出ている会話まで消してしまう（Codex の履歴の
  失敗と同じ規律）。理由の `Error` は、確定の失敗なら共有 host が自分で出し（pump は engine の出力と
  して流すだけで、同じ理由をもう 1 件足さない）、起動の失敗なら `replay_once` が出す
- 配り直した控えが「turn の最中ではない」と言うのに、進みの投影（sidebar の「作業中」）が作業中の
  ままなら、終端に合わせる（上の「turn の状態」と同じ理由。応答の時刻は書かないので、その turn の
  応答の時刻が 1 回抜けることがある）
- **engine が終了した後に chat を開き直した時は、終了した host を畳んで作り直す**
  （`ensure_chat_engine` が `ChatHost::exited` = 共有 host の `is_finished()` を見る。agent-chat 設計書 01
  「呼び手の規則」— 終了した host はもう使えない）。作り直した host の load で履歴が戻る。今までは `replay_log` から戻っていた場面
- 控えが上限で切られた時は、省いた旨の `Notice` を足す。GUI は届いた `notice` を帯として描く
  （`chat-model.ts` / `chatview.tsx`、creo `mem_1ChDPjq74fG87DYtSn3ns3`）。`replay_start`〜`replay_end`
  の中で届いた通知は会話の先頭に置き、次の `replay_start` で消す。外で届いた通知は会話の外に置き、
  利用者が閉じるまで残す。同文が内外で届いた時は、閉じるまで残す側に揃えて重複させない。
  受信区間は再同期ローダーとは独立して持つ。`error` や focus・watchdog によるローダー解除では
  区間を閉じず、`engine_exited` では閉じる（`replay_end` 未達でも次の接続へ持ち越さない）。
  状態は GUI の session 単位で、アプリを再生成した後の復元はしない。Codex の既存の省略帯は別のまま。
  **届かなかった通知は表示できない**。接続時の通知は控えに残らず、購読前や受け口の差替え境界で
  欠ける可能性がある。配送の保証は別 task（creo `mem_1ChEnsFzeLhCWybLFfH85B`）で扱う。
- `ChatHost::in_flight()` / `commit_seq()` は Claude の transcript replay だけが読むので、ACP は既定値

控えの上限は共有 crate の既定（1 MiB / 800 event / 1 件 32 KiB）のまま。今までの `replay_log` の
上限は 2 MB で、1 件ごとの上限は無かった。agent-chat の実測では、3.4 MB / 12 turn の会話が既定の
上限で 12 turn とも残った（1 件 32 KiB を超えた分の先頭が落ちる）。VP の側では測り直していない。

### 8.3 注入（手書きの host と同じにした所、違う所）

| 注入 | 値 | 手書きの host との関係 |
|---|---|---|
| load に失敗した時 | `LoadFallback::NewSession`（新規の会話にし、新しい id が registry を上書きする） | 同じ。共有 host は加えて `Notice` を 1 件出す |
| permission | 許可の option（`allow_once` → `allow_always`）、無ければ先頭の option | 同じ向き。違いは 2 つ: 許可の option が複数ある時に、並び順でなく kind で選ぶ。option が 1 つも無い時は取り消す（手書きの host は `optionId: null` の「選んだ」を返していた） |
| 会話 id の永続 | 会話が確定したら registry に書く | 書くのは同じ。保存に失敗した時は `Error` が出る（手書きの host は log の warn だけ）。保存に失敗すると次の再開で会話を失うので、表に出す |
| 設定の意図 | agy だけ（`AgySettings::config_pairs`）。会話中の切替が成功したら、host がその値を今の意図として覚える | 同じ（立て直しの後の当て直しが、起動の時の値でなく今の値になる点は新しい） |
| stderr | 1 行ずつ `tracing::warn!` | 同じ |
| 中断 | `session/cancel` を送り、待たせていた発話も捨てる | 同じ（共有 crate を VP に合わせて直した、agent-chat PR #6）。加えて、engine が中断に待ち切り（既定 3 秒）まで答えなければ、process を止めて host を終了し、`TurnCompleted` → `EngineExited` を出す（2026-11-24、agy が thinking のまま固まって停止が効かなかった件。agent-chat PR #9。手書きの host にも無かった） |

変わった所:

- **engine が終了した時の文**: 「`<engine>` が休眠しました。次の送信で再開します。」から、共有 host の
  文（「engine は終了しています: …」）に変わった。stderr の末尾が付くのは今までと同じで、取り方が
  「最後の 5 行」から「最後の 4096 bytes」になった。自己修復（`submit` が Err → 再 ensure → retry）は同じ
- **会話中に、host が出していない発話が engine から来た時**: `UserMessage` として流す（今までは
  翻訳器が捨てていた）。stdio の 1 接続では起きないはずの場面
- **結果まで入った `tool_call`**（load の流れ）: `ToolCall` と `ToolCallUpdate` の 2 つにする
- 設定の切替の応答が上限（15 秒）までに来なかった時: Err を返すのは同じ。`acp_config.error` には
  残らない（手書きの host は残していた）。遅れて届いた応答は、共有 host が設定面と意図に取り込む
  （手書きの host は捨てていた）
- **履歴が出るのは、engine が会話を確定した後**（実測で 1.5〜2 秒）。今までは `replay_log` を engine と
  無関係にすぐ流していた。idle で寝かされた後に開き直すたびに、この待ちが入る
- **engine を起動できない・会話を確定できない時は、過去の会話が出ない**（理由の `Error` だけ）。
  今までは、engine が立たなくても `replay_log` から出ていた
- **会話の確定に上限が付いた**（共有 host の `establish_timeout`、既定 30 秒。手書きの host に上限は
  無かった）。超えると host は終了する（load の失敗の方針 = 新規の会話、には入らない）。load が
  30 秒を超える会話があるかは測っていない
- **turn の最中に、待ちの発話がある状態で配り直すと**、控えは「今の turn の途中までの答え → 待ちの
  発話」の並びになり、その後に届く今の turn の続きは、待ちの発話の下に別の吹き出しとして出る
  （次の配り直しで正しい順に戻る）。GUI からの送信は turn が閉じてから送られるので、起きるのは
  wire の nudge などで発話が積まれた時に、chat を開いたり lag が起きたりした場合
- **log**: 共有 host の警告（load の失敗で新規に替えた、など）には repo と lane が付かない（engine の
  終了と stop の log には VP が付ける）。設定の当て直し・切替の失敗は log に出ず、roster の
  `acp_config.error` にだけ残る（手書きの host は warn も出していた）
- 細かい違い: slash command の一覧が同じでも `SessionInit` を出し直す（今までは変わった時だけ。turn の
  最中は終わりまで保留するのは同じ）/ `SessionInit` が出るのが設定の当て直しの後になった / 当て直しに
  失敗した時の文から「（選び直すと解消します）」が消えた / 会話の確定の前の設定切替が、すぐ Err を
  返す代わりに確定を待つ / engine が終了した後の `interrupt` が Err を返す / engine の終了後は `pid` が None

共有 host の側で直してもらったもの（VP の自己レビューで見つけ、agent-chat に頼んだ。どれも
agent-chat の側で落ちる test を先に書いて確かめてある、PR #7 → `8ec120e`、PR #8 → `9516b29`）:

- **受け取ってまだ送っていない発話も、控えの末尾に入れる**（PR #8）。直す前は、会話の確定の前
  （engine が立ち上がる 1.5〜2 秒ほどの間）に送った発話が控えに無く、配り直しの `ReplayStart` が
  GUI の仮の吹き出しを消して、発話が画面から消えていた（答えの本文は前の答えの吹き出しに
  つながって出た）。待ちの発話がある間は `in_flight` が true（これから turn が走る）。VP の側は
  `prompt_sent_right_after_opening_survives_the_redelivery`（adapter + pump + 偽の agent。
  `8ec120e` では赤）と、実機の agy（設定の意図あり）で確かめた
- **`stop()` は、会話の確定や設定の当て直しを待っている最中でも、すぐに process を止める**。先に
  積んであった発話は送らない。直す前は、確定が済むまで（上限 30 秒 + 15 秒）process が生き、
  止めたはずの engine に prompt を送ってから止めていた（chat を開いた直後に mode や engine を
  切り替えると、同じ会話 id で process が 2 つ立ち得た）
- **engine の終了を見た時点で、`submit` は Err を返す**（VP の自己修復に入る）。直す前は、stderr の
  読み切りが済むまで（最大 1 秒）Ok を返して、発話を捨てていた
- **会話を確定できなかった時は、理由を `Error` で出してから `EngineExited` を出す**（待っていた
  発話があれば件数も）。engine が終了して、送られなかった発話があった時も `Error` が出る。
  `EngineExited` の文は GUI に出ない（「休眠」とだけ出る）ので、VP はその文を daemon の log にも出す
- `is_finished()`: host が終了したかを待たずに読む口（`ChatHost::exited` の実体）

残る違い: 会話の確定の前に送って、すぐ中断した時は、発話は engine に送られてから中断される
（手書きの host は、その場で待ちを捨てていたので送らなかった）。「chat を開いて 2 秒ほどの間に送って、
すぐ止めた」時だけ起きる。

残る窓: turn の最中に engine が終了した時、送ってしまった発話（答えが来ないまま）は「送られなかった
発話」に数えない。`EngineExited` だけが出る（`TurnCompleted` は出ないことがある。VP の pump は
`EngineExited` で turn の状態を下ろす）。

### 8.4 `restart()` の口（呼び手は無い）と、切替の順

生きている engine が、他の書き手（console）が進めた分を知っているかは、engine による。engine ごとの
実測（試験用の会話。2 人目は headless の 1 turn）。**列ごとに出どころが違う**:

- agy: agent-chat の設計書 01 の実測（2026-11-18）。生きた process で 1 turn → 別 process で 1 turn →
  生きた方に戻る。2 回測って同じ結果
- grok / opencode: lane acp-stage2 の実測（2026-11-20）。生きた process で 2 turn → 別 process で
  1 turn → 生きた方に戻る。**1 回ずつ**

| 確かめたこと | agy 1.5.11 | grok 1.0.89 | opencode 2.3.0 |
|---|---|---|---|
| 生きた process に `session/load` をもう一度 | 2 人目の turn は流れてこない | 流れてくる | 流れてくる |
| 生きた process で「覚えた合言葉を全部挙げて」 | 2 人目の分を答えない | 2 人目の分を答えない | **全部答える** |
| その後、新しい process で load | **2 人目の turn が消えている** | 残っている | 残っている |

（grok の「答えない」は 1 回の測定で、「知らない」のか「model が挙げなかっただけ」かは切り分けていない。
opencode が知っている理由は「process が共有の background service につなぐ作りだから」と考えられるが、
確かめていない。）

共有 host の `restart()`（process を立て直して load し直す）を `ChatHost::restart_engine` として
通してある。**呼び手は無いまま**。VP は「同じ会話を 2 つの process が同時に持たない」で守る
（mako の裁定 2026-11-20 — console に切り替えたら chat の engine を止め、chat に戻ったら新しい
process が load で読み直す。creo `mem_1ChA3fZy2Kq7tb3qaLSmpe`）。生きたまま他の書き手に進められる
場面を作らないので、`restart()` を呼ぶ場面が VP の中には無い。

#### 切替の順（2026-11-21）

chat → console の切替は、**chat の engine を止めて、process の終了を確かめてから、console の slot を
立てる**（`repo/lane/reconcile.rs` の ①、doc 53 §12.5）。それまでは slot を立てた後に engine を
止めていた。engine の種類では分けない（claude / codex / vpcode も同じ順）。終了を確かめるのは、
同じ reconcile が止めた engine について（別の reconcile が並んで走った時の窓は doc 53 §12.5）。

実測（lane acp-stage2、2026-11-21、agy 1.5.13、試験用の会話、**各 1 回** — 1 行目だけ 2 回流し、
1 回目は console の発話が folder の信頼の確認に食われて turn が起きなかったので数えていない。VP の daemon は通さず、
process の段で同じ段取りを再現した: `agy acp` で turn 1 を終える → login shell の pty を立てて 0.8 秒後に
`agy --conversation '<id>' || agy` を流し込む → console で 1 turn → console を畳む → 新しい
`agy acp` で load して数える）:

| 順 | chat 側の様子 | load の後に残った発話（turn 1 / chat の turn 2 / console の turn） |
|---|---|---|
| 以前の順（流し込んだ直後に kill、終了は待たない） | idle | 残る / — / 残る |
| 今の順（kill → 終了を確かめる → shell を立てる） | idle | 残る / — / 残る |
| 以前の順 | turn 2 の答えが流れている最中 | 残る / 残る（答えは途中まで） / 残る |
| 今の順 | turn 2 の答えが流れている最中 | 残る / 残る（答えは途中まで） / 残る |
| 重なりを 5 秒に広げた（VP の順ではない。console が読み込んだ後に kill） | turn 2 の最中 | 残る / 残る（答えは途中まで） / 残る |

- **どの順でも会話は欠けなかった**。順の直しは、実測で見つけた欠けを塞いだものではなく、原則に
  合わせたもの
- 以前の順でも、重なりは短かった: slot の spawn の 800ms は login shell が落ちないかを見る待ちで、
  command を流し込むのはその後。engine を止めるのは流し込んだ直後なので、console の agy が
  起動する頃には chat の process はもう居ない。重なりが伸びるのは、1 回の reconcile で slot を
  2 枚以上立てる時（後の slot の 800ms の間、先に流し込んだ agy と engine が並ぶ）
- kill から終了までは 3.5 ms と 8.8 ms（2 回）
- turn の最中に切り替えると、その turn の答えは途中で切れる（発話と、そこまでの答えは残る）。
  これは順に依らない
- §8.4 の表の「2 人目の turn が消える」は、生きた process が**他の書き手の後にもう 1 turn 送った**時の
  もの。止められた process は書かないので、上の 5 通りでは起きない
- 測っていないこと: VP の daemon を通した切替、grok / opencode / claude / codex / vpcode、
  tool の実行の最中の切替、繰り返した時のばらつき

### 8.5 共有 crate の log と、`serde_json` の `preserve_order`

host を共有 crate に替えた時に、host の外で効いた 2 つ。

- **log の target**: 共有 host の警告は target `agent_chat_acp` で出る（`session/load` の失敗で新規の
  会話に替えた、未対応の要求を断った、など）。daemon の log の filter は `vantage_point=…` しか
  持たなかったので、何もしないと log から消える（EnvFilter は、合う directive の無い target を出さない）。
  filter に `agent_chat_acp` を足した（`cli::vp_log_directive`、既定・`VP_LOG`・`VANTAGE_DEBUG`・
  settings.kdl の全経路）
- **`preserve_order`**: 公式 SDK が `serde_json` のこの feature を有効にする。binary 全体で
  `serde_json::Value` の object の key が「辞書順」から「入れた順」になる（release は vp-app と vp-cli を
  1 回で build するので、vp-app にも付く）。実害があったのは ROTO の setup の hash
  （`roto_setup.rs` — `Value` を bytes にして hash にかけ、保存値と比べて「書き直すか」を決める。並びが
  変わると、同じ setup でも実機への書き込みが 1 回走る）。hash にかける前に key を辞書順に並べ直して
  止めた（`roto_setup::canonical`）。調べた範囲と見ていない範囲は切り替えの PR（#1271）に書いた

### 8.6 検証

- 偽の ACP agent（`conversation/acp_host/testing.rs` — SDK の `Channel::duplex()` の片側で生の
  JSON-RPC を返す。turn の中身をテストが 1 手ずつ進める）で、host の adapter と pump を通す
- 実機 E2E（`#[ignore]`）: 新規 → 送信 → engine を止める → 同じ会話 id で立て直す → 履歴が engine
  から戻る。3 engine に 2 本ずつ（答えるだけの turn / file を 1 つ作らせる turn）

```sh
VP_AGY_E2E_MODEL=gemini-3.8-flash cargo test -p vantage-point --lib e2e_real_agy -- --ignored --nocapture --test-threads=1
cargo test -p vantage-point --lib e2e_real_grok -- --ignored --nocapture --test-threads=1
VP_OPENCODE_E2E_MODEL=opencode/big-pickle cargo test -p vantage-point --lib e2e_real_opencode -- --ignored --nocapture --test-threads=1
```

agy には、立て直した直後（会話の確定の前）に送った発話が控えの末尾に入ることを見る 1 本もある
（`e2e_real_agy_prompt_right_after_respawn_is_in_history`）。

2026-11-20 に回した結果（agy 1.5.11 / grok 1.0.89 / opencode 2.3.0。revision `6e93984`・`8ec120e`・
`9516b29` で 1 回ずつ）: 6 本とも通過。
立て直しで pid が替わり、発話と答えが控えに戻った。tool を使う turn では、3 つとも控えに `ToolCall` 1 件と
`ToolCallUpdate` 1 件が入った（load の流れの形は engine で違う — agy / grok は結果まで入った `tool_call`
1 件、opencode は `tool_call`（pending）+ `tool_call_update` の 2 段 — が、控えでは同じ 1 組になる）。設定面の軸は agy = model / thought_level / mode、
grok = model / reasoning_effort、opencode = model / mode（`opencode/big-pickle` の時。既定の model
`lmstudio/…` の時は model / effort / mode の 3 軸 — 軸の数は model による）。

実機の GUI で見る手順（未確認）:

1. agy の lane で chat を開いて 1 往復 → console に切り替えて 1 往復 → chat に戻る。**console の分が
   chat に出るか**
2. chat を開いたまま daemon を再起動する → 履歴が戻るか（tool の結果、thinking も）
3. turn の最中に別の lane へ行って戻る → 途中までの本文が欠けず、続きが重ならないか
4. agy の設定の切替（Model / Thinking Level / Mode）と、画像つきの送信
5. grok と opencode で 1 往復ずつ、開き直して履歴が戻るか
6. 長い会話（tool の結果が大きいもの）を開く → 省いた旨の表示が出るか、出方は妥当か


## 9. Status log — 構造化質問・初回 command・SDK 5.6.1（2026-11-28）

Spec `mem_1ChUb85e8Zxt8vYkyUonFe` / Todo `mem_1ChUb9syhgm8EsWKkcr5c8`。共有 crate は agent-chat #12
（`e42a9ba`）と follow-up #13（`8e9235c`）・#14（`c7ea200`）・#15（`075d98c`）、設計の正本は agent-chat の `docs/design/01-acp-client-host.md`。ここには VP 側の接続だけを書く。

- **構造化質問（elicitation）**: engine の `elicitation/create`（`mode: "form"`）を共有 host が
  `ConversationEvent::Question` に写す。GUI は claude の AskUserQuestion と同じ PromptCard で描き、回答は
  `conversation_respond` → `LanePool::respond_permission_chat` → `ChatHost::respond_permission` →
  `AcpAgentHost::respond_permission` と戻る。これまで ACP の 4 engine（grok / opencode / agy / muse）は
  ここで「対話承認を持たない」と Err にしていた。
  - `PermissionDecision::Allow { answers }` → `accept` + content（回答 map を共有 host が form の
    property 名へ戻す）。`Deny { message }` → `cancel`。ACP の elicitation に拒否理由の欄は無いので
    `message` は engine に届かない
  - URL mode と未対応の型は共有 host が invalid_params で断る。質問は履歴に残さない（制御面）
  - tool の承認（`session/request_permission`）は従来どおり host の政策 `auto_allow` が答え、PromptCard
    には来ない。`set_permission_mode` は ACP engine では引き続き Err
  - **答える前に打ち切られた質問**: 共有 host は中断・turn の終わり・接続を畳む時（停止・立て直し・
    engine の終了）に、残っている質問へ `cancel` を返し、id ごとに `PermissionCancelled` を出す
    （agent-chat #14 / #15）。GUI（`chat-model.ts`）はその id のカードを「回答の前に打ち切られました」
    として閉じる。`engine_exited` でも未回答のカードを全部閉じる（process が終われば答え先が無い）。
    - ⚠️ VP が engine を畳む時（`ChatEngineSlot` の Drop。例: console への切替、表示中でない lane の
      idle sweep、lane の restart、session の ✕）は `host.stop()` の直後に pump を abort するので、この event は GUI に届かない。カードは
      次に会話を開いて replay で描き直すまで残る（claude のカードも同じ、以前からの挙動）
    - ⚠️ turn の終わり（`turn_completed` / `error`）だけでは閉じない。VP の claude host は承認待ちを
      turn の終わりで捨てず、stdout の EOF でだけ空にする（`conversation/host.rs:529`）ので、turn を
      またいで答えを待つ承認がありうる（background subagent の承認。CLI の挙動としては実測していない）。
      santa round 2 で「turn の終わりで一律に閉じる」案を退けた理由
    - Question / PermissionRequest は保存されない（claude は replay log の `tap_event`、ACP は host の
      控えに入れない）ので、復元で過去のカードを偽って閉じることも無い
    それでも届かなかった回答（Err）では、`respond_permission_chat` が**自分で立てた** `turn_active` だけを
    下ろす（立てたままだと idle sweep から外れる。元が true なら、pump が turn の終わりで下ろした値を
    上書きしないよう触らない）
- **初回 slash command**: `initialize` / `session/new` / `session/load` の応答（`_meta.availableCommands`
  を含む）と、`session/new` 直後の `available_commands_update` を、最初の `SessionInit.slash_commands`
  に載せる（新規 session で command がまだ無ければ合計 50 ms まで待つ）。§6.3 の「turn の終わりに
  回す」更新はそのまま
- **SDK 5.6.1**: `agent-client-protocol` 5.3 → 5.6.1。`initialize` で client_info と capabilities
  （`elicitation.form` / `session.notices` / `session.compaction` / `plan`）を名乗る。`auth.terminal` は
  起動導線が無いので false。`notice` / `compaction_update` は `Notice`、`plan_update` / `plan_removed`
  は `Plan` に写す。config の `category` を保持する。tool の表示名はこれまでどおり `title` が先で、
  programmatic な `name` は `title` が無い時だけ使う（agent-chat #13。`name` を先にすると agy の now-line
  が `ls` → `run_command` に痩せる）
- **configId の落とし穴**: SDK の v1 型は `configOptions[*].id` 必須で、配列は `VecSkipError`。v2 形の
  `configId` / `groupId` で返す engine だと、設定の軸が**エラー無しで 0 件**になる。共有 host が応答の
  dispatch（型に通す前）で `id` / `group` を補う（`config::normalize_v1_config_options`）

検証: `conversation::acp_host::tests::elicitation_reaches_question_and_answer_returns_to_engine`
（偽の agent で agy = Allow / grok = Deny を ChatHost 経由で往復させ、turn の完了と使用済み id の Err
まで見る）、`repo::lane::pool::tests::failed_respond_restores_turn_active`、`chatview.test.ts` の
打ち切りの 5 本（`permission_cancelled` / `turn_completed` / `error` / `engine_exited` / 回答済み）。共有 crate 側は `tests/elicitation.rs` / `stabilized.rs` / `fake_agent.rs`。

**未確認（実機）**: 実 CLI（agy / grok）が `elicitation/create` を実際に送る場面と、その時の PromptCard の
見え方・回答後に turn が続くこと。手順: agy の lane で chat を開き、engine に選択を求める依頼
（例「赤と青のどちらで作るか私に聞いてから進めて」）を送る → PromptCard が出るか → 選んで turn が続くか。
engine が elicitation を使わず本文で聞き返すだけなら、この経路はまだ通らない。

## 10. Status log — turn 中の送信 2 択（Steer / Queue）（2026-11-28）

Spec `mem_1ChV1bW7aVhKf6j5fVqd52` / Todo `mem_1ChV1bq3MjjazR9J8LH1qG`。共有 crate は agent-chat #16（`bd4b192`）、設計の正本は
agent-chat の `docs/design/01-acp-client-host.md`（「steer」）。ここには VP 側の接続だけを書く。

mako の要望: Codex の chat と同じく、turn の最中（thinking / tool の実行中）に「今伝える」（Steer）と
「次に実行する」（Queue）を選べて、既定（Enter）は今伝える。

- **実測（2026-11-28、VP の lead）**: 1 本目の `session/prompt`（`sleep 3` の tool を実行中）の最中に
  2 本目を送った
  - agy 1.5.18（`agy acp --dangerously-skip-permissions`）: 2 本目を受けた瞬間に 1 本目が
    `stopReason: end_turn` で返る（agy の中では `Lease.Superseded`）。tool は中断されずに終わり、同じ turn
    の続きとして 2 本目の指示だけに答え、最後に 2 本目が `end_turn` で返る
  - grok 1.0.92（`grok agent --always-approve stdio`）: エラーにせず受理する。1 本目の答え → 1 本目の
    応答 → 2 本目の答え → 2 本目の応答、の順（engine の中で順に処理する）
- **共有 host（`HostOptions::steer`）**: true なら turn の最中の `submit` も待たずに `session/prompt` を
  送る。送って応答の返っていない prompt の数を数え、0 になった時だけ turn を閉じる（`TurnCompleted` は
  最後の 1 回だけ）。中断は 1 回の `session/cancel` で、走っている prompt が全部答えた時に閉じる。
  停止を押した後、engine が turn を閉じるまでに送った発話は steer せず、turn の終わりまで待って送る
  （中断の期限を後の prompt に背負わせないため）。途中の応答の失敗は `Error` でなく `Notice` で出す
  （GUI は `error` で停止ボタンを畳むので、turn が続いている間は出さない）
- **VP の注入（`acp_host.rs` の `host_options`）**: `steer = matches!(engine, Agy | Grok)`。opencode /
  muse は測っていないので false（従来どおり turn の終わりまで待って 1 件ずつ送る）
- **GUI（`chatview.tsx`）**: turn の最中の 2 択（今伝える / 次に実行する）を出す agent を
  `STEER_AGENTS = {claude, agy, grok}` にした（以前は claude だけ）。今伝える = Enter・強調ボタンで即
  `conversation:submit`（画像も運ぶ）。次に実行する = 従来の type-ahead（`pending` に貯め、
  `turn_completed` で送る。待っている間は「編集」で入力欄に戻せる）。backend の steer と GUI の
  `STEER_AGENTS` は対で、片方だけ足すと「今伝える」が turn の終わりまで待たされる
- **吹き出しの並び**: 送った時に user の吹き出しが末尾に入るので、その後に届く chunk は新しい assistant
  の吹き出しになる。grok は 1 本目の答えを言い切ってから 2 本目に答えるので、**1 本目の答えの残りと
  2 本目の答えが同じ吹き出しに続けて入る**（turn の途中に区切りの event が無い。turn は 1 つとして閉じる）。
  見え方が問題になったら、途中の応答で吹き出しを区切る event を足す（今はしていない）

検証: 共有 crate の `steer_sends_mid_turn_prompt_at_once_and_closes_the_turn_once`（偽の agent に agy の
Superseded を入れた）/ `steer_interrupt_closes_the_turn_after_every_prompt_answers`（2 本とも応答を待って
いる時の中断）/ `steer_waits_for_the_interrupted_turn_before_sending`（停止の後の発話）/
`steer_reports_a_failed_superseded_prompt_without_ending_the_turn`（途中の失敗は `Notice`）。
VP は `conversation::acp_host::tests::steer_is_enabled_only_for_engines_that_accept_it` /
`steer_engines_send_mid_turn_prompt_and_close_the_turn_once`（agy / grok は turn 中に 2 本目が届き、1 本目の
応答では閉じない。opencode は届かない）、webview の `acp-steer.test.ts`（agy / grok の Enter が即 submit、
次に実行するが turn の終わりに送る、opencode は貯める、吹き出しの並び）。

**未確認（実機）**: 実 CLI での見え方。手順: agy（と grok）の lane で chat を開き、時間のかかる依頼
（例「`sleep 5` してから hello と答えて」）を送る → 実行中に「代わりに bye と答えて」と入力して Enter →
すぐ送られ（入力欄が空になり user の吹き出しが出る）、agy は bye だけを答えて turn が 1 回で閉じるか。
同じ場面で「次に実行する」を押すと、turn の終わりに送られるか。合否は「送った発話が同じ turn の中で
扱われ、turn の終わり（停止ボタンが消える）が 1 回だけ」で見る（agy が前の依頼に触れるかどうかは問わない）。
grok は今伝えた後に停止も押す — 2 本が走っている時に `session/cancel` 1 回で両方が答えるかは未測定で、
答えなければ 3 秒で engine が止まり「engine が中断に答えないため止めました」が出る。実測した version
（`agy --version` / `grok --version`）も書き添える（このマシンの agy は 2026-11-28 の 17 時に 1.5.19 へ上がった）。

## 11. Status log — 題・使用量の途中経過・tier（2026-12-24）

Todo `mem_1Ci6437RRDetdHqQYvDsdR`、事前調査 `mem_1Ci63DVthAtf6kdCwBTuFA`。共有 host の設計の正本は
agent-chat の `docs/design/01-acp-client-host.md`（「使用量の途中経過」「会話の題と tier」）。

### 実測（agy 1.6.4、model は呼ばずに測った）

- `session/load` は、応答の**後**に `available_commands_update` → `usage_update` → `session_info_update` を
  1 件ずつ流す（3 つの会話で同じ）。`session/new` の後は前の 2 つだけ（`used: 0`）で、題は来ない
- 契約の tier は `session/new` / `session/load` の**応答**の `_meta.antigravity.tier` にある（どちらも同じ形）:
  `{"id": "g1-ultra-tier", "name": "Google AI Ultra", "upgradeUri": ""}`。`initialize` の
  `agentCapabilities._meta.antigravity` は `{"tier": true, "turnUsage": true, …}` で、能力の宣言だけ
- ACP の `/usage`（model を呼ばない）の `usage_update` に内訳は付かず、応答は `{"stopReason": "end_turn"}` だけ
- `turnUsage` の形は binary の struct tag から取った: `usage_update` の `_meta.antigravity.turnUsage` に
  `inputTokens` / `outputTokens` / `thoughtTokens` / `cachedReadTokens`（ほかに total と cachedWrite）。
  **実際の turn の通知は見ていない**

### VP の接続

| 届くもの | 通り道 | 行き先 |
|---|---|---|
| 題 | `HostOptions::on_session_title` → `session_registry::set_engine_title_in` | session の自動タイトル。変わったら `LanesProjectionChanged` で GUI へ |
| 使用量と内訳 | `ContextUsage` event（`HostOptions::live_usage`、ACP の全 engine で true） | `ChatState` → Context メーター。内訳は hover に、報告された項目だけ |
| tier | `HostOptions::on_session_meta` → `usage::passive::observe_agy_session_meta` | usage meter の plan / tier（[design 89](89-engine-usage-meter.md)） |

- **題を採用するのは agy だけ**。opencode も `session_info_update` を流すが、題の中身を確かめていない
- **人が付けた名前（`Manual`）は上書きしない**。自動タイトルの枠は local SLM の命名（話題追従）と共用で、
  後から来た方が入る。ただし agy は会話を開くたびに同じ題を送り直すので、最後に届いた題を
  （手動名で採用しなかった分も）`SessionEntry::engine_title` に残し、同じ題では話題追従の名前を巻き戻さない
  （無題に戻した時は採用する）。この欄の無い更新前からの session は、自動の名前が最初の 1 度だけ agy の題に替わる
- GUI への知らせは `emit_lane_update` ではなく、話題追従の命名と同じ通知口（`projection_notify`）。どちらも
  `server.rs` の同じ購読で `publish_lanes`（lane 一覧の再配信）になる。pool が通知口を agy の host に渡す
  1 行（`repo/lane/pool.rs`）は、実 CLI を起動する経路なのでテストで固定していない。外れた時は 5 秒ごとの
  再配信まで表示が遅れる
- **開き直し**: 使用量は履歴の控えに入らないので、`AcpReplaySource::attach` が最新の 1 件を履歴の末尾
  （`ReplayEnd` の直前）に足す
- `ContextUsage` は会話の中身ではない。GUI は `content_rev`（自動スクロール）も「応答中」も動かさない

**未確認（実機）**: 手順 — (1) agy の chat を開き直し、1 turn も送らないうちにメーターが出るか。
(2) tool を何度も使う依頼を送り、turn の途中で % が動くか。(3) turn の後にメーターへ hover して内訳が
出るか（出なければ `turnUsage` の形が上の推定と違う）。値が turn の累計として自然かも見る。
(4) 新しい会話で、最初の turn の後にタブと sidebar の名前が付くか。手で付けた名前が残るか。
(5) usage meter の agy の hover に `Google AI Ultra` 等が出るか（agy の chat を 1 度開いた後）。

## 12. Status log — 会話の分岐・身元の追記・追加の作業 root・会話ごとの MCP（2026-12-24）

Todo `mem_1Ci643BppxAnuEECunmb9X`。wire の形の実測表と共有 host の口の設計は、agent-chat の
`docs/design/01-acp-client-host.md`（「会話の分岐と、会話ごとの文脈」）が正本。ここには VP の接続と、
実測から決めたことを書く。

### 会話の分岐（Fork）

入口は daemon の repo method `conversation_session_fork`
（`{lane, session?, message_id?, target?: "session" | "lane", name?}`。`repo-proxy` の公開 schema には載せて
いない）。GUI は agy の chat にだけ、2 か所に操作を出す。押すと「新タブへ」「新 Sub-lane へ」が並ぶ。

- ヘッダの「Fork」: 最新の位置から
- 応答の見出しの右の「ここから Fork」: その応答を含む turn の直後から。同じ turn の応答はどれを選んでも
  同じ場所で分岐するので、**turn の最後の応答にだけ**出す。turn の最中は出さない。画面は発話ごとに turn を
  区切るので、途中で steer した turn では、前の応答から分岐しても steer の後まで写る可能性がある（未確認）

| 分岐先 | 手順 |
|---|---|
| 同じ lane の新しい session（`#N`） | 生きている host で `session/fork` → 会話 id と設定を持った session を **1 回の保存**で作る → 注視を移す |
| 新しい Sub-lane | worktree を作る（branch は `wip/<slug>`）→ **その中で起動した使い捨ての process** で `session/fork` → root session に会話 id と設定を記録 → lane を公開する |

- **Sub-lane へは、生きている process で分岐しない**。別の `cwd` への分岐を頼むと、元の会話と新しい会話の
  両方の prompt に、相手の worktree が作業 root として残る（実測。`session/close` でも、load し直しても消えない）。
  分岐先の agent が元の worktree を編集する事故につながる
- **Sub-lane へは、押した時点の最後の応答の id に固定して分岐する**。worktree の用意（fetch・submodule・
  post-setup）の間も元の chat には発言できる。「最新」のまま頼むと、その間の往復や、答えの途中の発話まで写る。
  id を指定した分岐は、応答の途中でも位置がずれない（実測）。最後の発話に本文の応答が無い時（途中で止めた等）は
  断り、前の応答の「ここから Fork」を案内する
- **会話 id を記録してから公開する**。逆だと、GUI が会話 id の無い session の engine を起こし、新規の会話で
  上書きし得る
- **新しい lane の台帳は作り直してから記録する**。`git worktree remove` で畳んだ lane の台帳は残るので、同じ
  名前で分岐すると、前の lane の root session が開いてしまう
- 分岐に失敗したら、作った worktree と lane を取り消す（`wip/<slug>` の branch は残る。自動の名前は、
  残った branch を避けて次の番号になる）
- 名前を省くと `<元の lane>-fork`、使われていれば `-fork-2` から。lead からは `chat-fork`
- 押した時に応答の途中の会話、console（tui）で開いている会話、agy 以外の会話は断る。止まっていた engine を
  起こしたら元の会話を開けず、新規の会話に替わっていた時も断る
- 分岐先の engine が、分岐した会話を load できなかった時は、ほかの agy の session と同じ扱いになる
  （新規の会話に替わり、chat に `Notice` が出る。§8.3）。元の会話は残っているので、もう一度分岐できる
- **写らないもの**: 元の worktree の未 commit の変更。Sub-lane の起点は通常の作成と同じ（`base-ref`）

応答の id は、共有 host の `MessageAnchor`（本文の前に 1 件）で届く。履歴の控えにも入るので、chat を
開き直しても「ここから Fork」が出る。

### 身元の追記（`systemPrompt.append`）

`acp_host.rs` の `identity_prompt`。repo / lane / session_key と wire の読み方だけの短い英文で、利用者の
発話には何も足さない。

agy は `session/new` で受けた文を会話に**保存**し、分岐した会話も引き継ぐ。`session/load` で渡した文は、
置き換えではなく**足される**。そのため、分岐した会話の prompt には元の lane の身元と今の身元の両方が載る。
文の中で「複数あれば環境変数 `VP_REPO` / `VP_LANE` / `VP_SESSION_KEY` が正」と断っておく（環境変数は
process ごとに渡すので、常に今の session を指す）。この更新より前からの会話には、load の分だけが載る。

### 追加の作業 root（`.vp.kdl` の `additional-directory`）

```kdl
additional-directory "../creo-ui"     // repo root からの相対
additional-directory "~/repos/other"  // home からも、絶対 path も書ける
```

本体の checkout の `.vp.kdl` を engine の起動のたびに読む（`lane::config::additional_directories`）。lane の
worktree からも同じ場所を指す。無い directory は warn を出して落とす（agy は無い path もエラーにせず、
作業 root として prompt に載せる）。ほかの path の項目と違って repo の外を指せるが、VP の agy は
`--dangerously-skip-permissions` で動いていて、触れる範囲がこれで広がるわけではない。

### 会話ごとの MCP

`session/new` と `session/load` に、`vp mcp`（daemon と同じ `vp`、身元は env）を `vantage-point` の名前で渡す。
agy の plugin が入っていない環境でも、VP の tool が使える。

⚠️ agy 用の vantage-point plugin が入っている環境では、**`vp mcp` が 2 つ動く**（plugin のものと、ここで渡した
もの。実測）。plugin 側は `vantage-point_vantage-point` という別の名前になり、衝突はしない。どちらも同じ身元で
同じ daemon につながる。1 つにするなら plugin 側から外す（この repo の外の判断）。

### 検証

- 偽の agent: `agy_session_carries_identity_directories_and_vp_mcp` /
  `conversation_session_fork_opens_the_branch_in_a_new_session`
- 本物の git repo と偽の分岐: `forked_sub_starts_from_the_branch_and_rolls_back_when_it_fails`
- 実機の agy（model は呼ばない）: agent-chat の `fork_in_place_and_into_another_directory`（`#[ignore]`）

**未確認（実機の GUI）**: 手順 — (1) agy の chat で 2 往復し、1 往復目の応答の「ここから Fork」→「新タブへ」。
`#N` が開いて注視が移り、1 往復目までの会話が出るか。元のタブが続けられるか。
(2) ヘッダの「Fork」→「新 Sub-lane へ」。知らせが出て、sidebar に `…-fork` の lane が増え、開くと会話が
続くか。「今の作業 directory は？」と聞いて新しい worktree だけを答えるか。
(3) 分岐したタブで「VP の lane と session_key は？」と聞き、分岐元ではなく今の値を答えるか。
(4) chat を閉じて開き直しても「ここから Fork」が出るか。(5) 狭い幅で、チップが見出しを崩さないか。

## 13. Status log — PDF・音声・動画の添付（2026-12-24）

Memory `mem_1Ci643GAmhXt1E4g72ZkJv`。wire の形と実測表の正本は、agent-chat の
`docs/design/01-acp-client-host.md`（「添付」）。ここには VP の接続と、実測から決めたことを書く。

### 実測から決めたこと（agy 1.6.4）

| 実測 | VP の扱い |
|---|---|
| 1 件は復号後 20 MiB まで、1 発話の合計は 30 MiB まで（画像も数える）。どちらも超えると `-32602` | 同じ値を roster で広告し、GUI と daemon の両方で送る前に見る。指示書にあった 24 MiB は agy に断られる |
| 知らない MIME は、エラーにならず黙って落ちる | 読めることを確かめた MIME だけを通す（`AttachmentSupport::agy`） |
| 音声は `audio` block、PDF と動画は `resource`（blob）で中身を読めた | 共有 host の `submit_with_attachments` が MIME で分ける |
| ファイル名（`uri`）は model に見えない | 発話に名前を足すことはしない。名前で指したい時は利用者が本文に書く |
| load し直した会話では、発話の text だけが戻る。添付の中身は会話に残っていて、続けて聞ける | 開き直した chat には「添付 N 件」の数だけが戻る（画像のサムネイルと同じ控え） |

### 流れ

1. daemon が session roster に `attachment_support`（`{media_types, max_bytes, max_total_bytes}`）を載せる。
   出すのは agy だけ（`EngineKind::attachment_support`）。ほかの engine は今までどおり画像だけ
2. GUI の「添付」ボタン・貼り付け・Composer へのドロップは、この広告だけを見て選ぶ（`chat/attachments.rs`）。
   engine の名前では分けない
3. **GUI はファイルの中身ではなく path を送る**（`conversation_submit` の `files: [{path, media_type}]`）。
   GUI と daemon の間の 1 message は 8 MiB まで（unison の `MAX_MESSAGE_SIZE`）で、base64 では運べない。
   画像は今までどおり `images` に中身を載せる（貼り付けた画像には path が無い）
4. daemon が送信の時に、種類・大きさ・合計を確かめて読む（`conversation/attachments.rs`）。1 つでも送れなければ
   発話ごと断り、GUI は本文と添付を入力欄へ戻せる
5. 動いている agy の `promptCapabilities` を見る。古い agy（1.5.9 は音声なし）なら、CLI の更新を促して断る。
   送ってから失敗すると engine の作り直しになり、走っている turn を巻き込むので、送る前に見る

VP はファイルを保存も複製もしない。読むのは送信の時なので、添付した後にファイルを書き換えると新しい中身が
送られ、消すと送信が失敗する。path は daemon の動いている Mac のもの。ほかの Mac や iPhone から
（Remote World）は、この口ではファイルを送れない。

### 知っておくこと

- **agy で Claude 系の model を選んでいると、音声は黙って落ちる**（実測。PDF と動画は読めた）。
  `promptCapabilities` は model によらず `audio: true` なので、VP は事前に見分けられない
- 画像は 1 枚 5 MiB のまま。画像は inline なので、合計が 8 MiB の message に収まらない枚数は送れない
  （この更新の前からの制約。`docs/spec/chat-image-input.md`）

- **読むのは daemon なので、macOS の保護フォルダ（Downloads / Desktop / Documents）のファイルは、GUI で選べても
  daemon に許可が無ければ読めない可能性がある（未確認）**。その時は発話ごと断り、理由を出す

- **既知の制約**: 添付した後、送信までにファイルが大きくなって合計 30 MiB を超えると、送信は断られる。その発話を
  「入力欄に戻す」と、入りきらない分が外れ、もう一度戻すことはできない。理由は画面に出て、元のファイルは変わらないので
  付け直せる
- 送れなかった発話に添付がある時、入力欄にも添付が残っていると戻せない（案内が出る。発話は残る）。以前は画像を
  10 枚まで合流させ、あふれた分は黙って消えていた。全 engine で同じ

### レビューの経緯（Santa、5 巡）

moody-blues は 5 巡とも PASS、codex（Sticky Fingers）は 5 巡とも FAIL（各巡 1〜2 件）で、上限の 5 巡で止めた。
4 巡目までの指摘は、範囲外にした 1 件（画像の貼り付けを UI スレッドで読む。以前からの経路で、1 枚 5 MiB まで）を除いて
直した。3 巡の後に前提を点検し、添付が Composer に入る 5 つの経路のうち、復元の 3 つが合計の検査を通っていなかったので、
入口を `add_attachments` の 1 つにまとめた。5 巡目に残った 1 件が上の「既知の制約」で、lead が受け入れた（2026-12-24）。

### 検証

- 偽の agent: `conversation_submit_reads_files_and_sends_them_as_acp_blocks` /
  `conversation_submit_refuses_bad_files_without_touching_the_engine`
- 実機の agy（model を呼ぶ）: agent-chat の `e2e_pdf_audio_and_video_attachments`（`#[ignore]`）

**未確認（実機の GUI）**: 手順 — (1) agy の chat で「添付」から PDF・mp3・mp4 を選び、チップに名前と大きさが出て、
送ると中身について答えるか。**ファイルは `~/Downloads` に置いて試す**（daemon が読めるか）。(2) Finder から Composer へドロップし、重ねている間に枠が光るか。Finder でコピーして
⌘V でも付くか。(3) 20 MB を超えるファイルと zip で、理由が入力欄の上に出るか。(4) 応答の途中の「今すぐ送信」と
「応答後に送信」で、添付が一緒に届くか。(5) 添付した後にファイルを消して送り、失敗の表示から本文と添付を戻せるか。
(6) codex / claude の chat ではボタンが「画像」のままで、PDF を断るか。

## 14. Status log — Artifact と Board・常駐ステップ・再開する subagent（2026-12-24）

### 実測から決めたこと（agy 1.6.4 まで）

- **Artifact の付帯情報は tool の引数に載る**。手元の transcript で、会話の置き場
  （`~/.gemini/antigravity-cli/brain/<会話 id>/`）の `scratch/` 以外へ書いた 12 回（`write_file` 6、`edit_file` 6）は、
  すべて引数に `ArtifactMetadata`（`Summary` / `RequestFeedback` / `UserFacing`）があった。同じ内容が
  `<file>.metadata.json`（`summary` / `requestFeedback` / `userFacing` / `updatedAt`、false の欄は省かれる）にも書かれる
- **閉じた子への `send_message` は同じ会話を動かす**。手元に 180 件。親の transcript に
  `Message sent to "<子の会話 id>".` の結果の行が残り、子に親の指示の `SYSTEM_MESSAGE` が届いて次の作業が始まる
- **`run_workflow` の子は、走っている間は見えない**。2 agent の workflow を 1 本だけ動かして採った。ACP に出るのは
  `tool_call`（`name` = `run_workflow`、`title` = `Run run_workflow`、`rawInput` = `Description` / `Script` /
  `WaitMsBeforeAsync`）と、`content` の無い `tool_call_update`（completed）の 2 つ。子の会話 id は、全部終わった後の
  親の transcript の行に `- [agent:self] Probe alpha: done (<id>): "alpha"` という log として並ぶだけ
- `update_steps` の状態は `pending` / `in_progress` / `done` / `skipped` / `failed` の 5 つ（transcript の 3155 回）

### Artifact のカードと Board（`crates/vp-app/src/chat/agy_artifacts.rs`）

- 終わった書き込みを timeline から集め、`userFacing` の `.md` / `.html` を、書いた所の直後にカードで出す。同じ path を
  何度書いても、カードは最後の書き込みの所に 1 枚。集めるのは引数だけを見る計算で、file を読まない
- `metadata.json` は UI スレッドの外で書き込みごとに 1 回読み、更新時刻と、引数に付帯情報が無い時の補完に使う
- **「Board で開く」** は、その Chat の lane の Board へ `markdown` / `html` で出す。Board の markdown / html の item は
  元の path を持てないので、title を `<相対 path> · <会話 id>` にして鍵を兼ねる。押すたびに `read_board` で
  同じ title・種別の item を探し、あれば `board_update`、無ければ `show`。鍵が Board の中にあるので、app を
  再起動しても増えない。会話 id を添えるのは、別の会話の同名 file（`plan.md`）を上書きしないため
- 出した後は `board_set_cursor` で cursor もその item へ動かす。Board は古い item を見ている間、新着に流されないので
  （`board_cursor_follow_and_freshness`）、`show` だけでは押した Artifact が表示されない
- **返事の導線**（`requestFeedback`）: カードに「確認待ち」を付け、「Board で開く」を主ボタンにする。自動では開かない
  （Board で見ているものを奪わない）。「承認して進める」は承認の文を送る。入力欄に書きかけや添付があれば混ぜて送らず、
  文を足すだけにする。「フィードバックを書く」は対象の path を入れてフォーカスする。その後にユーザーが何か発言したら
  返事は済んだとみなし、導線を消す。書き直されたら、また出す
- 読むのは `.gemini/antigravity-cli/brain/<会話 id>/` の下だけ。`..` と、symlink で外や別の会話へ抜ける
  path は、本文も `metadata.json` も断る。上限は本文 4 MiB、`metadata.json` 64 KiB

### 常駐ステップ（`crates/vp-app/src/chat/plan_checklist.rs`）

agy の `update_steps` と Claude の `TodoWrite` は、どちらも `ConversationEvent::Plan` で届く。語彙の違いは表示の側で畳む。

- 見出しは `完了/全件`。失敗・見送りがあれば件数を添える。畳んでいる間は、今のステップを同じ行に出す
- 見送りは取り消し線、失敗は赤。どちらも完了には数えないが、残りが無ければ計画は終わったものとして扱う
  （以前は見送りが 1 つでもあると、ピルが稼働中のままだった）

### 再開する subagent と workflow（共有 crate `agent-chat-acp`、`ec755e1`）

- `SubagentFollower` は閉じた子を控え、親の `Message sent to` を読んだら同じ `parent_tool_use_id` の task を running に
  戻して続きから読む。送った指示が子に届くまでは閉じない（1 回目の締めの 1 行を、2 回目の終わりと取り違えないため）。
  届かないまま 60 秒止まっていれば閉じる
- `run_workflow` は、tool の開始〜終了を `subagent_type` = `workflow` の task 1 つにする。log の行は人が読むための形なので
  解釈しない
- app 側の `SubagentDock` は変更なしで追従する（`chat/model.rs` のテストで固定）

### 知っておくこと

- Board の item を見分ける鍵は title（会話 id の全桁を含む）と種別だけ。人や別の agent が、まったく同じ title の item を
  手で作っていれば、それを更新する。完全に防ぐには、markdown / html の item が元の path を持つ必要がある（daemon の変更）
- `metadata.json` は 1 回読んで失敗したら読み直さない。引数に付帯情報があればカードは出るが、更新時刻は出ない
- `.html` の Artifact が読み込む外部の script（agy の雛形が使う gstatic の Tailwind）と、agy の色の変数は、Board の CSP と
  テーマには無い。Board では見た目が崩れることがある
- `WaitMsBeforeAsync`（上限 10 秒）を過ぎて background に回る workflow は測っていない。tool が先に終わるなら、Dock の
  表示もそこで終わる
- 前の接続で起動した子（load した会話の子）への `send_message` は追わない
- ACP の `write_file` の `rawInput` に `ArtifactMetadata` が載ることは、transcript の `args` と `run_workflow` の
  `rawInput` の形からの見立てで、wire では見ていない。載らなくても `metadata.json` の補完でカードは出る

## 15. Status log — 枠切れと未ログインの案内（2026-12-25）

agy の chat で送信が断られた時に、次に何をすればよいかを Composer の上に出す（`crates/vp-app/src/chat/agy_quota.rs`）。

### 実測から決めたこと（agy 1.6.4）

| 実測 | VP の扱い |
|---|---|
| 使用枠は 2 系統（`gemini-5h` / `gemini-weekly` と `3p-5h` / `3p-weekly`） | 選択中のモデルの系統を見て、もう一方へ切り替えるボタンを出す |
| モデルの候補は ACP の config options（`model`）で届く。session の `model_choices` は agy では空 | config options の候補から選ぶ。モデル名の表は持たない |
| 枠切れの文は `Individual quota reached. … Resets in 42m10s.`（会話の記録と log で確認）。ACP では応答の本文で届き、turn は普通に終わる（§6.4、agy 1.5.9 の実測。1.6.4 の ACP では測り直していない） | 応答の最後の行と chat のエラーの両方を、文言で見分ける。文を引用した行は数えない |
| 未ログインの `agy login --status` は exit 1 と `not signed in; run 'agy login' to sign in` | 同じ文言と `Authentication required` を chat のエラーから拾う（ACP でこの形で届くかは未確認）。GUI から `--status` は呼ばない |

### 出す条件

- **枠切れ**: 選択中のモデルの系統で、使用量が 100% の窓がある（リセットの時刻を過ぎた窓は数えない）か、直近の発話が枠切れで断られた時。
  もう一方の系統も切れていれば、ボタンは出さず、両方切れていることを伝える。使用量をまだ取れていない時は「残りは未確認」と添える
- **未ログイン**: 直近の発話への chat のエラーが、未ログインの文言の時。`agy login` をコピーするボタンを付ける

ボタンは Engine Control Strip の Model チップと同じ経路（`apply_engine_chip`）で model を変える。断られた発話は自動では送り直さない。

系統は model の id の頭（`gemini` / `claude` / `gpt`）で決める。当てはまらないモデルでは案内を出さず、切り替え先にも並べない。

断られた事実は、最初に見た時のモデルの系統と一緒に、系統ごとに覚える。切り替えても枠切れの文は会話に残るので、今のモデルで
判定すると切り替えた先が切れたように見えるため。使用量の表示が古い間や、まだ無い間に両方で断られた時も、先に断られた方を勧めない。

案内が消える時: 断られたことによる案内は、別の系統に切り替えるか、次の発話を送るか、断られた後に取り直した使用量で枠が残っていれば消える。
使用量が 100% であることによる案内は、別の系統に切り替えるか、リセットの時刻を過ぎるまで出続ける。

既知の制限: 覚えているのは app の起動中だけ。枠切れの文で終わっている会話を開き直すと、その時のモデルの系統の
枠切れに見え、使用量を取り直すまで（定期の取得は 10 分ごと）案内が出ることがある。また、系統は断られた文が届いた時のモデルで決めるので、
応答の途中でモデルを切り替えると、切り替えた先の枠切れとして扱うことがある。

### 検証

- 単体テスト: `chat::agy_quota::tests`（判定と文）

**未確認（実機の GUI）**: 手順 — (1) 使用枠を使い切った系統のモデルで、帯とボタンが出るか。(2) ボタンで Model チップの表示が変わり、
帯が消え、送り直すと返るか。(3) 枠切れの文が本文とエラーのどちらで届くか。(4) `agy logout` の後に送り、ログインの案内が出るか（断られた時の実際の文も確かめる）。
