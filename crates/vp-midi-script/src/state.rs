use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpState {
    pub active_lane: Option<String>,
    pub pins: [Option<PinSnapshot>; 8],
    pub lanes: Vec<LaneSnapshot>,
    #[serde(default)]
    pub editor: EditorSnapshot,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorSnapshot {
    pub open: bool,
    #[serde(default)]
    pub section: Option<String>,
    #[serde(default)]
    pub bank_index: u8,
    #[serde(default)]
    pub bank_count: u8,
    #[serde(default)]
    pub has_prev_bank: bool,
    #[serde(default)]
    pub has_next_bank: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinSnapshot {
    pub slot: u8,
    pub address: String,
    pub path: String,
    pub color: String,
    pub present: bool,
    pub active: bool,
    pub needs_you: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneSnapshot {
    pub address: String,
    pub repo: String,
    pub name: String,
    pub active: bool,
    pub needs_you: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScriptAction {
    SelectPin { slot: u8 },
    StepLane { delta: i32 },
    SelectLane { address: String },
    SetPaneShare { pane_index: u8, share: f32 },
    ToggleEditor,
    StepEditorTab { delta: i32 },
    StepEditorBank { delta: i32 },
    SetEditorKnob { slot: u8, value: f32 },
}
