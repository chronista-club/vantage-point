# 97. Lanes サイドバー — 1 本の稼働リスト + Paused 引き出し

Status: implemented, native app verification pending (2026-12-24、2 層フラット構成)
Memory: mem_1CiLHMPytYHfNMNvdsc9R2（現行の 2 層フラット）/ 以前の構成は末尾の Status log
Branch slug: lanes-live-flat

GPUI 版 vp-app（[design 95](95-vp-app-gpui.md)）の Lanes サイドバー。目的は 2 つだけ
（mako 裁定 2026-12-24「Lanesでやりたいのは、今動いてるLaneの状況確認と、素早い移動」）:

- **いま動いている lane と `Need you` が最初に目に入る**
- **1 クリックで移れる**（停止中の Repo は起こして移る）

それまでは `PINNED · #1–#8` / `OTHERS` / `ATLASES` / `PROCs` / `PAUSED` と区画が増え、枠も多く、sub-lane が
親の Repo から離れて表示されていた。見出しと枠をやめ、2 層に畳んだ。

> ファイル名の `four-layers` は旧構成の名残。参照元が多いので変えていない。

## 2 層

| 層 | 場所 | 中身 |
|---|---|---|
| ① 稼働リスト | 中央の 1 本の縦スクロール（見出し・外枠なし） | 起動中（楽観的な起動中を含む）の全 Repo。sub-lane は Repo の行の真下にツリーで直結する |
| ② `Paused (N)` | 下端の引き出し（既定は閉、0 件なら出さない） | 停止中の全 Repo（Atlas の所属に関係なく） |

World の Repo は専用の Peek が持つので、どちらにも出さない。`partition_repos_and_lanes`（`lanes_panel.rs`）が
この 2 つに分ける。lane はどれも一覧に 1 回だけ出る（ピンや Atlas の所属で重複も引き剥がしもしない）。

## ヘッダーとインライン検索（`lanes_search.rs`）

ヘッダーは 1 行で、左から `Lanes`、検索欄 `[🔍 検索… (件数)]`、`+`（フォルダを選んで Repo を追加）。
件数は 2 層に出している Repo の総数で、検索欄に文字がある間は `×`（クリア。フォーカスは検索欄に残す）に替わる。

検索欄に文字がある間（空白だけなら除く）、一覧の本体を検索結果に差し替える。`Paused` の Repo も結果に出るので、
下の引き出しは出さない。

- **対象**: 2 層と同じ分け方（`is_repo_effectively_current`）で、稼働中の全 lane と `Paused` の Repo。World は出さない。
  起動中で lane がまだ届いていない Repo は `起動中` として出す
- **照合と順位**は `⌘K` と共有する（`collect_candidates_by` / `filter_switcher_candidates`）。Repo の表示名と slug、
  lane 名、session 名、`#1`〜`#8`、branch などに当たる
- **見分け**: 起動していない Repo は、消灯した dot・控えめな文字色・`Paused` のバッジ。0 件なら
  「一致する Lane / Repo がありません」
- **キー**（検索欄にフォーカスがある間。変換中は無効）: `↑` / `↓`・`Ctrl+P` / `Ctrl+N` で候補を移り、`Enter` で確定、
  `Esc` で検索を消してフォーカスを外す（選択は変えない）
- **確定**（クリックか `Enter`）: 検索を消して一覧へ戻り、稼働中の lane なら移る。`Paused` なら
  `resume_repo_and_focus` で起こし、lane が届き次第移る。移った行は縦中央へ寄せる（下の「中央へ寄せる」）

## 並び — `#1–#8` 固定 → 状況 → 熱量

Repo 単位（Lead と sub-lane は一体）で並べる（`live_band_of` → `order_live_repos`）。

1. **ピンを持つ Repo**: 番号の昇順（`1 → 8`）で先頭に固定する。`Need you` になっても熱量が変わっても動かない
   （mako 裁定 2026-12-24「#1–#8は固定だな。」）。番号は Lead か sub-lane が持つ最小で、実在する lane のピンだけ見る
2. **未ピンの Repo**: その下に、帯（`LiveBand`）→ 熱量の降順 → `ordered_repos` の順（daemon の並び。
   `vp repos reorder` がそのまま効く）

   | 帯 | 条件（Repo のどれか 1 lane でも） |
   |---|---|
   | `Need you` | `is_lane_needs_you`（awaiting_input / 見ている session か root session の `requesting` / flow_state の `awaiting_user`・`blocked` / wire 未読） |
   | `稼働中` | `is_lane_working` / 稼働中の Subagent / flow_state の `completed`・`ready` / process が生きている sub-lane を持つ |
   | `Idle` | 上のどれでもない |

   「process が生きている」は pid があるか state が `running`。engine を持たない軽量 worktree は daemon が
   `spawning`・pid なしで載せるので数えない

Repo の中は Lead → sub-lane（名前順）。

熱量は `session.json` の `repo_warmth`（repo path → `heat_score` / `last_heat_ms`）に永続し、読むときに
半減期 4 時間で減衰させる。熱イベントは次の 4 つだけで、lane を選ぶ（チラ見の select_lane）だけでは上がらない。

| 熱イベント | 観測する場所 | 加熱量 |
|---|---|---|
| `Paused` からの起床 | `resume_repo_and_focus` / `resume_repo_background` | 1.0 |
| チャットのプロンプト送信 | `AppEvent::ConversationSubmit`（`app/mod.rs`） | 1.0 |
| コンソール入力 | `AppEvent::TerminalWrite`（60 秒の窓でまとめる。alt-screen のホイールが送る矢印キーと画面クリアは見ているだけなので除く。キーボードの ↑↓ だけの入力も同じバイト列なので熱にならない（続く Enter で熱になる）。 | 0.5 |
| needs_you の発生 | `handle_event_batch` の前後の差分（batch の前から知っていた lane だけ。lane と同じ batch で届いた needs_you は発生と数えない。wire 未読が lane より後の batch で届いた場合は発生と数える） | 0.75 |


`currents_order` は daemon の並びの写し（[design 24](24-vp-spine.md): 並びの正本は daemon）。
`Paused`・`⌘K`・MIDI の順もこれに揃う。

### 並びを動かさない時・滑らせる時

- **凍結**: 一覧にカーソルが乗っている間と、Atlas ポップオーバーを開いている間は並びを凍結する。
  外れた時、またはピン / `⏸` を操作した時に最新の並びへ反映する
- **席替え（FLIP）**: 並びが変わったら `vp-rhythm` の半拍（既定 82.7 BPM → 363ms）で滑らせる。スクロールの直下の子は
  Repo の塊だけなので、並びの index がそのまま `bounds_for_item` の index になる
