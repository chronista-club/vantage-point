//! Composer 直上の 1 行 Engine Control Strip。
//!
//! - Strip と入力欄は落ち着いた面（`surface_bg_subtle`）の 1 つの固定エリア。応答中・思考中・tool
//!   実行中だけ、エリア上縁を 1 本の淡い光が左端から右端へ横切る（[`render_composer_sweep_band`]）
//! - 左に Context スピードメーター（下部の欠けた 270° ドーナツの 2 層の弧 + `{pct}%`、70% / 85% で色が変わる）
//! - その右に Agent アイコンと、engine の設定を地トーンの常時チップで並べる
//!   （Claude / VP Code: Model / Effort / Permission、Claude はさらに Style / MCP、Codex: Model / Effort / Permissions、
//!   ACP: 動的 options、候補が未着なら読み取り専用ラベル）
//! - チップを押すとその場で上向きに選択肢が開き、1 クリックで適用して閉じる。Codex の
//!   `full-access` は確認を挟む
//!
//! どのチップを出すか（[`build_engine_strip`]）は純粋関数で、適用（[`apply_engine_chip`]）と描画から分ける。

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoPill, CreoPillSize, CreoPillVariant, CreoSurface, SurfaceElevation,
    SurfacePadding, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, InteractiveElement, IntoElement, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, div,
};
use serde_json::Value;

use super::model::{
    AcpConfigOption, AcpConfigView, ChatState, CodexModel, ConversationStatusKind,
    build_acp_settings_payload, build_claude_settings_payload, build_codex_settings_payload,
    build_vpcode_settings_payload,
};
use crate::daemon_wire::LaneSessionEntryWire;
use crate::ui::VpShell;
use crate::ui::ambient_path::{
    AmbientFlowActivity, AmbientTuning, render_context_speedometer_gauge, render_sweep_band,
};

/// Context 使用率の色の段階。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextGaugeTone {
    /// 70% 未満。
    Normal,
    /// 70% 以上 85% 未満。
    Elevated,
    /// 85% 以上。
    Critical,
}

/// 使用率から色の段階を決める。
#[must_use]
pub(crate) fn context_gauge_tone(pct: u8) -> ContextGaugeTone {
    match pct {
        0..70 => ContextGaugeTone::Normal,
        70..85 => ContextGaugeTone::Elevated,
        _ => ContextGaugeTone::Critical,
    }
}

/// Composer 上縁のスイープの状態。lane が `needs_you`（応答待ち・未読 wire）か会話が応答待ち
/// （`Awaiting`）なら `NeedsYou`（引力で視線を誘導）、それ以外は [`engine_strip_activity`]。
#[must_use]
pub(crate) fn composer_sweep_activity(
    chat: &ChatState,
    lane_needs_you: bool,
) -> AmbientFlowActivity {
    if lane_needs_you || chat.derive_status().kind == ConversationStatusKind::Awaiting {
        AmbientFlowActivity::NeedsYou
    } else {
        engine_strip_activity(chat)
    }
}

/// Composer 固定エリアの状態（応答中・思考中・tool 実行中は `Active` でスイープが通り、それ以外は静止）。
#[must_use]
pub(crate) fn engine_strip_activity(chat: &ChatState) -> AmbientFlowActivity {
    if chat.is_streaming
        || matches!(
            chat.derive_status().kind,
            ConversationStatusKind::Streaming
                | ConversationStatusKind::Thinking
                | ConversationStatusKind::Tool
        )
    {
        AmbientFlowActivity::Active
    } else {
        AmbientFlowActivity::Calm
    }
}

/// チップの選択肢 1 つ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EngineChipOption {
    pub(crate) value: String,
    pub(crate) label: String,
    /// 選べない理由（Codex の permission 候補など）。
    pub(crate) disabled_reason: Option<String>,
}

impl EngineChipOption {
    fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            disabled_reason: None,
        }
    }
}

/// チップで選んだ値をどう適用するか。
#[derive(Debug, Clone)]
pub(crate) enum EngineChipApply {
    /// ACP の config option（`agy` / `grok` / `opencode` / `muse`）。
    Acp {
        agent: String,
        opt_id: String,
        snapshot: Vec<AcpConfigOption>,
    },
    /// Claude の保存済み設定のうち `key` だけを変える。
    Claude {
        key: &'static str,
        settings: Option<Value>,
    },
    /// 選択肢でなく MCP パネルを開く。
    ClaudeMcp,
    VpcodeModel,
    /// Claude / VP Code の permission mode。
    Permission,
    /// Codex のモデル（選んだモデルの既定 effort と一緒に送る）。
    CodexModel {
        models: Vec<CodexModel>,
    },
    CodexEffort {
        model: String,
    },
    /// Codex の permissions（`full-access` は確認を挟む）。
    CodexPermission {
        thread_id: String,
    },
    /// Codex の permission 候補がまだ無い。押すと候補を取りに行く。
    CodexLoadPermissions {
        thread_id: String,
    },
    /// 候補が未着。値を見せるだけ。
    ReadOnly,
}

/// Strip に並べるチップ 1 つ。
#[derive(Debug, Clone)]
pub(crate) struct EngineChip {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) current: String,
    pub(crate) current_value: Option<String>,
    pub(crate) options: Vec<EngineChipOption>,
    pub(crate) apply: EngineChipApply,
}

impl EngineChip {
    /// 押して何かが起きるか（選択肢を開く、または候補を取りに行く）。
    #[must_use]
    pub(crate) fn is_interactive(&self) -> bool {
        match self.apply {
            EngineChipApply::ReadOnly => false,
            EngineChipApply::CodexLoadPermissions { .. } | EngineChipApply::ClaudeMcp => true,
            _ => !self.options.is_empty(),
        }
    }
}

/// Strip に添える短い通知（ACP / Codex の設定エラーなど）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EngineStripNotice {
    pub(crate) message: String,
    pub(crate) is_error: bool,
}

