# 100. Session Observation

> **Status**: Draft
> **Related**: [spec](../spec/session-observation.md)、`mem_1Ci37fbsHDP6MmFxyGiGg7`
> **対象**: `crates/vantage-point/src/observation/`、`crates/vp-app/src/ui/observation.rs`

## Abstract

CLI / MCP / GUI は同じローカル reader から保存済み記録を読む。engine の spawn / resume / session focus を参照しない。

## 記録能力（2026-12-15、この Mac の実物と実装から）

| engine / service | 非起動で読める記録 | identity と世代 | 欠落・制限 |
| --- | --- | --- | --- |
| Claude | `~/.claude/projects/*/<conversation>.jsonl`、VP registry | registry の conversation UUID と transcript 名。file identity は dev/inode | flush 前の生成中本文は未記録。tool 結果は transcript に残る範囲 |
| Codex | `~/.codex/sessions/YYYY/MM/DD/rollout-*<thread>.jsonl[.zst]`、VP registry | thread UUID。rollout file は別実行単位 | 一部は圧縮。非公開 reasoning は除外 |
| agy | `~/.gemini/antigravity-cli/conversations/<conversation>.db`、VP registry | registry の UUID と DB 名、trajectory_meta.cascade_id。row index が記録位置 | protobuf の可視 field だけを読む。未解釈 step は coverage に残す |
| Grok | `~/.grok/sessions/<cwd>/<id>/{chat_history,events}.jsonl`、VP registry | ID と cwd | 二つの記録を安易に統合しない。native schema の可視 field のみ |
| OpenCode | `~/.local/share/opencode/opencode.db`、VP registry | `ses_...`、DB の session / message / part | native DB の schema 変更を検出して未対応にする |
| Muse | `~/.local/share/muse/sessions/YYYY/MM/DD/<id>/session.jsonl`、VP registry | session UUID と file | 補助 log / tool-output は別出典。対応不明なら統合しない |
| vpcode / VP replay | `vpcode_transcript/*.jsonl` と `conversation_replay/*.jsonl` | ファイルごとに別 target。所属が解けなければ `unknown` | replay は最大 2 MiB で古い行を切詰める。二つの記録を統合しない |
| World | 通常 session の native 記録と `daemon.kdl.log[.1-.5]` | session とログを別 target にする | daemon 状態は該当ログ行からのみ読める。実行中状態は推測しない |
| bokka | この版から `observation/bokka.jsonl` に CLI 操作の開始・成功・失敗を記録 | service `bokka`。記録前は `no_record` | daemon ログ中の `bokka` は同名 sub-lane、`model` は他 engine の記録も含むため、歩荷くんの成否に転用しない |
| vpcode process | この版から `observation/vpcode.jsonl` に process 起動、ready、runtime error、終了を記録 | service `vpcode`。記録前は `no_record` | `ready` は protocol 応答であり、内部 model load や全推論の成功保証ではない |

## Architecture

`list → inspect → read` の共通 reader を CLI / MCP が直接呼び、GUI は同じ OS ユーザーでローカル `vp observe` subprocess を呼ぶ。Data は target、record identity、snapshot、coverage。Calculations は可視 field の選択、整列、ページ化、mask。Actions は registry/native file の read-only open と GUI 描画。観測は daemon / Unison channel と `conversation_demand_start` を使わない。

registry が消えた native 記録は出典パスを含む ID で個別に列挙し、repo / lane は `unknown` とする。同じ conversation ID の別ファイルも統合しない。現在の registry に記録されない過去の所属や session 世代を後から断定しない。将来の削除・再作成を識別するには、遷移時に永続 index を記録する必要がある。

Unison の既存 QUIC endpoint には同一 OS ユーザー確認がないため、観測 channel は daemon schema と runtime から除外する。ローカルファイル権限を読取境界とし、追加の認証情報は作らない。

## Snapshot と cursor

snapshot は対象 ID、出典、会話 ID、記録の file identity、上限位置、上限までの digest を固定する。cursor はこれらと次位置を持つ opaque 値。後続 read は保存済み prefix を再検算する。追記は許し、上限外の item は返さない。削除・置換・切詰め・過去の変更は `snapshot_invalid`。registry が別 conversation を指していても cursor の出典を勝手に替えない。

agy の SQLite は read-only transaction で開く。WAL sidecar があれば `mode=ro` で未 checkpoint step を含めて読む。sidecar がない停止済み WAL DB は `mode=ro` が開けないため `immutable=1` で読む。digest とページ取得は同じ transaction 内で行う。各 read は prefix を再走査するため、1 step 1 MiB・prefix 合計 128 MiB を超える記録を `record_too_large` として明示する。

JSONL は file identity と行単位の prefix digest を照合する。Codex の zstd 記録は展開後 128 MiB を上限とする。OpenCode は SQLite read-only transaction で part と message の prefix を digest に含め、role 変更も snapshot 失効にする。daemon schema に observation channel が無いことをテストする。

## やってはいけない

- UI chat の attach / demand を観測に流用しない。engine が起きる。
- Claude/Codex/agy 等の native 履歴にある内部推論・system prompt を可視発言として返さない。
- 共有 checkout の現在の git 状態を、ある session の実行結果だと断定しない。
- 同じ時刻らしいという理由で VP replay と native 履歴を一つの全順序にしない。

## Status log

- 2026-12-15: 実記録の場所と agy #10 の protobuf field を調査し、初版設計を起こした。
- 2026-12-15: CLI/MCP/GUI の入口を共通 reader に接続。実 #10 で inspect/read を確認し、独立レビューの指摘に従って read transaction、安定した list 順序、GUI の coverage 表示、読取上限を追加した。
- 2026-12-15: Claude / Codex / Grok / Muse / OpenCode、VP replay、vpcode transcript と daemon ログの個別 reader を追加。native-only の所属は `unknown` とし、過去の association は推測しない。
- 2026-12-15: bokka CLI と vpcode process の将来記録を 0600 JSONL に追加。daemon ログ中の同名 sub-lane と他 engine の model 行を bokka の成否として扱わない。
- 2026-12-16: 同一 OS ユーザーのローカル reader 方式を採用。GUI は `vp observe` を呼び、daemon の observation channel と独立 KDL を削除した。
- 2026-12-18: GUI の入口を「Observe」ボタンから Lane Summary（メガフォンのアイコン、`⇧⌘O` / `Ctrl+Shift+O`）へ変えた。表示の整形（読取状態の日本語化、話者ラベル、tool の 1 行要約、短い時刻）は `ui/observation.rs` の純粋関数で行い、reader の出力は変えない。
