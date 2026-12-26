# doc 59 — 設定ページ: 「好み」に置き場所を与える

**Status**: **設計確定（2026-08-31、mako × Claude の一問一答）。実装未着手。**
発端 = mako「ユーザ設定ページを作りたい」。進め方も mako 指定で
「まずは調査と、項目の洗い出しとか、見せ方とかを議論して、実装イメージを詳細化していこう」
「**見せ方の前に、項目の精査からやりたい**」「私が設定ページでいじりたいものを決めないと、
見せ方の対象が決まらない」— 全項目を board に掲示して mako が選ぶ形で確定した。
**Owners**: vantage-point（`settings.kdl` / daemon 所有）+ vp-app（設定 overlay）
**Related**: [56-edge-rail.md](./56-edge-rail.md)（**級 = 住所**。app 級 = サイドバー下部・
daemon status の直上）/ [58-sidebar-roster.md](./58-sidebar-roster.md)（名簿 = 設定の隣人）/
[54-lane-worker-model.md](./54-lane-worker-model.md)（既定 agent × model の意味論）

> 各決定に mako の決め言葉を引用してある（facts-over-narrative）。

---

## 1. 原理: 設定は「何に属するか」で 3 層に割る

> mako「ここは過去の決定に引きずられないで、**新しくこうあるべきから考えて、それを仕様に据えよう**」

従来の分け方は「**誰が書くか**」だった（config.kdl = 人が書く / vp-app.toml = GUI が書く）。
これが捻れの源で、`claude-cli-path`（このマシンで claude がどこにあるか）と
「既定は claude × Opus 5」（mako の好み）が同じ config.kdl に同居していた。**前者はマシンを
移ると無意味になり、後者は人に付いていくべき**もので、寿命も持ち運び先も違う。

そこで軸を「**何に属するか**」へ変える:

| 層 | 何に属するか | 例 | 置き場所 | 書き手 | 持ち運べるか |
|---|---|---|---|---|---|
| **環境** | このマシンの事実 | `claude-cli-path` / `hub-addr` | `config.kdl` | **人だけ**（VP は触らない） | ✗ マシン固有 |
| **好み** | **user 本人** | 既定 agent × model / theme / アイドル時間 / ログ詳細度 | **`settings.kdl`（新設）** | **daemon**（+ 人の手編集も可） | ○ 将来 Creo ID 同期の余地 |
| **作業** | 今なにを開いているか | 登録 repo / lane / session | `repos.kdl` / DB | VP | ✗ マシン固有 |

### 傍証: 分類が mako の選択と一致した

全項目メニュー（A1〜E1）から mako が**選ばなかった**のは `claude-cli-path` と `hub-addr` の 2 つ。
どちらも「環境」層である。選ばれた 9 項目はすべて「好み」か「操作」だった。
**設定ページに出したいものと config.kdl に残すべきものが、この線でそのまま割れる。**

---

## 2. 実態 — 守られていた原則の中身は 3 行だった

「VP は config zone に書き戻さない」という従来の方針は、**既に事実ではなかった**。

| ファイル | 誰が書くか | 実測（2026-08-31） |
|---|---|---|
| `config.kdl` | 人（read-only 方針） | **3 行**。`hub-addr` 1 キーのみ。7月3日から不変 |
| `repos.kdl` | **VP** | 同日 00:32 更新・12 repo |
| `vp-app.toml` | GUI（menu 経由） | 22 バイト（ほぼ空） |

しかも `repos.kdl` が VP に書かれているのは事故ではなく、**council 2026-05-16 の裁定**である
（[`repos_file.rs`](../../crates/vantage-point/src/repos_file.rs) 冒頭）:

> repos は唯一の永続データであり、ephemeral な embedded DB に置いたのが設計ミス。
> → **人間可読 file を SSOT に**

VP には既に「**VP が読み書きする人間可読 KDL file**」という確立したパターンがあり、それは
DB から移ってきた勝ちパターンだった。read-only 方針が守っていたのは、実質「hub-addr 1 行に
コメントを添えて手で書ける」ことだけである。**引きずられる理由がない。**

---

## 3. `settings.kdl` — daemon が所有し、GUI は頼む

