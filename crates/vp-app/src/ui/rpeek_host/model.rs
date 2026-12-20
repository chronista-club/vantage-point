//! R-Peek Plugin Host の純粋計算（calculation）。描画も I/O も持たない。
//!
//! - マニフェストの `icon` → `CreoIconName`、`shortcut` の正規化と ⇧⌘D の解決
//! - `PaneSection` / `HostSlot` のローカル開閉状態
//! - 接続状態と再接続バックオフ、`revision` の採否
//! - スライダー操作の「最新値だけ送る」合流
//! - `PaneNode` の語彙 → creo-ui の語彙（Pill / Presence / Button / Segmented）の写像

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use creo_ui_gpui::{CreoButtonVariant, CreoIconName, CreoPillVariant, PresenceState};
use lnx_client::rpeek::{
    ActionValue, ButtonVariant, HOST_SLOT_MIDI_NAVIGATION, NoticeTone, PaneBadge, PaneNode,
    PanePresence, PaneSection, SegmentOption,
};

/// マニフェストの `icon` が creo-ui に無いときのアイコン（単色 Phosphor）。
pub(crate) const FALLBACK_PLUGIN_ICON: CreoIconName = CreoIconName::PlugsConnected;
/// L-Rail `Devices` と同じ macOS キー。これを名乗る plugin があれば ⇧⌘D を R-Peek へ回す。
pub(crate) const DEVICES_SHORTCUT: &str = "cmd-shift-d";
/// 複数の plugin が ⇧⌘D を名乗ったときに優先する id（spec 04 の第 1 弾）。
pub(crate) const PREFERRED_SHORTCUT_PLUGIN: &str = lnx_client::rpeek::LNX_PLUGIN_ID;

/// Phosphor のアイコン名（kebab-case）を creo-ui のアイコンへ。未知は [`FALLBACK_PLUGIN_ICON`]。
#[must_use]
pub(crate) fn plugin_icon(name: &str) -> CreoIconName {
    let name = name.trim().to_ascii_lowercase();
    let name = name.strip_prefix("ph-").unwrap_or(&name);
    if let Some(&icon) = CreoIconName::ALL.iter().find(|i| i.as_str() == name) {
        return icon;
    }
    // creo-ui の名前と Phosphor の名前がずれているものだけ寄せる。
    match name {
        "plug" | "plugs" => CreoIconName::PlugsConnected,
        "sliders-horizontal" => CreoIconName::Sliders,
        "music-notes" | "music-note" | "piano" => CreoIconName::PianoKeys,
        "x" => CreoIconName::Close,
        "magnifying-glass" => CreoIconName::Search,
        "arrow-square-out" => CreoIconName::ExternalLink,
        "gear-fine" => CreoIconName::GearSix,
        _ => FALLBACK_PLUGIN_ICON,
    }
}

/// `"Shift-Cmd-D"` / `"cmd-shift-d"` などを順序と大小に依らない正規形（`ctrl-alt-shift-cmd-<key>`）へ。
/// 修飾キーだけ・空は `None`。
#[must_use]
pub(crate) fn normalize_shortcut(raw: &str) -> Option<String> {
    const ORDER: [&str; 4] = ["ctrl", "alt", "shift", "cmd"];
    let parts: Vec<String> = raw
        .trim()
        .to_ascii_lowercase()
        .split('-')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| match p {
            "command" | "super" | "meta" => "cmd".to_string(),
            "option" | "opt" => "alt".to_string(),
            "control" => "ctrl".to_string(),
            other => other.to_string(),
        })
        .collect();
    let (mods, keys): (Vec<String>, Vec<String>) =
        parts.into_iter().partition(|p| ORDER.contains(&p.as_str()));
    let [key] = keys.as_slice() else {
        return None;
    };
    let mods: HashSet<String> = mods.into_iter().collect();
    let mut out: Vec<&str> = ORDER.into_iter().filter(|m| mods.contains(*m)).collect();
    out.push(key);
    Some(out.join("-"))
}

/// ⇧⌘D（L-Rail Devices のキー）を名乗る plugin の id。`lnx` を優先し、無ければ id 昇順の先頭。
#[must_use]
pub(crate) fn devices_shortcut_plugin<'a>(
    plugins: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> Option<String> {
    let devices = normalize_shortcut(DEVICES_SHORTCUT);
    let mut claimants: Vec<&str> = plugins
        .into_iter()
        .filter(|(_, sc)| sc.and_then(normalize_shortcut) == devices)
        .map(|(id, _)| id)
        .collect();
    claimants.sort_unstable();
    claimants
        .iter()
        .find(|id| **id == PREFERRED_SHORTCUT_PLUGIN)
        .or_else(|| claimants.first())
        .map(|id| (*id).to_string())
}

/// ローカル開閉状態の key。plugin をまたいで section / slot id が衝突しないよう plugin で区切る。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct FoldKey {
    pub plugin_id: String,
    pub id: String,
}

impl FoldKey {
    pub(crate) fn new(plugin_id: &str, id: &str) -> Self {
        Self {
            plugin_id: plugin_id.to_string(),
            id: id.to_string(),
        }
    }

    /// `HostSlot` 用。section id と同じ名前空間に入れない（同名でも開閉をつなげない）。
    pub(crate) fn slot(plugin_id: &str, slot_id: &str) -> Self {
        Self::new(plugin_id, &format!("slot:{slot_id}"))
    }
}

/// 利用者が明示的に開閉した section / host-slot だけを覚える（それ以外は server の既定に従う）。
/// snapshot が差し替わっても保つ（再接続でも同じ id なら維持）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FoldState {
    overrides: HashMap<FoldKey, bool>,
}

