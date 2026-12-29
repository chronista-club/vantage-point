# 05. Chronista 共通監視基盤（Health + 軽量メトリクス + 開発向け集計）

> **Status**: Agreed（Q1–Q5 確定、実装待ち）
> **Related**: [04. Chronista 共通ログ基盤](04-chronista-common-log.md)、`mem_1CiWCzazB3ua6QnMwe7xYN`（`[[chronista-common-log-and-monitoring]]`）、`mem_1CiVRsk5Rx1LV78Y1gHS9k`（`[[chronista-common-log-conception]]`）、[design 45](../design/45-transport-consolidation.md)、[design 99](../design/99-vp-bokka.md)
> **対象**: `crates/vantage-point/src/repo/http/health.rs`、`crates/vp-bokka/src/resident/`、`crates/vantage-point/src/observation/service_log.rs`、`crates/vantage-point/src/repo/session_title_watcher.rs`、`crates/vantage-point/src/conversation/`、`crates/vantage-point/src/commands/`（新規 `stats`）

## Abstract

[spec 04](04-chronista-common-log.md) で整えた **1 行 KDL v2 ログ（`*.kdl.log`）+ File SoT** を土台に、重い外部スタック（Prometheus / Grafana / OTel Collector / 時系列 DB）を立てずに、**`vp-daemon`・`vp-app`・`bokka`（ローカル／クラウド LLM）・各 AI engine（`claude` / `codex` / `agy` 等）のヘルスとメトリクスを二重実装ゼロで取得・確認できる監視基盤**を定義する。

## Motivation

2026-12-29 時点の実運用で、ログ単体では気づきにくい／振り返りにくい事象が相次いでいる。

1. **ローカルモデルの無音劣化**: `plamo-3-0.8b` が `session:title` の直近 15/15 回を思考トークン消費で空応答（`raw=""`）スキップしていた。
2. **engine 起動エラーの偏り**: 「`codex` だけ chat 起動エラーが多い」傾向を件数・成功率・理由の上位で見られない。
3. **プロセス負荷・接続異常の可視化不足**: 実機観測（2026-12-29）で `vp-app` が CPU 64.9%、`llama-server` がスワップアウトで RSS 10.8 MB、Editor Link（`creo-web`）が 500ms/1.5s 周期で再接続ループしていた（`creo-memories` PR #1499 で解消）。
4. **他 repo での静かな連鎖タイムアウト（実例）**: 2026-12-29 23:56–23:58 JST、`creo-memories` live で `/api/atlas/pulse` 起点の `SurrealPool: query timed out after 30000ms` が連鎖し、`/api/threads` が HTTP 500 を返した。プロセスは生きていても依存が詰まる `degraded` 状態の共通表現が重要であることを裏付けた。

## Architectural Guardrails（既存構造との整合・二重実装ゼロ）

Draft v1 の点検で見えた 5 つの違和感を、以下の原則で構造的に防ぐ。

1. **`observation/*.jsonl` との二重記録禁止**:
   - 既存 `crates/vantage-point/src/observation/service_log.rs`（`~/.local/state/vp/observation/{bokka,vpcode}.jsonl`）は「MCP `observation_list` 向けの低詳細ステータス履歴（エラー文なし）」として役割を限定する。
   - **時系列メトリクス（`elapsed_ms` / `outcome` / `reason` / `tokens`）は `vp-daemon.kdl.log`（[spec 04](04-chronista-common-log.md)）へ一本化**し、同じイベントを別形式で二重書きしない。
2. **`/api/health` 内の外部 I/O ゼロ原則**:
   - 現行 `/api/health`（24 キーを持つ、頻繁に呼ばれる「意図的に鈍い外殻」）内で **`llama-server` への HTTP probe やプロセス一覧スキャンを絶対に行わない**。
   - `/api/health` は **インメモリのキャッシュ値を読むだけ**で即返却する。
3. **`bokka-resident` probe の単一正本化**:
   - `crates/vp-bokka/src/resident/supervisor.rs` が既に行っている定期 probe を **唯一の正本** とする。
   - `/slots`（`n_ctx` / `is_processing`）・`--metrics`（KV cache 使用率・累計トークン数等）・`probe_ms` の取得は `supervisor` の 1 か所にだけ置き、`/api/health` の `services.bokka` と `vp bokka status` は同じキャッシュ実体を読む。