```
設定ページ（GUI）──wire──▶ daemon ──書く──▶ settings.kdl
  vp config set ──────────────▶   ▲
                          人が手で編集も可（reload で反映）
```

**daemon を唯一の書き手にする。** `RepoManagerCapability::add_repo` が `repos.kdl` に対して
やっている形をそのまま踏襲する:

- 実装パターンを流用できる（新しい書き込み規律を発明しない）
- GUI と CLI が同時に書いて壊す競合が**構造的に**起きない
- daemon 側が読む設定（アイドル時間 / ログ詳細度）が素直に届く。GUI が書いて daemon が
  読むための伝達経路を別途作らずに済む

### 優先順位

env > `settings.kdl` > 組み込み既定。`config.kdl` とはキーを**重複させない**
（同じ設定が 2 箇所にある状態を作らない = どちらが勝つかを覚えなくてよい）。

既存の `VP_DEVELOPER_MODE` / `VP_LOG` / `VANTAGE_DEBUG` は env として最優先のまま残す
（`initial_developer_mode` の 1Password 風の優先順を壊さない）。

ログ詳細度の `log-level` は daemon に適用する。daemon は
`VP_LOG` > `RUST_LOG` > `VANTAGE_DEBUG` > `log-level` > info、CLI は
`VP_LOG` > `RUST_LOG` > `VANTAGE_DEBUG` > warn とする（`VANTAGE_DEBUG=none` は
詳細度の上書きなし）。tracing 初期化は環境を書き換えず filter を組むため、daemon 用に
選んだ詳細度が lane の子プロセスへ `RUST_LOG` として漏れない。
ユーザーが明示した `RUST_LOG` はそのまま子へ継承する。

---

## 4. 住所

doc 56 の「**動詞の級がそのまま住所を決める**」に従う。設定は **app 級**なので rail ではなく
サイドバー、位置は**下部・daemon status の直上**（ACTIONS の下）。これは doc 56 §7 で
mako 裁定済みで、本 doc はその予約席に入るだけである。

> ⚠️ doc 56 §7 は「最初の設定項目 = rail の形態トグル（B ⇄ A）」と書いているが、**今回 mako は
> これを選ばなかった**。A 形（浮遊）が未実装でトグルの片側が存在しないため。rail トグルは
> 設定基盤が立った後に足す（doc 56 の位置づけ自体は不変）。

---

## 5. 項目 — 確定した 10 項目と扱い

| | 項目 | 層 | 裁定 |
|---|---|---|---|
| A1+A2 | 既定 agent と engine 別の既定 | 好み | **2026-12-26 更新**: engine ごとに既定の Model / Effort / Mode を持ち、その中から新規 Lane の既定 Agent（`claude` / `codex` / `agy` / `grok`）を選ぶ（§5.1）。2026-12-03 の「model 欄は撤去、選択は Chat へ一本化」を置き換える |
| A4 | Add Repo 初期フォルダ | 好み | そのまま |
| A6 | `+` メニューとショートカット | 好み | **2026-12-10 新設**: Rrail `+` の候補（7 engine × Chat / Console = 13 枠）の表示、⌘D（非 Mac は Ctrl+Shift+D）の起動先 1 枠、engine の並び。daemon 再起動なしで反映（§5.4） |
| B2 | theme | 好み | **terminal は触らない。sidebar は追随させる** |
| B3+B4 | アイドル時間 | 好み | **1 つの設定に統合** |
| B6 | Developer Mode | 好み | **設定ページへ移設**（View メニューから外す） |
| C2 | Creo / hub login | 操作 | **両方に置く**（設定ページと sidebar Hub 行） |
| E1 | ログ詳細度 | 好み | **daemon 再起動で反映**（即時反映は作らない） |
| — | daemon 再起動ボタン | 操作 | 確認ダイアログ必須 |

### 5.1 engine 別の既定プロファイルと、新規 Lane の既定 Agent（A1+A2）

2026-12-26 mako 裁定: 既定の **Model / Effort / Mode を engine ごとに**持ち、その中から新規 Lane の
既定 Agent を選ぶ。Mode は実行・権限 mode（Chat の Mode / Permission チップと同じ値）だけを指す。

