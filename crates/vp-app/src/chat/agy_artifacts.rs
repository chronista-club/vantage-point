//! agy（Antigravity）の Artifact を Chat のカードにし、VP Board へ投影する。
//!
//! Artifact は、agy が会話の置き場（`~/.gemini/antigravity-cli/brain/<会話 id>/`）に書く計画書・レポート
//! （`.md`）と Blueprint（`.html`）。`write_file` / `edit_file` の引数 `ArtifactMetadata` に要約と
//! 「見せてよいか」「返事が欲しいか」が載り、同じ内容が `<file>.metadata.json` にも書かれる
//! （2026-12-24 に手元の実物 12 回の書き込みで確認、agy 1.6.4 まで）。
//!
//! - Calculations: [`artifact_writes`] / [`ArtifactMeta`] の 2 つの読み / [`plan_projection`] / [`compose_with_draft`]
//! - Actions（I/O は UI スレッドの外）: `metadata.json` の補完・Board への投影・承認とフィードバック

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName, CreoIconSize, CreoPill,
    CreoPillSize, CreoPillVariant, logical_px, to_rgba, tokens,
};
use gpui::{AnyElement, Context, IntoElement, ParentElement, SharedString, Styled, Window, div};
use serde_json::{Value, json};

use super::media::{MAX_BOARD_HTML_BYTES, display_file_name, is_unc_path, read_capped};
use super::model::{ChatItem, SubmitIntent};
use super::view::{CHAT_CONTENT_PAD_X_PX, bounded_block, fixed_slot, wrap_text_slot};
use crate::ui::VpShell;

/// agy の会話の置き場（home からの相対）。
const BRAIN_DIR: [&str; 3] = [".gemini", "antigravity-cli", "brain"];
/// `metadata.json` を読む上限（要約だけの小さな file）。
const MAX_SIDECAR_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArtifactKind {
    Markdown,
    Html,
}

impl ArtifactKind {
    fn of(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "md" => Some(Self::Markdown),
            "html" | "htm" => Some(Self::Html),
            _ => None,
        }
    }

    /// Board の content type。
    const fn board_type(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Html => "html",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Markdown => "Markdown",
            Self::Html => "HTML",
        }
    }
}

/// Artifact の付帯情報。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArtifactMeta {
    pub summary: Option<String>,
    pub request_feedback: bool,
    pub user_facing: bool,
    /// `metadata.json` にだけある（RFC 3339）。
    pub updated_at: Option<String>,
}

impl ArtifactMeta {
    /// tool の引数 `ArtifactMetadata`（`Summary` / `RequestFeedback` / `UserFacing`）。
    #[must_use]
    pub fn from_tool_input(input: &Value) -> Option<Self> {
        let meta = input.get("ArtifactMetadata")?.as_object()?;
        let flag = |key: &str| meta.get(key).and_then(Value::as_bool).unwrap_or(false);
        Some(Self {
            summary: text_field(meta.get("Summary")),
            request_feedback: flag("RequestFeedback"),
            user_facing: flag("UserFacing"),
            updated_at: None,
        })
    }

    /// `<file>.metadata.json`（`summary` / `requestFeedback` / `userFacing` / `updatedAt`。false の欄は省かれる）。
    #[must_use]
    pub fn from_sidecar(json: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(json).ok()?;
        let meta = value.as_object()?;
        let flag = |key: &str| meta.get(key).and_then(Value::as_bool).unwrap_or(false);
        Some(Self {
            summary: text_field(meta.get("summary")),
            request_feedback: flag("requestFeedback"),
            user_facing: flag("userFacing"),
            updated_at: text_field(meta.get("updatedAt")),
        })
    }
}

fn text_field(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// timeline 上の Artifact の書き込み（path ごとに最後の 1 回）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactWrite {
    /// `ChatState::items` の位置。
    pub index: usize,
    pub item_id: u64,
    pub path: PathBuf,
    pub kind: ArtifactKind,
    pub meta: Option<ArtifactMeta>,
    /// この書き込みの後にユーザーが発言した（返事は済んでいる）。
    pub answered: bool,
}

