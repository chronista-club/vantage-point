# 83. lane からの detached swap

> **Status**: Draft — 本番の通し確認待ち
> **Related**: `mem_1Cg5ZMy8oPgcvmM1oq8X5W`, `mem_1CgDrXvGhTr9k3kqbV4M2N`, `mem_1Ci2rXQyxyEYBV4rpEZqZx`（Chains への統合）
> **対象**: `.mise/tasks/app/swap-detached`, `.mise/tasks/app/swap`, `scripts/chains/app-swap.luau`, `crates/vp-chains/src/detached.rs`, `crates/vp-chains/src/worker.rs`, `crates/vantage-point/src/commands/app.rs`, `crates/vantage-point/src/commands/app_launch.rs`

lane の session は daemon の子なので、再起動を自分で最後まで実行できない。swap を Chains の `detached` な chain
（`scripts/chains/app-swap.luau`、id `app:swap:detached`）として起こし、macOS では Chains の worker 自身を
一回きりの launchd job にする。受付側は即 return する。

2026-12-15 まで受付と実行を担っていた `scripts/mise/swap_detached.rb`（と hidden の `vp chain swap-*`）は廃止した。
受付・直列化・進み具合・完了通知・後始末は `vp-chains` の detached worker（[design 98](98-rrail-chains-luau-fsm.md) の「detached」）が持つ。

## 実行

```sh
mise run app:swap:detached
VP_SWAP_RESTART_DAEMON=1 mise run app:swap:detached
```

`app:swap:detached` は file task `app:swap-detached` の alias。plugin の guard が許可するのは上記二つの完全一致だけ。shell の連結・追記は許可しない。
task は `vp chain run app:swap:detached`（`VP_REPO` があれば `--notify` を付けて起動元 lane へ知らせる）を呼ぶだけの数行の shell。
使う `vp` は `VP_BIN` で差し替えられる（既定は PATH の `vp`）。R-Peek の Chains タブの ▶ Run も同じ chain を起こす。

## 4 段

`app-swap.luau` の 4 phase はそれぞれ `mise run app:swap -- --phase <id>`。`.mise/tasks/app/swap` は引数なしなら 4 段を通しで、`--phase` なら 1 段だけ走る（macOS。Windows は通しのみ）。
引数なしの通しは以前の `app:swap` と同じ順で、先頭に `preflight` の確認（version / commit のログ、`ditto` / `codesign` の存在）が加わった。再起動の予告は以前と同じく Chains の run の中（`VP_CHAIN_RUN_ID` がある時。実際に呼ぶのは detached の swap の chain だけ）で、手で打った `app:swap` は予告しない。

| id | 表示 | 中身 |
|---|---|---|
| `preflight` | Preflight | version / commit をログに残し、`ditto` / `codesign` を確かめる。何も止めない |
| `build` | Build & Sign | `VP_RELEASE_DRY=1 mise run release:mac`（組立経路を release と共有） |
| `swap` | Stop & Swap | （Chains の中で `VP_SWAP_RESTART_DAEMON=1` なら全 lane へ 30 秒前の予告）→ GUI を止める → `ditto` で差し替え → `codesign --verify` →（daemon を `launchctl kickstart -k` で載せ替え） |
| `launch` | Launch & Ready | 差し替えた bundle の `vp app start` で起こし、`app.kdl.log` の ready を待つ |

- 予告は既存 CLI `vp repos list` で稼働 repo を列挙し、それぞれの cwd で `vp lane ls --detail` を読み、全 lane へ wire event を送ってから 30 秒待つ。
  event なのは、`command` にすると待機中 lane を強制起床させ、daemon 再起動で delivery 台帳がリセットされた後に未 ack の予告が全 lane へ重複再掲示されるため。
  列挙や配信が失敗したら GUI も止めない（`swap` の段の失敗）
- `swap` の段で GUI を止めた後に失敗したら、bundle の `vp app start`（無ければ `open`）で GUI を戻し、元のエラーで段を失敗にする。`launch` の段の起動失敗も `open` で戻す
- daemon / app の readiness の timeout は、Chains の worker の中（`VP_CHAIN_RUN_ID` がある）では失敗にする。手で打った `app:swap` は従来どおり警告で続ける
- どの段で止まったか・経過・ログは Chains の run（`<chains>/runs/<run_id>.kdl`、ログは `<chains>/logs/<run_id>.log`）に残る。完了・失敗は `--notify` の宛先へ `vp chain notify` が wire で知らせる（version / commit は `preflight` の段のログ行）

## launchd の job

detached worker の起こし方は [design 98](98-rrail-chains-luau-fsm.md) の「detached」が正本。swap に効くところ:

