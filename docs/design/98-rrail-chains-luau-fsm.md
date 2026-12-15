# 98. Chains — 明示 `.luau` の決定論的 FSM と R-Peek / Bottom Edge

> **Status**: Draft
> **Task**: `mem_1Ci21uKpKz4joboe6mDJky`
> **対象**: `crates/vp-chains/`、`crates/vantage-point/src/commands/chain.rs`、`crates/vantage-point/src/mcp/chain.rs`、`crates/vp-app/src/ui/rrail_chains.rs`、`crates/vp-app/src/ui/status_strip.rs`、`scripts/mise/swap_detached.rb`、`.mise/tasks/app/swap`

## Abstract

Chains は、repo に明示された `.luau` だけを定義として、直列の phase を永続 FSM で進める。
評価は sandbox の Luau VM、実行は隔離した worker（または Agent の `begin` / `step`、または launchd に渡した swap）が行う。
R-Peek の Chains タブと Bottom Edge の地ステータスは同じ run を読む。

mise task の自動取り込み、分岐、ループ、DAG はしない。

## Architecture

```text
.vp.kdl chain "….luau"  ─┐
.vp/chains/*.luau        ─┼─ discover（ローカル優先）─ compile（sandbox）─ ChainSpec
.vp/tasks/*.luau         ─┘
                                      │
              vp chain run / MCP run ─┴─ enqueue ─ worker プロセス
              vp chain begin/step     ─── lease 付きの外部 run（worker なし）
              app:swap:detached       ─── worker が launchd に渡したあと ruby が vp chain swap-* で phase を書く

<vp_state_dir>/chains/
  runs/<run_id>.kdl      ChainRun（型注釈付き KDL v2、rename で差し替え）
  runs/<run_id>.json     旧形式（読むだけ。次の書き込みで .kdl に移り、消える）
  locks/<run_id>.lock    read-modify-write の flock
  logs/<run_id>.log
  slots/<slot>.lock      同じ slot の worker を 1 本ずつ
```

共有 crate は `vp-chains`。CLI（`vp chain`）と MCP（`chain`）と vp-app はここを呼ぶ。
vp-app は worker を起こさず、`ChainStore` で state dir の run を読んで描く。

状態:

```text
Queued ──(slot)──▶ Running{0} ──▶ … ──▶ Succeeded
                     │ exit / spawn 失敗 ──▶ Failed
                     │ 幽霊回収 / lease 切れ ──▶ Failed
                     └─ cancel ──▶ Cancelled
```

`launchd_label` が付いた run は worker も `cancel` も進めない。以後の書き手は `swap_detached.rb` が呼ぶ `vp chain swap-*` だけ。

## Data Model

`ChainSpec`（評価結果）: `id` / `label` / `description` / `slot` / `detached` / `phases[]`。
phase は `id` / `label` / `cmd`（argv。shell を通さない）/ `env`。
`VP_CHAIN_` で始まる env は定義側から書けない。worker が `VP_CHAIN_RUN_ID` と `VP_CHAIN_PHASE_INDEX` を足す。

`ChainRun`（永続、version 1）: spec のスナップショット、`state`、時刻、`worker_pid`、`launchd_label`、`log_path`、`notify_to`、`lease_until_ms`。
run id は `[A-Za-z0-9_-]{1,64}`（`valid_run_id`）。`.` と `/` と `..` は path に使わない。
slot の lock ファイル名は `sanitize_slot`（`:` などを `_` にし、空は `default`）。`..` のままのファイル名にはならない。

### 状態ファイル `runs/<run_id>.kdl`

1 run = 1 ファイル。形の正本は `vp_chains::run_kdl`（club-kdl の `Document` / `Node` で組み、club-kdl が書く・読む）。

