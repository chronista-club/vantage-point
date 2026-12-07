# CLAUDE.md

@AGENTS.md

lane・branch-step・task の段・レビュー・wire・影響確認の規約は `AGENTS.md` が正本。
本ファイルは開発コマンド、実装の入口、依存境界を補う。文書全体の索引は [docs/README.md](docs/README.md)。

## repo 概要

Vantage Point（`vp`）は Rust 製の AI ネイティブ開発環境。
repo / worktree lane を起点に、複数の AI engine、PTY console、GUI chat、board を統合する。
macOS を主軸に Windows にも対応し、Linux の実行は未検証。ライセンスは MIT OR Apache-2.0。
dogfooding で使用感を確かめ、納得できる完成度で進める。

## 構成と責務

```text
vp-app（wry + tao / SolidJS + xterm.js + creo-ui）   vp（CLI / MCP）
                      │                              │
                      └──── Unison 制御・購読 ────────┘
                                     │
                           daemon（HTTP + QUIC :32000）
                             ├ repo runtime（Arc<RepoState>、同一プロセス）
                             │   ├ lane / session → PTY または chat engine 子プロセス
                             │   └ board / DB / conversation
                             ├ wire store / delivery
                             └ devices → lnx-server → Gear
```

- repo は daemon 内の runtime。repo ごとの listener や自己登録接続を持たない。
  実装入口は `crates/vantage-point/src/repo/server.rs` と `crates/vantage-point/src/repo/repo_registry.rs`。
  daemon の停止は全 repo とその engine に影響する。停止・再起動・swap の権限は `AGENTS.md` に従う。
- CLI / app は daemon に操作を依頼する。HTTP は health や更新確認などの補助口。
  通信の境界は [design 44](docs/design/44-world-one-process.md) / [45](docs/design/45-transport-consolidation.md)。
- wire は daemon の中央 store に蓄積する。未読 cursor と処理済み ack は別。
  配送・thread・category の意味は [messaging](docs/guide/messaging.md)、
  native delivery は [design 93](docs/design/93-wire-native-delivery.md)。
- MIDI の使用権・物理ポート所有は lnx-server が正本。VP は lease 専用仮想ポートを使う。
  `vp-midi-script` が Luau 入力処理と LED 投影を担う。詳細は [design 92](docs/design/92-midi-luau-surface.md)。

### workspace

| パス | 責務 |
|---|---|
| `crates/vantage-point/` | daemon、repo runtime、conversation、board、CLI のコマンド実装、MCP |
| `crates/vp-app/` | native GUI、WebView、app の操作フロー |
| `crates/vp-cli/` | `vp` binary、CLI 引数定義 |
| `crates/vp-local-urls/` | lane の local URL の保存・疎通確認 |
| `crates/vp-midi-script/` | MIDI Luau runtime、LED reconciler |
| `crates/vp-paths/` | config / data / state と spawn 環境の共有定義 |
| `vendor/agent-chat/` | 共有チャット基盤の submodule（workspace 外） |

新規 worktree で submodule が空なら `git submodule update --init --recursive` が必要。
app 内の配置は [design 60](docs/design/60-vp-app-layout.md)、repo runtime は
[design 61](docs/design/61-repo-runtime-layout.md)、共有 chat は
[design 86](docs/design/86-shared-agent-chat.md) を参照。

### engine と mode

対応表の正本は `crates/vantage-point/src/conversation/engine.rs`。
engine は session の identity、mode は表示面（`tui` / `gui`）。

| agent | TUI | GUI chat の経路 |
|---|---|---|
| `claude` | Claude CLI | stream-json（ClaudeHost） |
| `codex` | Codex CLI | app-server（CodexAgentHost） |
| `grok` | Grok CLI | ACP（AcpAgentHost） |
| `opencode` | OpenCode CLI | ACP（AcpAgentHost） |
| `agy` | Antigravity CLI | ACP（AcpAgentHost） |
| `muse` | Muse CLI | ACP（AcpAgentHost） |
| `vpcode` | 素の shell に倒れる | 内部 engine、VCP（VpcodeHost） |
| `shell` | login shell | chat 非対応 |

- PTY 起動は `crates/vantage-point/src/repo/agent_spawner.rs`、GUI host は
  `crates/vantage-point/src/conversation/`。ACP host は共有 crate の `AcpClientHost` を包む。
- CLI の存在、認証、モデル、実機の tool 権限は対応表だけでは保証しない。
  [engine スモーク](docs/guide/stand-smoke-matrix.md) に実際の観測を記録する。