```kdl
default-lane agent=agy
engine-profiles {
    profile engine=claude model=opus effort=high mode=plan
    profile engine=agy mode=accept-edits
}
```

- 書かなかった軸は engine の既定に従う。全軸が空になった行は消す。model は必ず engine の行に属するので、
  既定 Agent を替えても他の engine の既定は消えず、別の engine に漏れない。
- **旧形式の `default-lane agent=… model=…` はそのまま読める。** その agent の profile に model が無い時だけ
  使い、設定を書き換える時に profile の行へ移す。wire / CLI の `default_model` は、既定 Agent の profile の
  model を読み書きする別名として残る。
- 効くのは**新しい会話を始める時だけ**: 新規 Lane（`add_sub` / `flow_handoff` / 軽量 worktree の採用）、
  `+` / ⌘D の Session、repo の最初の root、Lane の Reset。動いている Session と、分岐した Session（分岐元を
  継ぐ）は変えない。名指しの model はその軸だけ優先し、残りの軸は profile で補う。

| engine | Model | Effort | Mode | Console（TUI）への反映 |
|---|---|---|---|---|
| Claude | ✓ | ✓ | ✓ | 3 軸 |
| Codex | ✓ | ✓（model と組） | ✓（Chat のみ） | Model と Effort |
| agy | ✓ | ✓（`thought_level`） | ✓ | 3 軸 |
| Grok | ✓ | ✓ | — | 2 軸 |
| Muse | ✓ | — | ✓（Chat のみ） | Model だけ（`--yolo` は従来どおり） |
| Bokka | ✓ | — | — | Chat 専用 |
| VPCode | ✓ | — | ✓ | Chat 専用。一覧には出さない |
| OpenCode | — | — | — | OpenCode 自身の設定で選ぶ |

**候補は固定の表を持たない。** engine が名乗ったもの（Claude の initialize、Codex の `model/list` と権限候補、
ACP の config options）を daemon が控え、engine の休眠後も出す。控えは daemon の再起動で消え、設定画面は
「未取得」と保存済みの値だけを出す。候補を取るために engine を起こすことはしない。

権限 mode の保存先は engine で違う。agy / Muse は `EngineSettings`、Claude / Codex / VPCode は session 台帳の
`permission_mode`。

- **指定した権限を守れない時は、緩い既定に倒さず止まる。** 解釈できない Mode（手書きの綴り違いなど）は台帳に
  残して engine の起動を断る。初期設定を保存できない Lane は作らず、台帳の無い
  root は保存できていなくても既定プロファイルで動かす。agy / Muse は、頼んだ Mode が効いたことを
  最初の発話の前に確かめ、効いていなければ送信を断る（Chat で Mode を選び直せば送れる）。Codex に無い権限名を
  渡した時は Codex が起動を断る。Mode の軸を持たない engine（Grok など）の行に書いた `mode` は読まない。
- **Codex と Muse の Mode は Chat だけに効く**（2026-12-26 lead 裁定）。CLI の引数は Chat の Mode と語彙も再開時の
  残り方も違い、似た引数へ読み替えると指定より緩くなる場合があった（例: Codex を `-s workspace-write` で始めた
  会話は、再開すると Codex の config の sandbox に戻る）。Console は engine 自身の設定で始める。設定画面にも
  「Chat のみ」と出す。Console にも渡すのは、語彙が同じ Claude と agy だけ。
- **既知の制約: ACP の engine（agy / Muse など）の承認要求は、VP が利用者に尋ねずに許可する**（`acp_host.rs` の
  `auto_allow`、以前からの挙動）。承認を求める Mode を選んでも Chat に確認は出ない。設定画面にも書く。承認の画面は
  別 task で扱う。
- Claude と VPCode は engine を起こすたびに台帳の値を使い、Chat で切り替えた mode も台帳に残す（休眠から戻った時に、
  選んだものと違う mode で動かないため）。plan の承認で Claude 自身が mode を変えた分は台帳に戻らない。
- Codex の会話は自分の権限を覚えるので、新しい thread を始める時だけ渡す。フルアクセスを既定にする時は、Chat と同じく確認を挟む。

### 5.2 アイドル時間を 1 つにする理由

