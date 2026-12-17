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
- VP は外へ通信しない（Board の CSP `connect-src 'none'` を維持）。draw.io CLI が書き出し時に外から取りに行く恐れのある図は、
  許可リスト型・fail-closed の判定で CLI に渡さない（§5）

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
- daemon 再起動時の retained 種まき（`repo/state.rs` の `restore_pane_contents`）も `drawio` を `Content::Drawio`（path 無し）で戻す。XML を markdown として流さない

### 新旧の組み合わせ

| GUI | daemon | 結果 |
|---|---|---|
| 新 | 新 | すべての導線が動く |
| 新 | 旧（未再起動） | R-Rail `Code` の XML 表示・Copy・`draw.io` 起動は GUI 単独で動く。`Board` ボタン / チャットリンクの `show` は旧 daemon が `Invalid RepoMessage` で明示的に拒む。GUI は結果を待たずに Board を開き、lane の手動選択を外す（cursor 追従に戻す）ので、Board は開くが新しい item は増えず、失敗は warn ログにだけ残る（画面に error は出ない）。既存 item・既存の board RPC は壊れない |
| 旧 | 新 | drawio item は未知の `content_type` として Text 表示（XML がそのまま見える）。`sourcePath` は無視される |

daemon 側の型拡張は `protocol/messages.rs`・`repo/board.rs`・`db/board.rs`・`commands/pane.rs`・`mcp/canvas.rs` に閉じる。
GUI 側の描画・書き出し・外部起動はすべて `vp-app` に閉じ、daemon は SVG を作らない。

## 3. Board での描画

```text
drawio item 選択
  ├─ DrawioBoardState::view(item)        … 元ファイルの最新内容 > item.content、ページ範囲に clamp、render_cache_key
  ├─ ensure_drawio_render (未書き出しなら)  … tokio spawn_blocking で drawio::render_page → 結果を renders に入れて notify
  │     ① キャッシュ <state>/scratch/drawio-board/<sha256>-p<N>.svg があれば使う
  │     ② draw.io CLI があり、図に外部参照が無ければ --export --format svg --page-index <N+1> --theme light --timeout 60 で書き出す
  │     ③ 無ければ（または失敗）1 ページ目に限り元ファイル隣の <stem>.drawio.svg / <stem>.svg
  │     ④ それも無ければ Unavailable(理由) → ページ一覧と案内のカード
  ├─ ensure_drawio_watch (sourcePath があれば) … 1.5 秒ごとに mtime を見て、変われば読み直して live に入れる
  └─ 子 WebView: drawio_stage_html / drawio_notice_html
```

- **ページ抽出**は `roxmltree` を `allow_dtd: false` で使う。DTD・外部エンティティは最初から拒否する。
  `<mxfile>` の `<diagram name>` を順に拾い、名前が無ければ `Page-N`。素の `<mxGraphModel>` は 1 ページ。
  `.drawio.svg` は root の `content` 属性に埋め込まれた `<mxfile>` を取り出す（`normalize_mxfile`）。
  draw.io が書き出す `.drawio.svg` は `<!DOCTYPE svg PUBLIC "…" "…">` を持つので、**外部 DTD の参照だけの PUBLIC 宣言は
  同じ長さの空白に置き換えてから parse する**（`strip_public_doctype`）。内部 subset `[` を持つもの・SYSTEM は残して拒否させる
- **SVG は `<img src="data:image/svg+xml;base64,…">` で載せる**。画像としての SVG はスクリプトを実行しないので、
  リポジトリ内の SVG に `<script>` があっても Board のズーム用インライン JS と同じ文脈で動かない。図版は白い「紙」の上に置く
- **ズーム・パン**はステージ内の JS（ボタン −/＋/Fit/1:1、Cmd・Ctrl + ホイール、ドラッグ、ホイール、`+` `-` `0` `f` キー）
- **ページ切替**はメタバーの下の GPUI ボタン列（2 ページ以上の時だけ）
- **配色**: `--theme` の既定 `auto` は SVG に `light-dark()` を埋めて見る側の配色に任せ、Dark Mode では白い紙の上で
  線・文字が白くなる。Board は白い紙に載せるので `light` に固定する
- **書き出しキャッシュ**のキーは書き出し設定の版（`EXPORT_SETTINGS_VERSION`、現在 `v2` = light 固定）+ 入力内容の SHA-256 + ページ番号。書き出すたびに新しい順 64 個へ剪定し、
  `<state>/scratch/` 配下なので 7 日より古いものは daemon の scratch GC も回収する。CLI への入力は内容ハッシュ名の一時
  `.drawio` を書いて渡し、書き出し後に消す
- **追従**: 見張りは選択が他へ移る・Board を閉じる・Reload で止まる（世代カウンタ）。Reload は最新内容と今のページの
  書き出し結果（書き出し中を除く）を捨てて即時に読み直す（失敗した書き出しや、後から draw.io を入れた時もやり直せる）
