# VP-SPEC-003: セルフアップデート

> **Status**: Active — 現行の確認・適用経路を記述
> **Created**: 2025-12-16
> **Updated**: 2026-12-08

## 目的と境界

更新の確認と適用を分ける。バックグラウンドの確認はアプリを更新・再起動しない。
GUI ではユーザーが更新を選び、確認ダイアログに同意してから適用する。
CLI の `vp update` はそれ自体が適用指示で、確認だけなら `vp update --check` を使う。

## 更新確認

| 入口 | 動作 | 実装 |
|---|---|---|
| daemon の定期確認 | 起動後の最初の tick と以降 24 時間間隔で確認。失敗は記録して次回に再試行 | [repo/server.rs](../../crates/vantage-point/src/repo/server.rs) |
| `GET /api/update/check` | 通常は daemon の version と比較。短時間の cache を利用 | [repo/http/update.rs](../../crates/vantage-point/src/repo/http/update.rs) |
| Settings / メニューの手動確認 | `force=true` と app の `current_version` を送り、cache を破棄して比較 | [flows/update_check.rs](../../crates/vp-app/src/flows/update_check.rs) |
| `vp update --check` | 最新 release と CLI の version を比較し、適用せず終了 | [commands/update.rs](../../crates/vantage-point/src/commands/update.rs) |

`UpdateCapability::check_update` は GitHub Releases の最新 release を取得し、通常は 300 秒の cache を使う。
`check_update_now` は cache の時刻をクリアし、指定された version と比較し直す。
強制確認で `current_version` が空なら HTTP 400、capability 不在は 503、取得失敗は 500。
GUI は `fresh_check` と比較元 version を検査し、未対応の daemon や通信失敗を「最新」と表示しない。

## 更新適用

### CLI

[UpdateCapability](../../crates/vantage-point/src/capability/update_capability.rs) の `apply_update` が
platform に合う asset を選び、ダウンロード・既存 binary のバックアップ・置換を行う。
置換に失敗した場合はバックアップの復元を試みる。成功時も再起動が必要なことを CLI に返す。
Windows では同じ release の sibling GUI 更新も試みる。

### GUI

[flows/update.rs](../../crates/vp-app/src/flows/update.rs) が確認ダイアログと適用後のフローを担う。

1. 同時実行を抑止し、version を示してユーザーに確認する。キャンセルなら適用しない。
2. Homebrew cask 経路では `brew upgrade --cask vantage-point`、Direct 経路では `vp update` を呼ぶ。
3. 更新コマンドの失敗時は通知し、再起動へ進まない。
4. Unix では helper が旧 GUI の終了を待つ。Direct は daemon を再起動し、app bundle が分かれば開き直す。
   Brew の daemon 再起動は cask postflight に任せる。
5. Windows の Direct は daemon 再起動を呼び、PowerShell helper で旧 GUI の終了後に保存した exe を開く。

現行の Direct 適用は CLI binary の更新経路であり、macOS の app bundle 全体の更新を保証するものではない。
配布チャネルごとの artifact と起動結果は別途実機で確認する。

## 公開 HTTP 面

更新用 HTTP route は確認用の `GET /api/update/check` に限定する。
適用・復元・再起動用 HTTP route や mac 専用の旧 route は提供しない。
HTTP 経由で適用を追加する前提や、別の app updater framework を前提にしない。

## 検証の境界

- route、version 比較、helper の組み立てはコードとテストで検証する。
- 公開 release の取得、実際の置換、署名、daemon / GUI の再起動と session 復帰は実機検証が必要。
- 本文は現在の実装の説明であり、特定 release の更新 E2E 通過記録ではない。

手動確認 UI の設計は [design 77](../design/77-manual-update-check.md)、配布は
[release guide](../guide/release.md) を参照。
