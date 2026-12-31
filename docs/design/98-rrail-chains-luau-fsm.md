# 98. Chains — 明示 `.luau` の輪（nostos の螺旋）を繋ぐ永続 FSM と R-Peek / Bottom Edge

> **Status**: Draft
> **Task**: `mem_1Ci21uKpKz4joboe6mDJky`（初版）、`mem_1Ci2rXQyxyEYBV4rpEZqZx`（nostos 化・launchd detached・脱 Ruby）、`mem_1Ci64b55AYkoVgqnfJrdde`（`.vp.kdl` 標準 9 本と Reborn 承認ゲート）、`mem_1Ci65ZtwKKtDytdGo1Vpnv`（nostos GUI 造形・航跡 `trace`・7日/4件履歴 GC・3段レイアウト）、`mem_1Ci64g68YzXXgQcoim6z7D`（`vp chain init` プリセット）
> **対象**: `crates/vp-chains/`（`src/init.rs`、`templates/tidy-steps.rb`）、`crates/vantage-point/src/commands/chain.rs`、`crates/vantage-point/src/mcp/chain.rs`、`crates/vp-app/src/ui/rrail_chains.rs`、`crates/vp-app/src/ui/status_strip.rs`、`.vp.kdl`、`scripts/chains/*.luau`、`scripts/chains/steps.rb`、`.mise/tasks/app/swap`、`.mise/tasks/app/swap-detached`

## Abstract

Chains は、repo に明示された `.luau` だけを定義として、phase を永続 FSM で進める。
phase は直線の 1 段ではなく **閉じた輪**（`club-nostos` の Bracket）で、結末は `nostos::Outcome` の三相
（`Done` / `Reborn` / `Failed`）。`Reborn` は同じ輪の次の周（螺旋）で、周の上限に届くと run は止まらずに
**一時停止**（サーキットブレーカー）して再開を待つ。輪の繋ぎ方（次の輪・リカバリの輪・終わり）はルーティング核
`vp_chains::topology` が決める。鎖同士の連結（`links`）は意味としては `Voyage::OneWay`（還らない往相）で、
Succeeded の後に worker が直接 enqueue する（核の `step` は通さない）。

評価は sandbox の Luau VM、実行は隔離した worker（または Agent の `begin` / `step` / `reborn`）が行う。
`detached = true` の chain は、macOS では worker 自身を launchd の job として切り離す（`app:swap:detached`）。
R-Peek の Chains タブと Bottom Edge の地ステータスは同じ run を読む。

mise task の自動取り込みと DAG（並列の分岐・合流）はしない。

## Architecture

```text
.vp.kdl chain "….luau"  ─┐
.vp/chains/*.luau        ─┼─ discover（ローカル優先）─ compile（sandbox）─ ChainSpec ─ Topology::from_phases で検証
.vp/tasks/*.luau         ─┘
                                      │
   vp chain run / MCP run / R-Peek ───┴─ enqueue ─ launch ─┬─ worker プロセス（`vp chain __worker`、独立 process group）
                                                          └─ detached（macOS）: vp を退避 → plist → launchctl bootstrap
   vp chain begin/step/reborn        ─── lease 付きの外部 run（worker なし）
   vp chain resume                   ─── 一時停止（Reborn）の run を延長（worker の run は Queued に戻して起こし直す）

<vp_state_dir>/chains/
  runs/<run_id>.kdl      ChainRun（型注釈付き KDL v2、rename で差し替え）
  runs/<run_id>.json     旧形式（読むだけ。次の書き込みで .kdl に移り、消える）
  locks/<run_id>.lock    read-modify-write の flock
  logs/<run_id>.log      phase の出力（detached の launchd job の stdout / stderr もここ）
  slots/<slot>.lock      同じ slot の worker を 1 本ずつ
  bin/vp-<tag>           detached の worker に退避した vp（worker が抜ける時に消す）
  launchd/<label>.plist  detached の job 定義（同上）
```

共有 crate は `vp-chains`。CLI（`vp chain`）と MCP（`chain`）と vp-app はここを呼ぶ。
vp-app は state dir の run を読んで描き、Run / Resume / Cancel / Clear の操作だけを `vp-chains` に頼む。

## 輪と螺旋 — ルーティング核（`topology.rs`）

`club-nostos` の `nostos-graph`（ADR-0014 予定）と 1:1 で差し替えられる純粋な data と calculation。`dyn` も closure も持たない。

| 型 | 中身 |
|---|---|
| `NodeId` | `usize`（`phases` の index） |
| `Route` | `Next(NodeId)` / `Exit` |
| `Cursor` | `node` / `round`（1 始まり）/ `ceiling: Option<u32>` |
| `Checkpoint<V>` | `cursor` / `value`。`resume(extra: NonZeroU32)` は `round + 1`、`ceiling + extra` |
| `TopologyNode` | `done: Option<Route>` / `failed: Option<Route>` / `max_rounds: Option<NonZeroU32>` |
| `Transition<V>` | `Next { cursor, input }` / `Halted(Voyage<V, Checkpoint<V>, V>)` |

