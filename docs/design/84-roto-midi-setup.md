# 84. ROTO MIDI モード連携 — pin から「VP」setup を作る

Status: VP 側を実装。SETUP 09 の書き込みは実機で成功（§制約と実機確認）。LED（§LED、needs-you を赤で示す）は実機で赤の点灯を確認（2026-11-05）。
Task: `mem_1Cg9QiQeVsk7KD3fcwhXqh`（setup / lease、段 C）、`mem_1CgAPGP3R4Gf4UNFBCWpTY`（T8 通常化、段 B）。
裁定: `mem_1CgAPJPpcCwy2s1QohP3Zj`、2026-10-19 のノブ未割当裁定。

## 契約

Serial ポートは midistage だけが開く。VP は MIDI モードの入力を受け、
midistage の lease を持つときだけ setup **内部 index 8** を登録・適用する。
ROTO の画面表示は index + 1 なので、**SETUP 09** に対応する。
setup 名は `VP`。番号の正本は `roto_setup::SETUP`。

| 本体 | 表示 | MIDI | 色 |
|---|---|---|---|
| switch 1–8 | pin #1–#8 の名前（lead lane は repo 名、sub lane は lane 名） | `VP_ROTO_SETUP` の channel / buttons / press / release、PUSH | LCD = 保存した pin 色の最近傍パレット。LED = 消灯は pin 色を暗く、点灯は赤（needs-you、§LED） |
| knobs 全席 | なし | 未設定（CLEAR） | なし |
| switch 9–32 | なし | 未設定（CLEAR） | なし |

CC・チャンネル・押下/解放値の正本は `roto_midi::VP_ROTO_SETUP`。
入力 parser と setup 生成が同じ定数を参照する。
表示名は印刷可能な ASCII の先頭 12 字。非 ASCII / 制御文字のある名前は slug、
slug も使えなければ `#N`。空 pin は `#N` と暗色にする。
現在の保存 pin は表示名を持たないため、address（`<repo>/lane/<lane>`）から名前を作る。lead lane（旧予約名 `root` も）は lane 名が全 repo で「lead」になり区別できないので **repo 名**を、sub lane は lane 名を使う（2026-11-04、`roto_setup::pin_name`）。12 字を超える repo 名は頭 12 字に切れる（`vantage-point` → `vantage-poin`）。
元の色は sidebar / LPD8 と共有する `midi-pins.json` の色を使い、
`midistage_profiles::roto_palette::closest_index` で 83 色へ写す。

knob は未割当（裁定 2026-10-19）。`knobs=[]` とし、全席を CLEAR のままにする。

## T1〜T8 の入力

switch 1–8 は LPD8 / ⌘1–8 と同じ `selectLaneByNumber` を通して pin #1–#8 の lane へ飛ぶ。
未登録・不在の lane は何もしない。押下1回で1回だけ jump し、release は次の押下に備える。
T8 の MIC / PTT は廃止し、ノブ・touch・transport は操作に割り当てない。
ROTO 専用の音声入口を撤去し、キーボードの右 Option 用に録音 registry と開始条件を保持する。
window 終了時の停止処理はキーボード側で保持する。

## LED — needs-you を赤で示す

mako（2026-11-05）「NEED YOU になったときに、ボタンの色を赤色っぽくできる？」「daemon に ROTO の
Surface 的なエンティティがあって、そこと ROTO が繋がるイメージ」。

- **実測**: ROTO は MIDI mode でも、switch に割り当てた CC を受信すると値で LED の色を切り替える
  （`press` = `led_on` 色 / `release` = `led_off` 色。2026-11-05、`BF 14 7F` / `BF 14 00` を 0.5 秒
  間隔で送って点滅を目視、`mem_1CgjSvYj7p3jAE7zKLhMgR`）。Ladyland の「LED は実機ローカル、外から CC を
  送っても動かない（2026-08-12）」は条件付きの否定だった。
