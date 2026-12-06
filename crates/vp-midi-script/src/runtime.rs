//! サンドボックス化 Luau VM ランタイムと無停止ホットリロード管理。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use mlua::{Function, Lua, RegistryKey, Table, UserData, UserDataMethods, Value, VmState};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::midi::{MidiMsg, MidiOutFrame};
use crate::reconciler::LedReconciler;
use crate::resolver::{
    BUILTIN_NANOKONTROL2_NAME, ResolvedScript, ScriptLocation, ScriptSourceKind,
    list_user_script_stems, resolve_script,
};
use crate::state::{ScriptAction, VpState};

/// 既定の Luau VM メモリ上限（4 MiB）。
pub const DEFAULT_MEMORY_LIMIT: usize = 4 * 1024 * 1024;

/// 既定の 1 呼び出しあたり命令割り込み上限（100,000 回）。
pub const DEFAULT_INSTRUCTION_LIMIT: usize = 100_000;

/// スクリプト実行・ロードのエラー。
#[derive(Debug, Error)]
pub enum ScriptError {
    #[error("{0}")]
    Lua(String),
    #[error("スクリプト読み込みエラー ({path}): {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Devices UI / `vp midi scripts` に返す 1 機材分のスクリプト状態サマリ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptStatusSummary {
    pub gear_id: String,
    pub path: String,
    pub source: ScriptSourceKind,
    pub error: Option<String>,
}

/// `on_midi` へ渡すアクション収集ハンドル（Luau UserData）。
#[derive(Clone, Default)]
struct VpActionsHandle {
    actions: Arc<Mutex<Vec<ScriptAction>>>,
}

impl UserData for VpActionsHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("select_pin", |_, this, slot: i64| {
            if !(1..=8).contains(&slot) {
                return Err(mlua::Error::RuntimeError(format!(
                    "select_pin: slot must be 1..=8, got {slot}"
                )));
            }
            this.actions
                .lock()
                .expect("actions lock poisoned")
                .push(ScriptAction::SelectPin { slot: slot as u8 });
            Ok(())
        });

        methods.add_method("step_lane", |_, this, delta: i64| {
            let delta = i32::try_from(delta).map_err(|_| {
                mlua::Error::RuntimeError(format!("step_lane: delta out of i32 range: {delta}"))
            })?;
            this.actions
                .lock()
                .expect("actions lock poisoned")
                .push(ScriptAction::StepLane { delta });
            Ok(())
        });

        methods.add_method("select_lane", |_, this, address: String| {
            if address.trim().is_empty() {
                return Err(mlua::Error::RuntimeError(
                    "select_lane: address must not be empty".into(),
                ));
            }
            this.actions
                .lock()
                .expect("actions lock poisoned")
                .push(ScriptAction::SelectLane { address });
            Ok(())
        });

        methods.add_method(
            "set_pane_share",
            |_, this, (pane_index, share): (i64, f64)| {
                if !(1..=8).contains(&pane_index) {
                    return Err(mlua::Error::RuntimeError(format!(
                        "set_pane_share: pane_index must be 1..=8, got {pane_index}"
                    )));
                }
                if !share.is_finite() {
                    return Err(mlua::Error::RuntimeError(
                        "set_pane_share: share must be a finite number".into(),
                    ));
                }
                // Luau 側は 1..=8、内部 wire は vpFleet と整合する 0..=7 に揃える
                this.actions.lock().expect("actions lock poisoned").push(
                    ScriptAction::SetPaneShare {
                        pane_index: (pane_index - 1) as u8,
                        share: (share as f32).clamp(0.0, 1.0),
                    },
                );
                Ok(())
            },
        );

        methods.add_method("toggle_editor", |_, this, ()| {
            this.push(ScriptAction::ToggleEditor);
            Ok(())
        });

        methods.add_method("step_editor_tab", |_, this, delta: i64| {
            let delta = delta_to_i32("step_editor_tab", delta)?;
            this.push(ScriptAction::StepEditorTab { delta });
            Ok(())
        });

        methods.add_method("step_editor_bank", |_, this, delta: i64| {
            let delta = delta_to_i32("step_editor_bank", delta)?;
            this.push(ScriptAction::StepEditorBank { delta });
            Ok(())
        });

        methods.add_method("set_editor_knob", |_, this, (slot, value): (i64, f64)| {
            // slot はノブ番号バッジ [1]〜[8] と同じ 1-based のまま wire に出す
            if !(1..=8).contains(&slot) {
                return Err(mlua::Error::RuntimeError(format!(
                    "set_editor_knob: slot must be 1..=8, got {slot}"
                )));
            }
            if !value.is_finite() {
                return Err(mlua::Error::RuntimeError(
                    "set_editor_knob: value must be a finite number".into(),
                ));
            }
            this.push(ScriptAction::SetEditorKnob {
                slot: slot as u8,
                value: (value as f32).clamp(0.0, 1.0),
            });
            Ok(())
        });
    }
}

impl VpActionsHandle {
    fn push(&self, action: ScriptAction) {
        self.actions
            .lock()
            .expect("actions lock poisoned")
            .push(action);
    }
}

/// Luau の整数 `delta` を wire の `i32` に収める（範囲外はスクリプトのエラーにする）。
fn delta_to_i32(name: &str, delta: i64) -> mlua::Result<i32> {
    i32::try_from(delta)
        .map_err(|_| mlua::Error::RuntimeError(format!("{name}: delta out of i32 range: {delta}")))
}

/// `render_leds` へ渡す出力宣言ハンドル（Luau UserData）。
#[derive(Clone, Default)]
struct MidiOutHandle {
    frame: Arc<Mutex<MidiOutFrame>>,
}

fn to_u8_checked(name: &str, v: i64) -> mlua::Result<u8> {
    u8::try_from(v).map_err(|_| mlua::Error::RuntimeError(format!("{name} out of range: {v}")))
}

