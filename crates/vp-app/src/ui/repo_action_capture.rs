//! PROCs の repo カードから、manifest が指定する Atlas に Action を追加する。

use super::{VpShell, actions_panel};
use crate::pane::{ActionAtlas, ActivitySnapshot};
use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoTextarea,
    TextareaSubmitMode, logical_px, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, IntoElement, ParentElement, SharedString,
    Styled, Window, div,
};
use std::{collections::HashMap, path::Path};
use vp_paths::manifest::{self, ManifestError};

#[derive(Default)]
pub(crate) struct RepoCaptures {
    pub open: Option<String>,
    drafts: HashMap<String, Draft>,
}

struct Draft {
    input: Entity<CreoTextarea>,
    atlas: Result<String, String>,
    submitted: Option<String>,
}

fn configured_atlas(repo: &str) -> Result<String, String> {
    let manifest = manifest::load_manifest(Path::new(repo)).map_err(|e| e.to_string())?;
    if let Some(error) = manifest.as_ref().and_then(|m| {
        m.rejected
            .iter()
            .find(|e| matches!(e, ManifestError::InvalidSpec { field: "creo", .. }))
    }) {
        return Err(error.to_string());
    }
    manifest
        .and_then(|m| m.creo_atlas)
        .ok_or_else(|| ".vp.kdl の creo { atlas \"Atlas ID\"; } に保存先を指定してください".into())
}

fn capture_target<'a>(
    act: &'a ActivitySnapshot,
    configured: &Result<String, String>,
) -> Result<&'a ActionAtlas, String> {
    let id = configured.as_ref().map_err(Clone::clone)?;
    if !matches!(
        act.auth_targets.get("creo").map(String::as_str),
        Some("valid" | "credentialed")
    ) || act.actions_scope.is_empty()
    {
        return Err("Creo Memories と連携すると保存できます".into());
    }
    act.actions_atlases
        .iter()
        .find(|a| a.id == *id && a.writable)
        .ok_or_else(|| format!("Atlas {id} を取得できないか、書き込み権限がありません"))
}

pub(crate) fn open(
    shell: &mut VpShell,
    repo: String,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) {
    let atlas = configured_atlas(&repo);
    if let Some(draft) = shell.actions_panel.repo_captures.drafts.get_mut(&repo) {
        draft.atlas = atlas;
    } else {
        let weak = cx.weak_entity();
        let submit_repo = repo.clone();
        let input = cx.new(|cx| {
            CreoTextarea::new("思いついたことをメモ…（⌘Enter で保存）", cx)
                .with_submit_mode(TextareaSubmitMode::NewlineOnEnter)
                .with_rows(2, Some(5))
                .on_submit(move |_text, window, cx| {
                    let weak = weak.clone();
                    let repo = submit_repo.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |shell, cx| save(shell, &repo, window, cx));
                    });
                })
        });
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        shell.actions_panel.repo_captures.drafts.insert(
            repo.clone(),
            Draft {
                input,
                atlas,
                submitted: None,
            },
        );
    }
    let input = &shell.actions_panel.repo_captures.drafts[&repo].input;
    window.focus(&input.read(cx).focus_handle(cx), cx);
    shell.actions_panel.repo_captures.open = Some(repo);
    cx.notify();
}

fn save(shell: &mut VpShell, repo: &str, window: &mut Window, cx: &mut Context<VpShell>) {
    let Some(draft) = shell.actions_panel.repo_captures.drafts.get(repo) else {
        return;
    };
    // 入力中に manifest が変わったら保存せず、新しい保存先を先に表示する。
    let current_atlas = configured_atlas(repo);
    if current_atlas != draft.atlas {
        shell
            .actions_panel
            .repo_captures
            .drafts
            .get_mut(repo)
            .unwrap()
            .atlas = current_atlas;
        cx.notify();
        return;
    }
    let Ok(target) = capture_target(&shell.ui.sidebar_state.activity, &draft.atlas) else {
        return;
    };
    let atlas_id = target.id.clone();
    let text = draft.input.read(cx).text().to_string();
    let Some(id) = actions_panel::persist_capture(shell, &text, &atlas_id) else {
        return;
    };
    let draft = shell
        .actions_panel
        .repo_captures
        .drafts
        .get_mut(repo)
        .unwrap();
    draft.submitted = Some(id);
    draft
        .input
        .update(cx, |input, cx| input.set_text("", window, cx));
    cx.notify();
}

fn capture_confirmed(items: &[crate::pane::ActionItem], id: &str) -> bool {
    items.iter().any(|a| {
        !a.id.is_empty() && !a.id.starts_with("act-") && a.client_id.as_deref() == Some(id)
    })
}