- 実行中の `vp` を `<chains>/bin/vp-<tag>` に退避してから job にする。`swap` の段が `/Applications/VantagePoint.app/Contents/MacOS/vp` を消しても worker は動き続ける
- plist は `RunAtLoad = true`、`KeepAlive = false`、`AbandonProcessGroup = true`。launchd の環境を `env -i` で捨て、`TMPDIR` を保持して login shell から PATH を構成する。lane identity は持ち込まず、`VP_PROFILE` と `VP_SWAP_RESTART_DAEMON` だけを引き継ぐ（アプリの差し替え先と daemon の選び方は既存 swap に従う。profile を指定しても別の .app を作る機能ではない）
- worker は daemon の子でも GUI の子でもないので、`swap` の段の daemon 再起動でも GUI の停止でも落ちない
- worker は抜ける時に退避 binary と plist を消し、最後に自分の job を bootout する

macOS の `vp app start` は、選んだ実行ファイルが `.app/Contents/MacOS/` 内なら symlink を解決し、`open -a <bundle> --stdout <log> --stderr <log>` で LaunchServices に起動を頼む。親の job の QoS clamp を GUI へ継承させないためで、job の ProcessType は変えない。stdout/stderr は `app.stdout.log` へ追記し、環境（`VP_DAEMON_LOG_FILE`、`VP_PROFILE`、`XDG_*` 等）を保持する。`open` の非 0 はエラーとし、直接 spawn へ戻さない。受付成功は GUI ready の証拠ではなく、既存の `app.kdl.log` の ready 判定を続ける。bundle 外の開発用 `VP_APP_BIN` と他 OS は従来の直接 spawn を維持する。

## 復旧と境界

- 受付成功はジョブ完了ではない。Chains の run（R-Peek / `vp chain status`）と wire 通知で判断する
- 二重受付は拒否せず、slot `app-swap` の FIFO で後ろに並ぶ（前の swap が終わってから走る）。走っている swap は cancel を断る（途中で止めると `/Applications` が欠けうる）。待っている swap は cancel できる
- job が worker の起動前に死んだ（退避 binary が無い等）run は、launchd の job の生死を見て幽霊として Failed にする。その job の plist と退避 binary は、run を `clear` した時に消す
- 既存の直接 `app:swap` は Chains を通らない。detached の swap と同時実行しない
- 実行中は対象 worktree を変更・削除しない。`preflight` の段がログに残す commit は開始時の source HEAD
- 本番の daemon 再起動を含む通し確認は merge 後、lead が mako の合図で実施する

## 検証

- `cargo test -p vp-chains`: launchd の計画（`env -i`・lane の識別子を持ち込まない・位置引数・plist の欄）、記録するだけの launcher での退避・登録・失敗時の後始末・worker の bootout（実機の `launchctl` は叩かない）
- `ruby scripts/mise/tests/swap_phase_test.rb`（`mise run test` に入っている）: `--phase` の解釈、luau の phase と id の並びの一致、通しの順序、予告の重複宛先と 30 秒、予告の失敗で何も止めないこと、手で打った swap は予告しないこと、止めた後の失敗で GUI を戻すこと、daemon / app の readiness の timeout が Chains の中でだけ失敗になること。
  `vp repos list` の表示から稼働 repo の lane を読む `lane_addresses`（旧 `swap_detached_test.rb` の検査を移した）。
  task の定義だけを読み、`/Applications` の差し替え・GUI の起動・daemon の再起動は「呼ばれたら例外」で塞いでから差し替える
- 実機の launchd の通し（job が起きる・4 段・bootout・通知）と実際の swap / daemon 再起動の証拠は分ける

## Status log

- 2026-10-17: detached 受付と既存 swap 接続を追加。dummy と配信を確認。本番 swap は未実行。
- 2026-10-21: `vp app start` の bundle 起動を LaunchServices に変更（`mem_1CgDrXvGhTr9k3kqbV4M2N`）。コマンド構築の単体テストと一時アプリのログ追記・環境継承 probe を用意。本番 swap 後の GUI QoS は lead が `~/.local/state/vp/tools/qos_probe.py app=<vp-app pid>` で測り、user_interactive が中心になることを確認する。
- 2026-12-02: 再起動 30 秒前予告の wire category を `command` から `event` に変更（`mem_1ChaZwAzw6CGZXbst9Z3RK`）。待機中 lane の不要なターン強制起床と、daemon 再起動後の未 ack 再掲示（重複通知）を防ぐ。
- 2026-12-15: `swap_detached.rb` を廃止し、Chains の detached worker（launchd）+ `app-swap.luau` の 4 段に統合（`mem_1Ci2rXQyxyEYBV4rpEZqZx`）。受付 lock は slot FIFO に、`.result` と完了通知は Chains の run と `--notify` に置き換えた。実機の launchd での通しは未実施。
