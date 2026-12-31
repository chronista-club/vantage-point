# AGENTS.md — vantage-point agent 規約

> 対象: この repo で作業するすべての coding agent（Claude Code / Codex / Antigravity / Grok / OpenCode / Cursor 等）。
> 本ファイルは開発規約・アーキテクチャ・検証コマンドの単一正本。`CLAUDE.md` は `@AGENTS.md` で本ファイルを参照する。

文書全体の索引は [docs/README.md](docs/README.md)。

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
                           daemon（HTTP + QUIC :32000、loopback 専用）
                             ├ Remote Machine（QUIC :32001、認証必須 — design 103）
                             ├ repo runtime（Arc<RepoState>、同一プロセス）
                             │   ├ lane / session → PTY または chat engine 子プロセス
                             │   └ board / DB / conversation
                             ├ wire store / delivery
                             └ devices → lnx-server → Gear
```

- repo は daemon 内の runtime。repo ごとの listener や自己登録接続を持たない。
  実装入口は `crates/vantage-point/src/repo/server.rs` と `crates/vantage-point/src/repo/repo_registry.rs`。
  daemon の停止は全 repo とその engine に影響する。停止・再起動・swap の権限は下記の branch / lane 規約に従う。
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

## branch / lane 規約

dev trunk は **nightly**（GitHub default の `main` は公開 release 専用・直 push 禁止）。
並列に作業する agent は lane（= git worktree）単位で隔離する。**並列 lane で作業する agent は lead checkout（この repo 本体）の branch を切り替えない**こと — branch の checkout は自分の worktree 内でのみ行う（lead checkout の branch 操作は lead session だけが行う）。

### ブランチ命名（branch-step、2026-10-01 適用）— prefix が段、slug は不変

ブランチ名は **「今どの段にいるか」だけ**を語る（chronista-style plugin の `branch-step` スキル。設計は plugin-chronista-style の `docs/design/02-branch-step-naming.md`）。

| 段 | 名前 | 意味 |
|---|---|---|
| 探っている | `spike/<slug>` | **ローカル専用**（pre-push hook が push を拒否）。捨ててよい |
| 作っている | `wip/<slug>` | lane の既定。origin/nightly 起点 |
| 見せている | `review/<slug>` | PR が開いている（base nightly） |
| 生かしておく実験 | `exp/<slug>` | 掃除・停滞検知の対象外 |
| main 起点の緊急修正 | `hotfix/<slug>` | main へ PR、tag、nightly へ back-merge |

- **slug** = 起票 memory の Branch slug と同じ `[a-z0-9-]+`。**lane 名 = slug**、worktree は `.vp/lanes/<slug>`。type（feat / fix）は commit message の仕事でブランチ名には載せない
- 段を進める操作は `git next`（spike/exp → wip、wip → review。review に入る時だけ push + PR）/ `git keep`（spike → exp、初 push）/ `git drop`（spike を削除）/ `git board`（一覧）
- merge は `gh pr merge --squash --delete-branch` → worktree を畳む（`git worktree remove`）→ `git worktree prune`。`review/` 以降は rename しない（直しは PR の中で）

#### 呼び方と導入 — 正本は plugin の skill

`git next` などの呼び方と、新しい clone での導入（`branch-step install`）は、chronista-style plugin の
`branch-step` skill（「呼び方」「導入」の節）に従う。**ここには写さない** — 写しは plugin が変わっても
古いまま残る（実例: 0.36.0 で入口が git alias から plugin の `bin/` に移り、ここにあった
「plugin を更新したら install をやり直す」が誤りになった）。Codex など plugin の `bin/` が PATH に入らない
engine での呼び方も、同じ skill にある。理由と経緯は plugin-chronista-style の
`docs/design/02-branch-step-naming.md`。

この repo に固有なのは、wip → review の門の設定だけ:

```bash
# 門 = VP の標準チェック（CI と同じ mise run check）。app:bundle を先に挟むのは、新しい worktree には
# webview bundle（生成物、commit しない）が無く vp-app の build.rs が止まるため。
# env -u は、git が子プロセスに渡す GIT_DIR 等を剥がす防御（2026-10-01、テストが一時 repo で git を呼ぶと
# 本物の repo に書き込んだ）。plugin の script も 1.0.1 から自分で剥がすが、設定はそのまま残している。
git config branch-step.test 'env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_PREFIX -u GIT_CONFIG_PARAMETERS sh -c "mise run app:bundle && mise run check"'
```

### 公認入口: `vp lane new`

lane の作成は `vp lane new <name>` を使う。branch 命名・base 解決・worktree 配置・並列作成時の一意性担保を VP が行う（`<name>` は slug。branch は `wip/<slug>` — VP 本体側の対応は別 PR、それまでは下の raw-git 手順で `wip/` を切る）。

`vp lane new` と raw-git で作った worktree は **engine を持たない軽量 worktree** になる。daemon は起動時にも稼働中にも
engine を起こさない（engine を起こすのは GUI の `+` / `vp flow handoff` / MCP など、daemon が自分で作った lane だけ）。
軽量 worktree も lane の一覧と `vp lane cleanup` / `vp tidy` の対象になる（[design 96](docs/design/96-repo-tidy.md) §4）。
例外: 2026-12-13 より前に旧 lane watcher が engine 付きで拾った worktree は agent の記録を持つので、
`vp lane rm` / cleanup で記録が消えるまで、repo 起動時に記録された agent で起き直す。

### raw-git fallback（`vp` CLI が使えない agent 向け）

`vp` が無い環境で lane 相当を作る場合は以下の規約に従う:

- worktree 配置: `<repo>/.vp/lanes/<slug>`（`.vp/` は gitignore 済み）
- branch 名: `wip/<slug>`
- base: **origin/nightly**（作成前に `git fetch origin nightly`）

```bash
git fetch origin nightly
git worktree add -b wip/<slug> .vp/lanes/<slug> origin/nightly
git -C .vp/lanes/<slug> submodule update --init --recursive   # vendor/agent-chat（共有チャット基盤）を埋める
```

- submodule: `vendor/agent-chat` は worktree add だけでは空のまま（`cargo` が path 依存を見つけられず落ちる）。raw-git で作ったら上の `submodule update --init --recursive` を一度流す。`vp lane new` は作成時に自動で流す（失敗は warn で続行、その時は手で）

- PR は `git next --memory <mem_id>` で開く（`review/<slug>` に昇格し、base = **nightly** で `gh pr create`。body 最下部の `---` フッターに `Memory: <mem_id>`）。手で開くなら base を明示する: `gh pr create --base nightly`（GitHub default が main のため、省略すると main に向いてしまう）

### discovery

lane の一覧は git-native に取得する（manifest ファイルは存在しない）:

- `git worktree list` — live registry（worktree lane の全列挙）
- `git branch --list 'wip/*' 'review/*'` — lane branch の列挙（`git board` は段ごとに並べる）

### sub lane の権限 — task の段（2026-10-17 / 2026-11-27、mako 裁定）

sub lane が「どこまで自分で判断してよいか」は lane ではなく **task ごと**に決まる。lead が handoff の
spec の頭に `段: A | B | C | 調査` を書く。書き忘れは **B 扱い**（安全側）。これは着手時の初期目安。
**出荷（Ready / PR）時は実物の diff を `vp flow classify` で分類した段を使う**
（`flow_progress` / `vp flow progress --format table` でも確認できる）。段を**下げることも上げることも許す**。
実物が A なら moody-blues を省略して gate + claims で出せる。C の境界に触れたら Santa + Draft PR に上げる。
分類の取得失敗を A や変更なしとして扱わず、原因を解消してから出荷する。調査は引き続き変更・PR なし。

決め方の軸は 1 つ — **壊れたときに戻せるか、誰を巻き込むか**。

| 段 | 対象の目安 | Ready 前の自己レビュー | PR | merge |
|---|---|---|---|---|
| **A: 直し** | 1 か所の bug 修正、doc、設定値。自分の worktree で完結し revert 1 発で戻る | なし（gate と claims で足りる） | `git next` で出す | lead（CI 緑で） |
| **B: 機能** | 複数ファイル、新しい挙動、UI 変更。他の人が触って初めて分かる | **moody-blues（COMMIT READY まで収束 loop）**。指摘が出たら修正後に再レビューし、指摘 0 に収束させる（履歴を PR 本文に書く） | 出す | lead（lead 側のレビューも残す） |
| **C: 危ないもの** | daemon の lifecycle、安全装置（guard）、protocol / wire の形、plugin の release、実機まわり、2 repo にまたがるもの、大規模変更（実装 6 ファイル以上 or 300 行超）。戻すのに他人や再起動が要るものを含む | **santa**（moody-blues × sticky-fingers が両方 PASS するまで収束 loop） | **draft** で出し、lead レビュー後に ready へ | lead レビュー後、**mako が可否** |
| **調査** | 読むだけ・実測だけ・設計案。何も変えない | — | **出さない**。`spike/`（local のみ）か `exp/`（push 可）。報告は wire + creo の annotation | — |

段 B の収束 loop は、3〜4 巡で指摘 0（COMMIT READY）に至らなければ lead に相談する。

全段で変わらないもの:

- Ready の wire（`kind: "ready"` または `"complete"`）には、最新の `vp flow classify --format json` の
  `tier: "A" | "B" | "C"` と `tier_reasons`（出力の `reasons`）を添える。
  C は lead レビュー後に `needs_user` で mako の merge 可否を確認する
- PR（および GitHub Issue）本文のメタデータ（`Memory` / `Tier`）は本文冒頭ではなく**最下部に `---` 区切りのフッター**として置く（例: `---\nMemory: <mem_id>\nTier: <A|B|C> (vp flow classify: <reasons>)`）
- TDD、gate（`cargo fmt` / `mise run check` / clippy `-D warnings` / `mise run test` / `mise run claims`）、
  Ready は証拠付き（何を検証し、何を未検証で残したか、実機で見るべき手順）
- 禁止: daemon 再起動 / `app:swap`、merge、他 lane の worktree を触る、実機の書き込み系（MIDI 設定・Serial 書き込み）
- **repo をまたぐ契約**（コマンド名 / wire の形 / API の口 / mise の task 名）は、相手側の**実物**（`mise tasks ls`、
  実際の JSON、実際のエラー文）で突き合わせてから Ready。spec に書かれた名前を正としない
  （2026-10-17 の実例: lead が `mise tasks ls` の出力だけを見て「task 名は `app:swap-detached` で、guard の
  `app:swap:detached` と食い違う」と判断し、直しの lane まで出した。実際は task ファイルの `#MISE alias` で
  `app:swap:detached` が実在し、`mise tasks info` で見れば分かった。**一覧コマンドは alias や別名を隠すことが
  ある** — 契約の照合は「その名前で実際に呼べるか」まで確かめる）
