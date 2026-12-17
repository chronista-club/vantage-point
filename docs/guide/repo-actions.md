# Repo から Actions を開いて追加・Chat に取り込む

repo 直下の `.vp.kdl` に連携先の **Atlas ID** または **Atlas 名 / slug**（大小文字は区別しません）を指定します。

```kdl
creo {
    atlas "vantage-point"
}
```

`.vp.kdl` は Git で共有する設定です。認証情報は書きません。

## Repo の Actions を開いて追加する

1. 設定の「サービス連携」で Creo Memories に連携します。
2. `Lanes`（PROCESSINGS）で対象 repo を選び、Selected カード右上の **Actions**（未完了件数があるときは `Actions · N`）を押します。
3. 左サイドバーが `Actions` ペインへ切り替わり、フィルターと Quick Capture の保存先 Atlas がその repo の Atlas に自動で絞られます。
4. Quick Capture に本文を入力し、「保存」または ⌘Enter で追加します（`IDEAs` に入ります）。

`.vp.kdl` の `creo { atlas "…" }` が未設定・不正・未解決の場合はフィルター欄の下に理由が表示され、別の Atlas へ暗黙に切り替わることはありません。保存先 Atlas が読み取り専用のときは一覧フィルターのみその Atlas に合わせます。

## Action を Chat Composer に取り込んで Lanes に戻る

- 未完了（Open）の Action 行にある **取り込む** を押すと、現在アクティブな lane の Chat Composer に `Todo (<id>): <本文>` が追記され、左サイドバーがそのまま `Lanes` ペインへ戻ります。
- Composer に書きかけの下書きがある場合は消さずに末尾へ空行（`\n\n`）で繋ぎます。自動送信はしないため、一言添えてから送信できます。
- アクティブな lane で Console（TUI）タブだけが表示されていた場合でも、同じ lane に Chat（GUI）セッションがあれば自動でそちらを表示・フォーカスして取り込みます。
- 何も取り込まずに戻るときは、`Actions` ペイン上部の **Lanes** ボタンでワンクリックで元のフォーカス位置へ戻れます。
