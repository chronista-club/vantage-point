# 96. 整理整頓の基盤 — scratch の TTL GC・`.vp/` の純化・軽量 worktree・`vp tidy`

> **Status**: Active
> **Date**: 2026-12-13
> **Memory**: `mem_1Chw6cgKhpAb6px9xXC6Wy`（設計裁定 `mem_1Chw6agX3xjHVDdRndQ7Lm`、plugin 側 `mem_1Chw7KWYEfpeyRXVzRJ5a3`）
> **対象**: `crates/vp-paths/src/scratch.rs`、`crates/vantage-point/src/daemon/scratch_gc.rs`、`crates/vantage-point/src/commands/tidy/`、`crates/vantage-point/src/repo/server.rs`（起動時の lane 起こし）、`crates/vantage-point/src/capability/repo_manager_capability.rs`（lane watcher）

## 1. 責務の境界

| 持ち主 | 持つもの |
|---|---|
| chronista-style plugin | 置き場の規約、衛生診断（`repo-hygiene`）、branch の出口（`git sweep`）。単一 repo・VP 非依存 |
| VP | `.vp/` の所有と純化、scratch の TTL GC、`.vp/lanes/` の回収、全 repo 横断の表示 |

VP は plugin の規則を書き直さない。`vp tidy` は plugin の実バイナリを探して呼び、JSON を描くだけ。

## 2. scratch — 揮発物の置き場

- 置き場: `vp_paths::vp_scratch_dir()` = `<state>/scratch/`（既定 `~/.local/state/vp/scratch/`、`VP_PROFILE=dev` は `vp-dev/scratch/`）。
  repo 別は `vp_repo_scratch_dir(<repo>)`。repo 名は 1 区切りに丸める（`/`・`..` で外へ出られない）。
- VP が書く一時出力の既定はここ: `vp shot` = `scratch/shots/shot-latest.png`、series = `scratch/shots/series-<unix>/`、
  MCP `capture_window` = `scratch/shots/vp-canvas-<stamp>.png`。
- GC（`vp_paths::scratch::gc_scratch`）: mtime が TTL（既定 7 日）より古いものを消す。symlink は辿らない（link 自体を 1 件として扱う）。
  ディレクトリは「中身がすべて消え、自分の mtime も古い」時だけ消す（作ったばかりの空 dir を奪わない）。
- `legacy-vp/<timestamp>/` は単位で数える。`.vp/` から退避したファイルは元の古い mtime を持ったまま来るので、
  ファイル単位で数えると退避した直後の GC で消える。単位ディレクトリの mtime（= 退避した時刻）から TTL を数える。
- daemon は起動直後と 6 時間ごとに GC を回す（`daemon/scratch_gc.rs`）。`vp tidy --apply` も同じ関数を呼ぶ。

## 3. `.vp/` の純化

`.vp/` に置いてよいのは `lanes/`・`sub-files.kdl`・`chains/`・`tasks/`（後の 2 つは Chains のローカル定義、[design 98](98-rrail-chains-luau-fsm.md)）だけ（repo 共通の設定は `.vp/` ではなく repo root の `.vp.kdl` に置く。[design 97](97-lanes-four-layers.md) の「Repo アイコンと `.vp.kdl`」）。旧名 `wing-files.kdl` は `lane::config` が今も読むので動かさず、改名を促すだけ。
VP 本体のコードは `.vp/` に一時物を書かない（2026-12-13 に照合。lead checkout の `.vp/` にある log 類は agent が書いたもの）。
vp-app の Skills タブは vpcode の repo skill を `.vp/skills/` から探していたが、engine 本体は読んでいなかったので外した（repo の skill は `.agents/skills/`）。

`vp tidy --apply` は規約外のエントリを `<scratch>/<repo>/legacy-vp/<timestamp>/` へ rename で退避する（消さない）。

- dot で始まる名前は見ない（repo-hygiene と揃える）
- 中に git の作業場（登録済み worktree、または深さ 3 までの `.git`）があるエントリは保護して動かさない
- rename できないもの（別 volume、退避先に同名）は元の場所に残して error に書く。copy + delete はしない