- model / effort / permission の語彙は engine ごとに違う。共通の固定候補表を増やさず、
  engine の設定型・catalog・ACP config options を読む。

### 依存境界

- runtime は tmux に依存せず、PTY を直接 host する。DB は embedded SurrealDB。
  選んだ engine の CLI とユーザーの login shell は実行環境に必要。MIDI 連携には lnx-server が必要。
- mise はこの repo の開発用 task runner。spawn 時の PATH 補強で mise shims を許容することと、
  製品が mise を必須とすることを混同しない。
- WebView の npm 依存は `crates/vp-app/webview/package.json` と lockfile、共有 chat は submodule の
  revision で管理する。bundle は生成物で commit しない。
- 共有 ACP SDK の依存で serde_json の `preserve_order` が有効になる構成がある。
  JSON object の文字列化を hash や保存値の比較に使う際は、キー順を明示的に正規化する。

## 開発・検証

標準の開発 loop（repo root で実行）:

```bash
mise run app:bundle   # WebView bundle を生成（新規 worktree では Rust check より先）
mise run check        # mbx check
mise run test         # build priority の回帰チェック + mbx test
mise run claims       # diff 内の散文を抽出。主張の真偽は実物と照合する
```

WebView の検証:

```bash
cd crates/vp-app/webview
bun run test
bun run typecheck
```

Rust の整形と CI 相当の lint / test:

```bash
cargo fmt --all -- --check
taskpolicy -c utility cargo clippy --workspace --all-targets -- -D warnings
taskpolicy -c utility cargo test --workspace
```

上の `taskpolicy` は macOS 用。他の Unix で未導入なら `nice -n 10`、Windows では直接実行する。
重い build の枠調整は `AGENTS.md` に従う。mbx の初回は cache 学習が必要で、常に高速とは限らない。
CI は [ci.yml](.github/workflows/ci.yml) が正本。Windows job は compile check、macOS job は
lint / test に加えて WebView と共有 chat のテスト・生成物の差分を検査する。
詳細は [testing](docs/guide/testing.md)。

### GUI を確認する

- bundle / DOM テストの成功と、WKWebView 上の表示・操作の成功は分けて報告する。
- JS の編集 loop は [webview guide](docs/guide/webview.md) の disk bundle reload を使える。
  Settings の Developer Mode を ON にすると View → Reload WebView（Cmd+R）を利用できる。
- 許可された dogfood で普段使いの app を差し替える入口は `mise run app:swap`。
  これは `/Applications/VantagePoint.app` を置き換える。daemon 側の変更反映には再起動も必要。
  sub lane が独断で実行しないこと。detached の手順・結果確認は
  [design 83](docs/design/83-swap-detached.md) を参照。
- swap の受付は完了の証拠ではない。ログ・wire 結果・起動した app を確認する。
  swap 後に公式 cask へ戻す際は `brew reinstall --cask vantage-point` を使う。
  同じ version の dev build には `brew upgrade` が効かない場合がある。

### dev build と state 分離

macOS の `mise run daemon:build` / `mise run app:build` は既定で
`~/.local/opt/vp-dev/bin/` へ開発 binary を置く。brew と併用する環境で
`cargo install` により `~/.cargo/bin/` へ VP を重複配置しない。
`vp app start` は PATH や実行 binary の隣から GUI を探すため、混在すると意図しない版が起動する。

| 設定 | 通常 | `VP_PROFILE=dev` |
|---|---|---|
| config / data / state の末尾 | `vp` | `vp-dev` |
| daemon の既定 port | 32000 | 32100 |

dev namespace は binary の配置だけでは選ばれない。明示して起動する:

```bash
VP_PROFILE=dev "$HOME/.local/opt/vp-dev/bin/vp" daemon status
```

build と配布の手順は [setup](docs/guide/setup.md) / [release](docs/guide/release.md)。
artifact の掃除は `VP_GC_DRY=1 mise run dev:gc` で対象を見てから `mise run dev:gc`。
現行の依存 artifact まで消す一括削除で full rebuild を招かないようにする。

## よく使う CLI

引数の正本は `crates/vp-cli/src/main.rs` と `crates/vantage-point/src/commands/`。
以下の `|` は選択肢の略記（そのまま shell に貼らない）。個々の引数は `--help` で確認する。

