# 100. draw.io（`.drawio`）対応 — R-Rail `Code` の XML 表示と Board の図版閲覧

> **Status**: Active
> **Task**: `mem_1Ci6epYv3nRELq38xZGD9o`（関連: `mem_1Ci4VnncTr6uNKpu4m1XRd` — `diagram` スキルの決定）
> **対象**: `crates/vp-app/src/drawio.rs`、`crates/vp-app/src/ui/board_pane.rs`、`crates/vp-app/src/ui/rrail.rs`、
> `crates/vp-app/src/ui/mod.rs`、`crates/vp-app/src/file_explorer.rs`、`crates/vantage-point/src/protocol/messages.rs`、
> `crates/vantage-point/src/repo/board.rs`、`crates/vantage-point/src/db/board.rs`、`crates/vantage-point/src/commands/pane.rs`、
> `crates/vantage-point/src/mcp/canvas.rs`

## Abstract

各プロジェクトは `.drawio` の原本（複数ページ可）と閲覧用の `.svg` を保管する（`diagram` スキル）。
VP はそれを**開く・Board に表示する導線**を担う。編集は外部の draw.io デスクトップアプリに任せ、
VP 内でのインライン編集はしない。

- R-Rail `Code` では `.drawio` を XML テキストとして表示・Copy できる（中身はテキスト）
- Board では各ページを SVG で閲覧し、ページ切替・ズーム・パンができる
- 外部の draw.io で保存すると Board の表示が追従する
- 外部ネットワーク通信はしない（Board の CSP `connect-src 'none'` を維持）

## 1. 開く 3 入口

| 入口 | 振る舞い |
|---|---|
| R-Rail `Code` ヘッダー（`.drawio` / `.drawio.svg` / `.drawio.xml` の時だけ） | `Board`: アクティブ lane の Board に貼って開く。`draw.io`: 外部アプリで開く |
| Chat / Markdown の `file://…/foo.drawio` リンク | 行指定が無ければ Board に貼る。`#L10` 等の行指定があれば従来どおり `Code` で XML を開く（`drawio::file_link_action`） |
| CLI `vp pane show --file foo.drawio` / MCP `show`（`content_type: "drawio"`） | daemon が drawio item として保存・配信する |

CLI は `--file <PATH>` を足し、位置引数の content を省略可にした。`--format` 省略時は
`--file` の拡張子から drawio を推定する（他は従来どおり markdown）。MCP `show` は `source_path` を足した。
`content` は必須のまま（既存の契約テストを保つ）で、drawio かつ `content` が空なら `source_path` のファイルを読む。

## 2. wire 契約（daemon ⇄ GUI）

```text
RepoMessage::Show { content: Content::Drawio { xml, source_path? }, … }
   wire: {"type":"show", "content":{"drawio":{"xml":"<mxfile…>","source_path":"/abs/a.drawio"}}, …}
BoardItem { …, contentType: "drawio", sourcePath?: "/abs/a.drawio" }
```

- `Content::Drawio` は外部タグ付き enum の新 variant。**旧 payload は新 daemon でそのまま通る**
- `BoardItem.source_path` は `#[serde(default, skip_serializing_if = "Option::is_none")]`。旧 item は path 無しで読め、path 無しの item は wire に `sourcePath` を出さない
- `board_update` は SurrealQL で item object を組み立て直すので、`sourcePath: $it.sourcePath` を明示的に引き継ぐ（落とすと元ファイルとの紐づけが消える。`drawio_show_keeps_source_path_through_update` で固定）
- `board_update` の `content_type` に `drawio` を許す

### 新旧の組み合わせ

| GUI | daemon | 結果 |
|---|---|---|
| 新 | 新 | すべての導線が動く |
| 新 | 旧（未再起動） | R-Rail `Code` の XML 表示・Copy・`draw.io` 起動は GUI 単独で動く。`Board` ボタン / チャットリンクの `show` は旧 daemon が `Invalid RepoMessage` で明示的に拒み、GUI は warn ログを残すだけ（既存 item・既存の board RPC は壊れない） |
| 旧 | 新 | drawio item は未知の `content_type` として Text 表示（XML がそのまま見える）。`sourcePath` は無視される |

