# 97. Lanes サイドバーの 4 層 — 4×2 / CURRENT / PROCESSINGS / PAUSED

Status: implemented, native app verification pending (2026-12-13)
Memory: mem_1ChyEc79Mgr8ZBe2Z7u1r4
Branch slug: gpui-lanes-current-and-processings

GPUI 版 vp-app（[design 95](95-vp-app-gpui.md)）の Lanes サイドバー。以前は稼働 Repo の一覧の途中で
選択中の Repo だけを 3 段ツリーへその場で開き、その位置まで自動スクロールしていた。一覧の途中が
伸び縮みして視線が追いにくいので、役割ごとに 4 つの層へ分けた（mako 裁定 Q1〜Q8、2026-12-13）。

## 層

| 層 | 場所 | 中身 |
|---|---|---|
| ① 4×2 Current Lanes Status | 最上部 | `#1〜#8` のピン枠（`midi-pins.json` / `⌘1〜8` / MIDI ジャンプ / 空き枠 `+` で割当 / `✕` で解除）。各マスに状態語 `you` / `working` / `ready` / `idle` / `off` |
| ② CURRENT | 中央（`PROCESSINGS` 閉時は `flex_1` で中央を持ち専用スクロール。開時は実コンテンツ高に詰め、パネル高の 45% を上限に内部スクロール） | Center に開いている lane の Repo のツリー（`project > lead > sub-lane`）だけ |
| ③ PROCESSINGS | 下部の引き出し（既定は閉。開くと `flex_1` で `CURRENT` 直下の残り領域をすべて使う） | 全稼働 Repo / lane。選択中の Repo も定位置に残す（Q3 = B） |
| ④ PAUSED | その下の引き出し（既定は閉） | 停止中の Repo |

PROCESSINGS と PAUSED は排他のアコーディオン（片方を開くともう片方は閉じる）。閉じているときはどちらも
高さ 28px の 1 行バーで画面下端に待機し、PROCESSINGS は右に `● {n} you` / `{n} working` の集計を出す（0 のときは出さない）。
PROCESSINGS を開くと `CURRENT` が実コンテンツ高（上限 45%）に詰まり、PROCESSINGS が残りの空きをすべて使って展開する。稼働 Repo が 0 件のときは引き出し自体が出ないので、`CURRENT` が `flex_1` のまま空表示と PAUSED の配置を保つ。

## 表示名（Q8 = B）

`display_repo_name`（`crates/vp-app/src/ui/lanes_layers.rs`）が Repo の slug を決定論的に表示名にする。
略語テーブルは持たない。

- 大文字か空白を含む名前（`vp repos rename` などでユーザーが付けた名前）と、`.` を含む名前
  （`anycreative.tech` などのドメイン）はそのまま
- それ以外は `-` / `_` で分け、各語の先頭 1 文字だけを大文字にして空白で繋ぐ
  （`vantage-point` → `Vantage Point`、`creo-ui` → `Creo Ui`、`8-control` → `8 Control`）

4×2 の root（`lead`）lane のマスは図 = Repo の表示名、地 = セッション名（無ければなし。全マスが `lead` で
並ぶのを避ける）。sub-lane のマスは図 = セッション名（無ければ sub-lane 名）、地 = Repo の表示名。
CURRENT の見出し、PROCESSINGS / PAUSED の行、`⌘K` Switcher も表示名を使う。Switcher の絞り込みは
表示名と元の slug、セッション名に当てる。

## セッション名（利用者が付ける名前）

lane の名前枠（`lead` / slug が出ていた所）には、利用者が明示的に付けたセッション名を優先して出す。

- 正本は daemon の session registry（`SessionEntry.title`、`crates/vantage-point/src/lane/session_registry.rs`）。
  保存時に 1 行へ詰め、80 文字で切る。空は解除（既定名に戻す）
- GUI の解決は `resolve_lane_custom_session_title`（`crates/vp-app/src/ui/workspace.rs`）。対象は UI で
  今見ている session（セッションチップの切替に連動）で、registry の `title` → Claude Console の明示
  `/rename`（transcript の `customTitle`）の順。ACP などの自動生成タイトルは拾わない
