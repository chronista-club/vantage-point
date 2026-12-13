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
| ② CURRENT | 中央（`flex_1`、専用スクロール） | Center に開いている lane の Repo のツリー（`project > lead > sub-lane`）だけ |
| ③ PROCESSINGS | 下部の引き出し（既定は閉） | 全稼働 Repo / lane。選択中の Repo も定位置に残す（Q3 = B） |
| ④ PAUSED | その下の引き出し（既定は閉） | 停止中の Repo |

PROCESSINGS と PAUSED は排他のアコーディオン（片方を開くともう片方は閉じる）。閉じているときはどちらも
高さ 28px の 1 行バーで、PROCESSINGS は右に `● {n} you` / `{n} working` の集計を出す（0 のときは出さない）。

## 表示名（Q8 = B）

`display_repo_name`（`crates/vp-app/src/ui/lanes_layers.rs`）が Repo の slug を決定論的に表示名にする。
略語テーブルは持たない。

- 大文字か空白を含む名前（`vp repos rename` などでユーザーが付けた名前）と、`.` を含む名前
  （`anycreative.tech` などのドメイン）はそのまま
- それ以外は `-` / `_` で分け、各語の先頭 1 文字だけを大文字にして空白で繋ぐ
  （`vantage-point` → `Vantage Point`、`creo-ui` → `Creo Ui`、`8-control` → `8 Control`）

4×2 の root（`lead`）lane のマスは図 = Repo の表示名、地 = なし（全マスが `lead` で並ぶのを避ける）。
sub-lane のマスは図 = sub-lane 名、地 = Repo の表示名。CURRENT の見出し、PROCESSINGS / PAUSED の行、
`⌘K` Switcher も表示名を使う。Switcher の絞り込みは表示名と元の slug の両方に当てる。

## CURRENT の lane 行

now / 状態語 / agent・model / branch / Wire inbox / Local URLs / Pin / Restart / Delete に加えて:

- `SubStatusWire` の地トークン: `Tier {diff_tier}`、`~{dirty_count}`、`↑{ahead}`、`↓{behind}`、`merged`（0 と欠けは出さない）
- セッションが 2 つ以上ある lane はセッションチップ（`#1 Chat` / `#2 Console`。`tui` が Console）。
  通常クリックは solo、`⌘+クリック` は並列トグル。layout は `VpShell::click_session_tab` に任せる
- chat セッション（`tui` 以外）で稼働中の Subagent を lane の子枝として出す（`ChatState::subagent_overviews(Running)`）。
  完了すると次の描画で消える。クリックするとその lane・session へ移り、Rsidebar の Subagents を開く

## PROCESSINGS の並び

1. ピンを持つ Repo が最上段（その Repo のピンの最小番号の昇順）
2. ピンの無い Repo は needs_you（awaiting_input / wire 未読）の帯が先、帯の中は熱量の降順
3. 同点は `ordered_repos` の順
4. Repo の中の lane はピン番号の昇順 → lead → sub-lane（名前順）

熱量は `session.json` の `repo_warmth`（repo path → `heat_score` / `last_heat_ms`）に永続し、読むときに
半減期 4 時間で減衰させる。熱イベントは次の 4 つだけで、lane を選ぶ（チラ見の select_lane）だけでは上がらない。

| 熱イベント | 観測する場所 | 加熱量 |
|---|---|---|
| PAUSED からの起床 | `resume_repo_and_focus` / `resume_repo_background` | 1.0 |
| チャットのプロンプト送信 | `AppEvent::ConversationSubmit`（`app/mod.rs`） | 1.0 |
| コンソール入力 | `AppEvent::TerminalWrite`（60 秒の窓でまとめる） | 0.5 |
| needs_you の発生 | `handle_event_batch` の前後の差分 | 0.75 |

`repos_loaded` は daemon の順で `currents_order` を毎回上書きしていたので、保存済みの順を保って新しい
Repo だけを末尾へ足すようにした（`merge_repo_order`）。

ホバー中は並びを凍結する。カーソルが外れたとき、またはピン / `⏸` を操作したときに最新の並びへ反映する。
引き出しが開いていて並びが変わったら、creo-rhythm の半拍（82.7 BPM → 363ms）で席替えする（FLIP。
前のコマで測った位置から `Δy → 0`、イージング `1 - (1 - u)^2.15`、途中で反転しても見えている位置から
滑り直す）。reduced motion では即座に入れ替える。PROCESSINGS の lane 行で別の lane へ切り替えると
引き出しを閉じる（Q6 = A）。行の右の操作（Pin、`⏸`、Wire）は引き出しを開いたまま使える。

## 通電ネオン ON / 消灯ネオン管（Q5 / Q7 = A）

4×2・CURRENT・PROCESSINGS のどこでも、光るのは選択中の 1 lane だけ。

- 選択中: `brand_primary_subtle` の面、`brand_primary` の枠、左端に 2.5px の `brand_primary` のフィラメント
- 非選択: 枠を消さず、未点灯のガラス管の輪郭（`surface_border_subtle` × 0.45）と暗面（`surface_bg_subtle` × 0.28）を残す。
  タイトルは `text_secondary` × 0.78、地メタは 0.52、PresenceDot とバッジは 0.48。ホバーで予熱（`surface_border` / `surface_bg_emphasis`）
- パイロット球: 非選択でも needs_you か wire 未読がある lane は、PresenceDot と `you` / `W{n}` だけ明度 1.0
- CURRENT のツリーカードの左端に常時引いていた `brand_primary` のバーは外した（Repo 全体が点灯して見えないように）

## 検証

calculation は `lanes_layers.rs` / `lanes_panel.rs` / `session_state.rs` / `lane_switcher.rs` の単体テスト。
WKWebView ではなく GPUI の描画なので、実機での見た目（ネオン・席替え・ホバー凍結）は別途確認する。
