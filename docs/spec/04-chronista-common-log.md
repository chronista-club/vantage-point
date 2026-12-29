# 04. Chronista 共通ログ基盤（1 行 KDL / 横断 `trace_id`）

> **Status**: Draft
> **Related**: `mem_1CiVRsk5Rx1LV78Y1gHS9k`（`[[chronista-common-log-conception]]`）、`mem_1CiVRubVYfRZcdJeZhAZw6`（Step 1–3 アクション）、`mem_1CaSiJkD9HATDY2srrv6D4`（VP Observability Stack）、`mem_1CaaLAtsYRhWgpPhnrvaVd`（KDL log viewer 方針）
> **対象**: `crates/vp-paths/src/lib.rs`, `crates/vp-app/src/log_format.rs`, `crates/vp-app/src/log_init.rs`, `crates/vp-app/src/debug_log.rs`, `crates/vantage-point/src/cli.rs`, `crates/vantage-point/src/mcp.rs`, `crates/vantage-point/src/trace_log.rs`, `chronista-hub`（先行連携先）

## Abstract

Chronista で並行・連携稼働する複数プロジェクト（`vp-daemon` / `vp-app` / `chronista-hub` / `creo-memories` / `lnx` / `ladyland` / `vp-apple` 等）のログを、**1 行 KDL v2（`*.kdl.log`）+ File SoT（単一ライター・ローテ統一）+ 横断 `trace_id`** の 1 枚の契約で揃える。人間も AI Agent も、repo ごとの独自ログ形式を覚え直さずに同じ入口で検索・追跡できることを目指す。

## Motivation

VP 単体の実測（2026-12-29、`~/.local/state/vp/log/` 計 417 MB）だけでも以下の問題が顕在化していた。

1. **形式の分裂**: `debug.log`（JSONL）、`daemon.kdl.log`（名前と裏腹に素テキスト）、`app.kdl.log`（擬似 KDL）、`launchd.*.log` / `app.stdout.log`（生出力）の 4 種類が混在している。
2. **無制限な肥大化**: `debug.log` が `board_show` / `board_update` の本文全文（HTML / Markdown）を無ローテで append し、289 MB に達していた。
3. **相関の欠如と ID 衝突**: 複数の `vp mcp` 子プロセスが `t-0000` から数え直して 1 ファイルに並行 append しており、`pid` / `repo` / `lane` も無いため呼び出し元を特定できない。
4. **プロジェクト横断の追跡不能**: `vp-apple ↔ chronista-hub ↔ vp-daemon`、`creo-inspector ↔ vp ↔ lnx-server ↔ ladyland`、`vp-daemon ↔ bokka` のような複数プロセス連携で、「どこで止まったか」を 1 本の ID で追えない。

## Scope

### In Scope
- 1 行 KDL v2 ログレコードの必須・相関フィールド定義
- Storage 原則（File が SoT、単一ライター、ローテーション、本文ダンプ禁止）
- 保存場所規約（XDG 準拠の中央集約ディレクトリと profile 分離）
- `trace_id` の生成・受け渡し契約（まず `VP ↔ chronista-hub`）
- 読む面（CLI / Agent MCP / GUI）の共通出力要件（`--json` 逃げ道を含む）
- 段階移行計画（Spec → VP パイロット → `VP ↔ chronista-hub` 実証）

### Out of Scope（本 Spec では扱わない）
- `club-log` 別 repo / crate の先行切り出し（VP ↔ Hub 実証後に判断）
- `lnx` / `creo-memories` / `vp-apple` / `ladyland` への横展開実装
- SurrealDB / DuckDB 等の後段検索 DB sink の実装（opt-in 加速器として後続化）
- `chains/logs/*.log`（Run 単位実行ログ）の統合・廃止

## Requirements

### REQ-CLOG-001: 1 行 KDL v2 形式と parse 保証

1 レコード = 1 行の **有効な KDL v2 ノード** とし、拡張子は `.kdl.log` に統一する。

```kdl
info ts="2026-12-29T04:18:10.123Z" service="vp-daemon" target="vantage_point::mcp" trace_id="tr_01JXYZAC" repo="vantage-point" lane="lead" session=102 elapsed_ms=7 bytes=1420 "rpc process.board_update ok"
```