impl UserData for MidiOutHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("cc", |_, this, (ch, cc, value): (i64, i64, i64)| {
            let ch = to_u8_checked("channel", ch)?;
            let cc = to_u8_checked("cc", cc)?;
            let value = to_u8_checked("value", value)?;
            this.frame
                .lock()
                .expect("frame lock poisoned")
                .push_cc(ch, cc, value)
                .map_err(mlua::Error::RuntimeError)
        });

        methods.add_method("note", |_, this, (ch, note, velocity): (i64, i64, i64)| {
            let ch = to_u8_checked("channel", ch)?;
            let note = to_u8_checked("note", note)?;
            let velocity = to_u8_checked("velocity", velocity)?;
            this.frame
                .lock()
                .expect("frame lock poisoned")
                .push_note(ch, note, velocity)
                .map_err(mlua::Error::RuntimeError)
        });

        methods.add_method(
            "note_on",
            |_, this, (ch, note, velocity): (i64, i64, i64)| {
                let ch = to_u8_checked("channel", ch)?;
                let note = to_u8_checked("note", note)?;
                let velocity = to_u8_checked("velocity", velocity)?;
                this.frame
                    .lock()
                    .expect("frame lock poisoned")
                    .push_note(ch, note, velocity)
                    .map_err(mlua::Error::RuntimeError)
            },
        );

        methods.add_method(
            "note_off",
            |_, this, (ch, note, velocity): (i64, i64, Option<i64>)| {
                let ch = to_u8_checked("channel", ch)?;
                let note = to_u8_checked("note", note)?;
                let velocity = to_u8_checked("velocity", velocity.unwrap_or(0))?;
                this.frame
                    .lock()
                    .expect("frame lock poisoned")
                    .push_note_off(ch, note, velocity)
                    .map_err(mlua::Error::RuntimeError)
            },
        );

        methods.add_method("sysex", |_, this, table: Table| {
            let mut bytes = Vec::new();
            for pair in table.sequence_values::<i64>() {
                let b = to_u8_checked("sysex byte", pair?)?;
                bytes.push(b);
            }
            this.frame
                .lock()
                .expect("frame lock poisoned")
                .push_sysex(bytes)
                .map_err(mlua::Error::RuntimeError)
        });
    }
}

/// 1 スクリプト分のサンドボックス化 Luau VM。
struct CompiledVm {
    lua: Lua,
    steps: Arc<AtomicUsize>,
    on_midi_key: Option<RegistryKey>,
    render_leds_key: Option<RegistryKey>,
}

impl CompiledVm {
    fn compile(chunk_name: &str, source: &str) -> Result<Self, ScriptError> {
        let lua = Lua::new();
        lua.set_memory_limit(DEFAULT_MEMORY_LIMIT)
            .map_err(|e| ScriptError::Lua(e.to_string()))?;
        lua.sandbox(true)
            .map_err(|e| ScriptError::Lua(e.to_string()))?;

        let steps = Arc::new(AtomicUsize::new(0));
        let steps_ref = Arc::clone(&steps);
        lua.set_interrupt(move |_| {
            if steps_ref.fetch_add(1, Ordering::Relaxed) >= DEFAULT_INSTRUCTION_LIMIT {
                Err(mlua::Error::RuntimeError(format!(
                    "instruction limit exceeded ({DEFAULT_INSTRUCTION_LIMIT})"
                )))
            } else {
                Ok(VmState::Continue)
            }
        });

        steps.store(0, Ordering::Relaxed);
        let returned: Value = lua
            .load(source)
            .set_name(chunk_name)
            .eval()
            .map_err(|e| ScriptError::Lua(e.to_string()))?;

        let globals = lua.globals();
        let ret_table = match returned {
            Value::Table(t) => Some(t),
            _ => None,
        };

        let on_midi_key = extract_fn(&lua, &globals, ret_table.as_ref(), "on_midi")?;
        let render_leds_key = extract_fn(&lua, &globals, ret_table.as_ref(), "render_leds")?;

        Ok(Self {
            lua,
            steps,
            on_midi_key,
            render_leds_key,
        })
    }

    fn call_on_midi(
        &self,
        msg: &MidiMsg,
        state: &VpState,
    ) -> Result<Vec<ScriptAction>, ScriptError> {
        let Some(ref key) = self.on_midi_key else {
            return Ok(Vec::new());
        };
        self.steps.store(0, Ordering::Relaxed);
        let func: Function = self
            .lua
            .registry_value(key)
            .map_err(|e| ScriptError::Lua(e.to_string()))?;
        let msg_table =
            midi_msg_to_lua(&self.lua, msg).map_err(|e| ScriptError::Lua(e.to_string()))?;
        let state_table =
            vp_state_to_lua(&self.lua, state).map_err(|e| ScriptError::Lua(e.to_string()))?;
        let act = VpActionsHandle::default();
        let actions_ref = Arc::clone(&act.actions);
        func.call::<()>((msg_table, state_table, act))
            .map_err(|e| ScriptError::Lua(e.to_string()))?;
        let collected = actions_ref.lock().expect("actions lock poisoned").clone();
        Ok(collected)
    }

    fn call_render_leds(&self, state: &VpState) -> Result<MidiOutFrame, ScriptError> {
        let Some(ref key) = self.render_leds_key else {
            return Ok(MidiOutFrame::default());
        };
        self.steps.store(0, Ordering::Relaxed);
        let func: Function = self
            .lua
            .registry_value(key)
            .map_err(|e| ScriptError::Lua(e.to_string()))?;
        let state_table =
            vp_state_to_lua(&self.lua, state).map_err(|e| ScriptError::Lua(e.to_string()))?;
        let out = MidiOutHandle::default();
        let frame_ref = Arc::clone(&out.frame);
        func.call::<()>((state_table, out))
            .map_err(|e| ScriptError::Lua(e.to_string()))?;
        let frame = frame_ref.lock().expect("frame lock poisoned").clone();
        Ok(frame)
    }
}