[`lane/pool.rs`](../../crates/vantage-point/src/repo/lane/pool.rs) の
`IDLE_TEARDOWN_AFTER_MS` には「**now-line の quiet 閾値と同値**」と明記されている。
2 つのスライダーにすると、この意図的な同値関係が黙って壊れる（片方だけ動かせてしまう）。

統合すると **client 判定（quiet 表示）と daemon 判定（engine teardown）の両方に
同じ値を届ける**必要が出る。settings.kdl を daemon が所有する形なら、daemon は直接読み、
GUI へは roster と同じ経路で運べる。

### 5.3 daemon 再起動ボタンの警告義務

daemon を止めると **全 repo が落ちる = 全 lane の claude が落ちる**（doc 44 P1 fold-in 以降、
repo は daemon プロセス内の `Arc<RepoState>`）。GUI から気軽に押せる位置に置く以上、
確認ダイアログで「**何が落ちて、何が戻るか**」を明示する:

- 落ちる: すべての lane のプロセス
- 戻る: 会話は `cc_session` の `--resume` で次回 spawn 時に継がれる

### 5.4 `+` メニューとショートカット（A6）

`settings.kdl` の `new-pane` 節。**書かなければ現行どおり**（全枠を出し、⌘D = shell · Console、
並びは `list_agents()` の順）:

```kdl
new-pane {
    order agy claude shell            // 書かなかった engine は既定順で後ろに続く
    hide engine=codex mode=gui        // 隠す枠だけ書く（新しい engine は自動で出る）
    quick-pane engine=shell mode=tui  // `quick-pane none` = 割り当てなし。省略 = 既定
}
```

- 実効値（共通の `order` / `hidden` / `quick`）は daemon が解決し、`settings/get`・health・`agents_list` に `new_pane` として載せる
  （設定編集用の `settings/get` には加えて選択可能枠 `slots` と `quick_default` も添える）。
  vp-app は health を `ActivitySnapshot.new_pane` に投影し（§5.2 のアイドル時間と同じ経路）、
  ⌘D はそこから読む（GUI 設定ページの保存時は応答で即座に `ActivitySnapshot.new_pane` も更新し、保存と交差した古い health poll の後着は世代番号で弾く。CLI `vp config set` や手編集時は最大 5 秒の health poll で GUI の ⌘D に追随）。`+` メニューは押した瞬間の `agents_list` 応答で描くので、設定ページを
  一度も開かなくても設定どおりに動く。`agents_list` の `agents` 配列は並べ替えない（AddSub は不変）。
- 表示と起動は独立。`+` で隠した枠も ⌘D の起動先にできる（「Shell は ⌘D で開くので `+` から消す」）。
- 設定画面は engine 行 × Chat / Console の表。セルごとに表示スイッチと ⌘D チップ（再クリックで解除）、
  行頭の ↑ / ↓ で並びを入れ替える（D&D は使わない — mako 裁定「上下矢印での入れ替えでもいい。むしろそっちか。」）。
- 不正値（存在しない engine、shell × Chat）は `settings/set` がエラーで返す。手編集の不正値は無視して既定に倒す
  （他の設定ごと消えないよう、property は全て省略可能で読む）。⌘D の扱いは [doc 18](./18-shortcut-convention.md) §C.2 `d`。

---

## 6. 実装フェーズ

**分割線**: A4 / B6 / C2 / daemon 再起動の 4 つは **`vp-app.toml` と既存 UI で足りる**ため、
設定基盤が無くても出せる。器を先に立て、中身を後から増やす。

| Phase | 内容 | 依存 |
|---|---|---|
| **P1** | 設定 overlay の器（住所 = サイドバー下部）+ A4 / B6 / C2 / daemon 再起動 | なし |
| **P2** | 設定基盤: `settings.kdl` + daemon 所有 + wire + `vp config set` + **原則 doc の修正（§7）** | なし |
| **P3** | 基盤に乗る設定: E1 / アイドル時間（B3+B4 統合） | P2 |
| **P4** | 既定 agent × model の組（A1+A2） | P2 |
| **P5** | sidebar の theme 追随（B2） | P1 |