- **滑らせないコマ**: reduced motion、選択が変わったコマ、塊の行の構成が変わったコマ（`BlockShape`:
  見えている行数・`+ Sub` フォームと、選択中の lane の詳細の行構成 `DetailShape`）。測った高さが古く、跳ぶため
- **視界外だけ寄せる**: 選択が別の lane へ移ったら、次のコマで**選択中の行そのもの**の位置（`selected_row_probe`）を測り、
  その行の 1 行目が見えていなければ寄せる（`reveal_scroll_offset`）。sub-lane の多い Repo の下の方の行でも届く。
  最初の描画では寄せない。測れないまま 8 コマ続いたら諦める
- **中央へ寄せる**: インライン検索から選んだ時だけは、見えていても行を縦中央へ置く（`center_scroll_offset`、
  `RevealAlign::Center`）。上端・下端ではスクロールできる範囲に収め、viewport より高い行は上端を合わせる。
  選択の反映は後のコマになりうるので、選んだ address を控え（`processings_center_target`）、選択中になったコマで
  予約する。検索中は一覧を描かず行を測れないので、寄せる処理は一覧へ戻るまで待つ

## 行 — 選択中の 1 lane だけ詳しく

枠線・カード・上辺のバー・枠付きの `#N`・Atlas のピルは使わない。面を持つのは選択中の行とホバー中の行だけ。

| | 非選択の lane（Lead も sub-lane も） | 選択中の 1 lane |
|---|---|---|
| 高さ | 1 行（27px） | 同じ 1 行目 + その下に詳細 |
| 左 | `#N`（ピンがある時）→ `PresenceDot` → Repo アイコン（Lead）→ 名前 | 同じ。dot に選択リング `◉`、session 名をダブルクリックで編集 |
| 右 | Atlas アイコン（Lead）→ 状態語 | Atlas アイコン（Lead） |
| 詳細 | 出さない | now / 状態語 / Board 未読、`Compass`・agent · model・⑂ branch、`Tier`・`~dirty`・`↑↓`・`merged`、session チップ（2 つ以上の時）、操作、稼働中 Subagent の枝、Wire / Local URLs |

- 上の表の Lead は、Repo の行を兼ねる 1 行（sub-lane が無いか畳んでいる時）。sub-lane が見えている間は、
  Repo の見出し行と Lead の子行に分かれる（下の「sub-lane のツリー」）
- 名前は Lead が Repo の表示名、sub-lane が session 名（無ければ sub-lane 名）
- 選択中が sub-lane でも、Lead は控えめな子行として子枝の先頭に残る。Devices 表示中はどの行も選択中にしない
- 操作はピンの割当 / 解除・Wire・Local URLs・再起動。Lead はさらに `+ Sub` と `⏸`、sub-lane は `⋯`（削除の 2 段確認）
- 選んでも 1 行目の位置と高さは変わらない
- `#N` は、Lead のどれかがピンを持つ時だけ全 Repo の行に列を空けて dot と幹の X を揃える（`LiveTreeLayout`）。
  sub-lane の `#N` はその行の先頭に出す
- **右クリック**: ピン済みの行の 1 行目で、ピンを外す。その行で session 名を編集している間は、入力欄の右クリックで
  外れないように無効（入力欄の無い見出し行では常に効く）。割当は選択中の行のピンボタンで
  行う（`⌘1–8` と Titlebar のピンはそのまま）

### 状態語（`quiet_signal`）

非選択の行の右端に、枠なしの 1 語だけを出す。

| 語 | 意味 | 色 |
|---|---|---|
| `you` | 応答待ち・`blocked` | `semantic_warning` |
| `W{n}` | 未読 wire | `semantic_warning` |
| `stuck` / `asking` | 行き詰まり・確認待ち | `semantic_warning` |
| `run` | 動いている（Subagent だけが動いている時も） | `semantic_info`（控えめ） |
| `ready` | 出荷待ち | `semantic_success` |
| なし | 待機中・停止 | — |

上ほど優先。警告色の語が出る lane は、非選択でも `PresenceDot` を明度 1.0 で灯す。

### sub-lane のツリー

sub-lane がある Repo は、選択していなくても 1px の枝（`├` / `╰`）で開いて見せる。開いている間は、親行を
Repo の見出しに譲り、Lead を子枝の先頭に並べる（`is_split_tree`。mako 裁定 2026-12-24「Q2は２で」。
sub-lane を選んだ時に Lead が消えたように見えたため）。

```text
#1 ● [icon] Vantage Point ⌄          [Atlas]   ← Repo の見出し行
   ├─ ◉ 🧭 lead                                ← Lead（選択中ならここに詳細を開く）
   ├─ ● chat-fork                       run
   ╰─ ● lanes-pin-lead-fix               W1
```

- **見出し行**: `#N`（Lead のピン。右クリックで外す）・dot・Repo アイコン・Repo 名・シェブロン・Atlas アイコン。
  クリックで Lead へ移る。選択の面・リング・詳細・状態語は持たない。dot は Repo の lane のうち最も急ぐ状態
  （応答待ち → 稼働中 → Repo の状態、`repo_header_presence`）
- **Lead の子行**: `Compass` と session 名（無ければ `lead`）。`#N` は見出し行にあるので繰り返さない。
  選択中の詳細・session 名の編集・Subagent の子枝は sub-lane の行と同じ形で、操作は Lead のもの（`+ Sub` / `⏸`）
- **畳む**: 見出し行のシェブロン（ホバー時だけ見える）で畳むと、Lead の 1 行に戻る。畳んでいる間のシェブロンは、
  隠れた本数を添えて常に出す。sub-lane が選択中か `needs_you` の間は、畳んでいても必ず開き、畳めないので
  シェブロンも出さない（`subs_view` の `ForcedOpen`）

Lead の lane がまだ届いていない Repo は「起動中…」の仮の行を出し、`+ Sub` / `⏸` はホバー時に出す。

## Atlas アイコンとポップオーバー（`lanes_atlases.rs`、案 B）

Atlas は一覧を区切る枠ではなく、**兄弟 Repo への近道**として Repo 行のアイコン（Phosphor `Globe`）に置く。

- **出し方**（`atlas_icon_rest_alpha`）: 同じ Atlas に自分以外の Repo（稼働中・`Paused` を問わない）が居る行は薄く常時。
  居ない行は選択中かホバー中だけ。選択・ホバー・展開で明るくする