- 重い build（cargo）は同じ Mac の他 lane と枠を分け合う — 開始前・終了後に wire で一言、並列に走らせない
- lane の build は基本 mise task 経由。cargo / bun build を直接打つ場合も macOS は `taskpolicy -c utility`、他の Unix / taskpolicy 不在時は `nice -n 10` を付ける（Windows は素通し、mise の無効化は `VP_BUILD_PRIORITY=normal`）。

lead 側の規則（進行の見張り）:

- **止まり検知**: 作業中の lane から 30 分 wire が無ければ「次の一手」を具体的に 1 つ渡す。60 分で畳んで
  渡し直す。見るのは `vp lane ls --detail` の最終活動時刻（wire は「来たもの」にしか反応しないので、
  来ないことは lead が定期に見る。2026-10-16 に着手報告のあと 15 時間止まった lane に気づけなかった）
- Ready を受けたら lead がレビュー（B / C は sub の自己レビュー結果を読んでから）→ CI → merge → 次の task。
  C の merge は mako に可否を聞く

### VP の外の session が VP の code を変える時（2026-11-23、mako 裁定）

VP の lead 以外の session（他の repo の lead、VP の外で動く Claude / codex / agy など）が VP の code を
変える時も、**merge は VP の lead が行う**。その session がやるのは PR（base nightly）を出すところまで。