/// Strip に出すもの一式。
#[derive(Debug, Clone, Default)]
pub(crate) struct EngineStripModel {
    pub(crate) agent: String,
    /// 先頭のブランド色アイコンを決める model 名（モデル名優先。分からなければ agent に倒す）。
    pub(crate) brand_model: Option<String>,
    pub(crate) chips: Vec<EngineChip>,
    pub(crate) notices: Vec<EngineStripNotice>,
}

/// `current_value` に合う選択肢のラベル（無ければ先頭、空なら値そのもの）。
fn label_for(options: &[EngineChipOption], current_value: &str) -> String {
    options
        .iter()
        .find(|o| o.value == current_value)
        .or_else(|| options.first())
        .map_or_else(|| current_value.to_string(), |o| o.label.clone())
}

/// session と会話の状態から、Strip に並べるチップを決める。
#[must_use]
pub(crate) fn build_engine_strip(
    entry: Option<&LaneSessionEntryWire>,
    chat: &ChatState,
) -> EngineStripModel {
    let agent = entry.map(|e| e.agent.clone()).unwrap_or_default();
    let brand_model = crate::ui::lanes_panel::resolve_session_model_label(
        Some(agent.trim()).filter(|a| !a.is_empty()),
        entry,
        Some(chat),
    );
    let mut model = EngineStripModel {
        agent: agent.clone(),
        brand_model,
        ..EngineStripModel::default()
    };

    // 1. ACP の動的 options
    if let Some(acp_val) = entry.and_then(|e| e.acp_config.as_ref())
        && let Ok(acp) = serde_json::from_value::<AcpConfigView>(acp_val.clone())
    {
        if let Some(err) = acp.error.as_deref() {
            model.notices.push(EngineStripNotice {
                message: err.to_string(),
                is_error: true,
            });
        }
        if let Some(notice) = acp.notice.as_ref() {
            model.notices.push(EngineStripNotice {
                message: notice.message.clone(),
                is_error: false,
            });
        }
        for opt in acp.options.iter().filter(|o| !o.choices.is_empty()) {
            let options: Vec<EngineChipOption> = opt
                .choices
                .iter()
                .map(|c| EngineChipOption::new(c.value.clone(), c.name.clone()))
                .collect();
            model.chips.push(EngineChip {
                id: format!("acp:{}", opt.id),
                title: opt.name.clone(),
                current: label_for(&options, &opt.current_value),
                current_value: Some(opt.current_value.clone()),
                options,
                apply: EngineChipApply::Acp {
                    agent: agent.clone(),
                    opt_id: opt.id.clone(),
                    snapshot: acp.options.clone(),
                },
            });
        }
    }

    // 2. Claude / VP Code の候補（session の roster から）
    if let Some(entry) = entry {
        let setting = |key: &str| -> String {
            entry
                .settings
                .as_ref()
                .and_then(|v| v.get(agent.as_str()))
                .and_then(|o| o.get(key))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        if !entry.model_choices.is_empty() && matches!(agent.as_str(), "claude" | "vpcode") {
            let options: Vec<EngineChipOption> = entry
                .model_choices
                .iter()
                .map(|c| EngineChipOption::new(c.value.clone(), c.label.clone()))
                .collect();
            let current_value = setting("model");
            // 既定（空値）のときは、session_init で分かった実際のモデルも添える
            let mut current = label_for(&options, &current_value);
            if current_value.is_empty()
                && let Some(running) = chat.header_model.as_deref().filter(|s| !s.is_empty())
            {
                current = format!("{current} · {running}");
            }
            model.chips.push(EngineChip {
                id: "model".into(),
                title: "Model".into(),
                current,
                current_value: Some(current_value),
                options,
                apply: if agent == "vpcode" {
                    EngineChipApply::VpcodeModel
                } else {
                    EngineChipApply::Claude {
                        key: "model",
                        settings: entry.settings.clone(),
                    }
                },
            });
        }
        if !entry.effort_choices.is_empty() && agent == "claude" {
            let options: Vec<EngineChipOption> = entry
                .effort_choices
                .iter()
                .map(|c| EngineChipOption::new(c.value.clone(), c.label.clone()))
                .collect();
            let current_value = setting("effort");
            model.chips.push(EngineChip {
                id: "effort".into(),
                title: "Effort".into(),
                current: label_for(&options, &current_value),
                current_value: Some(current_value),
                options,
                apply: EngineChipApply::Claude {
                    key: "effort",
                    settings: entry.settings.clone(),
                },
            });
        }
        if !entry.output_style_choices.is_empty() && agent == "claude" {
            let options: Vec<EngineChipOption> = entry
                .output_style_choices
                .iter()
                .map(|c| EngineChipOption::new(c.value.clone(), c.label.clone()))
                .collect();
            let current_value = setting("output_style");
            model.chips.push(EngineChip {
                id: "output-style".into(),
                title: "Style".into(),
                current: label_for(&options, &current_value),
                current_value: Some(current_value),
                options,
                apply: EngineChipApply::Claude {
                    key: "output_style",
                    settings: entry.settings.clone(),
                },
            });
        }
        if !entry.permission_choices.is_empty() {
            let options: Vec<EngineChipOption> = entry
                .permission_choices
                .iter()
                .map(|c| EngineChipOption::new(c.value.clone(), c.label.clone()))
                .collect();
            let current_value = chat.permission_mode.clone().unwrap_or_default();
            model.chips.push(EngineChip {
                id: "permission".into(),
                title: "Permission".into(),
                current: label_for(&options, &current_value),
                current_value: Some(current_value),
                options,
                apply: EngineChipApply::Permission,
            });
        }
    }

    // 3. Codex の live config
    if let Some(cfg) = chat.codex_config.as_ref() {
        if let Some(err) = cfg
            .error
            .as_deref()
            .or(chat.codex_settings_error.as_deref())
        {
            model.notices.push(EngineStripNotice {
                message: err.to_string(),
                is_error: true,
            });
        }
        if let Some(first) = cfg.models.first() {
            let cur_model = cfg
                .selection
                .as_ref()
                .map(|s| s.model.as_str())
                .or(cfg.model.as_deref())
                .unwrap_or(first.model.as_str());
            let active_model = cfg
                .models
                .iter()
                .find(|m| m.model == cur_model)
                .unwrap_or(first);
            let model_options: Vec<EngineChipOption> = cfg
                .models
                .iter()
                .map(|m| EngineChipOption::new(m.model.clone(), m.label.clone()))
                .collect();
            model.chips.push(EngineChip {
                id: "codex-model".into(),
                title: "Model".into(),
                current: label_for(&model_options, &active_model.model),
                current_value: Some(active_model.model.clone()),
                options: model_options,
                apply: EngineChipApply::CodexModel {
                    models: cfg.models.clone(),
                },
            });
            if !active_model.efforts.is_empty() {
                let cur_effort = cfg
                    .selection
                    .as_ref()
                    .map(|s| s.effort.as_str())
                    .or(cfg.effort.as_deref())
                    .unwrap_or(active_model.default_effort.as_str())
                    .to_string();
                let options: Vec<EngineChipOption> = active_model
                    .efforts
                    .iter()
                    .map(|e| EngineChipOption::new(e.clone(), e.clone()))
                    .collect();
                model.chips.push(EngineChip {
                    id: "codex-effort".into(),
                    title: "Effort".into(),
                    current: label_for(&options, &cur_effort),
                    current_value: Some(cur_effort),
                    options,
                    apply: EngineChipApply::CodexEffort {
                        model: active_model.model.clone(),
                    },
                });
            }
        }
        if let Some(thread_id) = chat
            .history_thread_id
            .clone()
            .or_else(|| chat.header_session_id.clone())
        {
            match cfg.permission_choices.as_ref().filter(|c| !c.is_empty()) {
                Some(choices) => {
                    let options: Vec<EngineChipOption> = choices
                        .iter()
                        .map(|c| EngineChipOption {
                            value: c.id.clone(),
                            label: c.label.clone(),
                            disabled_reason: c.disabled_reason.clone(),
                        })
                        .collect();
                    let current_value = cfg
                        .current_permission_choice_id()
                        .map(str::to_string)
                        .unwrap_or_default();
                    let current = options
                        .iter()
                        .find(|o| o.value == current_value)
                        .map_or_else(|| "—".to_string(), |o| o.label.clone());
                    model.chips.push(EngineChip {
                        id: "codex-perm".into(),
                        title: "Permissions".into(),
                        current,
                        current_value: Some(current_value),
                        options,
                        apply: EngineChipApply::CodexPermission { thread_id },
                    });
                }
                None => model.chips.push(EngineChip {
                    id: "codex-perm".into(),
                    title: "Permissions".into(),
                    // 候補が未着でも、適用済みの mode が分かっていればそれを見せる
                    current: chat
                        .permission_mode
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "読み込む".into()),
                    current_value: None,
                    options: Vec::new(),
                    apply: EngineChipApply::CodexLoadPermissions { thread_id },
                }),
            }
        }
    }

    // 4. 候補が未着でも、分かっている値は読み取り専用で見せる
    let has_chip = |model: &EngineStripModel, ids: &[&str]| {
        model.chips.iter().any(|c| ids.contains(&c.id.as_str()))
            || model
                .chips
                .iter()
                .any(|c| matches!(c.apply, EngineChipApply::Acp { .. }))
    };
    if !has_chip(&model, &["model", "codex-model"])
        && let Some(m) = chat.header_model.as_deref().filter(|s| !s.is_empty())
    {
        model.chips.insert(
            0,
            EngineChip {
                id: "model".into(),
                title: "Model".into(),
                current: m.to_string(),
                current_value: Some(m.to_string()),
                options: Vec::new(),
                apply: EngineChipApply::ReadOnly,
            },
        );
    }
    if !has_chip(&model, &["permission", "codex-perm"])
        && let Some(pm) = chat.permission_mode.as_deref().filter(|s| !s.is_empty())
    {
        model.chips.push(EngineChip {
            id: "permission".into(),
            title: "Permission".into(),
            current: pm.to_string(),
            current_value: Some(pm.to_string()),
            options: Vec::new(),
            apply: EngineChipApply::ReadOnly,
        });
    }

    model
}