- **ポップオーバー**: 所属する Atlas ごとに見出し（`Atlas · <名前>` と、その Atlas に絞った `Actions` ペインを開く
  `Actions · N`）と兄弟 Repo（稼働中 → `Paused`、それぞれ登録順）
  - 稼働中: その Repo の Lead へ移る（lane がまだ無ければ届き次第）
  - `Paused`: `起動 ▶` を添え、`resume_repo_and_focus` で起こして移る
  - どの Atlas にも属さない Repo では「Atlas 未設定」と、Repo から開く `Actions` だけ
- 下部の「所属 Atlas を編集…」で、チェックボックス式の追加 / 解除・`主`（Primary）・`主にする`・すべて解除・
  `.vp.kdl` に従う、を行う（`atlas_menu_entries` → `repo:set_atlas`）
- `Paused` の行にも同じアイコンを出す
- 行の高さを変えないよう `deferred` + `anchored` で浮かせる。native の子 WebView は浮き要素より上に描かれるので、
  幅はサイドバーに収めて Center へはみ出させない。外側を押すと閉じる。自分のボタンを押して閉じた時に
  同じクリックで開き直さないよう、押下を突き合わせる（`AtlasPopoverState`）

### 所属の正本

- 実効の所属列（`effective_atlas_specs`、先頭 = Primary）は **`repos.kdl` の `atlas` 属性 → `<repo>/.vp.kdl` の
  `creo { atlas … }`** の順で決まる。ローカル設定は 3 状態で、属性なし = `.vp.kdl` を継承、`atlas=""` = 明示的に解除、
  `atlas="a,b"` = その列で完全に上書き（足し合わせない）
- 複数の Atlas に所属でき、所属する全 Atlas の兄弟として現れる。`.vp.kdl` は 1 行複数引数と `atlas` の複数行の両方を受ける。
  正規化（trim・空要素除去・大小文字を無視した重複除去）の正本は `vp_paths::atlas_list`。Atlas 指定にカンマは使えない
- ID・表示名・path slug の違いは `atlas_identity` が同じ Atlas に束ねる
- 単一の Atlas を要する文脈（Repo から開く `Actions` の自動スコープ、`RepoBadge::creo_atlas`）は Primary だけを使う
- CLI は `vp repos atlas <path> …`（`--add` / `--remove` / `--primary` / `--off` / `--inherit`）
- `vp-app.kdl` の `atlas-order` は、ポップオーバーの見出しの順に使う（書かれた鍵が先、残りは登録順。
  `promote_to_atlases`）。GUI の並び替え（見出しの `↑` / `↓`）は Atlas の枠と一緒に撤去したので、変えるなら
  ファイルを書く

## 表示名（Q8 = B）

`display_repo_name`（`crates/vp-app/src/ui/lanes_layers.rs`）が Repo の slug を決定論的に表示名にする。
略語テーブルは持たない。

- 大文字か空白を含む名前（`vp repos rename` などでユーザーが付けた名前）と、`.` を含む名前
  （`anycreative.tech` などのドメイン）はそのまま
- それ以外は `-` / `_` で分け、各語の先頭 1 文字だけを大文字にして空白で繋ぐ
  （`vantage-point` → `Vantage Point`、`creo-ui` → `Creo Ui`、`8-control` → `8 Control`）

ピンの名前（`pin_display_parts` / `pin_display_label`。Titlebar のピンに出す）は、
root（`lead`）lane なら図 = Repo の表示名、地 = セッション名（無ければなし。`lead` ばかり並ぶのを避ける）。
sub-lane なら図 = セッション名（無ければ sub-lane 名）、地 = Repo の表示名。
稼働リスト・`Paused` の行、`⌘K` Switcher も表示名を使う。Switcher の絞り込みは
表示名と元の slug、セッション名に当てる。

## Repo アイコンと `.vp.kdl`（2026-12-14、mako 裁定 Q1〜Q4）

Memory: mem_1ChzZvRSQVgABhcGCoFnPy（Wave 1）。Luau の手続き描画は Wave 2（mem_1ChzZvYGRseUdZqZqUvFAv）。

### `.vp.kdl` — repo 共通マニフェスト（Git 管理）

`<repo_root>/.vp.kdl` に repo の表示名・アイコンと、worktree 設定を書ける。解析の正本は
`crates/vp-paths/src/manifest.rs`（`vp_paths::manifest`）で、daemon の `lane::config` と vp-app の
`ui::repo_icon` が同じ関数を使う。GUI は daemon を通さず自分で読むので、アイコンや表示名の変更は
daemon の再起動なしに出る。

```kdl
name "Vantage Point"                         // 表示名の上書き（無ければ display_repo_name）
icon "assets/brand/generated/app-icon.png"   // svg / png / jpg / jpeg / icns / *.appiconset / luau
icon "assets/mark.svg" mode="mask"           // SVG の描き方: auto（既定）| mask | color
icon preset="terminal"                       // 組み込みアイコン
model "assets/world/repo.glb"                // World 3D 用の席（.glb / .gltf。描画は将来の別 Wave）
base-ref "main"                              // 以下は .vp/sub-files.kdl と同じ worktree 設定
symlink ".env"
copy "config/dev.toml"
symlink-pattern "**/*.local.*"
post-setup "bun install"
```

役割分担:

| ファイル | 置き場 | 役割 |
|---|---|---|
| `.vp.kdl` | repo root（Git 管理、clone した全員に効く） | 表示名・アイコン・model、repo 共通の worktree 設定 |
| `.vp/sub-files.kdl` | `.vp/`（gitignore、その checkout だけ） | 個人の上書き。旧 path（`.claude/sub-files.kdl`、`wing-files.kdl`）も fallback で読む |

`load_config` の重ね方:

- スカラー（`base-ref` / `post-setup`）は local `sub-files.kdl` にあれば local、無ければ `.vp.kdl`
- list（`symlink` / `copy` / `symlink-pattern`）は `.vp.kdl` → local の順に重複を除いて連結
- local `sub-files.kdl` が無く、`.vp.kdl` にも list が 1 件も無いとき（`name` / `icon` だけ等）は、
  zero-config の default symlink（`.mcp.json` / `CLAUDE.local.md` / `.env`）を張る。local `sub-files.kdl` が
  ある時は従来どおり default を merge しない
- `.vp.kdl` が読めない・壊れている時は warn を出して無視する（lane 作成も GUI も止めない）。
  local `sub-files.kdl` の解析失敗は従来どおりエラー

vantage-point 自身の `.vp.kdl` は `name`・`icon`・`chain` 定義・`creo { atlas }` を置く。`base-ref "nightly"` は OSS の fork を考えて
repo に焼き込まず、mako の checkout の `.vp/sub-files.kdl` に置く（2026-09-02 裁定を維持）。

### path-jail

`.vp.kdl` は clone した他人の repo から来る。

