# 97. Lanes サイドバーの層 — 1×8 ピン / ATLASES / PROCs（Selected 展開）/ PAUSED

Status: implemented, native app verification pending (2026-12-17、`ATLASES` 昇格層を追加した新 4 層)
Memory: mem_1ChyEc79Mgr8ZBe2Z7u1r4（旧 4 層）/ mem_1ChzuSELhyC8tykWPCs4KR（3 層統合）/ mem_1Ci6nNNwjUsd4Dhep2y7Xu（`ATLASES` 昇格層）/ mem_1Ci73dfoRHG2xy1p8cLqQQ（1×8 ピンストリップ）/ mem_1Ci8LHDpQGBcZpKNNgsYoH（Multi-Atlas 所属 + グループ並び替え）
Branch slug: gpui-lanes-current-and-processings → lanes-processings-selected → lanes-atlas-grouping → lanes-pin-1x8-icon-strip → lanes-multi-atlas-reorder

> 2026-12-14 に旧 `CURRENT` 層を廃止して 3 層へ統合したのち、2026-12-17 に兄弟 Repo を Creo Atlas 単位で束ねる
> **`ATLASES` 昇格層** をピンデッキ直下・`PROCs` の上段に追加して現在の 4 層（`#1..#8` → `ATLASES` → `PROCs` → `PAUSED`）になった。
> 以降の旧節で `CURRENT` と書いているものは、`ATLASES` / `PROCs` の中で定位置に開く **Selected カード**のことと読む。

GPUI 版 vp-app（[design 95](95-vp-app-gpui.md)）の Lanes サイドバー。以前は稼働 Repo の一覧の途中で
選択中の Repo だけを 3 段ツリーへその場で開き、その位置まで自動スクロールしていた。一覧の途中が
伸び縮みして視線が追いにくいので、役割ごとに 4 つの層へ分けた（mako 裁定 Q1〜Q8、2026-12-13）。

その 4 層では選択中の Repo が `CURRENT` と `PROCESSINGS` に二重に出て、`PROCESSINGS` を開くと `CURRENT`（45% 上限）と
縦の領域を奪い合った。2026-12-14 に `CURRENT` 層と `PROCESSINGS` の開閉をやめ、3 層へ統合した（mako 裁定 Q1〜Q4）。

## 層（新 4 層: `#1..#8` / `ATLASES` / `PROCs` / `PAUSED`、2026-12-17）

| 層 | 場所 | 中身 |
|---|---|---|
| ① 1×8 ピンストリップ + フォーカス帯 | 最上部 | `#1〜#8` のピン枠を 1 行 8 等分のアイコンストリップで（`midi-pins.json` / `⌘1〜8` / MIDI ジャンプ / 空き枠 `+` で割当 / ホバー時の `✕` で解除）。状態はセルの外枠の色、名前と状態語（`you` / `run` / `ready` / `idle` / `offline`）は直下の 1 行フォーカス帯（下の節） |
| ② ATLASES | 中央の単一共通スクロール上段（昇格済み Repo が 0 件のときは見出し自体を出さない） | Creo Atlas に紐付けた（昇格させた）Repo 群を Atlas グループ枠ごとに**位置固定**で束ねる。同じ枠内で稼働中 `●` Repo（Selected 時は 3 段ツリー、非選択は root 1 行）と停止中 `○` Repo（1 行 + `▶`）が隣接して並び、グループ見出し右端の `Actions` からインラインドロワーを開閉する |
| ③ PROCs | 中央の単一共通スクロール下段（常時展開。`ATLASES` と同じ 1 本の `flex_1().min_h_0()` 縦スクロール領域を共有） | 未昇格の全稼働 Repo（熱対流 + FLIP 席替え）。選択中の Repo は定位置のまま **Selected カード**（3 段ツリー）として開き、非選択の Repo は root 行 1 本 |
| ④ PAUSED | 下端の引き出し（既定は閉、`flex_shrink_0`、未昇格の停止中 Repo が 0 件なら出さない） | 未昇格の停止中 Repo |

### ① 1×8 ピンストリップ + 1 行フォーカス帯（2026-12-17、案 B-2）