impl FoldState {
    /// 畳んで表示するか。折りたためない要素は常に開く。
    #[must_use]
    pub(crate) fn is_collapsed(
        &self,
        key: &FoldKey,
        collapsible: bool,
        default_collapsed: bool,
    ) -> bool {
        collapsible
            && self
                .overrides
                .get(key)
                .copied()
                .unwrap_or(default_collapsed)
    }

    /// 開閉を反転する。折りたためない要素は何もしない。
    pub(crate) fn toggle(&mut self, key: FoldKey, collapsible: bool, default_collapsed: bool) {
        if !collapsible {
            return;
        }
        let next = !self.is_collapsed(&key, collapsible, default_collapsed);
        self.overrides.insert(key, next);
    }

    #[must_use]
    pub(crate) fn section_collapsed(&self, plugin_id: &str, section: &PaneSection) -> bool {
        self.is_collapsed(
            &FoldKey::new(plugin_id, &section.id),
            section.collapsible,
            section.default_collapsed,
        )
    }
}

/// 1 plugin の接続状態（UI 表示用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConnState {
    /// 接続していない（Plugins を表示していない。表示すると接続する）。
    Idle,
    /// 接続試行中。`attempt` は 0 始まりの連続失敗回数。
    Connecting { attempt: u32 },
    /// `Hello` 成功・購読中。
    Connected,
    /// 失敗して次の試行を待っている。
    Waiting {
        attempt: u32,
        retry_in: Duration,
        error: String,
    },
}

impl ConnState {
    /// 見出しの 1 行表示。
    #[must_use]
    pub(crate) fn summary(&self) -> String {
        match self {
            // 接続は Plugins を表示している間だけ持つので、Idle は「止まっている」ではない
            Self::Idle => "開くと接続".into(),
            Self::Connecting { attempt: 0 } => "接続を試行中".into(),
            Self::Connecting { attempt } => format!("再接続中（{} 回目）", attempt + 1),
            Self::Connected => "接続中".into(),
            // 受け取った時点の待ち時間（カウントダウンはしない）
            Self::Waiting { retry_in, .. } => {
                format!("再接続待ち（{} 秒間隔）", retry_in.as_secs().max(1))
            }
        }
    }

    #[must_use]
    pub(crate) fn presence(&self) -> PresenceState {
        match self {
            Self::Connected => PresenceState::Online,
            Self::Connecting { .. } => PresenceState::Reconnecting,
            Self::Waiting { .. } => PresenceState::Grace,
            Self::Idle => PresenceState::Offline,
        }
    }
}

/// 連続失敗 `attempt` 回目の後に待つ時間。1s から倍々、30s で頭打ち（lnx-server の再起動待ちを想定）。
#[must_use]
pub(crate) fn reconnect_backoff(attempt: u32) -> Duration {
    const BASE_SECS: u64 = 1;
    const MAX_SECS: u64 = 30;
    let secs = BASE_SECS.saturating_mul(1u64 << attempt.min(16));
    Duration::from_secs(secs.min(MAX_SECS))
}

/// 受け取った snapshot を採るか。`PaneSnapshot.revision` は接続ごとに 1 から単調増加（spec 04）なので、
/// 同じ接続世代の中では古いものを捨てる（DispatchAction の返答と PaneChanged の追い越し対策）。
#[must_use]
pub(crate) fn accept_revision(current: Option<u64>, incoming: u64) -> bool {
    current.is_none_or(|cur| incoming >= cur)
}

/// スライダーのドラッグは毎フレーム値が来るので、同じ `action_id` の送信中は最新値だけ保留し、
/// 返答が来たら保留分を 1 回だけ送る（latest-wins）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct LatestWins {
    in_flight: HashSet<String>,
    pending: HashMap<String, f64>,
}

impl LatestWins {
    /// 送るなら `Some(value)`。送信中なら保留して `None`。
    pub(crate) fn begin(&mut self, action_id: &str, value: f64) -> Option<f64> {
        if self.in_flight.contains(action_id) {
            self.pending.insert(action_id.to_string(), value);
            None
        } else {
            self.in_flight.insert(action_id.to_string());
            Some(value)
        }
    }

    /// 返答を受けた。保留があればそれを次に送る（送信中のまま）。無ければ送信中を解く。
    pub(crate) fn finish(&mut self, action_id: &str) -> Option<f64> {
        match self.pending.remove(action_id) {
            Some(next) => Some(next),
            None => {
                self.in_flight.remove(action_id);
                None
            }
        }
    }

    /// 接続が切れたら全部忘れる（古い値を新しい接続へ送らない）。
    pub(crate) fn reset(&mut self) {
        self.in_flight.clear();
        self.pending.clear();
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_tracked(&self, action_id: &str) -> bool {
        self.in_flight.contains(action_id)
    }
}

/// `HostSlot` の中身。VP が知っている slot だけを描き、未知は理由付きの空表示にする。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostSlotKind {
    /// 旧 L-Peek Devices の Lane Rack / MIDI Lane Pins / Luau Scripts（`devices_panel` と共有）。
    MidiNavigation,
    /// マニフェストが宣言していない slot（plugin の宣言と描画の食い違い）。
    Undeclared(String),
    /// 宣言はあるが VP が描き方を知らない slot。
    Unsupported(String),
}

#[must_use]
pub(crate) fn resolve_host_slot(slot_id: &str, declared: &[String]) -> HostSlotKind {
    if !declared.iter().any(|d| d == slot_id) {
        return HostSlotKind::Undeclared(slot_id.to_string());
    }
    if slot_id == HOST_SLOT_MIDI_NAVIGATION {
        HostSlotKind::MidiNavigation
    } else {
        HostSlotKind::Unsupported(slot_id.to_string())
    }
}