```kdl
run (run-id)"0001797306312671-1a2b3c4d" chain=check slot=check version=1 detached=#true {
    label Check
    repo-root (path)"/Users/me/repos/vantage-point"
    (failed)state "exit code 2" phase=(phase-index)1 exit=(exit-code)2
    timestamps created=(epoch-ms)1797306312671 started=(epoch-ms)1797306312700 finished=(epoch-ms)1797306313000
    worker (pid)51234
    launchd club.chronista.vantage-point.swap.x
    log-path (path)"/Users/me/.local/state/vp/swap/x.log"
    notify (wire-addr)"agent@vantage-point/lane"
    lease until=(epoch-ms)1797308112671
    phase check label=Check {
        cmd mise run check
        env RUST_LOG info
    }
}
```

- 状態のバリアントは `state` ノードの型注釈（`(queued)` / `(running)` / `(succeeded)` / `(failed)` / `(cancelled)`）。無い・知らない注釈は `StoreError::Corrupt`
- 値の型注釈（`(epoch-ms)` / `(path)` / `(pid)` など）は読む時は省略できる。付いていて名前が違えば `Corrupt`
- `Option` の欄・空の `cmd` / `env`・`detached=#false` は書かない。知らないノードは読み飛ばす
- `env` は 1 組 1 ノードの引数形式（`env "KEY" "VALUE"`）。property 名にできない key も往復する
- club-kdl 0.17 の `Entry` には型注釈を付ける公開 API が無い。`run_kdl::typed` は club-kdl が書いた `key=(ty)value` を club-kdl に読ませて entry を得る。引用・エスケープは club-kdl のもの
- 旧形式 `runs/<run_id>.json`（v0.109.0 と、KDL への移行より前の nightly が書いた）は読める。`load` は `.kdl` が無い時だけ `.json` を読む。`save` は `.kdl` を書いたあと同じ id の `.json` を消す。`list` は両方を拾い、同じ id は `.kdl` を読む。`remove` は両方を消す
- CLI の `--json` 出力と MCP の応答は従来どおり `ChainRun` の serde JSON
- 移行期（`.kdl` を知らない旧版の app / worker と同時に動く間）の限界: 旧 worker は `<id>.json` だけを読み書きするので、新版の `save` が `.json` を消すと旧 worker は途中で run を見失う。旧版の app の R-Peek から swap を起こすと、旧 worker は `VP_CHAIN_BIN` を渡さず、`launchd_label` も `.json` からしか読まない。新版の `vp` が `.kdl` に書いた引き渡しは旧 worker に見えないので、phase の子が 0 で抜けた時点で run を Succeeded にするか、`.json` が消えて run を見失う（swap 自体は続く）。どちらも app を新版にすれば起きない
- 形式の変更は一方通行。`.kdl` を知らない版へ戻す（`brew reinstall --cask` などの downgrade）と、その版には `.kdl` の run が見えない。戻した版が書いた `.json` は、同じ id の古い `.kdl` が残っていれば新版では `.kdl` に負け、次の save で消える
- `swap-phase` / `swap-finish` は run が無ければ NotFound で失敗する（旧 ruby は空の run を作って書いていた）。引き渡しに失敗した swap は Chains に出ない

## Multi-Luau サンドボックス

定義の評価は呼び出しごとに VM を作って捨てる（`spec::compile_chain_spec`）。

- `Lua::new_with(StdLib::MATH)`。mlua は base を常に開く。`string` / `table` / `buffer` / `io` / `os` / `debug` は開かない（`string.find` や `table.sort` は interrupt を挟まずに長く走る）
- base から `require` / `load` / `loadstring` / `dofile` / `loadfile` / `getfenv` / `setfenv` / `print` / `collectgarbage` を消す
- `Lua::sandbox(true)` で環境を読み取り専用にする
- chunk は `ChunkMode::Text`（bytecode は Luau が検証しない）
- メモリ `MAX_MEMORY_BYTES`（2 MiB）、interrupt `MAX_STEPS`（25000）、壁時計 `MAX_WALL`（25 ms）
- 予算が一度切れたら以後の interrupt はすべて失敗する。`pcall` が 1 回握っても次の interrupt で止まる
- script は 64 KiB まで。戻り値は table か `function(ctx) -> table`。`ctx` は読み取り専用（`repo_root_name` / `os`）
- table の読みは rawget だけ（metamethod を走らせない）