- `icon` / `model` の path は repo 相対に限る。空・絶対 path（`/x`、`C:\x`、`\\server\share`）・`..` を
  含む path は解析の段階でその node だけを落とす（`RepoManifest::rejected` に理由を残し、`name` などは
  巻き添えにしない）
- 実体を読む時は `canonicalize(repo_root / path)` が `canonicalize(repo_root)` の配下にあるかを見る。
  repo 内の symlink が repo の外を指していれば読まない。`*.appiconset` の `Contents.json` が書く filename も同じ
- `.vp.kdl` 自体も、実体（symlink を辿った先）が repo の中の通常ファイルで 64 KiB 以下のときだけ読む
  （`/dev/zero` への symlink や FIFO で読み込みが終わらない、を防ぐ。種別は open の前に見る）。`icon` / `model` の型の不正（`icon 42`、
  引数なしの `model` 等）もその node だけを落とす
- ラスターは縦横 4096px を超えるものを decode しない（下の「メディアと描き方」）
- SVG は描いてよい構造を先に決める（allowlist）: svgz（gzip）は受けない、pattern・filter・clip-path・mask を含む木は描かない、
  ノード数（`<use>` の展開を含む）は 4096 まで、mask として gpui に渡す文字列は 256 KiB まで。usvg / resvg の
  増幅（svgz の展開・pattern のタイル確保・`<use>` の展開・clip-path / mask の参照による描画量の掛け算）を
  1 つずつ後追いで塞がないため
- SVG の `<image href>` / `<feImage>` は辿らない（usvg の既定は href を file path として読む）。color は
  参照を解決しない設定で parse した木から描き、mask は同じ木を usvg の writer で書き直したものを gpui に渡す
- `.vp.kdl` 由来の `symlink` / `copy` / `symlink-pattern` も、絶対 path と `..` を含むものは落とす。`base-ref` は `git fetch origin <base>` に渡るので、`-` で始まる値（option 注入）は落とす
- `post-setup` は `.vp.kdl` に書けば `vp lane new` で実行される（Q1 の裁定どおり）。clone した repo の
  `.vp.kdl` に書かれたコマンドも走る。npm の script と同じく、実行前の確認（`mise trust` のようなもの）は無い

### メディアと描き方

| 指定 | 描き方 |
|---|---|
| PNG / JPEG | 読み込み時に一辺 64px 以下へ縮小（CatmullRom）して PNG にし、`gpui::img` で色のまま描く。縦横が 4096px を超える画像は decode せずに出さない（圧縮率の高い巨大画像で描画を止めない） |
| `.icns` | 純 Rust のチャンクパーサで PNG チャンクだけを候補にし、64px に近いもの（拡大になる小さい方は距離を 4 倍に見て、縮小で済む大きい方に寄せる）を選ぶ。旧形式（RLE・JPEG 2000）しか無ければ出さない |
| `*.appiconset` | `Contents.json` の `size × scale` から 64px に近い PNG を選ぶ。合わなければ実ファイルの PNG 幅（先頭 24 bytes の IHDR だけを読む、見るのは 64 エントリまで）で選び、本体は選んだ 1 枚だけ読む |
| SVG `mode="color"` / auto で多色 | resvg で長辺 64px の PNG に描いて（縦横比は保つ）、色のまま描く。gpui の SVG 画像は SVG 自身の大きさで描くため、表示に見合う大きさへここで揃える |
| SVG `mode="mask"` / auto で単色 | 外部参照を落として parse した木を書き戻し、`CreoIcon::from_svg_bytes` でテーマ色に tint |
| `preset="…"` | `UserChatIcon` の slug と creo-ui 組み込みの slug 表。未知の slug は出さない |
| `.luau` | sandbox の Luau VM が返す 2D の図形を `gpui::canvas` + `PathBuilder` で描く（下の「Luau アイコン」） |

auto の判定: SVG は信頼できない設定の usvg で 1 回だけ parse し、その木で判定する（文字列を自前で走査しない）。
グラデーションがあれば多色（pattern・filter・clip-path・mask を含む木はそもそも描かない）。塗り / 線の色を集め、2 色目が見つかった時点で多色と
決める（木の大きさに対して線形）。`currentColor` は usvg が解決した色として数える。それ以外は単色。
mask は同じ木を usvg の writer で書き戻したものを gpui に渡す。`<image>` は埋め込み（data URI）も含めて
解決しないので木から落ち、残った図形だけで判定する。描くものが何も残らない SVG（画像だけ・フォントの無い
`<text>` だけ）はアイコンを出さない（文字だけ）。

画像は行の文字色のアルファを不透明度に使う（消灯・非選択の行で画像だけが明るく浮かないように）。

### Luau アイコン（Wave 2）

実装は `crates/vp-app/src/ui/repo_icon_luau.rs`。`icon "icons/repo.luau"` は path-jail を通して読み
（64 KiB まで、UTF-8）、読み込み時に VM を作って script を評価する。`RepoIconCache` の mtime 監視
（2.5s ごと）は他のメディアと同じで、script を書き換えれば daemon の再起動なしに読み直す。

script の形は `function render(ctx) return { … } end` か `return function(ctx) return { … } end`。

`ctx`（読み取り専用。書き換えると失敗）:

| キー | 値 |
|---|---|
| `state` | `"idle"` / `"working"` / `"needs_you"` / `"paused"` |
| `sub_count` | その Repo の sub-lane の数 |
| `active` | 選択中 / フォーカス中か（Workspace ヘッダは常に `true`、Lanes は Lead が選択中か、⌘K は選択中の候補） |
| `theme` | `"dark"` / `"light"` |
| `rhythm` | `{ active, phase }`。`vp-rhythm` が動いている時（稼働中・応答待ちで reduced motion でない）だけ `active = true` と拍の位置 `0.0..1.0`。それ以外・`paused`・⌘K は `active = false, phase = 0.0` |

状態の出どころ: Lanes の Repo の行（Lead の 1 行 / 見出し行）と Workspace ヘッダは Lead / 表示中の lane（応答待ち → 稼働中 → 待機）、
`Paused` の行は `paused`、⌘K は候補の状態（停止中の
Repo は `paused`）。

戻り値は図形の配列（座標は `0.0..=1.0` に正規化、角度は radian・右が 0・時計回りが正）:

| `kind` | 欄 |
|---|---|
| `circle` | `x` `y` `r`、`fill` / `stroke`、`width`、`alpha` |
| `rect` | `x` `y` `w` `h`、`fill` / `stroke`、`width`、`alpha` |
| `line` | `x1` `y1` `x2` `y2`、`stroke` / `color`、`width`、`alpha` |
| `poly` | `points = {{x, y}, …}`（2〜64 点）、`closed`、`fill` / `stroke`、`width`、`alpha`。開いた poly は線で描く |
| `ring` / `arc` | `x` `y` `r`、`start`、`sweep` か `end`（省略で 1 周）、`stroke` / `color`、`width`、`alpha`。48 分割 / 周の折れ線で描く |