fn extract_fn(
    lua: &Lua,
    globals: &Table,
    ret_table: Option<&Table>,
    name: &str,
) -> Result<Option<RegistryKey>, ScriptError> {
    let val: Value = globals
        .get(name)
        .map_err(|e| ScriptError::Lua(e.to_string()))?;
    let func_val = match val {
        Value::Function(f) => Some(f),
        Value::Nil => match ret_table {
            Some(t) => match t
                .get::<Value>(name)
                .map_err(|e| ScriptError::Lua(e.to_string()))?
            {
                Value::Function(f) => Some(f),
                Value::Nil => None,
                other => {
                    return Err(ScriptError::Lua(format!(
                        "{name} must be a function, got {}",
                        other.type_name()
                    )));
                }
            },
            None => None,
        },
        other => {
            return Err(ScriptError::Lua(format!(
                "{name} must be a function, got {}",
                other.type_name()
            )));
        }
    };
    match func_val {
        Some(f) => lua
            .create_registry_value(f)
            .map(Some)
            .map_err(|e| ScriptError::Lua(e.to_string())),
        None => Ok(None),
    }
}

fn midi_msg_to_lua(lua: &Lua, msg: &MidiMsg) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("kind", msg.kind.as_str())?;
    if let Some(ch) = msg.channel {
        t.set("channel", ch)?;
    }
    if let Some(cc) = msg.cc {
        t.set("cc", cc)?;
    }
    if let Some(note) = msg.note {
        t.set("note", note)?;
    }
    if let Some(value) = msg.value {
        t.set("value", value)?;
    }
    if let Some(velocity) = msg.velocity {
        t.set("velocity", velocity)?;
    }
    if let Some(bend) = msg.bend {
        t.set("bend", bend)?;
    }
    if let Some(ref bytes) = msg.bytes {
        let seq = lua.create_table_with_capacity(bytes.len(), 0)?;
        for (idx, &b) in bytes.iter().enumerate() {
            seq.set(idx + 1, b)?;
        }
        seq.set_readonly(true);
        t.set("bytes", seq)?;
    }
    t.set_readonly(true);
    Ok(t)
}

fn vp_state_to_lua(lua: &Lua, state: &VpState) -> mlua::Result<Table> {
    let root = lua.create_table()?;
    if let Some(ref active) = state.active_lane {
        root.set("active_lane", active.as_str())?;
    }

    let pins = lua.create_table_with_capacity(8, 0)?;
    for (idx, slot) in state.pins.iter().enumerate() {
        if let Some(pin) = slot {
            let pt = lua.create_table()?;
            pt.set("slot", pin.slot)?;
            pt.set("address", pin.address.as_str())?;
            pt.set("path", pin.path.as_str())?;
            pt.set("color", pin.color.as_str())?;
            pt.set("present", pin.present)?;
            pt.set("active", pin.active)?;
            pt.set("needs_you", pin.needs_you)?;
            pt.set_readonly(true);
            pins.set(idx + 1, pt)?;
        }
    }
    pins.set_readonly(true);
    root.set("pins", pins)?;

    let lanes = lua.create_table_with_capacity(state.lanes.len(), 0)?;
    for (idx, lane) in state.lanes.iter().enumerate() {
        let lt = lua.create_table()?;
        lt.set("address", lane.address.as_str())?;
        lt.set("repo", lane.repo.as_str())?;
        lt.set("name", lane.name.as_str())?;
        lt.set("active", lane.active)?;
        lt.set("needs_you", lane.needs_you)?;
        lt.set_readonly(true);
        lanes.set(idx + 1, lt)?;
    }
    lanes.set_readonly(true);
    root.set("lanes", lanes)?;

    let editor = &state.editor;
    let et = lua.create_table()?;
    et.set("open", editor.open)?;
    if let Some(ref section) = editor.section {
        et.set("section", section.as_str())?;
    }
    et.set("bank_index", editor.bank_index)?;
    et.set("bank_count", editor.bank_count)?;
    et.set("has_prev_bank", editor.has_prev_bank)?;
    et.set("has_next_bank", editor.has_next_bank)?;
    et.set_readonly(true);
    root.set("editor", et)?;

    root.set_readonly(true);
    Ok(root)
}