P5 が最後なのは、sidebar が creo の theme token を使わず **"Light Grid" 独自体系を生 hex で
直書き**しているため（`Shell.tsx`）。theme 切り替えを効かせるには色体系の載せ替えが要る。
terminal の ANSI 16 色は `:root[data-theme="contrast-dark"]` の中にだけ定義され外に
fallback が無いが、**terminal は触らない**ので現状のセレクタを維持する。

---

## 7. 本 doc が上書きする記述

「config zone = 人が編集」という記述は、`repos.kdl`（VP が書く）と `settings.kdl`（新設）を
含まないため不正確。以下を §1 の 3 層モデルに合わせて直す:

| 場所 | 直す方向 |
|---|---|
| `CLAUDE.md` §設定・ポート | 3 層モデルを明記。人が書く file と VP が書く file を分けて記述 |
| `crates/vp-paths/src/lib.rs` zone 表 | 同上（2026-08-30 に `vp-app.toml` だけ例外として追記したが**不完全だった** — `repos.kdl` も VP が書く側） |
| `docs/guide/setup.md` zone 表 | 同上 |
| `crates/vantage-point/src/config.rs` module doc | `config.kdl` = **環境層**に限定する旨へ |

---

## 8. 見送った項目（記録）

| 項目 | 理由 |
|---|---|
| `claude-cli-path`（A3） | 環境層 — config.kdl の手編集で足りる |
| spawn 同時数（A5） | 選ばれず |
| rail A/B トグル（B1） | A 形が未実装でトグルの片側が無い（§4） |
| 画像上限（B5） | 選ばれず |
| `hub-addr`（C1） | 環境層。daemon 再起動が要るため設定ページ向きでもない |
| repo 管理の一覧形（D1） | 既存 UI が完備 |

- 2026-11-07: 設定 overlay をミニマムに（mako「UIがとてもごちゃついてる。ミニマムにしよう」→ 案 1「減らす」で GO）。節見出し（repo / アカウント / 動作 / 開発者 / メンテナンス）と hint を全部外し、行 = ラベル + 入力の 2 列 grid の 1 枚のリストに。項目は §5 の 9 つのまま（hub と Creo ID は別行）。説明は本 doc §5 が持つ。状態（daemon 未接続 / 更新の結果 / Developer Mode の固定）だけ入力の隣に短く出す。
- 2026-12-03: 既定 agent の対象を `claude` / `codex` / `agy` / `grok` の 4 エンジンに拡張し、全ハーネスともモデル選択は Chat 部のピッカーへ一本化（mako 裁定「ここは全部のハーネスでchat部のピッカーに任せたいかも。モデルが頻繁に変更があるし、いろいろモデル数が増えると、結構制御大変かなと。基本defaultで、変更する時はchat欄で設定する感じ」）。設定画面の「新しい lane の既定」行はエンジン選択 `<select>` 1 本のみとし、変更時は `default_model: ""` を併送して engine 既定モデルへ戻す。サーバ（`settings/set`）でも `default_model` 未指定で実効 agent が変化した場合・空文字で未設定に戻した場合に旧 `model` をクリアしてクロスハーネス汚染を防ぐ（`settings.kdl` / wire プロトコル / CLI の `default_model`・`default_agent_takes_model` フィールドは互換維持）。
- 2026-12-10: 項目 A6「`+` メニューとショートカット」を新設（mako「Rrailにある"+"を押すと出てくる、chat/console一覧を設定で、有効無効+ショートカット(cmd+d)を実装したい」「あとshellをcmd+dで、すぐ追加したい」、並び替えは「上下矢印での入れ替えでもいい。むしろそっちか。」）。粒度 = 13 枠のマトリクス、⌘D = 固定キーの起動先を 1 枠選ぶ、旧 ⌘D（Sub 削除）は撤去。§5.4。
- 2026-12-26: 既定の Model / Effort / Mode を engine ごとに持つ形にした（mako「設定＞動作のAgent&Modelを改善したい」「model effort modeが、指定したい」）。2026-12-03 の「モデル選択は Chat へ一本化」と「agent を替えたら旧 `model` をクリア」を置き換える。旧 `model` は、それが効いていた engine の行へ移る。Codex / Muse の Mode は Chat のみ、ACP の承認の自動許可は既知の制約（どちらも lead 裁定）。§5.1。
