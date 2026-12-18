# 保存済み session の観測

別の agent の会話記録を、対象を起こさずに読む。CLI、MCP の `observation_list` / `observation_inspect` / `observation_read`、GUI の Lane Summary は同じローカル読取実装を使う。GUI は同じ OS ユーザーで `vp observe` を起動する。

```sh
vp observe list
vp observe inspect '<list の target id>'
vp observe read '<inspect の snapshot>' --limit 20
vp observe read '<read の next_cursor>' --limit 20
```

`list` は VP registry と保存済みの native 記録を列挙する。registry との対応が失われた記録は `repo` / `lane` を `unknown`、`availability` を `readable_source_only` として返し、所属を推測しない。`readable` と `readable_source_only` は `inspect` できる。見つからない記録は `missing`、読取形式が未対応なら `unsupported`。World の daemon ログは現行・ローテーション済みファイルごとに service 対象となる。bokka CLI と vpcode process はこの版で記録した操作・状態遷移があれば読める。記録前は `no_record` と示す。

`inspect` は最新の保存済み範囲から少数の item と固定 snapshot を返す。`read` は古い記録へ進む。追記は既存 snapshot に含まれないため、新しい範囲を見るときは再度 `inspect` する。元記録や会話 ID が変わると `snapshot_invalid` になる。その場合は `list` から対象を選び直す。

GUI では workspace 右上のメガフォンのアイコン（`⇧⌘O`、Windows / Linux は `Ctrl+Shift+O`）で Lane Summary を開き、対象を選ぶ（Windows / Linux の `Ctrl+Shift+O` は console にフォーカスがある間は console へ渡す）。一覧は Repo / Lane・セッション名・`#session`・engine を上段に、読取状態（`読取可` / `記録なし` など）と出典の種別を下段に出す。記録は話者ごとのラベルと左の線で分け、tool の引数と結果は 140 文字で 1 行に詰め、時刻はローカル時刻で短く（今日なら `HH:MM`）示す。「古い記録を読む」で遡り、「最新を読む」で新しい snapshot を取得する。対象の chat、console、focus は操作しない。

結果は保存済みの可視 field に限る。agy は user / assistant 本文と tool の引数・結果、Claude / Codex / Grok / Muse は可視発話、OpenCode は user / assistant の text part を読む。Codex の `.jsonl.zst` も対象。VP replay は可視 event、vpcode transcript は user / assistant 本文を読む。World は daemon ログ内の該当行だけを読む。bokka は CLI の開始・成功・失敗、vpcode は process 起動・ready・error・終了の記録のみ。内部推論や未解釈行は出さず、除外件数や読取範囲を `coverage` に示す。agy / OpenCode の未解釈 item は `content_unavailable` で示す。既知の秘密形式は伏せるが、すべての秘密を検出する保証はない。記録のない部分や保存前の生成中本文は復元できない。

読取の資源上限は agy の 1 step が 1 MiB、snapshot 全体が 128 MiB。JSONL は展開後 128 MiB、1 行 1 MiB。超える場合は `record_too_large` を返す。各可視本文・tool 引数は最大 8192 bytes に切り詰め、item の `truncated` で示す。