型検査は rustc、メモリ上限は mlua、ファイルロックは OS の flock に委譲する。自前の正規表現リンターは持たない。

## 永続 FSM・slot FIFO・lease・launchd

置き場は `VP_CHAIN_STATE_DIR`（絶対 path）か `<vp_state_dir>/chains`。

- 書き換えは `locks/<run_id>.lock` の排他 flock の中で読み、`runs/.<run_id>.kdl.tmp-<pid>` に書いて `sync_all` のあと rename する
- 同じ slot の worker run は `slots/<sanitize(slot)>.lock` と、より古いか既に Running の run がいる間は待って、1 本ずつ進む
- pid がまだ無い Queued は `WORKER_PID_GRACE_MS`（5 秒）のあいだ回収しない
- `lease_until_ms` がある run（`begin` / `step`）は、その時刻より前は worker が居なくても回収しない。`now_ms >= lease_until_ms` で `external driver lease expired` にする。5 秒猶予は lease より先に見ない
- `step` / `fail` の次状態は lock の中の run から計算する。lock の外の snapshot で index を決めると、重なった step が同じ段を書いて 1 段消える
- `begin` の phase id は表示名から作り、被ったら接尾辞を足して一意にする
- 終状態へ移った遷移だけが `notify_to` へ `vp chain notify` を起こす。判定は lock の中、起動は lock を放したあと。同じ遷移を二度知らせない
- launchd に渡した run は worker が終状態にしない。`swap_detached.rb` は状態ファイルを読み書きせず、hidden の `vp chain swap-handoff` / `swap-phase` / `swap-finish`（本体は `vp_chains::handoff`）を呼ぶ。どれも同じ lock の中で read-modify-write する
  - `swap-handoff`: 4 phase（Preflight / Build & Sign / Stop & Swap / Launch & Ready）・`launchd_label`・`log_path` を書いて Running{0}。run が無ければ（CLI から打った swap）`swap-<job id>` の run を起こす。同じ label の引き渡しが済んでいれば何もしない
  - `swap-phase --index N [--worker-pid P]`: 終わった run は巻き戻さない。launchd に引き渡されていない run と無い phase は拒否する
  - `swap-finish --succeeded | --error <msg>`: `ChainStore::transition` で終状態にする。今回初めて終状態に入った時だけ、lock を放したあと `notify_to` へ `vp chain notify` を 1 回起こす。2 回目の finish は何もしない
- ruby が使う `vp` は受付時に決めて job の JSON（`chain.bin`）に畳む（work は `VP_*` を消すため）。順は `VP_CHAIN_BIN`（worker が phase に自分の `vp` を渡す）→ `/Applications/VantagePoint.app/Contents/MacOS/vp` → repo の `target/release/vp` → `target/debug/vp` → PATH の `vp`。候補は「実行できる」だけでなく `vp chain swap-phase --help` が 0 で終わる（`swap-*` を持つ）ものを選ぶ。差し替え前の `/Applications` が `swap-*` を持たない旧版だと、それを選んだ swap は引き渡しから全部失敗して Chains に残らないため。最後の PATH の `vp` だけは確かめずに使う（候補が全部外れた時の最後の手）。repo に build が無く、旧版の cask しか無い環境では、その swap は Chains に残らない。どれも best-effort で、失敗しても swap は止めない
- 生存確認は観測と判定を分ける。pid が生きていれば launchd は見ない。観測できないものは死んだと決めつけない。Windows の `OpenProcess` が `ERROR_ACCESS_DENIED` のときは生きている（Unix の `EPERM` と同じ）。居ない process の `ERROR_INVALID_PARAMETER` だけを死んでいるとする
- `cancel` は `launchd_label` 付きの run を止めない（途中で止めると `/Applications` が欠けたままになりうる）

## `vp chain` / MCP / `--notify`