- 色: 省略・`"tint"` は呼び出し元の文字色、`"accent"`（brand primary）/ `"info"` / `"success"` /
  `"warning"` / `"error"` / `"muted"`（text tertiary）/ `"#RRGGBB"` / `"#RRGGBBAA"`。`fill` / `stroke` の
  両方が無い `circle` / `rect` / 閉じた `poly` は tint で塗る。最終の不透明度には必ず呼び出し元の
  文字色のアルファを掛ける（消灯・非選択の行で浮かない）
- `width` は一辺に対する比（既定 0.08、0.01〜0.5 に収める）、`alpha` は 0〜1 に収める。座標・半径・頂点は
  `0.0..=1.0` に収め、さらに一辺の箱（`overflow_hidden`）の外には描かない
- 図形は先頭の 64 個まで。型違い・`NaN` / `Inf`・知らない色・知らない `kind`・65 点以上の `poly` は、
  その図形だけを捨てる。戻り値の table は rawget で読み、metamethod は走らせない
- 描く図形が 1 つも無ければアイコンを出さない（文字だけ）。SVG パス文字列（`d="M…"`）とテキストは描かない

sandbox（`vp-midi-script` の runtime に倣う）:

- 読み込む標準ライブラリは base + `math` だけ。`string` / `table` は読み込まない（plain の `find` は文字列の
  長さの積、比較関数なしの `sort` は長い文字列の memcmp の連続で、1 回の呼び出しが interrupt を挟まずに長く走り、
  下の予算では止められない。Santa 2・3 巡目の実測で 1 回 2 秒超 / 370ms。アイコンは `out[#out + 1] = …` で書け、
  `==` / `..` / `#` は使える）。`io` / `os` / `package` / `debug` も無く、base から `require` / `load` /
  `loadstring` / `dofile` / `loadfile` / `getfenv` / `setfenv` / `print` / `collectgarbage` を消す。そのうえで
  `Lua::sandbox(true)` で標準ライブラリと global を読み取り専用にする
- script は text としてだけ読む（`ChunkMode::Text`）。mlua の既定の自動判定は、先頭が制御文字などのファイルを
  bytecode として読み、Luau は bytecode を検証しないので、細工した 12 byte で process が落ちる
- メモリは VM 全体で 2 MiB。使用量が半分を超えていたら評価の前に回収する（評価のたびのごみで、契約の内側の
  script が上限に当たらないように）
- 1 回の評価（読み込み / `render` 1 回）は、interrupt が来た時点で 25,000 回か 8ms を超えていれば打ち切る。
  mlua の Luau 版には命令ごとの hook（`set_hook`）が無いので、関数呼び出しとループの後ろ向きジャンプで呼ばれる
  interrupt を数え、時計も interrupt のたびに見る。上限は一度切れたら、その評価の以後の interrupt をすべて
  失敗させる（`pcall` / `xpcall` で握りつぶして続けられない）
- interrupt の無い一直線のコード（長い文字列の比較を何千行も並べる等）の間は止められない。1 回の評価の最悪は
  script の長さ × 文字列の長さで縛られるだけ（64 KiB × 2 MiB で約 100ms、Santa 4 巡目の実測）。そこで時間の超過を一度起こした
  script は、書き換えて読み直されるまで評価せず、何も描かない。超過したかは interrupt で観測した理由だけでなく、
  評価の後に実測した時間（評価前の回収の後から数える）でも決める（`pcall` で握りつぶされて成功に見えるもの、
  interrupt が来ないまま実行エラーで終わったもの、先に回数で切れたものも取りこぼさない。Santa 5 巡目）。細工した script が起こせるのは読み込みごとに 1 回だけになる。`.vp.kdl` の `post-setup` が確認なしに
  走るのと同じ信頼の範囲（登録した repo）なので、この 1 回は sandbox の責務の外とする（lead 裁定 2026-12-14）
- さらに script ごとに、VM で使った時間を 1 秒の窓あたり 20ms までに縛る。判定は評価を始める前なので、窓あたりの
  最大は 20ms + 評価 1 回ぶん。使い切ったら窓が明けるまで VM を回さず、同じ状態（`state` / `sub_count` /
  `active` / `theme`。拍の位相は除く）の直前の成功結果を出す（その状態で成功していなければ空。別の状態・別の面の
  絵は混ぜない）。キャッシュには入れないので、窓が明けたら評価し直す。1 回の評価の上限だけでは、拍の位相
  （新しい鍵）ごとに上限まで回る script や、成功と失敗を交互に返す script が毎フレーム時間を食えるため
- 回数の超過・実行エラー・戻り値の型の失敗は、同じ入力なら同じく失敗するので空をその鍵にキャッシュする。
  メモリの失敗はごみの量で揺れるのでキャッシュせず、次の描画でもう一度試す
- 戻り値の `kind` と色の文字列は 32 byte まで（長い文字列は中身を読まずにその図形を捨てる。読み取りは VM の予算の外で、
  長さに比例して時間を食うため）
- 構文・実行・上限超過・戻り値の型の失敗は `tracing::warn!` を読み込みごとに 1 回だけ出し（時間の超過で止めた時は
  もう 1 回）、何も描かない

省 CPU（0 RAF）: アイコン自身は timer も `request_animation_frame` も持たない。拍の位置はツリーの枝や
Composer 上縁の横帯など、他の部品が要求したフレームに相乗りした時だけ進む（待機中・`paused`・reduced motion では
フレームが来ないので静止）。評価結果は `(state, sub_count, active, theme, 拍の位置を 256 段に量子化したもの)`
ごとにキャッシュし、同じ状態での再描画や、同じ鍵になる別の面では VM を回さない（`active` が違う面は鍵も
違うので、それぞれ 1 回ずつ評価する）。script に渡す `phase` も
量子化した値なので、同じ鍵には必ず同じ入力が入る。

サンプル（`crates/vp-app/src/ui/repo_icon.rs` のテスト `luau_icon_resolves_and_reacts_to_ctx` と同じもの）:

```lua
-- icons/repo.luau — 状態で色が変わり、稼働中は拍に合わせて弧が回る
function render(ctx)
  local color = "muted"
  if ctx.state == "working" then color = "accent"
  elseif ctx.state == "needs_you" then color = "warning"
  elseif ctx.state == "paused" then color = "muted" end
  local out = {
    { kind = "circle", x = 0.5, y = 0.5, r = 0.42, stroke = color, width = 0.1 },
    { kind = "circle", x = 0.5, y = 0.5, r = 0.16, fill = color },
  }
  if ctx.rhythm.active then
    local a = ctx.rhythm.phase * 2 * math.pi
    out[#out + 1] = { kind = "arc", x = 0.5, y = 0.5, r = 0.42, start = a, sweep = math.pi / 2, stroke = "tint", width = 0.14 }
  end
  for i = 1, math.min(ctx.sub_count, 4) do
    out[#out + 1] = { kind = "rect", x = 0.06 + (i - 1) * 0.24, y = 0.9, w = 0.16, h = 0.08, fill = "info" }
  end
  return out
end
```

対象外: World 3D の `model`（`.glb` / `.gltf`）の描画、SVG パス文字列とテキスト、Luau アイコン専用の
timer / RAF、Titlebar ピル・`LaneSwitchHud` への表示。Titlebar のピンのアイコンは静止（拍を取らない）で描く。

### 置き場所と大きさ

`.vp.kdl` か `icon` が無い Repo には何も出さない（文字だけ）。一辺は Live Editor の `sidebar.repo_icon.size`
（既定 `26px`、`14..=36px`）から決める。

| 面 | 位置 | 一辺 |
|---|---|---|
| 稼働リストの Repo の行（Lead の 1 行 / 見出し行） / `Paused` 行 | Repo 名の前 | `(size × 0.65).round().clamp(13.5, 20.0)`（既定 17） |
| `⌘K` Switcher | root = 図の前 13.5、停止中 = `▶ [icon] Repo 名` 13.5 / sub-lane = 地の前 11 | 固定（13.5 / 11） |
| `Workspace` ヘッダ | 地クラスタ `Compass → icon → Repo 名` | 11.5 |

Titlebar 中央ピル・`LaneSwitchHud` には出さない（密度と可読性を優先、Q3）。
`.vp.kdl` の `name` はアイコンを出す面にだけ効く（ピンのモノグラムは `name` を使うが、Titlebar・HUD は
従来の `display_repo_name`）。

### キャッシュ — 描画のたびに fs に触らない

`VpShell.repo_icons`（`RepoIconCache`）が repo ごとに表示名・解決済みアイコン・最後に確かめた時刻・
`.vp.kdl` とアセットの mtime を持つ。

- 前回の確認から 2.5 秒（`RECHECK_INTERVAL`）未満なら `stat` もしない（`vp-rhythm` の 60fps の席替え中も同じ）
- 過ぎていれば `.vp.kdl` とアセットの mtime だけを見て、変わった時だけ読み直す。アセットは `.vp.kdl` に書かれた path そのものを symlink を辿らずに stat する（後から作られた・消えた・symlink を付け替えた、を拾う。repo の外の実体は stat しない）。`*.appiconset` は中のエントリ（64 件まで）を含めた最新の mtime
- 読み込み（decode・縮小）は描画スレッドで同期に行う。起きるのは初回と変更時だけ
- 再読込のための timer は持たない。描画が起きた時にだけ確かめるので、静止時に frame を要求しない
  （変更は次に描画が起きた時に出る）

## セッション名（利用者が付ける名前）

lane の名前枠（`lead` / slug が出ていた所）には、利用者が明示的に付けたセッション名を優先して出す。

- 正本は daemon の session registry（`SessionEntry.title`、`crates/vantage-point/src/lane/session_registry.rs`）。
  保存時に 1 行へ詰め、80 文字で切る。空は解除（既定名に戻す）
- GUI の解決は `resolve_lane_custom_session_title`（`crates/vp-app/src/ui/workspace.rs`）。対象は UI で
  今見ている session（セッションチップの切替に連動）で、registry の `title` → Claude Console の明示
  `/rename`（transcript の `customTitle`）の順。ACP などの自動生成タイトルは拾わない
- 図・地: root は Repo の表示名が図のまま、地の `lead` 枠がセッション名になる（Lanes で子枝に並ぶ Lead は、sub-lane と同じくセッション名が図）。sub-lane はセッション名が図、
  地が Repo の表示名（Lanes では上の見出し行が Repo を示すので、地は出さない）。Lanes の選択中の行、Workspace ヘッダ、titlebar、切替 HUD は lane 名枠をそのまま置き換える
- 変更の入口は 3 つで、どれも daemon の `session_set_title` に流れる（session 省略時は focused）:
  Lanes の選択中の行 / Workspace ヘッダのタイトルのダブルクリック編集（Enter で確定・Escape で破棄、IME 変換中は無視）、
  chat の `/rename <名前>`（engine へは送らない。引数なし・`--clear` で解除）、`vp lane rename`
- GUI は楽観更新し、失敗したら自分が書いた値のままのときだけ元に戻す。成功時の正規化後の値は daemon が
  `Diff::Update` を契機に再配信する lane snapshot（`build_lanes_snapshot` が registry から投影）で届く
- now 行（2 行目）に Claude の `/rename` を出していた予備表示は、名前枠に移したので出さない

### root（Lead）lane の印 — 地側の `Compass`

root（Lead）lane を示す印は `CreoIconName::Compass`（mako 裁定「地側かな」、Todo `mem_1ChzTiY3zCd9Cr4QGV9Xy4`）。
どの面でも図（白いタイトル）にせず、地（`text_tertiary`、控えめなサイズ）に置く。Lanes で出すのは、子枝の Lead の
1 行目（選択によらず）と、選択中の Lead の詳細。
描画は共通の `render_lead_compass`（`lanes_panel.rs`）。root の判定は `is_sub_lane` の否定（旧 root 名も root）で、
live lane が無いピン先・切替先はアドレス末尾の lane 名で決める（`lane_target_is_root`）。

| 面 | 置き場所 | サイズ |
|---|---|---|
| `⌘K` Switcher の root 候補 | 図の横の地ラベルの先頭（停止中の Repo には出さない） | 10.5px |
| Lanes の子枝の Lead（sub-lane が見えている時） | 1 行目の dot と session 名の間 | 10.5px |
| Lanes の選択中の Lead | 詳細の地メタ行（agent · model · ⑂ branch）の先頭。地メタ行が出ない設定では状態行の先頭 | 10.5px |
| Workspace ヘッダ | ①（地）Repo 名と同じ地クラスタの先頭 | 11px |
| titlebar の中央ピル・切替 HUD | 地ラベル（Repo 表示名）の先頭。`TitlebarLanePillModel` / `LaneSwitchHudPayload` の `is_root_lane` で決める | 10.5px |

