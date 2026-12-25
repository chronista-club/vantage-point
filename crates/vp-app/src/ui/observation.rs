//! Lane Summary — 別 session の保存記録（活動ダイジェスト）を横から読む専用 Pane。
//! 対象の chat / console / focus を操作しない。中身は `vp observe` の出力。

use std::sync::{Arc, LazyLock};

use chrono::{DateTime, NaiveDate, TimeZone};
use creo_ui_gpui::{
    CreoIcon, CreoIconName, CreoIconSize, CreoPane, CreoTheme, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use serde::Deserialize;

use crate::daemon_wire::LaneInfo;

/// GUI と同じ OS ユーザーの CLI reader を別 process で呼ぶ。daemon transport を経由しない。
async fn local_observe(args: Vec<String>) -> anyhow::Result<serde_json::Value> {
    tokio::task::spawn_blocking(move || {
        let vp = crate::daemon::launcher::locate_vp_binary();
        let mut command = std::process::Command::new(vp);
        command.arg("observe").args(args);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(crate::daemon::launcher::CREATE_NO_WINDOW);
        }
        let output = command.output()?;
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "vp observe: {}",
                error.chars().take(1000).collect::<String>()
            );
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    })
    .await?
}

#[derive(Clone, Deserialize)]
pub(crate) struct ObservationTarget {
    id: String,
    repo: String,
    lane: String,
    session: u32,
    engine: String,
    // 会話 ID（UUID）は表示しない（読み手のノイズ）。選択は `id` で足りる。
    source: Option<String>,
    availability: String,
}

#[derive(Deserialize)]
pub(crate) struct ObservationItem {
    position: i64,
    timestamp: Option<String>,
    events: Vec<serde_json::Value>,
    truncated: bool,
    content_unavailable: bool,
}