#[must_use]
pub(crate) const fn pill_variant(tone: NoticeTone) -> CreoPillVariant {
    match tone {
        NoticeTone::Info => CreoPillVariant::Info,
        NoticeTone::Warning => CreoPillVariant::Warning,
        NoticeTone::Error => CreoPillVariant::Error,
    }
}

#[must_use]
pub(crate) const fn presence_state(p: PanePresence) -> PresenceState {
    match p {
        PanePresence::Online => PresenceState::Online,
        PanePresence::Grace => PresenceState::Grace,
        PanePresence::Offline => PresenceState::Offline,
    }
}

/// `selected = true` のボタンは塗りで示す（Ghost / Secondary を Primary へ上げる）。Danger は保つ。
#[must_use]
pub(crate) const fn button_variant(v: ButtonVariant, selected: bool) -> CreoButtonVariant {
    match (v, selected) {
        (ButtonVariant::Danger, _) => CreoButtonVariant::Danger,
        (_, true) | (ButtonVariant::Primary, false) => CreoButtonVariant::Primary,
        (ButtonVariant::Secondary, false) => CreoButtonVariant::Secondary,
        (ButtonVariant::Ghost, false) => CreoButtonVariant::Ghost,
    }
}

/// `Segmented` の選択位置。見つからなければ 0（creo-ui の Segmented は必ず 1 つ選ぶ）。
#[must_use]
pub(crate) fn segment_index(options: &[SegmentOption], selected_id: &str) -> usize {
    options
        .iter()
        .position(|o| o.id == selected_id)
        .unwrap_or(0)
}

/// `Slider` の範囲を creo-ui の `SliderSpec` が受け取れる形へ（非有限・逆転・0 以下の step を直す）。
#[must_use]
pub(crate) fn sanitize_slider_range(min: f64, max: f64, step: f64) -> (f64, f64, f64) {
    let (mut lo, mut hi) = (
        if min.is_finite() { min } else { 0.0 },
        if max.is_finite() { max } else { 1.0 },
    );
    if lo > hi {
        std::mem::swap(&mut lo, &mut hi);
    }
    if (hi - lo).abs() < f64::EPSILON {
        hi = lo + 1.0;
    }
    let step = if step.is_finite() && step > 0.0 {
        step
    } else {
        (hi - lo) / 100.0
    };
    (lo, hi, step)
}

/// 語彙 10 種の分岐名（ワイルドカード無しの match なので、`PaneNode` が増えたらここで気づく）。
#[cfg(test)]
#[must_use]
pub(crate) const fn node_kind(node: &PaneNode) -> &'static str {
    match node {
        PaneNode::Chips { .. } => "chips",
        PaneNode::Card { .. } => "card",
        PaneNode::ConfirmBanner { .. } => "confirm_banner",
        PaneNode::Segmented { .. } => "segmented",
        PaneNode::Slider { .. } => "slider",
        PaneNode::Toggle { .. } => "toggle",
        PaneNode::ButtonRow { .. } => "button_row",
        PaneNode::PromptInput { .. } => "prompt_input",
        PaneNode::HostSlot { .. } => "host_slot",
        PaneNode::KeyValue { .. } => "key_value",
    }
}