- 図・地: root は Repo の表示名が図のまま、地の `lead` 枠がセッション名になる。sub-lane はセッション名が図、
  地が Repo の表示名。CURRENT の見出し、Workspace ヘッダ、titlebar、切替 HUD は lane 名枠をそのまま置き換える
- 変更の入口は 3 つで、どれも daemon の `session_set_title` に流れる（session 省略時は focused）:
  CURRENT / Workspace ヘッダのタイトルのダブルクリック編集（Enter で確定・Escape で破棄、IME 変換中は無視）、
  chat の `/rename <名前>`（engine へは送らない。引数なし・`--clear` で解除）、`vp lane rename`
- GUI は楽観更新し、失敗したら自分が書いた値のままのときだけ元に戻す。成功時の正規化後の値は daemon が
  `Diff::Update` を契機に再配信する lane snapshot（`build_lanes_snapshot` が registry から投影）で届く
- now 行（2 行目）に Claude の `/rename` を出していた予備表示は、名前枠に移したので出さない

### root（Lead）lane の印 — 地側の `Compass`

root（Lead）lane を示す印は `CreoIconName::Compass`（mako 裁定「地側かな」、Todo `mem_1ChzTiY3zCd9Cr4QGV9Xy4`）。
どの面でも図（白いタイトル）にせず、地（`text_tertiary`、控えめなサイズ）に置く。不透明度は、消灯で
減光する Lanes の行（4×2 / PROCESSINGS / CURRENT）では行の地に従い、減光の無い面（Switcher / Workspace /
titlebar / HUD / セッションチップ・タブ）では 1.0。
描画は共通の `render_lead_compass`（`lanes_panel.rs`）。root の判定は `is_sub_lane` の否定（旧 root 名も root）で、
live lane が無いピン先・切替先はアドレス末尾の lane 名で決める（`lane_target_is_root`）。

| 面 | 置き場所 | サイズ |
|---|---|---|
| 4×2 のマス | 2 行目（地の行）の左端。セッション名が無くても単体で出る。offline のマスには出さない | 9px |
| PROCESSINGS の root 行 | 1 行目の図（Repo 表示名）の右の地ラベル（セッション名 / `lead`）の先頭 | 10px |
| `⌘K` Switcher の root 候補 | 図の横の地ラベルの先頭（停止中の Repo には出さない） | 10.5px |
| CURRENT の root 行 | 地メタ行（agent · model · ⑂ branch）の先頭。地メタ行が出ない設定では 2 行目の status 地行の先頭 | 10.5px |
| Workspace ヘッダ | ①（地）Repo 名と同じ地クラスタの先頭 | 11px |
| titlebar の中央ピル・切替 HUD | 地ラベル（Repo 表示名）の先頭。`TitlebarLanePillModel` / `LaneSwitchHudPayload` の `is_root_lane` で決める | 10.5px |

複数セッションの lane でも、Lead（root）session の表現を `Compass` に揃える。セッションチップは
`SessionChip.is_root`（`key == registry.root`）のチップ先頭に 9.5px の `Compass`、Workspace のセッションタブの
印も `Compass`（以前の緑の `★` は外した）。「Lead に昇格」チップと読むだけの `Lead` の印は文字列の `★` を外し、
アイコンに `Compass` を渡す（Workspace のコンソール toolbar と chat の Status Header）。

## CURRENT の lane 行

now / 状態語 / agent・model / branch / Wire inbox / Local URLs / Pin / Restart / Delete に加えて:

- `SubStatusWire` の地トークン: `Tier {diff_tier}`、`~{dirty_count}`、`↑{ahead}`、`↓{behind}`、`merged`（0 と欠けは出さない）
- セッションが 2 つ以上ある lane はセッションチップ（`#1 Chat` / `#2 Console`。`tui` が Console）。
  通常クリックは solo、`⌘+クリック` は並列トグル。layout は `VpShell::click_session_tab` に任せる
- chat セッション（`tui` 以外）で稼働中の Subagent を lane の子枝として出す（`ChatState::subagent_overviews(Running)`）。
  完了すると次の描画で消える。クリックするとその lane・session へ移り、Rsidebar の Subagents を開く