Memory: mem_1Ci73dfoRHG2xy1p8cLqQQ。以前の `4×2` グリッドは狭いマスに 2 行の文字を詰めて切れやすく、
縦も 36px のマスを 2 段使っていた。VP Board の試作で mako が案 B-2 を選んだ（`render_pin_deck` / `render_pin_deck_cell` /
`render_pin_readout`、calculation は `lanes_layers.rs`）。

- **ストリップ**: 1 行 8 等分（高さ 36px、間隔 3px）。左から `#1..#8` で、nanoKONTROL2 の 8 トラックと 1:1
- **セルの中身**（文字は持たない）:
  - 中央に Repo アイコン 20px（`.vp.kdl` の画像 / 組み込み / Luau。無い Repo は表示名の最初の英数字のモノグラム
    = `pin_monogram`）。選択中・ホバー中は 1.0、それ以外は 0.72（`pin_icon_alpha`）。拍は取らない（8 個が同時に脈打たないように）
  - sub-lane のピンはアイコン右下に 9px の角丸 `S` バッジ。Lead のピンはアイコン単体（同じ Repo の Lead と sub-lane を並べた時の見分け）
  - 左上に極小のトラック番号 `1..8`（選択中はピン固有色、非選択は `text_tertiary` × 地の明度 `meta_alpha`）
  - 下辺 2px のバー = ピン固有色（選択中は solid、非選択・offline は 0.28）。セルの中でピン固有色を使うのは、このバーと選択中のトラック番号だけ
  - **外枠 = 状態**（`pin_deck_cell_border_tone` / `pin_border_tone_alpha`）。優先順は offline → needs_you → working → ready → 待機:

    | 状態 | 色 | 不透明度（選択中 / 非選択） |
    |---|---|---|
    | needs_you | `semantic_error` | 1.0 / 1.0 |
    | working | `semantic_info` | 1.0 / 0.65 |
    | ready | `semantic_success` | 0.85 / 0.55 |
    | 待機 | 選択中 `surface_border`、非選択 `surface_border_subtle` | 1.0 / 0.45 |
    | offline | `surface_border_subtle`（セルごと `opacity(0.45)`） | 1.0 |

  - 状態は外枠が担うので、右上に常設の印（以前のパイロット球）は置かない。右上はホバー中だけ解除の `✕` を出す
    （`occlude` しない。✕ に乗った時にセルの hover が外れて ✕ が消える、を避けるため。jump への伝播は
    mouse down / click の `stop_propagation` で止める）
  - 空き枠: 薄い枠 + 左上の番号 + 中央の `+` + 下辺の 0.28 のバー。クリックで `assign_active_lane_to_pin`
- **フォーカス帯**（ストリップ直下の 1 行、16px）: `resolve_pin_readout` が 1 つだけ選ぶ。
  ホバー中のスロット（`LanesPanelState.hovered_pin_slot`、セルの `on_hover` で `next_hovered_pin_slot`）→
  選択中のピン → ガイド（`⌘1–8 でジャンプ ・ ホバーで詳細`）。ピン留め済みは `#n`（ピン固有色）+
  `pin_display_label` のフル名 + 状態語（`pin_readout_word`: `you` = `semantic_error` / `run` = `semantic_info` /
  `ready` = `semantic_success` / `idle`・`offline` = `text_tertiary`）。ホバー中の空き枠は「アクティブ Lane をピン留め」。
  ピンが 1 つも無くホバーも無い時は帯ごと出さない（高さを使わない）
- 維持したもの: クリックで `select_pin_by_number`、`⌘1..8` / MIDI ジャンプ、各ボタンの `aria_label`
  （`Pin #n: <フル名> — <状態語> (⌘n)`、offline は `Pin #n: <フル名> (offline)`）、offline の `opacity(0.45)`

### `ATLASES` 昇格層（`crates/vp-app/src/ui/lanes_atlases.rs`）

同じプロダクト（Creo Atlas）に属する兄弟 Repo（例: 本体・ポータル・プラグイン）が稼働中 `PROCs` と最下部 `PAUSED` に分断されるのを防ぐ昇格層（Memory: `mem_1Ci6nNNwjUsd4Dhep2y7Xu`）。