daemon 側の型拡張は `protocol/messages.rs`・`repo/board.rs`・`db/board.rs`・`commands/pane.rs`・`mcp/canvas.rs` に閉じる。
GUI 側の描画・書き出し・外部起動はすべて `vp-app` に閉じ、daemon は SVG を作らない。

## 3. Board での描画

```text
drawio item 選択
  ├─ DrawioBoardState::view(item)        … 元ファイルの最新内容 > item.content、ページ範囲に clamp、render_cache_key
  ├─ ensure_drawio_render (未書き出しなら)  … tokio spawn_blocking で drawio::render_page → 結果を renders に入れて notify
  │     ① キャッシュ <state>/scratch/drawio-board/<sha256>-p<N>.svg があれば使う
  │     ② draw.io CLI があれば --export --format svg --page-index <N+1> --timeout 60 で書き出す
  │     ③ 無ければ（または失敗）1 ページ目に限り元ファイル隣の <stem>.drawio.svg / <stem>.svg
  │     ④ それも無ければ Unavailable(理由) → ページ一覧と案内のカード
  ├─ ensure_drawio_watch (sourcePath があれば) … 1.5 秒ごとに mtime を見て、変われば読み直して live に入れる
  └─ 子 WebView: drawio_stage_html / drawio_notice_html
```

- **ページ抽出**は `roxmltree` を `allow_dtd: false` で使う。DTD・外部エンティティは最初から拒否する。
  `<mxfile>` の `<diagram name>` を順に拾い、名前が無ければ `Page-N`。素の `<mxGraphModel>` は 1 ページ。
  `.drawio.svg` は root の `content` 属性に埋め込まれた `<mxfile>` を取り出す（`normalize_mxfile`）
- **SVG は `<img src="data:image/svg+xml;base64,…">` で載せる**。画像としての SVG はスクリプトを実行しないので、
  リポジトリ内の SVG に `<script>` があっても Board のズーム用インライン JS と同じ文脈で動かない。図版は白い「紙」の上に置く
- **ズーム・パン**はステージ内の JS（ボタン −/＋/Fit/1:1、Cmd・Ctrl + ホイール、ドラッグ、ホイール、`+` `-` `0` `f` キー）
- **ページ切替**はメタバーの下の GPUI ボタン列（2 ページ以上の時だけ）
- **書き出しキャッシュ**のキーは入力内容の SHA-256 + ページ番号。書き出すたびに新しい順 64 個へ剪定し、
  `<state>/scratch/` 配下なので 7 日より古いものは daemon の scratch GC も回収する。CLI への入力は内容ハッシュ名の一時
  `.drawio` を書いて渡し、書き出し後に消す
- **追従**: 見張りは選択が他へ移る・Board を閉じる・Reload で止まる（世代カウンタ）。Reload は最新内容を捨てて即時に読み直す
- 書き出しはバックグラウンド（tokio の blocking pool）で走り、UI スレッドは塞がない。結果の memo は 32 件で一旦捨てる

## 4. 外部の draw.io で開く

`drawio::external_open_plan` が上から順に試す段取りを作り、`open_externally` が成功した所で止める。

| OS | 段取り |
|---|---|
| macOS | `open -a draw.io <path>` → `open <path>`（既定の関連付け） |
| Windows | `%ProgramFiles%\draw.io\draw.io.exe` 等の実在するもの → `cmd /C start "" <path>` |
| その他 | PATH の `drawio` / `draw.io` → `xdg-open <path>` |

CLI の候補（`drawio_cli_candidates`）は macOS の `/Applications` と `~/Applications` の `draw.io.app`、Windows の
`%ProgramFiles%` / `%LOCALAPPDATA%\Programs`、PATH の `drawio` / `draw.io`（brew cask の wrapper を含む）。

## 5. やらないこと

- VP 内でのインライン編集（draw.io の embed モードは外部通信を伴う）
- daemon での SVG 書き出し（GUI の無い環境に draw.io を要求しない）
- 2 ページ目以降を隣の `.svg`（= 1 ページ目の絵）で代用すること

## Status log

- 2026-12-17: 初版。R-Rail `Code` の XML 表示と図版導線、チャットリンクの振り分け、CLI `--file` / MCP `source_path`、
  Board のページ切替・ズーム・パン・外部起動・保存追従を実装（`drawio-support`）
