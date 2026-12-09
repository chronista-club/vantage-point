# 94. World Agent — daemon 固有の対話拠点

> **Status**: Active（Status log 参照）
> **Related**: `mem_1ChqEmwUBZ3HRR1VvdvffT`、[doc 87](87-shell-3x3.md)、[doc 93](93-wire-native-delivery.md)
> **対象**: `crates/vantage-point/src/{world.rs,resolve.rs,repo/server.rs,repo/lane/lifecycle.rs,capability/wiremsg_store.rs}`、`crates/vp-app/src/{pane.rs,app/on_lanes.rs}`、`crates/vp-app/webview/src/sidebar/{Shell.tsx,route.ts,route-store.ts}`

## 立ち位置と役割

World はこのマシンの daemon に属する対話拠点。通常 repo の開発を担当する lead とは別に、次の 3 役を担う。

- **Caretaker**: VP の設定、エンジンの plugin、更新、機材リースを管理する。
- **Coordinator**: マシン内の repo の状況を把握し、それぞれの lead へ wire で委譲する。
- **Ambassador**: Hub Federation 経由で別マシンの World と連絡し、追随や設定同期を依頼する。

個別 git repo のソース編集と PR 作成は Non-goal。対象 repo の `agent@<repo>` へ委譲する。文脈シードは権限の昇格ではなく、更新・再起動・機材の所有変更は依頼された範囲と各操作の規則に従う。

## アーキテクチャ

daemon 起動時に `vp_paths::vp_config_dir()` を正規化し、既存 `RepoRuntimes` に一本の runtime を起動する。通常は `~/.config/vp/`、dev profile では `~/.config/vp-dev/`。XDG の設定も同じパス関数に従う。

`repos.kdl` と repos DB には登録しない。runtime の名前は basename ではなく常に `world`、代表 lane は `world/lane/lead`。既存の engine、session、PTY、GUI chat、Board のライフサイクルを使う。git worktree の sub-lane 作成は daemon API と CLI の共通作成境界で拒否し、同じ cwd 内の session 追加は既存 API を使う。

起動前に `AGENTS.md` と `CLAUDE.md`（`@AGENTS.md`）を未存在の場合だけ生成する。既存ファイルはユーザー所有として上書きしない。

正本アドレスは `agent@world`。代表 lane を指す `agent@daemon` とその旧 root 名は同一の inbox、cursor、thread、ack identity に正規化する。`daemon/worker` のような通常 sub 名はこの別名に含めない。FQDN がある場合は host を保持して repo 部分のみ正規化する。

## Lrail と選択

Lrail は上段 Agents 群（Lanes / World）、下段ユーザツール（Actions / Devices / Settings）の 5 本。World は既存 `LaneRow` と相部屋 session 行を再利用し、Connected Worlds を併記する。要求と入力待ちの flag は Lanes と World で独立する。

daemon health の `world_path` を activity に渡し、通常 repo 一覧へ追加せず lanes / canvas を購読する。World snapshot は初回の通常 repo 自動選択に参加しない。

`/world` は `world/lane/lead` の表示。Lanes に戻る際は最後の通常 repo lane を復元する。戻り先は WebView の sessionStorage に保存し、同じ window の reload をまたいで保持する。World の明示選択は応答まで保留し、通常 repo の初回 snapshot に奪わせない。Devices と Settings は訪問先として戻り先を保持し、Actions の peek は外部の lane 選択で奪わない。

## やってはいけない

- World を repos 登録に混ぜる、cwd の basename を wire identity に使う。
- World 用に別のチャットエンジンや Board を作る。
- 存在確認と書き込みの間の競合でユーザーの文脈を上書きする。
- World snapshot の到着順で起動時の選択を横取りする。
- unit / DOM テストを WKWebView、engine 実機、別マシン配送の確認とみなす。

## Status log

- 2026-12-09: Phase 2 の World runtime、文脈シード、wire 別名、World rail と選択復帰を実装（PR #1334、mako 承認済により Status を Active へ昇格）。
- 2026-12-09: v0.99.0 として出荷。