fn mcp_chip(state: &super::mcp_panel::McpPaneState) -> EngineChip {
    EngineChip {
        id: "mcp".into(),
        title: "MCP".into(),
        current: state.summary(),
        current_value: None,
        options: Vec::new(),
        apply: EngineChipApply::ClaudeMcp,
    }
}

/// Codex の permission で、適用前に確認を挟む選択肢か。
#[must_use]
pub(crate) fn codex_permission_needs_confirmation(choice_id: &str) -> bool {
    choice_id == "full-access"
}

/// 開いているピッカーが、この `(lane, session)` のこのチップか。
#[must_use]
pub(crate) fn is_chip_open(
    open: Option<&(String, u32, String)>,
    lane: &str,
    session_key: u32,
    chip_id: &str,
) -> bool {
    open.is_some_and(|(l, s, c)| l == lane && *s == session_key && c == chip_id)
}

/// チップで選んだ値を適用する。
pub(crate) fn apply_engine_chip(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    apply: &EngineChipApply,
    value: &str,
    cx: &mut Context<VpShell>,
) {
    let lane_owned = lane.to_string();
    match apply {
        EngineChipApply::Acp {
            agent,
            opt_id,
            snapshot,
        } => {
            if let Some(payload) = build_acp_settings_payload(agent, snapshot, opt_id, value) {
                shell.set_conversation_settings(lane_owned, session_key, payload, None, cx);
            }
        }
        EngineChipApply::Claude { key, settings } => {
            let payload = build_claude_settings_payload(settings.as_ref(), key, value);
            shell.set_conversation_settings(lane_owned, session_key, payload, None, cx);
        }
        EngineChipApply::VpcodeModel => {
            let payload = build_vpcode_settings_payload(value);
            shell.set_conversation_settings(lane_owned, session_key, payload, None, cx);
        }
        EngineChipApply::Permission => {
            shell.set_permission_mode(lane_owned, session_key, value.to_string(), cx);
        }
        EngineChipApply::CodexModel { models } => {
            if let Some(m) = models.iter().find(|m| m.model == value) {
                let payload = build_codex_settings_payload(&m.model, &m.default_effort);
                shell.set_codex_settings(lane_owned, session_key, payload, cx);
            }
        }
        EngineChipApply::CodexEffort { model } => {
            let payload = build_codex_settings_payload(model, value);
            shell.set_codex_settings(lane_owned, session_key, payload, cx);
        }
        EngineChipApply::CodexPermission { thread_id } => {
            if codex_permission_needs_confirmation(value) {
                shell.chat_ui.pending_codex_full_access =
                    Some((lane_owned, session_key, thread_id.clone()));
                cx.notify();
            } else {
                shell.chat_ui.pending_codex_full_access = None;
                shell.send_codex_input(
                    lane_owned,
                    session_key,
                    thread_id.clone(),
                    serde_json::json!({ "kind": "permissions", "choice": value }),
                    cx,
                );
            }
        }
        EngineChipApply::CodexLoadPermissions { thread_id } => {
            shell.send_codex_input(
                lane_owned,
                session_key,
                thread_id.clone(),
                serde_json::json!({ "kind": "permission_options" }),
                cx,
            );
        }
        EngineChipApply::ClaudeMcp | EngineChipApply::ReadOnly => {}
    }
}