4. **OS リソース計測は PID 限定・オンデマンド（`sysinfo` 直接依存化）**:
   - `sysinfo` は現在 workspace の推移依存のみ（`vantage-point` の直接依存ではない）。Step M1 で `vantage-point` の直接依存に昇格し、`refresh_all()` を避け、`vp-daemon` / `bokka`（`llama-server`）は **既知 PID 限定 refresh**、または **`vp stats` 実行時オンデマンド計測**に限定する。
5. **Cross-repo 共通ステータス語彙（`ok | degraded | down`）**:
   - `vp` / `creo-memories` / `chronista-hub` で、生存状態を以下の 3 語に揃える。
     - `ok`: 正常稼働・依存も応答あり
     - `degraded`: プロセスは生存しているが、依存の遅延・タイムアウト・高エラー率・再接続ループ等がある
     - `down`: 応答不能・停止
6. **書き込み時は File SoT のみ、利用時だけ派生 SQLite 索引（本体 SurrealDB 非依存）**:
   - hot path（`vp-daemon` / `vp-app` のログ書き込み）では DB を触らず、`*.kdl.log` へ 1 行追記するだけとする。
   - cold path（`vp stats` / 将来の GUI 集計 / 長期比較）で利用する時に、**本体 SurrealDB とは完全に切り離した派生キャッシュ DB**（既定 `${XDG_CACHE_HOME:-~/.cache}/chronista/log-index.sqlite`、`rusqlite = "0.41"` は `crates/vantage-point/Cargo.toml:98` に導入済み）へ増分（`(path, ino, offset)`）だけを取り込んで SQL 集計する。
   - 長期・大規模な OLAP 分析が必要な場合は、VP バイナリへ DuckDB を組み込まず、`vp logs --json`（または将来 Parquet export）を外部 `duckdb` CLI へ渡す opt-in 連携で扱う。
   - 本体 SurrealDB に同居させないのは、本体 DB の詰まり（`creo-memories` の `SurrealPool 30s timeout` 連鎖のような障害）と監視の共倒れを防ぐため。
   - 派生 SQLite はいつでも削除可能であり、壊れた／スキーマ版が古い場合は `*.kdl.log` から自動再構築する。

## Scope

### In Scope
- `bokka-resident` `supervisor` の probe キャッシュ拡張（`/slots` の `n_ctx` / `is_processing`、`probe_ms`）
- `/api/health`（および Unison `daemon-control.health`）へのキャッシュ読み取り additive 拡張（`services.bokka` / `process`）
- `vp-daemon.kdl.log` への構造化メトリクスイベント追加（`vantage_point::bokka` / `vantage_point::engine`）
- 利用時のみ差分更新する派生 SQLite 索引（`log-index.sqlite`、`rusqlite = "0.41"` 再利用・SurrealDB 非依存）
- `vp logs` の KDL v2 読み取り基盤を再利用する **`vp stats [--since] [--json]`** CLI
- 共通ステータス語彙（`ok | degraded | down`）の定義

### Out of Scope（Phase 1）
- Prometheus / Grafana / OTel Collector / 別プロセス DB サーバーの常駐導入
- `vp-daemon` 内蔵 SurrealDB へのメトリクス同居（共倒れ防止のため非採用）
- GUI 専用ダッシュボードパネル（Phase 2）
- 常駐 watchdog による自動通知・アラート送信（Phase 3 — cooldown / 重複抑制付き）
- `creo-memories` / `chronista-hub` 側の実装（語彙だけ先に合わせ、実装は VP パイロット後に横展開）
- `observation/{bokka,vpcode}.jsonl` の即廃止（Step M1 時点では MCP 互換維持、後続で整理判断）

## Requirements

### REQ-MON-001: 3 層構成（File SoT ＋ キャッシュ済み Live 外殻 ＋ 利用時派生索引）