/// agy の会話の置き場の下の path を（会話 id, その中の相対 path）に分ける。`..` を含む path は対象外。
#[must_use]
pub fn split_brain_path(path: &Path) -> Option<(String, String)> {
    if !path.is_absolute() || is_unc_path(path) {
        return None;
    }
    let mut names = Vec::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => names.push(name.to_str()?),
            Component::ParentDir => return None,
            _ => {}
        }
    }
    let at = names.windows(3).position(|w| w == BRAIN_DIR)? + BRAIN_DIR.len();
    let (conversation, rest) = names.get(at..)?.split_first()?;
    (!rest.is_empty()).then(|| ((*conversation).to_string(), rest.join("/")))
}

/// 終わった書き込みから Artifact を集める（timeline 順）。
#[must_use]
pub fn artifact_writes(items: &[ChatItem]) -> Vec<ArtifactWrite> {
    let mut found: Vec<ArtifactWrite> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match item {
            ChatItem::User { .. } => found.iter_mut().for_each(|a| a.answered = true),
            ChatItem::Tool {
                id,
                input,
                done: true,
                error: false,
                ..
            } => {
                let Some(path) = input.get("Path").and_then(Value::as_str).map(Path::new) else {
                    continue;
                };
                let Some(kind) = ArtifactKind::of(path) else {
                    continue;
                };
                // 読むだけの tool（`read_file`）も `Path` を持つ。書く tool だけが持つ欄で見分ける
                if ["ArtifactMetadata", "Content", "Edits", "Replacement"]
                    .iter()
                    .all(|key| input.get(key).is_none())
                    || split_brain_path(path).is_none()
                {
                    continue;
                }
                found.retain(|a| a.path != path);
                found.push(ArtifactWrite {
                    index,
                    item_id: *id,
                    path: path.to_path_buf(),
                    kind,
                    meta: ArtifactMeta::from_tool_input(input),
                    answered: false,
                });
            }
            _ => {}
        }
    }
    found
}

/// Board の item の title。別の会話の同名ファイル（`plan.md`）と混ざらないよう会話 id を添える。
/// 再投影の時に同じ item を見つける鍵でもある（Board の markdown / html の item は元の path を持てない）。
#[must_use]
pub fn board_title(path: &Path) -> Option<String> {
    let (conversation, name) = split_brain_path(path)?;
    Some(format!("{name} · {conversation}"))
}

/// daemon へ送る 1 手。
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    pub method: &'static str,
    pub body: Value,
    /// 更新する既存 item（新しく出すなら None）。
    pub item_id: Option<String>,
}

/// 今の Board（`read_board` の応答）を見て、同じ Artifact の item があれば更新、無ければ新しく出す。
#[must_use]
pub fn plan_projection(
    board: &Value,
    kind: ArtifactKind,
    title: &str,
    content: String,
    lane: Option<&str>,
) -> Projection {
    let existing = crate::ui::board_pane::parse_board_snapshot(board)
        .items
        .into_iter()
        .find(|it| it.title.as_deref() == Some(title) && it.content_type == kind.board_type());
    let (method, mut body) = match &existing {
        Some(item) => (
            "board_update",
            json!({"id": item.id, "content": content, "content_type": kind.board_type()}),
        ),
        None => (
            "show",
            json!({
                "type": "show",
                "pane_id": "main",
                "content": { kind.board_type(): content },
                "append": false,
                "title": title,
            }),
        ),
    };
    if let Some(lane) = lane {
        body["lane"] = Value::String(lane.to_string());
    }
    Projection {
        method,
        body,
        item_id: existing.map(|item| item.id),
    }
}