- PR を出したら VP の lead（`agent@vantage-point`）に wire で知らせる（`vp wire send`）。段は上の表で決め、
  C は lead のレビューの後に mako が可否を決める
- 作業用の worktree は `.vp/lanes/<slug>` に置く（上の raw-git fallback の配置）。daemon はそれを lane の一覧に
  載せるが、engine は起こさない（軽量 worktree）。作ったら VP の lead に wire で一言
- 経緯: 2026-11-23、VP の外の session が `.vp/lanes/` に worktree を直接作り、PR #1282 を出して、作成の
  36 秒後（06:12:26 → 06:13:02 UTC。CI が走り始める前で、CI は merge の後に走って緑）に自分で merge した。中身に問題は無かったが、
  VP の lead も mako も把握していなかった
  （裁定 `mem_1ChKYWCiFg8dHNLDSf6RbG`）

## wire 規約（inter-agent messaging）

wire messaging 全体の見取り図（store / category / ack 台帳 / federation / flow_state 投影）は
`docs/guide/messaging.md`。wire message の `body.kind` は dev-flow FSM の入力になる（taxonomy と
FSM の詳細 = `docs/guide/dev-flow-primitives.md` §3）。特に:

- **`needs_user`**: 「main では捌けない、**ユーザ本人**の意見が要る」相談を投げる時は
  `body.kind = "needs_user"` + `body.category = "command"` で main 宛に送る。
  受信側は**ユーザの回答を relay してから** `wire_ack` する — 未 ack の間、その sub は
  `awaiting_user`（sidebar の needs-you 表示）のまま。main が自分で判断できる相談は
  `question` を使い、needs_user は乱発しない（needs-you signal の希少性を守る）。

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
重い build は上記の branch / lane 規約に従って枠を調整する。mbx の初回は cache 学習が必要で、常に高速とは限らない。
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
| `vp tidy [--repo] [--apply] [--json]` | 登録 repo 横断の整理整頓（既定は読むだけ。[design 96](docs/design/96-repo-tidy.md)） |
| `vp daemon start\|stop\|status\|restart` | daemon 管理（全 repo に影響） |
| `vp daemon install\|uninstall` | daemon の常駐設定 |
| `vp logs [--service] [--trace] [--level] [--since] [-f] [--json]` | Chronista 共通 KDL v2 ログ横断 reader |
| `vp stats [--since] [--service] [--json]` | ヘルス & KDL ログ派生 SQLite 集計（[spec 05](docs/spec/05-chronista-monitoring.md)） |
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
| `vp remote status\|pair\|revoke` | LAN / Tailscale からの接続の状態・ペアリング（[design 103](docs/design/103-remote-world-auth.md)） |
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