`Topology::step(cursor, Voyage<V, V, V>)`:

```text
RoundTrip(Done(v))   done = Next(t) → Next { t の 1 周目（ceiling = t.max_rounds） }
                     done = Exit    → Halted(RoundTrip(Done(v)))
                     done = None    → Err(DanglingDone)
RoundTrip(Reborn(v)) round ≥ ceiling → Halted(RoundTrip(Reborn(Checkpoint { cursor, v })))   ← 一時停止
                     それ以外        → Next { 同じ輪の round + 1 }                              ← 螺旋
RoundTrip(Failed(v)) failed = Next(t) → Next { t の 1 周目 }（リカバリの輪）
                     Exit / None      → Halted(RoundTrip(Failed(v)))
OneWay(v)                             → Halted(OneWay(v))
```

上限は輪の静的な `max_rounds` ではなく `cursor.ceiling` と比べる。`max_rounds = 3` の輪が 3 周目で止まり、
`resume(3)` で `round = 4, ceiling = 6` になったとき、4 周目で即座に止まり直さないため。

`Topology::from_phases` は phase の `on_done` / `on_failed`（phase の id か `"exit"`）を解決する。省略した
`on_done` は次の phase（末尾なら `Exit`）、省略した `on_failed` は run 全体の失敗。行き先が無い id は
`UnknownTarget` で、定義の compile（`vp chain check`）と worker の起動の両方で同じ関数が判定する。
前へ戻る行き先（ループ・リカバリの往復）は許す。暴走止めは worker の `MAX_TOTAL_STEPS`（256 輪）。

## 状態

```text
Queued ──(slot)──▶ Running{p, round, ceiling} ──(Done)──▶ Running{q, 1, …} … ──▶ Succeeded ──▶ links を起こす
  ▲                   │ Reborn（round < ceiling）──▶ Running{p, round + 1, ceiling}
  │                   │ Reborn（round ≥ ceiling）──▶ Reborn{p, round, ceiling, note}（一時停止。slot を返す）
  │                   │ Failed + on_failed ──▶ Running{r, 1, …}
  │                   │ Failed / spawn 失敗 / 256 輪 ──▶ Failed{phase, round, exit, error}
  │                   │ 幽霊回収 / lease 切れ ──▶ Failed
  │                   └─ cancel ──▶ Cancelled（走っている detached の run は断る）
  └── resume（resume_at に続きの位置）── Reborn ── cancel ──▶ Cancelled
```

- `is_active()` は Queued / Running だけ。Reborn は `is_paused()`（終わりではない・誰も進めていない）。
  `is_settled()` は Succeeded / Failed / Cancelled
- Reborn の run は幽霊回収しない（worker が居ないのが正常）。`clear` できない（先に cancel）
- resume は lock の中で `Checkpoint::resume(extra)` を当てる。`extra` の既定はその phase の `max_rounds`、`--rounds` は 1〜32。
  worker の run は Queued に戻して `resume_at`（続きの位置）と `resumed_at_ms` を書き、worker を起こし直す
  （slot の FIFO を通ってから `resume_at` から走る）。外部の run はその場で Running に戻し、lease を延ばす
- worker の pid が付くまでの猶予（5 秒）は `max(created_at, resumed_at)` から数える

## Data Model

`ChainSpec`（評価結果）: `id` / `label` / `description` / `slot` / `detached` / `phases[]` / `links[]`。
phase は `id` / `label` / `cmd`（argv。shell を通さない）/ `env` / `max_rounds`（1〜32、既定 1）/
`reborn_exit`（1〜255。この exit code で Reborn。0 は Done と区別できないので拒否）/ `on_done` / `on_failed`。
`links` は chain の id の配列（8 件まで）。どれも省略できて、省略時は従来の直線の動作と同じ。

```lua
return {
  id = "review", slot = "review",
  links = { "test" },                        -- Succeeded の後に起こす
  phases = {
    { id = "fix",    cmd = { "./fix.sh" },    max_rounds = 3, reborn_exit = 75, on_failed = "triage" },
    { id = "verify", cmd = { "./verify.sh" }, on_done = "exit" },
    { id = "triage", cmd = { "./triage.sh" }, on_done = "fix" },
  },
}
```

`VP_CHAIN_` で始まる env は定義側から書けない。worker が `VP_CHAIN_RUN_ID` / `VP_CHAIN_PHASE_INDEX` /
`VP_CHAIN_ROUND` / `VP_CHAIN_CEILING` / `VP_CHAIN_STATE_DIR` / `VP_CHAIN_BIN` を足す。