/// 投影した item の id。更新ならその item、新しく出したなら `show` の応答の `id`。
fn projected_item(updated: Option<String>, response: &Value) -> Option<String> {
    updated.or_else(|| text_field(response.get("id")))
}

/// Board の cursor をその item へ動かす `board_set_cursor` の body。
fn cursor_body(item_id: &str, lane: Option<&str>) -> Value {
    json!({"scope": "lane", "lane": lane, "item_id": item_id})
}

/// 会話の置き場の下にあると確かめた実体の path（I/O）。symlink で置き場の外や別の会話・別の file へ
/// 抜ける path は断る。
fn resolve_in_brain(path: &Path) -> Result<PathBuf, String> {
    let canonical = dunce::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if split_brain_path(&canonical).is_none()
        || split_brain_path(&canonical) != split_brain_path(path)
    {
        return Err(format!(
            "agy の Artifact ではありません: {}",
            canonical.display()
        ));
    }
    Ok(canonical)
}

/// `<file>.metadata.json` を読む（I/O）。
fn read_sidecar(path: &Path) -> Option<ArtifactMeta> {
    let file = resolve_in_brain(&sidecar_path(path)).ok()?;
    let bytes = read_capped(&file, MAX_SIDECAR_BYTES).ok()?;
    ArtifactMeta::from_sidecar(std::str::from_utf8(&bytes).ok()?)
}

/// 入力欄の書きかけを残したまま、後ろに文を足す。既に同じ文で終わっていれば足さない（押し直し）。
#[must_use]
pub fn compose_with_draft(draft: &str, text: &str) -> String {
    let draft = draft.trim_end();
    if draft.trim().is_empty() || draft.trim() == text.trim() {
        text.to_string()
    } else if draft.ends_with(text.trim()) {
        draft.to_string()
    } else {
        format!("{draft}\n\n{text}")
    }
}

fn approval_message(path: &Path) -> String {
    format!(
        "`{}` を承認します。この内容で進めてください。",
        path.display()
    )
}

fn feedback_opening(path: &Path) -> String {
    format!("`{}` へのフィードバック:\n", path.display())
}

/// `metadata.json` の補完と投影の状態（Chat 全体で 1 つ）。
#[derive(Default)]
pub(crate) struct ArtifactUiState {
    /// 書き込み（path + item id）ごとの `metadata.json`。`None` = 読んでいる途中か、読めなかった。
    sidecars: HashMap<(PathBuf, u64), Option<ArtifactMeta>>,
    /// Board へ投影中の Artifact（連打で 2 つ出さない）。
    projecting: HashSet<PathBuf>,
}

/// Board に載せる本文を読む（I/O）。
fn read_artifact(path: &Path, kind: ArtifactKind) -> Result<String, String> {
    let canonical = resolve_in_brain(path)?;
    if ArtifactKind::of(&canonical) != Some(kind) {
        return Err(format!(
            "Artifact の種類が変わっています: {}",
            canonical.display()
        ));
    }
    let bytes = read_capped(&canonical, MAX_BOARD_HTML_BYTES)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn sidecar_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".metadata.json");
    PathBuf::from(name)
}

/// `2026-12-06T04:17:01Z` → 手元の時刻の `12/06 13:17`。
fn short_time(stamp: &str) -> Option<String> {
    let at = chrono::DateTime::parse_from_rfc3339(stamp).ok()?;
    Some(
        at.with_timezone(&chrono::Local)
            .format("%m/%d %H:%M")
            .to_string(),
    )
}

/// 区切りの直後に出す Artifact のカード。見せるもの（`userFacing`）だけ。
pub(super) fn render_artifact_cards<'a>(
    shell: &mut VpShell,
    lane: &str,
    session: u32,
    artifacts: impl Iterator<Item = &'a ArtifactWrite>,
    cx: &mut Context<VpShell>,
) -> Vec<AnyElement> {
    artifacts
        .filter_map(|artifact| {
            let sidecar = shell.artifact_sidecar(artifact, cx);
            let updated_at = sidecar.as_ref().and_then(|m| m.updated_at.clone());
            let meta = artifact.meta.clone().or(sidecar)?;
            meta.user_facing
                .then(|| render_card(shell, lane, session, artifact, &meta, updated_at, cx))
        })
        .collect()
}