| 層 | 正本 / 取得元 | 役割 |
|---|---|---|
| **Live Health** | `GET /api/health`（キャッシュ読み取りのみ）+ `bokka supervisor` 既存 probe キャッシュ | 「今」生きているか・詰まっていないか（外部 I/O ゼロ） |
| **Event Metrics (SoT)** | `~/.local/state/chronista/log/*.kdl.log`（[spec 04](04-chronista-common-log.md)） | 推論・engine・RPC の完了イベント（DB 非依存・書き込み軽量） |
| **Derived Index & Rollup** | `log-index.sqlite`（利用時差分取込）+ `vp stats` | 複数日・複数サービス横断の高速 SQL 集計（消しても再構築可） |

**Acceptance Criteria:**
- [ ] ログ書き込み経路（hot path）から DB へ書き込まない
- [ ] 派生 SQLite は `vp-daemon` の SurrealDB と完全に分離し、削除・破損時は `*.kdl.log` から再構築する
- [ ] 監視の取得・書込失敗で本体（`vp-daemon` / `vp-app` / `bokka`）を停止・`panic!`・ブロックさせない

### REQ-MON-002: `bokka` probe 単一正本 & `/api/health` additive 拡張

`HealthResponse` の既存 24 キーを一切変えず、以下を **additive** に追加する（すべてメモリ上のキャッシュ読み取りのみ）。

1. **`services.bokka`**（`ServiceStatus` 形式、実体は `vp-bokka` `supervisor` の最新キャッシュ）:
   - `status`: `ok` / `degraded` / `down`（詳細状態 `ready` / `starting` / `stopped` は `detail.state` に載せる）
   - `detail`: `state`, `model`, `endpoint`, `pid`, `n_ctx`, `is_processing`, `kv_cache_usage_ratio`, `prompt_tokens_total`, `predicted_tokens_total`, `probe_ms`, `last_checked_at`
   - `supervisor` が `llama-server` を **`--metrics` 付き**で起動し、loopback `/health`・`/slots`・`/metrics` を単一経路で更新する。`/api/health` と `vp bokka status` の双方が同じキャッシュを参照する（`/metrics` パース対象は Step M1 実装時に実機出力で確認して確定する）
2. **`process`**（`vp-daemon` 自身の軽量スナップショット、optional）:
   - `uptime_s`, `open_repos`, `active_lanes`, `active_sessions`, `log_dir_bytes`（定期更新キャッシュ）
   - `rss_mb` / `cpu_pct`（既知 PID 限定更新キャッシュ。取得不能なら省略）

**Acceptance Criteria:**
- [ ] `/api/health` ハンドラ内で新規 HTTP 通信・`refresh_all()` を実行しない
- [ ] 既存キーの削除・型変更をしない（旧 `vp-app` / `.mise/tasks/app/swap` を壊さない）
- [ ] `bokka` の `/slots` 非対応 backend（例: 一部外部 OpenAI 互換サーバー）でも `n_ctx` / `is_processing` 省略のみで正常動作する

### REQ-MON-003: Bokka / モデル推論メトリクス（`target="vantage_point::bokka"`）

```kdl
info ts="2026-12-29T15:02:10.123Z" service="vp-daemon" target="vantage_point::bokka" role="session-naming" brain="local" model="sarashina2.2-3b-instruct-v0.1-Q4_K_M" outcome="ok" elapsed_ms=152 prompt_tokens=184 completion_tokens=12 tok_per_s=78.9 "bokka infer ok"
warn ts="2026-12-29T15:02:18.004Z" service="vp-daemon" target="vantage_point::bokka" role="session-naming" brain="local" model="plamo-3-0.8b-fin-instruct.Q8_0" outcome="skipped" reason="empty_raw" elapsed_ms=213 completion_tokens=64 "bokka infer skipped"
```

| フィールド | 型 | 値・意味 |
|---|---|---|
| `role` | string | `session-naming` / `topic-shift` 等 |
| `brain` | string | `local` / `cloud` |
| `model` | string | 実行モデル識別子 |
| `outcome` | string | `ok` / `skipped` / `error` / `timeout` |
| `reason` | string | optional（`empty_raw` / `http_400` / `manual_protected` / `unreachable` 等） |
| `elapsed_ms` | int | 呼び出し所要時間（`u64` 固定） |
| `prompt_tokens` / `completion_tokens` | int | optional（応答 `usage` がある時のみ） |
| `tok_per_s` | float | optional（計算できる時のみ） |
| `repo` / `lane` / `session` | standard | 対象セッションが分かれば付与 |