| 入口 | 用途 |
|---|---|
| `vp ps` | repo の稼働一覧 |
| `vp config` / `vp config get` / `vp config set` | 設定参照・好みの更新 |
| `vp repos add\|remove\|rename\|enable\|disable\|reorder\|list` | 登録 repo 管理 |
| `vp repos start\|stop` | 単一 repo の起動・停止 |
| `vp sync` | repo 登録の同期 |
| `vp daemon start\|stop\|status\|restart` | daemon 管理（全 repo に影響） |
| `vp daemon install\|uninstall` | daemon の常駐設定 |
| `vp app start\|stop` | GUI 起動・停止 |
| `vp shot` | app window の PNG capture |
| `vp lane new\|list\|history` | lane 作成・一覧・見送り履歴 |
| `vp lane capture` / `vp lane nudge` | console 読み取り / text + Enter の送信 |
| `vp lane slots\|slot-new\|slot-close` | session の console slot 管理 |
| `vp flow handoff\|progress\|classify` | task 委譲・進捗・実物 diff の段分類 |
| `vp wire send\|recv\|inbox\|thread\|ack\|watch\|hook-check` | thread 通信・未読・処理済み記録 |
| `vp now` | session の現在作業を now-line へ表示 |
| `vp mcp` | stdio MCP server |
| `vp pane show\|clear\|delete` | board の表示・削除 |
| `vp db init\|path\|status` | DB 管理 |
| `vp auth login\|logout\|status` | Creo ID 認証 |
| `vp update --check` / `vp update` | 更新確認 / 更新適用 |
| `vp midi devices\|use\|scripts\|nanokontrol` | lnx Gear と Luau 設定（midi feature） |

`vp lane capture` / `nudge` の `--session` 省略は root session。
chat API の session 省略は focused を使うものがあるので同一視しない。
`vp now "文書の参照先を照合中"` のように、作業の切れ目で現在の状態を短く知らせる。

MIDI は `vp midi devices` の snapshot と revision を確認してから機材単位で操作する。
`vp midi use <gear> on|off --revision N [--takeover]` の takeover は所有者変更の明示操作。
Luau は `vp midi scripts list|eject|check`、nanoKONTROL2 は `vp midi nanokontrol status|led-mode`。
使い方は [MIDI scripts](docs/guide/midi-luau-scripts.md)。

## 設定・ログ

パスの正本は `crates/vp-paths/`。XDG の各環境変数で上書き可能。

| zone | 環境変数 | 既定 |
|---|---|---|
| config | `XDG_CONFIG_HOME` | `~/.config/vp/` |
| data | `XDG_DATA_HOME` | `~/.local/share/vp/` |
| state | `XDG_STATE_HOME` | `~/.local/state/vp/` |

設定の所有（[design 59](docs/design/59-settings-page.md)）:

- 環境の事実: `config.kdl`（人が編集、VP は書き戻さない）。
- ユーザーの好み: `settings.kdl`（daemon が書き手、CLI / GUI は操作を依頼）。
- 開いている repo: `repos.kdl`（VP が書く）。GUI 固有設定は `vp-app.toml`。
- federation は `config.kdl` の `hub-addr`、開発時の override は `CHRONISTA_HUB_ADDR`。
  未設定なら machine-local。状態は `vp daemon status` または health 応答で確認する。

tracing の優先順位は `VP_LOG` → `RUST_LOG` → `VANTAGE_DEBUG`。
`VANTAGE_DEBUG=simple` は info、`detail` は debug。
未指定時の CLI は warn、daemon は settings の `log-level` または info。
`log-level` の変更は daemon の次回起動時に反映する。
ログの定義は `crates/vantage-point/src/cli.rs`、daemon ログは通常
`~/.local/state/vp/log/daemon.kdl.log`（dev profile は vp-dev）。

調査はログ・`vp lane capture`・MCP の `capture_window` を使い、実際のエラーと対象を記録する。
GUI screenshot と console の text capture は別の観測手段。

## コーディング・タスク管理

- コメントは日本語。data / calculations / actions を分離する。
- `cfg(unix)` は macOS も含む。隣接 item の cfg を移したり落としたりすると、Mac では通っても
  Windows compile が壊れる。プラットフォーム固有コードは対応 OS の check で検証する。
- タスクと共有知識は Creo Memories。起票は `create_todo`、完了は `complete_todo` または
  `complete_with_context`。Atlas は `read({ resource: "atlas" })` で実在する ID を確認して使う。
  memory ID を PR 本文に載せ、判断・検証・未確認事項を引き継ぐ。
- branch / lane / 段ごとのレビューと merge 権限、wire の thread / ack / needs_user、
  sem と影響確認の運用は `AGENTS.md` を参照する。
