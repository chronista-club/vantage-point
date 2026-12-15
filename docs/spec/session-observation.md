# Session Observation — 保存済み会話を読む

> **Status**: Draft
> **Related**: `mem_1Ci37fbsHDP6MmFxyGiGg7`
> **対象**: `crates/vantage-point/src/observation/`

## Abstract

同じ OS ユーザーの Vantage Point に属する repo・lane・session と World を、対象の agent を起こさずに list / inspect / read する。観測は担当交代と独立する。

## Motivation

使用枠で止まった agent の最後の指示、返答、tool の根拠を、隣の agent が安全に引き継ぐため。GUI の会話を開く経路は engine を起動し得るので、独立した読取経路が必要。

## Scope

- 同一 PC・同一 OS ユーザーの VP session。World は通常の session として含む。bokka は会話 session を持たない service として能力を明示する。
- 既存の VP 記録と engine native 履歴。元記録の保存期間は保証しない。
- 停止中・終了済み・作業中の記録。作業中の観測は固定 snapshot を返し、更新は新しい inspect で明示する。
- 可視の user / assistant 発言、tool 引数・結果、ログ。既知の秘密形式を mask する。非公開の内部推論は返さない。

## Requirements

1. `list` は出典、engine、記録の有無、欠落・未対応を区別する。識別できない出典を一つの会話に統合しない。
2. `inspect` は現在地を少数の根拠付き item と snapshot の境界で返す。実行状態や git 差分を会話だけから推測しない。
3. `read` は bounded な結果と opaque cursor で古い範囲へ進む。tool 開始のみ、結果欠落、時刻不明をそのまま表す。
4. 追記は snapshot を動かさない。元記録の削除、置換、切詰め、過去行の変更、registry の会話 ID 変更は失効を返す。別の記録へ自動で切り替えない。
5. CLI / MCP / GUI は同じ reader と mask を使う。GUI は観測専用 Pane で「最新を読む」によってのみ更新する。
6. 観測は対象 agent の起動、入力、推論、focus 変更を一切行わない。

## 初版の非対象

別 PC、ライブ追従、常時要約、履歴の二重保存、保存期間保証、自動担当交代。

## 現時点の制約

- native 記録だけが残り registry が消えた対象は読めるが、過去の repo / lane と削除・再作成の世代は確認できない。所属は `unknown` とする。
- World の状態は残存する daemon ログの該当行で示し、ログにない起動・停止は断定しない。bokka CLI と vpcode process の状態遷移はこの版から記録する。過去の実行、vpcode 内部の model load・個別推論の成否は復元できない。
- 観測は CLI / MCP のプロセス内 reader と、GUI から同一 OS ユーザーで起動する `vp observe` を使う。daemon のネットワーク channel には公開しない。OS ファイル権限を読取境界とする。