`ChainRun`（永続、version 1）: spec のスナップショット（phase の繋ぎ方・`links` も焼き込む）、`state`、時刻、
`worker_pid`、`launchd_label`、`log_path`、`notify_to`、`lease_until_ms`、`resume_at`、`resumed_at_ms`、`link_depth`、
航跡 `trace`（実際に通過した輪・周・結末のステップ列 `Vec<TraceStep>`、上限 `MAX_TRACE_STEPS = 512`）。
run id は `[A-Za-z0-9_-]{1,64}`（`valid_run_id`）。slot の lock ファイル名は `sanitize_slot`。

### 状態ファイル `runs/<run_id>.kdl`

1 run = 1 ファイル。形の正本は `vp_chains::run_kdl`（club-kdl の `Document` / `Node` で組み、club-kdl が書く・読む）。

```kdl
run (run-id)"0001797306312671-1a2b3c4d" chain=review slot=review version=1 link-depth=1 {
    label Review
    repo-root (path)"/Users/me/repos/vantage-point"
    (reborn)state "round ceiling reached (exit code 75)" phase=(phase-index)0 round=(round)3 ceiling=(round)3
    timestamps created=(epoch-ms)1797306312671 started=(epoch-ms)1797306312700 finished=(epoch-ms)1797306313000
    worker (pid)51234
    notify (wire-addr)"agent@vantage-point/lane"
    link test
    trace {
        (reborn)step phase=(phase-index)0
        (reborn)step phase=(phase-index)0 round=(round)2
        (reborn)step phase=(phase-index)0 round=(round)3
    }
    phase fix label=fix max-rounds=(round)3 reborn-exit=(exit-code)75 on-failed=triage {
        cmd ./fix.sh
    }
}
```

- 状態のバリアントは `state` ノードの型注釈（`(queued)` / `(running)` / `(reborn)` / `(succeeded)` / `(failed)` / `(cancelled)`）。無い・知らない注釈は `StoreError::Corrupt`
- `(running)state phase=… round=(round)2 ceiling=(round)3`。round / ceiling が 1 なら書かない（旧形式の `(running)state phase=1` は 1 周目・上限 1 として読む）
- `(reborn)state ["注記"] phase=… round=… ceiling=…` は 3 つとも必ず書く。`(failed)state` は `round=` を持てる
- `resume phase=… round=… ceiling=…`（Queued の run の続きの位置）、`link "<chain id>"`（1 件 1 ノード）、
  `trace { (entered|done|reborn|failed)step phase=… [round=…] }`（航跡が空なら `trace` ごと書かず、`round=1` は省略）、
  run の `link-depth=N`、timestamps の `resumed=`、phase の `max-rounds=` / `reborn-exit=` / `on-done=` / `on-failed=` は既定値なら書かない
- `trace` の無い旧 `.kdl` / `.json` は空の `trace` として読み、GUI 側は従来の位置ベース表示へフォールバックする。`trace` 直下の知らない子ノードも前方互換で読み飛ばす
- 値の型注釈（`(epoch-ms)` / `(path)` / `(pid)` / `(round)` など）は読む時は省略できる。付いていて名前が違えば `Corrupt`。round / ceiling / max-rounds の 0 も `Corrupt`
- `Option` の欄・空の `cmd` / `env`・`detached=#false` は書かない。知らないノードは読み飛ばす
- `env` は 1 組 1 ノードの引数形式（`env "KEY" "VALUE"`）。property 名にできない key も往復する
- club-kdl 0.17 の `Entry` には型注釈を付ける公開 API が無い。`run_kdl::typed` は club-kdl が書いた `key=(ty)value` を club-kdl に読ませて entry を得る。引用・エスケープは club-kdl のもの
- 旧形式 `runs/<run_id>.json` は読める（`.kdl` が無い時だけ）。`save` は `.kdl` を書いたあと同じ id の `.json` を消す
- CLI の `--json` 出力と MCP の応答は `ChainRun` の serde JSON。`running` は `round` / `ceiling` を持つ（旧 JSON の省略は 1）
- 形式の変更は一方通行。v0.109 までの版へ戻すと、`(reborn)state` の run だけが `Corrupt` として一覧から落ちる。
  それ以外の新しい欄（`resume` / `link` / `link-depth` / `round` / `ceiling` / phase の `max-rounds` などの繋ぎ方）は黙って読み飛ばされる。
  `resume` を持つ Queued の run は 1 つ目の phase から走り直し、2 周目以降の Running は周を失う

## Multi-Luau サンドボックス

定義の評価は呼び出しごとに VM を作って捨てる（`spec::compile_chain_spec`）。

