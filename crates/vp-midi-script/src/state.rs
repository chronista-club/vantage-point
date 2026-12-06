//! Luau へ渡す読み取り専用スナップショット `VpState` と、`on_midi` が収集する `ScriptAction`。

use serde::{Deserialize, Serialize};

/// Luau スクリプトの `on_midi` / `render_leds` に渡す VP 状態スナップショット（読み取り専用）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpState {
    /// 前面 `midi_target` Window が見ている lane canonical address。
    /// Settings / Devices 等の component 表示中や未選択時は `None`。
    pub active_lane: Option<String>,
    /// ピン #1〜#8 のスナップショット（配列添字 0..8 が Luau 側 1..8 に対応）。
    pub pins: [Option<PinSnapshot>; 8],
    /// 全稼働 lane の配列（CURRENTs 順）。
    pub lanes: Vec<LaneSnapshot>,
    /// 前面 Window の VP Editor の状態（開閉・タブ・ノブのバンク）。
    ///
    /// 正本は webview の Editor 側にあり、`FleetFeedback.editor` で上ってきた値の写し。
    #[serde(default)]
    pub editor: EditorSnapshot,
}

/// VP Editor の読み取り専用スナップショット（nanoKONTROL2 のノブ割り当て・LED 用）。
///
/// ノブ 1〜8 は、開いているタブの数値フィールドを上から 8 個ずつ区切った「バンク」に割り当たる。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorSnapshot {
    /// 前面 Window で VP Editor が開いているか（`mode == "on"`）。
    pub open: bool,
    /// 開いているタブ名（`"THEME" | "SIDEBAR" | "CHAT" | "MIDI" | "COMPONENT"`、閉じていれば `None`）。
    #[serde(default)]
    pub section: Option<String>,
    /// 今のバンク番号（1-based。数値フィールドが 0 件、または閉じていれば `0`）。
    #[serde(default)]
    pub bank_index: u8,
    /// タブ内のバンク総数（8 個単位で切り上げ。閉じていれば `0`）。
    #[serde(default)]
    pub bank_count: u8,
    /// 前のバンクへ移れるか（`bank_index > 1`）。
    #[serde(default)]
    pub has_prev_bank: bool,
    /// 次のバンクへ移れるか（`bank_index > 0 && bank_index < bank_count`）。
    #[serde(default)]
    pub has_next_bank: bool,
}

/// ピン 1 枠分の読み取り専用情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinSnapshot {
    /// 1-based スロット番号（`1..=8`）。
    pub slot: u8,
    /// lane canonical address（例: `"vantage-point/lane/lead"`）。
    pub address: String,
    /// 所属 repo のパス。
    pub path: String,
    /// ピン色（`"#rrggbb"`）。
    pub color: String,
    /// 現在稼働中の lane に存在するか。
    pub present: bool,
    /// 前面 Window の `active_lane` と一致するか。
    pub active: bool,
    /// ユーザ入力待ち（`AwaitingUser` または `ProgressPhase::Requesting`）か。
    pub needs_you: bool,
}

/// 稼働中 lane 1 件の読み取り専用情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneSnapshot {
    /// lane canonical address。
    pub address: String,
    /// repo 名。
    pub repo: String,
    /// lane 名。
    pub name: String,
    /// 前面 Window の `active_lane` と一致するか。
    pub active: bool,
    /// ユーザ入力待ちか。
    pub needs_you: bool,
}

/// Luau の `on_midi(msg, state, act)` が発行する論理アクション。
///
/// `DeviceEvent::ScriptAction` の `action` フィールドとして wire 配信される。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScriptAction {
    /// ピン #1〜#8 を選択（1-based `slot: 1..=8`）。
    SelectPin { slot: u8 },
    /// CURRENTs 上で `delta` 分だけ前後移動（例: `-1` / `1`）。
    StepLane { delta: i32 },
    /// 指定 canonical address の lane を直接選択。
    SelectLane { address: String },
    /// gallery の pane share を変更。
    ///
    /// Luau API `act:set_pane_share(pane_index, share)` は 1-based (`1..=8`) を受け取るが、
    /// 内部 wire では `vpFleet` と整合させるため 0-based (`0..=7`) に変換し、`share` は `0.0..=1.0` にクランプする。
    SetPaneShare { pane_index: u8, share: f32 },
    /// VP Editor を開閉する。
    ToggleEditor,
    /// Editor のタブを `delta` 分だけ移る（webview 側で循環）。
    StepEditorTab { delta: i32 },
    /// Editor のノブのバンクを `delta` 分だけ移る（webview 側で端止め）。
    StepEditorBank { delta: i32 },
    /// 今のバンクの `slot` 番目（1-based `1..=8`、ノブ番号バッジと同じ）の数値フィールドへノブ値を渡す。
    ///
    /// `value` は `0.0..=1.0` の正規化値。値に反映するか（Pickup で重なったか）は webview 側が決める。
    SetEditorKnob { slot: u8, value: f32 },
}