**Acceptance Criteria:**
- [ ] ノード名はログレベル（`trace` / `debug` / `info` / `warn` / `error`）の 5 値とする
- [ ] 文字列（`"` / `\` / `\n` / `\r` / `\t` / 制御文字）・真偽値（`#true` / `#false`）・非有限浮動小数点（`#nan` / `#inf` / `#-inf` 等）を KDL v2 準拠で出力する（現行 `crates/vp-app/src/log_format.rs` の bare `true`/`false` 出力は Step 2 で修正する）
- [ ] `.kdl.log` を出力する全 Rust 実装は、`club-kdl` で全出力行を 1 行ずつ parse できる契約テストを持つ
- [ ] 名前と中身を一致させ、素テキストや JSONL に `.kdl.log` を付けない

### REQ-CLOG-002: 共通背骨フィールドと相関フィールド

**必須プロパティ / 引数:**

| 項目 | 位置 | 型 | 意味 |
|---|---|---|---|
| `<level>` | ノード名 | ident | `trace` / `debug` / `info` / `warn` / `error` |
| `ts` | property | string | UTC RFC 3339（ミリ秒精度、`Z` 終端） |
| `service` | property | string | 発行元プロセス単位のサービス識別子（同一製品で server / desktop 等が同時稼働する場合は分離する。例: `vp-daemon`, `vp-app`, `chronista-hub-server`, `chronista-hub-desktop`, `chronista-hub-ios`, `creo-memories`, `lnx-server`, `vp-apple`） |
| `<msg>` | 第 1 引数 | string | 人間が 1 秒で意味を掴める短い要約 |

**標準相関プロパティ（該当する文脈があれば必ず揃える）:**

| プロパティ | 型 | 用途 |
|---|---|---|
| `target` | string | モジュール / サブシステム名 |
| `trace_id` | string | プロセス・プロジェクトを横断する要求単位の相関 ID（例: `tr_<ulid>` または `tr_<uuidv7>`） |
| `repo` | string | 対象リポジトリ名 |
| `lane` | string | 対象 lane 名 |
| `session` | int | セッション番号 |
| `node_id` | string | Hub / リモート機識別子 |
| `pid` | int | 発行プロセス ID |
| `elapsed_ms` | int | 処理時間（ミリ秒） |
| `bytes` | int | ペイロードサイズ（バイト） |
| `err` | string | 失敗時の短いエラー要約（改行はエスケープ、秘匿値を含めない） |

**Acceptance Criteria:**
- [ ] 同一意味の別名キー（例: `duration_ms` / `latency` / `len`）を増やさず、上表の標準名を使う
- [ ] `trace_id` は複数プロセス間で衝突しない形式（ULID / UUIDv7 等の時刻順・グローバル一意 ID）とし、プロセス内連番（`t-0000` 等）を使わない
- [ ] 受信境界で受け入れる `trace_id` は ASCII 印字可能文字（空白・制御文字除く）・64 文字以内に制限し、不正値は無視してログ肥大化・エスケープ崩れを防ぐ

### REQ-CLOG-003: 本文ダンプ禁止と秘匿境界

**Acceptance Criteria:**
- [ ] HTML / Markdown / 会話本文 / RPC ペイロード全文はログに出力しない（サイズは `bytes` のみ記録する）
- [ ] 認証トークン・pairing secret・API キー・Cookie 等の秘匿値をログに出力しない
- [ ] 調査用の本文ダンプが必要な場合は、既定 OFF の明示フラグまたは Run 単位ファイルへ分離する

### REQ-CLOG-004: Storage 原則（File SoT / 単一ライター / ローテーション）

