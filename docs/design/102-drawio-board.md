# 102. draw.io（`.drawio`）対応 — R-Rail `Code` の XML 表示と Board の図版閲覧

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
- VP は外へ通信しない（Board の CSP `connect-src 'none'` を維持）。draw.io CLI が書き出し時に図の外部参照を取りに行く通信は、
  CLI のプロキシを VP の loopback の遮断口へ向けてすべて失敗させる（§5。`file://` は残るリスク）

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
  │     ② draw.io CLI があれば --proxy-server=http://127.0.0.1:<sink> --proxy-bypass-list=<-loopback>
       --host-resolver-rules="MAP * ~NOTFOUND, EXCLUDE 127.0.0.1" --force-webrtc-ip-handling-policy=disable_non_proxied_udp
       --disable-update --export --format svg --page-index <N+1> --theme light --embed-svg-images --timeout 60
       で書き出す（sink を開けなければ書き出さない）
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
- **ライブラリ図形の画像**（`image=img/lib/…`）は既定だと app 内の `file:///…/app.asar/…` 参照で書き出され、`<img>` で載せる
  Board では表示されない（「?」になる）。`--embed-svg-images` で SVG に埋め込む
- **書き出しキャッシュ**のキーは書き出し設定の版（`EXPORT_SETTINGS_VERSION`、現在 `v3` = light 固定 + 画像の埋め込み）+ 入力内容の SHA-256 + ページ番号。書き出すたびに新しい順 64 個へ剪定し、
  `<state>/scratch/` 配下なので 7 日より古いものは daemon の scratch GC も回収する。CLI への入力は内容ハッシュ名の一時
  `.drawio` を書いて渡し、書き出し後に消す
- **追従**: 見張りは選択が他へ移る・Board を閉じる・Reload で止まる（世代カウンタ）。Reload は最新内容を残したまま
  （古い item.content に戻して余分に書き出さない）mtime を無効にして即時に読み直し、今のページの書き出し結果（書き出し中を除く）を
  捨ててやり直す（失敗した書き出しや、後から draw.io を入れた時もやり直せる）
- 書き出しはバックグラウンド（tokio の blocking pool）で走り、UI スレッドは塞がない。結果の memo は 32 件に達したら
  書き出し中（Pending）以外を捨てる（同じキーの二重書き出しを防ぐ）。board から消えた item のページ選択・最新内容も捨てる

## 4. 外部の draw.io で開く

`drawio::external_open_plan` が上から順に試す段取りを作り、`open_externally` が成功した所で止める。

| OS | 段取り |
|---|---|
| macOS | `open -a draw.io <path>` → `open <path>`（既定の関連付け） |
| Windows | `%ProgramFiles%\draw.io\draw.io.exe` 等の実在するもの → `explorer.exe <path>`（`cmd /C start` は path の `&` 等を解釈するので使わない。explorer は開けても終了コード 1 を返すことが多いので、起動できれば成功とみなす） |
| その他 | PATH の `drawio` / `draw.io` → `xdg-open <path>` |

アプリ本体を直接起動する段は終了を待たずに切り離し、回収は別スレッドで `wait` する（閉じるまで blocking スレッドを握らない・ゾンビを残さない）。

CLI の候補（`drawio_cli_candidates`）は macOS の `/Applications` と `~/Applications` の `draw.io.app`、Windows の
`%ProgramFiles%` / `%LOCALAPPDATA%\Programs`、PATH の `drawio` / `draw.io`（brew cask の wrapper を含む）。

## 5. 安全の境界

`source_path` は agent が MCP `show` で任意に渡せる値なので、受け口と使う直前の 2 段で絞る。

| 段 | 検査 |
|---|---|
| daemon `show` / MCP `show`（`commands::pane::check_drawio_source_path`） | 絶対 path かつ `.drawio` / `.drawio.svg` / `.drawio.xml`。外れたら拒否して item を作らない。MCP がファイルを読む時は本文に `<mxfile` / `<mxGraphModel` があることも確かめる |
| GUI の外部起動・見張り・隣の SVG 読み（`drawio::validate_source_path`） | 正規化（symlink を辿る）した先が `.drawio` 系の実在する通常ファイル。`.command` / `.app` を OS の関連付けで開かせない |