#[derive(Deserialize)]
struct ListReply {
    targets: Vec<ObservationTarget>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Inspection {
    snapshot: String,
    items: Vec<ObservationItem>,
    coverage: Vec<String>,
}

#[derive(Deserialize)]
struct Page {
    items: Vec<ObservationItem>,
    next_cursor: Option<String>,
    coverage: Vec<String>,
}

use super::VpShell;

#[derive(Default)]
pub(crate) struct ObservationUi {
    pub open: bool,
    pub targets: Vec<ObservationTarget>,
    pub selected: Option<String>,
    pub snapshot: Option<String>,
    pub items: Vec<ObservationItem>,
    pub coverage: Vec<String>,
    pub next_cursor: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
    generation: u64,
}

pub(crate) fn toggle(shell: &mut VpShell, cx: &mut Context<VpShell>) {
    shell.observation_ui.open = !shell.observation_ui.open;
    if shell.observation_ui.open {
        load_targets(shell, cx);
    } else {
        cx.notify();
    }
}

fn load_targets(shell: &mut VpShell, cx: &mut Context<VpShell>) {
    shell.observation_ui.loading = true;
    shell.observation_ui.error = None;
    shell.observation_ui.generation += 1;
    let generation = shell.observation_ui.generation;
    let runtime = shell.runtime.rt_handle.clone();
    cx.spawn(async move |this, cx| {
        let result = runtime
            .spawn(async move {
                let mut targets = Vec::new();
                let mut cursor: Option<String> = None;
                loop {
                    let mut args = vec!["list".into(), "--limit".into(), "100".into()];
                    if let Some(value) = cursor.as_ref() {
                        args.push("--cursor".into());
                        args.push(value.clone());
                    }
                    let value = local_observe(args).await?;
                    let page: ListReply = serde_json::from_value(value)?;
                    targets.extend(page.targets);
                    match page.next_cursor {
                        Some(next) => cursor = Some(next),
                        None => break,
                    }
                }
                Ok::<Vec<ObservationTarget>, anyhow::Error>(targets)
            })
            .await;
        let _ = this.update(cx, |shell, cx| {
            if shell.observation_ui.generation != generation {
                return;
            }
            shell.observation_ui.loading = false;
            match result {
                Ok(Ok(targets)) => shell.observation_ui.targets = targets,
                Ok(Err(error)) => shell.observation_ui.error = Some(error.to_string()),
                Err(error) => shell.observation_ui.error = Some(error.to_string()),
            }
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

fn select(shell: &mut VpShell, target: String, cx: &mut Context<VpShell>) {
    shell.observation_ui.selected = Some(target.clone());
    shell.observation_ui.snapshot = None;
    shell.observation_ui.items.clear();
    shell.observation_ui.coverage.clear();
    shell.observation_ui.next_cursor = None;
    shell.observation_ui.loading = true;
    shell.observation_ui.error = None;
    shell.observation_ui.generation += 1;
    let generation = shell.observation_ui.generation;
    let runtime = shell.runtime.rt_handle.clone();
    cx.spawn(async move |this, cx| {
        let result = runtime
            .spawn(async move {
                let value = local_observe(vec!["inspect".into(), target]).await?;
                Ok::<Inspection, anyhow::Error>(serde_json::from_value(value)?)
            })
            .await;
        let _ = this.update(cx, |shell, cx| {
            if shell.observation_ui.generation != generation {
                return;
            }
            shell.observation_ui.loading = false;
            match result {
                Ok(Ok(inspection)) => {
                    shell.observation_ui.snapshot = Some(inspection.snapshot);
                    shell.observation_ui.items = inspection.items;
                    shell.observation_ui.coverage = inspection.coverage;
                    // inspect は最新の少量表示。古い範囲へ進む cursor は snapshot から再読する。
                    shell.observation_ui.next_cursor = shell.observation_ui.snapshot.clone();
                }
                Ok(Err(error)) => shell.observation_ui.error = Some(error.to_string()),
                Err(error) => shell.observation_ui.error = Some(error.to_string()),
            }
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

fn older(shell: &mut VpShell, cx: &mut Context<VpShell>) {
    let Some(cursor) = shell.observation_ui.next_cursor.clone() else {
        return;
    };
    if shell.observation_ui.loading {
        return;
    }
    shell.observation_ui.loading = true;
    shell.observation_ui.error = None;
    shell.observation_ui.generation += 1;
    let generation = shell.observation_ui.generation;
    let runtime = shell.runtime.rt_handle.clone();
    cx.spawn(async move |this, cx| {
        let result = runtime
            .spawn(async move {
                let value =
                    local_observe(vec!["read".into(), cursor, "--limit".into(), "20".into()])
                        .await?;
                Ok::<Page, anyhow::Error>(serde_json::from_value(value)?)
            })
            .await;
        let _ = this.update(cx, |shell, cx| {
            if shell.observation_ui.generation != generation {
                return;
            }
            shell.observation_ui.loading = false;
            match result {
                Ok(Ok(page)) => {
                    let seen: std::collections::HashSet<_> = shell
                        .observation_ui
                        .items
                        .iter()
                        .map(|item| item.position)
                        .collect();
                    shell.observation_ui.items.extend(
                        page.items
                            .into_iter()
                            .filter(|item| !seen.contains(&item.position)),
                    );
                    shell.observation_ui.next_cursor = page.next_cursor;
                    shell.observation_ui.coverage = page.coverage;
                }
                Ok(Err(error)) => shell.observation_ui.error = Some(error.to_string()),
                Err(error) => shell.observation_ui.error = Some(error.to_string()),
            }
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

// ── アイコン ───────────────────────────────────────────────────────────────

/// Phosphor `megaphone`（Regular、MIT、256×256）。`board_pane` と同じく `fill="#000000"` の
/// アルファマスクにして、テーマ色で tint する。
const SVG_MEGAPHONE_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" fill="#000000"><path d="M248,120a48.05,48.05,0,0,0-48-48H160.2c-2.91-.17-53.62-3.74-101.91-44.24A16,16,0,0,0,32,40V200a16,16,0,0,0,26.29,12.25c37.77-31.68,77-40.76,93.71-43.3v31.72A16,16,0,0,0,159.12,214l11,7.33A16,16,0,0,0,194.5,212l11.77-44.36A48.07,48.07,0,0,0,248,120ZM48,199.93V40h0c42.81,35.91,86.63,45,104,47.24v65.48C134.65,155,90.84,164.07,48,199.93Zm131,8,0,.11-11-7.33V168h21.6ZM200,152H168V88h32a32,32,0,1,1,0,64Z"/></svg>"##;
static SVG_MEGAPHONE: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_MEGAPHONE_BYTES));

/// Lane Summary のアイコン（Center 右上ヘッダ）。
#[must_use]
pub(crate) fn lane_summary_icon_svg() -> Arc<[u8]> {
    Arc::clone(&SVG_MEGAPHONE)
}

// ── 対象一覧の整形（data → data）─────────────────────────────────────────────

/// 読取状態（`vp observe list` の `availability`）を人が読む言葉へ。
#[must_use]
pub(crate) fn availability_label(availability: &str) -> String {
    match availability {
        "readable" => "読取可",
        "readable_source_only" => "出典のみ読取可",
        "missing" | "no_record" => "記録なし",
        "no_conversation_id" => "会話 ID なし",
        "unsupported" => "未対応",
        "" => "状態不明",
        other => return other.to_string(),
    }
    .to_string()
}

/// 出典の種別だけを短く（パスや UUID のファイル名はノイズなので出さない）。
#[must_use]
pub(crate) fn source_kind_label(source: Option<&str>) -> Option<&'static str> {
    let source = source?;
    let ext = std::path::Path::new(source)
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    match ext.as_str() {
        "jsonl" => Some("JSONL 記録"),
        // Codex の圧縮記録（`.jsonl.zst`）
        "zst" if source.to_ascii_lowercase().ends_with(".jsonl.zst") => Some("JSONL 記録"),
        "db" | "sqlite" => Some("SQLite"),
        "log" => Some("ログ"),
        _ => None,
    }
}

/// 一覧の 1 行（カード）に載せる要約。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetSummary {
    /// 上段の主見出し（Repo / Lane）
    pub heading: String,
    /// サイドバーのセッション名（引けたときだけ）
    pub title: Option<String>,
    /// `#N`（session 番号を持たない service 等は無し）
    pub session: Option<String>,
    pub engine: String,
    /// 下段: 読取状態と出典種別
    pub detail: String,
    pub readable: bool,
}

#[must_use]
pub(crate) fn summarize_target(target: &ObservationTarget, title: Option<&str>) -> TargetSummary {
    let repo = target.repo.trim();
    let lane = target.lane.trim();
    let heading = if repo == "world" && lane == "service" {
        "Machine · service".to_string()
    } else if repo.is_empty() || repo == "unknown" {
        "Repo 不明".to_string()
    } else if lane.is_empty() || lane == "unknown" {
        repo.to_string()
    } else {
        format!("{repo} / {lane}")
    };
    let mut detail = availability_label(&target.availability);
    if let Some(kind) = source_kind_label(target.source.as_deref()) {
        detail.push_str(" · ");
        detail.push_str(kind);
    }
    TargetSummary {
        heading,
        title: title
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        session: (target.session > 0).then(|| format!("#{}", target.session)),
        engine: target.engine.clone(),
        detail,
        readable: target.availability.starts_with("readable"),
    }
}

/// サイドバーが知っているセッション名を引く（registry の `title` → Claude の `/rename`。
/// どちらも利用者が付けた名前で、自動生成の題名は拾わない）。
#[must_use]
pub(crate) fn lookup_session_title<'a>(
    lanes: impl IntoIterator<Item = &'a LaneInfo>,
    session_titles: &std::collections::HashMap<String, String>,
    repo: &str,
    lane: &str,
    session: u32,
) -> Option<String> {
    let lane_name = vp_paths::canonical_lane_name(lane);
    let info = lanes.into_iter().find(|info| {
        info.address.repo == repo && vp_paths::canonical_lane_name(&info.address.name) == lane_name
    })?;
    super::workspace::session_custom_title(info, session, session_titles)
}

// ── 記録の整形（data → data）───────────────────────────────────────────────

/// 1 行要約の上限（長い JSON や tool の結果でダイジェストを埋めない）。
pub(crate) const COMPACT_MAX_CHARS: usize = 140;

/// 空白・改行を 1 つに詰め、`max` 文字を超えたら `…` で切る。
#[must_use]
pub(crate) fn compact_one_line(raw: &str, max: usize) -> String {
    let joined = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= max {
        return joined;
    }
    let mut cut: String = joined.chars().take(max).collect();
    cut.push('…');
    cut
}

/// 話者・種別。見た目（左アクセント線とラベルの色）はここで決まる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventTone {
    User,
    Assistant,
    Tool,
    Result,
    ResultError,
    Notice,
}

impl EventTone {
    /// Tool / Result は 1 行の控えめな要約にする。
    #[must_use]
    pub(crate) const fn is_compact(self) -> bool {
        matches!(self, Self::Tool | Self::Result | Self::ResultError)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventView {
    pub tone: EventTone,
    pub label: String,
    pub text: String,
}

/// `vp observe` の event 1 件を表示用に整える。表示しない種別は `None`。
#[must_use]
pub(crate) fn event_view(event: &serde_json::Value) -> Option<EventView> {
    let view = |tone, label: &str, text: String| EventView {
        tone,
        label: label.to_string(),
        text,
    };
    match event["kind"].as_str()? {
        "user_message" => Some(view(
            EventTone::User,
            "User",
            event["text"].as_str()?.trim().to_string(),
        )),
        "message_chunk" => Some(view(
            EventTone::Assistant,
            "Assistant",
            event["text"].as_str()?.trim().to_string(),
        )),
        "notice" => Some(view(
            EventTone::Notice,
            "Notice",
            event["message"].as_str()?.trim().to_string(),
        )),
        "tool_call" => {
            let name = event["name"].as_str()?;
            let input = match &event["input"] {
                serde_json::Value::Null => String::new(),
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            Some(view(
                EventTone::Tool,
                &format!("Tool · {name}"),
                compact_one_line(&input, COMPACT_MAX_CHARS),
            ))
        }
        "tool_call_update" => {
            let content = compact_one_line(event["content"].as_str()?, COMPACT_MAX_CHARS);
            Some(if event["is_error"].as_bool().unwrap_or(false) {
                view(EventTone::ResultError, "Result · Error", content)
            } else {
                view(EventTone::Result, "Result", content)
            })
        }
        _ => None,
    }
}

/// ISO 8601 の時刻を短く。今日なら `HH:MM`、今年なら `MM/DD HH:MM`、それ以前は `YYYY/MM/DD HH:MM`。
/// 解釈できない文字列は先頭 16 文字をそのまま返す（情報は落とさない）。
#[must_use]
pub(crate) fn short_timestamp<Tz: TimeZone>(raw: &str, tz: &Tz, today: NaiveDate) -> String {
    let Ok(parsed) = DateTime::parse_from_rfc3339(raw.trim()) else {
        return raw.trim().chars().take(16).collect();
    };
    let local = parsed.with_timezone(tz).naive_local();
    if local.date() == today {
        local.format("%H:%M").to_string()
    } else if local.format("%Y").to_string() == today.format("%Y").to_string() {
        local.format("%m/%d %H:%M").to_string()
    } else {
        local.format("%Y/%m/%d %H:%M").to_string()
    }
}

/// 表示用の時刻（ローカル時刻）。
fn display_time(raw: Option<&str>) -> String {
    match raw {
        Some(raw) => {
            let now = chrono::Local::now();
            short_timestamp(raw, &chrono::Local, now.date_naive())
        }
        None => "時刻不明".to_string(),
    }
}

// ── 描画 ───────────────────────────────────────────────────────────────────

/// 控えめなボタン（地側の枠線 + 単色アイコン + 小さな文字）。
fn quiet_button(
    id: &'static str,
    icon: CreoIconName,
    label: &'static str,
    theme: &CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .flex_shrink_0()
        .h(logical_px(22.0))
        .px(logical_px(8.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(
            CreoIcon::new(icon)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_tertiary)),
        )
        .child(
            div()
                .whitespace_nowrap()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(label),
        )
}

/// Engine の小さなバッジ。
fn engine_badge(engine: &str, theme: &CreoTheme) -> gpui::Div {
    div()
        .flex_shrink_0()
        .px(logical_px(5.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .text_size(logical_px(10.0))
        .text_color(to_rgba(theme.text_secondary))
        .child(SharedString::from(engine.to_string()))
}

/// カード・選択中ヘッダ共通の上段（Repo / Lane ＋ セッション名 ＋ #N ＋ Engine）。
fn summary_top_row(summary: &TargetSummary, theme: &CreoTheme) -> gpui::Div {
    let mut row = div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(logical_px(6.0))
        .child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::NORMAL)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(summary.heading.clone())),
        );
    if let Some(title) = &summary.title {
        row = row.child(
            div()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::NORMAL)
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(title.clone())),
        );
    }
    if let Some(session) = &summary.session {
        row = row.child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(session.clone())),
        );
    }
    if !summary.engine.is_empty() {
        row = row.child(engine_badge(&summary.engine, theme));
    }
    row
}

fn target_summary(shell: &VpShell, target: &ObservationTarget) -> TargetSummary {
    let state = &shell.ui.sidebar_state;
    let title = lookup_session_title(
        state.lanes_by_repo.values().flatten(),
        &state.session_titles,
        &target.repo,
        &target.lane,
        target.session,
    );
    summarize_target(target, title.as_deref())
}

fn render_event(view: EventView, theme: &CreoTheme) -> gpui::Div {
    let (accent, label_color) = match view.tone {
        EventTone::User => (theme.brand_primary, theme.brand_primary),
        EventTone::Assistant | EventTone::Tool | EventTone::Result => {
            (theme.surface_border_subtle, theme.text_tertiary)
        }
        EventTone::ResultError => (theme.semantic_error, theme.semantic_error),
        EventTone::Notice => (theme.semantic_warning, theme.semantic_warning),
    };
    let label = div()
        .flex_shrink_0()
        .text_size(logical_px(10.0))
        .font_weight(gpui::FontWeight::NORMAL)
        .text_color(to_rgba(label_color))
        .child(SharedString::from(view.label));
    let el = div()
        .border_l_2()
        .border_color(to_rgba(accent))
        .pl(logical_px(8.0));
    if view.tone.is_compact() {
        // Tool / Result は 1 行の要約（地側トーン）
        el.min_w_0()
            .flex()
            .items_center()
            .gap(logical_px(6.0))
            .child(label)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(view.text)),
            )
    } else {
        el.flex()
            .flex_col()
            .gap(logical_px(2.0))
            .child(label)
            .child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(view.text)),
            )
    }
}

fn back_to_list(shell: &mut VpShell, cx: &mut Context<VpShell>) {
    shell.observation_ui.selected = None;
    shell.observation_ui.snapshot = None;
    shell.observation_ui.items.clear();
    shell.observation_ui.coverage.clear();
    shell.observation_ui.next_cursor = None;
    shell.observation_ui.generation += 1;
    cx.notify();
}

pub(crate) fn render_pane(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let mut body = div()
        .id("observation-body")
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_S))
        .p(logical_px(tokens::SPACING_S));
    let selected = shell.observation_ui.selected.clone();

    // ヘッダ: タイトル（見出しだけ SEMIBOLD）+ 地側のサブテキスト + Close
    body = body.child(
        div()
            .flex()
            .items_start()
            .justify_between()
            .gap(logical_px(tokens::SPACING_S))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(logical_px(2.0))
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_M))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(to_rgba(theme.text_primary))
                            .child("Lane Summary"),
                    )
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child("他セッションの活動ダイジェスト · 読み取り専用"),
                    ),
            )
            .child(
                div()
                    .id("observation-close")
                    .role(gpui::Role::Button)
                    .aria_label("Lane Summary を閉じる")
                    .flex_shrink_0()
                    .size(logical_px(22.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .child(
                        CreoIcon::new(CreoIconName::Close)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.text_tertiary)),
                    )
                    .on_click(cx.listener(|shell, _ev, _win, cx| toggle(shell, cx))),
            ),
    );
    if shell.observation_ui.loading {
        body = body.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("読み取り中…"),
        );
    }
    if let Some(error) = &shell.observation_ui.error {
        body = body.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.semantic_error))
                .child(error.clone()),
        );
    }
    if let Some(selected_id) = selected {
        // 選択中ターゲットの見出し + 戻る / 最新を読む
        let refresh_target = selected_id.clone();
        let mut selected_header = div()
            .flex()
            .flex_col()
            .gap(logical_px(6.0))
            .pb(logical_px(6.0))
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle));
        if let Some(target) = shell
            .observation_ui
            .targets
            .iter()
            .find(|target| target.id == selected_id)
        {
            selected_header =
                selected_header.child(summary_top_row(&target_summary(shell, target), &theme));
        }
        selected_header = selected_header.child(
            div()
                .flex()
                .gap(logical_px(6.0))
                .child(
                    quiet_button(
                        "observation-back",
                        CreoIconName::ArrowLeft,
                        "一覧へ戻る",
                        &theme,
                    )
                    .on_click(cx.listener(|shell, _ev, _win, cx| back_to_list(shell, cx))),
                )
                .child(
                    quiet_button(
                        "observation-latest",
                        CreoIconName::ArrowsClockwise,
                        "最新を読む",
                        &theme,
                    )
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        select(shell, refresh_target.clone(), cx)
                    })),
                ),
        );
        body = body.child(selected_header);
        for coverage in &shell.observation_ui.coverage {
            body = body.child(
                div()
                    .text_size(logical_px(10.0))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(coverage.clone()),
            );
        }
        for item in &shell.observation_ui.items {
            let mut meta = display_time(item.timestamp.as_deref());
            if item.truncated {
                meta.push_str(" · 一部省略");
            }
            let mut block = div()
                .flex()
                .flex_col()
                .gap(logical_px(4.0))
                .pb(logical_px(6.0))
                .child(
                    div()
                        .text_size(logical_px(10.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(meta)),
                );
            for view in item.events.iter().filter_map(event_view) {
                block = block.child(render_event(view, &theme));
            }
            if item.content_unavailable {
                block = block.child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child("非公開または未解釈の step"),
                );
            }
            body = body.child(block);
        }
        if shell.observation_ui.next_cursor.is_some() {
            body = body.child(
                div().flex().justify_center().child(
                    quiet_button(
                        "observation-older",
                        CreoIconName::ChevronDown,
                        "古い記録を読む",
                        &theme,
                    )
                    .on_click(cx.listener(|shell, _ev, _win, cx| older(shell, cx))),
                ),
            );
        }
    } else {
        // 対象セッション一覧 — ホバーで反応するカード行（上段: 図 / 下段: 地）
        for target in &shell.observation_ui.targets {
            let id = target.id.clone();
            let summary = target_summary(shell, target);
            // 読めない対象は下段をさらに沈める
            let detail_opacity = if summary.readable { 1.0 } else { 0.7 };
            body = body.child(
                div()
                    .id(SharedString::from(format!(
                        "observation-target-{}",
                        target.id
                    )))
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(format!(
                        "{} {}",
                        summary.heading,
                        summary.session.clone().unwrap_or_default()
                    )))
                    .flex()
                    .flex_col()
                    .gap(logical_px(3.0))
                    .px(logical_px(8.0))
                    .py(logical_px(6.0))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .child(summary_top_row(&summary, &theme))
                    .child(
                        div()
                            .opacity(detail_opacity)
                            .text_size(logical_px(10.0))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(SharedString::from(summary.detail.clone())),
                    )
                    .on_click(
                        cx.listener(move |shell, _ev, _win, cx| select(shell, id.clone(), cx)),
                    ),
            );
        }
    }
    div()
        .w(logical_px(420.0))
        .h_full()
        .flex_shrink_0()
        .child(CreoPane::new("observation", body).multi_pane(true))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn target(repo: &str, lane: &str, session: u32, availability: &str) -> ObservationTarget {
        ObservationTarget {
            id: "t".into(),
            repo: repo.into(),
            lane: lane.into(),
            session,
            engine: "claude".into(),
            source: Some("/Users/x/.claude/projects/p/0f2c-uuid.jsonl".into()),
            availability: availability.into(),
        }
    }

    #[test]
    fn megaphone_icon_is_tintable_phosphor_mask() {
        let svg = lane_summary_icon_svg();
        let text = std::str::from_utf8(&svg).unwrap();
        assert!(text.starts_with("<svg"));
        assert!(text.contains(r#"viewBox="0 0 256 256""#));
        assert!(text.contains(r##"fill="#000000""##));
        assert!(!text.contains("currentColor"));
        // Phosphor Regular `megaphone` の path そのもの（書き写しの誤りを防ぐ）
        assert!(text.contains(r#"<path d="M248,120a48.05,48.05,0,0,0-48-48H160.2c-2.91-.17-53.62-3.74-101.91-44.24A16,16,0,0,0,32,40V200"#));
        assert!(text.ends_with(r#"M200,152H168V88h32a32,32,0,1,1,0,64Z"/></svg>"#));
    }

    #[test]
    fn availability_is_humanized() {
        assert_eq!(availability_label("readable"), "読取可");
        assert_eq!(availability_label("readable_source_only"), "出典のみ読取可");
        assert_eq!(availability_label("missing"), "記録なし");
        assert_eq!(availability_label("no_record"), "記録なし");
        assert_eq!(availability_label("no_conversation_id"), "会話 ID なし");
        assert_eq!(availability_label("unsupported"), "未対応");
        assert_eq!(availability_label(""), "状態不明");
        // 未知の値は落とさずそのまま
        assert_eq!(availability_label("future_state"), "future_state");
    }

    #[test]
    fn source_kind_hides_paths_and_uuids() {
        assert_eq!(
            source_kind_label(Some("/a/b/0f2c-uuid.jsonl")),
            Some("JSONL 記録")
        );
        assert_eq!(
            source_kind_label(Some("/h/.local/share/opencode/opencode.db")),
            Some("SQLite")
        );
        assert_eq!(
            source_kind_label(Some("/s/log/daemon.kdl.log")),
            Some("ログ")
        );
        assert_eq!(
            source_kind_label(Some("/c/rollout-1-abc.jsonl.zst")),
            Some("JSONL 記録")
        );
        assert_eq!(source_kind_label(Some("/s/other.zst")), None);
        assert_eq!(source_kind_label(Some("/s/no-ext")), None);
        assert_eq!(source_kind_label(None), None);
    }

    #[test]
    fn target_summary_splits_figure_and_ground_without_debug_noise() {
        let summary = summarize_target(&target("vp", "lead", 2, "readable"), Some("  設計の相談 "));
        assert_eq!(summary.heading, "vp / lead");
        assert_eq!(summary.title.as_deref(), Some("設計の相談"));
        assert_eq!(summary.session.as_deref(), Some("#2"));
        assert_eq!(summary.engine, "claude");
        assert_eq!(summary.detail, "読取可 · JSONL 記録");
        assert!(summary.readable);
        // 内部 UUID は出さない
        assert!(!summary.detail.contains("uuid"));
        assert!(!summary.heading.contains("uuid"));

        let mut missing = target("vp", "lead", 1, "no_conversation_id");
        missing.source = None;
        let summary = summarize_target(&missing, Some("   "));
        assert_eq!(summary.title, None);
        assert_eq!(summary.detail, "会話 ID なし");
        assert!(!summary.readable);

        let service = summarize_target(&target("world", "service", 0, "readable"), None);
        assert_eq!(service.heading, "Machine · service");
        assert_eq!(service.session, None);

        let orphan = summarize_target(
            &target("unknown", "unknown", 0, "readable_source_only"),
            None,
        );
        assert_eq!(orphan.heading, "Repo 不明");
        assert!(orphan.readable);
    }

    #[test]
    fn session_title_prefers_registry_title_then_sidebar_titles() {
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "sessions": {"root": 1, "focused": 1, "sessions": [
                {"key": 1, "agent": "claude", "title": "名付けた題"},
                {"key": 2, "agent": "codex"}
            ]}
        }))
        .unwrap();
        let mut titles = std::collections::HashMap::new();
        titles.insert("vp/lane/lead#2".to_string(), "rename した題".to_string());
        let lanes = [lane];
        assert_eq!(
            lookup_session_title(&lanes, &titles, "vp", "lead", 1).as_deref(),
            Some("名付けた題")
        );
        assert_eq!(
            lookup_session_title(&lanes, &titles, "vp", "lead", 2).as_deref(),
            Some("rename した題")
        );
        // 旧予約名（root / main）も同じ lane として引ける
        assert_eq!(
            lookup_session_title(&lanes, &titles, "vp", "root", 1).as_deref(),
            Some("名付けた題")
        );
        assert_eq!(lookup_session_title(&lanes, &titles, "vp", "lead", 3), None);
        assert_eq!(
            lookup_session_title(&lanes, &titles, "other", "lead", 1),
            None
        );
    }

    #[test]
    fn compact_one_line_collapses_whitespace_and_truncates() {
        assert_eq!(compact_one_line("a\n  b\tc", 10), "a b c");
        assert_eq!(compact_one_line("あいうえお", 5), "あいうえお");
        assert_eq!(compact_one_line("あいうえおか", 5), "あいうえお…");
    }

    #[test]
    fn event_view_replaces_raw_prefixes_with_quiet_labels() {
        let user =
            event_view(&serde_json::json!({"kind":"user_message","text":" やって \n"})).unwrap();
        assert_eq!(
            user,
            EventView {
                tone: EventTone::User,
                label: "User".into(),
                text: "やって".into()
            }
        );

        let assistant =
            event_view(&serde_json::json!({"kind":"message_chunk","text":"了解"})).unwrap();
        assert_eq!(assistant.tone, EventTone::Assistant);
        assert_eq!(assistant.label, "Assistant");

        let notice =
            event_view(&serde_json::json!({"kind":"notice","message":"daemon stopped"})).unwrap();
        assert_eq!(notice.tone, EventTone::Notice);
        assert_eq!(notice.text, "daemon stopped");

        let long = "x".repeat(500);
        let tool = event_view(&serde_json::json!({
            "kind":"tool_call","name":"Bash","input":{"command": long}
        }))
        .unwrap();
        assert_eq!(tool.tone, EventTone::Tool);
        assert_eq!(tool.label, "Tool · Bash");
        assert_eq!(tool.text.chars().count(), COMPACT_MAX_CHARS + 1);
        assert!(tool.text.ends_with('…'));
        assert!(tool.tone.is_compact());

        let result = event_view(&serde_json::json!({
            "kind":"tool_call_update","content":"ok\nline2"
        }))
        .unwrap();
        assert_eq!(result.tone, EventTone::Result);
        assert_eq!(result.label, "Result");
        assert_eq!(result.text, "ok line2");

        let error = event_view(&serde_json::json!({
            "kind":"tool_call_update","content":"boom","is_error":true
        }))
        .unwrap();
        assert_eq!(error.tone, EventTone::ResultError);
        assert_eq!(error.label, "Result · Error");

        assert_eq!(event_view(&serde_json::json!({"kind":"unknown"})), None);
        assert_eq!(event_view(&serde_json::json!({"kind":"tool_call"})), None);
    }

    #[test]
    fn short_timestamp_uses_local_time_and_drops_redundant_date() {
        let jst = FixedOffset::east_opt(9 * 3600).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        // UTC 03:21 = JST 12:21（今日）
        assert_eq!(
            short_timestamp("2026-12-18T03:21:09.123Z", &jst, today),
            "12:21"
        );
        // 日付をまたぐ: UTC 12/17 16:05 = JST 12/18 01:05
        assert_eq!(
            short_timestamp("2026-12-17T16:05:00Z", &jst, today),
            "01:05"
        );
        assert_eq!(
            short_timestamp("2026-12-01T00:00:00+09:00", &jst, today),
            "12/01 00:00"
        );
        assert_eq!(
            short_timestamp("2025-03-04T05:06:00+09:00", &jst, today),
            "2025/03/04 05:06"
        );
        // 解釈できない値は先頭 16 文字
        assert_eq!(
            short_timestamp("not a timestamp at all", &jst, today),
            "not a timestamp "
        );
    }
}