1. **単一共通スクロールと位置固定**:
   - `ATLASES` と `PROCs` は別々のスクロール箱に分けず、中央の **1 本の共通縦スクロール（`lanes-processings-scroll`）** の中に上下に流す（Atlas が増えても `PROCs` が潰れない）。
   - `ATLASES` 内のグループ順とグループ内の Repo 順（登録順）は**位置固定**で、熱対流や FLIP 席替えを行わない。グループ順は `vp-app.kdl` の `atlas-order "<鍵>" …`（`Settings::atlas_order`、Atlas 鍵 = 解決できた Atlas は ID、できない指定は `spec:<小文字>`）に書かれたグループがその順で先、残りは所属 Repo のうち `ordered_repos` 登録順で最初に来るものの順で後ろに並ぶ（`promote_to_atlases`）。各 Atlas グループは `ChevronDown` / `ChevronRight` で開閉でき、折りたたんだグループでも Selected カードの Repo だけは見失わないよう残す（`visible_atlas_members`。複数所属の Repo は Selected を開く枠でだけ残す）。
   - **グループの並び替え**: 各グループ見出しに **ホバーした時だけ** 単色 Phosphor `ChevronUp` / `ChevronDown` が現れ（待機中の見出しは静かなまま。先頭の `↑`・末尾の `↓` は無効の薄い表示）、1 クリックで隣と入れ替えて `atlas-order` を即時保存する（`moved_atlas_order` → `move_atlas_group`）。保存するのは押した時点の表示順そのもの（書かれていなかったグループの位置も見たままで固定）で、今は所属 Repo の無い保存済みの鍵は後ろに残す。
   - 停止した兄弟 Repo も `PAUSED` へ落ちず、同じ Atlas グループ枠内に `○` 1 行（行クリックで起動＆フォーカス、右端 `▶` でバックグラウンド起動）として留まる。
   - 共通スクロール内で `ATLASES` の有無・開閉・インラインドロワー開閉により下段 `PROCs` の開始 Y 座標が変化したコマ（`atlas_layout_signature` / `compute_shared_scroll_layout`）では、その 1 コマだけ `PROCs` の FLIP グライドを抑止して旧座標からの跳びを防ぐ。視界外 reveal（`resolve_reveal_scroll_item_idx`）は `PROCs` と `ATLASES` の両方を解決する。