- `Lua::new_with(StdLib::MATH)`。mlua は base を常に開く。`string` / `table` / `buffer` / `io` / `os` / `debug` は開かない（`string.find` や `table.sort` は interrupt を挟まずに長く走る）
- base から `require` / `load` / `loadstring` / `dofile` / `loadfile` / `getfenv` / `setfenv` / `print` / `collectgarbage` を消す
- `Lua::sandbox(true)` で環境を読み取り専用にする
- chunk は `ChunkMode::Text`（bytecode は Luau が検証しない）
- メモリ `MAX_MEMORY_BYTES`（2 MiB）、interrupt `MAX_STEPS`（25000）、壁時計 `MAX_WALL`（200 ms）
- 予算が一度切れたら以後の interrupt はすべて失敗する。`pcall` が 1 回握っても次の interrupt で止まる
- script は 64 KiB まで。戻り値は table か `function(ctx) -> table`。`ctx` は読み取り専用（`repo_root_name` / `os`）
- table の読みは rawget だけ（metamethod を走らせない）。整数の欄は Luau の number（f64）を整数値か確かめて読む

型検査は rustc、メモリ上限は mlua、ファイルロックは OS の flock、plist の XML 化は `plutil` に委譲する。自前の正規表現リンターや XML エスケープは持たない。

## worker・slot FIFO・lease・links

置き場は `VP_CHAIN_STATE_DIR`（絶対 path）か `<vp_state_dir>/chains`。

- 書き換えは `locks/<run_id>.lock` の排他 flock の中で読み、`runs/.<run_id>.kdl.tmp-<pid>` に書いて `sync_all` のあと rename する
- 同じ slot の worker run は `slots/<sanitize(slot)>.lock` と、より古いか既に Running の run がいる間は待って、1 本ずつ進む。一時停止した run は slot を返す
- worker は輪を回すたびに `Running{p, round, ceiling}` を書き、子の exit を `Outcome` にして `Topology::step` に渡す（exit 0 = Done、`reborn_exit` = Reborn、それ以外・spawn 失敗・signal = Failed）
- 1 回の worker が回す輪は `MAX_TOTAL_STEPS`（256）まで。超えたら Failed（`on_done` / `on_failed` のループの暴走止め）
- Succeeded で終わったら `links` を同じ repo の定義から探して順に enqueue する（宛先 `notify_to` を引き継ぐ）。無い id はログに警告を残して飛ばし、親の Succeeded は変えない。`link_depth` が `MAX_LINK_DEPTH`（8）に届いた run は起こさない（A → B → A の循環止め）
- pid がまだ無い Queued は `WORKER_PID_GRACE_MS`（5 秒）のあいだ回収しない
- `lease_until_ms` がある run（`begin` / `step` / `reborn`）は、その時刻より前は worker が居なくても回収しない。`now_ms >= lease_until_ms` で `external driver lease expired` にする
- `step` / `reborn` / `fail` / `resume` の次状態は lock の中の run から計算する
- `begin` の phase id は表示名から作り、被ったら接尾辞を足して一意にする。`--max-rounds` は全 phase に効く
- 止まった遷移（active → active でない: 終状態か一時停止）だけが `notify_to` へ `vp chain notify` を起こす。判定は lock の中、起動は lock を放したあと。resume して再び止まれば、新しい停止としてもう一度知らせる
- 生存確認は観測と判定を分ける。pid が生きていれば launchd は見ない。観測できないものは死んだと決めつけない。Windows の `OpenProcess` が `ERROR_ACCESS_DENIED` のときは生きている。居ない process の `ERROR_INVALID_PARAMETER` だけを死んでいるとする
- 履歴保持と自動 GC（`ChainStore::prune_default_history`）: `(repo_root, chain_id)` ごとに、終了済み（`is_settled()`: `Succeeded` / `Failed` / `Cancelled`）の run は **直近 7 日間（`CHAIN_HISTORY_TTL_MS`）以内 かつ 新しい順に最大 4 件（`MAX_HISTORY_PER_CHAIN = 4`）** だけを保持し、5 件目以降または 7 日超の終了済み run（`.kdl` / 旧 `.json`）・既定ログ・lock・detached 退避物（および対応する run ファイルを持たない孤立退避物）を worker 終了時と GUI 再読込時に掃除する。`Queued` / `Running` / `Reborn`（一時停止）は経過時間や件数にかかわらず絶対に削除しない

## detached — launchd の job としての worker（macOS）

`detached = true` の chain の worker は、呼び出し元（GUI / CLI / lane の Agent）から切り離す。macOS では
`vp_chains::detached` が launchd の job にする（`app:swap:detached` が `.app` と daemon を差し替えても道連れにならない）。