## 4. 軽量 worktree — engine を持たない `.vp/lanes/<slug>`

`.vp/lanes/<slug>` に置いた worktree は、engine の有無に関わらず lane の市民（一覧・`vp lane cleanup`・`vp tidy` の対象）。
engine を起こすのは daemon が自分で作った lane だけ。

| 入口 | engine |
|---|---|
| GUI の `+`、`vp flow handoff`、MCP（`lane_create` を daemon で直接） | 起こす。agent を `lane_stands` に記録する |
| `vp lane new` / `vp lane fork`、素の `git worktree add .vp/lanes/<slug>` | 起こさない（軽量 worktree） |

- repo 起動時の respawn（`repo/server.rs`）は `lane_stands` に記録がある lane だけを対象にする（`lifecycle::startup_spawn_plan`）。
  記録は `create_sub_orchestrated` だけが書き、`vp lane rm` / cleanup で消える。
- lane watcher（`repo_manager_capability.rs`）は dir の削除にだけ反応する（`lane_watch_action`）。以前は dir の作成を検知して
  `lane_create` を発火し、既定 engine で lane にしていた。
- 軽量 worktree は snapshot に disk 由来の placeholder（`spawning`、pid なし）として載る。liveness はこれを稼働中と数えないので、
  cleanup の判定は通常の lane と同じ（merge 済み / squash merge 済み / 空 → 回収、未コミット → 人へ、未 merge → 保持、daemon 不達 → 保留）。

## 5. `vp tidy`

```text
vp tidy [--repo <name>] [--apply] [--json] [--days <N>]
```

- 対象: 登録 repo（dir が実在するもの）＋ cwd の repo が未登録ならそれも。`--repo` はその 1 つだけ。
- 既定は読むだけ。`--apply` の時だけ回収する。`--days` は `git sweep` に渡す spike の保持日数（既定 30）。scratch の TTL は daemon と同じ 7 日固定。

repo ごとの順番と、`--apply` で行う回収:

1. 孤児 worktree（`git worktree list --porcelain` の `prunable`）を数える — lane の回収が内部で prune するので最初に
2. `.vp/lanes/` — `vp lane cleanup --force` と同じ判定・回収（`lane::commands::cleanup_subs_run`）
3. `git sweep` — `--no-fetch --days N --json` で候補を読み、`--apply` なら `--no-fetch --apply --days N --json`。
   sweep は dirty と自分の cwd しか避けないので、候補か見送り（skipped）の worktree が稼働中 lane か lead checkout（main worktree）なら
   VP が実行を保留する（見送りも見るのは、dry と apply の間に dirty → clean に変わると apply で初めて候補になるため）。実行も `--no-fetch` にするのは、fetch させると cmd_sweep が候補を計算し直し、
   guard を通っていない worktree（fetch で remote-gone になった稼働中 lane 等）まで消しうるため。
   remote の状態を反映したい時は、先に手で `git fetch --prune` する
4. `.vp/` の規約外を退避
5. `git worktree prune`
6. `repo-hygiene <root> --json`（読むだけ。回収の後に回して、残ったものを描く）

最後に、機械に 1 つずつのものを扱う: agy の会話（下の「agy の会話」）と scratch の GC。`--repo` で絞っても両方とも行う。

daemon に繋がらない時は lane の回収・sweep の実行・agy の会話の圧縮を保留する（稼働中の lane を守れないため）。`.vp/` の退避・prune・scratch GC は lane に関係しないので進める。

### plugin の解決と契約

探す順: `PATH` → `~/.claude/plugins/cache/*/chronista-style/<数字で最新の版>/bin/` → `~/repos/plugin-chronista-style/bin/`。
見つからなければ warning を出して skip し、VP の項目だけ回す。

| 呼ぶもの | 形（plugin-chronista-style v0.38.0 の実物） |
|---|---|
| `repo-hygiene <dir> --json` | `{repo, root, elapsed_ms, agent_docs, summary: {total, by_category}, findings: [{category, code, path, detail}]}` |
| `git-sweep --no-fetch [--apply] --days N --json` | `{trunk, applied, candidates: [{branch, reason, worktree}], skipped: [...]}` |