複数セッションの lane でも、Lead（root）session の表現を `Compass` に揃える。セッションチップは
`SessionChip.is_root`（`key == registry.root`）のチップ先頭に 9.5px の `Compass`、Workspace のセッションタブの
印も `Compass`（以前の緑の `★` は外した）。「Lead に昇格」チップと読むだけの `Lead` の印は文字列の `★` を外し、
アイコンに `Compass` を渡す（Workspace のコンソール toolbar と chat の Status Header）。

## 選択と明度

選択の緑は面積を最小にする（mako 裁定「BかAだな。Bから見てみたい」、Todo `mem_1ChzLF5sppqfVZyqd6uSXw`）。

- 選択中の lane: 無彩色の暗面（`surface_bg_emphasis`）と純白のタイトル。緑は `PresenceDot` を囲む `brand_primary` の
  1px の外周リング（`◉`）だけ。リングは dot から 2.5px（`DOT_SELECTION_RING_OUTSET_PX`）張り出すが、行の左 padding
  （4px）に収まり、レイアウトは動かない。dot の真下から下ろす幹は、リングの下端から生やす（`dot_ring_stub_drop`）
- 非選択の lane: タイトルは `text_secondary` × 0.78、dot は 0.48。ホバーで `surface_bg_emphasis` × 0.55 の面
- session チップの選択中の 1 つは `brand_primary_subtle` の面（lane ではなく session の選択）。通常クリックは solo、
  `⌘+クリック` は並列トグル（`VpShell::click_session_tab`）
- 稼働中の Subagent（`tui` 以外の session）は、選択中の lane の子枝に出す。クリックでその session へ移り、
  Rsidebar の Subagents を開く

## `vp-rhythm` — 向き・重力・拍の統一（2026-12-14、mako 裁定）

画面のアンビエントな動き（Composer 上縁の横帯、ツリーの枝、稼働リストの席替え）は、
`vp-rhythm` の 3 つの軸で決まる。実装は `crates/vp-app/src/ui/ambient_path.rs`（`AmbientTuning`）。

経緯: 以前は Lanes の旧 `CURRENT` カードの上縁だけが右→左に走っていた（mako「これだけ逆方向、微妙だった」）。
「右と下に向かうってベクトルを rhythm で統一」「（重）力をパラメータ化したら誘導に使える」
「拍こそパラメータしたい」を受けて、向き・重力・拍を分けてノブにした。

### 向き — 既定は右（`+X`）・下（`+Y`）

- 横 `HorizontalFlow { Right, Left }`、縦 `VerticalFlow { Down, Up }`。既定は `Right` / `Down`
- `AmbientPolyline::oriented` が、始点 → 終点の正味の変位 `(dx, dy)` を軸の符号 `(sx, sy)` に射影し、
  `dx·sx + dy·sy < 0` なら折れ線を反転する（射影が 0 なら縦が `Up` のときだけ反転）。L 字の枝は縦横の
  変位の大きいほうが勝つ
- Composer 上縁（`render_sweep_band`）は正規の折れ線 `horizontal(h/2, 0, w).oriented(..)` を使う。既定では
  左端から右端へ走る（Lanes のカード上縁の彗星は、カードと一緒に 2026-12-24 に撤去した）
- ツリーの枝は幹から下って右へ折れる描き順なので、既定の向きでは反転しない

### 重力 — `gravity: -1.0..=+1.0`、既定 `-1.0`（Subdued Settle）

進み具合 `u`（`0..=1`）を `gravity_progress(u, g)` で曲げる:

- `g < 0`（`d = -g`）: `(1 - d)·u + d·(1 - (1 - u)^2.15)`。`-1` で従来の粘性減速 `viscous_drag` そのもの
- `g = 0`: 等速
- `g > 0`: `(1 - g)·u + g·u^2.15`。`+1` で目的地へ吸い込まれるように加速する

どちらも端点が固定された単調関数の凸結合なので、単調でオーバーシュートしない。非有限の `g` は `-1`。

### 拍 — `bpm`（既定 82.7）× 拍数

| 部品 | 通過 | 休止 |
|---|---|---|
| 横帯（Composer 上縁） | `rhythm.band.sweep_beats` = 8 拍（≈ 5.804 秒） | `rhythm.band.rest_beats` = 4 拍（≈ 2.902 秒） |
| ツリーの枝 | `rhythm.branch.sweep_beats` = 4 拍 | `rhythm.branch.rest_beats` = 2 拍 |

- 枝の遅れも拍で数える: 行の枝 = 1/4 拍、`lead` から下ろす子の幹 = 1/2 拍、Subagent の枝 = `1/8 × (i + 1)` 拍。
  遅れは `elapsed - delay` で効くので、親 → 子へ光が実際に遅れて伝わる
- 稼働リストの席替え（FLIP）は `flip_glide_duration_for_bpm(bpm)` = ライブの `bpm` の半拍
  （82.7 BPM で ≈ 363ms）。作った時点の長さを `FlipTrack.duration` に持つ
- 横帯は共有クロック `AMBIENT_EPOCH`・位相 0 で走る
- 以前の倍率ノブ `ambient.sweep.speed`（既定 2.3x）は廃止した。既定値どうしで比べると、横帯は以前より
  2.3 倍ゆっくり走る（8 拍そのまま）。速さは `bpm` と拍数で決める

### `needs_you` の視線誘導 — 重力を `+1.0` へ自動シフト

応答待ち・未読 wire（`is_lane_needs_you`）がある面・枝だけ、`AmbientFlowActivity::NeedsYou` として
実効重力を `NEEDS_YOU_PULL_GRAVITY = +1.0` に切り替える。色や帯は増やさず（スイープ色は `brand_primary` のまま）、
加速だけで目的地へ視線を運ぶ。

| 面 | `NeedsYou` の条件 |
|---|---|
| lane 行の枝 / `lead` の子の幹 / 稼働中 Subagent への幹 | その lane が `is_lane_needs_you`（Subagent の枝そのものは常に `Active`） |
| Composer 上縁 | その chat の lane が needs_you（lane 一覧に無ければ key で引ける応答待ち・未読 wire）、または会話が `Awaiting` |

通常の稼働（`Active`）はユーザー設定の重力（既定 `-1.0`）。`Calm` / `Focused` は従来どおり描かず、
`request_animation_frame` もしない（0 RAF）。reduced motion ではどの状態も静止する。

### Live Editor — `vp-rhythm` ノードの 10 ノブ

`creo-inspector` / MIDI に `vp-rhythm`（「VP Rhythm & Ambient」）ノードとして公開する（`group("rhythm")`）。

