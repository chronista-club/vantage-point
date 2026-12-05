--!strict
-- Vantage Point ビルトイン MIDI スクリプト: KORG nanoKONTROL2（標準 CC Mode / Ch1）
--
-- カスタマイズしたい場合は次のコマンドで ~/.config/vp/midi/nanokontrol2.luau に書き出せます:
--   vp midi scripts eject nanokontrol2
-- 保存すると daemon が自動でホットリロードします（再ビルド不要）。
-- 構文チェック:
--   vp midi scripts check nanokontrol2
--
-- LED を VP から制御するには、nanoKONTROL2 の LED Mode を External にしてください:
--   vp midi nanokontrol led-mode external

type MidiMsg = {
	kind: string,
	channel: number?,
	cc: number?,
	note: number?,
	value: number?,
	velocity: number?,
	bend: number?,
	bytes: { number }?,
}

type PinInfo = {
	slot: number,
	address: string,
	path: string,
	color: string,
	present: boolean,
	active: boolean,
	needs_you: boolean,
}

type LaneInfo = {
	address: string,
	repo: string,
	name: string,
	active: boolean,
	needs_you: boolean,
}

type VpState = {
	active_lane: string?,
	pins: { [number]: PinInfo? },
	lanes: { LaneInfo },
}

type VpActions = {
	select_pin: (self: VpActions, slot: number) -> (),
	step_lane: (self: VpActions, delta: number) -> (),
	select_lane: (self: VpActions, address: string) -> (),
	set_pane_share: (self: VpActions, pane_index: number, share: number) -> (),
}

type MidiOut = {
	cc: (self: MidiOut, ch: number, cc: number, value: number) -> (),
	note: (self: MidiOut, ch: number, note: number, velocity: number) -> (),
	note_on: (self: MidiOut, ch: number, note: number, velocity: number) -> (),
	note_off: (self: MidiOut, ch: number, note: number, velocity: number?) -> (),
	sysex: (self: MidiOut, bytes: { number }) -> (),
}

-- ボタン押下エッジ検知用（lease 喪失 / ホットリロード時に daemon が VM ごとリセットする）
local held: { [number]: boolean } = {}

local function edge_press(cc: number, value: number): boolean
	local pressed = value >= 64
	if pressed and not held[cc] then
		held[cc] = true
		return true
	elseif not pressed then
		held[cc] = false
	end
	return false
end

function on_midi(msg: MidiMsg, _state: VpState, act: VpActions)
	if msg.kind ~= "cc" or msg.channel ~= 1 then
		return
	end
	local cc = msg.cc
	local value = msg.value
	if cc == nil or value == nil then
		return
	end

	-- S1〜S8 (CC 32..39): ピン #1〜#8 を選択（押下エッジで 1 回）
	if cc >= 32 and cc <= 39 then
		if edge_press(cc, value) then
			act:select_pin(cc - 32 + 1)
		end
		return
	end

	-- TRACK ◀ (CC 58) / TRACK ▶ (CC 59): CURRENTs 上を前後移動
	if cc == 58 then
		if edge_press(cc, value) then
			act:step_lane(-1)
		end
		return
	end
	if cc == 59 then
		if edge_press(cc, value) then
			act:step_lane(1)
		end
		return
	end

	-- フェーダー 1〜8 (CC 0..7): gallery pane share
	if cc >= 0 and cc <= 7 then
		act:set_pane_share(cc + 1, value / 127)
		return
	end

	-- ノブ 1〜8 (CC 16..23): gallery pane share
	if cc >= 16 and cc <= 23 then
		act:set_pane_share(cc - 16 + 1, value / 127)
		return
	end
end

function render_leds(state: VpState, out: MidiOut)
	-- S1〜S8 (CC 32..39): 選択中 Lane の S ボタンだけ点灯、他は消灯
	for i = 1, 8 do
		local pin = state.pins[i]
		local is_active = pin ~= nil and state.active_lane ~= nil and pin.address == state.active_lane
		out:cc(1, 31 + i, if is_active then 127 else 0)
	end

	-- ホットリロード実験例: R1〜R8（CC 64〜71）を needs_you で光らせる場合はここをアンコメント
	-- for i = 1, 8 do
	-- 	local pin = state.pins[i]
	-- 	out:cc(1, 63 + i, if pin ~= nil and pin.needs_you then 127 else 0)
	-- end
end