## PROCESSINGS の並び

1. ピンを持つ Repo が最上段（その Repo のピンの最小番号の昇順）
2. ピンの無い Repo は needs_you の帯が先、帯の中は熱量の降順。needs_you は `is_lane_needs_you`
   （awaiting_input / flow_state の `awaiting_user`・`blocked` / wire 未読）で、熱イベントの「needs_you の発生」も同じ定義
3. 同点は `ordered_repos` の順（daemon の並び。`vp repos reorder` がそのまま効く）
4. Repo の中の lane はピン番号の昇順 → lead → sub-lane（名前順）

熱量は `session.json` の `repo_warmth`（repo path → `heat_score` / `last_heat_ms`）に永続し、読むときに
半減期 4 時間で減衰させる。熱イベントは次の 4 つだけで、lane を選ぶ（チラ見の select_lane）だけでは上がらない。

| 熱イベント | 観測する場所 | 加熱量 |
|---|---|---|
| PAUSED からの起床 | `resume_repo_and_focus` / `resume_repo_background` | 1.0 |
| チャットのプロンプト送信 | `AppEvent::ConversationSubmit`（`app/mod.rs`） | 1.0 |
| コンソール入力 | `AppEvent::TerminalWrite`（60 秒の窓でまとめる。alt-screen のホイールが送る矢印キーと画面クリアは見ているだけなので除く。キーボードの ↑↓ だけの入力も同じバイト列なので熱にならない（続く Enter で熱になる）。 | 0.5 |
| needs_you の発生 | `handle_event_batch` の前後の差分（batch の前から知っていた lane だけ。lane と同じ batch で届いた needs_you は発生と数えない。wire 未読が lane より後の batch で届いた場合は発生と数える） | 0.75 |

`currents_order` は従来どおり daemon の並びの写し（[design 24](24-vp-spine.md): 並びの正本は daemon）。
PAUSED・`⌘K`・MIDI の順もこれに揃う。

ホバー中は並びを凍結する。カーソルが外れたとき、またはピン / `⏸` を操作したときに最新の並びへ反映する。
引き出しが開いていて並びが変わったら、`vp-rhythm` の半拍（既定 82.7 BPM → 363ms、Live Editor の `rhythm.bpm` に連動）で席替えする（FLIP。
前のコマで測った位置から `Δy → 0`、イージング `1 - (1 - u)^2.15`、途中で反転しても見えている位置から
滑り直す）。reduced motion では即座に入れ替える。PROCESSINGS の開閉はヘッダバーのトグル（および PAUSED を開いたときの排他クローズ）のみで行い、
PROCESSINGS の lane 行で別の lane へ切り替えても引き出しは自動で閉じない。行の右の操作（Pin、`⏸`、Wire）は引き出しを開いたまま使える。

## 通電ネオン ON / 消灯ネオン管（Q5 / Q7 = A、選択表現は案 B で最小面積化）

4×2・CURRENT・PROCESSINGS のどこでも、光るのは選択中の 1 lane だけ。選択の緑は面積を最小にする
（mako 裁定「BかAだな。Bから見てみたい」、Todo `mem_1ChzLF5sppqfVZyqd6uSXw`）。

- 選択中（CURRENT・PROCESSINGS の行）: 行の面・枠・タイトルに緑は使わない。無彩色の暗面
  （`surface_bg_emphasis`）、無彩色の枠（`surface_border`）、純白のタイトル（`text_primary`）。lane の選択を
  示す緑は、Status Dot（`PresenceDot`）を囲む `brand_primary` の 1px の外周リング（`◉`）1 本だけ
  （Todo `mem_1ChzTiY3zCd9Cr4QGV9Xy4`。それまでの左縁の短冊 LED は撤去した）。リングは dot から
  `DOT_SELECTION_RING_OUTSET_PX`（2.5px）張り出し、内側に暗い隙間を挟む（8px の dot なら外径 13px）。
  描画は `render_lane_presence_dot`（`lanes_panel.rs`）で、dot の箱に重ねるだけなので、選択の有無で行の幅・
  高さ・第 2 段の幹の X（`TREE_L2_TRUNK_X`）は動かない。張り出しは行の左 padding（lead 3px / sub 4px）の内側に
  収まり、dot に接する `overflow_hidden` の箱は負の margin と同量の padding で張り出しぶん左へ広げて切らせない
  （その箱の幅は `flex_1` か親の stretch に任せる。`w_full` と併用すると右端が張り出しぶん縮む）。
  CURRENT で dot の真下から子へ下ろす縦幹は、通電中だけリングの下端から生やす（`dot_ring_stub_drop`）。
  CURRENT のツリーの枝の通電色はそのまま