2. **昇格の 2 階層正本と GUI / CLI 操作**:
   - 実効の所属 Atlas 指定列（`effective_atlas_specs`、**先頭 = Primary**）は **VP ローカル設定（`repos.kdl` の `atlas` 属性、SurrealDB `repos.atlas` ミラー、`AtlasOverride` の 3 状態: 属性なし = `.vp.kdl` 継承 / `atlas=""` = 明示的解除 / `atlas="a,b"`（カンマ区切り）= その列で昇格）→ `<repo>/.vp.kdl` の `creo { atlas … }`** の優先順で解決する。ローカル設定は `.vp.kdl` の列と足し合わせず **完全に上書き** する。ID・表示名・path slug の違いは `resolve_atlas_by_spec`（`atlas_identity` / `atlas_keys_of`）で同一 Atlas グループへ束ねる。
   - **Multi-Atlas 所属**: 1 つの Repo は複数の Atlas に所属できる（例: `plugin-creo-memories` = 本体の `creo-memories`（Primary）+ 横串の `plugins`）。`.vp.kdl` は `creo { atlas "creo-memories" "plugins" }`（1 行複数引数）と `atlas` の複数行の両方を受け、`repos.kdl` は 1 行のまま `atlas="creo-memories,plugins"`。正規化（trim・空要素除去・大小文字を無視した重複除去、先勝ち）の正本は `vp_paths::atlas_list`。daemon / Unison / sidebar IPC / DB はカンマ区切りの文字列のまま運ぶ（旧来の単一指定は 1 要素の列として読める）。Atlas 指定にカンマは使えない（`.vp.kdl` に書けば理由付きでその値だけ弾く。CLI の位置引数は `repos.kdl` と同じくカンマで分け、`--add` / `--remove` / `--primary` のカンマ入りはエラー）。Actions の自動スコープは、一部の値だけ不正でも残った Primary を使う（有効な所属が 1 つも無いときだけ理由を出す）。
   - Repo は **所属する全 Atlas グループのメンバー** になり、1 つでも所属があれば `PROCs` / `PAUSED` から抜ける。ただし Selected カード（3 段ツリー）を開くのは 1 枠だけ（`expanded_atlas_key`）: その枠の中で Repo をクリックしたならその枠（`AtlasesViewState::selected_atlas_key` + `selected_atlas_repo`）、枠外（`⌘K`・`#1..#8` ピン・`PROCs`・外部からの選択、記録が別の Repo のもの）なら **Primary の枠**。他の所属枠では選択中でも 1 行のコンパクト行のまま。別の Repo を選ぶと `select_lane` がクリック枠の記憶を捨てる（同じ Repo を枠外から選び直したときはクリック枠のまま — 停止中の行の「起動してフォーカス」は枠の記憶の後に `select_lane` が届くため、同じ Repo では消さない）。視界外 reveal もこの枠を指す（`compute_shared_scroll_layout` の `home_keys`）。
   - **Secondary 枠の主所属ヒント**: Secondary 枠（Primary ではない所属の枠）に並ぶ Repo の名前の右横に、Primary Atlas の表示名を地側の控えめなタグで添える（`primary_atlas_hint` → `render_primary_atlas_hint`）。
   - **要素 ID と状態の鍵**: 同じ Repo が複数枠と `PROCs` に出ても GPUI の `ElementId` と `⋯` メニューの開閉が混線しないよう、行・カードは区画（`RowScope`: `procs` / `paused` / `atlas-<鍵>`）で ID を区切り、`⋯` の開閉は `atlas_scope_key(区画, repo_path)` を鍵にする（Atlas 枠の区画は `atlas_member_id_scope(鍵)`。高さの署名 `atlas_layout_signature` は同じ組み立ての `atlas_frame_menu_key` で見て、両者の一致はテストで固定している）。lane のインライン wire inbox / ローカル URL も開いた区画を覚え（`open_wire_scope` / `open_links_scope`、`inline_lane_panel_open_here`）、開いた枠にだけ出す。
   - **Primary の責務**: 単一 Atlas を要する文脈 — Repo の `Actions` ボタンの自動スコープ（`effective_repo_actions_atlas_spec`）、`RepoManifest::creo_atlas` / `RepoBadge::creo_atlas`（= `creo_atlases.first()`）を読む Creo 連携先 — は先頭（Primary）だけを使う。
   - GUI: Selected カード 1 段目右端、稼働フラット root 行右端、および停止中 Repo 行右端の `⋯`（`CreoIconName::DotsHorizontal`）コンテクストメニュー（`atlas_menu_entries` → `repo:set_atlas` → daemon `repos/set_atlas`）から、コミット不要で所属を編集できる。Creo の各 Atlas はチェックボックス式（単色 Phosphor `Check`）に **クリックで追加（末尾、Atlas ID で）/ 解除**、Primary には控えめな `主` バッジ、Secondary の右端に `主にする`。Creo 一覧に無い指定で所属している分も外せるよう後ろに並ぶ。下段に `すべて解除（PROCs へ戻す）`（所属があるとき）と `.vp.kdl に従う（…）`（ローカル設定があり `.vp.kdl` に所属があるとき）。所属が 0 件になる操作は、`.vp.kdl` に所属があれば `atlas=""`（明示的解除）、無ければ属性ごと消す。メニュー内にもゴミ箱アイコンは出さない。
   - CLI: `vp repos atlas <path>` で確認、`vp repos atlas <path> <atlas>...`（列を一括設定、先頭 = Primary）、`--add <atlas>`（実効の列の末尾へ）/ `--remove <atlas>`（0 件になれば解除）/ `--primary <atlas>`（先頭へ、無ければ先頭に足す）/ `--off` / `--inherit` で変更できる（`AtlasOverride::apply`）。