/// 地トーンの常時チップ（`Model gpt-6` のように、見出しは薄く値は少し濃く）。
fn render_chip(
    chip: &EngineChip,
    lane: &str,
    session_key: u32,
    is_open: bool,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let interactive = chip.is_interactive();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let mut el = div()
        .id(SharedString::from(format!(
            "engine-chip-{session_key}-{}",
            chip.id
        )))
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "{}: {}",
            chip.title, chip.current
        )))
        .flex_shrink(1.0)
        .min_w_0()
        .h(logical_px(20.0))
        .px(logical_px(6.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .overflow_hidden()
        .child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(10.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(chip.title.clone())),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(chip.current.clone())),
        );
    if is_open {
        el = el.bg(to_rgba(theme.surface_bg_emphasis));
    }
    if !interactive {
        return el.into_any_element();
    }
    el = el.cursor_pointer().hover(move |s| s.bg(hover_bg)).child(
        CreoIcon::new(if is_open {
            CreoIconName::ChevronDown
        } else {
            CreoIconName::ChevronUp
        })
        .size(CreoIconSize::Xs)
        .color(to_hsla(theme.text_tertiary)),
    );
    let lane_owned = lane.to_string();
    let chip_id = chip.id.clone();
    let apply = chip.apply.clone();
    el.on_click(cx.listener(move |shell, _ev, _win, cx| {
        if let EngineChipApply::CodexLoadPermissions { .. } = apply {
            apply_engine_chip(shell, &lane_owned, session_key, &apply, "", cx);
            return;
        }
        let key = (lane_owned.clone(), session_key, chip_id.clone());
        shell.chat_ui.engine_strip_open = if shell.chat_ui.engine_strip_open.as_ref() == Some(&key)
        {
            None
        } else {
            if matches!(apply, EngineChipApply::ClaudeMcp) {
                shell.load_mcp_status(&lane_owned, session_key, cx);
            }
            Some(key)
        };
        cx.notify();
    }))
    .into_any_element()
}

/// 開いているチップの選択肢（Strip の上に開く）。1 クリックで適用して閉じる。
fn render_chip_picker(
    chip: &EngineChip,
    lane: &str,
    session_key: u32,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let mut choices = div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));
    let mut disabled_notes = Vec::new();
    for opt in &chip.options {
        if let Some(reason) = opt.disabled_reason.as_deref() {
            disabled_notes.push(format!("{}: {reason}", opt.label));
        }
        let selected = chip.current_value.as_deref() == Some(opt.value.as_str());
        let lane_owned = lane.to_string();
        let value = opt.value.clone();
        let apply = chip.apply.clone();
        choices = choices.child(
            CreoButton::new(
                SharedString::from(format!(
                    "engine-pick-{session_key}-{}-{}",
                    chip.id, opt.value
                )),
                SharedString::from(opt.label.clone()),
            )
            .variant(CreoButtonVariant::Secondary)
            .size(CreoButtonSize::S)
            .selected(selected)
            .disabled(opt.disabled_reason.is_some())
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.chat_ui.engine_strip_open = None;
                apply_engine_chip(shell, &lane_owned, session_key, &apply, &value, cx);
                cx.notify();
            })),
        );
    }
    let mut panel = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(4.0))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(chip.title.clone())),
        )
        .child(choices);
    if !disabled_notes.is_empty() {
        panel = panel.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(disabled_notes.join(" / "))),
        );
    }
    CreoSurface::new()
        .elevation(SurfaceElevation::Emphasis)
        .padding(SurfacePadding::Xs)
        .map_div(|d| d.w_full())
        .child(panel)
        .into_any_element()
}

