# 92. Daemon MIDI Luau Surface (`vp-midi-script`) & LNX 経由 KORG nanoKONTROL2 SysEx

> **Status**: Active（2026-12-05 実機検証・`v0.95.0` 出荷）
> **Task**: `mem_1ChiKQJ57bruFdAKrCkfyx`（Spec: `mem_1ChiKNKozvSXz1J8MKGM5H`、段 C）
> **対象**: `crates/vp-midi-script/`, `crates/vantage-point/src/devices.rs`, `crates/vantage-point/src/midi_access.rs`, `crates/vantage-point/src/midi_use.rs`, `crates/vantage-point/src/nanokontrol_sysex.rs`, `crates/vantage-point/src/daemon/{protocol,server,client}.rs`, `crates/vantage-point/src/commands/midi.rs`, `crates/vp-app/src/{app/mod.rs,webview/editor_bridge.rs}`, `crates/vp-app/webview/{fleet.ts,midi-pins.ts,midi-use.ts,midi-device-layout.ts,gallery-panes.tsx,src/sidebar/midi-navigation.ts}`

---

## 1. 背景と目的

従来の VP MIDI 連携は機材ごとに Rust パーサーと TypeScript ナビゲーション実装をハードコードしていたため、
新しい LNX 機材（例: `minilab`, `zenith2`, `fgdp`, `generic:*`）の追加や、KORG nanoKONTROL2 の LED 制御ロジック変更のたびに
`vp-daemon` と `vp-app` の両方を再ビルドする必要があった。

本設計は **Daemon 側のサンドボックス化 Luau スクリプティング層（`vp-midi-script`）** を導入し、次を達成する:

1. **LNX 100% 一本道**: すべての MIDI 入力・LED 出力・SysEx 対話を `vp-daemon` が `lnx-server` から lease している専用仮想ポート（`Lnx/vp/...`）に閉じる。
2. **ビルドレス拡張・無停止ホットリロード**: `~/.config/vp/midi/<gear_id>.luau` を置くだけで、再ビルドなしに Devices UI のトグル解放・入力リスナー接続・LED 投影が自動追随する。
3. **KORG Kontrol Editor 不要**: `vp midi nanokontrol led-mode external|internal` で LNX 経由の安全な Flash 書き換え（バックアップ・1 バイト書き換え・ACK 確認・readback 検証・即時 LED 再投影）を完結させる。

---

## 2. アーキテクチャ

```text
物理 MIDI 機材 ──(CoreMIDI / USB)──▶ lnx-server
                                         │ lease 仮想ポート (Lnx/vp/...)
                                         ▼
                              vp-daemon (DeviceRegistry)
                                ├── open_midir_input (Ignore::None)
                                │     ├── SysEx タップ (sysex_tx) ──▶ vp midi nanokontrol RPC
                                │     └── InputHandler
                                │           ├── Script (vp-midi-script::MidiScriptHost)
                                │           │     ├── on_midi(msg, state, act) ─▶ devices.script_action
                                │           │     └── render_leds(state, out) ─▶ LedReconciler ─▶ send_output(Lnx/vp/...)
                                │           └── Legacy (ROTO / LPD8 / X-Touch: .luau 未配置時)
                                │                 └── GearInput::parse ─▶ devices.control_event
                                │
                                └── daemon-device (full-duplex Unison channel)
                                      ├── 下り: DeviceEvent::ScriptAction / ControlEvent
                                      └── 上り: FleetFeedback { knobs, fader, pads, active_lane, currents }
                                         │
                                         ▼
                              vp-app (複数 Window)
                                ├── app/mod.rs: midi_target.accepts(id) で control_event / script_action を前面 Window のみに限定
                                ├── sidebar (midi-navigation.ts): select_pin / step_lane / select_lane 実行 & active_lane/currents 送信
                                ├── gallery (fleet.ts / gallery-panes.tsx): set_pane_share (0-based, 0.95 上限) 実行
                                └── Devices UI (midi-use.ts): supported_gears でトグル自動解放 & scripts 状態・エラー表示
```

### クレート境界と feature 分離