fn render_card(
    shell: &VpShell,
    lane: &str,
    session: u32,
    artifact: &ArtifactWrite,
    meta: &ArtifactMeta,
    updated_at: Option<String>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let asks = meta.request_feedback && !artifact.answered;
    let id = |action: &str| {
        SharedString::from(format!(
            "agy-artifact:{lane}:{session}:{}:{action}",
            artifact.item_id
        ))
    };
    let pill = |text: &'static str, variant| {
        fixed_slot(div()).child(CreoPill::new(text).variant(variant).size(CreoPillSize::S))
    };

    let mut header = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoIcon::new(match artifact.kind {
                ArtifactKind::Markdown => CreoIconName::FileText,
                ArtifactKind::Html => CreoIconName::Browser,
            })
            .size(CreoIconSize::S)
            .rgb(theme.brand_primary),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(display_file_name(&artifact.path))),
        )
        .child(pill(artifact.kind.label(), CreoPillVariant::Neutral));
    if asks {
        header = header.child(pill("確認待ち", CreoPillVariant::Warning));
    }
    if let Some(at) = updated_at.as_deref().and_then(short_time) {
        header = header.child(
            fixed_slot(div())
                .ml_auto()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(at)),
        );
    }

    let mut actions = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child({
            let (lane, path, kind) = (lane.to_string(), artifact.path.clone(), artifact.kind);
            CreoButton::new(id("board"), "Board で開く")
                .variant(if asks {
                    CreoButtonVariant::Primary
                } else {
                    CreoButtonVariant::Secondary
                })
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.project_artifact_to_board(&lane, path.clone(), kind, cx);
                }))
        });
    if asks {
        let (approve_lane, approve_path) = (lane.to_string(), artifact.path.clone());
        let (feedback_lane, feedback_path) = (lane.to_string(), artifact.path.clone());
        actions = actions
            .child(
                CreoButton::new(id("approve"), "承認して進める")
                    .variant(CreoButtonVariant::Secondary)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, window, cx| {
                        shell.approve_artifact(&approve_lane, session, &approve_path, window, cx);
                    })),
            )
            .child(
                CreoButton::new(id("feedback"), "フィードバックを書く")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, window, cx| {
                        let text = feedback_opening(&feedback_path);
                        shell.add_to_composer(&feedback_lane, session, &text, window, cx);
                    })),
            );
    }

    bounded_block(div())
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .child(
            bounded_block(div())
                .p(logical_px(tokens::SPACING_S))
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(if asks {
                    theme.semantic_warning
                } else {
                    theme.surface_border
                }))
                .bg(to_rgba(theme.surface_bg_subtle))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
                .child(header)
                .children(meta.summary.clone().map(|summary| {
                    div().w_full().flex().child(
                        wrap_text_slot(div())
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_secondary))
                            .child(SharedString::from(summary)),
                    )
                }))
                .child(actions),
        )
        .into_any_element()
}

impl VpShell {
    /// この書き込みの `metadata.json`。まだ無ければ UI スレッドの外で 1 回だけ読み、届いたら描き直す。
    fn artifact_sidecar(
        &mut self,
        artifact: &ArtifactWrite,
        cx: &mut Context<Self>,
    ) -> Option<ArtifactMeta> {
        let key = (artifact.path.clone(), artifact.item_id);
        let sidecars = &mut self.chat_ui.agy_artifacts.sidecars;
        if let Some(known) = sidecars.get(&key) {
            return known.clone();
        }
        sidecars.insert(key.clone(), None);
        let path = artifact.path.clone();
        let job = self
            .runtime
            .rt_handle
            .spawn_blocking(move || read_sidecar(&path));
        cx.spawn(async move |this, cx| {
            let Ok(Some(meta)) = job.await else {
                return;
            };
            let _ = this.update(cx, |shell, cx| {
                shell.chat_ui.agy_artifacts.sidecars.insert(key, Some(meta));
                cx.notify();
            });
        })
        .detach();
        None
    }

