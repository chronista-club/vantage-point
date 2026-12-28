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

正本アドレスは `agent@world`。代表 lane を指す `agent@daemon` / `agent@machine` とその旧 root 名は同一の inbox、cursor、thread、ack identity に正規化する。`daemon/worker` / `machine/worker` のような通常 sub 名はこの別名に含めない。FQDN がある場合は host を保持して repo 部分のみ正規化する。
Hub Room の target `agent@machine` は在籍マシン全体宛てであり、wire のローカル別名とは別の契約。CLI target `machine` は同名の登録 repo を優先し、未登録なら World の config ディレクトリを使う（`world` の予約名と `daemon` の既存 target 解決は維持）。

## Federation wire の identity と thread

`daemon/federation_wire.rs` が node 修飾と routing を担当する。通常 send と明示 node send を
同じ入口に集約し、remote 宛先を host ごとに配送する。送信側の store に控えを残し、同じ UUIDv7 を
direct / relay の envelope に載せる。受信側は sender host を保持し、自 node 宛先をローカル化する。

`WiremsgStore::prepare_send` は送信側で返信参加者を確定し、未知の親を root として救済する。
`save_prepared` は ID ごとの同内容再着信を冪等化し、異内容衝突は拒否する。
救済の証跡 `rescued_from` はローカル DB の optional field に保持し、ユーザー本文の同名キーから推測しない。
`delivery_to` はローカル inbox / 再通知の対象だけを保持し、`to_addrs` の全参加者・送信控えと分離する。
旧 row はフィールド不在なら従来の全宛先配送を維持する。`federation_hosts` は短い明示 handle の住所文脈を保存・転送し、
repo 名 `main` などを lane の予約名と誤認しないよう host と local 部分を分けて正規化する。
受信側で参加者を再展開すると別 node の参加者への転送が循環するため、受信 envelope の宛先をそのまま使う。
保存後の通信失敗は node 別の結果と保存 ID を返す。送信後の direct 失敗を relay に再送することはしない。
送受信 payload の node label は routing 情報であり、認証済み本人性の証明ではない。

操作と部分失敗の解釈は [messaging §3](../guide/messaging.md#3-federationcross-daemon--cross-pc) を参照。
Action Memory: `mem_1ChqooXgc1iFTuXYMvxdWR`。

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

- 2026-12-09: Federation wire の node identity、共有 ID、未知親救済と自動 routing を追加。実機間検証は別ゲート。