- **契約**: `roto_midi::switch_led(index, on)` が bytes を組む。入力 parser と同じ定数なので、送った
  bytes を parser に通すと同じ index の press / release に戻る。setup は `led_on` = 赤
  （`closest_index(255, 0, 0)`）、`led_off` = pin 色を暗く（従来）。push 動作の LED は押下中も `led_on`
  なので、ボタンを押すと一瞬赤く光る（受容した副作用）。
- **surface**: daemon の `roto_surface::RotoSurface` が ROTO の見え方の正本。望む姿（pin ごとの LED）と
  実機に写した姿を持ち、食い違う分だけ CC を送る。望む姿は lane_registry の lane を pin の address
  （`<repo>/lane/<name>`）で照合し、`needs_you` = `flow_state == awaiting_user`（未 ack の needs_user）
  または session の `progress.phase == requesting`（chat の承認 / 回答要求）。sidebar の needs-you と同じ
  述語の daemon 側の形。
- **送る条件**（`roto_surface::ready`）: 自分の lease が active、`current_setup == 8`、`configuring` でない。
  崩れたら写した姿を忘れ、戻った最初の tick で 8 本全部を送り直す（setup 切替・書き込みで実機の LED は
  初期化されうる）。tick は lease loop（midistage snapshot の polling、200 ms）に相乗りする。
- **出力 port**: midistage が lease 中に作る仮想 port（`… | Roto-Control`、`midi_access.outputs_for`）。
  物理 port は開かない（lease の外では送れない、が構造で保たれる）。
- **拾えないもの**: TUI の OSC 通知（vp-app の `awaiting_input`）は daemon に届かない。後続。
- **赤が出る条件**: ROTO が `led_on` の変更を含む setup を再ロードした後（本体で SETUP 09 を選び直す、
  または midistage の再ロード修正）。再ロード前は旧 `led_on`（明るい pin 色）で点く。
- LCD 上部（ノブ席）に文字を出す案は、ノブ未割当の裁定（2026-10-19）を変えるので別に扱う。

## 適用と失敗

1. 起動時を含め、ROTO の active lease が自分の session に属するか確認する。
2. `SetDeviceSetups([SETUP])`（現在は `[8]`）で登録する。
3. 生成内容の hash が保存済みと違うときだけ `ApplyDeviceSetup` を要求する。
   要求前に古い成功 hash を永続 cache から消す。消せなければ要求しない。
   部分的に失敗した後で元の pin に戻したときも、再適用を省略しないため。
4. 受付の `configuring=true` の後、同じ lease の新しい snapshot で
   `configuring=false` かつ `config_error` なしを確認して成功 hash を保存する。
   Apply は選択中の setup を変えないため、`current_setup` は完了条件に使わない。
5. pin の変更は最新の内容にまとめ、2 秒間変更が止まってから適用する。
   lease を持たない間の変更は次に取得したときに反映する。

RPC は registry lock の外で進め、lease 失効を受けたときの既存の
入力停止・join・Quiesced の順序を妨げない。
同じ lease / 内容で失敗した Apply は polling のたびに再送しない。
Register の失敗（RPC エラー・timeout・task 終了エラー・登録結果の不一致）は
完了観測時点から 1・2・4・8・16・30 秒、以降は 30 秒間隔で再試行する。
pin 編集でこの待ち時間を短縮せず、lease を失えば中止し、新しい lease では初期化する。
登録成功まで Apply は送らない。
`not_implemented` / サービス不在 / 他の設定処理中でも VP の他の機能を止めない。

### pin 保存の取り込みと cache

既存の pin broadcast は GUI の window 内だけに配る仕組み。
daemon は同じ state zone の `midi-pins.json` を lease の snapshot polling に合わせて読み、
内容が変わったときにだけ再生成する。IPC の契約を増やさず、GUI の再接続や
daemon 起動時にも同じ保存値から復元できる。読み取りは GUI の上限と同じ 16 KiB に制限する。
読めない / 壊れた保存値は warn を出して最後の正常値を保持し、未読なら適用しない。
保存ファイルが無いときは全8列を空 pin（`#N` / 暗色）として始める。