    /// Artifact を `lane` の Board に出して開く。同じ Artifact の item があれば中身を更新して選び直す。
    fn project_artifact_to_board(
        &mut self,
        lane: &str,
        path: PathBuf,
        kind: ArtifactKind,
        cx: &mut Context<Self>,
    ) {
        let state = &self.ui.sidebar_state;
        let repo = crate::app::lane_view::resolve_repo_path_for_lane(state, lane);
        let lane_name = state
            .lanes_by_repo
            .values()
            .flatten()
            .find(|l| l.address.key() == lane)
            .map(|l| l.address.name.clone());
        let (Some(repo), Some(lane_name), Some(title)) = (repo, lane_name, board_title(&path))
        else {
            tracing::debug!(lane, "artifact の投影 skip — lane が見つからない");
            return;
        };
        if !self.chat_ui.agy_artifacts.projecting.insert(path.clone()) {
            return;
        }
        let lane_arg = crate::ui::board_pane::board_rpc_lane_arg(&lane_name);
        let conn = self.runtime.daemon_conn.clone();
        let rt = self.runtime.rt_handle.clone();
        let read_path = path.clone();
        let job = self.runtime.rt_handle.spawn(async move {
            use crate::daemon::conn::daemon_repo_request;
            let content = rt
                .spawn_blocking(move || read_artifact(&read_path, kind))
                .await
                .map_err(|e| e.to_string())??;
            let query = json!({"scope": "lane", "lane": lane_arg});
            let board = daemon_repo_request(&conn, &repo, "read_board", query).await?;
            let step = plan_projection(&board, kind, &title, content, lane_arg.as_deref());
            let done = daemon_repo_request(&conn, &repo, step.method, step.body).await?;
            // 古い item を見ている間、Board は新着に流されない。押した Artifact へ cursor も動かす
            let item_id = projected_item(step.item_id, &done);
            if let Some(id) = &item_id {
                let body = cursor_body(id, lane_arg.as_deref());
                daemon_repo_request(&conn, &repo, "board_set_cursor", body).await?;
            }
            Ok::<_, String>(item_id)
        });
        let lane = lane.to_string();
        cx.spawn(async move |this, cx| {
            let result = job.await.unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update(cx, |shell, cx| {
                shell.chat_ui.agy_artifacts.projecting.remove(&path);
                match result {
                    Ok(item_id) => {
                        shell.board_ui.notice = None;
                        // cursor の更新が画面に届くまでの間も、押した Artifact を見せる
                        let selected = &mut shell.board_ui.selected_item_by_lane;
                        match item_id {
                            Some(id) => selected.insert(lane.clone(), id),
                            None => selected.remove(&lane),
                        };
                    }
                    Err(e) => {
                        tracing::warn!(path = %path.display(), %e, "Artifact を Board へ出せませんでした");
                        shell.board_ui.notice = Some(format!(
                            "Board へ送れませんでした（{}）: {}",
                            display_file_name(&path),
                            crate::ui::board_pane::dispatch_reason(&e)
                        ));
                    }
                }
                // 待つ間に別の lane へ移っていたら、その lane の Board は開かない
                if shell.ui.sidebar_state.active_lane_address.as_deref() == Some(lane.as_str()) {
                    shell.open_board(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 承認を送る。書きかけ・添付があれば混ぜて送らず、入力欄に足すだけにする。
    fn approve_artifact(
        &mut self,
        lane: &str,
        session: u32,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = approval_message(path);
        let input = self.chat_input_for(lane, session, cx);
        let draft = input.read(cx).text().trim().to_string();
        let has_draft = !(draft.is_empty() || draft == text)
            || !self.chat_ui.attached_images_for(lane, session).is_empty();
        // 先に入力欄へ置く: 送れない状態（前の送信の途中など）でも文が残り、押し直せる
        self.add_to_composer(lane, session, &text, window, cx);
        if !has_draft {
            self.submit_chat_prompt_for(lane, session, text, SubmitIntent::Primary, window, cx);
        }
    }

    /// 入力欄の書きかけを残して文を足し、フォーカスする。
    fn add_to_composer(
        &mut self,
        lane: &str,
        session: u32,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui::Focusable as _;
        let input = self.chat_input_for(lane, session, cx);
        input.update(cx, |ta, cx| {
            let next = compose_with_draft(ta.text(), text);
            ta.set_text(next, window, cx);
        });
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::chat::model::ChatState;
    use serde_json::json;

    const CONV: &str = "44022eb5-3030-49b7-af10-5aa563ec2bf5";

    fn brain(name: &str) -> String {
        format!("/Users/me/.gemini/antigravity-cli/brain/{CONV}/{name}")
    }

    /// agy の ACP の形（title が表示名、input に `Path` と `ArtifactMetadata`）で 1 回書く。
    fn write(state: &mut ChatState, id: &str, path: &str, meta: Value) {
        let mut input = json!({"Path": path, "Content": "# x", "Overwrite": true});
        if !meta.is_null() {
            input["ArtifactMetadata"] = meta;
        }
        state.fold_event(
            &json!({"kind": "tool_call", "id": id, "name": format!("File {path}"), "input": input}),
        );
        state.fold_event(&json!({"kind": "tool_call_update", "tool_use_id": id, "content": "ok", "is_error": false}));
    }

    fn facing(summary: &str, feedback: bool) -> Value {
        json!({"Summary": summary, "RequestFeedback": feedback, "UserFacing": true})
    }

    #[test]
    fn metadata_from_tool_input_and_sidecar() {
        let expected = ArtifactMeta {
            summary: Some("監査".into()),
            request_feedback: true,
            user_facing: true,
            updated_at: None,
        };
        assert_eq!(
            ArtifactMeta::from_tool_input(&json!({"ArtifactMetadata": facing("監査", true)})),
            Some(expected.clone())
        );
        assert_eq!(
            ArtifactMeta::from_tool_input(&json!({"Path": "/x.md"})),
            None
        );
        // 実物の形（値の前の空白は 2 つ）
        assert_eq!(
            ArtifactMeta::from_sidecar(
                "{\n  \"summary\":  \"監査\",\n  \"updatedAt\":  \"2026-12-06T04:17:01.626059Z\",\n  \"requestFeedback\":  true,\n  \"userFacing\":  true\n}"
            ),
            Some(ArtifactMeta {
                updated_at: Some("2026-12-06T04:17:01.626059Z".into()),
                ..expected
            })
        );
        // false の欄は省かれる
        assert_eq!(
            ArtifactMeta::from_sidecar(r#"{"summary": " "}"#),
            Some(ArtifactMeta::default())
        );
        assert_eq!(ArtifactMeta::from_sidecar("壊れた"), None);
        assert_eq!(ArtifactMeta::from_sidecar("[]"), None);
    }

    #[test]
    fn brain_path_is_split_and_traversal_is_refused() {
        assert_eq!(
            split_brain_path(Path::new(&brain("sub/plan.md"))),
            Some((CONV.to_string(), "sub/plan.md".to_string()))
        );
        for bad in [
            "/Users/me/repos/x/plan.md".to_string(),
            "/Users/me/.gemini/antigravity-cli/brain/plan.md".to_string(),
            brain("../other/plan.md"),
            format!(".gemini/antigravity-cli/brain/{CONV}/plan.md"),
        ] {
            assert_eq!(split_brain_path(Path::new(&bad)), None, "{bad}");
        }
    }

    #[test]
    fn writes_are_collected_once_per_path_at_the_last_write() {
        let mut state = ChatState::new();
        write(&mut state, "1", &brain("plan.md"), facing("初版", true));
        write(&mut state, "2", &brain("ui.HTML"), facing("図", false));
        write(&mut state, "3", &brain("plan.md"), facing("改訂", true));
        write(&mut state, "4", &brain("run.sh"), facing("script", false));
        write(&mut state, "5", "/Users/me/repos/x/README.md", Value::Null);
        write(&mut state, "6", &brain("notes.md"), Value::Null);
        let found = artifact_writes(&state.items);
        let view: Vec<_> = found
            .iter()
            .map(|a| {
                (
                    a.index,
                    a.path.file_name().unwrap().to_str().unwrap(),
                    a.kind,
                    a.meta.as_ref().and_then(|m| m.summary.as_deref()),
                    a.answered,
                )
            })
            .collect();
        assert_eq!(
            view,
            vec![
                (1, "ui.HTML", ArtifactKind::Html, Some("図"), false),
                (2, "plan.md", ArtifactKind::Markdown, Some("改訂"), false),
                // 引数に無い時は metadata.json で補う（meta = None）
                (5, "notes.md", ArtifactKind::Markdown, None, false),
            ]
        );
    }

    /// `edit_file` には `Target` / `Replacement` だけの形もある。
    #[test]
    fn single_replacement_edit_counts_as_a_write_but_read_does_not() {
        let mut state = ChatState::new();
        for (id, extra) in [
            ("1", json!({"Target": "a", "Replacement": "b"})),
            ("2", json!({})),
        ] {
            let mut input = json!({"Path": brain(&format!("{id}.md"))});
            input
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            state.fold_event(
                &json!({"kind": "tool_call", "id": id, "name": "File", "input": input}),
            );
            state.fold_event(
                &json!({"kind": "tool_call_update", "tool_use_id": id, "content": "ok"}),
            );
        }
        let found = artifact_writes(&state.items);
        assert_eq!(found.len(), 1);
        assert!(found[0].path.ends_with("1.md"));
    }

    #[test]
    fn unfinished_and_failed_writes_are_ignored_and_a_later_message_answers() {
        let mut state = ChatState::new();
        write(&mut state, "1", &brain("plan.md"), facing("初版", true));
        state.fold_event(&json!({"kind": "user_message", "text": "進めて"}));
        assert!(artifact_writes(&state.items)[0].answered);

        // 書き直しの途中・失敗は、前の版のカードを消さない
        state.fold_event(&json!({"kind": "tool_call", "id": "2", "name": "File",
            "input": {"Path": brain("plan.md"), "ArtifactMetadata": facing("途中", true)}}));
        assert_eq!(
            artifact_writes(&state.items)[0]
                .meta
                .as_ref()
                .unwrap()
                .summary
                .as_deref(),
            Some("初版")
        );
        state.fold_event(&json!({"kind": "tool_call_update", "tool_use_id": "2", "content": "x", "is_error": true}));
        assert_eq!(artifact_writes(&state.items).len(), 1);
        // 返事の後に書き直したら、また返事を待つ
        write(&mut state, "3", &brain("plan.md"), facing("改訂", true));
        assert!(!artifact_writes(&state.items)[0].answered);
    }

    #[test]
    fn projection_updates_the_same_artifact_and_never_another() {
        let title = board_title(Path::new(&brain("plan.md"))).unwrap();
        assert_eq!(title, format!("plan.md · {CONV}"));
        let board = json!({"items": [
            {"id": "a", "title": "plan.md", "contentType": "markdown", "content": ""},
            {"id": "b", "title": "plan.md · 44022eb5", "contentType": "markdown", "content": ""},
            {"id": "h", "title": title, "contentType": "html", "content": ""},
            {"id": "c", "title": title, "contentType": "markdown", "content": ""},
        ]});
        let p = plan_projection(
            &board,
            ArtifactKind::Markdown,
            &title,
            "# 新".into(),
            Some("feat"),
        );
        assert_eq!(p.method, "board_update");
        assert_eq!(p.item_id.as_deref(), Some("c"));
        assert_eq!(
            p.body,
            json!({"id": "c", "content": "# 新", "content_type": "markdown", "lane": "feat"})
        );

        let p = plan_projection(
            &json!({"items": []}),
            ArtifactKind::Html,
            &title,
            "<p>".into(),
            None,
        );
        assert_eq!((p.method, p.item_id), ("show", None));
        assert_eq!(
            p.body,
            json!({"type": "show", "pane_id": "main", "content": {"html": "<p>"}, "append": false, "title": title})
        );
    }

    /// Board は古い item を見ている間、新着に流されない。押した Artifact を必ず見せるため、
    /// 新規でも更新でも cursor を動かす先の id を決める。
    #[test]
    fn projected_item_is_always_the_cursor_target() {
        let shown = json!({"status": "ok", "id": "new"});
        assert_eq!(projected_item(None, &shown).as_deref(), Some("new"));
        let updated = json!({"status": "ok"});
        assert_eq!(
            projected_item(Some("c".into()), &updated).as_deref(),
            Some("c")
        );
        assert_eq!(projected_item(None, &updated), None);
        assert_eq!(
            cursor_body("new", Some("feat")),
            json!({"scope": "lane", "lane": "feat", "item_id": "new"})
        );
    }

    #[test]
    fn draft_is_kept_when_text_is_added() {
        assert_eq!(compose_with_draft("  \n", "承認"), "承認");
        assert_eq!(
            compose_with_draft("  書きかけ\n", "承認"),
            "  書きかけ\n\n承認",
            "行頭の字下げは残す"
        );
        // 押し直しても重ねない
        assert_eq!(compose_with_draft("承認", "承認"), "承認");
        assert_eq!(
            compose_with_draft("書きかけ\n\n承認", "承認"),
            "書きかけ\n\n承認"
        );
    }

    #[test]
    fn artifact_is_read_only_from_the_brain_directory() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".gemini/antigravity-cli/brain").join(CONV);
        std::fs::create_dir_all(&dir).unwrap();
        let plan = dir.join("plan.md");
        std::fs::write(&plan, "# 計画").unwrap();
        assert_eq!(
            read_artifact(&plan, ArtifactKind::Markdown).as_deref(),
            Ok("# 計画")
        );
        assert!(read_artifact(&plan, ArtifactKind::Html).is_err());

        let secret = home.path().join("secret.md");
        std::fs::write(&secret, "x").unwrap();
        let link = dir.join("link.md");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        assert!(
            read_artifact(&link, ArtifactKind::Markdown).is_err(),
            "置き場の外へ抜ける symlink は読まない"
        );

        let sidecar = dir.join("plan.md.metadata.json");
        std::fs::write(&sidecar, r#"{"summary": "内", "userFacing": true}"#).unwrap();
        assert_eq!(
            read_sidecar(&plan).and_then(|m| m.summary).as_deref(),
            Some("内")
        );
        let outside = home.path().join("outside.json");
        std::fs::write(&outside, r#"{"summary": "外", "userFacing": true}"#).unwrap();
        std::fs::remove_file(&sidecar).unwrap();
        std::os::unix::fs::symlink(&outside, &sidecar).unwrap();
        assert_eq!(read_sidecar(&plan), None, "付帯情報も同じ");

        // 別の会話の Artifact を指す symlink も、この会話のものとして出さない
        let other = dir.with_file_name("99999999-0000-0000-0000-000000000000");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("plan.md"), "別").unwrap();
        let cross = dir.join("cross.md");
        std::os::unix::fs::symlink(other.join("plan.md"), &cross).unwrap();
        assert!(read_artifact(&cross, ArtifactKind::Markdown).is_err());
    }
}