一時出力（スクショ・検証ログ・一時メモ）は repo の中、特に `.vp/` に置かない。VP の既定は
`<state>/scratch/`（`vp shot` は `scratch/shots/`）で、7 日より古いものは daemon が回収する。
`.vp/` に置いてよいのは `lanes/`・`sub-files.kdl`・`chains/`・`tasks/`（Chains のローカル定義、[design 98](docs/design/98-rrail-chains-luau-fsm.md)）だけ。

設定の所有（[design 59](docs/design/59-settings-page.md)）:

- 環境の事実: `config.kdl`（人が編集、VP は書き戻さない）。
- ユーザーの好み: `settings.kdl`（daemon が書き手、CLI / GUI は操作を依頼）。
- 開いている repo: `repos.kdl`（VP が書く）。GUI 固有設定は `vp-app.kdl`（旧 `vp-app.toml` は初回起動で自動移行）。
- federation は `config.kdl` の `hub-addr`、開発時の override は `CHRONISTA_HUB_ADDR`。
  未設定なら machine-local。状態は `vp daemon status` または health 応答で確認する。

tracing の優先順位は `VP_LOG` → `RUST_LOG` → `VANTAGE_DEBUG`。
`VANTAGE_DEBUG=simple` は info、`detail` は debug。
未指定時の CLI は warn、daemon は settings の `log-level` または info。
`log-level` の変更は daemon の次回起動時に反映する。
ログの定義は `crates/vantage-point/src/cli.rs` と `crates/vp-paths/src/kdl_log.rs`、daemon ログは通常
`~/.local/state/chronista/log/vp-daemon.kdl.log`（dev profile は `vp-daemon-dev.kdl.log`、上書きは `CHRONISTA_LOG_DIR`）。

調査はログ・`vp lane capture`・MCP の `capture_window` を使い、実際のエラーと対象を記録する。
GUI screenshot と console の text capture は別の観測手段。

## コーディング・タスク管理

- コメントは日本語。data / calculations / actions を分離する。
- `cfg(unix)` は macOS も含む。隣接 item の cfg を移したり落としたりすると、Mac では通っても
  Windows compile が壊れる。プラットフォーム固有コードは対応 OS の check で検証する。
- タスクと共有知識は Creo Memories。起票は `create_todo`、完了は `complete_todo` または
  `complete_with_context`。Atlas は `read({ resource: "atlas" })` で実在する ID を確認して使う。
  memory ID を PR 本文に載せ、判断・検証・未確認事項を引き継ぐ。

## code の影響確認 — 道具なしから dogfood し直す（2026-11-17）

影響確認の道具（gitnexus の MCP と skill、編集前の `impact` / commit 前の `detect_changes` の決まり）は
**いったん外した**（mako 2026-11-17「一旦何もなし（sem,sem-coreだけ残し）から、何が必要かを一つ一つ再度dogfoodしていく」）。
残しているのは sem の CLI だけ（`sem setup` 済みの clone では、commit 時に変更の一覧が出る）。

- 編集の前後の確認は、当面 grep と test で行う。`gitnexus analyze` は走らせない（以前は本ファイルと
  `CLAUDE.md` に節を自動で書いていた。印を消した今も書き足すかは未確認）
- **次の 2 種類の場面は、起きたその場で creo の action `mem_1Ch7G3HVai5DDxPsFJk2jQ` に 1 行足す**
  （日付、lane、何が起きたか、代わりに何をしたか）:
  - **取り違えた**: 影響を見落とした、呼び出し元を数え間違えた、古い情報で判断した、など
  - **欲しくなった**: 影響が分かればと思って、grep や手作業で代わりをした場面
- 記録がたまったら、どの場面が何回、どれだけ痛かったかで、最初に入れる 1 つを決める。
  経緯と測った数字は creo `mem_1Ch78gydQzkh9ZAnnRqNhx`