cache は state zone の `roto-setup-hashes.json`（version / setup / device ID → hash）。
setup が `SETUP` と一致する cache だけを読み、hash にも setup 番号を含める。
旧 index 6（画面 SETUP 07）の cache は再利用せず、実機の旧席の後始末は midistage 側で行う。
一時ファイルから rename する。成功 hash は `configuring` の解除を確認してから保存する。
RPC 応答の sequence 以下の snapshot は完了判定に使わず、lease が変わった RPC の結果も捨てる。
要求は機材ごとに最大 1 本、受付を待つ上限は 4 秒。書き込み自体の完了は snapshot で追う。
cache を捨てて再適用する場合は、daemon 停止中にこの state zone の
`roto-setup-hashes.json` を削除する。次回起動時に空の cache として読み込む。

## 制約と実機確認

- SDK は midistage v0.3.0（`7dd38b905234675f69f0369144f7b56daff33777`）に固定。service 側（midistaged）にも `ApplyDeviceSetup` が要る（tag 上の初出は v0.3.0）。この Mac では 10-27 と 10-29 に `ROTO VP setup completed` が出ていて、SETUP 09 の書き込みは実機で成功している（当時の midistage.app は 0.2.0 を名乗る nightly build で、Apply を含んでいた）。版は `/Applications/midistage.app/Contents/MacOS/midistaged --version`。
  実機書き込みには、稼働中の midistaged も Apply 対応版である必要がある。
- 本体 SEL での手動 setup 切替は midistage に見えない。
- Serial を開いて書き込む間は ROTO の MIDI が止まる。T8 の名前・色の変更で hash が変わるため、
  merge 後の初回 lease で 1 回 Apply する。以後は pin の変更時に反映する。
- ローカル hash は VP が最後に成功を確認した内容。外部ツールでの書き換えを検出するものではない。
- この lane では実機 lease 取得・解放、Serial 書き込み、daemon 再起動、app swap を行わない。
- midistage の実機検証と mako の GO の後、`vp midi use roto on --revision N`（2026-12-07 に全体スイッチ
  `vp midi on` を撤去、使用権は lnx の機材単位）→ snapshot の `setup_owners.vp=[8]` /
  `current_setup=8`（画面 SETUP 09）→ ボタン 1–8 の lane jump、表示名・色の対応を確認する。
  MIDI 復帰と挿し直しの要否も記録する。

## 自動検証

生成、CC 正本、ラベル・色、hash、2 秒 debounce、lease 喪失、失敗時の再送抑制、
成功 cache の永続化・無効化を `roto_setup` の unit test で確認する。
固定 SDK の `protocol_fixture` をビルドすると、架空の ROTO と一時 state directory だけで
登録・自動選択・Apply 成功後の hash 保存と同じ内容の再送抑制を検証できる。
`not_implemented` の失敗抑制は `unsupported_apply_is_attempted_once_and_never_cached`
の fake transport unit test で引き続き確認する。

```sh
MIDISTAGE_TEST_SERVER=/path/to/9bb2536/protocol_fixture \
  cargo test -p vantage-point --lib roto_setup -- --include-ignored
```

fixture の endpoint だけを読み、`native_midi=false` で接続する。
実サービスや実機の成功をこの結果から推定しない。

## Status log

- 2026-10-19: T8 を pin #8 に揃え、ROTO の MIC / PTT を廃止。ノブは未割当のまま。
  Apply・ボタン入力・表示の実機確認は lead で行う。
- 2026-11-05: needs-you を switch の LED（赤）で示す（§LED）。LED が受信 CC に追従することを実機で確かめ、
  daemon に `roto_surface`（望む姿 / 写した姿の reconcile）を置いた。
- 2026-11-05: 実機確認 — swap（0.86.0、e85dceae）の後、ROTO 本体で SETUP 09 を選び直し、lnx（pin #4）の
  chat が AskUserQuestion を出した瞬間にボタン 4 が赤く点灯（mako 目視。sidebar の「要求中 1」と同時）。
  解消で暗い pin 色に戻るかは確認中。