| field ID | 種類 | 既定 | 範囲 |
|---|---|---|---|
| `rhythm.bpm` | number（bpm） | 82.7 | 30 .. 240、0.5 刻み |
| `rhythm.band.sweep_beats` | number（beats） | 8 | 0.5 .. 32、0.5 刻み |
| `rhythm.band.rest_beats` | number（beats） | 4 | 0 .. 32、0.5 刻み |
| `rhythm.branch.sweep_beats` | number（beats） | 4 | 0.5 .. 32、0.5 刻み |
| `rhythm.branch.rest_beats` | number（beats） | 2 | 0 .. 32、0.5 刻み |
| `rhythm.gravity` | number | -1.0 | -1 .. 1、0.05 刻み |
| `rhythm.direction.x` | select | `right` | `right` / `left` |
| `rhythm.direction.y` | select | `down` | `down` / `up` |
| `ambient.sweep.opacity` | number | 0.83 | 0.05 .. 1、0.03 刻み |
| `ambient.guide.opacity` | number | 0.68 | 0 .. 1、0.02 刻み |

`metrics_from_core` は非有限の値を既定に戻し、範囲外を収める。向きの未知の文字列は既定（`right` / `down`）。
調整値をアプリの再起動をまたいで残すことは、この層の責務ではない（inspector / profile 側）。

## 検証

calculation は `lanes_atlases.rs` / `lanes_layers.rs` / `lanes_tree.rs` / `lanes_panel.rs` / `actions_panel.rs` / `session_state.rs` / `lane_switcher.rs` / `lanes_search.rs` の単体テスト。
WKWebView ではなく GPUI の描画なので、実機での見た目（行の密度・席替え・ホバー凍結・ポップオーバー）は別途確認する。

## Status log

- 2026-12-13: 4 層（`4×2` / `CURRENT` / `PROCESSINGS` 引き出し / `PAUSED` 引き出し）で実装（mem_1ChyEc79Mgr8ZBe2Z7u1r4）
- 2026-12-14: 3 層へ統合（mem_1ChzuSELhyC8tykWPCs4KR）。`CURRENT` 層（`lanes-current-pane` / 見出し / 45% 上限）と
  PROCESSINGS の開閉・PAUSED との排他を撤去。選択中の Repo は PROCESSINGS の定位置で Selected カードとして開き、
  非選択は root 行 1 本 + グルーピングドット。視界外のときだけ Selected へ自動スクロール（`reveal_scroll_offset`）。
  Selected が切り替わるコマは FLIP を止めて即座に入れ替える。GPUI 実機での見た目は未確認
- 2026-12-17: 縦マスター基準線（Keyline）レイアウト + Inspector `sidebar.repo_icon.size`（既定 26px、`14..=36px`）+
  第 1 段ツリー幹の Lead 色・スイープ統一（mem_1Ci6gTED4r5JnMDivWCFAA）。Repo ヘッダーの `↻` / `🗑` と PAUSED の `🗑` を撤去し、
  Sub-lane の削除動線を `⋯` コンテクストメニュー内へ格納。Repo ヘッダーの `Actions`（Phosphor `Tray`、L-Rail と同一正本）から
  Repo Atlas 自動スコープで `Actions` ペインへ遷移し、`Lanes` へのワンクリック復帰と未完了 Action の Chat Composer 取り込みを追加
- 2026-12-17: `ATLASES` 昇格層の追加（新 4 層 `#1..#8` → `ATLASES` → `PROCs` → `PAUSED`、mem_1Ci6nNNwjUsd4Dhep2y7Xu）。
  `repos.kdl` `atlas` 属性（`vp repos atlas` / GUI `⋯` メニュー `repo:set_atlas`）と `.vp.kdl` `creo { atlas }` の 2 階層正本で
  兄弟 Repo を稼働・停止の別なく位置固定の Atlas グループ枠へ束ね、`ATLASES` と `PROCs` を単一共通縦スクロールに統合。
  Atlas グループ見出し右端の `Actions` からインラインドロワーを開閉し、`ATLASES` 内 Selected カードの重複 `Actions` ボタンを省略
- 2026-12-18: Multi-Atlas 所属と Atlas グループの並び替え（mem_1Ci8LHDpQGBcZpKNNgsYoH）。`.vp.kdl` の `creo { atlas }` を
  複数引数・複数行で、`repos.kdl` の `atlas` をカンマ区切りで書けるようにし（先頭 = Primary、正規化は `vp_paths::atlas_list`）、
  複数所属の Repo を全所属枠へ出す。Selected はクリックした枠（枠外からは Primary 枠）でだけ開き、Secondary 枠には主所属タグ。
  `⋯` はチェックボックス式 + `主` バッジ + `主にする`、CLI は `--add` / `--remove` / `--primary`。グループ見出しのホバー時 `↑` / `↓` で
  `vp-app.kdl` の `atlas-order` へ即時保存。GPUI 実機での見た目は未確認
- 2026-12-17: ① を `4×2` グリッドから 1×8 アイコンストリップ + 1 行フォーカス帯へ（案 B-2、mem_1Ci73dfoRHG2xy1p8cLqQQ）。
  セルは Repo アイコン 20px + sub-lane の `S` バッジ + 左上の番号 + 外枠の状態色 + 下辺のピン固有色バー。名前と状態語は
  ホバー中 → 選択中のピンの順でフォーカス帯へ。旧マスの 2 行テキストと子ドット（コンパクト版）は撤去。GPUI 実機での見た目は未確認
- 2026-12-23: 上段 `PINNED · #1–#8` + 下段 `OTHERS`（`ATLASES` / `PROCs`）へ再整理（#1481）
- 2026-12-24: 2 層フラットへ作り直し（mem_1CiLHMPytYHfNMNvdsc9R2）。`PINNED` / `OTHERS` / `ATLASES` / `PROCs` の見出しと
  枠・Selected カード・Atlas のインライン `Actions` ドロワー・子の状態ドットのカプセル・カード上縁の彗星を撤去。
  sub-lane を親の Lead 行に直結し、詳細は選択中の 1 lane だけに。Atlas は兄弟 Repo へ飛ぶポップオーバーになった。
  GPUI 実機での見た目は未確認
- 2026-12-24: `#1–#8` を帯より優先して先頭に固定し、sub-lane が見えている Repo は見出し行 + Lead の子行に分けた
  （mem_1CiLSGWs3H64X3p1DbBTeM）。GPUI 実機での見た目は未確認
- 2026-12-26: ヘッダーを `Lanes [検索] [+]` の 1 行にし、一覧をその場で絞り込むインライン検索と、選んだ行を中央へ寄せる
  スクロールを追加（mem_1CiPtTCLubL1pkEd6G98mR）。GPUI 実機での見た目は未確認