- 選択中（4×2 のマス）: マスの面・枠・ラベルに緑は使わず、左端の縦バーも撤去した。暗面・枠・純白ラベルは行と同じで、
  選択を示すのは `#n` と下辺 2px のバーのピン固有色だけ
- 選択の表現とは別の信号は、選択中の行・マスの中でも自分の色を持つ: 稼働中 Subagent のドット
  （`brand_primary`、下の「子の状態・数のグルーピングドット」）と、セッションチップの選択中の 1 つ
  （`brand_primary_subtle` の面・`brand_primary` の枠・緑ティントの文字。lane ではなく session の選択）
- 非選択: 枠を消さず、未点灯のガラス管の輪郭（`surface_border_subtle` × 0.45）と暗面（`surface_bg_subtle` × 0.28）を残す。
  タイトルは `text_secondary` × 0.78、地メタは 0.52、PresenceDot とバッジは 0.48。ホバーで予熱
  （`surface_bg_emphasis` × 0.65 / `surface_border` × 0.75。選択中の 1.0 と半段の差をつける）
- パイロット球: 非選択でも needs_you か wire 未読がある lane は、PresenceDot と `you` / `W{n}` だけ明度 1.0
- CURRENT のツリーカードの左端に常時引いていた `brand_primary` のバーは外した（Repo 全体が点灯して見えないように）

## 子の状態・数のグルーピングドット

親の行に、子の状態と数を極細のカプセルに入れたドットで並べる（数字の代わり）。カプセルは最大 2 つで、
0 件の側は出さない。両方 0 件なら何も出さない（`ChildDotsSummary::is_empty`）。

| カプセル | 1 粒 | 色 |
|---|---|---|
| sub-lane | sub-lane 1 本（径 4.5px、コンパクト 3.5px） | needs_you か wire 未読 = `semantic_warning`（非選択でも 1.0）、working = `semantic_info`（選択中 1.0 / 非選択 0.85）、待機 = `text_tertiary`（選択中 0.55 / 非選択 0.38） |
| 稼働中 Subagent | Subagent 1 件（径 3.0px、コンパクト 2.5px） | `brand_primary`（選択中 0.92 / 非選択 0.75） |

- sub-lane のドットは重要度順（needs_you → working → 待機）に並べる（`ChildDotTone` の `Ord`）
- 上限は 5 粒（4×2 のコンパクトは 4 粒）。超えた分は `+n` を `text_tertiary` で添える
- カプセル: `surface_bg_subtle` × 0.55 の面、`surface_border_subtle` × 0.65 の枠、高さ 12px（コンパクト 9.5px）
- 4×2 のマスは幅が狭いので、ドットのクラスタの方を縮めて右から切り、状態語（パイロットの `you` を含む）を必ず残す

| 面 | 中身 |
|---|---|
| CURRENT の Repo 見出し | sub-lane カプセルだけ（以前の lane 数の数字を置き換える。stalled のときは `stalled` のまま） |
| CURRENT の `lead` 行 | sub-lane を `▸` で折りたたんでいる間だけ、隠れている sub-lane と、その配下の稼働中 Subagent の総数 |
| PROCESSINGS の行 | root 行 = その Repo の全 sub-lane + `lead` 自身の稼働中 Subagent。sub-lane 行 = その sub-lane 自身の稼働中 Subagent |
| 4×2 のマス（2 行目、状態語の左、コンパクト） | root のピン = その Repo の全 sub-lane + Repo 全体の稼働中 Subagent。sub-lane のピン = その sub-lane 自身の稼働中 Subagent。offline のマスには出さない |