CLI と MCP の action は同じ語彙: `list` / `check` / `run` / `status` / `logs` / `cancel` / `clear` / `begin` / `step` / `finish` / `fail`。
`check` は sandbox で検証するだけで走らせない。`run` は enqueue してすぐ戻る。
`--notify`（または `notify_to`）は終状態の wire を `agent@<repo>[/<lane>]` へ送る。`VP_REPO` / `VP_LANE` から宛先を組むとき、`lead` / `root` / `main` / `conductor` は repo 宛（lane セグメントなし）にする。
body は `category: command`、`kind: event`、`source: vp-chain`。command なので受け手が ack するまで再掲される。

## R-Peek Chains と Bottom Edge

- Chains タブは run の phase を鎖トラックで描く。走っているリンクだけ `vp-rhythm` のスイープを載せる
- 終わったノードとヘアラインバーの fill は Settle（`gravity = -1`、0.42 秒）。`u == 0` は起点の色 / `from`、`u == 1` は着地の色 / `to` をそのまま返す（`from + (to - from) * 1` の丸めを通さない）。`from == to` は最初から停止で、RAF を要求しない
- `reduced_motion` のときトラックもバーも `request_animation_frame` を呼ばない。Idle（Active が無く、Settle も終わっている）も RAF を呼ばない
- 1 秒 tick はタブが開いているとき、active な run があるとき、成功から短い窓のあいだだけ。RAF とは別
- Bottom Edge は active な run を優先し、成功は約 20 秒で消え、失敗は Chains を開いて見るまで残る。クリックで Chains タブを開く

## 発見と `vp tidy`

定義は次だけ。mise task は一覧に入れない。

| 出どころ | 場所 | 優先 |
|---|---|---|
| manifest | `.vp.kdl` の `chain "<repo 相対>.luau"` | ローカルに同じ id があれば落とす |
| local | `.vp/chains/*.luau`、`.vp/tasks/*.luau`（各 64 件、path 順） | 同じ id はこちら |

path は `validate_relative_path`（空・絶対・`..`・drive prefix を字面で拒否）のあと `resolve_jailed`（canonicalize した実体が repo の中か）。壊れた定義は捨てず `Broken` として CLI / R-Peek に出す。
`.vp/chains` と `.vp/tasks` は `.vp/` に置いてよい（[design 96](96-repo-tidy.md)）。`vp tidy` はこれらを規約外として退避しない。

## やってはいけない / 踏んだ地雷

- `.mise/tasks` を chain 一覧へ自動で入れない。ユーザー裁定は「明示した `.luau` だけ」
- 分岐・ループ・DAG を足さない。直列の phase だけ
- `string` / `table` / `buffer` を sandbox に戻さない。interrupt の届かない一本の C 呼び出しになる
- bytecode を `ChunkMode` の自動判定に任せない
- `[target.'cfg(...)'.dependencies]` を `Cargo.toml` の途中に置かない。後続の無ヘッダの依存が Windows CI でその target に吸われる。`vp-chains` は target 節をファイル末尾に置く
- `step` の次 index を flock の外で確定しない
- launchd の結末と worker の `transition` の両方から通知しない。worker は `launchd_label` が付いたら終状態を書かない。通知は `vp chain swap-finish` の transition が 1 回
- ruby に状態ファイル（KDL）の読み書きを戻さない。正規表現や文字列組み立ての KDL を ruby に書くと、形の正本が 2 つになる
- `swap_detached_test.rb` は `mise run test` にも CI にも入っていない（手で流す）。stub の `vp` で呼び出しを、`VP_CHAIN_TEST_BIN=<vp>` を渡すと実物の `vp` で通しを見る
- `OpenProcess` の失敗を一律「死」にしない
- Settle の端点を lerp の丸めに任せない
- sub lane から `app:swap`（daemon 再起動を含む本番差し替え）を打たない。detached の進行を見るのは state dir の run を読む側
- `.mise/tasks/app/swap` の末尾は `VP.windows? ? swap_windows(RESTART_DAEMON) : swap_macos(RESTART_DAEMON)` のまま。Chains はこの task の中に処理を足さない。引き渡しは `app:swap:detached` と `swap_detached.rb`
