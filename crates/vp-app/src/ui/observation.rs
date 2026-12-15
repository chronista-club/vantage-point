//! 別 session の保存記録を読む専用 Pane。対象の chat / console / focus を操作しない。

use creo_ui_gpui::{CreoAppThemeExt, CreoPane, logical_px, to_rgba, tokens};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use serde::Deserialize;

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
    conversation: Option<String>,
    source: Option<String>,
    availability: String,
}

#[derive(Deserialize)]
pub(crate) struct ObservationItem {
    source: String,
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

fn event_text(event: &serde_json::Value) -> Option<String> {
    match event["kind"].as_str()? {
        "user_message" => Some(format!("USER: {}", event["text"].as_str()?)),
        "message_chunk" => Some(format!("ASSISTANT: {}", event["text"].as_str()?)),
        "notice" => Some(format!("NOTICE: {}", event["message"].as_str()?)),
        "tool_call" => Some(format!(
            "TOOL {}: {}",
            event["name"].as_str()?,
            event["input"]
        )),
        "tool_call_update" => Some(format!(
            "RESULT{}: {}",
            if event["is_error"].as_bool().unwrap_or(false) {
                " ERROR"
            } else {
                ""
            },
            event["content"].as_str()?
        )),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn service_notice_has_visible_text() {
    let event = serde_json::json!({"kind":"notice","message":"daemon stopped"});
    assert_eq!(
        event_text(&event).as_deref(),
        Some("NOTICE: daemon stopped")
    );
}

pub(crate) fn render_pane(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let mut body = div()
        .id("observation-body")
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_S))
        .p(logical_px(tokens::SPACING_S));
    let selected = shell.observation_ui.selected.clone();
    body = body.child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .font_weight(gpui::FontWeight::BOLD)
                    .child("Observation"),
            )
            .child(
                div()
                    .id("observation-close")
                    .cursor_pointer()
                    .child("×")
                    .on_click(cx.listener(|shell, _ev, _win, cx| toggle(shell, cx))),
            ),
    );
    if shell.observation_ui.loading {
        body = body.child(div().child("読み取り中…"));
    }
    if let Some(error) = &shell.observation_ui.error {
        body = body.child(
            div()
                .text_color(to_rgba(theme.semantic_error))
                .child(error.clone()),
        );
    }
    if selected.is_some() {
        let refresh_target = selected.clone().unwrap_or_default();
        body = body.child(
            div()
                .flex()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .id("observation-latest")
                        .cursor_pointer()
                        .child("最新を読む")
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            select(shell, refresh_target.clone(), cx)
                        })),
                )
                .child(
                    div()
                        .id("observation-back")
                        .cursor_pointer()
                        .child("一覧")
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.observation_ui.selected = None;
                            shell.observation_ui.snapshot = None;
                            shell.observation_ui.items.clear();
                            shell.observation_ui.coverage.clear();
                            shell.observation_ui.next_cursor = None;
                            shell.observation_ui.generation += 1;
                            cx.notify();
                        })),
                ),
        );
        for coverage in &shell.observation_ui.coverage {
            body = body.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(coverage.clone()),
            );
        }
        for item in &shell.observation_ui.items {
            let mut block = div()
                .flex()
                .flex_col()
                .gap(logical_px(3.0))
                .border_b_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(format!(
                            "{} · {} · {}{}",
                            item.position,
                            item.source,
                            item.timestamp.as_deref().unwrap_or("時刻不明"),
                            if item.truncated { " · truncated" } else { "" }
                        )),
                );
            for event in &item.events {
                if let Some(text) = event_text(event) {
                    block = block.child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .text_color(to_rgba(theme.text_primary))
                            .child(text),
                    );
                }
            }
            if item.content_unavailable {
                block = block.child(div().child("非公開または未解釈の step"));
            }
            body = body.child(block);
        }
        if shell.observation_ui.next_cursor.is_some() {
            body = body.child(
                div()
                    .id("observation-older")
                    .cursor_pointer()
                    .child("古い記録を読む")
                    .on_click(cx.listener(|shell, _ev, _win, cx| older(shell, cx))),
            );
        }
    } else {
        for target in &shell.observation_ui.targets {
            let id = target.id.clone();
            let label = format!(
                "{}/{} #{} · {} · {} · {} · {}",
                target.repo,
                target.lane,
                target.session,
                target.engine,
                target.availability,
                target.conversation.as_deref().unwrap_or("会話 ID なし"),
                target.source.as_deref().unwrap_or("出典なし")
            );
            body = body.child(
                div()
                    .id(SharedString::from(format!(
                        "observation-target-{}",
                        target.id
                    )))
                    .cursor_pointer()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .child(label)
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
