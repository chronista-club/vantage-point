# 83. lane からの detached swap

> **Status**: Draft — 本番の通し確認待ち
> **Related**: `mem_1Cg5ZMy8oPgcvmM1oq8X5W`, `mem_1CgDrXvGhTr9k3kqbV4M2N`
> **対象**: `.mise/tasks/app/swap-detached`, `.mise/tasks/app/swap`, `scripts/mise/swap_detached.rb`, `crates/vantage-point/src/commands/app.rs`, `crates/vantage-point/src/commands/app_launch.rs`

lane の session は daemon の子なので、再起動を自分で最後まで実行できない。macOS の GUI domain に一回きりの launchd job を登録し、受付側は即 return する。

## 実行

```sh
mise run app:swap:detached
VP_SWAP_RESTART_DAEMON=1 mise run app:swap:detached
```

`app:swap:detached` は file task `app:swap-detached` の alias。plugin の guard が許可するのは上記二つの完全一致だけ。shell の連結・追記は許可しない。

受付時に `~/.local/state/vp/swap/active.lock` に所有 job の label を保存する。受付処理は flock で直列化し、worker と子コマンドにも別の flock を保持させる。子コマンドが生存中なら stale 回収を拒否する。実行中・状態不明の二重受付は拒否する。`XDG_STATE_HOME` があればログの基底に使う。日時と乱数で名前を付けた JSON・plist・log を残す。plist は RunAtLoad=true、KeepAlive=false、AbandonProcessGroup=true。終了結果を `.json.result` に保存し、lock を解放してから自身を bootout する。

launchd の環境を `env -i` で捨て、`TMPDIR` は保持して login shell から PATH を構成する。lane identity は環境として継承せず、JSON に wire の宛先だけを保持する。再起動フラグと `VP_PROFILE` は引き継ぎ、既存 swap に渡す。アプリの差し替え先と daemon の選び方は既存 swap に従う（profile を指定しても別の .app を作る機能ではない）。

GUI 起動（通常・復旧の `vp app start` と `open` fallback）は `close_others: true` で worker.lock の fd を渡さず、build・差し替え・daemon 再起動の子コマンドには従来どおり継承させる。

macOS の `vp app start` は、選んだ実行ファイルが `.app/Contents/MacOS/` 内なら symlink を解決し、`open -a <bundle> --stdout <log> --stderr <log>` で LaunchServices に起動を頼む。親の job の QoS clamp を GUI へ継承させないためで、job の ProcessType は変えない。stdout/stderr は `app.stdout.log` へ追記し、環境（`VP_DAEMON_LOG_FILE`、`VP_PROFILE`、`XDG_*` 等）を保持する。`open` の非 0 はエラーとし、直接 spawn へ戻さない。受付成功は GUI ready の証拠ではなく、既存の `app.kdl.log` の ready 判定を続ける。bundle 外の開発用 `VP_APP_BIN` と他 OS は従来の直接 spawn を維持する。

実行側は既存 `mise run app:swap` を呼ぶ。build・署名の後、GUI 停止・差し替えの前に既存 CLI `vp repos list` で稼働 repo を列挙し、それぞれの cwd で `vp lane ls --detail` を読む。全 lane へ wire event（非割り込み FYI — `command` にすると 30 秒後に落とす待機中 lane を強制起床させ、さらに daemon 再起動で delivery 台帳がリセットされた後に未 ack の過去予告が全 lane へ重複再掲示されるため `event` とする）を送り、配信要求が全件成功してから30秒待つ。列挙や配信が失敗したら GUI 停止も差し替えも行わない。稼働 repo が0件なら配信先は空とする。CLI の表示形式が変わり稼働 repo を列挙できなくなった場合も失敗として止まる。

完了・失敗、対象 version / commit、ログの場所を起動元 lane へ送る。daemon / webview readiness の timeout は detached 経路では失敗にする。通知が失敗しても結果保存を試み、結果保存や lock 解放が失敗しても bootout を試みる。GUI 停止後に例外が出た場合は bundle の app start（CLI が無ければ open）を再試行し、元のエラーは失敗として返す。

## 復旧と境界

- 受付成功はジョブ完了ではない。log と `.result` または wire 通知で判断する。
- worker 起動前の shell エラー・強制終了で lock が残った場合、次回受付が所有 label を `launchctl print` で確認する。不在または終了記録のある停止済み job のみ回収する。停止済み job は先に bootout する。実行中・判別不能・所有情報が無い旧 lock は拒否し、手動確認を求める。
- 既存の直接 `app:swap` はこの受付 lock を使わない。同時実行しない。
- 実行中は対象 worktree を変更・削除しない。通知の commit は開始時の source HEAD。
- 本番の daemon 再起動を含む通し確認は merge 後、lead が mako の合図で実施する。

## 検証

`ruby scripts/mise/tests/swap_detached_test.rb` で一回きりの設定・環境・lock・登録失敗・予告順序を検査する。実機の launchd では無害な dummy を登録し、即 return、ログ、lock 解放、PATH、Developer ID 署名、完了通知を確認する。実際の swap / daemon 再起動の証拠とは分ける。

## Status log

- 2026-10-17: detached 受付と既存 swap 接続を追加。dummy と配信を確認。本番 swap は未実行。
- 2026-10-21: `vp app start` の bundle 起動を LaunchServices に変更（`mem_1CgDrXvGhTr9k3kqbV4M2N`）。コマンド構築の単体テストと一時アプリのログ追記・環境継承 probe を用意。本番 swap 後の GUI QoS は lead が `~/.local/state/vp/tools/qos_probe.py app=<vp-app pid>` で測り、user_interactive が中心になることを確認する。
- 2026-12-02: 再起動 30 秒前予告の wire category を `command` から `event` に変更（`mem_1ChaZwAzw6CGZXbst9Z3RK`）。待機中 lane の不要なターン強制起床と、daemon 再起動後の未 ack 再掲示（重複通知）を防ぐ。完了報告（起動元 `job['to']` 宛て単発）は従来どおり `command`。