3. **Atlas 見出し直結のインライン `Actions` ドロワー**:
   - 各 Atlas グループ見出し右端に `CreoIconName::Tray`（`lrail::section_icon(NavSection::Actions)` と同一正本）の `Actions`（未完了件数があるときは `Actions · N`）ボタンを **1 つだけ** 置く。
   - クリックすると見出し直下にインライン `Actions` ドロワー（同時に 1 つ）が開閉し、`Lanes` 画面のまま兄弟 Repo を見ながらその Atlas への Quick Capture、未完了 Action の完了トグル、アクティブ lane の Chat Composer への `取り込む`（`CreoIconName::Chat`、`append_action_to_draft` 共通化）、および `Actions ペインで開く` ジャンプ（`open_for_atlas`）を行える。
   - `ATLASES` 内の Selected Repo カード 2 段目ヘッダーからは重複する `Actions` ボタンを省き、`+` と `⏸` の 2 ボタンのみに削ぎ落とす（`focus_repo_header_actions_for(true)`。未昇格 `PROCs` の Selected カードは `Actions` / `+` / `⏸` の 3 ボタンを維持）。

PROCs の常設ヘッダは高さ 26px の 1 行バー: `PROCs {count}` と、右に `● {n} you` /
`{n} working` の集計（0 のときは出さない）。開閉のシェブロンもトグルも無い。集計は畳んだ sub-lane も含めた全 lane で数える。
PAUSED の開閉は中央スクロールに影響しない（排他のアコーディオンは廃止）。昇格 Repo も稼働 Repo も 0 件のときは主領域に空表示（`+ Repo` / PAUSED からの再開の案内）を出し、PAUSED は下端に留まる。

## 3 層統合 — Selected のインプレース展開（Q1〜Q4）

- **Q1 定位置で開く**: 並び（ピン → needs_you → 熱対流、ホバー凍結、半拍の FLIP 席替え）は変えない。
  `partition.focus()` の Repo は、その並びの位置のまま `render_focus_repo_card` の Selected カードとして描く
  （上縁の `vp-rhythm` 彗星帯・3 段ツリー・セッションチップ・Subagent 枝・`Actions` / `+` / `⏸`・Local URLs・Wire・
  `Tier` / `~dirty` / `↑↓`・ダブルクリック編集・選択リング `◉`）。選択中の Repo の二重表示は無くなる。
  常時展開なので、ホバー凍結は `processings_hovered` だけで決める
- **Q2 非選択は root 1 行**: 非選択の Repo は root（`lead`）行 1 本だけを描く。配下の sub-lane と `lead` の
  稼働中 Subagent は、root 行のグルーピングドットで示す。ピン順で sub-lane が先に並んでも root 行を選び、
  root が無ければ先頭行（起動中の仮置き行を含む）に倒す（`processings_group_view`）。
  `ProcessingRepoGroup.rows` は描画で畳んでも全 lane を保持する — 並び替えの `min_pin_slot` / `needs_you` と
  ヘッダの you / working 集計は、畳んだ sub-lane も入力にする。`#1..#8` ピン / `⌘1〜8` / `⌘K` で非選択 Repo の sub-lane を
  直接選ぶと、その Repo が focus になって Selected カードが開き、その sub-lane に `◉` が点く
- **Q3 視界外のときだけ寄せる**: Selected の Repo が別の Repo に切り替わったら reveal を予約し、次のコマで
  前のコマの layout（Selected カードの高さが出た後）を測って `reveal_scroll_offset`（`lanes_layers.rs`）で判定する。
  カードの見出し（上端から 28px = `REVEAL_HEAD_PX`）が見えていればスクロール位置を動かさない。上に外れていれば
  上端を合わせ、下に外れていれば収まるカードは下端、viewport より高いカードは上端を合わせる（可動域に収める）。
  測れないまま 8 コマ続いたら諦める。最初の描画と、同じ Repo の中での lane の切り替えでは寄せない
  （高いカードの中で sub-lane をクリックするたびに上端へ跳ぶのを避ける）