/// 単一スクリプトソースをサンドボックス内で構文・ロード検証する（`vp midi scripts check` 用）。
///
/// ロードに加えて空 `VpState` で `render_leds` が例外を投げないことも確認する。
pub fn check_script_source(chunk_name: &str, source: &str) -> Result<(), ScriptError> {
    let vm = CompiledVm::compile(chunk_name, source)?;
    let _ = vm.call_render_leds(&VpState::default())?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SourceStamp {
    Builtin(&'static str),
    User {
        path: PathBuf,
        mtime: Option<SystemTime>,
        len: u64,
    },
}

fn read_stamp(resolved: &ResolvedScript) -> Result<SourceStamp, ScriptError> {
    match &resolved.location {
        ScriptLocation::Builtin { name, .. } => Ok(SourceStamp::Builtin(name)),
        ScriptLocation::User(path) => {
            let meta = std::fs::metadata(path).map_err(|source| ScriptError::Io {
                path: path.clone(),
                source,
            })?;
            Ok(SourceStamp::User {
                path: path.clone(),
                mtime: meta.modified().ok(),
                len: meta.len(),
            })
        }
    }
}

fn read_source(resolved: &ResolvedScript) -> Result<(String, String), ScriptError> {
    match &resolved.location {
        ScriptLocation::Builtin { name, source } => {
            Ok((format!("@builtin:{name}.luau"), (*source).to_string()))
        }
        ScriptLocation::User(path) => {
            let text = std::fs::read_to_string(path).map_err(|source| ScriptError::Io {
                path: path.clone(),
                source,
            })?;
            Ok((format!("@{}", path.display()), text))
        }
    }
}

struct GearSlot {
    profile_id: String,
    source_kind: ScriptSourceKind,
    display_path: String,
    reconciler: LedReconciler,
    /// 直近でロードを試みたソースのスタンプ（同じ壊れたファイルを毎 tick 再コンパイルしないため）
    attempted_stamp: Option<SourceStamp>,
    /// 直近の正常 VM と再初期化用ソース
    vm: Option<CompiledVm>,
    cached_source: Option<(String, String)>,
    load_error: Option<String>,
    on_midi_error: Option<String>,
    render_leds_error: Option<String>,
}

impl GearSlot {
    fn new(profile_id: String, resolved: &ResolvedScript) -> Self {
        Self {
            profile_id,
            source_kind: resolved.source_kind(),
            display_path: resolved.display_path(),
            reconciler: LedReconciler::default(),
            attempted_stamp: None,
            vm: None,
            cached_source: None,
            load_error: None,
            on_midi_error: None,
            render_leds_error: None,
        }
    }

    fn last_error(&self) -> Option<&str> {
        self.load_error
            .as_deref()
            .or(self.on_midi_error.as_deref())
            .or(self.render_leds_error.as_deref())
    }

    /// ソース変化（mtime / len / Builtin⇄User 切替）を検知したら再コンパイルする。
    /// エラー時は直前の正常 VM を保持し、`load_error` に記録する。
    fn ensure_loaded(&mut self, resolved: &ResolvedScript) {
        let stamp = match read_stamp(resolved) {
            Ok(s) => s,
            Err(e) => {
                self.load_error = Some(e.to_string());
                return;
            }
        };
        if self.attempted_stamp.as_ref() == Some(&stamp) {
            return;
        }
        self.attempted_stamp = Some(stamp);
        self.source_kind = resolved.source_kind();
        self.display_path = resolved.display_path();

        let (chunk_name, source) = match read_source(resolved) {
            Ok(pair) => pair,
            Err(e) => {
                tracing::warn!("MIDI script 読み込み失敗: {e}");
                self.load_error = Some(e.to_string());
                return;
            }
        };

        match CompiledVm::compile(&chunk_name, &source) {
            Ok(new_vm) => {
                tracing::info!(
                    "MIDI script loaded: {} ({})",
                    self.display_path,
                    self.profile_id
                );
                self.vm = Some(new_vm);
                self.cached_source = Some((chunk_name, source));
                self.load_error = None;
                self.on_midi_error = None;
                self.render_leds_error = None;
                // ホットリロード時は新スクリプトの LED 宣言を全件投影し直す
                self.reconciler.reset();
            }
            Err(e) => {
                tracing::warn!("MIDI script コンパイル失敗（旧 VM を維持）: {e}");
                self.load_error = Some(e.to_string());
            }
        }
    }

    /// LED キャッシュとスクリプト内ローカル状態（`held` 等）をリセットする。
    fn reset_state(&mut self) {
        self.reconciler.reset();
        if let Some((ref chunk_name, ref source)) = self.cached_source
            && let Ok(fresh_vm) = CompiledVm::compile(chunk_name, source)
        {
            self.vm = Some(fresh_vm);
        }
    }
}

/// daemon が所有する全機材分の Luau スクリプトホスト。
pub struct MidiScriptHost {
    scripts_dir: PathBuf,
    slots: BTreeMap<String, GearSlot>,
}

impl MidiScriptHost {
    pub fn new(scripts_dir: PathBuf) -> Self {
        Self {
            scripts_dir,
            slots: BTreeMap::new(),
        }
    }

    pub fn scripts_dir(&self) -> &Path {
        &self.scripts_dir
    }

    /// 指定機材がスクリプト対象か（ユーザー配置またはビルトインが解決できるか）。
    pub fn has_script(&self, gear_id: &str, profile_id: &str) -> bool {
        resolve_script(&self.scripts_dir, gear_id, profile_id).is_some()
    }

    /// 生 MIDI バイト列を `on_midi(msg, state, act)` に渡し、収集したアクション列を返す。
    pub fn on_midi(
        &mut self,
        gear_id: &str,
        profile_id: &str,
        raw: &[u8],
        state: &VpState,
    ) -> Vec<ScriptAction> {
        let Some(msg) = MidiMsg::parse(raw) else {
            return Vec::new();
        };
        let Some(resolved) = resolve_script(&self.scripts_dir, gear_id, profile_id) else {
            self.slots.remove(gear_id);
            return Vec::new();
        };
        let slot = self
            .slots
            .entry(gear_id.to_string())
            .or_insert_with(|| GearSlot::new(profile_id.to_string(), &resolved));
        slot.profile_id = profile_id.to_string();
        slot.ensure_loaded(&resolved);

        let Some(ref vm) = slot.vm else {
            return Vec::new();
        };
        match vm.call_on_midi(&msg, state) {
            Ok(actions) => {
                slot.on_midi_error = None;
                actions
            }
            Err(e) => {
                tracing::warn!("MIDI script on_midi エラー ({gear_id}): {e}");
                slot.on_midi_error = Some(e.to_string());
                Vec::new()
            }
        }
    }

    /// `render_leds(state, out)` を呼び、`LedReconciler` で差分計算した送信バイト列を返す。
    pub fn render_leds(
        &mut self,
        gear_id: &str,
        profile_id: &str,
        ready: bool,
        state: &VpState,
    ) -> Vec<Vec<u8>> {
        let Some(resolved) = resolve_script(&self.scripts_dir, gear_id, profile_id) else {
            self.slots.remove(gear_id);
            return Vec::new();
        };
        let slot = self
            .slots
            .entry(gear_id.to_string())
            .or_insert_with(|| GearSlot::new(profile_id.to_string(), &resolved));
        slot.profile_id = profile_id.to_string();
        slot.ensure_loaded(&resolved);

        if !ready {
            slot.reconciler.reset();
            return Vec::new();
        }
        let Some(ref vm) = slot.vm else {
            return Vec::new();
        };
        match vm.call_render_leds(state) {
            Ok(frame) => {
                slot.render_leds_error = None;
                slot.reconciler.reconcile(true, frame)
            }
            Err(e) => {
                tracing::warn!("MIDI script render_leds エラー ({gear_id}): {e}");
                slot.render_leds_error = Some(e.to_string());
                Vec::new()
            }
        }
    }

    /// 1 機材の `LedReconciler` のみをリセットする（`led-mode` 変更直後など）。
    pub fn reset_leds(&mut self, gear_id: &str) {
        if let Some(slot) = self.slots.get_mut(gear_id) {
            slot.reconciler.reset();
        }
    }

    /// 1 機材の `LedReconciler` と VM 内状態（`held` 等）をリセットする（lease 解放時）。
    pub fn reset_gear(&mut self, gear_id: &str) {
        if let Some(slot) = self.slots.get_mut(gear_id) {
            slot.reset_state();
        }
    }

    /// スクリプトが存在しなくなった機材のスロットと VM を破棄する。
    pub fn evict_gear(&mut self, gear_id: &str) {
        self.slots.remove(gear_id);
    }

    /// 全機材の `LedReconciler` と VM 内状態をリセットする（`vp midi off` 時）。
    pub fn reset_all(&mut self) {
        for slot in self.slots.values_mut() {
            slot.reset_state();
        }
    }

    /// 現在解決・ロードされているスクリプトの状態一覧を返す（UI / CLI 表示用）。
    pub fn status_summaries(
        &mut self,
        known_gears: &[(String, String)],
    ) -> Vec<ScriptStatusSummary> {
        let mut seen = BTreeSet::new();
        let mut seen_paths = BTreeSet::new();
        let mut summaries = Vec::new();

        // 1. 既知の LNX 機材（snapshot 由来）を優先してリフレッシュ
        for (gear_id, profile_id) in known_gears {
            if let Some(resolved) = resolve_script(&self.scripts_dir, gear_id, profile_id) {
                let slot = self
                    .slots
                    .entry(gear_id.clone())
                    .or_insert_with(|| GearSlot::new(profile_id.clone(), &resolved));
                slot.profile_id = profile_id.clone();
                slot.ensure_loaded(&resolved);
                seen.insert(gear_id.clone());
                seen_paths.insert(slot.display_path.clone());
                summaries.push(ScriptStatusSummary {
                    gear_id: gear_id.clone(),
                    path: slot.display_path.clone(),
                    source: slot.source_kind,
                    error: slot.last_error().map(str::to_owned),
                });
            }
        }

        // 2. snapshot に載っていないユーザー配置 `.luau` も列挙
        for (stem, _) in list_user_script_stems(&self.scripts_dir) {
            let normalized_gear = if stem == BUILTIN_NANOKONTROL2_NAME {
                "nanokontrol".to_string()
            } else {
                stem.clone()
            };
            if seen.contains(&normalized_gear) || seen.contains(&stem) {
                continue;
            }
            if let Some(resolved) =
                resolve_script(&self.scripts_dir, &normalized_gear, &normalized_gear)
            {
                if seen_paths.contains(&resolved.display_path()) {
                    continue;
                }
                let slot = self
                    .slots
                    .entry(normalized_gear.clone())
                    .or_insert_with(|| GearSlot::new(normalized_gear.clone(), &resolved));
                slot.ensure_loaded(&resolved);
                seen.insert(normalized_gear.clone());
                seen_paths.insert(slot.display_path.clone());
                summaries.push(ScriptStatusSummary {
                    gear_id: normalized_gear,
                    path: slot.display_path.clone(),
                    source: slot.source_kind,
                    error: slot.last_error().map(str::to_owned),
                });
            }
        }

        // 3. ビルトイン nanokontrol2 がまだ出ていなければ常に表示
        if !seen.contains("nanokontrol")
            && !seen.contains(BUILTIN_NANOKONTROL2_NAME)
            && let Some(resolved) = resolve_script(&self.scripts_dir, "nanokontrol", "nanokontrol")
        {
            let slot = self
                .slots
                .entry("nanokontrol".to_string())
                .or_insert_with(|| GearSlot::new("nanokontrol".to_string(), &resolved));
            slot.ensure_loaded(&resolved);
            summaries.push(ScriptStatusSummary {
                gear_id: "nanokontrol".to_string(),
                path: slot.display_path.clone(),
                source: slot.source_kind,
                error: slot.last_error().map(str::to_owned),
            });
        }

        summaries.sort_by(|a, b| a.gear_id.cmp(&b.gear_id));
        summaries
    }

    /// Devices UI トグル解放用の対応 `gear_id` / `profile_id` 一覧を返す。
    pub fn supported_gears(&self, known_gears: &[(String, String)]) -> Vec<String> {
        let mut set: BTreeSet<String> = ["roto", "lpd8", "xtouch", "nanokontrol"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        for (gear_id, profile_id) in known_gears {
            if self.has_script(gear_id, profile_id) {
                set.insert(gear_id.clone());
                if !profile_id.is_empty() && profile_id != "generic" {
                    set.insert(profile_id.clone());
                }
            }
        }

        for (stem, _) in list_user_script_stems(&self.scripts_dir) {
            set.insert(stem);
        }

        set.into_iter().collect()
    }

    /// 1 機材の最新エラーを返す（テスト・診断用）。
    pub fn last_error(&self, gear_id: &str) -> Option<&str> {
        self.slots.get(gear_id).and_then(GearSlot::last_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{EditorSnapshot, LaneSnapshot, PinSnapshot};

    fn sample_state(active: Option<&str>) -> VpState {
        let mut pins: [Option<PinSnapshot>; 8] = Default::default();
        pins[0] = Some(PinSnapshot {
            slot: 1,
            address: "vp/lane/lead".into(),
            path: "/repos/vp".into(),
            color: "#44c2b5".into(),
            present: true,
            active: active == Some("vp/lane/lead"),
            needs_you: false,
        });
        pins[2] = Some(PinSnapshot {
            slot: 3,
            address: "vp/lane/sub".into(),
            path: "/repos/vp".into(),
            color: "#b78aee".into(),
            present: true,
            active: active == Some("vp/lane/sub"),
            needs_you: true,
        });
        VpState {
            active_lane: active.map(str::to_owned),
            pins,
            lanes: vec![
                LaneSnapshot {
                    address: "vp/lane/lead".into(),
                    repo: "vp".into(),
                    name: "lead".into(),
                    active: active == Some("vp/lane/lead"),
                    needs_you: false,
                },
                LaneSnapshot {
                    address: "vp/lane/sub".into(),
                    repo: "vp".into(),
                    name: "sub".into(),
                    active: active == Some("vp/lane/sub"),
                    needs_you: true,
                },
            ],
            editor: EditorSnapshot::default(),
        }
    }

    fn editor_state(bank_index: u8, bank_count: u8) -> VpState {
        let mut state = sample_state(Some("vp/lane/lead"));
        state.editor = EditorSnapshot {
            open: true,
            section: Some("THEME".into()),
            bank_index,
            bank_count,
            has_prev_bank: bank_index > 1,
            has_next_bank: bank_index > 0 && bank_index < bank_count,
        };
        state
    }

    fn nk(host: &mut MidiScriptHost, cc: u8, value: u8, state: &VpState) -> Vec<ScriptAction> {
        host.on_midi("nanokontrol", "nanokontrol", &[0xB0, cc, value], state)
    }

    #[test]
    fn builtin_nanokontrol2_routes_knobs_and_left_buttons_by_editor_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = MidiScriptHost::new(dir.path().to_path_buf());
        let closed = sample_state(Some("vp/lane/lead"));
        let open = editor_state(1, 2);

        // CYCLE (CC 46) は Editor の開閉に関わらず toggle_editor（押下エッジで 1 回）
        assert_eq!(
            nk(&mut host, 46, 127, &closed),
            vec![ScriptAction::ToggleEditor]
        );
        assert!(
            nk(&mut host, 46, 127, &closed).is_empty(),
            "押しっぱなしは無視"
        );
        assert!(nk(&mut host, 46, 0, &open).is_empty());
        assert_eq!(
            nk(&mut host, 46, 127, &open),
            vec![ScriptAction::ToggleEditor]
        );
        nk(&mut host, 46, 0, &open);

        // 閉じている時: ノブは従来どおり pane share、MARKER / ◀◀▶▶ は何もしない
        assert_eq!(
            nk(&mut host, 16, 127, &closed),
            vec![ScriptAction::SetPaneShare {
                pane_index: 0,
                share: 1.0
            }]
        );
        for cc in [61, 62, 43, 44] {
            assert!(
                nk(&mut host, cc, 127, &closed).is_empty(),
                "CC {cc} は閉じている時は無反応"
            );
            nk(&mut host, cc, 0, &closed);
        }

        // 開いている時: ノブ 1〜8 は set_editor_knob（slot は 1-based のまま）
        assert_eq!(
            nk(&mut host, 16, 127, &open),
            vec![ScriptAction::SetEditorKnob {
                slot: 1,
                value: 1.0
            }]
        );
        assert_eq!(
            nk(&mut host, 23, 0, &open),
            vec![ScriptAction::SetEditorKnob {
                slot: 8,
                value: 0.0
            }]
        );
        // MARKER ◀▶ = タブ、◀◀▶▶ = バンク（押下エッジで 1 回）
        assert_eq!(
            nk(&mut host, 61, 127, &open),
            vec![ScriptAction::StepEditorTab { delta: -1 }]
        );
        assert!(nk(&mut host, 61, 127, &open).is_empty());
        assert_eq!(
            nk(&mut host, 62, 127, &open),
            vec![ScriptAction::StepEditorTab { delta: 1 }]
        );
        assert_eq!(
            nk(&mut host, 43, 127, &open),
            vec![ScriptAction::StepEditorBank { delta: -1 }]
        );
        assert_eq!(
            nk(&mut host, 44, 127, &open),
            vec![ScriptAction::StepEditorBank { delta: 1 }]
        );

        // ◀◀ を押したまま閉じ、閉じている間に離しても、開き直した最初の押下は効く
        //（閉じている間も押下状態だけは追う — 追わないと held が残って 1 回飲まれる）
        assert_eq!(
            nk(&mut host, 43, 127, &open),
            vec![],
            "直前の押下が続いている間は発火しない"
        );
        assert!(nk(&mut host, 43, 0, &closed).is_empty());
        assert_eq!(
            nk(&mut host, 43, 127, &open),
            vec![ScriptAction::StepEditorBank { delta: -1 }]
        );

        // 常時有効: フェーダー / S ボタン / TRACK は Editor が開いていても従来どおり
        assert_eq!(
            nk(&mut host, 0, 127, &open),
            vec![ScriptAction::SetPaneShare {
                pane_index: 0,
                share: 1.0
            }]
        );
        assert_eq!(
            nk(&mut host, 33, 127, &open),
            vec![ScriptAction::SelectPin { slot: 2 }]
        );
        assert_eq!(
            nk(&mut host, 59, 127, &open),
            vec![ScriptAction::StepLane { delta: 1 }]
        );
    }

    #[test]
    fn builtin_nanokontrol2_lights_cycle_and_bank_leds_from_editor_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = MidiScriptHost::new(dir.path().to_path_buf());
        let led = |frames: &[Vec<u8>], cc: u8| -> Option<u8> {
            frames
                .iter()
                .find(|f| f.len() == 3 && f[0] == 0xB0 && f[1] == cc)
                .map(|f| f[2])
        };

        // 閉じている: S1..S8 の 8 本 + CYCLE / ◀◀ / ▶▶ の 3 本、全部消灯（S1 以外）
        let closed = sample_state(Some("vp/lane/lead"));
        let first = host.render_leds("nanokontrol", "nanokontrol", true, &closed);
        assert_eq!(first.len(), 11);
        assert_eq!(led(&first, 46), Some(0));
        assert_eq!(led(&first, 43), Some(0));
        assert_eq!(led(&first, 44), Some(0));

        // 開いて 1/2 バンク: CYCLE と ▶▶ だけ点く（差分は reconciler の key 順）
        let diff = host.render_leds("nanokontrol", "nanokontrol", true, &editor_state(1, 2));
        assert_eq!(diff, vec![vec![0xB0, 44, 127], vec![0xB0, 46, 127]]);

        // 2/2 バンク: ◀◀ 点灯、▶▶ 消灯
        let diff = host.render_leds("nanokontrol", "nanokontrol", true, &editor_state(2, 2));
        assert_eq!(diff, vec![vec![0xB0, 43, 127], vec![0xB0, 44, 0]]);

        // 閉じたら 3 本とも消える
        let diff = host.render_leds("nanokontrol", "nanokontrol", true, &closed);
        assert_eq!(diff, vec![vec![0xB0, 43, 0], vec![0xB0, 46, 0]]);
    }

    #[test]
    fn editor_actions_validate_arguments_and_state_editor_is_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let state = editor_state(2, 3);
        let ok = r#"
function on_midi(msg, state, act)
  assert(state.editor.open == true)
  assert(state.editor.section == "THEME")
  assert(state.editor.bank_index == 2 and state.editor.bank_count == 3)
  assert(state.editor.has_prev_bank and state.editor.has_next_bank)
  act:toggle_editor()
  act:step_editor_tab(-1)
  act:step_editor_bank(1)
  act:set_editor_knob(8, 1.7)
  act:set_editor_knob(1, -0.5)
end
"#;
        std::fs::write(dir.path().join("ok.luau"), ok).unwrap();
        let mut host = MidiScriptHost::new(dir.path().to_path_buf());
        assert_eq!(
            host.on_midi("ok", "ok", &[0xB0, 1, 1], &state),
            vec![
                ScriptAction::ToggleEditor,
                ScriptAction::StepEditorTab { delta: -1 },
                ScriptAction::StepEditorBank { delta: 1 },
                ScriptAction::SetEditorKnob {
                    slot: 8,
                    value: 1.0
                },
                ScriptAction::SetEditorKnob {
                    slot: 1,
                    value: 0.0
                },
            ],
            "value は 0..=1 にクランプされる"
        );

        // 閉じている state では section が nil、数値は 0
        let closed_check = r#"
function on_midi(msg, state, act)
  assert(state.editor.open == false)
  assert(state.editor.section == nil)
  assert(state.editor.bank_index == 0 and state.editor.bank_count == 0)
  act:toggle_editor()
end
"#;
        std::fs::write(dir.path().join("closed.luau"), closed_check).unwrap();
        assert_eq!(
            host.on_midi("closed", "closed", &[0xB0, 1, 1], &sample_state(None)),
            vec![ScriptAction::ToggleEditor]
        );

        for (name, body) in [
            ("slot0", "act:set_editor_knob(0, 0.5)"),
            ("slot9", "act:set_editor_knob(9, 0.5)"),
            ("nan", "act:set_editor_knob(1, 0/0)"),
            ("inf", "act:set_editor_knob(1, math.huge)"),
            ("tab_big", "act:step_editor_tab(4294967296)"),
            ("bank_big", "act:step_editor_bank(-4294967296)"),
            ("mutate", "state.editor.open = false"),
        ] {
            let src = format!("function on_midi(msg, state, act)\n  {body}\nend\n");
            std::fs::write(dir.path().join(format!("{name}.luau")), src).unwrap();
            assert!(
                host.on_midi(name, name, &[0xB0, 1, 1], &state).is_empty(),
                "{name} は action を出さない"
            );
            assert!(host.last_error(name).is_some(), "{name} はエラーとして残る");
        }
    }

    #[test]
    fn builtin_nanokontrol2_passes_syntax_check_and_handles_inputs_and_leds() {
        check_script_source(
            "@nanokontrol2.luau",
            crate::resolver::BUILTIN_NANOKONTROL2_SOURCE,
        )
        .expect("builtin nanokontrol2.luau must load cleanly");

        let dir = tempfile::tempdir().unwrap();
        let mut host = MidiScriptHost::new(dir.path().to_path_buf());
        let state = sample_state(Some("vp/lane/lead"));

        // S1 押下エッジ: 1 回だけ発火、リピート無視、解放後の再押下で再発火
        assert_eq!(
            host.on_midi("nanokontrol", "nanokontrol", &[0xB0, 32, 127], &state),
            vec![ScriptAction::SelectPin { slot: 1 }]
        );
        assert!(
            host.on_midi("nanokontrol", "nanokontrol", &[0xB0, 32, 127], &state)
                .is_empty()
        );
        assert!(
            host.on_midi("nanokontrol", "nanokontrol", &[0xB0, 32, 0], &state)
                .is_empty()
        );
        assert_eq!(
            host.on_midi("nanokontrol", "nanokontrol", &[0xB0, 32, 64], &state),
            vec![ScriptAction::SelectPin { slot: 1 }]
        );

        // TRACK ◀ / ▶ (CC 58 / 59)
        assert_eq!(
            host.on_midi("nanokontrol", "nanokontrol", &[0xB0, 58, 127], &state),
            vec![ScriptAction::StepLane { delta: -1 }]
        );
        assert_eq!(
            host.on_midi("nanokontrol", "nanokontrol", &[0xB0, 59, 127], &state),
            vec![ScriptAction::StepLane { delta: 1 }]
        );

        // フェーダー 1 (CC 0) & ノブ 8 (CC 23) → 0-based pane_index 0 / 7
        let fader = host.on_midi("nanokontrol", "nanokontrol", &[0xB0, 0, 127], &state);
        assert_eq!(
            fader,
            vec![ScriptAction::SetPaneShare {
                pane_index: 0,
                share: 1.0
            }]
        );
        let knob = host.on_midi("nanokontrol", "nanokontrol", &[0xB0, 23, 0], &state);
        assert_eq!(
            knob,
            vec![ScriptAction::SetPaneShare {
                pane_index: 7,
                share: 0.0
            }]
        );

        // Ch2 は無視
        assert!(
            host.on_midi("nanokontrol", "nanokontrol", &[0xB1, 32, 127], &state)
                .is_empty()
        );

        // LED 初回投影: S1 のみ 127、S2..S8 は 0、Editor の 3 本は消灯（計 11 本）
        let leds = host.render_leds("nanokontrol", "nanokontrol", true, &state);
        assert_eq!(leds.len(), 11, "S1..S8 + CYCLE / ◀◀ / ▶▶");
        assert_eq!(leds[0], vec![0xB0, 32, 127]);
        for (i, led) in leds.iter().enumerate().take(8).skip(1) {
            assert_eq!(*led, vec![0xB0, 32 + i as u8, 0]);
        }

        // 同状態なら差分 0
        assert!(
            host.render_leds("nanokontrol", "nanokontrol", true, &state)
                .is_empty()
        );

        // active_lane が pin #3 に移ったら S1 消灯 + S3 点灯の 2 本だけ
        let next_state = sample_state(Some("vp/lane/sub"));
        let diff = host.render_leds("nanokontrol", "nanokontrol", true, &next_state);
        assert_eq!(diff, vec![vec![0xB0, 32, 0], vec![0xB0, 34, 127]]);

        // reset_gear で held 状態も LED 投影もリセットされる
        host.on_midi("nanokontrol", "nanokontrol", &[0xB0, 33, 127], &next_state);
        host.reset_gear("nanokontrol");
        assert_eq!(
            host.on_midi("nanokontrol", "nanokontrol", &[0xB0, 33, 127], &next_state),
            vec![ScriptAction::SelectPin { slot: 2 }],
            "reset_gear 後は held が消えて再押下扱いになる"
        );
        assert_eq!(
            host.render_leds("nanokontrol", "nanokontrol", true, &next_state)
                .len(),
            11,
            "reset_gear 後は全 11 本を再送する"
        );
    }

    #[test]
    fn sandbox_blocks_infinite_loops_and_keeps_daemon_alive() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("zenith2.luau");
        std::fs::write(
            &script,
            "function on_midi(msg, state, act)\n  while true do end\nend\n",
        )
        .unwrap();

        let mut host = MidiScriptHost::new(dir.path().to_path_buf());
        let state = sample_state(None);
        let actions = host.on_midi("zenith2", "zenith2", &[0xB0, 1, 127], &state);
        assert!(actions.is_empty());
        assert!(
            host.last_error("zenith2").is_some(),
            "無限ループは中断されて last_error に残る"
        );
    }

    #[test]
    fn sandbox_blocks_memory_exhaustion_and_disallows_state_mutation_and_unsafe_io() {
        // メモリ上限超過（4 MiB 超の巨大文字列確保）
        let oom = "function on_midi()\n  local s = 'x'\n  for i = 1, 30 do s = s .. s end\nend\n";
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("oom.luau"), oom).unwrap();
        let mut host = MidiScriptHost::new(dir.path().to_path_buf());
        let state = sample_state(None);
        assert!(host.on_midi("oom", "oom", &[0xB0, 1, 1], &state).is_empty());
        assert!(host.last_error("oom").is_some(), "メモリ上限超過を捕捉");

        // io / os.execute 不在 & state 読み取り専用
        let io_check = r#"
function on_midi(msg, state, act)
  assert(io == nil, "io must not exist")
  assert(os == nil or os.execute == nil, "os.execute must not exist")
  act:select_lane("vp/lane/lead")
end
"#;
        check_script_source("@safe.luau", io_check).unwrap();
        std::fs::write(dir.path().join("safe.luau"), io_check).unwrap();
        assert_eq!(
            host.on_midi("safe", "safe", &[0xB0, 1, 1], &state),
            vec![ScriptAction::SelectLane {
                address: "vp/lane/lead".into()
            }]
        );

        // state テーブルへの書き込みは拒否される
        let mutate_state =
            "function on_midi(msg, state, act)\n  state.active_lane = 'hacked'\nend\n";
        std::fs::write(dir.path().join("mut.luau"), mutate_state).unwrap();
        assert!(host.on_midi("mut", "mut", &[0xB0, 1, 1], &state).is_empty());
        assert!(
            host.last_error("mut").is_some(),
            "readonly state 変更を拒否"
        );
    }

    #[test]
    fn hot_reload_preserves_previous_vm_on_syntax_error_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("zenith2.luau");
        std::fs::write(
            &script,
            "function on_midi(msg, state, act)\n  act:select_pin(1)\nend\n",
        )
        .unwrap();

        let mut host = MidiScriptHost::new(dir.path().to_path_buf());
        let state = sample_state(None);
        assert_eq!(
            host.on_midi("zenith2", "zenith2", &[0xB0, 1, 127], &state),
            vec![ScriptAction::SelectPin { slot: 1 }]
        );
        assert_eq!(host.last_error("zenith2"), None);

        // 壊れたスクリプトに書き換え（長さも変えて確実に変更検知）
        std::fs::write(&script, "function on_midi( BROKEN SYNTAX !!!").unwrap();
        assert_eq!(
            host.on_midi("zenith2", "zenith2", &[0xB0, 1, 127], &state),
            vec![ScriptAction::SelectPin { slot: 1 }],
            "壊れた再読込では直前の正常 VM を保持する"
        );
        let err = host.last_error("zenith2").expect("error recorded");
        assert!(
            err.contains("zenith2.luau"),
            "エラーにファイル名を含む: {err}"
        );

        // 正常スクリプトへ修正すると自動復帰してエラー解除
        std::fs::write(
            &script,
            "function on_midi(msg, state, act)\n  act:select_pin(4)\nend\n-- fixed",
        )
        .unwrap();
        assert_eq!(
            host.on_midi("zenith2", "zenith2", &[0xB0, 1, 127], &state),
            vec![ScriptAction::SelectPin { slot: 4 }]
        );
        assert_eq!(host.last_error("zenith2"), None);
    }

    #[test]
    fn supported_gears_includes_builtin_and_user_scripts_and_generic_gears() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zenith2.luau"), "-- zenith").unwrap();
        std::fs::write(dir.path().join("generic_My_Synth.luau"), "-- generic").unwrap();

        let host = MidiScriptHost::new(dir.path().to_path_buf());
        let known = vec![
            ("nanokontrol".to_string(), "nanokontrol".to_string()),
            ("generic:My Synth".to_string(), "generic".to_string()),
            ("minilab".to_string(), "minilab".to_string()),
        ];
        let gears = host.supported_gears(&known);
        assert!(gears.contains(&"roto".to_string()));
        assert!(gears.contains(&"lpd8".to_string()));
        assert!(gears.contains(&"xtouch".to_string()));
        assert!(gears.contains(&"nanokontrol".to_string()));
        assert!(gears.contains(&"zenith2".to_string()));
        assert!(gears.contains(&"generic:My Synth".to_string()));
        assert!(!gears.contains(&"generic".to_string()));
        assert!(!gears.contains(&"minilab".to_string()));

        // generic:My Synth と generic_My_Synth.luau が重複サマリにならないこと
        let mut host = host;
        let summaries = host.status_summaries(&known);
        let generic_entries: Vec<_> = summaries
            .iter()
            .filter(|s| s.path.ends_with("generic_My_Synth.luau"))
            .collect();
        assert_eq!(generic_entries.len(), 1);
        assert_eq!(generic_entries[0].gear_id, "generic:My Synth");
    }
}
