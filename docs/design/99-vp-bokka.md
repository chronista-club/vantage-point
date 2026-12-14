# 99. 歩荷くん (`vp-bokka`) — ローカル SLM / Embedding の直置き荷揚げと台帳管理

> **Status**: Active
> **Task**: `mem_1Ci2DSdA1nyBMKKUjmShmj`（派生元: `mem_1Ci183eFG282aXVKgV12Uv`）
> **対象**: `crates/vp-bokka/`、`crates/vantage-point/src/commands/bokka.rs`、`crates/vp-cli/src/main.rs`

## Abstract

歩荷くん（`vp-bokka` / `vp bokka`）は、ローカル推論用の SLM / Embedding モデル（PLaMo-3 世代・`pfnet/plamo-embedding-1b`・`pfnet/Qwen3-1.7B-pfn-qfin` 等）を Hugging Face Hub から山小屋（`~/.cache/vpcode/models/`）へ直置き荷揚げし、台帳（`.bokka.json`）で整合・更新を管理する軽量 sub-crate である。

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
| 山小屋ルート | `VP_BOKKA_MODELS_DIR` | `<home>/.cache/vpcode/models`（macOS / Linux / Windows 共通） |
| HF ベース URL | `VP_BOKKA_HF_BASE_URL` | `https://huggingface.co` |
| HF 認証トークン | `HF_TOKEN` → `HUGGING_FACE_HUB_TOKEN` | なし |

## Data Model

### `bokka.kdl`（pin 設定）

```kdl
pin "pfnet/plamo-embedding-1b"
pin "pfnet/plamo-3-0.8b-fin-instruct"
pin "pfnet/plamo-3-translate-2b"
pin "pfnet/Qwen3-1.7B-pfn-qfin"
// revision 指定も可:
// pin "pfnet/plamo-embedding-1b" revision="main"
```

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
| `vp bokka sync [--dry-run] [--json]` | pin 済み全モデルを山小屋へ同期 |
| `vp bokka pull <REPO_ID> [--revision <REV>] [--dry-run] [--json]` | 単一モデルを山小屋へ荷揚げ |
| `vp bokka ls [--json]` | 山小屋のモデル一覧（管理対象・非管理対象とも） |
| `vp bokka rm <REPO_ID> [--force] [--json]` | モデルディレクトリ削除（非管理は `--force` 必須） |

## やってはいけないこと / Non-goals

- `vpcode` 側にダウンロード機構や HF クライアントを持ち込まない（山小屋を mmap で読むだけの境界を守る）。
- `crates/vp-bokka` に GPUI / SurrealDB / candle などの重量依存を入れない。
- Hugging Face キャッシュのような symlink 階層を山小屋に作らない（直置きを維持）。
- テストを外部ネットワーク（実 huggingface.co）に依存させない。`VP_BOKKA_HF_BASE_URL` / `BokkaEnv` でローカル mock HTTP サーバーへ差し替えて全経路を検証する。