`git-sweep` は `branch-step.enabled` の無い repo では非ゼロで終わる（`branch-step を導入していません`）。これは失敗ではなく skip として描く。
子プロセスには `GIT_DIR` 等を渡さない。

### agy の会話

Antigravity CLI（`agy`）の保存済み会話を数え、`--apply` の時だけ使っていないものを圧縮する（`commands/tidy/agy.rs`、JSON は `agy_conversations`）。
`agy` が PATH に無ければ skip。

実測した契約（agy 1.6.4、2026-12-24。圧縮は一時 HOME に置いた会話のコピーで試した）:

| 事実 | VP の扱い |
|---|---|
| `STATUS` は、VP が ACP で動かしている会話も `idle` と出す | 使用中かどうかは VP の側で確かめる |
| 端末の TUI で開いている会話は `active` と出る（1 例で確認） | `idle` だけを対象にする。会話 id が台帳に残らない TUI の session は、この条件と 24 時間の条件で守られる |
| id を付けない `compact` は全件が対象になる | 必ず id を並べる。0 件なら呼ばない |
| 無い id が 1 つ混ざると、全件を断って exit 1 | 50 件ずつに分け、束ごとに一覧を取り直す |
| 圧縮した会話の原本は `conversations_precompact/` に残る（22.2 MB の会話が 19.1 MB になり、別に 22.2 MB が残った） | **圧縮だけでは空き容量は増えず、むしろ減る**。その旨と、手で空けるコマンドを表示する |
| 圧縮済みの会話は次から飛ばされるが、一覧には印が無い | 原本の置き場にある id を候補の数から外す |

圧縮するのは、次をすべて満たす会話だけ:

1. `STATUS` が `idle`
2. VP が持っていない。daemon の snapshot（全 repo・全 lane・全 session）と、`conversation_sessions/*.json` の台帳に出てくる UUID を
   すべて除く。台帳も見るのは、止まっている repo の会話が snapshot に出ないため。会話の置き場は profile をまたいで共有なので、
   `vp` と `vp-dev` の両方の台帳を見る（dev の daemon には問い合わせない）
3. 最後の更新から 24 時間以上。一覧の時刻は分までなので、その分の終わりから数える。VP の外の端末で開いている会話は台帳に無いので、時間でも守る。`--days` とは連動しない

2 と 3 は、束ごとに圧縮の直前にも確かめ直す。daemon に繋がらない、または台帳を読めない時は 1 件も圧縮しない。
一覧の形が変わって読めない（見出しの件数と行数が合わない）時も、失敗として止まる。

`vp tidy` は会話の削除（`clean`）と、原本の削除（`compact --delete-backups`）を呼ばない。

## 6. 既知の制限

- `host::farewell::survey_repo` は既定 branch を `origin/HEAD` から引く。VP 本体では `main` になるので、nightly に merge 済みで
  main に未リリースの lane は「未 merge」と判定される（このタスク以前からの挙動）。
- 軽量 worktree に後から engine を付ける GUI の口は無い。engine 付きで作業するなら最初から `+` / `vp flow handoff` で作る。
- `vp tidy` の dry-run も `vp lane cleanup` と同じく見送りの帳簿に観測を書き、lane の安定 id の state file を作る
  （滞留の回数が増える）。「読むだけ」は repo の中身と worktree を変えないという意味。
- 2026-12-13 より前に旧 lane watcher が engine 付きで拾った worktree は agent の記録を持つので、記録が消えるまで
  repo 起動時に起き直す。
- agent の記録は daemon が repo の登録名で書き、CLI の `vp lane rm` / cleanup は dir 名で消す。登録名と dir 名が違う
  repo では、daemon の `lane_delete` を通らない削除だと記録が残り、同じ slug の worktree を後で置くと起き直しうる
  （このタスク以前からの key の食い違い）。
