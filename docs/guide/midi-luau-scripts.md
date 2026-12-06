# Guide: MIDI Luau スクリプトでコントローラーをカスタマイズする

Vantage Point の MIDI コントローラー入力・LED 出力は、サンドボックス化された **Luau スクリプト**（`~/.config/vp/midi/*.luau`）でカスタマイズできます。
ファイルを保存するだけで `vp-daemon` が無停止でホットリロードするため、`vp-daemon` や `vp-app` の再ビルド・再起動は不要です。

---

## 1. クイックスタート: KORG nanoKONTROL2 の LED を光らせる

KORG nanoKONTROL2 の出荷時設定は `LED Mode = Internal`（本体だけで点灯制御）になっているため、VP から S ボタン LED を制御するには一度だけ `External` に切り替える必要があります。**KORG Kontrol Editor は不要**です。

1. nanoKONTROL2 を USB 接続し、VP の **Devices** 画面で nanoKONTROL2 の「使用」を **ON** にする（LNX 経由で VP が lease を取得します）。
2. 現在の設定を確認する:
   ```bash
   vp midi nanokontrol status
   ```
3. LED Mode を External へ切り替える（書き換え前の設定は `~/.local/state/vp/backup/nanokontrol2-scene-*.syx` に自動バックアップされます）:
   ```bash
   vp midi nanokontrol led-mode external
   ```
   - すでに `external` の場合は Flash 書き込みをスキップします。
   - 変更後は readback 検証の直後に LED が再投影され、現在選択中の Lane に対応する S ボタン（S1〜S8）だけが点灯します。
4. 元に戻したいとき:
   ```bash
   vp midi nanokontrol led-mode internal
   ```

### nanoKONTROL2 で VP Editor を操作する

ビルトインの `nanokontrol2.luau` は、左側の空いているボタンで VP Editor を動かします:

| ボタン | 動作 |
|---|---|
| CYCLE | Editor を開く / 閉じる（開いている間 CYCLE が点灯） |
| MARKER ◀ / ▶ | タブを移る（THEME → SIDEBAR → CHAT → MIDI → COMPONENT、端からは反対側へ） |
| ◀◀ / ▶▶ | ノブ 1〜8 の割り当てを前 / 次の 8 個へ（移れる方向だけ点灯） |
| ノブ 1〜8 | Editor が開いている間は、スライダーの左に `1`〜`8` のバッジが付いた項目を調整。閉じている間は従来どおり pane の幅 |

ノブはモーター付きではないので、**回してノブの位置が今の値に重なるまでは値は動きません**（バッジは破線のまま）。重なった瞬間にバッジが点灯し、そこからノブに追従します。マウスや数値入力で値を変えると、そのノブは再び「重なり待ち」に戻ります。

---

## 2. `nanokontrol2.luau` を書き出してカスタマイズする

### 書き出し（eject）

ビルトインの `nanokontrol2.luau` を設定ディレクトリ（`~/.config/vp/midi/nanokontrol2.luau`）へ書き出します:

```bash
vp midi scripts eject nanokontrol2
```

> 既存ファイルを上書きして初期状態に戻したい場合は `--force` を付けます:
> ```bash
> vp midi scripts eject nanokontrol2 --force
> ```

### 実例: R ボタン（R1〜R8）で `needs_you` の Lane を光らせる

書き出した `~/.config/vp/midi/nanokontrol2.luau` の `render_leds` 末尾にあるコメントをアンコメントして保存します:

```lua
function render_leds(state: VpState, out: MidiOut)
	-- S1〜S8 (CC 32..39): 選択中 Lane の S ボタンだけ点灯、他は消灯
	for i = 1, 8 do
		local pin = state.pins[i]
		local is_active = pin ~= nil and state.active_lane ~= nil and pin.address == state.active_lane
		out:cc(1, 31 + i, if is_active then 127 else 0)
	end

	-- ホットリロード実験例: R1〜R8（CC 64〜71）を needs_you で光らせる
	for i = 1, 8 do
		local pin = state.pins[i]
		out:cc(1, 63 + i, if pin ~= nil and pin.needs_you then 127 else 0)
	end
end
```

### 構文チェック（check）と一覧確認（list）

編集直後にサンドボックスで検証できます（AI Agent が書き換えたあとのセルフチェックにも便利です）:

```bash
# 構文・ロード・空状態での render_leds 実行を検証（エラー時は行番号つきで非 0 終了）
vp midi scripts check nanokontrol2
vp midi scripts check ~/.config/vp/midi/nanokontrol2.luau

# 認識済みスクリプト一覧・由来 (user / builtin)・エラー状態を表示
vp midi scripts
```

保存してエラーが無ければ、`vp-daemon` が自動でホットリロードし、LED 投影も即座に新しいロジックへ切り替わります。
文法エラーがある状態で保存しても daemon は落ちず、**直前の正常スクリプトが動き続け**、Devices 画面と `vp midi scripts` にエラー内容が表示されます。

---

## 3. 新しい LNX 機材に `.luau` を追加する（ビルドレス拡張）

`lnx-server` が認識している任意の MIDI 機材（例: `zenith2`, `minilab`, `fgdp`, `generic:My Synth`）に対して、
`~/.config/vp/midi/<gear_id>.luau` を置くだけで VP から利用できるようになります。

1. `vp midi devices` で対象機材の `gear_id` / `profile_id` を確認する。
   - `:`・空白・`/` は `_` に置換したファイル名を使います（例: `generic:My Synth` → `generic_My_Synth.luau`）。
2. `~/.config/vp/midi/zenith2.luau` を作成する:
   ```lua
   --!strict
   function on_midi(msg, state, act)
   	if msg.kind == "note_on" and msg.channel == 1 then
   		if msg.note >= 36 and msg.note <= 43 then
   			act:select_pin(msg.note - 36 + 1)
   		end
   	elseif msg.kind == "cc" and msg.channel == 1 and msg.cc == 1 then
   		act:set_pane_share(1, msg.value / 127)
   	end
   end

   function render_leds(state, out)
   	for i = 1, 8 do
   		local pin = state.pins[i]
   		local on = pin ~= nil and pin.active
   		out:note(1, 35 + i, if on then 127 else 0)
   	end
   end
   ```
3. `vp midi scripts check ~/.config/vp/midi/zenith2.luau` でエラーが無いことを確認する。
4. VP の **Devices** 画面を開くと対象機材の「使用」チェックボックスが自動で有効化されているので、ON にするだけで入力・LED が動き出します。

---

## 4. API リファレンス（クイック表）

- **入力 `on_midi(msg, state, act)`**:
  - `msg.kind`: `"cc"` | `"note_on"` | `"note_off"` | `"pitch_bend"` | `"program_change"` | `"channel_pressure"` | `"poly_pressure"` | `"sysex"`
  - `msg.channel`: `1..=16`（1-based、SysEx は `nil`）
  - `msg.cc` / `msg.note` / `msg.value` / `msg.velocity` / `msg.bend` (`-8192..=8191`) / `msg.bytes`
  - `act:select_pin(slot)`（`1..=8`）
  - `act:step_lane(delta)`（整数、例 `-1` / `1`）
  - `act:select_lane(address)`（canonical address 文字列）
  - `act:set_pane_share(pane_index, share)`（`pane_index: 1..=8`, `share: 0.0..=1.0`）
  - `act:toggle_editor()`（VP Editor の開閉）
  - `act:step_editor_tab(delta)` / `act:step_editor_bank(delta)`（整数。タブは循環、バンクは端で止まる）
  - `act:set_editor_knob(slot, value)`（`slot: 1..=8` = Editor のノブ番号バッジ、`value: 0.0..=1.0`。今の値と重なるまで値は動かない）
- **状態 `state`**（読み取り専用）:
  - `state.active_lane`: `string?`（Settings/Devices 表示中や未選択時は `nil`）
  - `state.pins[1..8]`: `nil` または `{ slot, address, path, color, present, active, needs_you }`
  - `state.lanes`: `{ { address, repo, name, active, needs_you }, ... }`
  - `state.editor`: `{ open, section?, bank_index, bank_count, has_prev_bank, has_next_bank }`（閉じていれば `open = false`、`section = nil`、数値は `0`）
- **出力 `render_leds(state, out)`**:
  - `out:cc(ch, cc, value)`（`ch: 1..=16`, `cc/value: 0..=127`）
  - `out:note(ch, note, velocity)` / `out:note_on(...)` / `out:note_off(ch, note, velocity?)`
  - `out:sysex({ 0xF0, ..., 0xF7 })`
- **制約**: サンドボックス有効（ファイル I/O や外部コマンド不可）、メモリ上限 4 MiB、1 呼び出しあたり命令数上限 100,000。