- `mlua = { version = "0.12", features = ["luau", "send"] }` はルート `Cargo.toml` で宣言し、依存は `crates/vp-midi-script` に隔離する。
- `crates/vantage-point/Cargo.toml` の `midi` feature は `["dep:midir", "dep:lnx-gear", "dep:lnx-client", "dep:vp-midi-script"]` とし、`--no-default-features`（Linux / ALSA なし daemon ビルド）を壊さない。

---

## 3. Luau 契約（State / Action / MidiOut / Sandbox）

### 3.1 入力 `MidiMsg`（`on_midi(msg, state, act)` 第 1 引数）

チャンネルは音楽機材・KORG 表記に合わせて **1-based（`1..=16`）** に統一する。`9n kk 00`（velocity 0 の Note On）は `kind = "note_off"` に正規化する。

| `msg.kind` | 主なフィールド |
|---|---|
| `"cc"` | `channel` (`1..=16`), `cc` (`0..=127`), `value` (`0..=127`) |
| `"note_on"` / `"note_off"` | `channel`, `note` (`0..=127`), `velocity` (`0..=127`) |
| `"pitch_bend"` | `channel`, `bend` (`-8192..=8191`) |
| `"program_change"` / `"channel_pressure"` | `channel`, `value` (`0..=127`) |
| `"poly_pressure"` | `channel`, `note` (`0..=127`), `value` (`0..=127`) |
| `"sysex"` | `bytes` (`{ 0xF0, ..., 0xF7 }` の 1-based 配列、`channel = nil`) |

### 3.2 読み取り専用状態 `VpState`（`state`）

すべてのネストテーブルに Luau `set_readonly(true)` を適用する。

- `state.active_lane`: `string?` — 前面 `midi_target` Window が見ている canonical lane address。Settings / Devices 等の component 表示中や未選択時は `nil`。
- `state.pins`: `1..=8` の疎配列。各要素は `nil` または `{ slot, address, path, color, present, active, needs_you }`。
- `state.lanes`: CURRENTs 順の稼働 lane 配列。各要素は `{ address, repo, name, active, needs_you }`。

### 3.3 アクション `VpActions`（`act`）と wire 表現

| Luau 呼び出し | バリデーション | `DeviceEvent::ScriptAction.action` JSON |
|---|---|---|
| `act:select_pin(slot)` | `slot ∈ 1..=8` | `{ "type": "select_pin", "slot": 1..=8 }` |
| `act:step_lane(delta)` | `delta: i32` | `{ "type": "step_lane", "delta": -1 \| 1 \| ... }` |
| `act:select_lane(address)` | 非空文字列 | `{ "type": "select_lane", "address": "..." }` |
| `act:set_pane_share(pane_index, share)` | `pane_index ∈ 1..=8`, `share.is_finite()` | `{ "type": "set_pane_share", "pane_index": 0..=7, "share": 0.0..=1.0 }` |

> **index 変換の境界**: Luau 側は音楽機材・ピン番号と揃えて 1-based (`1..=8`) とし、`vp-midi-script` が wire 出力時に `vpFleet` 互換の 0-based (`0..=7`) へ変換して `share` を `0.0..=1.0` にクランプする。gallery 側の `mapScriptAction` はさらに既存の安全上限 `MAX_KNOB_SHARE = 0.95` を適用する。

### 3.4 出力宣言 `MidiOut`（`render_leds(state, out)` 第 2 引数）

- `out:cc(ch, cc, value)`: `ch ∈ 1..=16`, `cc ∈ 0..=127`, `value ∈ 0..=127` → `[0xB0 | (ch-1), cc, value]`
- `out:note(ch, note, velocity)` / `out:note_on(...)`: `[0x90 | (ch-1), note, velocity]`（消灯は velocity 0 が既定）
- `out:note_off(ch, note, velocity?)`: `[0x80 | (ch-1), note, velocity ?? 0]`
- `out:sysex(bytes_table)`: 先頭 `0xF0`・末尾 `0xF7`・中間 7-bit を検証し送出キューへ積む。

### 3.5 `LedReconciler` の不変条件（`roto_surface.rs` 同型）

- 初回投影（`projected == None`）は宣言された全 LED（`BTreeMap<LedKey, [u8; 3]>` 昇順）と SysEx を送出する。
- 2 回目以降は前回投影から値が変化したキー（および変化した SysEx 列）のみを送出する。
- `ready == false` または `reset()`（lease 喪失 / `vp midi off` / スクリプトホットリロード / `led-mode` 変更直後）で `projected = None` に戻し、次の `ready` tick で全宣言を再送する。
- lease 喪失・`vp midi off` では `reset_gear` / `reset_all` により VM も再生成し、スクリプト内のボタン保持状態（`local held = {}` 等）を必ずクリアする。