- **draw.io CLI の通信は VP の遮断口へ向けて、すべて失敗させる**（`drawio::NetworkSink` + `export_svg_args`）。
  CLI は Electron の別プロセスで Board の CSP が効かず、書き出し時に図の外部参照（`image=http://…`、HTML ラベルの `<img src>` 等）を取得する。
  そこで書き出しのたびに loopback に「受けた接続をすぐ切るだけ」の口を開き、Chromium のスイッチ
  `--proxy-server=http://127.0.0.1:<port>` と `--proxy-bypass-list=<-loopback>`（localhost 宛ても bypass させない）で CLI の通信をそこへ向ける。
  proxy を通らない経路も Chromium のスイッチで狭める: `--host-resolver-rules="MAP * ~NOTFOUND, EXCLUDE 127.0.0.1"`（sink 以外の
  名前解決をさせない）、`--force-webrtc-ip-handling-policy=disable_non_proxied_udp`（WebRTC に proxy 外の UDP を使わせない）、
  `--disable-update`（自動更新チェックを走らせない）。口を開けなければ CLI を走らせない。
  - 実測（draw.io 32.8.0、macOS）: 直接の受け口と proxy 役の受け口を両方立てて書き出すと、`GET http://127.0.0.1:…`・
    `GET http://localhost:…`・`CONNECT example.com:443` はすべて proxy 側に来て、直接の取得は 0 件。フラグ無しの対照では直接の取得が来る。
    draw.io の GUI が起動中でも同じ（CLI の書き出しは自分のプロセスで走る）。書き出し自体は成功する
  - 回帰: `real_cli_roundtrip_with_embedded_svg_and_light_theme`（`#[ignore]`、手動）が「直接の受け口に 1 件も来ないこと」を確かめる。
    proxy の引数を外す変異でこのテストが落ちることも確認した
  - **残るリスク**（Santa 3 巡目の指摘を含む）:
    - `file://` の参照は proxy を通らない。ローカルのファイルなら読み込みにとどまるが、マウント済みの SMB / NFS（macOS の `/Volumes/…`、
      Linux の gvfs 等）を指す `file://` は読むだけでネットワークに出る。Windows では UNC（`file://host/share/…` も、ラベルに素で書いた
      `\\host\share\…` も）が SMB で外へ出得る（後者は未検証）
    - Electron の main process（Node）の `http` / `https` は Chromium の proxy を通らない。draw.io の書き出し処理が main から外へ出る
      ことは実測で観測していない（`lsof` の 50ms 抽出で非 loopback の接続 0 件）が、網羅の証明ではない
    - ラベルのスクリプトは draw.io の HTML サニタイズに頼っている
    - Windows / Linux の実機では proxy の効き目を未検証
  - 採らなかった案:
    - 図の文字列から外部参照を検出して CLI に渡さない方式。HTML 実体参照（ゼロ詰め・セミコロン無し）・CSS エスケープ・URL エンコード・
      圧縮形式の表記揺れで、作り直すたびにすり抜け（実測で取得が起きた）と誤検出（圧縮図の base64 の `//`、SVG data URI の xmlns）、
      日本語ラベルでの panic を出した
    - macOS の `sandbox-exec` で外向き通信を拒否する方式。外向き IP を拒否すると（localhost だけ許しても）Electron の書き出し自体が exit 1 で失敗した
- SVG は `<img>` として載せるので、SVG 内のスクリプトも外部リソースも実行・取得されない
- ページ抽出は DTD を拒否する（外部エンティティを解決しない）

## 6. やらないこと

- VP 内でのインライン編集（draw.io の embed モードは外部通信を伴う）
- daemon での SVG 書き出し（GUI の無い環境に draw.io を要求しない）
- 2 ページ目以降を隣の `.svg`（= 1 ページ目の絵）で代用すること

## Status log

- 2026-12-17: 書き出しに `--embed-svg-images`（ライブラリ図形のアイコン）、DNS / WebRTC / 自動更新を塞ぐスイッチを追加（キャッシュ版 v3）。
  残るリスクを補強。外部起動のアプリ本体は切り離す。
- 2026-12-17: 外部参照の文字列検出を撤去し、CLI の通信を loopback の遮断口（`--proxy-server`）へ向ける方式に置き換え（§5、実測つき）。
  Reload は最新内容を残して読み直す。
- 2026-12-17: 外部参照の判定を許可リスト型・fail-closed に作り直し（実体参照・CSS エスケープ・`<object>`・イベントハンドラ等のすり抜け対策）。
- 2026-12-17: 安全の境界（§5）を追加 — source_path の 2 段検査、外部参照のある図の CLI 書き出し停止、Windows の外部起動を explorer に。
- 2026-12-17: 初版。R-Rail `Code` の XML 表示と図版導線、チャットリンクの振り分け、CLI `--file` / MCP `source_path`、
  Board のページ切替・ズーム・パン・外部起動・保存追従を実装（`drawio-support`）