pub(crate) fn render(shell: &VpShell, repo: &str, cx: &mut Context<VpShell>) -> Option<AnyElement> {
    if shell.actions_panel.repo_captures.open.as_deref() != Some(repo) {
        return None;
    }
    let draft = shell.actions_panel.repo_captures.drafts.get(repo)?;
    let theme = cx.creo_theme();
    let act = &shell.ui.sidebar_state.activity;
    let target = capture_target(act, &draft.atlas);
    let can_save = target.is_ok() && !draft.input.read(cx).text().trim().is_empty();
    let destination = match target {
        Ok(atlas) => format!("保存先: {} ({})", atlas.name, atlas.id),
        Err(error) => error,
    };
    let reload_repo = repo.to_string();
    let save_repo = repo.to_string();
    let status = draft.submitted.as_ref().map(|id| {
        if capture_confirmed(&act.actions, id) {
            "保存しました"
        } else {
            "同期待ち…"
        }
    });
    Some(
        div()
            .w_full()
            .min_w_0()
            .p(logical_px(tokens::SPACING_S))
            .flex()
            .flex_col()
            .gap(logical_px(tokens::SPACING_XS))
            .child(draft.input.clone())
            .child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(destination),
            )
            .children(status.map(|s| {
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .child(s)
            }))
            .children((!act.actions_error.is_empty()).then(|| {
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .child(act.actions_error.clone())
            }))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        CreoButton::new(
                            SharedString::from(format!("repo-action-reload-{repo}")),
                            "再読込",
                        )
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(
                            move |shell, _, window, cx| {
                                open(shell, reload_repo.clone(), window, cx);
                                actions_panel::trigger_actions_refresh(shell, cx);
                            },
                        )),
                    )
                    .child(
                        CreoButton::new(
                            SharedString::from(format!("repo-action-close-{repo}")),
                            "閉じる",
                        )
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _, _, cx| {
                            shell.actions_panel.repo_captures.open = None;
                            cx.notify();
                        })),
                    )
                    .child(
                        CreoButton::new(
                            SharedString::from(format!("repo-action-save-{repo}")),
                            "保存",
                        )
                        .variant(CreoButtonVariant::Primary)
                        .size(CreoButtonSize::S)
                        .disabled(!can_save)
                        .on_click(cx.listener(
                            move |shell, _, window, cx| save(shell, &save_repo, window, cx),
                        )),
                    ),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_capture_is_not_a_confirmed_save() {
        let mut item = crate::pane::ActionItem {
            id: "act-local".into(),
            client_id: Some("act-local".into()),
            ..Default::default()
        };
        assert!(!capture_confirmed(&[item.clone()], "act-local"));
        item.id = "mem_saved".into();
        assert!(capture_confirmed(&[item], "act-local"));
        assert!(!capture_confirmed(&[], "act-local"));
    }

    #[test]
    fn configured_atlas_reports_missing_invalid_and_updated_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().to_str().unwrap();
        let path = dir.path().join(".vp.kdl");
        assert!(configured_atlas(repo).is_err());
        std::fs::write(&path, "creo { atlas 42; }\n").unwrap();
        assert!(configured_atlas(repo).is_err());
        std::fs::write(&path, "creo { atlas \"first\"; }\n").unwrap();
        assert_eq!(configured_atlas(repo), Ok("first".into()));
        std::fs::write(&path, "creo { atlas \"second\"; }\n").unwrap();
        assert_eq!(configured_atlas(repo), Ok("second".into()));
    }

    // mem_1Ci4hJt6UFqj8V6pLPEkm5: 他の Atlas への暗黙フォールバックを防ぐ。
    #[test]
    fn repo_capture_requires_exact_writable_atlas_and_authenticated_scope() {
        let mut act = ActivitySnapshot {
            actions_scope: "account-a".into(),
            ..Default::default()
        };
        act.auth_targets.insert("creo".into(), "valid".into());
        act.actions_atlases = vec![
            ActionAtlas {
                id: "other".into(),
                writable: true,
                ..Default::default()
            },
            ActionAtlas {
                id: "repo-atlas".into(),
                writable: false,
                ..Default::default()
            },
        ];
        assert!(capture_target(&act, &Err("未設定".into())).is_err());
        assert!(capture_target(&act, &Ok("missing".into())).is_err());
        assert!(capture_target(&act, &Ok("repo-atlas".into())).is_err());
        act.actions_atlases[1].writable = true;
        assert_eq!(
            capture_target(&act, &Ok("repo-atlas".into())).unwrap().id,
            "repo-atlas"
        );
        act.auth_targets.clear();
        assert!(capture_target(&act, &Ok("repo-atlas".into())).is_err());
        act.auth_targets
            .insert("creo".into(), "credentialed".into());
        act.actions_scope.clear();
        assert!(capture_target(&act, &Ok("repo-atlas".into())).is_err());
    }

    #[test]
    fn manifest_destination_reaches_shared_actions_payload() {
        let m = manifest::parse_manifest("creo { atlas \"repo-atlas\"; }\n").unwrap();
        let (items, _) = actions_panel::append_captured_action(
            &[],
            "repo のアイデア",
            m.creo_atlas.as_deref().unwrap(),
            "act-test".into(),
        )
        .unwrap();
        let payload: serde_json::Value = serde_json::from_str(
            &actions_panel::build_actions_persist_ipc("account-a", &items),
        )
        .unwrap();
        assert_eq!(payload["scope"], "account-a");
        assert_eq!(payload["items"][0]["atlas_id"], "repo-atlas");
        assert_eq!(payload["items"][0]["bucket"], "ideas");
        assert_eq!(payload["items"][0]["done"], false);
    }
}
