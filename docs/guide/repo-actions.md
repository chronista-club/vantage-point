# Repo を ATLASES に束ねて Actions を開く・Chat に取り込む

repo と Creo Atlas を紐付ける方法は 2 つあります（大小文字は区別せず、**Atlas ID**・**表示名**・**path slug** のいずれも指定できます）。
1 つの repo を **複数の Atlas** に所属させることもできます。**先頭が Primary**（主所属）で、`Actions` ボタンの自動スコープなど
Atlas を 1 つに決める必要がある場面では Primary が使われます。

1. **VP ローカル設定（コミット不要・優先）**:
   - GUI: `Lanes` の各 Repo 行（Selected カード右上、`PROCs` root 行右端、`PAUSED` 行右端、`ATLASES` 内の各行）の **`⋯`** メニューに
     Creo の Atlas がチェックボックス付きで並びます。クリックで所属を **追加 / 解除** でき、Primary には `主` バッジ、
     それ以外の所属の右端には **主にする** が出ます。**すべて解除（PROCs へ戻す）** で `ATLASES` から外し、
     **.vp.kdl に従う** でローカル設定を消せます。
   - CLI:
     - `vp repos atlas <path>` — 今の設定を表示
     - `vp repos atlas <path> creo-memories plugins` — 所属をまとめて設定（先頭が Primary）
     - `vp repos atlas <path> --add plugins` / `--remove plugins` / `--primary plugins` — 今の所属を起点に 1 つずつ編集
     - `vp repos atlas <path> --off`（`.vp.kdl` に設定があっても解除）、`vp repos atlas <path> --inherit`（`.vp.kdl` の設定に戻す）
   - ローカル設定は `repos.kdl` に `atlas="creo-memories,plugins"` の 1 行で保存され、`.vp.kdl` の所属を **完全に上書き** します
     （足し合わせません）。
2. **Git 共有設定（`.vp.kdl`）**:
   repo 直下の `.vp.kdl` に書くと、clone した全員で同じ Atlas グループが使われます（認証情報は書きません）。

```kdl
creo {
    atlas "vantage-point"
}
```

複数に所属させるときは 1 行に並べるか、`atlas` を複数行書きます（どちらも先頭が Primary。Atlas 指定にカンマは使えません）。

```kdl
creo {
    atlas "creo-memories" "plugins"
}
```

### 複数の Atlas に所属している Repo の見え方

- 所属する **すべての Atlas グループ枠** に同じ Repo が並びます。
- 選択中の Repo の詳細（Selected カード）が開くのは 1 枠だけです。枠の中でその Repo をクリックしたならその枠で開き、
  他の枠では 1 行のまま並びます。枠の中でクリックしていない Repo を `⌘K` やピン、`PROCs` など枠の外から選んだときは
  Primary の枠で開きます（枠の中でクリックした Repo を外から選び直したときは、クリックした枠のまま。別の Repo を
  選ぶとこの記憶は消えます）。
- lane の wire inbox やローカル URL の一覧も、開いた枠にだけ出ます。
- Primary ではない枠に並ぶ Repo には、名前の右に Primary の Atlas 名が薄いタグで添えられます。

### グループの並び順を変える

`ATLASES` のグループ見出しにマウスを乗せると **`↑` / `↓`** が現れます。押すたびに隣のグループと入れ替わり、並びは
`vp-app.kdl` の `atlas-order` に即座に保存されます（先頭の `↑`・末尾の `↓` は押せません）。並びを書いていないグループは、
所属 Repo の登録順で後ろに並びます。

## ATLASES グループ見出しのインライン Actions ドロワー

Atlas が紐付いた兄弟 Repo は、稼働中（`●`）・停止中（`○`）の別なく `#1..#8` ピンストリップ直下の **`ATLASES`** セクション内の同じグループ枠に定位置で並びます。

1. 設定の「サービス連携」で Creo Memories に連携します。
2. `ATLASES` のグループ見出し右端にある **Actions**（未完了件数があるときは `Actions · N`）を押すと、左サイドバーを切り替えずに見出し直下へインラインドロワーが開きます。
3. `Lanes` 画面で兄弟 Repo を見ながら、以下をそのまま操作できます:
   - **Quick Capture**: 入力欄にメモ / Todo を書いて Enter または **追加** で保存（`IDEAs` に入ります）。
   - **完了トグル**: 未完了 Action 左のチェックボックスで完了にします。
   - **取り込む**: 未完了 Action 右の **取り込む** で現在アクティブな lane の Chat Composer に下書き追記します。
   - **Actions ペインで開く**: ドロワー右下のボタンからその Atlas に絞られた全画面 `Actions` ペインへ移動します。

## 未昇格 Repo（PROCs）から Actions ペインを開く

ローカルで `ATLASES` から外した Repo や未昇格 Repo では、`PROCs` の Selected カード右上の **Actions** を押すと左サイドバーが `Actions` ペインへ切り替わり、フィルターと保存先 Atlas が自動スコープされます。

Atlas が未設定・不正・未解決の場合はフィルター欄の下に理由が表示され、別の Atlas へ暗黙に切り替わることはありません。保存先 Atlas が読み取り専用のときは一覧フィルターのみその Atlas に合わせます。

## Action を Chat Composer に取り込む

- 未完了（Open）の Action 行にある **取り込む**（`ATLASES` インラインドロワー・`Actions` ペイン共通）を押すと、現在アクティブな lane の Chat Composer に `Todo (<id>): <本文>` が追記され、`Lanes` を表示したまま Composer にフォーカスします。
- Composer に書きかけの下書きがある場合は消さずに末尾へ空行（`\n\n`）で繋ぎます。自動送信はしないため、一言添えてから送信できます。
- アクティブな lane で Console（TUI）タブだけが表示されていた場合でも、同じ lane に Chat（GUI）セッションがあれば自動でそちらを表示・フォーカスして取り込みます。
- `Actions` ペインから何も取り込まずに戻るときは、上部の **Lanes** ボタンでワンクリックで元のフォーカス位置へ戻れます。