/// 入力欄（`PromptInput`）の id を、`Card.children` まで含めて深さ優先で集める。
/// 描画の外で `Entity<CreoInput>` を用意 / 掃除するのに使う。
#[must_use]
pub(crate) fn prompt_input_ids(sections: &[PaneSection]) -> Vec<String> {
    fn walk(nodes: &[PaneNode], out: &mut Vec<String>) {
        for node in nodes {
            match node {
                PaneNode::PromptInput { id, .. } => out.push(id.clone()),
                PaneNode::Card { children, .. } => walk(children, out),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    for s in sections {
        walk(&s.nodes, &mut out);
    }
    out
}

/// 利用者の操作（描画のクロージャが受け取るもの）。どの `PaneNode` に対する操作かは別に渡す。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum NodeInput {
    /// Chips / Segmented / ButtonRow の i 番目を押した。
    Pick(usize),
    /// Toggle / Card の trailing switch。
    Toggle(bool),
    /// Card の見出し（trailing switch を除く左領域）のクリック＝展開トグル。
    HeaderClick,
    /// Slider の値。
    Number(f64),
    /// Slider のインライン Mute を押した。
    Mute,
    Confirm,
    Cancel,
    /// PromptInput の送信。
    Text(String),
}

/// `PaneNode` × 操作 → 送る `(action_id, value)`（投影の正本。描画はこれを呼ぶだけ）。
/// 送れない操作（範囲外・無効・空の action_id・空文字・非有限値）は `None`。
#[must_use]
pub(crate) fn resolve_action(node: &PaneNode, input: NodeInput) -> Option<(String, ActionValue)> {
    let (action_id, value) = match (node, input) {
        (
            PaneNode::Chips {
                items, action_id, ..
            },
            NodeInput::Pick(i),
        ) => (
            action_id.clone(),
            ActionValue::Select(items.get(i)?.id.clone()),
        ),
        (
            PaneNode::Segmented {
                options, action_id, ..
            },
            NodeInput::Pick(i),
        ) => (
            action_id.clone(),
            ActionValue::Select(options.get(i)?.id.clone()),
        ),
        (PaneNode::ButtonRow { buttons, .. }, NodeInput::Pick(i)) => {
            (buttons.get(i)?.action_id.clone(), ActionValue::Click)
        }
        (
            PaneNode::ConfirmBanner {
                confirm_action_id, ..
            },
            NodeInput::Confirm,
        ) => (confirm_action_id.clone(), ActionValue::Click),
        (
            PaneNode::ConfirmBanner {
                cancel_action_id, ..
            },
            NodeInput::Cancel,
        ) => (cancel_action_id.clone(), ActionValue::Click),
        (
            PaneNode::Slider {
                min,
                max,
                step,
                action_id,
                ..
            },
            NodeInput::Number(v),
        ) => {
            if !v.is_finite() {
                return None;
            }
            let (lo, hi, _) = sanitize_slider_range(*min, *max, *step);
            (action_id.clone(), ActionValue::Number(v.clamp(lo, hi)))
        }
        (
            PaneNode::Slider {
                muted,
                mute_action_id: Some(mute),
                ..
            },
            NodeInput::Mute,
        ) => (mute.clone(), ActionValue::Bool(!muted.unwrap_or(false))),
        (PaneNode::Toggle { action_id, .. }, NodeInput::Toggle(b)) => {
            (action_id.clone(), ActionValue::Bool(b))
        }
        (
            PaneNode::Card {
                trailing_switch: Some(sw),
                ..
            },
            NodeInput::Toggle(b),
        ) if sw.enabled => (sw.action_id.clone(), ActionValue::Bool(b)),
        (
            PaneNode::Card {
                header_action_id: Some(act),
                ..
            },
            NodeInput::HeaderClick,
        ) => (act.clone(), ActionValue::Click),
        (
            PaneNode::PromptInput {
                enabled: true,
                action_id,
                ..
            },
            NodeInput::Text(text),
        ) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            (action_id.clone(), ActionValue::Text(text.to_string()))
        }
        _ => return None,
    };
    (!action_id.is_empty()).then_some((action_id, value))
}

/// Card 見出しのシェブロン。`header_action_id` があるときだけ `Some(開いているか)`、無ければ `None`
/// （クリックできない見出しに矢印を出さない）。`expanded` 未指定は閉じている扱い。
#[must_use]
pub(crate) fn card_chevron(header_action_id: Option<&str>, expanded: Option<bool>) -> Option<bool> {
    header_action_id
        .filter(|a| !a.is_empty())
        .map(|_| expanded == Some(true))
}

/// 操作のクロージャに持たせる軽い複製（Card は子を落とす。子は自分のクロージャを持つ）。
#[must_use]
pub(crate) fn input_target(node: &PaneNode) -> PaneNode {
    match node {
        PaneNode::Card {
            id,
            title,
            subtitle,
            presence,
            pills,
            trailing_switch,
            header_action_id,
            expanded,
            children: _,
        } => PaneNode::Card {
            id: id.clone(),
            title: title.clone(),
            subtitle: subtitle.clone(),
            presence: *presence,
            pills: pills.clone(),
            trailing_switch: trailing_switch.clone(),
            header_action_id: header_action_id.clone(),
            expanded: *expanded,
            children: Vec::new(),
        },
        other => other.clone(),
    }
}

/// Slider のインライン Mute の出し方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MuteControl {
    /// 押せる Mute ボタン（`muted` は現在値）。
    Button {
        muted: bool,
    },
    /// 押せない（action が無い）が Mute 中であることだけ示す。
    Indicator,
    None,
}

#[must_use]
pub(crate) fn mute_control(muted: Option<bool>, mute_action_id: Option<&str>) -> MuteControl {
    match (muted, mute_action_id.filter(|a| !a.is_empty())) {
        (m, Some(_)) => MuteControl::Button {
            muted: m.unwrap_or(false),
        },
        (Some(true), None) => MuteControl::Indicator,
        _ => MuteControl::None,
    }
}

/// ConfirmBanner の確定ボタン。Info は通常の確定、Warning / Error（Takeover 等）は Danger。
#[must_use]
pub(crate) const fn confirm_variant(tone: NoticeTone) -> CreoButtonVariant {
    match tone {
        NoticeTone::Info => CreoButtonVariant::Primary,
        NoticeTone::Warning | NoticeTone::Error => CreoButtonVariant::Danger,
    }
}

/// Chips の 1 つ。選択中だけ塗る。
#[must_use]
pub(crate) const fn chip_variant(selected: bool) -> CreoButtonVariant {
    if selected {
        CreoButtonVariant::Primary
    } else {
        CreoButtonVariant::Secondary
    }
}

/// レールのアイコンに重ねるバッジ（`PaneBadge`）。接続中で server が出しているときだけ。
#[must_use]
pub(crate) fn rail_badge(
    conn: &ConnState,
    badge: Option<&PaneBadge>,
) -> Option<(Option<u32>, PresenceState)> {
    match (conn, badge) {
        (ConnState::Connected, Some(b)) => Some((b.count, presence_state(b.presence))),
        _ => None,
    }
}

/// 本文に plugin を積む順。⇧⌘D で開いた plugin を先頭に、残りは発見順（id 昇順）。
#[must_use]
pub(crate) fn plugin_order<'a>(ids: &[&'a str], focus: Option<&str>) -> Vec<&'a str> {
    let mut out: Vec<&'a str> = ids
        .iter()
        .copied()
        .filter(|id| Some(*id) == focus)
        .collect();
    out.extend(ids.iter().copied().filter(|id| Some(*id) != focus));
    out
}