/// Codex `full-access` の確認。
fn render_full_access_confirm(
    lane: &str,
    session_key: u32,
    thread_id: &str,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let confirm_lane = lane.to_string();
    let confirm_tid = thread_id.to_string();
    CreoSurface::new()
        .elevation(SurfaceElevation::Emphasis)
        .padding(SurfacePadding::Xs)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(
            CreoPill::new("フルアクセスはファイルとネットワークの制限を外します。適用しますか？")
                .variant(CreoPillVariant::Warning)
                .size(CreoPillSize::S),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoButton::new(
                        SharedString::from(format!("codex-full-access-confirm-{session_key}")),
                        "フルアクセスを適用",
                    )
                    .variant(CreoButtonVariant::Danger)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.chat_ui.pending_codex_full_access = None;
                        shell.send_codex_input(
                            confirm_lane.clone(),
                            session_key,
                            confirm_tid.clone(),
                            serde_json::json!({
                                "kind": "permissions",
                                "choice": "full-access",
                                "confirmed": true,
                            }),
                            cx,
                        );
                    })),
                )
                .child(
                    CreoButton::new(
                        SharedString::from(format!("codex-full-access-cancel-{session_key}")),
                        "キャンセル",
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                        shell.chat_ui.pending_codex_full_access = None;
                        cx.notify();
                    })),
                ),
        )
        .into_any_element()
}

/// Composer 固定エリアの上縁の極細帯。応答中・思考中・tool 実行中・応答待ちだけ、`vp-rhythm` の
/// 向き（既定は左端から右端）へ 1 本の淡い光が横切る（応答待ちは引力で加速。待機中は何も描かず、
/// 面の差だけの静かな固定エリア）。
pub(crate) fn render_composer_sweep_band(
    shell: &VpShell,
    lane: &str,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let metrics = crate::ui::editor_host::read_editor_metrics(&shell.editor_host, cx);
    let tuning = AmbientTuning::from_metrics(&metrics, cx.creo_reduced_motion());
    let lane_needs_you = crate::ui::lanes_panel::is_lane_key_needs_you(
        &shell.ui.sidebar_state,
        &shell.ui.wire_unread_counts,
        lane,
    );
    render_sweep_band(
        2.0,
        to_rgba(theme.brand_primary),
        composer_sweep_activity(chat, lane_needs_you),
        tuning,
    )
}

/// `1048576` → `1,048,576`。
fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// 内訳の 1 行。知らない項目は engine の表示名のまま出す。
fn context_category_line(c: &crate::chat::model::ContextCategory, window: u64) -> String {
    let label = match c.id.as_str() {
        "system_prompt" => "システムプロンプト",
        "system_tools" => "ツール",
        "mcp_tools" => "MCP ツール",
        "mcp_instructions" => "MCP の説明",
        "custom_agents" => "カスタムエージェント",
        "memory_files" => "メモリファイル",
        "skills" => "スキル",
        "messages" => "会話",
        "autocompact_buffer" => "自動圧縮の予約",
        "free_space" => "空き",
        "system_tools_deferred" => "ツール",
        "mcp_tools_deferred" => "MCP ツール",
        _ => c.name.as_str(),
    };
    let tokens = group_digits(c.tokens);
    if c.kind == "deferred" {
        return format!("{label} {tokens}（未ロード・合計外）");
    }
    let pct = c.tokens as f64 / window.max(1) as f64 * 100.0;
    format!("{label} {tokens}（{pct:.1}%）")
}

/// Context メーターの hover に出す行。内訳は engine が報告した項目だけ。
fn context_detail_lines(chat: &ChatState) -> Vec<String> {
    let (Some(tokens), Some(window)) = (chat.context_tokens, chat.context_window) else {
        return Vec::new();
    };
    let mut lines = vec![format!(
        "Context {} / {} tokens",
        group_digits(tokens),
        group_digits(window)
    )];
    if let Some(usage) = &chat.turn_usage {
        lines.extend(
            [
                ("入力", usage.input_tokens),
                ("出力", usage.output_tokens),
                ("思考", usage.thought_tokens),
                ("キャッシュ読取", usage.cached_read_tokens),
            ]
            .into_iter()
            .filter_map(|(label, n)| n.map(|n| format!("{label} {}", group_digits(n)))),
        );
    }
    lines.extend(
        chat.context_breakdown
            .iter()
            .filter(|c| c.tokens > 0)
            .map(|c| context_category_line(c, window)),
    );
    lines
}

struct ContextDetails(Vec<String>);

