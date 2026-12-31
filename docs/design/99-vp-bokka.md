# 99. 歩荷くん (`vp-bokka` / `Bokka Base`) — 常駐ローカル推論・役割管理・直置き荷揚げ

> **Status**: Active
> **Task**: `mem_1Ci2DSdA1nyBMKKUjmShmj` / `mem_1Ci2rYxzLAiSW61o1UQz6p` / `mem_1Ci2qfyCZpKQ8eNEXnoMT6`
> **対象**: `crates/vp-bokka/`、`crates/vantage-point/src/commands/bokka.rs`、`crates/vantage-point/src/repo/session_title_watcher.rs`、`crates/vantage-point/src/repo/session_title_ops.rs`、`crates/vp-app/src/ui/world_panel.rs`、`scripts/chains/session-title.luau`

## Abstract

歩荷くん（`vp-bokka` / `vp bokka`）とモデル常駐・保管拠点 **`Bokka Base`**（「山小屋」`~/.cache/vpcode/models/` + `~/.config/vp/bokka.kdl` + World 共有の常駐ローカル推論ランタイム `bokka-resident`）は、以下の 3 つの責務を担う：

1. **直置き荷揚げと台帳管理**: ローカル推論用の SLM / Embedding モデル（国産 **PLaMo-3** 世代・`pfnet/plamo-embedding-1b`・`pfnet/Qwen3-1.7B-pfn-qfin` 等）を Hugging Face Hub から `Bokka Base`（`~/.cache/vpcode/models/`）へ直置き荷揚げし、台帳（`.bokka.json`）で整合・更新を管理する。
2. **常駐ローカル推論（`bokka-resident`）と役割（`role`）**: `vp-daemon` 管理下（または単体 `vp bokka serve`）で loopback 専用の軽量ローカル推論サービスをウォーム待機させ、生モデル名ではなく「役割」（`セッションの命名`・`話題の変化を検知`）の ON/OFF で制御する。
3. **母語セッション命名（`session:title` Chain & watcher）**: Lead / Sub-lane（`flow handoff`・TUI・wire・GUI Chat）の会話を表示幅 44 以内（ASCII = 1、非 ASCII = 2）・体言止めの日本語タイトルへ自動命名・話題追従更新し、その航跡を `ChainStore`（`session:title`）へ記録する。会話は既定ではクラウドへ出さない（[命名の頭脳](#命名の頭脳brain)でクラウドを選んだ時を除く）。

`vpcode` 側は「`~/.cache/vpcode/models/` を mmap で読むだけ・ダウンロード機構を持たない」境界を守り、ネットワーク取得・認証・HTTP Range レジューム・SHA-256 検証・更新判定はすべて VP 側（`vp-bokka`）に隔離する。

## Architecture

```text
<vp_config_dir>/bokka.kdl          (または $VP_BOKKA_CONFIG)
   │  pin "<org>/<model>" [revision="…"]
   ▼
vp bokka (CLI) ──▶ crates/vp-bokka (GPUI / SurrealDB / candle 非依存)
                       │
                       ├─ GET /api/models/<org>/<model>[/revision/<rev>]?blobs=true
                       ├─ GET /<org>/<model>/resolve/<commit_sha>/<rel_path>
                       │      (Bearer $HF_TOKEN / Range: bytes=<offset>-)
                       ▼
~/.cache/vpcode/models/            (または $VP_BOKKA_MODELS_DIR)
   ├── pfnet__plamo-embedding-1b/  (symlink 層なしの直置き)
   │     ├── config.json
   │     ├── tokenizer.json
   │     ├── model.safetensors     (.part 経由・サイズ＆SHA-256 検証後に rename)
   │     └── .bokka.json           (全ファイル揃った後に atomic write)
   └── Qwen3-0.6B/                 (既存の非管理ディレクトリ: ls で managed=false、壊さない)
```

### 環境変数と解決順序

| 用途 | 優先環境変数 | 既定値 |
|---|---|---|
| 設定ファイル | `VP_BOKKA_CONFIG` | `vp_paths::vp_config_dir().join("bokka.kdl")`（`VP_PROFILE=dev` 分離を継承） |
| Bokka Base（山小屋）ルート | `VP_BOKKA_MODELS_DIR` | `<home>/.cache/vpcode/models`（macOS / Linux / Windows 共通） |
| HF ベース URL | `VP_BOKKA_HF_BASE_URL` | `https://huggingface.co` |
| HF 認証トークン | `HF_TOKEN` → `HUGGING_FACE_HUB_TOKEN` | なし |
| 推論エンドポイント明示上書き | `VP_BOKKA_INFER_URL` | なし（loopback のみ許可。未指定時は常駐 → `:1234` の順で解決） |
| 常駐 `llama-server` ポート | `VP_BOKKA_RESIDENT_PORT` | `39281`（`127.0.0.1` 専用） |
| 常駐アイドル TTL（秒） | `VP_BOKKA_IDLE_TTL_SECS` | `0`（常時ウォーム常駐。正の値なら最終推論からの経過秒数で自動アンロード） |
| 常駐 supervisor 有効化 | `VP_BOKKA_RESIDENT` | `on`（`0` / `false` / `off` / `no` で無効化） |
| 常駐用 GGUF 明示パス | `VP_BOKKA_GGUF` → `bokka.kdl` の `resident gguf="..."` | なし（未指定時は `~/.lmstudio/models` と `Bokka Base` を探索） |
| `llama-server` バイナリパス | `VP_BOKKA_LLAMA_SERVER` | `/opt/homebrew/bin/llama-server` → `/usr/local/bin/llama-server` → `PATH` |

## Data Model

### `bokka.kdl`（pin 設定・役割 `role`・常駐 `resident`）

```kdl
pin "pfnet/plamo-embedding-1b"
pin "pfnet/plamo-3-0.8b-fin-instruct"
pin "pfnet/plamo-3-translate-2b"
pin "pfnet/Qwen3-1.7B-pfn-qfin"

role "session-naming" enabled=#true
role "topic-shift" enabled=#true

// 任意: 常駐 llama-server で優先する .gguf の絶対パス（VP_BOKKA_GGUF があれば env が優先）
// supervisor が管理する llama-server は変更・削除で入れ替える（構文エラー時は維持。
// 孤児プロセスを Existing(Resident) として拾った場合は、対象プロセス停止後か次回起動時に反映）
resident gguf="/path/to/sarashina2.2-3b-instruct-v0.1-Q4_K_M.gguf"
```

- **役割（`BokkaRole`）**:
  - `session-naming`（表示名: **`セッションの命名`**）: 会話から 15 文字以内・体言止めの日本語セッション名を付ける。
  - `topic-shift`（表示名: **`話題の変化を検知`**）: ブランチ段の遷移や会話トピックの変化を検知して自動改名する（`session-naming` が ON のときのみ実効 ON）。
  - `role` ノードが未記載の場合は既定で両方 ON。`vp bokka init` は既存の `role` 設定を失わずに既定 pin を補完する。

#### 命名の頭脳（`brain`）

```kdl
role "session-naming" enabled=#true brain="haiku"   // "local"（既定） | "haiku" | "hydrogen"
```

| `brain` | 呼び先 | 会話の行き先 |
|---|---|---|
| `local`（省略・未知の値・壊れたファイルも同じ） | 常駐ローカル推論（loopback のみ） | machine の外へ出ない |
| `haiku` | `claude --model haiku` | Anthropic へ送る |
| `hydrogen` | `agy --model gemini-4-hydrogen-low` | Google へ送る |

- クラウドは明示した時だけ。`vp bokka role session-naming --brain <値>` か World の `Session Title` 画面で選ぶ。`local` はファイルに書かない。
- 呼び出しは `vp_bokka::frontier::run_frontier_turn`（[育つ常駐 Bokka](#育つ常駐-bokkaphase-1) と同じ、空の cwd・ツール遮断の 1 ターン）。上限は命名 1 回（再試行込み）で 25 秒。
- 送る会話は命名窓（直近ターンの切り抜き。`flow handoff` では `task_spec` の先頭部分）だけ。現在のタイトルは送らない。
- 失敗・期限切れ・未ログインではその回の命名を見送る。同じ会話の再送も、ローカルへの切り替えもしない。
- 日本語を含まない応答の 1 回だけの再試行は、クラウドでも行う（会話は 2 回送られる）。
- 頭脳は命名の開始時に 1 回読むので、切り替えは次の命名から効く（実行中の命名は元の頭脳のまま）。話題の検知（embedding）は頭脳に依らずローカル。
- 送信先は、自動命名では航跡の step の本文に、`vp lane rename --auto`（Chain `session:title` の infer 段を含む）では成功時の出力の結果の行の前に出る（失敗時はエラー文に頭脳の名前が入る場合がある）。
- `hydrogen`（`agy`）は送った会話を `agy` 自身の履歴（`~/.gemini`）にも残す。`haiku` は `--no-session-persistence` で呼ぶ。
- GUI の状態表示は、クラウドの CLI が入っているか・ログイン済みかを確かめない。失敗は命名の見送りとして現れる。

- `vp bokka init` は既定の 4 モデルを書き出す。既存ファイルがある場合は `--force` 無しで上書きしない。
- `vp bokka check --all` は `PFNET_CATALOG`（既定 4 モデル + `pfnet/plamo-2-translate`）と pin 済みモデルの和集合を重複なく確認する。
- 書き込みはすべて一時ファイル + `sync_all` + `rename` の atomic write。

### `.bokka.json`（台帳マニフェスト）

同期対象ファイルがすべて検証済みで配置された後にのみ、`<models_dir>/<org>__<model>/.bokka.json` を atomic write する。

```json
{
  "schema_version": 1,
  "repo_id": "pfnet/plamo-embedding-1b",
  "revision": "main",
  "commit_sha": "0123456789abcdef...",
  "total_bytes": 123456789,
  "synced_at": "2026-12-15T05:00:00Z",
  "files": [
    { "path": "config.json", "size": 512, "sha256": "..." }
  ]
}
```

### `check` ステータス

`up_to_date` / `update_available` / `not_installed` / `gated_locked` / `error` の 5 値。
HTTP 401 / 403 の場合はモデルページ URL と `HF_TOKEN`（または `HUGGING_FACE_HUB_TOKEN`）設定案内を添えて `gated_locked`（`pull` / `sync` 時は `BokkaError::GatedOrUnauthorized`）を返す。

## ダウンロード・レジューム・整合検証

1. メタデータ API から確定した `commit_sha` を取得し、ファイル取得は `/resolve/<commit_sha>/<rel_path>` で固定スナップショットから引く（荷揚げ中のリモート更新によるファイル混在を防ぐ）。
2. 既存ファイルがすでに期待サイズ・期待 SHA-256（非 LFS ファイルは同一 `commit_sha` かつ前回台帳の SHA-256）と一致していれば転送をスキップする。
3. 未取得・更新ファイルは `<dest>.part` へストリーミング書き込みする。
   - 既存 `.part` が期待サイズ未満なら `Range: bytes=<offset>-` を送信する。
   - `206 Partial Content`: `Content-Range` の開始オフセットが `<offset>` と一致することを検証し、追記する。不一致なら `InvalidRangeResponse` で失敗させる。
   - `200 OK`: サーバが Range を無視した場合として `.part` を先頭から切り詰め書き直す。
   - `416 Range Not Satisfiable`: `.part` を破棄して Range 無しで 1 回だけ再試行する。
4. 完了後、`.part` を先頭から全バイト読み直してサイズと SHA-256 を検証する（レジューム分も含めて完全一致を保証）。不一致なら `.part` を削除し、本名への rename も `.bokka.json` 更新も行わない。
5. 旧コミットの台帳に載っていたが新コミットから消えた管理ファイルは、新ファイル配置後に安全に掃除する。

## セキュリティと安全性（Path Jail）

- `repo_id`: `<org>/<model>` 形式のみ許可（各セグメント `[A-Za-z0-9._-]`、最大 128 文字、`..`・`.`・先頭 `.`・`\`・NUL・空白を拒否）。
- `rfilename`: リモート API の返すパスを `classify_sibling_path` で 3 分類する。
  - `Unsafe`: `..`、絶対パス、Windows ドライブ指定、`\`、NUL、空セグメント → 即エラー拒否。
  - `Skip`: 隠しファイル／隠しディレクトリ（`.gitattributes`, `.gitignore`, `.huggingface/`, `.bokka.json`）、`*.part`、`README*`、`LICENSE*`、`NOTICE*`、`*.md`、画像・動画・PDF → 安全にスキップ。
  - `Include`: 推論に必要なモデルファイル（`config.json`, `tokenizer.*`, `*.safetensors`, `1_Pooling/...` 等）。
- 書き込み先解決（`resolve_jailed_dest`）と削除（`remove_model`）は `dunce::canonicalize` と `symlink_metadata` で symlink 経由の脱出を拒否する。
- `rm` は `models_dir` 直下の実ディレクトリ限定。`.bokka.json` の無い非管理ディレクトリ（例: 既存の `Qwen3-0.6B`）は既定で削除を拒否し、`--force` 明示時のみ許可する。

## CLI サーフェス（`vp bokka`）

| コマンド | 動作 |
|---|---|
| `vp bokka init [--force] [--json]` | 既定 4 モデルの `bokka.kdl` を生成 |
| `vp bokka check [--all] [--json]` | pin 済み（`--all` で `pfnet` カタログ含む）の更新・取得状態を確認 |
| `vp bokka pin <REPO_ID> [--revision <REV>] [--json]` | `bokka.kdl` に pin 追加／revision 更新 |
| `vp bokka unpin <REPO_ID> [--json]` | `bokka.kdl` から pin 解除 |
| `vp bokka sync [--dry-run] [--json]` | pin 済み全モデルを Bokka Base へ同期 |
| `vp bokka pull <REPO_ID> [--revision <REV>] [--dry-run] [--json]` | 単一モデルを Bokka Base へ荷揚げ |
| `vp bokka ls [--json]` | Bokka Base のモデル一覧（管理対象・非管理対象とも） |
| `vp bokka rm <REPO_ID> [--force] [--json]` | モデルディレクトリ削除（非管理は `--force` 必須） |
| `vp bokka status [--json]` | 常駐ローカル推論の状態・レイテンシ・ロード済みモデル・役割・モデル一覧と「次の一手」を診断 |
| `vp bokka serve` | daemon 不在時に手元で常駐ローカル推論 supervisor を回す（他 supervisor 稼働時は二重起動を拒否） |
| `vp bokka role [<ID>] [on\|off] [--brain local\|haiku\|hydrogen] [--json]` | 役割（`session-naming` / `topic-shift`）の一覧・切り替えと、命名の[頭脳](#命名の頭脳brain) |

## 常駐ローカル推論（`bokka-resident`）

- **起動主体と単一所有ロック**: `vp-daemon`（`ActorRegistry` の `bokka-resident` Machine タスク）が `vp_bokka::resident::supervisor::run` を常駐実行する。`<vp_state_dir>/bokka/supervisor.lock` の OS ファイルロックにより単一 supervisor を保証し、`vp bokka serve` 稼働中に `vp-daemon` が起動した場合は `vp-daemon` 側がロック取得まで状態ファイルや子プロセスに触れず待機し、`serve` 終了後に引き継ぐ（逆方向の `vp bokka serve` 二重起動はロック競合時点で即エラー終了）。ロック保持中の supervisor 停止時は進行中の tick を即中断して管理下の子プロセスを停止し、`<vp_state_dir>/bokka/resident.json` を `stopped` に更新する。
- **Loopback 厳守**: `validate_loopback_url` により `127.0.0.1` / `localhost` / `::1` の HTTP(S)（userinfo・query・fragment なし）のみを許可し、HTTP クライアントは `redirect(Policy::none())` + `no_proxy()` で構築する。非 loopback の `VP_BOKKA_INFER_URL` は別先へフォールバックせず明示拒否する。
- **バックエンド計画（`plan_backend`）**:
  1. `VP_BOKKA_INFER_URL` が指定されていれば loopback 検証＋疎通確認して `Existing(Override)`（不達なら明示 `Unavailable`）。
  2. 既存の常駐ポート（既定 `:39281`）が応答すれば `Existing(Resident)`。
  3. 稼働中の LM Studio 等（`:1234`）にチャットモデルが載っていれば `Existing(Probed)` で共存利用。
  4. `llama-server` とローカル `.gguf` が見つかれば `--host 127.0.0.1 --port <port> --no-webui` で `SpawnLlama` してウォーム常駐させる。
  5. `~/.lmstudio/bin/lms` があれば `lms server start` を 1 回試行し、いずれも無ければ人間と Agent が即実行できる `next_step` 付きで `Unavailable` を記録する。
- **モデル選択順位（国産 PLaMo 最優先）**:
  - チャット（命名・対話・比較）: `0` PLaMo-3 chat/instruct/sft → `1` その他 PLaMo（翻訳専用除く）→ `2` Qwen / Gemma → `3` その他チャットモデル（Embedding / rerank 系・`mmproj`・翻訳専用モデル（`translate`）は除外）。
  - GGUF は親パスと量子化サフィックスを除いた base 名でモデルをまとめ、モデル間はチャット順位 → 最小ファイルサイズ → 名前の順。同一モデル内は候補ファイルが 2 GiB 以下なら `Q8_0`、超えるなら `Q4_K_M` を最優先する。残りの量子化順位は `resident::gguf_quant_rank` を正本とし、非量子化の `f16` / `bf16` / `f32` は最後に置く。
  - Embedding: `plamo` を含む Embedding モデルを最優先し、無ければ他の Embedding モデルへフォールバックする。

## 母語セッション命名と `session:title` Chain

- **タイトル品質**: プロンプトは例示を含めず（小型モデルの例示エコー防止）、作業対象と作業内容を 1 行の日本語体言止めで求める。リクエストは `stop: ["</s>"]` と `thinking_budget_tokens: 0`（PLaMo の思考モード暴走対策。HTTP 400 の場合のみ 1 回外して再送）を添える。出力は `</s>` と `現在の作業テーマ：` / `作業テーマ：` 接頭辞を剥がしたうえで表示幅 44 に収め、自己言及文（`AIアシスタント` 等）と comma / semicolon を含む短い ASCII の `:` 接頭辞を拒否する。通常の `Codex:`・ファイル名・開発識別子は保持する。
- **日本語必須ガード**: 生成タイトルに日本語文字（ひらがな・カタカナ・漢字）が含まれない英語のみ出力だった場合、日本語必須の補強プロンプトを添えて最大 1 回リトライする。2 回目も日本語を含まない場合は英語タイトルで上書きしない。
- **Lead & Sub-lane 全経路対応**:
  - GUI Chat: `SessionTurnWindow` の `TurnCompleted` で初回命名と話題追従（クールダウン + Embedding コサイン類似度 / 文字 bigram Jaccard + ブランチ段遷移即更新）を実行する。
  - `vp flow handoff` / MCP `flow_handoff`: `task_spec` から即座に日本語ヒューリスティック種タイトルを付け、並行して裏 SLM で本命名へ育てる（`session-naming` が OFF のときはスキップ）。
  - TUI / wire Sub-lane: Claude の `UserPromptSubmit` hook（`vp wire hook-check`）から `/api/lane/title-tick` → `session_title_tick` を送り、transcript 末尾から組んだ窓で GUI と同じ規則で命名・話題追従する。
  - 手動・Chain 実行: `vp lane rename --auto [--lane <lane>] [--session <key>] [--force] [--dry-run]` および標準 Chain `session:title`（`.vp.kdl` / `scripts/chains/session-title.luau`、`1. Collect Context` → `2. Generate Title (JA)` → `3. Apply Title`）。`TitleOrigin::Manual` は既定で保護され、`--force` 指定時のみ更新する。
- **航跡の統一可視化**: 自動命名推論・手動 `--auto` ともに `vp_chains::driver`（`chain_id = "session:title"`, `slot = "session:title"`）で `ChainStore` に 3 Phase の外部 Run を記録し、R-Peek `Chains` と Bottom Edge で進行と結果を観測できる。

## World Peek での歩荷くん（`crates/vp-app/src/ui/world_panel.rs` / `bokka_bot.rs`）

L-Peek `World`（`⇧⌘W`）は「World ツリー（Lead `World Agent` → 子 `Bokka`・World の sub-lane）+ `Hub`」の 2 区画。歩荷くんは World Agent の最初の子ノード `Bokka` として住み、既定はコンパクトな Bot プレゼンス行（アバター・常駐の状態・ひとこと）。開くと役割（`セッションの命名`・`話題の変化を検知`）の `CreoSwitch` トグルを主表示に、その下に折りたたみのモデル一覧（`Active` / `Synced` / `Not Installed` / `Unmanaged` ピル、容量、`ChainStore` 連動の `Sync` トリガー）とエラーを出す。気分・モーション・ひとことの規則は [design 95 §7](95-vp-app-gpui.md#7-world-peek--world-ツリーと歩荷くんbokka) が正本。

## 育つ常駐 Bokka（Phase 1）

役割・cron・prompt を先に決めず、**名前だけで生やして、話しながら役割と記憶が育っていく** 常駐 bot。World Peek の `Bokka Base` 配下にある `+ Bokka` から作る。

### 正本（`crates/vp-bokka/src/companions.rs`、GPUI 非依存）

`<vp_data_dir>/bokka/companions/<id>/`（`VP_PROFILE=dev` では `vp-dev` 側に分かれる）:

| ファイル | 中身 | 書き手 |
|---|---|---|
| `bokka.kdl` | `id` / `name` / `brain` / `color`（任意）/ `enabled` / `mixin`（予約枠）/ `schedule` | 作成・頭脳の切替・予定の操作・人 |
| `CONTEXT.md` | 今の役割・口調・関心事 | 人の保存・反映した提案 |
| `MEMORY.md` | 覚えたこと・約束・出来事 | 人の保存・反映した提案 |
| `chat.json` | 会話履歴（新しい 400 件・2 MiB まで。古い順に落とす） | VP（GUI と daemon） |
| `schedule-state.json` | 予定の実行記録と未読 | VP（GUI と daemon） |

```kdl
id "mina"
name "ミナ"
brain "frontier" engine="claude"
enabled #true
mixin "creo-atlas" source="vantage-point"
```

`brain` は `"local"` か `"frontier"`。どちらも `model="…"` を足せる。画面で頭脳を切り替えると VP がファイルを書き直すので、手で書いたコメントは残らず、`model` の指定も切り替え先には引き継がない。

- ID は `[a-z0-9-]`（先頭は英数字、48 文字まで）。名前から作り、日本語だけの名前は `bokka` / `bokka-2` … になる。
- `bokka` 以下のディレクトリとファイルは symlink を拒否し、正規化したパスが companions 直下であることを確かめる。`data_dir` 自体の symlink はユーザーの置き方として認める。
- 保存は読んだ時点の revision（SHA-256）と突き合わせ、外部で変わっていれば書かずに食い違いとして返す。突き合わせと書き込みは `<vp_data_dir>/bokka/companions.lock` の OS ファイルロックで、VP のプロセス間でも直列。エディタなど VP の外のプログラムがその間に書いた場合までは防げない。
- 壊れた `chat.json` は `chat.corrupt.json` へ退避して空で始める。壊れた `bokka.kdl` は一覧に `破損` と出し、理由を見て直すか削除できる。
- `color` は保存だけで、画面ではまだ使っていない。

### 頭脳（`BrainSpec`）

役割と記憶はエンジンの外にあり、**発言のたびにディスクから読み直して** system prompt を組む。頭脳を替えても同じ人格・役割・記憶・会話で続く。

載せる過去の会話は直近 12 往復まで、合計ローカル 8,000 文字・フロンティア 60,000 文字まで。過去の発言は 1 つを上限の 1/4 までに縮めるので、長文を貼った後でも直近の往復は残る。最新の発言は縮めない。

- **Bokka ローカル**: `Bokka Chat` と同じ loopback 限定の SSE 経路（`crates/vp-bokka/src/chat.rs` の `stream_local_chat`）。
- **フロンティア**（`crates/vp-bokka/src/frontier.rs`）: 手元の CLI を 1 ターンだけ非対話で呼ぶ。会話と 2 枚の Markdown が各社に送られるので、入力欄の下に明示する。

| engine | ファイル・シェルを塞ぐ引数 |
|---|---|
| `claude` | `--tools ""` + `--restricted` + `--safe-mode` + `--strict-mcp-config` |
| `codex` | `--sandbox read-only` + `--ignore-user-config` + `--disable shell_tool` / `unified_exec` / `view_image` 等 |
| `agy` | `--sandbox` + `--settings` で `permissions.deny` に全種類 |

`claude` の `--restricted` は外せない。`--tools ""` だけだと、本文の `@/path` 展開が cwd の外のファイルを読む（2.1.355 で実測）。`agy` は deny が無いと非対話でも許可待ちで返らない（1.6.4 で実測）。実 CLI の確認は `cargo test -p vp-bokka --lib real_clis -- --ignored --nocapture`。

共通の守り: cwd は毎回作って捨てる空ディレクトリ（0700）。prompt は argv に載せず stdin と一時ファイルで渡す。親 agent のセッションを示す環境変数（Claude / Codex / Antigravity）と `VP_REPO` / `VP_LANE` / `VP_SESSION_KEY` は渡さない。300 秒で打ち切り、中止・破棄では process group ごと止める（Windows は直接の子だけ）。prompt と出力はログに書かず、エラー文のメールアドレスは伏せる。`agy` は会話を自分の履歴（`~/.gemini`）に残し、止める引数は見つかっていない。

### 提案カード

Bokka は返事の末尾に `bokka-proposal` フェンスで提案できる。**「反映する」を押すまでファイルは変わらない**（自動要約による上書きはしない、mako 裁定）。

````text
```bokka-proposal
{"target":"memory","mode":"append","content":"- 締切は金曜","reason":"約束"}
```
````

- `target` は `context` / `memory`、`mode` は `append`（既定）/ `replace`。1 返事 8 件、1 件 8,000 文字まで。
- 読めないブロック（不正 JSON・未知の target・空や過大な本文・閉じていないフェンス）は提案にせず、本文にそのまま残す。別のコードフェンスの中の例示も拾わない。途中で止まった返事からは拾わず、届いた分を本文に残す。アプリの終了で切れた返事は残らず、中断されたことだけを示す。
- `append` は今のファイルの末尾に足す。`replace` は全文を消すので、Bokka が全文を読んでいて、その版から変わっていない時だけ通す。長い文書は一部だけを読ませる（1 枚あたりローカル 3,000 文字・フロンティア 16,000 文字。`CONTEXT.md` は先頭、`MEMORY.md` は末尾を残す）ので、その間は `replace` を受けない。
- 「反映済み」を `chat.json` に確定してから本文を書く。途中で落ちても二重に追記されない（未反映のまま「反映済み」になることはあり、内容はカードに残る）。
- 対象ファイルに未保存の編集がある間は反映しない。

### 編集

右側の `CONTEXT.md` / `MEMORY.md` で直接編集する（保存はボタンか ⌘Enter / Ctrl+Enter）。下書きは別の画面へ移っても残るが、**アプリを閉じると消える**。編集中に外部で変わったら、どちらの版を採るか選ぶ。改行が CRLF のファイルは、編集して保存すると LF になる。

### スケジューラ（Phase 2a）

「朝 8 時に」「5 分おきに」を Bokka に頼む。走らせるのは daemon なので、GUI を閉じていても動く。

```kdl
schedule "daily-0800" kind="daily" at="08:00" enabled=#true prompt="今日やることを一緒に決めて"
schedule "every-30m" kind="every" minutes=30 enabled=#false prompt="休憩をすすめて"
schedule "once-20270101-0800" kind="once" at="2027-01-01T08:00" enabled=#true prompt="新年の抱負を聞いて"
```

| kind | 指定 | 次に走る時 |
|---|---|---|
| `daily` | `at="HH:MM"` | 今より後の、最初のその時刻 |
| `every` | `minutes=N`（1〜10080、外部の頭脳では 5 以上） | 前回の開始から N 分後 |
| `once` | `at="YYYY-MM-DDTHH:MM"` | その時刻に 1 回。終わると `enabled=#false` になる |

- 時刻はローカル時刻。夏時間で飛ぶ時刻は直後の実在する時刻に、2 回ある時刻は早い方の 1 回だけにする。
- 予定は 1 体 20 件、prompt は 2,000 文字まで。`enabled` を省くと、ローカルの頭脳では ON、外部の頭脳では OFF。
- 画面での操作や `once` の自動 OFF では VP が `bokka.kdl` を書き直すので、手で書いたコメントは残らない。
- 不正な予定が 1 つでもある `bokka.kdl` は、一覧に `破損` と理由を出す。直すまでその Bokka の予定は 1 つも走らない。

**逃した分**: スリープや daemon の停止で何回分過ぎても、復帰後に走るのは予定ごとに 1 回。次は通常の周期に戻る。OFF や休止中に過ぎた `daily` / `every` は走らない。

**実行**（`crates/vp-bokka/src/scheduler.rs`）: `supervisor.lock` を持つ supervisor が、常駐の見回りとは別の task で 5 秒ごとに期日を見る。`vp bokka serve` がロックを持つ間はそちらが走らせる。`VP_BOKKA_RESIDENT=off` では予定も走らない。

- 全 Bokka の予定を 1 件ずつ走らせる。1 回の上限は 600 秒。周期より長くかかった `every` は、終わってから次の周期を待つ。
- 走らせる**前に**「走った」と記録する。途中で daemon が止まった回は失敗として残し、やり直さない。
- 走っている間に予定か Bokka を消すと、その回の返事は捨てる。
- 失敗は `last_error` に残して次の周期へ進む。会話には足さず、ツリーに `予定失敗` と出す。
- ローカルの頭脳は、起動中やアイドル中の常駐モデルを最大 180 秒待つ。「セッションの命名」が OFF だと VP の常駐モデルは居ないので、LM Studio 等が `:1234` に居なければ失敗になる。
- 「今すぐ実行」は記録ファイルに印を付け、daemon が拾う。OFF の予定にも頼める。待っている間に予定を OFF にすると取り消す。`once` をその時刻より前に試しても、本番は残る。

**外部の頭脳**: 実行のたびに会話と 2 枚の Markdown が各社へ送られ、利用枠や料金を使う。無人で送るので、次の歯止めを置く。

- 新しい予定は OFF で作る。`Schedules` タブに注意を常に出す。
- 自動実行は Bokka 1 体につき 1 日 24 回まで（「今すぐ実行」を含む。失敗した回も数える）。予定を作り直しても戻らない。
- 画面で頭脳をローカルから外部へ、または別の会社へ切り替えると、予定をすべて OFF にし、待っている「今すぐ実行」も取り消す。
- 1 日の上限に達した後に時刻が来た `once` は、走らないまま失敗として終わる。

**会話への合流**: GUI は会話をメモリに持ち、daemon はディスクに追記する。`save_chat` は、手元に無い予定の発言をディスクから拾って残す。予定の発言は ID の番号帯を分けるので、GUI の保存前の発言とも重ならない。GUI は World を開いている間 3 秒ごとに読み直し、予定の発言だけを末尾に足す（下書き・応答中の発言には触らない）。提案は保留のカードとして届き、押すまで反映しない。

**未読**: 予定の返事が届くとツリーに点が付き、その Bokka を開くと、画面に取り込んだ返事の分まで消える。開いたまま届いた時は、VP のウィンドウが前面にある時だけ既読にする。

`schedule-state.json` が壊れていたら `schedule-state.corrupt.json` に退避して空から始める（その日の回数も 0 に戻る）。

### Phase 2b 以降

cron 式や曜日の指定、`vp wire` への通知と宛先、イベントでの発火、Mixin の実通信（Creo Memories Atlas・repo の `AGENTS.md`）。

## やってはいけないこと / Non-goals

- `vpcode` 側にダウンロード機構や HF クライアントを持ち込まない（山小屋を mmap で読むだけの境界を守る）。
- `crates/vp-bokka` に GPUI / SurrealDB / candle などの重量依存を入れない。
- Hugging Face キャッシュのような symlink 階層を山小屋に作らない（直置きを維持）。
- テストを外部ネットワーク（実 huggingface.co）に依存させない。`VP_BOKKA_HF_BASE_URL` / `BokkaEnv` でローカル mock HTTP サーバーへ差し替えて全経路を検証する。