- 書き出しはバックグラウンド（tokio の blocking pool）で走り、UI スレッドは塞がない。結果の memo は 32 件に達したら
  書き出し中（Pending）以外を捨てる（同じキーの二重書き出しを防ぐ）。board から消えた item のページ選択・最新内容も捨てる

## 4. 外部の draw.io で開く

`drawio::external_open_plan` が上から順に試す段取りを作り、`open_externally` が成功した所で止める。

| OS | 段取り |
|---|---|
| macOS | `open -a draw.io <path>` → `open <path>`（既定の関連付け） |
| Windows | `%ProgramFiles%\draw.io\draw.io.exe` 等の実在するもの → `explorer.exe <path>`（`cmd /C start` は path の `&` 等を解釈するので使わない） |
| その他 | PATH の `drawio` / `draw.io` → `xdg-open <path>` |

CLI の候補（`drawio_cli_candidates`）は macOS の `/Applications` と `~/Applications` の `draw.io.app`、Windows の
`%ProgramFiles%` / `%LOCALAPPDATA%\Programs`、PATH の `drawio` / `draw.io`（brew cask の wrapper を含む）。

## 5. 安全の境界

`source_path` は agent が MCP `show` で任意に渡せる値なので、受け口と使う直前の 2 段で絞る。

| 段 | 検査 |
|---|---|
| daemon `show` / MCP `show`（`commands::pane::check_drawio_source_path`） | 絶対 path かつ `.drawio` / `.drawio.svg` / `.drawio.xml`。外れたら拒否して item を作らない。MCP がファイルを読む時は本文に `<mxfile` / `<mxGraphModel` があることも確かめる |
| GUI の外部起動・見張り・隣の SVG 読み（`drawio::validate_source_path`） | 正規化（symlink を辿る）した先が `.drawio` 系の実在する通常ファイル。`.command` / `.app` を OS の関連付けで開かせない |

- **外から取りに行く恐れのある図は CLI に渡さない**（`drawio::has_external_resource`、許可リスト型・fail-closed）。
  draw.io CLI は Electron の別プロセスで Board の CSP が効かず、書き出し時に図の外部参照を取得する
  （実測: `image=http://…` と HTML ラベルの `<img src>` を取りに行く）。判定は次のとおり。
  - 調べる範囲: 図の**全属性と全テキスト**。圧縮形式の `<diagram>`（`encodeURIComponent` → raw deflate → base64）は展開して中も調べる。
    除外は `link` 属性（クリック時の遷移先で、書き出しでは取得されない）だけ
  - 正規化: HTML 実体参照（`&#104;` / `&#x68;` / 名前付き、二重 escape まで）・URL エンコード・CSS エスケープ（`\68`）を戻し、
    小文字化して空白・制御文字を除く。`data:<mediatype>,<本体>` の本体は除く（base64 の `/` を `//` と取り違えない）
  - 止める: `//`（`://` と protocol-relative）、`http:` `https:` `ftp:` `file:` `ws:` `wss:` `blob:` `javascript:`、`@import`、
    `fontSource=`、`<script` `<iframe` `<frame` `<object` `<embed` `<link` `<base` `<meta`、`on…=` のイベントハンドラ
  - 本文中の URL 文字列やラベル内の `<a href>` も区別せず止める（保守側に倒す）
  - XML を読めない・圧縮図を展開できない時は判定できないので止める
  止めた図は案内カードに理由を出し、1 ページ目は隣の SVG があればそれを見せる。macOS の `sandbox-exec` で CLI の通信を
  塞ぐ案は、外向き IP を拒否すると Electron の書き出し自体が失敗（exit 1）したので採らない
- SVG は `<img>` として載せるので、SVG 内のスクリプトも外部リソースも実行・取得されない
- ページ抽出は DTD を拒否する（外部エンティティを解決しない）

## 6. やらないこと

- VP 内でのインライン編集（draw.io の embed モードは外部通信を伴う）
- daemon での SVG 書き出し（GUI の無い環境に draw.io を要求しない）
- 2 ページ目以降を隣の `.svg`（= 1 ページ目の絵）で代用すること

## Status log

- 2026-12-17: 外部参照の判定を許可リスト型・fail-closed に作り直し（実体参照・CSS エスケープ・`<object>`・イベントハンドラ等のすり抜け対策）。
- 2026-12-17: 安全の境界（§5）を追加 — source_path の 2 段検査、外部参照のある図の CLI 書き出し停止、Windows の外部起動を explorer に。
- 2026-12-17: 初版。R-Rail `Code` の XML 表示と図版導線、チャットリンクの振り分け、CLI `--file` / MCP `source_path`、
  Board のページ切替・ズーム・パン・外部起動・保存追従を実装（`drawio-support`）