impl gpui::Render for ContextDetails {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.creo_theme_for_window(window);
        div()
            .flex()
            .flex_col()
            .gap(logical_px(2.0))
            .px(logical_px(6.0))
            .py(logical_px(3.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(to_rgba(theme.surface_surface))
            .border_1()
            .border_color(to_rgba(theme.surface_border))
            .shadow_sm()
            .text_size(logical_px(10.5))
            .text_color(to_rgba(theme.text_primary))
            .children(self.0.iter().cloned().map(SharedString::from))
    }
}

/// Composer 直上の Engine Control Strip（固定エリアの背景は呼び出し側が敷く）。
pub(crate) fn render_engine_strip(
    shell: &VpShell,
    lane: &str,
    session_key: u32,
    entry: Option<&LaneSessionEntryWire>,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let mut model = build_engine_strip(entry, chat);
    let mcp = shell
        .chat_ui
        .mcp_panes
        .get(&(lane.to_string(), session_key))
        .cloned()
        .unwrap_or_default();
    if model.agent == "claude" {
        model.chips.push(mcp_chip(&mcp));
    }

    let mut row = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));

    if let Some(pct) = chat.context_pct() {
        let progress = match context_gauge_tone(pct) {
            ContextGaugeTone::Normal => to_rgba(theme.brand_primary),
            ContextGaugeTone::Elevated => to_rgba(theme.semantic_warning),
            ContextGaugeTone::Critical => to_rgba(theme.semantic_error),
        };
        let details = context_detail_lines(chat);
        row = row.child(
            div()
                .id(SharedString::from(format!("engine-ctx-{session_key}")))
                .tooltip(move |_window, cx| {
                    let details = details.clone();
                    cx.new(|_| ContextDetails(details)).into()
                })
                .role(Role::Meter)
                .aria_label(SharedString::from(format!("Context {pct}%")))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(logical_px(3.0))
                .child(render_context_speedometer_gauge(
                    pct,
                    16.0,
                    to_rgba(theme.text_tertiary),
                    progress,
                ))
                .child(
                    div()
                        .text_size(logical_px(10.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(format!("{pct}%"))),
                ),
        );
    }

    if let Some(icon) = crate::ui::lanes_panel::render_lane_agent_icon(
        &model.agent,
        model.brand_model.as_deref(),
        12.0,
        to_hsla(theme.text_secondary),
        1.0,
    ) {
        row = row.child(div().flex_shrink_0().child(icon));
    }

    let open = shell.chat_ui.engine_strip_open.as_ref();
    let mut open_chip: Option<&EngineChip> = None;
    for chip in &model.chips {
        let is_open = is_chip_open(open, lane, session_key, &chip.id) && chip.is_interactive();
        if is_open {
            open_chip = Some(chip);
        }
        row = row.child(render_chip(chip, lane, session_key, is_open, &theme, cx));
    }

    for notice in &model.notices {
        row = row.child(
            div().flex_shrink(1.0).min_w_0().overflow_hidden().child(
                CreoPill::new(SharedString::from(notice.message.clone()))
                    .variant(if notice.is_error {
                        CreoPillVariant::Error
                    } else {
                        CreoPillVariant::Info
                    })
                    .size(CreoPillSize::S),
            ),
        );
    }

    let mut strip = div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(super::view::CHAT_CONTENT_PAD_X_PX))
        .pt(logical_px(4.0))
        .flex()
        .flex_col()
        .gap(logical_px(2.0));

    if let Some(chip) = open_chip {
        strip = strip.child(if matches!(chip.apply, EngineChipApply::ClaudeMcp) {
            super::mcp_panel::render_mcp_panel(&mcp, lane, session_key, &theme, cx)
        } else {
            render_chip_picker(chip, lane, session_key, &theme, cx)
        });
    }
    if let Some((p_lane, p_sess, p_tid)) = shell.chat_ui.pending_codex_full_access.as_ref()
        && p_lane == lane
        && *p_sess == session_key
    {
        strip = strip.child(render_full_access_confirm(lane, session_key, p_tid, cx));
    }

    strip.child(row).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::model::{ChatItem, CodexConfigView, CodexPermissionChoice};
    use crate::daemon_wire::ChoiceWire;

    fn entry(agent: &str) -> LaneSessionEntryWire {
        serde_json::from_value(serde_json::json!({ "key": 1, "agent": agent })).unwrap()
    }

    fn choices(pairs: &[(&str, &str)]) -> Vec<ChoiceWire> {
        pairs
            .iter()
            .map(|(v, l)| ChoiceWire {
                value: (*v).into(),
                label: (*l).into(),
            })
            .collect()
    }

    fn ids(model: &EngineStripModel) -> Vec<&str> {
        model.chips.iter().map(|c| c.id.as_str()).collect()
    }

    #[test]
    fn context_details_list_only_the_reported_breakdown() {
        let mut chat = ChatState::new();
        assert!(context_detail_lines(&chat).is_empty());
        chat.context_tokens = Some(999);
        chat.context_window = Some(1_048_576);
        assert_eq!(
            context_detail_lines(&chat),
            ["Context 999 / 1,048,576 tokens"]
        );
        chat.turn_usage = Some(crate::chat::model::TurnUsage {
            input_tokens: Some(11_000),
            cached_read_tokens: Some(0),
            ..Default::default()
        });
        assert_eq!(
            context_detail_lines(&chat),
            [
                "Context 999 / 1,048,576 tokens",
                "入力 11,000",
                "キャッシュ読取 0"
            ]
        );
    }

    #[test]
    fn context_details_show_the_category_breakdown() {
        let mut chat = ChatState::new();
        chat.fold_event(&serde_json::json!({
            "kind": "context_usage", "context_tokens": 162_542, "context_window": 1_000_000,
            "context_breakdown": [
                {"id": "system_prompt", "name": "System prompt", "tokens": 5_747, "kind": "used"},
                {"id": "mcp_tools_deferred", "name": "MCP tools (deferred)", "tokens": 224, "kind": "deferred"},
                {"id": "messages", "name": "Messages", "tokens": 144_603, "kind": "used"},
                {"id": "brand_new", "name": "Brand new", "tokens": 500, "kind": "used"},
                {"id": "skills", "name": "Skills", "tokens": 0, "kind": "used"},
                {"id": "free_space", "name": "Free space", "tokens": 804_458, "kind": "free"}
            ]
        }));
        assert_eq!(
            context_detail_lines(&chat),
            [
                "Context 162,542 / 1,000,000 tokens",
                "システムプロンプト 5,747（0.6%）",
                "MCP ツール 224（未ロード・合計外）",
                "会話 144,603（14.5%）",
                "Brand new 500（0.1%）",
                "空き 804,458（80.4%）"
            ]
        );
    }

    #[test]
    fn context_gauge_tone_switches_at_70_and_85_percent() {
        assert_eq!(context_gauge_tone(0), ContextGaugeTone::Normal);
        assert_eq!(context_gauge_tone(69), ContextGaugeTone::Normal);
        assert_eq!(context_gauge_tone(70), ContextGaugeTone::Elevated);
        assert_eq!(context_gauge_tone(84), ContextGaugeTone::Elevated);
        assert_eq!(context_gauge_tone(85), ContextGaugeTone::Critical);
        assert_eq!(context_gauge_tone(100), ContextGaugeTone::Critical);
    }

    #[test]
    fn claude_session_gets_model_effort_and_permission_chips_with_current_labels() {
        let mut e = entry("claude");
        e.model_choices = choices(&[("opus", "Opus"), ("sonnet", "Sonnet")]);
        e.effort_choices = choices(&[("low", "Low"), ("high", "High")]);
        e.permission_choices = choices(&[("default", "Default"), ("plan", "Plan")]);
        e.settings = Some(serde_json::json!({ "claude": { "model": "sonnet", "effort": "high" } }));
        let mut chat = ChatState::default();
        chat.permission_mode = Some("plan".into());

        let m = build_engine_strip(Some(&e), &chat);
        assert_eq!(m.agent, "claude");
        assert_eq!(ids(&m), vec!["model", "effort", "permission"]);
        let current: Vec<&str> = m.chips.iter().map(|c| c.current.as_str()).collect();
        assert_eq!(current, vec!["Sonnet", "High", "Plan"]);
        assert!(m.chips.iter().all(EngineChip::is_interactive));
        assert!(matches!(
            m.chips[0].apply,
            EngineChipApply::Claude { key: "model", .. }
        ));
        assert!(matches!(m.chips[2].apply, EngineChipApply::Permission));
    }

    #[test]
    fn claude_style_chip_shows_the_inherited_style_until_one_is_chosen() {
        let mut e = entry("claude");
        e.output_style_choices = choices(&[
            ("", "Default (Explanatory)"),
            ("default", "Standard"),
            ("Concise", "Concise"),
        ]);
        let m = build_engine_strip(Some(&e), &ChatState::default());
        assert_eq!(ids(&m), ["output-style"]);
        assert_eq!(m.chips[0].current, "Default (Explanatory)");
        e.settings = Some(serde_json::json!({ "claude": { "output_style": "Concise" } }));
        let m = build_engine_strip(Some(&e), &ChatState::default());
        assert_eq!(m.chips[0].current, "Concise");
        assert!(mcp_chip(&Default::default()).is_interactive());
    }

    #[test]
    fn vpcode_uses_vpcode_model_payload_and_has_no_effort_chip() {
        let mut e = entry("vpcode");
        e.model_choices = choices(&[("m1", "M1")]);
        e.effort_choices = choices(&[("low", "Low")]);
        let m = build_engine_strip(Some(&e), &ChatState::default());
        assert_eq!(ids(&m), vec!["model"]);
        assert!(matches!(m.chips[0].apply, EngineChipApply::VpcodeModel));
    }

    #[test]
    fn acp_options_become_dynamic_chips_and_errors_become_notices() {
        let mut e = entry("agy");
        e.acp_config = Some(serde_json::json!({
            "options": [
                { "id": "mode", "name": "Mode", "current_value": "fast",
                  "choices": [ { "value": "fast", "name": "Fast" }, { "value": "deep", "name": "Deep" } ] },
                { "id": "empty", "name": "Empty", "current_value": "", "choices": [] }
            ],
            "error": "auth required"
        }));
        let m = build_engine_strip(Some(&e), &ChatState::default());
        assert_eq!(ids(&m), vec!["acp:mode"]);
        assert_eq!(m.chips[0].title, "Mode");
        assert_eq!(m.chips[0].current, "Fast");
        assert_eq!(
            m.notices,
            vec![EngineStripNotice {
                message: "auth required".into(),
                is_error: true
            }]
        );
    }

    #[test]
    fn codex_config_builds_model_effort_and_permission_chips() {
        let cfg: CodexConfigView = serde_json::from_value(serde_json::json!({
            "models": [
                { "model": "gpt-a", "label": "GPT A", "efforts": ["low", "high"], "default_effort": "low" },
                { "model": "gpt-b", "label": "GPT B", "efforts": [], "default_effort": "" }
            ],
            "model": "gpt-a",
            "effort": "high"
        }))
        .unwrap();
        let mut chat = ChatState::default();
        chat.codex_config = Some(cfg);
        chat.history_thread_id = Some("thr-1".into());

        // 候補が未着 → 押すと候補を取りに行くチップ
        let m = build_engine_strip(None, &chat);
        assert_eq!(ids(&m), vec!["codex-model", "codex-effort", "codex-perm"]);
        assert_eq!(m.chips[0].current, "GPT A");
        assert_eq!(m.chips[1].current, "high");
        assert!(matches!(
            m.chips[2].apply,
            EngineChipApply::CodexLoadPermissions { .. }
        ));
        assert!(m.chips[2].is_interactive());

        // 候補が届いたら選択肢になる（選べない理由も運ぶ）
        if let Some(cfg) = chat.codex_config.as_mut() {
            cfg.permission_choices = Some(vec![
                CodexPermissionChoice {
                    id: "read-only".into(),
                    label: "Read only".into(),
                    description: String::new(),
                    disabled_reason: None,
                },
                CodexPermissionChoice {
                    id: "full-access".into(),
                    label: "Full access".into(),
                    description: String::new(),
                    disabled_reason: Some("policy".into()),
                },
            ]);
        }
        let m = build_engine_strip(None, &chat);
        let perm = &m.chips[2];
        assert!(matches!(
            perm.apply,
            EngineChipApply::CodexPermission { .. }
        ));
        assert_eq!(perm.options.len(), 2);
        assert_eq!(perm.options[1].disabled_reason.as_deref(), Some("policy"));
    }

    #[test]
    fn default_claude_model_shows_running_model_and_codex_load_chip_shows_known_mode() {
        let mut e = entry("claude");
        e.model_choices = choices(&[("", "Default"), ("opus", "Opus")]);
        let mut chat = ChatState::default();
        chat.header_model = Some("claude-opus-4".into());
        let m = build_engine_strip(Some(&e), &chat);
        assert_eq!(m.chips[0].current, "Default · claude-opus-4");

        let cfg: CodexConfigView =
            serde_json::from_value(serde_json::json!({ "models": [] })).unwrap();
        let mut codex = ChatState::default();
        codex.codex_config = Some(cfg);
        codex.history_thread_id = Some("thr".into());
        codex.permission_mode = Some("workspace-write".into());
        let m = build_engine_strip(None, &codex);
        assert_eq!(m.chips[0].id, "codex-perm");
        assert_eq!(m.chips[0].current, "workspace-write");
        assert!(m.chips[0].is_interactive());
    }

    #[test]
    fn missing_candidates_fall_back_to_read_only_labels() {
        let mut chat = ChatState::default();
        chat.header_model = Some("claude-opus-4".into());
        chat.permission_mode = Some("default".into());
        let m = build_engine_strip(Some(&entry("claude")), &chat);
        assert_eq!(ids(&m), vec!["model", "permission"]);
        assert!(m.chips.iter().all(|c| !c.is_interactive()));
        assert_eq!(m.chips[0].current, "claude-opus-4");

        // 何も分からなければチップは出さない
        let empty = build_engine_strip(None, &ChatState::default());
        assert!(empty.chips.is_empty());
    }

    #[test]
    fn full_access_needs_confirmation_and_open_state_is_scoped_to_lane_session_chip() {
        assert!(codex_permission_needs_confirmation("full-access"));
        assert!(!codex_permission_needs_confirmation("read-only"));

        let open = ("lane-a".to_string(), 2_u32, "model".to_string());
        assert!(is_chip_open(Some(&open), "lane-a", 2, "model"));
        assert!(!is_chip_open(Some(&open), "lane-a", 2, "effort"));
        assert!(!is_chip_open(Some(&open), "lane-a", 1, "model"));
        assert!(!is_chip_open(Some(&open), "lane-b", 2, "model"));
        assert!(!is_chip_open(None, "lane-a", 2, "model"));
    }

    #[test]
    fn strip_activity_follows_streaming() {
        let idle = ChatState::default();
        assert_eq!(engine_strip_activity(&idle), AmbientFlowActivity::Calm);
        let mut streaming = ChatState::default();
        streaming.is_streaming = true;
        assert_eq!(
            engine_strip_activity(&streaming),
            AmbientFlowActivity::Active
        );
    }

    #[test]
    fn composer_sweep_pulls_toward_the_composer_when_the_lane_needs_you() {
        let idle = ChatState::default();
        assert_eq!(
            composer_sweep_activity(&idle, false),
            AmbientFlowActivity::Calm
        );
        // lane が needs_you なら、会話が静かでも引力で誘導する
        assert_eq!(
            composer_sweep_activity(&idle, true),
            AmbientFlowActivity::NeedsYou
        );
        let mut streaming = ChatState::default();
        streaming.is_streaming = true;
        assert_eq!(
            composer_sweep_activity(&streaming, false),
            AmbientFlowActivity::Active
        );
        assert_eq!(
            composer_sweep_activity(&streaming, true),
            AmbientFlowActivity::NeedsYou
        );

        // 未回答の質問・承認（会話が Awaiting）なら、lane 側が静かでも引力で誘導する
        let mut awaiting = ChatState::default();
        awaiting.items.push(ChatItem::Prompt {
            id: 1,
            request_id: "req-1".into(),
            questions: Vec::new(),
            answered: false,
            answers: Default::default(),
            permission: None,
            decision: None,
            expired: false,
        });
        assert_eq!(
            awaiting.derive_status().kind,
            ConversationStatusKind::Awaiting
        );
        assert_eq!(
            composer_sweep_activity(&awaiting, false),
            AmbientFlowActivity::NeedsYou
        );
    }

    #[test]
    fn brand_model_prefers_live_model_and_falls_back_to_session_settings() {
        let mut chat = ChatState::default();
        chat.header_model = Some("anthropic/claude-opus-4-6-20260514".into());
        let m = build_engine_strip(Some(&entry("opencode")), &chat);
        assert_eq!(m.brand_model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(
            crate::ui::lanes_panel::resolve_brand_agent_icon(&m.agent, m.brand_model.as_deref()),
            Some(crate::ui::lanes_panel::BrandAgentIcon::Claude)
        );

        let mut e = entry("codex");
        e.settings = Some(serde_json::json!({ "codex": { "model": "gpt-5.4" } }));
        let m = build_engine_strip(Some(&e), &ChatState::default());
        assert_eq!(m.brand_model.as_deref(), Some("gpt-5.4"));

        let m = build_engine_strip(Some(&entry("shell")), &ChatState::default());
        assert_eq!(m.brand_model, None);
        assert_eq!(
            crate::ui::lanes_panel::resolve_brand_agent_icon(&m.agent, m.brand_model.as_deref()),
            Some(crate::ui::lanes_panel::BrandAgentIcon::Shell)
        );
    }

    #[test]
    fn bokka_acp_options_render_model_and_profile_chips() {
        let mut e = entry("bokka");
        e.acp_config = Some(serde_json::json!({
            "options": [
                {
                    "id": "model",
                    "name": "Model",
                    "current_value": "plamo-3-chat",
                    "choices": [
                        { "value": "plamo-3-chat", "name": "plamo-3-chat" },
                        { "value": "qwen3-8b", "name": "qwen3-8b" }
                    ]
                },
                {
                    "id": "profile",
                    "name": "Profile",
                    "current_value": "namer",
                    "choices": [
                        { "value": "default", "name": "歩荷くん" },
                        { "value": "namer", "name": "命名ボッカ" }
                    ]
                }
            ]
        }));
        let m = build_engine_strip(Some(&e), &ChatState::default());
        let ids: Vec<&str> = m.chips.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["acp:model", "acp:profile"]);
        assert_eq!(m.chips[1].title, "Profile");
        assert_eq!(m.chips[1].current, "命名ボッカ");
        assert_eq!(m.chips[1].current_value.as_deref(), Some("namer"));
        assert!(m.chips[1].is_interactive());
    }
}