### 3.6 サンドボックス・解決優先順位・既存 3 機材の扱い

- **サンドボックス**: `lua.sandbox(true)`、メモリ上限 `4 MiB`、1 呼び出しあたり命令割り込み上限 `100,000`。
- **解決優先順位**（基準ディレクトリ: `vp_paths::vp_config_dir().join("midi")` = `~/.config/vp/midi/`）:
  - `nanokontrol`（`gear_id == "nanokontrol"` または `profile_id == "nanokontrol"`）:
    1. `~/.config/vp/midi/nanokontrol2.luau`
    2. `~/.config/vp/midi/nanokontrol.luau`
    3. 同梱ビルトイン `crates/vp-midi-script/builtin/nanokontrol2.luau`
  - その他の機材（`minilab`, `zenith2`, `fgdp`, `generic:...` 等）:
    1. `<scripts_dir>/<gear_id>.luau`（安全な単一ファイル名の場合）および `<scripts_dir>/<sanitized_gear_id>.luau`（`:`・空白・`/`・`\` を `_` へ正規化。`..` を含む ID はパストラバーサルとして拒否）
    2. `<scripts_dir>/<profile_id>.luau` / `<sanitized_profile_id>.luau`
- **既存 ROTO / LPD8 / X-Touch の扱い**:
  - これら 3 機材にはビルトイン `.luau` を同梱しない。`~/.config/vp/midi/{roto,lpd8,xtouch}.luau` が未配置のときは従来どおりレガシー Rust パーサー + TS 実装が動き、挙動は一切変わらない。
  - ユーザーが明示的に `~/.config/vp/midi/lpd8.luau` 等を配置した場合は、その機材の入力経路が `vp-midi-script` へ切り替わり（`DynamicInputHandler` が毎メッセージでスクリプト有無を確認しスクリプト優先）、ファイル削除でレガシー経路へ無停止で戻る。
- **無停止ホットリロード**: ファイルの `(mtime, len)` および解決先（Builtin ⇄ User）の変化を検知して自動再コンパイルする。構文エラー・実行時エラー時は daemon をパニックさせず直前の正常 VM を保持し、`last_error` にファイル名・行番号付きエラーを残して Devices UI / `vp midi scripts` へ露出する。

---

## 4. KORG nanoKONTROL2 SysEx 仕様（`nanokontrol_sysex.rs`）

KORG 公式 `nanoKONTROL2 MIDI Implementation Revision 1.00 (2010.12.14)` に準拠する。

### 4.1 KORG 7-bit ⇄ 8-bit 変換（NOTE 1 & 2）

- Unpacked Scene Parameter: **339 bytes** (`7 * 48 + 3`、TABLE 1 offset `0..=338`)
- Packed MIDI Data: **388 bytes** (`8 * 48 + (3 + 1)`)
- 各 7 バイト組の先頭バイト `msb` は `bit 0 = b7(7n+0)` 〜 `bit 6 = b7(7n+6)`、`bit 7 = 0`。
- 末尾の端数 3 バイト（offset `336, 337, 338`）は先頭バイト `0000 0 b7(338) b7(337) b7(336)` + 下位 7-bit の 3 バイト = 計 4 MIDI bytes。

### 4.2 フレーム形式と総バイト長

- Universal Device Inquiry Request: `F0 7E 7F 06 01 F7` → Reply（15 bytes）から Global MIDI Ch `g` (`0..=15`) を取得（無応答時は `g = 0` にフォールバック）。
- Common Header (7 bytes): `F0 42 (0x40 | g) 00 01 13 00`
- Current Scene Data Dump Request (11 bytes): `<hdr> 1F 10 00 F7`
- Current Scene Data Dump (**402 bytes**):
  - `bytes[0..7]`: Common Header (7 bytes)
  - `bytes[7..13]`: `7F 7F 02 03 05 40` (6 bytes; `Num of Data = (0x03 << 7) | 0x05 = 389 = 1(Func=40) + 388(packed)`)
  - `bytes[13..401]`: Packed Scene Data (388 bytes)
  - `bytes[401]`: `F7` (1 byte)
- Scene Write Request (11 bytes): `<hdr> 1F 11 00 F7`
- Packet Reply (11 bytes): `<hdr> 5F <func> 00 F7`（`0x23` = Data Load Completed、`0x24` = Data Load Error、`0x21` = Write Completed、`0x22` = Write Error）
- Common Parameters（Unpacked TABLE 1）:
  - `data[0]`: Global MIDI Ch (`0..=15`)
  - `data[1]`: Control Mode (`0 = CC Mode`)
  - **`data[2]`**: LED Mode (`0 = Internal`, `1 = External`)

### 4.3 安全な書き換えプロトコル（`devices/midi-nanokontrol`）

1. `vp-daemon` が `nanokontrol` の active LNX lease（入出力仮想ポート両方 + 稼働中リスナー）を持つことを確認。SysEx 往復中は `DeviceRegistry` の RwLock を解放する。
2. Inquiry → Current Scene Data Dump 読み出し → 元の生 SysEx (402 bytes) を `vp_state_dir()/backup/nanokontrol2-scene-<UTC stamp>.syx` へ保存。
3. すでに目的の LED Mode なら Flash 書き込みを行わずスキップ応答を返す。
4. 異なる場合のみ `unpacked[2]` の 1 バイトだけ書き換え（他 338 バイト完全保持）→ Dump 送信 & `0x23` ACK 確認 → Write Request 送信 & `0x21` ACK 確認 → 再 Dump で `after[2]` を readback 検証。
5. 完了直後に `script_host.reset_leds(&gear_id)` + `project_script_leds()` を実行し、選択中 Lane の S ボタンを即座に点灯させる。
6. `devices/midi-nanokontrol` は Flash 書き込みを伴うため `tests/vp_daemon_kdl.rs` の `DAEMON_CONTROL_OMITTED_BY_DESIGN` に登録し、unison-mcp の自動合成ツールへは露出しない。

---

## 5. やってはいけない（不変条件・安全境界）

1. **物理 CoreMIDI ポートの直接オープン・フォールバック禁止**: すべての MIDI 入力・LED 出力・`vp midi nanokontrol` SysEx 送受信は `midi_access` が許可する `Lnx/vp/...` 仮想ポートのみを経由する。`lnx-server` 不在時に物理ポートへフォールバックしてはならない。
2. **`open_midir_input` の `Ignore::None` を外してはならない**: `midir` の既定 `Ignore::Sysex` のままでは LNX 仮想入力ポートで KORG SysEx 応答やスクリプト向け SysEx が黙って捨てられる。
3. **マルチウィンドウ二重実行ガードから `"script_action"` を外してはならない**: `crates/vp-app/src/app/mod.rs` の `if !midi_target.accepts(id) { return; }` に `"control_event"` と `"script_action"` の両方を含めること。片方を漏らすと複数 Window 起動時に 1 回の物理ボタン押下で `step_lane` や `select_pin` が Window 数ぶん二重発火する。
4. **component 表示中の `active_lane` を漏らさない**: Settings / Devices 等の component を開いているときは `FleetFeedback.active_lane` を `null` にする。直前の Lane を残すと、画面に Lane が映っていないのに S ボタンが点灯し続ける。
5. **SysEx 往復中に `DeviceRegistry` の RwLock を持ち続けない**: 2 秒タイムアウトの SysEx 対話中に lock を保持すると `midi_use` の snapshot 適用と lease 解放（`Quiesced`）が詰まる。
6. **パストラバーサルを許さない**: `gear_id` / `profile_id` に `..`・ヌル文字・先頭ドットが含まれる場合は解決を拒否し、`<scripts_dir>` の外にある `.luau` を決して読み込まない。

---

## Status log

- **2026-12-05 (`v0.95.0`)**: PR #1320 マージ後、実機 nanoKONTROL2（LNX 経由）にて `vp midi nanokontrol status`・`led-mode external`（バックアップ保存＋readback 検証）・選択中 Lane の S ボタン点灯追従・`~/.config/vp/midi/nanokontrol2.luau` の無停止ホットリロード（M/S/R 点灯切替）を確認し Active 化。
