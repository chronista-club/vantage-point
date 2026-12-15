# 保存済み session の観測

別の agent の会話記録を、対象を起こさずに読む。CLI、MCP の `observation_list` / `observation_inspect` / `observation_read`、GUI の Observation Pane は同じ読取実装を使う。

```sh
vp observe list
vp observe inspect '<list の target id>'
vp observe read '<inspect の snapshot>' --limit 20
vp observe read '<read の next_cursor>' --limit 20
```

`list` は同じ OS ユーザーの VP registry に残る全 repo / lane / session を対象とする。`availability` が `readable` の記録だけ `inspect` できる。初版の native reader は agy に対応し、他の engine は `unsupported`、記録が見つからない対象は `missing` と表示する。World は通常の session として列挙し、bokka は `no_conversation` の service として列挙する。

`inspect` は最新の保存済み範囲から少数の item と固定 snapshot を返す。`read` は古い記録へ進む。追記は既存 snapshot に含まれないため、新しい範囲を見るときは再度 `inspect` する。元記録や会話 ID が変わると `snapshot_invalid` になる。その場合は `list` から対象を選び直す。

GUI では workspace の「Observe」を押して Observation Pane を開き、対象を選ぶ。「古い記録を読む」で遡り、「最新を読む」で新しい snapshot を取得する。対象の chat、console、focus は操作しない。

結果は保存済みの可視 field に限る。agy では user / assistant 本文と tool の引数・結果を読む。内部推論や未解釈 step は本文を返さず、位置と `content_unavailable`、ページ内の件数を `coverage` に示す。既知の秘密形式は伏せるが、すべての秘密を検出する保証はない。記録のない部分や保存前の生成中本文は復元できない。

読取の資源上限は agy の 1 step が 1 MiB、snapshot 全体が 128 MiB。超える場合は `record_too_large` を返す。各可視本文・tool 引数は最大 8192 bytes に切り詰め、item の `truncated` で示す。