## `vp-rhythm` — 向き・重力・拍の統一（2026-12-14、mako 裁定）

画面のアンビエントな動き（Composer 上縁・`CURRENT` 上縁の横帯、ツリーの枝、PROCESSINGS の席替え）は、
`vp-rhythm` の 3 つの軸で決まる。実装は `crates/vp-app/src/ui/ambient_path.rs`（`AmbientTuning`）。

経緯: 以前は `CURRENT` 上縁だけが右→左に走っていた（mako「これだけ逆方向、微妙だった」）。
「右と下に向かうってベクトルを rhythm で統一」「（重）力をパラメータ化したら誘導に使える」
「拍こそパラメータしたい」を受けて、向き・重力・拍を分けてノブにした。

### 向き — 既定は右（`+X`）・下（`+Y`）

- 横 `HorizontalFlow { Right, Left }`、縦 `VerticalFlow { Down, Up }`。既定は `Right` / `Down`
- `AmbientPolyline::oriented` が、始点 → 終点の正味の変位 `(dx, dy)` を軸の符号 `(sx, sy)` に射影し、
  `dx·sx + dy·sy < 0` なら折れ線を反転する（射影が 0 なら縦が `Up` のときだけ反転）。L 字の枝は縦横の
  変位の大きいほうが勝つ
- Composer 上縁（`render_sweep_band`）と `CURRENT` 上縁（`render_current_top_comet`）は同じ正規の折れ線
  `horizontal(h/2, 0, w).oriented(..)` を使う。既定ではどちらも左端から右端へ走る（`CURRENT` も左→右に統一）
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
| 横帯（Composer 上縁 / `CURRENT` 上縁） | `rhythm.band.sweep_beats` = 8 拍（≈ 5.804 秒） | `rhythm.band.rest_beats` = 4 拍（≈ 2.902 秒） |
| ツリーの枝 | `rhythm.branch.sweep_beats` = 4 拍 | `rhythm.branch.rest_beats` = 2 拍 |

- 枝の遅れも拍で数える: 行の枝 = 1/4 拍、`lead` から下ろす子の幹 = 1/2 拍、Subagent の枝 = `1/8 × (i + 1)` 拍。
  遅れは `elapsed - delay` で効くので、親 → 子へ光が実際に遅れて伝わる
- PROCESSINGS の席替え（FLIP）は `flip_glide_duration_for_bpm(bpm)` = ライブの `bpm` の半拍
  （82.7 BPM で ≈ 363ms）。作った時点の長さを `FlipTrack.duration` に持つ
- 横帯は共有クロック `AMBIENT_EPOCH`・位相 0 で、Composer 上縁と `CURRENT` 上縁が同じ瞬間に走る
- 以前の倍率ノブ `ambient.sweep.speed`（既定 2.3x）は廃止した。既定値どうしで比べると、横帯は以前より
  2.3 倍ゆっくり走る（8 拍そのまま）。速さは `bpm` と拍数で決める

### `needs_you` の視線誘導 — 重力を `+1.0` へ自動シフト

応答待ち・未読 wire（`is_lane_needs_you`）がある面・枝だけ、`AmbientFlowActivity::NeedsYou` として
実効重力を `NEEDS_YOU_PULL_GRAVITY = +1.0` に切り替える。色や帯は増やさず（スイープ色は `brand_primary` のまま）、
加速だけで目的地へ視線を運ぶ。

| 面 | `NeedsYou` の条件 |
|---|---|
| lane 行の枝 / `lead` の子の幹 / 稼働中 Subagent への幹 | その lane が `is_lane_needs_you`（Subagent の枝そのものは常に `Active`） |
| `CURRENT` 上縁 | `CURRENT` の Repo のどれかの lane が `is_lane_needs_you`（そうでなく working / 稼働中 Subagent があれば `Active`） |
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

calculation は `lanes_layers.rs` / `lanes_panel.rs` / `session_state.rs` / `lane_switcher.rs` の単体テスト。
WKWebView ではなく GPUI の描画なので、実機での見た目（ネオン・席替え・ホバー凍結）は別途確認する。
