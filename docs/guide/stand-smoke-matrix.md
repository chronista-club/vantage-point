# Engine スモーク行列 — エンジン横断の動作チェック

> **Updated**: 2026-12-08
> **Status**: living checklist。実装上の対応と実機観測を分ける。

ファイル名は既存リンクのため維持する。現行の呼称は agent / engine / mode。
旧 engine の実測記録は git 履歴に保全し、現行能力表の根拠には使わない。

## コード上の対応表

正本は [conversation/engine.rs](../../crates/vantage-point/src/conversation/engine.rs) の
`EngineKind::ALL` / `from_agent` / `chat_capable` / `tui_agent_capable` / `image_capable`。
TUI 起動は [repo/agent_spawner.rs](../../crates/vantage-point/src/repo/agent_spawner.rs)、
ACP は [conversation/acp_host.rs](../../crates/vantage-point/src/conversation/acp_host.rs)。

| agent | TUI agent | GUI chat | GUI 画像入力 | GUI host |
|---|:---:|:---:|:---:|---|
| `claude` | 対応 | 対応 | 対応 | stream-json |
| `codex` | 対応 | 対応 | 対応 | app-server |
| `grok` | 対応 | 対応 | 対応 | ACP |
| `opencode` | 対応 | 対応 | 非対応 | ACP |
| `agy` | 対応 | 対応 | 対応 | ACP |
| `muse` | 対応 | 対応 | 対応 | ACP |
| `vpcode` | 非対応（shell） | 対応 | 非対応 | 内部 engine / VCP |
| `shell` | shell のみ | 非対応 | 非対応 | engine なし |

この表は VP の能力表明であり、インストール済み CLI の version・認証・権限・実機動作の保証ではない。
model / effort / permission の選択肢は engine 固有の設定・動的 catalog で確認する。
mode を変えても同じ会話を再開できるかは engine ごとの resume 経路と実機の両方で確かめる。

## 検証する層

| 層 | 検証対象 | 証拠 |
|---|---|---|
| A. 名前・能力 | engine 名の roundtrip、chat / TUI / 画像の可否 | Rust の単体テスト |
| B. 起動・再開 | engine command、session ID、休眠復帰、失敗時の状態 | fixture テストと実 CLI |
| C. 表示・対話 | PTY / GUI chat、日本語、stream、中断、mode 切替 | 実機の手順・ログ・画面 |
| D. tool | Shell / Read / Write / MCP / wire の実効権限 | その session 内での実行結果 |

## 実機チェックリスト

検証用 lane / session を使い、通常作業の再起動や削除を混ぜない。

- [ ] GUI（または `vp flow handoff`）から対象 agent の lane を作り、表示名と mode を確認する。`vp lane new` は engine を持たない worktree を作るだけなので、この確認には使えない。
- [ ] CLI 不在・認証待ち・起動失敗が、成功状態と区別できる。
- [ ] 短い発話、長文、日本語、stream 応答、中断が期待どおり動く。
- [ ] lane / session の切替後も対象の会話を再開する。新規 session は別の会話になる。
- [ ] chat 対応 engine は TUI / GUI 往復時の会話・設定の扱いを記録する。
- [ ] 許可された再起動確認では、engine 名・session ID・履歴が意図どおり復帰する。
- [ ] GUI 画像入力は対応 engine だけで試し、認識結果とエラーを記録する。
- [ ] command の wire を受信・処理し、元 message を ack する。補助 session に root の通知が混入しない。

## tool 自己診断

engine 内の agent に次を依頼する。MCP のホスト固有の呼び出し名は、その環境で見つかった名前を使う。
認証操作や承認設定の変更は診断のために強制しない。

```text
VP の実機スモークです。各操作の成功・失敗・実際のエラーを記録してください。
1. Shell で作業ディレクトリを確認する。
2. repo の任意のテキストファイルを読む。
3. 自分専用の一時ファイルを書き、読んでから削除する。
4. VP の MCP 接続状態と利用可能な tool を調べる。
5. show で検証用 board item を作り、確認後その item を削除する。
6. wire_inbox と list_lanes を読む。
7. Creo Memories の接続状態を確認する（再認証は開始しない）。
拒否と通信失敗を分けてください。ユーザー拒否と自動拒否を区別できなければ不明と記録してください。
```

## 記録テンプレート

| 日付 / commit / OS / CLI version | agent・session・mode | 項目 | 結果・実出力 | 制限か不具合か / 未確認 |
|---|---|---|---|---|
| 記入時に実測 | 対象を記入 | A〜D | 未実施 | 未確認 |

engine 追加・大きな console 変更では、能力表と fixture を更新し、実機結果をこの形式で添える。
この文書更新自体は新しい実機スモーク結果を追加するものではない。

参照: [design 37](../design/37-echoes-two-axes.md)、[design 38](../design/38-lane-multi-session.md)、
[agy ACP](../design/88-agy-acp-host.md)、[Muse ACP](../design/91-muse-acp-host.md)、
[wire delivery](../design/93-wire-native-delivery.md)。