1. 起こすたびに変わる tag（初回は run id、resume 後は `<run_id>.<resumed_at_ms>`）を決め、label を `club.chronista.vantage-point.chain.<tag>` にする。前の job の後始末が、resume で起こし直した job の退避物を消さないため
2. 実行中の `vp` を `<chains>/bin/vp-<tag>` に退避する（`0755`）
3. `<chains>/launchd/<label>.plist` を JSON で書く（`RunAtLoad` / `KeepAlive = false` / `AbandonProcessGroup` / `WorkingDirectory = repo_root` / stdout・stderr = `logs/<run_id>.log`）
4. `ProgramArguments` は `/usr/bin/env -i HOME= USER= PATH=<既定> [TMPDIR= VP_PROFILE= VP_SWAP_RESTART_DAEMON=] VP_CHAIN_STATE_DIR= VP_CHAIN_LAUNCHD_LABEL= /bin/zsh -lc 'exec "$0" chain __worker --run-id "$1"' <退避した vp> <run_id>`。
   lane の識別子（`VP_LANE` / `VP_SESSION_KEY` / `VP_REPO` …）は持ち込まない。path と run id は位置引数で渡し、shell の文字列に埋め込まない。
   worker は phase の子からも `VP_PROFILE` / `VP_SWAP_RESTART_DAEMON` 以外の `VP_*` を外す（login shell が足し直しても渡さない）
5. `run.launchd_label` を保存してから、`plutil -convert xml1` で XML にし、`launchctl bootstrap gui/<uid>` で起こす。登録に失敗したら退避物を消して run を Failed にする
6. worker は全 phase を進め、抜ける時（成功・失敗・一時停止のどれでも）に自分の label の退避 binary と plist を消し、最後に自分の job を `launchctl bootout` する（自分も終わりうるので、それより後に何もしない）。
   片付けるのは `VP_CHAIN_LAUNCHD_LABEL` の tag がその run のもの（`<run_id>` か `<run_id>.<n>`）の時だけ。
   worker が起こす links の worker からはこの env を外す（親の job を片付けさせない）
7. worker が起きずに終わった job（`exec` の失敗・強制終了など）の退避 binary と plist は、その run を `clear` した時に消す。
   launchd の登録（終わった job）は残りうるが、label は起こすたびに変わるので次の登録と衝突しない

自分が退避 binary かどうかは「`<chains>/bin/vp-<tag>` で tag が label にできる形」で判定する（`detached::is_staged_binary`）。
`bin` の中の `vp-` で始まる別の binary（`~/.cargo/bin/vp-app` など）を worker に選ばない。

起こし方は `WorkerLauncher` trait（`spawn_process` / `uses_launchd` / `worker_binary` / `launch_env` / `bootstrap` / `bootout`）で差し替えられる。
単体テストは記録するだけの launcher を使い、実機の `launchctl` を叩かない。非 macOS の detached は通常の隔離 worker で走る。

走っている detached の run は cancel を断る（`app:swap:detached` を途中で止めると `/Applications` が欠けうる）。待っている・一時停止中なら止められる。

## `vp chain` / MCP / `--notify`

CLI と MCP の action は同じ語彙: `list` / `init` / `check` / `run` / `status` / `logs` / `resume` / `cancel` / `clear` / `begin` / `step` / `reborn` / `finish` / `fail`。
`check` は sandbox で検証するだけで走らせない。`run` は enqueue してすぐ戻る。`__worker`（hidden、旧名 `worker` も受ける）は worker の本体。
`--notify`（または `notify_to`）は止まった時の wire を `agent@<repo>[/<lane>]` へ送る。`VP_REPO` / `VP_LANE` から宛先を組むとき、`lead` / `root` / `main` / `conductor` は repo 宛（lane セグメントなし）にする。
body は `category: command`、`kind: event`、`source: vp-chain`。command なので受け手が ack するまで再掲される。

## R-Peek Chains と Bottom Edge

- **3 段の縦構成（上から `Chains` → `Activities` → `Log`）**:
  1. 最上段 **`Chains`**（常時最上部固定 — `Activities` の増減で `Run` ボタンが上下に動かない）: 1 枚の外枠コンテナの中に各 Chain 行を隙間 `0px` + 1px ヘアライン境界で縦積みし、トポロジ紋章（通常輪 `○`・螺旋輪 `◎`・出航 `⇢ <link>` を繋いだ `◎─○` / `○─○─◎─○ ⇢`）と直近結果トグルピル（`▸ ✓ 3m` / `▾ ✕ 2h`）を並べる
  2. 中段 **`Activities`**: `Running` / `Queued` / `Reborn`（一時停止）/ 未確認の `Failed` / 完了から短い余韻窓（`AUTO_RETIRE_SUCCESS_WINDOW_MS = 2.5s`）以内の `Succeeded` のみを表示する。`Activities` 見出しと件数は 0 件時も常時表示し、0 件時はカード枠を出さず控えめな 1 行 `No Activity...` を出す。余韻を過ぎた `Succeeded` と `Cancelled` は自動退場し、`Failed` は `Dismiss` で直近履歴ログを消さずに `Activities` から畳める
  3. 最下段 **`Log`**: いずれかの Chain（または Run カードの `Log`）を選択中のみ表示。見出し `Log · <Chain Label>` + `✕` 閉じるボタンの下に、直近 7 日間・最大 4 件（`MAX_HISTORY_PER_CHAIN = 4`）の 1 行履歴切替タブ（`✓ 3m (48s)` / `✕ 2h (19s)`）と選択中 Run のログ本文を出す