/// R-Rail の `Plugins` タブの見出し。1 つだけならその plugin の title / icon、複数なら総称。
#[must_use]
pub(crate) fn tab_presentation<'a>(
    plugins: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> (String, CreoIconName) {
    let list: Vec<(&str, &str)> = plugins.into_iter().collect();
    match list.as_slice() {
        [(title, icon)] => ((*title).to_string(), plugin_icon(icon)),
        _ => ("Plugins".to_string(), FALLBACK_PLUGIN_ICON),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lnx_client::rpeek::{ButtonItem, ChipItem, PillItem, SwitchControl};

    #[test]
    fn icon_maps_exact_alias_prefix_and_falls_back() {
        assert_eq!(plugin_icon("plugs-connected"), CreoIconName::PlugsConnected);
        assert_eq!(plugin_icon("  Faders "), CreoIconName::Faders);
        assert_eq!(plugin_icon("ph-gear-six"), CreoIconName::GearSix);
        assert_eq!(plugin_icon("sliders-horizontal"), CreoIconName::Sliders);
        assert_eq!(plugin_icon("music-notes"), CreoIconName::PianoKeys);
        assert_eq!(plugin_icon("does-not-exist"), FALLBACK_PLUGIN_ICON);
        assert_eq!(plugin_icon(""), FALLBACK_PLUGIN_ICON);
    }

    #[test]
    fn shortcut_normalizes_order_case_and_aliases() {
        assert_eq!(
            normalize_shortcut("cmd-shift-d").as_deref(),
            Some("shift-cmd-d")
        );
        assert_eq!(
            normalize_shortcut("Shift-Cmd-D").as_deref(),
            Some("shift-cmd-d")
        );
        assert_eq!(
            normalize_shortcut("command-shift-d").as_deref(),
            Some("shift-cmd-d")
        );
        assert_eq!(
            normalize_shortcut("option-ctrl-k").as_deref(),
            Some("ctrl-alt-k")
        );
        assert_eq!(normalize_shortcut("cmd-shift"), None);
        assert_eq!(normalize_shortcut("a-b"), None);
        assert_eq!(normalize_shortcut(""), None);
    }

    #[test]
    fn devices_shortcut_prefers_lnx_then_first_claimant_and_falls_back_to_none() {
        assert_eq!(
            devices_shortcut_plugin([("zeta", Some("cmd-shift-d")), ("lnx", Some("shift-cmd-d"))]),
            Some("lnx".into())
        );
        assert_eq!(
            devices_shortcut_plugin([
                ("zeta", Some("cmd-shift-d")),
                ("alpha", Some("cmd-shift-d"))
            ]),
            Some("alpha".into())
        );
        // ⇧⌘D 以外・未指定は Devices を奪わない（従来どおり L-Rail Devices）
        assert_eq!(
            devices_shortcut_plugin([("lnx", Some("cmd-shift-l")), ("x", None)]),
            None
        );
        assert_eq!(devices_shortcut_plugin(std::iter::empty()), None);
    }

    fn section(id: &str, collapsible: bool, default_collapsed: bool) -> PaneSection {
        PaneSection {
            id: id.into(),
            title: Some(id.into()),
            collapsible,
            default_collapsed,
            nodes: vec![],
        }
    }

    #[test]
    fn section_fold_follows_default_until_toggled_and_is_scoped_by_plugin() {
        let mut folds = FoldState::default();
        let offline = section("offline_bay", true, true);
        let gears = section("gears", true, false);
        let fixed = section("rack_profiles", false, true);
        assert!(folds.section_collapsed("lnx", &offline));
        assert!(!folds.section_collapsed("lnx", &gears));
        // 折りたためない section は default_collapsed でも開く・toggle も効かない
        assert!(!folds.section_collapsed("lnx", &fixed));
        folds.toggle(FoldKey::new("lnx", "rack_profiles"), false, true);
        assert!(!folds.section_collapsed("lnx", &fixed));

        folds.toggle(FoldKey::new("lnx", "offline_bay"), true, true);
        assert!(!folds.section_collapsed("lnx", &offline));
        // 他 plugin の同名 section には波及しない
        assert!(folds.section_collapsed("other", &offline));
        folds.toggle(FoldKey::new("lnx", "offline_bay"), true, true);
        assert!(folds.section_collapsed("lnx", &offline));
    }

    #[test]
    fn backoff_doubles_from_one_second_and_caps_at_thirty() {
        let secs: Vec<u64> = (0..8).map(|a| reconnect_backoff(a).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(reconnect_backoff(u32::MAX).as_secs(), 30);
    }

    #[test]
    fn conn_state_summary_and_presence() {
        assert_eq!(ConnState::Idle.summary(), "開くと接続");
        assert_eq!(
            ConnState::Connecting { attempt: 0 }.summary(),
            "接続を試行中"
        );
        assert_eq!(ConnState::Connected.summary(), "接続中");
        assert_eq!(
            ConnState::Connecting { attempt: 2 }.summary(),
            "再接続中（3 回目）"
        );
        let waiting = ConnState::Waiting {
            attempt: 1,
            retry_in: Duration::from_secs(4),
            error: "refused".into(),
        };
        assert_eq!(waiting.summary(), "再接続待ち（4 秒間隔）");
        assert_eq!(waiting.presence(), PresenceState::Grace);
        assert_eq!(ConnState::Connected.presence(), PresenceState::Online);
    }

    #[test]
    fn revision_rejects_only_older_snapshots() {
        assert!(accept_revision(None, 1));
        assert!(accept_revision(Some(3), 3));
        assert!(accept_revision(Some(3), 4));
        assert!(!accept_revision(Some(5), 4));
    }

    #[test]
    fn latest_wins_sends_first_holds_latest_and_flushes_once() {
        let mut lw = LatestWins::default();
        assert_eq!(lw.begin("surface.set:l6:fader1", 0.1), Some(0.1));
        assert_eq!(lw.begin("surface.set:l6:fader1", 0.2), None);
        assert_eq!(lw.begin("surface.set:l6:fader1", 0.3), None);
        // 別の action は独立
        assert_eq!(lw.begin("surface.set:l6:fader2", 0.9), Some(0.9));
        assert_eq!(lw.finish("surface.set:l6:fader1"), Some(0.3));
        assert!(lw.is_tracked("surface.set:l6:fader1"));
        assert_eq!(lw.finish("surface.set:l6:fader1"), None);
        assert!(!lw.is_tracked("surface.set:l6:fader1"));
        lw.reset();
        assert!(!lw.is_tracked("surface.set:l6:fader2"));
    }

    #[test]
    fn host_slot_requires_declaration_and_known_id() {
        let declared = vec!["vp.midi_navigation".to_string()];
        assert_eq!(
            resolve_host_slot("vp.midi_navigation", &declared),
            HostSlotKind::MidiNavigation
        );
        assert_eq!(
            resolve_host_slot("vp.midi_navigation", &[]),
            HostSlotKind::Undeclared("vp.midi_navigation".into())
        );
        let declared2 = vec!["vp.unknown".to_string()];
        assert_eq!(
            resolve_host_slot("vp.unknown", &declared2),
            HostSlotKind::Unsupported("vp.unknown".into())
        );
    }

    #[test]
    fn vocab_maps_to_creo_ui() {
        assert_eq!(pill_variant(NoticeTone::Warning), CreoPillVariant::Warning);
        assert_eq!(presence_state(PanePresence::Grace), PresenceState::Grace);
        assert_eq!(
            button_variant(ButtonVariant::Ghost, true),
            CreoButtonVariant::Primary
        );
        assert_eq!(
            button_variant(ButtonVariant::Ghost, false),
            CreoButtonVariant::Ghost
        );
        assert_eq!(
            button_variant(ButtonVariant::Danger, true),
            CreoButtonVariant::Danger
        );
        let opts = vec![
            SegmentOption {
                id: "faders".into(),
                label: "Faders".into(),
            },
            SegmentOption {
                id: "sends".into(),
                label: "Sends".into(),
            },
        ];
        assert_eq!(segment_index(&opts, "sends"), 1);
        assert_eq!(segment_index(&opts, "gone"), 0);
    }

    #[test]
    fn slider_range_is_sanitized() {
        assert_eq!(sanitize_slider_range(0.0, 1.0, 0.01), (0.0, 1.0, 0.01));
        assert_eq!(sanitize_slider_range(10.0, -10.0, 1.0), (-10.0, 10.0, 1.0));
        assert_eq!(
            sanitize_slider_range(f64::NAN, f64::INFINITY, 0.0),
            (0.0, 1.0, 0.01)
        );
        assert_eq!(sanitize_slider_range(5.0, 5.0, -1.0), (5.0, 6.0, 0.01));
    }

    /// 10 種すべての PaneNode（Card.children 入れ子を含む）を 1 つの snapshot に載せる。
    fn every_node_kind() -> Vec<PaneNode> {
        vec![
            PaneNode::Chips {
                id: "profiles".into(),
                selected_id: "default".into(),
                items: vec![ChipItem {
                    id: "default".into(),
                    label: "default".into(),
                    presence: None,
                    accent: None,
                }],
                action_id: "rack.profile.select".into(),
            },
            PaneNode::Card {
                id: "gear:l6".into(),
                title: "ZOOM L6max".into(),
                subtitle: None,
                presence: Some(PanePresence::Online),
                pills: vec![PillItem {
                    label: "Audio".into(),
                    tone: NoticeTone::Info,
                }],
                trailing_switch: Some(SwitchControl {
                    id: "lease".into(),
                    label: "VP".into(),
                    checked: true,
                    enabled: true,
                    action_id: "gear.lease:l6".into(),
                }),
                header_action_id: Some("gear.toggle_expand:l6".into()),
                expanded: Some(true),
                children: vec![
                    PaneNode::Segmented {
                        id: "section".into(),
                        selected_id: "faders".into(),
                        options: vec![SegmentOption {
                            id: "faders".into(),
                            label: "Faders".into(),
                        }],
                        action_id: "surface.section".into(),
                    },
                    PaneNode::Slider {
                        id: "fader1".into(),
                        label: "Ch1".into(),
                        value: 0.5,
                        display_value: "-6.0 dB".into(),
                        min: 0.0,
                        max: 1.0,
                        step: 0.01,
                        unit: None,
                        accent: None,
                        muted: Some(false),
                        mute_action_id: Some("surface.set:l6:mute1".into()),
                        action_id: "surface.set:l6:fader1".into(),
                    },
                    PaneNode::PromptInput {
                        id: "agent:l6".into(),
                        placeholder: "リンク".into(),
                        submit_label: "送る".into(),
                        enabled: true,
                        last_reply: None,
                        action_id: "agent.ask:l6".into(),
                    },
                ],
            },
            PaneNode::ConfirmBanner {
                id: "takeover".into(),
                tone: NoticeTone::Warning,
                message: "奪いますか".into(),
                confirm_label: "奪う".into(),
                confirm_action_id: "gear.takeover.confirm:l6".into(),
                cancel_label: "やめる".into(),
                cancel_action_id: "gear.takeover.cancel".into(),
            },
            PaneNode::Toggle {
                id: "t".into(),
                label: "Mute".into(),
                checked: false,
                accent: None,
                action_id: "surface.set:l6:m".into(),
            },
            PaneNode::ButtonRow {
                id: "scenes".into(),
                label: Some("Scene".into()),
                buttons: vec![ButtonItem {
                    id: "s1".into(),
                    label: "1".into(),
                    selected: true,
                    variant: ButtonVariant::Secondary,
                    action_id: "surface.trigger:l6:scene1".into(),
                }],
            },
            PaneNode::PromptInput {
                id: "profile-save".into(),
                placeholder: "保存名".into(),
                submit_label: "保存".into(),
                enabled: true,
                last_reply: None,
                action_id: "rack.profile.save".into(),
            },
            PaneNode::HostSlot {
                slot_id: "vp.midi_navigation".into(),
                title: "MIDI Navigation".into(),
                collapsible: true,
                default_collapsed: true,
            },
            PaneNode::KeyValue {
                label: "Server".into(),
                value: "0.4.1".into(),
                tone: None,
            },
        ]
    }

    #[test]
    fn fixture_covers_all_ten_kinds_and_prompt_inputs_are_found_in_cards() {
        let nodes = every_node_kind();
        let mut kinds: Vec<&str> = Vec::new();
        fn walk(nodes: &[PaneNode], out: &mut Vec<&'static str>) {
            for n in nodes {
                out.push(node_kind(n));
                if let PaneNode::Card { children, .. } = n {
                    walk(children, out);
                }
            }
        }
        walk(&nodes, &mut kinds);
        let unique: HashSet<&str> = kinds.into_iter().collect();
        assert_eq!(unique.len(), 10, "{unique:?}");

        let sections = vec![PaneSection {
            id: "gears".into(),
            title: None,
            collapsible: false,
            default_collapsed: false,
            nodes,
        }];
        assert_eq!(prompt_input_ids(&sections), ["agent:l6", "profile-save"]);
    }

    fn find<'a>(nodes: &'a [PaneNode], kind: &str) -> &'a PaneNode {
        fn walk<'a>(nodes: &'a [PaneNode], kind: &str) -> Option<&'a PaneNode> {
            for n in nodes {
                if node_kind(n) == kind {
                    return Some(n);
                }
                if let PaneNode::Card { children, .. } = n
                    && let Some(found) = walk(children, kind)
                {
                    return Some(found);
                }
            }
            None
        }
        walk(nodes, kind).unwrap()
    }

    /// 10 種それぞれについて、描画が送る `(action_id, ActionValue)` を検証する（lnx の `LnxAction::parse`
    /// が期待する型: Chips / Segmented = Select、Toggle / switch / mute = Bool、ボタン類 = Click、入力 = Text）。
    #[test]
    fn resolve_action_projects_every_interactive_node_kind() {
        let nodes = every_node_kind();
        let sel = |s: &str| ActionValue::Select(s.into());
        assert_eq!(
            resolve_action(find(&nodes, "chips"), NodeInput::Pick(0)),
            Some(("rack.profile.select".into(), sel("default")))
        );
        assert_eq!(
            resolve_action(find(&nodes, "chips"), NodeInput::Pick(9)),
            None
        );
        assert_eq!(
            resolve_action(find(&nodes, "card"), NodeInput::Toggle(false)),
            Some(("gear.lease:l6".into(), ActionValue::Bool(false)))
        );
        assert_eq!(
            resolve_action(find(&nodes, "confirm_banner"), NodeInput::Confirm),
            Some(("gear.takeover.confirm:l6".into(), ActionValue::Click))
        );
        assert_eq!(
            resolve_action(find(&nodes, "confirm_banner"), NodeInput::Cancel),
            Some(("gear.takeover.cancel".into(), ActionValue::Click))
        );
        assert_eq!(
            resolve_action(find(&nodes, "segmented"), NodeInput::Pick(0)),
            Some(("surface.section".into(), sel("faders")))
        );
        assert_eq!(
            resolve_action(find(&nodes, "slider"), NodeInput::Number(0.25)),
            Some(("surface.set:l6:fader1".into(), ActionValue::Number(0.25)))
        );
        // 範囲外は丸める・非有限は送らない
        assert_eq!(
            resolve_action(find(&nodes, "slider"), NodeInput::Number(7.0)),
            Some(("surface.set:l6:fader1".into(), ActionValue::Number(1.0)))
        );
        assert_eq!(
            resolve_action(find(&nodes, "slider"), NodeInput::Number(f64::NAN)),
            None
        );
        // muted = Some(false) → 押すと true を送る
        assert_eq!(
            resolve_action(find(&nodes, "slider"), NodeInput::Mute),
            Some(("surface.set:l6:mute1".into(), ActionValue::Bool(true)))
        );
        assert_eq!(
            resolve_action(find(&nodes, "toggle"), NodeInput::Toggle(true)),
            Some(("surface.set:l6:m".into(), ActionValue::Bool(true)))
        );
        assert_eq!(
            resolve_action(find(&nodes, "button_row"), NodeInput::Pick(0)),
            Some(("surface.trigger:l6:scene1".into(), ActionValue::Click))
        );
        assert_eq!(
            resolve_action(
                find(&nodes, "prompt_input"),
                NodeInput::Text("  L6 を下げて ".into())
            ),
            Some((
                "agent.ask:l6".into(),
                ActionValue::Text("L6 を下げて".into())
            ))
        );
        assert_eq!(
            resolve_action(find(&nodes, "prompt_input"), NodeInput::Text("   ".into())),
            None
        );
        // 表示専用の 2 種は何も送らない
        assert_eq!(
            resolve_action(find(&nodes, "host_slot"), NodeInput::Confirm),
            None
        );
        assert_eq!(
            resolve_action(find(&nodes, "key_value"), NodeInput::Pick(0)),
            None
        );
        // 型が合わない操作も送らない
        assert_eq!(
            resolve_action(find(&nodes, "toggle"), NodeInput::Pick(0)),
            None
        );
    }

    #[test]
    fn card_chevron_follows_header_action_and_expanded() {
        assert_eq!(card_chevron(Some("a"), Some(true)), Some(true));
        assert_eq!(card_chevron(Some("a"), Some(false)), Some(false));
        assert_eq!(card_chevron(Some("a"), None), Some(false));
        assert_eq!(card_chevron(None, Some(true)), None);
        assert_eq!(card_chevron(Some(""), Some(true)), None);
    }

    #[test]
    fn header_click_resolves_to_click_and_is_separate_from_switch() {
        let card = PaneNode::Card {
            id: "c".into(),
            title: "ROTO".into(),
            subtitle: None,
            presence: None,
            pills: vec![],
            trailing_switch: Some(SwitchControl {
                id: "s".into(),
                label: "VP".into(),
                checked: false,
                enabled: true,
                action_id: "gear.lease:roto".into(),
            }),
            header_action_id: Some("gear.toggle_expand:roto".into()),
            expanded: Some(false),
            children: vec![],
        };
        assert_eq!(
            resolve_action(&card, NodeInput::HeaderClick),
            Some(("gear.toggle_expand:roto".into(), ActionValue::Click))
        );
        // switch は別 action（見出しクリックと取り違えない）
        assert_eq!(
            resolve_action(&card, NodeInput::Toggle(true)),
            Some(("gear.lease:roto".into(), ActionValue::Bool(true)))
        );
        // input_target を経由しても見出し action を落とさない
        assert_eq!(
            resolve_action(&input_target(&card), NodeInput::HeaderClick),
            Some(("gear.toggle_expand:roto".into(), ActionValue::Click))
        );
        // header_action_id が無い Card では HeaderClick は送れない
        let plain = PaneNode::Card {
            id: "c".into(),
            title: "t".into(),
            subtitle: None,
            presence: None,
            pills: vec![],
            trailing_switch: None,
            header_action_id: None,
            expanded: None,
            children: vec![],
        };
        assert_eq!(resolve_action(&plain, NodeInput::HeaderClick), None);
    }

    #[test]
    fn resolve_action_refuses_disabled_and_empty_targets() {
        let disabled_switch = PaneNode::Card {
            id: "c".into(),
            title: "ROTO".into(),
            subtitle: None,
            presence: None,
            pills: vec![],
            trailing_switch: Some(SwitchControl {
                id: "s".into(),
                label: "VP".into(),
                checked: false,
                enabled: false,
                action_id: "gear.lease:roto".into(),
            }),
            header_action_id: None,
            expanded: None,
            children: vec![],
        };
        assert_eq!(
            resolve_action(&disabled_switch, NodeInput::Toggle(true)),
            None
        );
        let disabled_prompt = PaneNode::PromptInput {
            id: "p".into(),
            placeholder: String::new(),
            submit_label: String::new(),
            enabled: false,
            last_reply: None,
            action_id: "agent.ask:x".into(),
        };
        assert_eq!(
            resolve_action(&disabled_prompt, NodeInput::Text("hi".into())),
            None
        );
        let no_action = PaneNode::Toggle {
            id: "t".into(),
            label: String::new(),
            checked: false,
            accent: None,
            action_id: String::new(),
        };
        assert_eq!(resolve_action(&no_action, NodeInput::Toggle(true)), None);
    }

    #[test]
    fn input_target_drops_card_children_but_keeps_the_switch() {
        let nodes = every_node_kind();
        let card = find(&nodes, "card");
        let light = input_target(card);
        let PaneNode::Card { children, .. } = &light else {
            panic!("card expected")
        };
        assert!(children.is_empty());
        assert_eq!(
            resolve_action(&light, NodeInput::Toggle(true)),
            resolve_action(card, NodeInput::Toggle(true))
        );
    }

    #[test]
    fn mute_confirm_and_chip_projection() {
        assert_eq!(
            mute_control(Some(true), Some("m")),
            MuteControl::Button { muted: true }
        );
        assert_eq!(
            mute_control(None, Some("m")),
            MuteControl::Button { muted: false }
        );
        assert_eq!(mute_control(Some(true), None), MuteControl::Indicator);
        assert_eq!(mute_control(Some(true), Some("")), MuteControl::Indicator);
        assert_eq!(mute_control(Some(false), None), MuteControl::None);
        assert_eq!(
            confirm_variant(NoticeTone::Warning),
            CreoButtonVariant::Danger
        );
        assert_eq!(
            confirm_variant(NoticeTone::Info),
            CreoButtonVariant::Primary
        );
        assert_eq!(chip_variant(true), CreoButtonVariant::Primary);
        assert_eq!(chip_variant(false), CreoButtonVariant::Secondary);
    }

    #[test]
    fn rail_badge_only_while_connected() {
        let badge = PaneBadge {
            count: Some(2),
            presence: PanePresence::Online,
        };
        assert_eq!(
            rail_badge(&ConnState::Connected, Some(&badge)),
            Some((Some(2), PresenceState::Online))
        );
        assert_eq!(
            rail_badge(&ConnState::Connecting { attempt: 0 }, Some(&badge)),
            None
        );
        assert_eq!(rail_badge(&ConnState::Connected, None), None);
    }

    #[test]
    fn plugin_order_puts_focus_first() {
        assert_eq!(
            plugin_order(&["a", "lnx", "z"], Some("lnx")),
            ["lnx", "a", "z"]
        );
        assert_eq!(plugin_order(&["a", "z"], Some("gone")), ["a", "z"]);
        assert_eq!(plugin_order(&["a", "z"], None), ["a", "z"]);
    }

    #[test]
    fn host_slot_fold_key_does_not_collide_with_section_id() {
        let mut folds = FoldState::default();
        folds.toggle(FoldKey::slot("lnx", "x"), true, true);
        assert!(folds.is_collapsed(&FoldKey::new("lnx", "x"), true, true));
        assert!(!folds.is_collapsed(&FoldKey::slot("lnx", "x"), true, true));
    }

    #[test]
    fn tab_presentation_uses_single_plugin_identity_or_generic() {
        assert_eq!(
            tab_presentation([("Lnx", "plugs-connected")]),
            ("Lnx".to_string(), CreoIconName::PlugsConnected)
        );
        assert_eq!(
            tab_presentation([("Lnx", "faders"), ("Other", "gear")]),
            ("Plugins".to_string(), FALLBACK_PLUGIN_ICON)
        );
        assert_eq!(
            tab_presentation(std::iter::empty()),
            ("Plugins".to_string(), FALLBACK_PLUGIN_ICON)
        );
    }
}