- **Q4 FLIP の高さ整合**: 席替えの旧位置は前のコマの `processings_scroll.bounds_for_item(idx)`（scroll の子 1 つ = Repo 1 つ）。
  Selected が切り替わったコマは、開くカードと畳む行の高さが入れ替わって旧位置（古い高さ）からの席替えが跳ぶので、
  そのコマは滑らせずに即座に入れ替える（走っていた席替えも消す）。ツリーの開閉は並びを変えないので席替えを起こさない

## 表示名（Q8 = B）

`display_repo_name`（`crates/vp-app/src/ui/lanes_layers.rs`）が Repo の slug を決定論的に表示名にする。
略語テーブルは持たない。

- 大文字か空白を含む名前（`vp repos rename` などでユーザーが付けた名前）と、`.` を含む名前
  （`anycreative.tech` などのドメイン）はそのまま
- それ以外は `-` / `_` で分け、各語の先頭 1 文字だけを大文字にして空白で繋ぐ
  （`vantage-point` → `Vantage Point`、`creo-ui` → `Creo Ui`、`8-control` → `8 Control`）

ピンの名前（`pin_display_parts` / `pin_display_label`。1×8 ストリップではフォーカス帯と `aria_label` に出す）は、
root（`lead`）lane なら図 = Repo の表示名、地 = セッション名（無ければなし。`lead` ばかり並ぶのを避ける）。
sub-lane なら図 = セッション名（無ければ sub-lane 名）、地 = Repo の表示名。
CURRENT の見出し、PROCESSINGS / PAUSED の行、`⌘K` Switcher も表示名を使う。Switcher の絞り込みは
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
| `active` | 選択中 / フォーカス中か（CURRENT と Workspace ヘッダは常に `true`、PROCESSINGS は選択中の行、⌘K は選択中の候補） |
| `theme` | `"dark"` / `"light"` |
| `rhythm` | `{ active, phase }`。`vp-rhythm` が動いている時（稼働中・応答待ちで reduced motion でない）だけ `active = true` と拍の位置 `0.0..1.0`。それ以外・`paused`・⌘K は `active = false, phase = 0.0` |

状態の出どころ: CURRENT は上縁の彗星と同じ activity（どれかの lane が応答待ち → 稼働中 → 待機）、
PROCESSINGS と Workspace ヘッダはその行 / 表示中の lane、PAUSED は `paused`、⌘K は候補の状態（停止中の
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

省 CPU（0 RAF）: アイコン自身は timer も `request_animation_frame` も持たない。拍の位置は CURRENT の
上縁の彗星など、他の部品が要求したフレームに相乗りした時だけ進む（待機中・`paused`・reduced motion では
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
timer / RAF、Titlebar ピル・`LaneSwitchHud` への表示。1×8 ピンストリップのアイコンは静止（拍を取らない）で描く。

### 置き場所 — 縦マスター基準線（Keyline）と Repo アイコンサイズ

`PresenceDot`（状態色・選択リング `◉`・第 1 段の幹 `TREE_L1_TRUNK_X = 5px` の起点）は左端のまま動かさず、
アイコンは Repo 名の直前に置く。`.vp.kdl` か `icon` が無い Repo には何も出さない（文字だけ）。
Selected カードのアイコン一辺は Live Editor の `sidebar.repo_icon.size`（既定 `26px`、`14..=36px`、`1px` 刻み。
`vp-sidebar` と `vp-ui` > `vp-ui-repo-icon` から調整可）を正本とし、右カラム開始位置 `keyline_x`（[`FocusTreeLayout::compute`]:
アイコンあり `20 + icon_px`、アイコンなし `34px`、最小サイドバー幅 200px でも本文幅 `120px` 以上を確保）を
**縦マスター基準線** として全体を揃える。