**Acceptance Criteria:**
- [ ] 会話本文・プロンプト・推論結果・API キーを記録しない（[spec 04 REQ-CLOG-003](04-chronista-common-log.md#req-clog-003-本文ダンプ禁止と秘匿境界)）
- [ ] 同一イベントを `observation/bokka.jsonl` へ二重書きしない

### REQ-MON-004: AI Engine ライフサイクル・ターンメトリクス（`target="vantage_point::engine"`）

```kdl
warn ts="2026-12-29T15:03:00.456Z" service="vp-daemon" target="vantage_point::engine" engine="codex" mode="gui" event="spawn_err" elapsed_ms=1240 repo="vantage-point" lane="lead" session=102 err="app-server exited" "engine spawn failed"
```

| フィールド | 型 | 値・意味 |
|---|---|---|
| `engine` | string | `claude` / `codex` / `agy` / `grok` / `opencode` / `muse` / `vpcode` |
| `mode` | string | `tui` / `gui` |
| `event` | string | `spawn_ok` / `spawn_err` / `turn_done` / `turn_err` / `disconnect` |
| `elapsed_ms` | int | optional（`u64` 固定） |
| `err` | string | optional（秘匿値マスク済み・短縮） |

### REQ-MON-005: `vp stats` CLI（人間 & AI Agent の共通入口）

`vp logs` の兄弟コマンドとして `vp stats [--since 1h|24h] [--service S] [--json]` を提供する。

1. **Live Snapshot**: `vp-daemon`（PID / uptime / CPU / RSS / repos / log 容量）、`vp-app`（実行時オンデマンド PID 限定 CPU / RSS）、`bokka`（`ok|degraded|down` / state / model / PID / RSS / `n_ctx` / `is_processing` / `probe_ms`）、`hub` / `devices` / `link`
2. **Bokka / Models**: `role × brain × model` ごとの `calls / ok / skip / err / avg ms / p95 ms / top reason`
3. **Engines**: `engine × mode` ごとの `spawn_ok / spawn_err / turn_done / turn_err / err rate / top err`
4. **Daemon RPC**: 既存 `rpc ...` ログから遅い・失敗の多い method 上位（`count / err / p50 / p95`）
5. **Logs**: サービス別 `.kdl.log*` 合計バイト数・ファイル数

**Acceptance Criteria:**
- [ ] `--json` で構造化 JSON を 1 回出力する
- [ ] daemon 未起動時でもログ由来の集計は実行でき、Live Snapshot のみ `down` と表示する
- [ ] `vp logs` の KDL v2 読み取り・全順序ソート基盤（`club_kdl::Document::parse`）を再利用し、独自パーサーを作らない

### REQ-MON-006: 利用時差分 SQLite 索引（`log-index.sqlite`）

`vp stats` や将来の GUI ダッシュボードが、数日分・複数サービスの `*.kdl.log*` を毎回フルスキャンしないよう、**利用時にだけ増分同期する派生 SQLite** を置く。

- 既存依存 `rusqlite = "0.41"`（`crates/vantage-point/Cargo.toml:98`）を再利用し、新規依存ゼロで実装する
- 最小テーブル構成:
  - `meta(schema_version)` — 版が合わなければ全テーブルを作り直す
  - `cursors(path PRIMARY KEY, ino, offset, updated_at)` — `(ino, offset)` 変化時のみ未読末尾から差分取込。ファイル消失・縮小時は該当 cursor と行を整理
  - `events(ts_ms, level, service, target, trace_id, role, brain, model, engine, mode, event, outcome, reason, elapsed_ms, bytes, repo, lane, session, err, msg)` — `ts_ms` / `(service, target, ts_ms)` / `trace_id` に索引
- 同期は `*.kdl.log`（[spec 04](04-chronista-common-log.md)）の `club_kdl::Document::parse` を通して行い、独自パーサーを作らない

**Acceptance Criteria:**
- [ ] `log-index.sqlite` を削除しても次回の `vp stats` 実行で `*.kdl.log` から 100% 再構築される
- [ ] 2 回目以降の `vp stats` は前回以降に追記されたバイト分だけを取り込む（フルスキャンしない）
- [ ] SQLite への書込が競合／失敗しても `vp-daemon` 本体には波及せず、`vp stats` がエラーまたは非キャッシュフォールバックで完結する

## Migration Plan

1. **Step 1（本 Spec / 議論中）**: `docs/spec/05-chronista-monitoring.md` と Board Blueprint で設計判断（Q1–Q4）を確定
2. **Step M1（単一正本 probe + 計測点 + `/api/health` キャッシュ拡張）**:
   - `vp-bokka` `supervisor` に `/slots`・`probe_ms` キャッシュを統合
   - `/api/health` へキャッシュ読み取りのみの `services.bokka` / `process` を additive 追加
   - `vantage_point::bokka` / `vantage_point::engine` イベントを `vp-daemon.kdl.log` へ追加
3. **Step M2（派生 SQLite 索引 + `vp stats [--since] [--json]` CLI）**:
   - 既存 `rusqlite = "0.41"` で利用時差分 `log-index.sqlite` を実装し、`vp logs` の KDL parse 基盤を再利用
   - `vp stats [--since] [--json]` で Live Snapshot + ウィンドウ集計を実装
   - dogfood で Sarashina・`codex` 起動エラー・`vp-app` CPU を実測
4. **Step M3（Cross-repo 語彙統一・Phase 2/3 判断）**:
   - `chronista-hub` / `creo-memories` と `ok | degraded | down` 語彙を共有し、GUI カードや Watchdog 通知の要否を実戦感から判断

## Decisions（2026-12-30 合意済み）

1. **CLI コマンド名**: **`vp stats`**（`--since`, `--json`）
2. **派生 SQLite 索引の置き場所**: **`${XDG_CACHE_HOME:-~/.cache}/chronista/log-index.sqlite`**（`rusqlite = "0.41"` 再利用、SurrealDB 非依存、消しても再構築可。大規模 OLAP は外部 `duckdb` CLI 連携 opt-in）
3. **`llama-server` `--metrics`**: **有効化**し、`bokka supervisor` の単一 probe で KV cache 使用率・累計トークン数等も取り込む
4. **OS プロセス資源計測**: **`sysinfo` を `vantage-point` の直接依存に昇格**し、既知 PID 限定 refresh で使う（`refresh_all()` 不使用）
5. **異常の見える化**: **Phase 1 は CLI（`vp stats`）のみ → Phase 2 で VP の小さなステータスドット（`degraded` のみ強調）**（Phase 3 で cooldown 付き通知を別途判断）

## Status log

- 2026-12-30 (Rev 1): `vp-app` 64.9% CPU / `llama-server` RSS 10.8 MB・`/health`・`/slots` の実測をもとに Draft 作成。
- 2026-12-30 (Rev 2): 既存コード点検で見えた 5 点の違和感（`observation/*.jsonl` 二重化回避、`/api/health` 外部 I/O ゼロ、`bokka supervisor` probe 単一正本化、`sysinfo` PID 限定/オンデマンド、Cross-repo `ok|degraded|down` 語彙）と `creo-memories` 30s timeout 連鎖の実例を反映。
- 2026-12-30 (Rev 3): 「書く時は File SoT、利用する時だけ DB から」方針を採用し、本体 SurrealDB 非依存の派生 SQLite 索引（`rusqlite = "0.41"` 再利用・`log-index.sqlite`）を `REQ-MON-006` として追記。
- 2026-12-30 (Agreed): mako と Q1–Q5 を確定（`vp stats` / `~/.cache/chronista/log-index.sqlite` / `llama-server --metrics` 有効化 / `sysinfo` 直接依存化 PID 限定 / Phase 1 CLI → Phase 2 ステータスドット）。外部 DuckDB opt-in 住み分けも記録。