- **正直な航跡（Voyage Trace）**: `run.trace` がある run では、実際に `Done` で抜けた輪と実際に通過した順方向リンク（実線）だけを点灯させる。`on_done` / `on_failed` でスキップされた未通過のリカバリ輪は `Done` に化けず静かな地のまま残る（`trace` の無い旧 run だけ位置ベースにフォールバック）
- **`B-2` 螺旋ノード造形**: 周回を持つ輪（`max_rounds > 1` / `reborn_exit` あり）は中心ソリッドドット＋外側同心軌道リング（実線二重輪）と右肩マイクロ数値ピル（走行・一時停止中は `2/3`、完了後は `×2`）で描く。走行中は外輪を `vp-rhythm` 位相の光のアークが Orbit 周回し、一時停止は warning 色の実線二重輪で静止する
- **帰還ルート（点線は差し戻し専用）**: `to < from` の後方エッジは基板配線風の `r = 3px` 微ラウンド直角ターン直交点線ルーティング（`┘←└`）＋着側ノード真下への上向き矢頭 `▲` で描く。未通過の間は控えめなグレー点線、その run で一度でも通過したらオレンジ（warning）点線に点灯して完了まで航跡を維持する
- **`Reborn` 確認門と `OneWay` 出航バトン**: 一時停止カードでは内部の `round ceiling reached (exit code 75)` を `確認待ち（Resume で続行）` に整え（カスタム注記があればそれを表示）、直近ログ末尾数行をインラインプレビューしてその場で `Resume` / `Cancel` を判断できるようにする。`links` を持つ run にはトラック右端に `⇢ <link>` の出航バトンを添える
- 終わったノードとヘアラインバーの fill は Settle（`gravity = -1`、0.42 秒）。2 周目以降の Running は同じ輪に居続けるので、手前の輪の Settle を起こさない
- `reduced_motion` のときトラックもバーも `request_animation_frame` を呼ばない。Idle と一時停止も RAF を呼ばない
- 1 秒 tick はタブが開いているとき、active な run があるとき、止まってから余韻窓のあいだだけ。RAF とは別
- R-Rail の Chains 見出しの 1 行表示は実行中・待機中・再開待ち（`ActiveBreakdown`）を分けて出し、Bottom Edge は active な run → 一時停止（`↻ … · Resume 待ち`）→ 約 20 秒の成功 → 見ていない失敗の順で出してクリックで Chains タブ（失敗時は該当ログ選択付き）を開く

## 発見と `vp tidy`

定義は次だけ。mise task は一覧に入れない。

| 出どころ | 場所 | 優先 |
|---|---|---|
| manifest | `.vp.kdl` の `chain "<repo 相対>.luau"` | ローカルに同じ id があれば落とす |
| local | `.vp/chains/*.luau`、`.vp/tasks/*.luau`（各 64 件、path 順） | 同じ id はこちら |

path は `validate_relative_path`（空・絶対・`..`・drive prefix を字面で拒否）のあと `resolve_jailed`（canonicalize した実体が repo の中か）。壊れた定義は捨てず `Broken` として CLI / R-Peek に出す。
`.vp/chains` と `.vp/tasks` は `.vp/` に置いてよい（[design 96](96-repo-tidy.md)）。`vp tidy` はこれらを規約外として退避しない。

### VP 本体の標準 Chains（`.vp.kdl`）

VP 本体の `.vp.kdl` は次の 11 本を順に登録する（`crates/vp-chains/tests/standard_chains.rs` で全定義の評価と `Topology::from_phases` を検査する）:

| id | 定義 | slot | 役割 |
|---|---|---|---|
| `check` | `scripts/chains/check.luau` | `cargo-build` | `app:bundle` → `mise run check` |
| `test` | `scripts/chains/test.luau` | `cargo-build` | `app:bundle` → `mise run test` |
| `ship:gate` | `scripts/chains/ship-gate.luau` | `cargo-build` | `cargo fmt --check` → `app:bundle` → `check` → `clippy -D warnings` → `test` → `claims` → `flow classify` |
| `security:preflight` | `scripts/chains/security-preflight.luau` | `cargo-build` | `cargo audit` → workspace crate の版整合・submodule 同期・`vp chain check` |
| `sync` | `scripts/chains/sync.luau` | `git-sync` | `origin/nightly` の fetch → clean な `nightly` のみ `--ff-only`（clean なら submodule も同期）→ 全 worktree の ahead/behind 一覧 |
| `tidy` | `scripts/chains/tidy.luau` | `repo-tidy` | `vp tidy` の dry-run で回収対象があれば `reborn_exit = 75` で一時停止し、Resume 承認後に `--apply` |
| `dev:gc` | `scripts/chains/dev-gc.luau` | `cargo-build` | `VP_GC_DRY=1 mise run dev:gc` で削除対象があれば `reborn_exit = 75` で一時停止し、Resume 承認後に本回収 |
| `plugins:update` | `scripts/chains/plugins-update.luau` | `plugins-update` | `chronista-plugins`（`chronista-style` / `vantage-point` / `creo-memories` / `team-bucciarati`）を Claude（user scope に入っているものだけ `claude plugin update --scope user`）→ Antigravity（`agy plugin import claude --force`）→ Codex（`codex plugin marketplace upgrade` + `plugin add`。`grok` があれば `marketplace upgrade` を best-effort で試し、失敗は警告のみ）の順に更新し、3 箇所の版数を横並びで報告。各 CLI が PATH に無ければ Phase ごと skip |
| `app:swap:detached` | `scripts/chains/app-swap.luau` | `app-swap` | GUI のみ差し替え（`detached = true`、4 段） |
| `app:swap:full` | `scripts/chains/app-swap-full.luau` | `app-swap` | 各段に `VP_SWAP_RESTART_DAEMON=1` を渡し、予告後に GUI と daemon を差し替え（`detached = true`、4 段） |
| `session:title` | `scripts/chains/session-title.luau` | `session:title` | 歩荷くんの頭脳（既定はローカル SLM）による 3 段母語セッション命名（`Collect Context` → `Generate Title (JA)` → `Apply Title`、[design 99](99-vp-bokka.md)） |

`tidy` と `dev:gc` の 1 段目（`max_rounds = 1, reborn_exit = 75`）は、`VP_CHAIN_ROUND == "1"` で回収対象が 0 件ならそのまま 0 で抜けて 2 段目も skip し、1 件以上なら exit `75` で `Reborn`（`↻ Resume 待ち`）に入って slot を手放す。Resume 後の `VP_CHAIN_ROUND >= 2` で `<VP_CHAIN_STATE_DIR>/approved/` にその `run_id` の承認印を置いて 0 で抜け、2 段目が印を消費して本実行する（未承認のまま 2 段目が誤実行されないようにする）。

## `vp chain init` — 定番 Chains を他の repo へ横展開する

VP 本体の標準 Chains（上の 9 本のうち汎用の 5 本: `check` / `test` / `ship:gate` / `sync` / `tidy`）の雛形を、
`creo-ui` / `dark-night` / `fleetstage` / `ladyland` など別の repo へ 1 コマンドで置く。実装は `vp_chains::init`
（計算 = 構成の検出・計画・Luau の描画・`.vp.kdl` への追記文、動作 = repo の読み取りと書き出し）。CLI と MCP `chain` の `init` action が同じ `perform` を呼ぶ。

```bash
vp chain init [--preset auto|rust|node|minimal] [--dir scripts/chains|.vp/chains] [--dry-run] [--force] [--json]
```

**構成の検出**（`gather_facts` → `resolve_preset`。`--preset` の明示は検出に勝つ）:

| 事実 | 見るもの |
|---|---|
| Rust | `Cargo.toml` |
| Node / Bun | `package.json`（`scripts` のキー）、`bun.lock` / `bun.lockb` があれば `bun`、無ければ `npm` |
| mise | `mise.toml` / `.mise.toml` の `[tasks.*]` 見出し行と `.mise/tasks/**`（階層は `:` 連結）。`mise.toml` の全文解析はしない |

`auto` は Rust（`Cargo.toml`）→ Node（`package.json`）→ minimal の順。同じ入力は同じ計画になる（決定論）。

**生成する Chains**（作れないものは作らない）:

| id | 中身 | slot |
|---|---|---|
| `check` | mise に `check` task があれば `mise run check`。無ければ Rust は `cargo fmt --check` → `clippy -D warnings`、Node は存在する `typecheck` / `lint` script | Rust `cargo-build` / Node `node-build` / 他 `build` |
| `test` | mise に `test` task があれば `mise run test`。無ければ Rust は `cargo test --workspace`、Node は `test` script があれば | 同上 |
| `ship:gate` | `check` の phase → `test` の phase → `vp flow classify`（check / test のどちらかがあれば） | 同上 |
| `sync` | `git fetch origin --prune` → `git worktree list`（読むだけ） | `git-sync` |
| `tidy` | `vp tidy` の dry-run で回収対象があれば `reborn_exit = 75`（`max_rounds = 1`）で `Reborn` 一時停止 → Resume 承認後に `--apply` | `repo-tidy` |