- **Repo ヘッダー**: 右カラム 1 段目はフル幅の Repo 表示名 + 右端 `⋯`（Phosphor `DotsHorizontal`、Creo Atlas への昇格・移動・解除メニュー）、2 段目は左に `stalled` ピルまたは子ドットカプセル、右に
  未昇格 `PROCs` では `Actions`（L-Rail の `NavSection::Actions` と同一正本の Phosphor `Tray`、Repo の Atlas を
  ID・名前・slug 大小文字非依存で自動スコープした `Actions` ペインとワンクリック往復し、未完了 Action を Chat Composer へ取り込める）/
  `+` / `⏸` の 3 ボタン、`ATLASES` 昇格中はグループ見出しの `Actions` と重複させず `+` / `⏸` の 2 ボタンスリム構成（Repo の `↻` と `🗑`、および停止行の `🗑` は廃止）。
- **Lead カード**: ツリー開閉シェブロンをタイトル右隣へ移し、`l1_gutter_w = keyline_x - 18.0`（枠線 1 + 左 pad 3 + dot 8 + gap 6 = 18）で
  セッションタイトル・status 行・地メタ行・地トークン・セッションチップの全文字頭を `keyline_x` に揃える。
  第 1 段の幹（ヘッダー stub と `+ Sub` インラインフォーム横の継続幹）は Lead が居るとき Lead の `BranchFlags` を共有し、途切れも色変わりも起こさない。
- **Sub-lane カード**: `l2_gutter_w = keyline_x - l1_gutter_w`（`18.0px`、幹 `TREE_L2_TRUNK_X = 8.0px` = Lead `◎` 中心の真下）で
  カード枠左端を `keyline_x` に揃える。サイドバーの常時表示から裸のゴミ箱アイコンを廃し、削除動線は Sub-lane の `⋯`（Phosphor `DotsHorizontal`）
  コンテクストメニュー内の `Sub-lane を削除` → `削除 / 戻す` 2 段確認に限定する。

| 面 | 位置 | 一辺 |
|---|---|---|
| Selected カードの Project ヘッダ | 左カラム `● [icon]`（幅 `keyline_x`）+ 右 2 段（Repo 名 / 操作バー） | `sidebar.repo_icon.size`（既定 26、`14..=36`） |
| `PROCESSINGS` root / starting 行 | 図の Repo 名の前（行のネオンの文字色） | `(size × 0.65).round().clamp(13.5, 20.0)`（既定 17） |
| `PROCESSINGS` sub-lane 行 | 地の Repo 名の前 | `(size × 0.5).round().clamp(11.0, 15.0)`（既定 13） |
| `PAUSED` 行 | Repo 名の前 | `(size × 0.65).round().clamp(13.5, 20.0)`（既定 17） |
| `⌘K` Switcher | root = 図の前 13.5、停止中 = `▶ [icon] Repo 名` 13.5 / sub-lane = 地の前 11 | 固定（13.5 / 11） |
| `Workspace` ヘッダ | 地クラスタ `Compass → icon → Repo 名` | 11.5 |

Titlebar 中央ピル・`LaneSwitchHud` には出さない（密度と可読性を優先、Q3）。1×8 ピンストリップは
アイコンが主役なので 20px で出す（2026-12-17、案 B-2。上の ① の節）。
`.vp.kdl` の `name` はアイコンを出す面にだけ効く（ピンのモノグラムは `name` を使うが、フォーカス帯の名前・
Titlebar・HUD は従来の `display_repo_name`）。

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
減光する Lanes の行（PROCESSINGS / CURRENT）では行の地に従い、減光の無い面（Switcher / Workspace /
titlebar / HUD / セッションチップ・タブ）では 1.0。
描画は共通の `render_lead_compass`（`lanes_panel.rs`）。root の判定は `is_sub_lane` の否定（旧 root 名も root）で、
live lane が無いピン先・切替先はアドレス末尾の lane 名で決める（`lane_target_is_root`）。

| 面 | 置き場所 | サイズ |
|---|---|---|
| PROCESSINGS の root 行 | 1 行目の図（Repo 表示名）の右の地ラベル（セッション名 / `lead`）の先頭 | 10px |
| `⌘K` Switcher の root 候補 | 図の横の地ラベルの先頭（停止中の Repo には出さない） | 10.5px |
| CURRENT の root 行 | 地メタ行（agent · model · ⑂ branch）の先頭。地メタ行が出ない設定では 2 行目の status 地行の先頭 | 10.5px |
| Workspace ヘッダ | ①（地）Repo 名と同じ地クラスタの先頭 | 11px |
| titlebar の中央ピル・切替 HUD | 地ラベル（Repo 表示名）の先頭。`TitlebarLanePillModel` / `LaneSwitchHudPayload` の `is_root_lane` で決める | 10.5px |