**Acceptance Criteria:**
- [ ] **File が正本（SoT）**: DB・collector・Hub の障害中でも、各サービスは独立してローカルファイルへ記録を継続する
- [ ] **単一ライター**: 1 ファイルに書き込むのは 1 プロセスのみ。複数子プロセス（例: `vp mcp`）が同一ファイルを並行 append / rotate しない
- [ ] **ローテーション統一**: 各 `.kdl.log` は既定 `10 MB × 5 世代`（現行 `daemon` / `app` と同等、上限約 50 MB / サービス）
- [ ] ログのオープン・書込失敗で本体プロセスを `panic!` させず、stdio JSON-RPC サーバー（`vp mcp` 等）で `eprintln!` により通信を汚さない
- [ ] DB（SQLite / DuckDB / SurrealDB）は File への書込を置き換えず、必要時に File を後段取り込みする opt-in 索引として扱う
- [ ] インメモリ RingBuffer はライブ配信・異常時フラッシュの補助層として任意併用できる

### REQ-CLOG-005: 保存場所規約と退避箱

**既定ディレクトリ（XDG 準拠）:**
- macOS / Linux: `${XDG_STATE_HOME:-~/.local/state}/chronista/log/`
- Windows: `%LOCALAPPDATA%\chronista\log\`
- 環境変数上書き: `CHRONISTA_LOG_DIR`（設定時は OS 既定より優先）
- プロファイル分離: `VP_PROFILE=dev` 等の非本番 profile ではディレクトリ（またはファイル名 `<service>-<profile>.kdl.log`）を分離し、本番ログと混ぜない
- iOS / リモート端末: 各自のローカル領域に同形式で書き、必要な時だけ `club-unison` 経由で取得する

- **構造化ログ以外の分類**:
  - **退避箱（生出力）**: `launchd.*.log` / `app.stdout.log` / `bokka/llama-server.log` のように外部 OS・サブプロセスが直接書く出力は `.kdl.log` に混ぜず、別名・別管理（起動時切り詰めまたはサイズ上限）とする
  - **oneshot 死活監視**: 毎分起動する短命プローブ（例: Hub 同梱の `quic_probe`）は単一ライター競合を避けるためファイル出力せず stderr / journald 維持とする
  - **本番コンテナ**: `CHRONISTA_LOG_DIR=/app/data/log` 等で永続ボリュームへ出しつつ、`journalctl` 監視を壊さないよう stderr 併記（dual layer）を選べるようにする
  - **Run 単位ログ**: `chains/logs/*.log` はそのまま維持する

**Acceptance Criteria:**
- [ ] 構造化ログファイル名は `<service>.kdl.log` とする（例: `vp-daemon.kdl.log`, `vp-app.kdl.log`, `chronista-hub-server.kdl.log`, `chronista-hub-desktop.kdl.log`）
- [ ] 移行済みの旧ログ（`debug.log`、`resume_failures.log` 等）は書き手を撤去したうえで整理方針を明記する

### REQ-CLOG-006: `trace_id` の受け渡し（`VP ↔ chronista-hub` 先行）

`chronista-hub` 側の実コードは要求型で `#[serde(deny_unknown_fields)]` を徹底しているため、JSON payload の予約キーではなく **`club-unison` 共通エンベロープの拡張** を採用する。

**Acceptance Criteria:**
- [ ] リクエスト起点（VP / Hub いずれか）で `trace_id` が無ければ新規採番し、応答・下流呼び出し・エラーログへ同じ `trace_id` を引き継ぐ
- [ ] `club-unison` の wire フレーム（`crates/unison-protocol/proto/protocol.proto` の `ProtocolMessage`）へ `string trace_id = 5;` を追加する（proto3 後方互換・`JsonCodec` / `ProtoCodec` / `BuffaCodec` 非依存・`relay` 透過）
- [ ] HTTP REST 併用箇所（`/v1/*` 等）では `x-trace-id` または W3C `traceparent` ヘッダから同一の span へ引き継ぐ
- [ ] 受信ディスパッチ入口で境界検証（ASCII 印字可能・64 文字以内）を行い、`tracing::info_span!("unison.req", trace_id = ...)` 相当へ載せる
- [ ] `trace_id` を知らない旧相手・空文字・不正値はエラーにせず、後方互換を保つ

### REQ-CLOG-007: 共通の読む面（人間 & AI Agent）

**Acceptance Criteria:**
- [ ] `vp logs`（将来的に `club-log` CLI へ切り出し可能）が保存ディレクトリ内の複数 `*.kdl.log` を `ts` 順でマージして表示できる
- [ ] 最低限 `--trace`, `--service`, `--level`, `--repo`, `--lane`, `--since`, `-f`（追従）で絞り込める
- [ ] 人間向け整形表示に加え、Agent / スクリプト向けに `--json`（1 行 JSONL 変換）出力を提供する

### REQ-CLOG-008: VP パイロットでの `debug.log` 廃止

**Acceptance Criteria:**
- [ ] `crates/vantage-point/src/trace_log.rs` と `debug.log` への書き込み（`mcp.rs` の 4 箇所）を廃止する
- [ ] `vp mcp` の RPC 呼び出し記録は `vp-daemon` 側の RPC 入口（単一ライター）へ移し、`service="vp-daemon"`, `target`（例: `vantage_point::rpc`）, `repo`, `lane`, `elapsed_ms`, `bytes`, `err` を記録する
- [ ] `crates/vantage-point/src/repo/editor_bridge.rs` が借用している `trace_log::new_trace_id()` は独立した ID 生成へ置き換える

## Migration Plan

1. **Step 1（本 Spec）**: `docs/spec/04-chronista-common-log.md` を Draft として合意し、`chronista-hub` lead と `trace_id` 伝播・ファイル名・ログ置き場をすり合わせる。
2. **Step 2（VP パイロット）**:
   - `KdlFormatter` を KDL v2 準拠（`#true`/`#false`、非有限 float、`club-kdl` round-trip テスト）へ整え、VP 内で `vp-daemon` と `vp-app` の両方に適用する
   - `debug.log` / `trace_log.rs` を廃止し、RPC ログを `vp-daemon` 側へ吸収する
   - 保存先を `~/.local/state/chronista/log/`（`CHRONISTA_LOG_DIR` 対応）へ移し、`vp logs` 横断 reader（`--json` 含む）を整える
3. **Step 3（`VP ↔ chronista-hub` 実証）**: `chronista-hub` 側にも同形式と `trace_id` 伝播を入れ、`vp logs --trace <id>` で両サービスの 1 往復を実戦確認する。
4. **Step 4（`club-log` 切り出し判断）**: Step 3 の実戦感をもとに、`club-kdl` / `club-unison` の兄弟として `club-log` crate を切り出すか決め、他 repo へ横展開する。

## Open Questions（Resolved / 残り確認）

`chronista-hub` lead とのすり合わせ結果（2026-12-29、wire `01a2c02f-8770-701f-8e62-2f126369d8cd`）:
1. **現状構成（Resolved）**: Hub の 3 エントリ（`chronista-hub-server` / `lobby-desktop` / `lobby-ffi`）はいずれも素の `tracing_subscriber::fmt()`（ローカルは stdout のみ、本番 Quadlet は journald 任せ）。
2. **置き場と service 分離（Resolved）**: `~/.local/state/chronista/log/`（`CHRONISTA_LOG_DIR` 上書き可）に賛成。ただし `chronista-hub-server` / `chronista-hub-desktop` / `chronista-hub-ios` に `service` 名を分離し、`quic_probe` は除外、本番コンテナ向けに stderr 併記オプションを持つ。
3. **`trace_id` 伝搬（Resolved）**: `deny_unknown_fields` 衝突を避けるため、`club-unison` の `ProtocolMessage` に `string trace_id = 5;` を追加する方針で合意（HTTP 併用箇所は `x-trace-id` / `traceparent`）。

残り確認（Step 3 着手時）:
- `club-unison` の `ProtocolMessage.trace_id = 5` 追加 PR のリリース・VP / Hub 同時 bump 段取り
- 本番コンテナ向け dual layer（ファイル + stderr 併記）の env 名

## Status log

- 2026-12-29: Conception 合意（`mem_1CiVRsk5Rx1LV78Y1gHS9k`）を受け Draft 作成。Step 1–3 アクションは `mem_1CiVRubVYfRZcdJeZhAZw6`。
- 2026-12-29: `chronista-hub` lead の回答（`01a2c02f-8770-701f-8e62-2f126369d8cd`）を反映（`service` 分離・oneshot 除外・コンテナ stderr 併記・`club-unison` `ProtocolMessage.trace_id = 5`・境界検証規則）。