`tidy` の補助は `<dir>/tidy-steps.rb`（VP 本体の `steps.rb` の tidy 部分を縮めたもの。要約の整形は省き `vp tidy --json` をそのまま log に出す。`templates/tidy-steps.rb` を埋め込む）。
scan が 75 で止まり、Resume 後の 2 周目が承認印（`<VP_CHAIN_STATE_DIR>/approved/tidy-<run_id>`）を置き、apply が印を消費して初めて `--apply` を実行する。run の中で印が無ければ apply は何もしない（run id が無い手動実行は直接 apply する。VP 本体の `steps.rb` と同じ）。

**書き出しの安全**:

- 出力先は repo 相対の directory のみ（空・絶対・`..`・`.luau` / `.rb` で終わる名前（大文字小文字を問わない）・英数字と `. / _ -` 以外・空や `.` の部分・`-` で始まる部分（ruby の option になる）・`.vp/chains` と `.vp/tasks` 以外の `.vp/` を拒否）。既存の祖先が symlink（壊れた symlink を含む）で repo の外へ出ているか通常のファイルであれば、`--dry-run` でも書く前に拒否する
- 書き出す前に、全 `.luau` を `compile_chain_spec` と `Topology::from_phases` に通す。通らなければ 1 byte も書かずにエラー（生成側のバグを実行時ではなく生成時に落とす）
- 既存のファイルは、中身が同じなら `unchanged`、違えば `--force` が無い限り `skipped_exists`（利用者のカスタマイズを守る）。`--force` で `updated`
- `--dry-run` は何も書かず、作る・更新するファイル・`.vp.kdl` の追記・Chain ID を同じ形で報告する
- `<dir>` が `.vp/chains` / `.vp/tasks` のときは discover が自動で拾うので `.vp.kdl` を触らない。それ以外は `.vp.kdl` の**末尾に未登録の `chain "<path>"` だけ**を追記する。既存の `name` / `icon` / `creo { atlas }` / コメント / 既存の `chain` は 1 byte も変えない（`parse_manifest` で登録済みを判定し、保存は一時ファイル → rename）。`.vp.kdl` 自体が通常ファイルではない（symlink 等）・上限（`MAX_MANIFEST_BYTES`）を超える・壊れている（KDL として読めない・不正な `chain` node がある）場合は何も書かずにエラー。登録済みの照合と `manifest.added` の算出は `./` や重複スラッシュを正規化した同一計算で行う。一時ファイルは `.luau` / `.rb` を書く前に `create_new` で確保し、置かれた symlink 越しに repo の外へ書かない。run の状態ファイルと違い、ここだけは club-kdl で再構築せず文字列の追記にしている（再構築するとコメントと並びを失うため。追記する path は検査済みの文字だけ）

終了の報告（`--json`）: `dry_run` / `preset` / `dir` / `chains`（id の列）/ `files[]`（`path` / `kind: chain|helper` / `action: created|updated|skipped_exists|unchanged`）/ `manifest`（`path` / `action` / `added[]`、`.vp/chains` / `.vp/tasks` のときは `null`）。

## やってはいけない / 踏んだ地雷

- `.mise/tasks` を chain 一覧へ自動で入れない。ユーザー裁定は「明示した `.luau` だけ」
- 並列の分岐・合流（DAG）を足さない。輪は 1 本ずつ回る。ループは `on_done` / `on_failed` と `max_rounds` で書き、総数は `MAX_TOTAL_STEPS` で止める
- 周の上限を輪の静的な `max_rounds` と比べない。`cursor.ceiling` と比べる（resume で延ばした輪が即座に止まり直す）
- `string` / `table` / `buffer` を sandbox に戻さない。interrupt の届かない一本の C 呼び出しになる
- bytecode を `ChunkMode` の自動判定に任せない
- `[target.'cfg(...)'.dependencies]` を `Cargo.toml` の途中に置かない。後続の無ヘッダの依存が Windows CI でその target に吸われる。`vp-chains` は `nostos` を含めて `[dependencies]` に置き、target 節をファイル末尾に置く
- `step` / `reborn` / `resume` の次状態を flock の外で確定しない
- 状態ファイル（KDL）や plist を手書きの文字列組み立てで作らない。KDL は club-kdl、plist は JSON → `plutil`
- launchd の label を run id だけにしない（resume で起こし直した job の退避物を、前の job の後始末が消す）
- `OpenProcess` の失敗を一律「死」にしない
- Settle の端点を lerp の丸めに任せない
- sub lane から `app:swap`（daemon 再起動を含む本番差し替え）を打たない。detached の進行を見るのは state dir の run を読む側