複数セッションの lane でも、Lead（root）session の表現を `Compass` に揃える。セッションチップは
`SessionChip.is_root`（`key == registry.root`）のチップ先頭に 9.5px の `Compass`、Workspace のセッションタブの
印も `Compass`（以前の緑の `★` は外した）。「Lead に昇格」チップと読むだけの `Lead` の印は文字列の `★` を外し、
アイコンに `Compass` を渡す（Workspace のコンソール toolbar と chat の Status Header）。

## Selected カード（旧 CURRENT）の lane 行

now / 状態語 / agent・model / branch / Wire inbox / Local URLs / Pin / Restart / Sub-lane の `⋯` メニュー削除（Lead 行には削除動線を出さず、通常時に裸のゴミ箱アイコンは 0 個）に加えて:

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
並びが変わったら、`vp-rhythm` の半拍（既定 82.7 BPM → 363ms、Live Editor の `rhythm.bpm` に連動）で席替えする（FLIP。
前のコマで測った位置から `Δy → 0`、イージング `1 - (1 - u)^2.15`、途中で反転しても見えている位置から
滑り直す）。reduced motion と、Selected が切り替わったコマでは即座に入れ替える。PROCESSINGS は常時展開で開閉しない。

## 通電ネオン ON / 消灯ネオン管（Q5 / Q7 = A、選択表現は案 B で最小面積化）

ピン・CURRENT・PROCESSINGS のどこでも、光るのは選択中の 1 lane だけ（1×8 ピンの外枠の状態色は選択ではなく lane の状態の信号。① の節）。選択の緑は面積を最小にする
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
- 選択中（1×8 ピンのセル）: 面・枠に緑は使わない。暗面は行と同じで、選択を示すのはトラック番号と下辺 2px のバーの
  ピン固有色、アイコンの不透明度 1.0。セルの外枠は選択ではなく lane の状態を表す（① の節）
- 選択の表現とは別の信号は、選択中の行の中でも自分の色を持つ: 稼働中 Subagent のドット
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
| sub-lane | sub-lane 1 本（径 4.5px） | needs_you か wire 未読 = `semantic_warning`（非選択でも 1.0）、working = `semantic_info`（選択中 1.0 / 非選択 0.85）、待機 = `text_tertiary`（選択中 0.55 / 非選択 0.38） |
| 稼働中 Subagent | Subagent 1 件（径 3.0px） | `brand_primary`（選択中 0.92 / 非選択 0.75） |

- sub-lane のドットは重要度順（needs_you → working → 待機）に並べる（`ChildDotTone` の `Ord`）
- 上限は 5 粒。超えた分は `+n` を `text_tertiary` で添える
- カプセル: `surface_bg_subtle` × 0.55 の面、`surface_border_subtle` × 0.65 の枠、高さ 12px

| 面 | 中身 |
|---|---|
| CURRENT の Repo 見出し | sub-lane カプセルだけ（以前の lane 数の数字を置き換える。stalled のときは `stalled` のまま） |
| CURRENT の `lead` 行 | sub-lane を `▸` で折りたたんでいる間だけ、隠れている sub-lane と、その配下の稼働中 Subagent の総数 |
| PROCESSINGS の行 | root 行 = その Repo の全 sub-lane + `lead` 自身の稼働中 Subagent。sub-lane 行 = その sub-lane 自身の稼働中 Subagent |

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

calculation は `lanes_atlases.rs` / `lanes_layers.rs` / `lanes_tree.rs` / `lanes_panel.rs` / `actions_panel.rs` / `session_state.rs` / `lane_switcher.rs` の単体テスト。
WKWebView ではなく GPUI の描画なので、実機での見た目（ネオン・席替え・ホバー凍結）は別途確認する。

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
