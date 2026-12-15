# 100. Session Observation

> **Status**: Draft
> **Related**: [spec](../spec/session-observation.md)、`mem_1Ci37fbsHDP6MmFxyGiGg7`
> **対象**: `crates/vantage-point/src/observation/`、`crates/vantage-point/schema/vp-observation.kdl`

## Abstract

Unison 上の独立した観測契約を KDL で定義する。VP の読取核は保存済み記録だけを開き、engine の spawn / resume / session focus を参照しない。

## 記録能力（2026-12-15、この Mac の実物と実装から）

| engine / service | 非起動で読める記録 | identity と世代 | 欠落・制限 |
| --- | --- | --- | --- |
| Claude | `~/.claude/projects/*/<conversation>.jsonl`、VP registry | registry の conversation UUID と transcript 名。file identity は dev/inode | flush 前の生成中本文は未記録。tool 結果は transcript に残る範囲 |
| Codex | `~/.codex/sessions/YYYY/MM/DD/rollout-*<thread>.jsonl[.zst]`、VP registry | thread UUID。rollout file は別実行単位 | 一部は圧縮。非公開 reasoning は除外 |
| agy | `~/.gemini/antigravity-cli/conversations/<conversation>.db`、VP registry | registry の UUID と DB 名、trajectory_meta.cascade_id。row index が記録位置 | protobuf の可視 field だけを読む。未解釈 step は coverage に残す |
| Grok | `~/.grok/sessions/<cwd>/<id>/{chat_history,events}.jsonl`、VP registry | ID と cwd | 二つの記録を安易に統合しない。native schema の可視 field のみ |
| OpenCode | `~/.local/share/opencode/opencode.db`、VP registry | `ses_...`、DB の session / message / part | native DB の schema 変更を検出して未対応にする |
| Muse | `~/.local/share/muse/sessions/YYYY/MM/DD/<id>/session.jsonl`、VP registry | session UUID と file | 補助 log / tool-output は別出典。対応不明なら統合しない |
| vpcode | VP `conversation_replay/<repo>__<label>.jsonl` | repo + lane + session key、file identity | 最大 2 MiB で古い行を切詰める。現時点で残る範囲だけ |
| World | `world/lead` の通常 session registry と engine native 履歴 | 通常 session と同じ | World 固有の別会話形式はない |
| bokka | 会話記録なし | service `vp-bokka` | モデル荷揚げの service。list に「会話なし」を明示 |

## Architecture

`list → inspect → read` の共通 reader を CLI / MCP / GUI が呼ぶ。Data は target、record identity、snapshot、coverage。Calculations は可視 field の選択、整列、ページ化、mask。Actions は registry/native file の read-only open と GUI 描画。観測 API は `conversation_demand_start` を使わない。同 method は `ensure_chat_engine` を呼び得る。独立した `vp-observation.kdl` を契約の正本とし、daemon の runtime discovery 用 `vp-daemon.kdl` に同じ channel を記述する。

## Snapshot と cursor

snapshot は対象 ID、出典、会話 ID、記録の file identity、上限位置、上限までの digest を固定する。cursor はこれらと次位置を持つ opaque 値。後続 read は保存済み prefix を再検算する。追記は許し、上限外の item は返さない。削除・置換・切詰め・過去の変更は `snapshot_invalid`。registry が別 conversation を指していても cursor の出典を勝手に替えない。

agy の SQLite は read-only transaction で開く。WAL sidecar があれば `mode=ro` で未 checkpoint step を含めて読む。sidecar がない停止済み WAL DB は `mode=ro` が開けないため `immutable=1` で読む。digest とページ取得は同じ transaction 内で行う。各 read は prefix を再走査するため、1 step 1 MiB・prefix 合計 128 MiB を超える記録を `record_too_large` として明示する。

## やってはいけない

- UI chat の attach / demand を観測に流用しない。engine が起きる。
- Claude/Codex/agy 等の native 履歴にある内部推論・system prompt を可視発言として返さない。
- 共有 checkout の現在の git 状態を、ある session の実行結果だと断定しない。
- 同じ時刻らしいという理由で VP replay と native 履歴を一つの全順序にしない。

## Status log

- 2026-12-15: 実記録の場所と agy #10 の protobuf field を調査し、初版設計を起こした。
- 2026-12-15: CLI/MCP/GUI の入口を共通 reader に接続。実 #10 で inspect/read を確認し、独立レビューの指摘に従って read transaction、安定した list 順序、GUI の coverage 表示、読取上限を追加した。
