//! Actions sidebar panel (Wave 2-B full implementation):
//! - Quick Capture card (`CreoTextarea` + writable Atlas `CreoSelect` → `actions:persist` + `actions:refresh`)
//! - Atlas filter + Open / Done / All `CreoSegmented` filter + manual Refresh button
//! - Bucketed Action list with 1-click completion toggle (`done` flip → `actions:persist`)

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    CreoSegmented, CreoSegmentedSize, CreoSelect, CreoSurface, CreoTextarea, SurfaceElevation,
    SurfacePadding, TextareaSubmitMode, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, InteractiveElement, IntoElement,
    ParentElement, Role, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window,
    div,
};

use super::VpShell;
use super::world_panel::auth_action_ipc;
use crate::pane::{ActionAtlas, ActionItem};

static NEXT_ACTION_SEQ: AtomicU64 = AtomicU64::new(1);

const ORDER_DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

pub(crate) const BUCKET_DEFS: &[(&str, &str)] = &[
    ("currents", "CURRENTs"),
    ("nexts", "NEXTs"),
    ("waits", "WAITs"),
    ("ideas", "IDEAs"),
    ("events", "EVENTs"),
    ("todos", "TODOs"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ActionStatusFilter {
    #[default]
    Open,
    Done,
    All,
}

impl ActionStatusFilter {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Open => 0,
            Self::Done => 1,
            Self::All => 2,
        }
    }

    pub(crate) fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Done,
            2 => Self::All,
            _ => Self::Open,
        }
    }
}

const OPTIMISTIC_DONE_TTL_MS: u64 = 2_000;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(crate) struct ActionsPanelState {
    pub(crate) capture_input: Entity<CreoTextarea>,
    pub(crate) capture_atlas_id: Option<String>,
    pub(crate) filter_atlas_id: Option<String>,
    /// Repo ヘッダーの `Actions` から遷移したとき、Atlas 未設定・未解決の案内を保持する。
    pub(crate) scoped_repo_notice: Option<String>,
    pub(crate) status_filter: ActionStatusFilter,
    pub(crate) scroll: ScrollHandle,
    /// Active account/scope tracked to prevent stale optimistic edits leaking across accounts.
    pub(crate) active_scope: String,
    /// Optimistic done-state overrides `(expected_done, mutated_at_ms)` retained across stale polls
    /// during the 400ms `actions:persist` debounce window until confirmed by daemon or TTL expires.
    pub(crate) optimistic_done: HashMap<String, (bool, u64)>,
    /// Optimistic newly captured local items preserved until daemon echoes them.
    pub(crate) pending_captures: Vec<ActionItem>,
    pub(crate) last_seen_rev: u32,
    refresh_seq: u64,
}

impl ActionsPanelState {
    pub(crate) fn new(cx: &mut Context<VpShell>) -> Self {
        let weak = cx.weak_entity();
        let capture_input = cx.new(|cx| {
            CreoTextarea::new("思いついたことをメモ / Todo…（⌘Enter で保存）", cx)
                .with_submit_mode(TextareaSubmitMode::NewlineOnEnter)
                .with_rows(2, Some(5))
                .on_submit(move |_text, window, cx| {
                    let weak = weak.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |shell, cx| {
                            save_quick_capture(shell, window, cx);
                        });
                    });
                })
        });
        Self {
            capture_input,
            capture_atlas_id: None,
            filter_atlas_id: None,
            scoped_repo_notice: None,
            status_filter: ActionStatusFilter::Open,
            scroll: ScrollHandle::new(),
            active_scope: String::new(),
            optimistic_done: HashMap::new(),
            pending_captures: Vec::new(),
            last_seen_rev: 0,
            refresh_seq: 1,
        }
    }

    pub(crate) fn sync_from_daemon(&mut self, scope: &str, rev: u32, daemon_items: &[ActionItem]) {
        if scope != self.active_scope {
            self.scoped_repo_notice = None;
        }
        sync_optimistic_state_at(
            now_epoch_ms(),
            scope,
            rev,
            daemon_items,
            &mut self.active_scope,
            &mut self.last_seen_rev,
            &mut self.optimistic_done,
            &mut self.pending_captures,
        );
    }

    fn next_refresh_req(&mut self) -> String {
        let seq = self.refresh_seq;
        self.refresh_seq = self.refresh_seq.wrapping_add(1);
        format!("gpui-act-ref-{seq}")
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn sync_optimistic_state_at(
    now_ms: u64,
    scope: &str,
    rev: u32,
    daemon_items: &[ActionItem],
    active_scope: &mut String,
    last_seen_rev: &mut u32,
    optimistic_done: &mut HashMap<String, (bool, u64)>,
    pending_captures: &mut Vec<ActionItem>,
) {
    if scope != active_scope.as_str() {
        *active_scope = scope.to_string();
        optimistic_done.clear();
        pending_captures.clear();
        *last_seen_rev = 0;
    }
    if rev == 0 {
        if scope.is_empty() {
            optimistic_done.clear();
            pending_captures.clear();
        }
        return;
    }
    // Expire unconfirmed optimistic overrides on every poll even when `actions_rev` does not
    // advance (e.g. if the debounced `save_actions` RPC failed on the daemon).
    optimistic_done.retain(|id, &mut (expected_done, mutated_at_ms)| {
        let confirmed = daemon_items
            .iter()
            .find(|d| d.id == *id || d.client_id.as_deref() == Some(id.as_str()))
            .is_some_and(|d| d.done == expected_done);
        let within_ttl = now_ms.saturating_sub(mutated_at_ms) < OPTIMISTIC_DONE_TTL_MS;
        !confirmed && within_ttl
    });
    if rev != *last_seen_rev {
        *last_seen_rev = rev;
        pending_captures.retain(|pending| {
            !daemon_items
                .iter()
                .any(|d| d.id == pending.id || d.client_id.as_deref() == Some(pending.id.as_str()))
        });
    }
}

pub(crate) fn new_local_action_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let seq = NEXT_ACTION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("act-{millis:x}-{seq}")
}

fn is_order_digits(s: &str) -> bool {
    s.bytes().all(|b| ORDER_DIGITS.contains(&b))
}

/// Lexicographic midpoint order generator compatible with v0.104.0 `actions-panel/model.ts`.
/// Operates safely on arbitrary UTF-8 (never slices mid-character) and guarantees ordering.
pub(crate) fn order_between(prev: Option<&str>, next: Option<&str>) -> String {
    let a = prev.unwrap_or("");
    let candidate = if is_order_digits(a) && next.is_none_or(is_order_digits) {
        midpoint_digits(a, next)
    } else {
        let mut s = a.to_string();
        s.push('i');
        s
    };

    let ok_low = prev.is_none_or(|p| candidate.as_str() > p);
    let ok_high = next.is_none_or(|n| candidate.as_str() < n);
    if ok_low && ok_high {
        return candidate;
    }

    if let (Some(p), Some(n)) = (prev, next)
        && p < n
    {
        for ch in ['i', '0'] {
            let mut probe = p.to_string();
            probe.push(ch);
            if probe.as_str() > p && probe.as_str() < n {
                return probe;
            }
        }
    }

    let base = match (prev, next) {
        (Some(p), Some(n)) => p.max(n),
        (Some(p), None) => p,
        (None, Some(n)) => n,
        (None, None) => "",
    };
    if is_order_digits(base) {
        let after = midpoint_digits(base, None);
        if after.as_str() > base {
            return after;
        }
    }
    let mut after = base.to_string();
    after.push('i');
    after
}

fn digit_index(ch: u8) -> usize {
    ORDER_DIGITS.iter().position(|&b| b == ch).unwrap_or(0)
}

fn midpoint_digits(a: &str, b: Option<&str>) -> String {
    if let Some(b_str) = b
        && a >= b_str
    {
        return midpoint_digits(a, None);
    }

    let a_bytes = a.as_bytes();
    if let Some(b_str) = b {
        let b_bytes = b_str.as_bytes();
        let mut n = 0;
        while n < a_bytes.len() && n < b_bytes.len() && a_bytes[n] == b_bytes[n] {
            n += 1;
        }
        if n > 0 {
            let a_rest = &a[n..];
            let b_rest = &b_str[n..];
            let next_b = (!b_rest.is_empty()).then_some(b_rest);
            return format!("{}{}", &b_str[..n], midpoint_digits(a_rest, next_b));
        }
    }

    let digit_a = a_bytes.first().map_or(0, |&ch| digit_index(ch));
    let digit_b = b
        .and_then(|s| s.as_bytes().first())
        .map_or(ORDER_DIGITS.len(), |&ch| digit_index(ch));

    if digit_b > digit_a + 1 {
        let mid_idx = (digit_a + digit_b).div_ceil(2);
        return (ORDER_DIGITS[mid_idx.min(ORDER_DIGITS.len() - 1)] as char).to_string();
    }
    if let Some(b_str) = b
        && b_str.len() > 1
    {
        return b_str[..1].to_string();
    }
    let a_tail = if a.len() > 1 { &a[1..] } else { "" };
    format!(
        "{}{}",
        ORDER_DIGITS[digit_a] as char,
        midpoint_digits(a_tail, None)
    )
}

pub(crate) fn canonical_bucket(raw: &str) -> &'static str {
    BUCKET_DEFS
        .iter()
        .find(|(id, _)| *id == raw)
        .map_or("todos", |(id, _)| *id)
}

pub(crate) fn action_title(text: &str) -> &str {
    text.split('\n').next().unwrap_or("").trim()
}

pub(crate) fn summarize_actions(actions: &[ActionItem]) -> (usize, usize) {
    let done = actions.iter().filter(|a| a.done).count();
    let open = actions.len().saturating_sub(done);
    (open, done)
}

pub(crate) fn effective_actions(
    daemon_items: &[ActionItem],
    optimistic_done: &HashMap<String, (bool, u64)>,
    pending_captures: &[ActionItem],
) -> Vec<ActionItem> {
    let mut merged: Vec<ActionItem> = daemon_items
        .iter()
        .cloned()
        .map(|mut item| {
            let override_entry = optimistic_done.get(&item.id).or_else(|| {
                item.client_id
                    .as_deref()
                    .and_then(|cid| optimistic_done.get(cid))
            });
            if let Some(&(override_done, _)) = override_entry {
                item.done = override_done;
            }
            item
        })
        .collect();

    for pending in pending_captures {
        let exists = merged
            .iter()
            .any(|i| i.id == pending.id || i.client_id.as_deref() == Some(pending.id.as_str()));
        if !exists {
            let mut item = pending.clone();
            if let Some(&(override_done, _)) = optimistic_done.get(&item.id) {
                item.done = override_done;
            }
            merged.push(item);
        }
    }
    merged
}

pub(crate) fn filter_actions<'a>(
    items: &'a [ActionItem],
    atlas_filter: Option<&str>,
    status_filter: ActionStatusFilter,
) -> Vec<&'a ActionItem> {
    items
        .iter()
        .filter(|item| {
            let status_ok = match status_filter {
                ActionStatusFilter::Open => !item.done,
                ActionStatusFilter::Done => item.done,
                ActionStatusFilter::All => true,
            };
            let atlas_ok = match atlas_filter {
                None => true,
                Some(target) => item.atlas_id.as_deref() == Some(target),
            };
            status_ok && atlas_ok
        })
        .collect()
}

pub(crate) fn resolve_capture_atlas<'a>(
    atlases: &'a [ActionAtlas],
    selected: Option<&str>,
) -> Option<&'a ActionAtlas> {
    if let Some(id) = selected
        && let Some(found) = atlases.iter().find(|a| a.id == id && a.writable)
    {
        return Some(found);
    }
    atlases.iter().find(|a| a.writable)
}

/// `<repo_path>/.vp.kdl` の `creo { atlas "..." }` 設定を読む。
///
/// - 構文エラー・`creo` 指定不正（有効な所属が 1 つも残らない）は `Err`
/// - ファイル不在または `creo { atlas }` 未設定は `Ok(None)`
/// - 設定ありは `Ok(Some(trimmed))` — 複数所属なら **Primary（先頭）** だけ（Actions の自動スコープは単一 Atlas）
pub(crate) fn configured_repo_atlas(repo_path: &str) -> Result<Option<String>, String> {
    let manifest =
        vp_paths::manifest::load_manifest(Path::new(repo_path)).map_err(|e| e.to_string())?;
    // 複数所属のうち一部だけ不正なら、残った Primary でスコープする（不正な値はその値だけ落とす）。
    // 有効な所属が 1 つも残らないときだけ、理由を Err で見せる
    if let Some(error) = manifest.as_ref().and_then(|m| {
        if !m.creo_atlases.is_empty() {
            return None;
        }
        m.rejected.iter().find(|e| {
            matches!(
                e,
                vp_paths::manifest::ManifestError::InvalidSpec { field: "creo", .. }
            )
        })
    }) {
        return Err(error.to_string());
    }
    Ok(manifest
        .and_then(|m| m.creo_atlas)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

/// `.vp.kdl` の `creo { atlas "..." }` 指定文字列（Atlas ID または名前 / slug）から実 `ActionAtlas` を解決する。
#[must_use]
pub(crate) fn resolve_atlas_by_spec<'a>(
    atlases: &'a [ActionAtlas],
    configured: &str,
) -> Option<&'a ActionAtlas> {
    let q = configured.trim();
    if q.is_empty() {
        return None;
    }
    // 生 UUID と `atl_<base58>`（EntId）の表記ゆれも同じ Atlas として解決する。
    if let Some(by_id) = atlases
        .iter()
        .find(|a| vp_paths::creo_atlas_id_matches(&a.id, q))
    {
        return Some(by_id);
    }
    if let Some(by_name) = atlases
        .iter()
        .filter(|a| a.name.trim().eq_ignore_ascii_case(q))
        .max_by_key(|a| a.writable)
    {
        return Some(by_name);
    }
    let q_slug = q.trim_matches('/');
    if q_slug.is_empty() {
        return None;
    }
    atlases
        .iter()
        .filter(|a| {
            let p = a.path.trim_matches('/');
            p.eq_ignore_ascii_case(q_slug)
                || p.rsplit('/')
                    .next()
                    .is_some_and(|leaf| !leaf.is_empty() && leaf.eq_ignore_ascii_case(q_slug))
        })
        .max_by_key(|a| a.writable)
}

/// Repo の `.vp.kdl` から解決した `Actions` ペインのスコープ結果（calculation）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoActionsScope {
    pub(crate) filter_atlas_id: Option<String>,
    pub(crate) capture_atlas_id: Option<String>,
    pub(crate) notice: Option<String>,
}

#[must_use]
pub(crate) fn compute_repo_actions_scope(
    configured_atlas: Result<Option<String>, String>,
    atlases: &[ActionAtlas],
    prev_filter_atlas_id: Option<&str>,
    prev_capture_atlas_id: Option<&str>,
) -> RepoActionsScope {
    let keep = |msg: String| RepoActionsScope {
        filter_atlas_id: prev_filter_atlas_id.map(str::to_string),
        capture_atlas_id: prev_capture_atlas_id.map(str::to_string),
        notice: Some(msg),
    };
    match configured_atlas {
        Err(err) => keep(err),
        Ok(None) => keep(".vp.kdl の creo { atlas \"…\" } が未設定です".into()),
        Ok(Some(spec)) => match resolve_atlas_by_spec(atlases, &spec) {
            Some(atlas) => RepoActionsScope {
                filter_atlas_id: Some(atlas.id.clone()),
                capture_atlas_id: if atlas.writable {
                    Some(atlas.id.clone())
                } else {
                    prev_capture_atlas_id.map(str::to_string)
                },
                notice: None,
            },
            None => keep(format!("Atlas \"{spec}\" が見つかりません")),
        },
    }
}

/// Repo のローカル `atlas` 指定（非空なら最優先）と `.vp.kdl` `creo { atlas }` を重ねる（calculation）。
/// ローカルが `Some("")`（`ATLASES` 昇格のみ解除）のときは `.vp.kdl` にフォールバックするため、
/// `PROCs` に残した Repo の `Actions` ボタンからも `.vp.kdl` の Atlas で開ける。
/// ローカルが複数所属（カンマ区切り）なら **Primary（先頭）** を使う。
pub(crate) fn effective_repo_actions_atlas_spec(
    local: Option<&str>,
    manifest: Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    if let Some(primary) = local
        .map(vp_paths::atlas_list::parse_atlas_list)
        .and_then(|list| list.into_iter().next())
    {
        return Ok(Some(primary));
    }
    manifest
}

/// 解決済み `atlas_id` に紐付く未完了（Open）Action 件数を返す（calculation）。
#[must_use]
pub(crate) fn open_actions_count_for_atlas_id(
    items: &[ActionItem],
    atlas_id: Option<&str>,
) -> Option<usize> {
    let target = atlas_id?.trim();
    if target.is_empty() {
        return None;
    }
    Some(
        items
            .iter()
            .filter(|item| !item.done && item.atlas_id.as_deref() == Some(target))
            .count(),
    )
}

/// `ATLASES` 見出しのインラインドロワーから `Actions` ペインへジャンプするときのスコープ（calculation）。
#[must_use]
pub(crate) fn compute_atlas_actions_scope(
    atlas_id: Option<&str>,
    writable: bool,
    display_name: &str,
    prev_filter_atlas_id: Option<&str>,
    prev_capture_atlas_id: Option<&str>,
) -> RepoActionsScope {
    match atlas_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => RepoActionsScope {
            filter_atlas_id: Some(id.to_string()),
            capture_atlas_id: if writable {
                Some(id.to_string())
            } else {
                prev_capture_atlas_id.map(str::to_string)
            },
            notice: None,
        },
        None => RepoActionsScope {
            filter_atlas_id: prev_filter_atlas_id.map(str::to_string),
            capture_atlas_id: prev_capture_atlas_id.map(str::to_string),
            notice: Some(format!("Atlas \"{display_name}\" が見つかりません")),
        },
    }
}

/// Repo のキャッシュ済み `creo_atlas` 指定に対応する未完了（Open）Action 件数を返す（0 syscall）。
#[must_use]
pub(crate) fn open_actions_count_for_atlas_spec(
    shell: &VpShell,
    spec: Option<&str>,
) -> Option<usize> {
    let configured = spec?.trim();
    if configured.is_empty() {
        return None;
    }
    let act = &shell.ui.sidebar_state.activity;
    let atlas = resolve_atlas_by_spec(&act.actions_atlases, configured)?;
    let all_items = effective_actions(
        &act.actions,
        &shell.actions_panel.optimistic_done,
        &shell.actions_panel.pending_captures,
    );
    open_actions_count_for_atlas_id(&all_items, Some(&atlas.id))
}

/// Repo ヘッダーの `Actions` ボタンから、Repo の Atlas に自動スコープした状態で `Actions` ペインを開く。
pub(crate) fn open_for_repo(shell: &mut VpShell, repo_path: &str, cx: &mut Context<VpShell>) {
    let local = shell
        .ui
        .sidebar_state
        .processes
        .iter()
        .find(|p| p.path == repo_path)
        .and_then(|p| p.atlas.clone());
    let configured =
        effective_repo_actions_atlas_spec(local.as_deref(), configured_repo_atlas(repo_path));
    let scope = compute_repo_actions_scope(
        configured,
        &shell.ui.sidebar_state.activity.actions_atlases,
        shell.actions_panel.filter_atlas_id.as_deref(),
        shell.actions_panel.capture_atlas_id.as_deref(),
    );
    shell.select_section(super::NavSection::Actions, cx);
    shell.actions_panel.filter_atlas_id = scope.filter_atlas_id;
    shell.actions_panel.capture_atlas_id = scope.capture_atlas_id;
    shell.actions_panel.scoped_repo_notice = scope.notice;
    cx.notify();
}

/// `ATLASES` グループ見出しのドロワーから、その Atlas にスコープした状態で `Actions` ペインを開く。
pub(crate) fn open_for_atlas(
    shell: &mut VpShell,
    identity: &super::lanes_atlases::AtlasIdentity,
    cx: &mut Context<VpShell>,
) {
    let scope = compute_atlas_actions_scope(
        identity.atlas_id.as_deref(),
        identity.writable,
        &identity.name,
        shell.actions_panel.filter_atlas_id.as_deref(),
        shell.actions_panel.capture_atlas_id.as_deref(),
    );
    shell.select_section(super::NavSection::Actions, cx);
    shell.actions_panel.filter_atlas_id = scope.filter_atlas_id;
    shell.actions_panel.capture_atlas_id = scope.capture_atlas_id;
    shell.actions_panel.scoped_repo_notice = scope.notice;
    cx.notify();
}

/// Action を Chat Composer のドラフトへ追記・整形する（既存入力は消さず末尾 `\n\n` で繋ぐ）。
#[must_use]
pub(crate) fn append_action_to_draft(existing: &str, id: &str, text: &str) -> String {
    let trimmed_text = text.trim();
    let trimmed_id = id.trim();
    let entry = if trimmed_id.is_empty() {
        trimmed_text.to_string()
    } else {
        format!("Todo ({trimmed_id}): {trimmed_text}")
    };
    if existing.trim().is_empty() {
        entry
    } else {
        format!("{}\n\n{entry}", existing.trim_end())
    }
}

/// アクティブ lane から Action 取り込み先の `(lane_address, session_key, switch_ui_focus)` を解決する。
#[must_use]
pub(crate) fn resolve_import_chat_session(
    state: &crate::pane::SidebarState,
    ui_focused: &HashMap<String, u32>,
) -> Option<(String, u32, bool)> {
    let addr = state.active_lane_address.as_deref()?;
    let found = state.lanes_by_repo.iter().find_map(|(repo_path, lanes)| {
        lanes
            .iter()
            .find(|l| l.address.key() == addr)
            .map(|l| (repo_path.as_str(), l))
    });
    if let Some((repo_path, _)) = found
        && super::world_center::is_world_lane_in(state, repo_path, addr)
    {
        return None;
    }
    let Some((_, l)) = found else {
        return Some((addr.to_string(), 1, false));
    };
    let focused = super::workspace::ui_focus_for_lane(ui_focused, l);
    if let Some(reg) = l.sessions.as_ref() {
        if reg
            .sessions
            .iter()
            .any(|s| s.key == focused && s.mode != "tui")
        {
            return Some((addr.to_string(), focused, false));
        }
        if let Some(gui) = reg
            .sessions
            .iter()
            .find(|s| s.key == reg.root && s.mode != "tui")
            .or_else(|| reg.sessions.iter().find(|s| s.mode != "tui"))
        {
            return Some((addr.to_string(), gui.key, true));
        }
        if reg.sessions.is_empty() {
            return Some((addr.to_string(), focused, false));
        }
        return None;
    }
    if l.agent.trim().eq_ignore_ascii_case("shell") {
        None
    } else {
        Some((addr.to_string(), focused, false))
    }
}

pub(crate) fn import_action_to_active_chat(
    shell: &mut VpShell,
    action_id: &str,
    action_text: &str,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) {
    let Some((lane, session_key, switch_ui_focus)) =
        resolve_import_chat_session(&shell.ui.sidebar_state, &shell.ui_focused_session)
    else {
        return;
    };
    if switch_ui_focus {
        shell.click_session_tab(
            lane.clone(),
            session_key,
            super::workspace_panes::TabClick::Solo,
            cx,
        );
    }
    let chat_input = shell.chat_input_for(&lane, session_key, cx);
    let existing = chat_input.read(cx).text().to_string();
    let merged = append_action_to_draft(&existing, action_id, action_text);
    chat_input.update(cx, |input, cx| {
        input.set_text(merged, window, cx);
    });
    shell.select_section(super::NavSection::Lanes, cx);
    let focus_handle = chat_input.read(cx).focus_handle(cx);
    window.focus(&focus_handle, cx);
    cx.notify();
}

pub(crate) fn append_captured_action(
    existing: &[ActionItem],
    text: &str,
    atlas_id: &str,
    id: String,
) -> Option<(Vec<ActionItem>, ActionItem)> {
    let trimmed = text.trim();
    if trimmed.is_empty() || atlas_id.trim().is_empty() {
        return None;
    }
    let last_order = existing
        .iter()
        .map(|a| a.order.as_str())
        .filter(|o| !o.is_empty())
        .max();
    let created = ActionItem {
        id: id.clone(),
        atlas_id: Some(atlas_id.to_string()),
        kind: None,
        locked: None,
        client_id: Some(id),
        text: trimmed.to_string(),
        done: false,
        bucket: "ideas".to_string(),
        order: order_between(last_order, None),
    };
    let mut next = existing.to_vec();
    next.push(created.clone());
    Some((next, created))
}

pub(crate) fn toggle_action_done(
    items: &[ActionItem],
    target_id: &str,
) -> Option<(Vec<ActionItem>, bool)> {
    let mut next = items.to_vec();
    let item = next.iter_mut().find(|a| a.id == target_id)?;
    item.done = !item.done;
    let new_done = item.done;
    Some((next, new_done))
}

pub(crate) fn build_actions_persist_ipc(scope: &str, items: &[ActionItem]) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("t".into(), serde_json::json!("actions:persist"));
    if !scope.trim().is_empty() {
        obj.insert("scope".into(), serde_json::json!(scope));
    }
    obj.insert("items".into(), serde_json::json!(items));
    obj.insert("removed".into(), serde_json::json!([]));
    serde_json::Value::Object(obj).to_string()
}

fn save_quick_capture(shell: &mut VpShell, window: &mut Window, cx: &mut Context<VpShell>) {
    let raw_text = shell
        .actions_panel
        .capture_input
        .read(cx)
        .text()
        .to_string();
    let act = &shell.ui.sidebar_state.activity;
    let Some(target_atlas) = resolve_capture_atlas(
        &act.actions_atlases,
        shell.actions_panel.capture_atlas_id.as_deref(),
    ) else {
        return;
    };
    let atlas_id = target_atlas.id.clone();
    if persist_capture(shell, &raw_text, &atlas_id).is_some() {
        shell
            .actions_panel
            .capture_input
            .update(cx, |input, cx| input.set_text("", window, cx));
        cx.notify();
    }
}

/// 全体 Actions と repo カードの追加を同じ snapshot に合流させる。
pub(crate) fn persist_capture(shell: &mut VpShell, text: &str, atlas_id: &str) -> Option<String> {
    let act = &shell.ui.sidebar_state.activity;
    let scope = act.actions_scope.clone();
    let current = effective_actions(
        &act.actions,
        &shell.actions_panel.optimistic_done,
        &shell.actions_panel.pending_captures,
    );
    let (next_items, created) =
        append_captured_action(&current, text, atlas_id, new_local_action_id())?;
    let id = created.id.clone();
    shell.actions_panel.pending_captures.push(created);
    shell.send_sidebar_ipc(&build_actions_persist_ipc(&scope, &next_items));
    Some(id)
}

pub(crate) fn trigger_actions_refresh(shell: &mut VpShell, cx: &mut Context<VpShell>) {
    let req = shell.actions_panel.next_refresh_req();
    let msg = serde_json::json!({
        "t": "actions:refresh",
        "req": req,
    })
    .to_string();
    shell.send_sidebar_ipc(&msg);
    cx.notify();
}

pub(crate) fn toggle_item_done_and_persist(
    shell: &mut VpShell,
    item_id: String,
    cx: &mut Context<VpShell>,
) {
    let act = &shell.ui.sidebar_state.activity;
    let scope = act.actions_scope.clone();
    let current = effective_actions(
        &act.actions,
        &shell.actions_panel.optimistic_done,
        &shell.actions_panel.pending_captures,
    );
    let Some((next_items, new_done)) = toggle_action_done(&current, &item_id) else {
        return;
    };
    shell
        .actions_panel
        .optimistic_done
        .insert(item_id, (new_done, now_epoch_ms()));
    let persist_msg = build_actions_persist_ipc(&scope, &next_items);
    shell.send_sidebar_ipc(&persist_msg);
    cx.notify();
}

pub(crate) fn creo_capture_empty_hint(creo_valid: bool) -> &'static str {
    if creo_valid {
        "書き込み可能な Atlas がありません"
    } else {
        "Creo Memories と連携すると保存できます"
    }
}

pub(crate) const CREO_UNLINKED_NOTICE: &str =
    "Creo Memories 未連携のため Actions を取得できません。";
/// `Actions` ペイン上部から `Lanes` へ戻るボタンの Phosphor 単色ベクターアイコン。
pub(crate) const ACTIONS_BACK_TO_LANES_ICON: CreoIconName = CreoIconName::ArrowLeft;
/// 未完了 Action を Chat Composer へ取り込むボタンの Phosphor 単色ベクターアイコン。
pub(crate) const ACTION_IMPORT_TO_CHAT_ICON: CreoIconName = CreoIconName::Chat;

pub(crate) fn creo_auth_cta_label(in_flight: Option<&str>, state: &str) -> &'static str {
    if in_flight == Some("creo") {
        "キャンセル"
    } else if state == "expired" {
        "Creo Memories と再連携"
    } else {
        "Creo Memories と連携する"
    }
}

pub(crate) fn render_actions_panel(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let act = &shell.ui.sidebar_state.activity;
    let all_items = effective_actions(
        &act.actions,
        &shell.actions_panel.optimistic_done,
        &shell.actions_panel.pending_captures,
    );
    let (open_count, done_count) = summarize_actions(&all_items);
    let creo_state = act
        .auth_targets
        .get("creo")
        .map(String::as_str)
        .unwrap_or("");
    let creo_valid = matches!(creo_state, "valid" | "credentialed");
    let creo_in_flight = act.auth_in_flight.as_deref() == Some("creo");

    // --- Quick Capture card ---
    let writable_atlases: Vec<ActionAtlas> = act
        .actions_atlases
        .iter()
        .filter(|a| a.writable)
        .cloned()
        .collect();
    let selected_capture_atlas = resolve_capture_atlas(
        &act.actions_atlases,
        shell.actions_panel.capture_atlas_id.as_deref(),
    );
    let capture_selected_idx = selected_capture_atlas
        .and_then(|sel| writable_atlases.iter().position(|a| a.id == sel.id))
        .unwrap_or(0);
    let draft_non_empty = !shell
        .actions_panel
        .capture_input
        .read(cx)
        .text()
        .trim()
        .is_empty();
    let can_save = draft_non_empty && selected_capture_atlas.is_some();

    let mut capture_card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_secondary))
                .child("Quick Capture"),
        )
        .child(shell.actions_panel.capture_input.clone());

    if writable_atlases.is_empty() {
        capture_card = capture_card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(creo_capture_empty_hint(creo_valid)),
        );
    } else {
        let capture_options: Vec<String> =
            writable_atlases.iter().map(|a| a.name.clone()).collect();
        let capture_ids: Vec<String> = writable_atlases.iter().map(|a| a.id.clone()).collect();
        capture_card = capture_card.child(
            CreoSelect::new(
                "actions-capture-atlas",
                capture_options,
                capture_selected_idx,
            )
            .label("保存先 Atlas")
            .on_select(cx.listener(move |shell, idx, _win, cx| {
                shell.actions_panel.capture_atlas_id = capture_ids.get(*idx).cloned();
                cx.notify();
            })),
        );
    }

    capture_card = capture_card.child(
        div().w_full().flex().items_center().justify_end().child(
            CreoButton::new("actions-capture-save", "保存")
                .variant(CreoButtonVariant::Primary)
                .size(CreoButtonSize::S)
                .disabled(!can_save)
                .on_click(cx.listener(|shell, _ev, window, cx| {
                    save_quick_capture(shell, window, cx);
                })),
        ),
    );

    // --- Filters: Status segmented + Atlas selector ---
    let status_segmented = CreoSegmented::new(
        "actions-status-filter",
        [
            format!("Open ({open_count})"),
            format!("Done ({done_count})"),
            "All".to_string(),
        ],
        shell.actions_panel.status_filter.index(),
    )
    .size(CreoSegmentedSize::S)
    .full_width(true)
    .on_select(cx.listener(|shell, idx, _win, cx| {
        shell.actions_panel.status_filter = ActionStatusFilter::from_index(*idx);
        cx.notify();
    }));

    let mut filter_block = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(status_segmented);

    if !act.actions_atlases.is_empty() {
        let mut atlas_labels = Vec::with_capacity(act.actions_atlases.len() + 1);
        atlas_labels.push("すべての Atlas".to_string());
        atlas_labels.extend(act.actions_atlases.iter().map(|a| a.name.clone()));
        let atlas_ids: Vec<String> = act.actions_atlases.iter().map(|a| a.id.clone()).collect();
        let selected_filter_idx = shell
            .actions_panel
            .filter_atlas_id
            .as_deref()
            .and_then(|id| atlas_ids.iter().position(|a| a == id))
            .map_or(0, |i| i + 1);

        filter_block = filter_block.child(
            CreoSelect::new("actions-atlas-filter", atlas_labels, selected_filter_idx).on_select(
                cx.listener(move |shell, idx: &usize, _win, cx| {
                    shell.actions_panel.scoped_repo_notice = None;
                    shell.actions_panel.filter_atlas_id = if *idx == 0 {
                        None
                    } else {
                        atlas_ids.get(idx.saturating_sub(1)).cloned()
                    };
                    cx.notify();
                }),
            ),
        );
    }
    if let Some(notice) = shell.actions_panel.scoped_repo_notice.as_ref() {
        filter_block = filter_block.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(notice.clone())),
        );
    }

    let can_import_to_chat =
        resolve_import_chat_session(&shell.ui.sidebar_state, &shell.ui_focused_session).is_some();

    // --- Bucketed items list ---
    let atlas_name_map: HashMap<&str, &str> = act
        .actions_atlases
        .iter()
        .map(|a| (a.id.as_str(), a.name.as_str()))
        .collect();

    let filtered = filter_actions(
        &all_items,
        shell.actions_panel.filter_atlas_id.as_deref(),
        shell.actions_panel.status_filter,
    );

    let mut list_elements: Vec<AnyElement> = Vec::new();

    if !creo_valid && all_items.is_empty() {
        let login_ipc = auth_action_ipc(act.auth_in_flight.as_deref(), "creo", false);
        list_elements.push(
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .child(CREO_UNLINKED_NOTICE),
                )
                .child(
                    CreoButton::new(
                        "actions-creo-login",
                        creo_auth_cta_label(act.auth_in_flight.as_deref(), creo_state),
                    )
                    .variant(if creo_in_flight {
                        CreoButtonVariant::Secondary
                    } else {
                        CreoButtonVariant::Primary
                    })
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.send_sidebar_ipc(&login_ipc);
                        cx.notify();
                    })),
                )
                .into_any_element(),
        );
    }

    if !act.actions_error.is_empty() {
        list_elements.push(
            CreoPill::new(SharedString::from(act.actions_error.clone()))
                .variant(CreoPillVariant::Warning)
                .size(CreoPillSize::S)
                .into_any_element(),
        );
    }

    for (bucket_id, bucket_label) in BUCKET_DEFS {
        let mut bucket_items: Vec<&ActionItem> = filtered
            .iter()
            .copied()
            .filter(|item| canonical_bucket(&item.bucket) == *bucket_id)
            .collect();
        if bucket_items.is_empty() {
            continue;
        }
        bucket_items.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));

        let mut section = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pt(logical_px(tokens::SPACING_XS))
                    .child(
                        div()
                            .text_size(logical_px(10.5))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(*bucket_label),
                    )
                    .child(
                        CreoPill::new(SharedString::from(format!("{}", bucket_items.len())))
                            .variant(CreoPillVariant::Neutral)
                            .size(CreoPillSize::S),
                    ),
            );

        for (item_idx, item) in bucket_items.into_iter().enumerate() {
            let item_id = item.id.clone();
            let title = {
                let t = action_title(&item.text);
                if t.is_empty() { "(無題)" } else { t }.to_string()
            };
            let is_done = item.done;
            let locked = item.locked.unwrap_or(false);
            let atlas_tag = if shell.actions_panel.filter_atlas_id.is_none() {
                item.atlas_id
                    .as_deref()
                    .and_then(|id| atlas_name_map.get(id).copied())
                    .map(str::to_string)
            } else {
                None
            };

            let check_bg = if is_done {
                to_rgba(theme.semantic_success)
            } else {
                to_rgba(theme.surface_surface).alpha(0.0)
            };
            let check_border = if is_done {
                to_rgba(theme.semantic_success)
            } else {
                to_rgba(theme.surface_border)
            };

            let mut check_btn = div()
                .id(SharedString::from(format!(
                    "action-toggle-{bucket_id}-{item_idx}-{}",
                    item.id
                )))
                .role(Role::Button)
                .aria_label(SharedString::from(if is_done {
                    format!("Mark '{title}' open")
                } else {
                    format!("Mark '{title}' done")
                }))
                .w(logical_px(18.0))
                .h(logical_px(18.0))
                .flex_shrink_0()
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(check_bg)
                .border_1()
                .border_color(check_border)
                .flex()
                .items_center()
                .justify_center();

            if is_done {
                check_btn = check_btn.child(
                    CreoIcon::new(CreoIconName::Check)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.surface_bg_base)),
                );
            }

            if !locked {
                check_btn = check_btn.cursor_pointer().on_click(cx.listener(
                    move |shell, _ev, _win, cx| {
                        toggle_item_done_and_persist(shell, item_id.clone(), cx);
                    },
                ));
            } else {
                check_btn = check_btn.opacity(0.45);
            }

            let import_btn = (!is_done).then(|| {
                let import_id = item.id.clone();
                let import_text = item.text.clone();
                let hover_bg = to_rgba(theme.surface_bg_emphasis);
                let hover_fg = to_rgba(theme.text_primary);
                let mut btn = div()
                    .id(SharedString::from(format!(
                        "action-import-{bucket_id}-{item_idx}-{}",
                        item.id
                    )))
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!(
                        "Import '{}' into chat composer",
                        title
                    )))
                    .flex_shrink_0()
                    .h(logical_px(20.0))
                    .px(logical_px(6.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .flex()
                    .items_center()
                    .gap(logical_px(3.0))
                    .text_size(logical_px(10.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(to_rgba(theme.text_secondary))
                    .child(
                        CreoIcon::new(ACTION_IMPORT_TO_CHAT_ICON)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.text_secondary)),
                    )
                    .child("取り込む");
                if can_import_to_chat {
                    btn = btn
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                        .on_click(cx.listener(move |shell, _ev, window, cx| {
                            import_action_to_active_chat(
                                shell,
                                &import_id,
                                &import_text,
                                window,
                                cx,
                            );
                        }));
                } else {
                    btn = btn.opacity(0.4);
                }
                btn.into_any_element()
            });

            let right_cluster = (atlas_tag.is_some() || import_btn.is_some()).then(|| {
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(logical_px(4.0))
                    .children(atlas_tag.map(|tag| {
                        CreoPill::new(SharedString::from(tag))
                            .variant(CreoPillVariant::Neutral)
                            .size(CreoPillSize::S)
                            .into_any_element()
                    }))
                    .children(import_btn)
                    .into_any_element()
            });

            let row = CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::Xs)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(check_btn)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(if is_done {
                                    theme.text_tertiary
                                } else {
                                    theme.text_primary
                                }))
                                .truncate()
                                .child(SharedString::from(title)),
                        ),
                )
                .children(right_cluster);

            section = section.child(row);
        }

        list_elements.push(section.into_any_element());
    }

    let back_hover_bg = to_rgba(theme.surface_bg_emphasis);
    let back_hover_fg = to_rgba(theme.text_primary);
    let back_to_lanes_btn = div()
        .id("actions-back-to-lanes")
        .role(Role::Button)
        .aria_label("Back to Lanes")
        .flex_shrink_0()
        .cursor_pointer()
        .h(logical_px(22.0))
        .px(logical_px(6.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(3.0))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(to_rgba(theme.text_secondary))
        .hover(move |s| s.bg(back_hover_bg).text_color(back_hover_fg))
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.select_section(super::NavSection::Lanes, cx);
        }))
        .child(
            CreoIcon::new(ACTIONS_BACK_TO_LANES_ICON)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_secondary)),
        )
        .child("Lanes");

    let header = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(back_to_lanes_btn)
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child("Actions"),
                )
                .child(
                    CreoPill::new(SharedString::from(format!("{open_count}/{done_count}")))
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                ),
        )
        .child(
            div()
                .id("actions-refresh-btn")
                .role(Role::Button)
                .aria_label("Refresh actions")
                .cursor_pointer()
                .p(logical_px(4.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    trigger_actions_refresh(shell, cx);
                }))
                .child(
                    CreoIcon::new(CreoIconName::Refresh)
                        .size(CreoIconSize::S)
                        .color(to_hsla(theme.text_secondary)),
                ),
        );

    let top_controls = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .pt(logical_px(tokens::SPACING_S))
        .pb(logical_px(tokens::SPACING_XS))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_S))
        .child(capture_card)
        .child(filter_block);

    let scroll_list = CreoScrollList::new("actions-scroll-list")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::S)
        .aria_label("Actions list")
        .track_scroll(&shell.actions_panel.scroll)
        .empty_text("該当する Action はありません")
        .children(list_elements);

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(top_controls)
        .child(scroll_list)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_atlas(id: &str, writable: bool) -> ActionAtlas {
        ActionAtlas {
            id: id.into(),
            name: id.into(),
            path: format!("/{id}"),
            writable,
            ..Default::default()
        }
    }

    #[test]
    fn summarize_actions_counts_open_and_done() {
        let items = vec![
            ActionItem {
                id: "1".into(),
                done: false,
                ..Default::default()
            },
            ActionItem {
                id: "2".into(),
                done: true,
                ..Default::default()
            },
            ActionItem {
                id: "3".into(),
                done: false,
                ..Default::default()
            },
        ];
        assert_eq!(summarize_actions(&items), (2, 1));
    }

    #[test]
    fn order_between_maintains_strict_lexicographic_order() {
        let first = order_between(None, None);
        let after = order_between(Some(&first), None);
        let between = order_between(Some(&first), Some(&after));
        assert!(first < after, "{first} < {after}");
        assert!(
            first < between && between < after,
            "{first} < {between} < {after}"
        );

        // Regression tests for UTF-8 non-ASCII inputs and zero-padded prefixes:
        let jp_mid = order_between(Some("あ"), Some("い"));
        assert!("あ" < jp_mid.as_str() && jp_mid.as_str() < "い", "{jp_mid}");

        let mixed_mid = order_between(Some("a"), Some("あ"));
        assert!(
            "a" < mixed_mid.as_str() && mixed_mid.as_str() < "あ",
            "{mixed_mid}"
        );

        let jp_tail = order_between(Some("あ"), None);
        assert!("あ" < jp_tail.as_str(), "{jp_tail}");

        let zero_mid = order_between(Some("a"), Some("a00"));
        assert!(
            "a" < zero_mid.as_str() && zero_mid.as_str() < "a00",
            "{zero_mid}"
        );
    }

    #[test]
    fn sync_optimistic_state_preserves_in_flight_toggles_and_clears_on_scope_switch() {
        let mut active_scope = "acct-a".to_string();
        let mut last_rev = 1;
        let mut optimistic = HashMap::from([("item-1".to_string(), (true, 1_000))]);
        let mut pending = vec![ActionItem {
            id: "act-local".into(),
            ..Default::default()
        }];
        let stale_daemon = vec![ActionItem {
            id: "item-1".into(),
            done: false,
            ..Default::default()
        }];

        // Stale rev arriving 300ms after toggle must NOT wipe optimistic_done.
        sync_optimistic_state_at(
            1_300,
            "acct-a",
            2,
            &stale_daemon,
            &mut active_scope,
            &mut last_rev,
            &mut optimistic,
            &mut pending,
        );
        assert_eq!(optimistic.get("item-1"), Some(&(true, 1_000)));

        // Confirmed rev clears the matching entry.
        let confirmed_daemon = vec![ActionItem {
            id: "item-1".into(),
            done: true,
            ..Default::default()
        }];
        sync_optimistic_state_at(
            1_600,
            "acct-a",
            3,
            &confirmed_daemon,
            &mut active_scope,
            &mut last_rev,
            &mut optimistic,
            &mut pending,
        );
        assert!(optimistic.is_empty());

        // Even if actions_rev never advances (e.g. persist failure), TTL expires the stale override.
        optimistic.insert("item-failed".into(), (true, 2_000));
        sync_optimistic_state_at(
            4_500,
            "acct-a",
            3,
            &confirmed_daemon,
            &mut active_scope,
            &mut last_rev,
            &mut optimistic,
            &mut pending,
        );
        assert!(
            !optimistic.contains_key("item-failed"),
            "TTL must expire even when actions_rev is unchanged"
        );

        // Switching scope wipes pending captures and optimistic edits immediately.
        optimistic.insert("item-2".into(), (true, 2_000));
        sync_optimistic_state_at(
            2_100,
            "acct-b",
            1,
            &[],
            &mut active_scope,
            &mut last_rev,
            &mut optimistic,
            &mut pending,
        );
        assert_eq!(active_scope, "acct-b");
        assert!(optimistic.is_empty());
        assert!(pending.is_empty());
    }

    #[test]
    fn filter_actions_applies_status_and_atlas_predicates() {
        let items = vec![
            ActionItem {
                id: "a".into(),
                atlas_id: Some("work".into()),
                done: false,
                ..Default::default()
            },
            ActionItem {
                id: "b".into(),
                atlas_id: Some("work".into()),
                done: true,
                ..Default::default()
            },
            ActionItem {
                id: "c".into(),
                atlas_id: Some("personal".into()),
                done: false,
                ..Default::default()
            },
        ];

        assert_eq!(
            filter_actions(&items, None, ActionStatusFilter::Open)
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert_eq!(
            filter_actions(&items, Some("work"), ActionStatusFilter::Done)
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b"]
        );
        assert_eq!(
            filter_actions(&items, Some("work"), ActionStatusFilter::All).len(),
            2
        );
    }

    #[test]
    fn capture_and_toggle_produce_valid_actions_persist_payloads() {
        let atlases = vec![sample_atlas("ro", false), sample_atlas("rw", true)];
        let target = resolve_capture_atlas(&atlases, Some("ro")).expect("fallback to writable");
        assert_eq!(target.id, "rw");

        let (items, created) =
            append_captured_action(&[], "  Ship Wave 2-B\nwith tests ", "rw", "act-1".into())
                .expect("capture created");
        assert_eq!(created.id, "act-1");
        assert_eq!(created.client_id.as_deref(), Some("act-1"));
        assert_eq!(created.bucket, "ideas");
        assert_eq!(action_title(&created.text), "Ship Wave 2-B");

        let (toggled, new_done) = toggle_action_done(&items, "act-1").expect("toggle ok");
        assert!(new_done);
        let msg = build_actions_persist_ipc("acct-1", &toggled);
        let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["t"], "actions:persist");
        assert_eq!(v["scope"], "acct-1");
        assert_eq!(v["items"][0]["done"], true);
        assert_eq!(v["removed"], serde_json::json!([]));
    }

    #[test]
    fn creo_actions_auth_copy_uses_creo_memories_vocabulary() {
        assert_eq!(
            creo_capture_empty_hint(false),
            "Creo Memories と連携すると保存できます"
        );
        assert_eq!(
            creo_capture_empty_hint(true),
            "書き込み可能な Atlas がありません"
        );
        assert_eq!(
            CREO_UNLINKED_NOTICE,
            "Creo Memories 未連携のため Actions を取得できません。"
        );
        assert_eq!(creo_auth_cta_label(Some("creo"), "none"), "キャンセル");
        assert_eq!(creo_auth_cta_label(Some("creo"), "expired"), "キャンセル");
        assert_eq!(
            creo_auth_cta_label(None, "expired"),
            "Creo Memories と再連携"
        );
        assert_eq!(
            creo_auth_cta_label(None, "none"),
            "Creo Memories と連携する"
        );
        assert_eq!(creo_auth_cta_label(None, ""), "Creo Memories と連携する");
    }

    #[test]
    fn resolve_atlas_by_spec_matches_entid_against_uuid_in_both_directions() {
        let uuid = "01a26cfe-2493-7394-93e7-a2c6b976a7d8";
        let ent = "atl_1ChxrBym7q9VjxrjgEgibR";
        let named = |id: &str| {
            vec![ActionAtlas {
                id: id.into(),
                name: "Field Club".into(),
                path: "/field-club".into(),
                writable: true,
                ..Default::default()
            }]
        };
        // a.id が UUID、`.vp.kdl` が atl_...
        let by_uuid = named(uuid);
        assert_eq!(
            resolve_atlas_by_spec(&by_uuid, ent).map(|a| a.name.as_str()),
            Some("Field Club")
        );
        // a.id が atl_...、設定が UUID
        let by_ent = named(ent);
        assert_eq!(
            resolve_atlas_by_spec(&by_ent, uuid).map(|a| a.id.as_str()),
            Some(ent)
        );
        // 別 Atlas の EntId はヒットしない
        assert!(resolve_atlas_by_spec(&by_uuid, "atl_1CXK2Q8WPAUUueD7jdRJCt").is_none());
    }

    // mem_1Ci6gTED4r5JnMDivWCFAA: Repo ヘッダー `Actions` 自動スコープ（ID / 名前大小文字非依存解決）& `取り込む` 整形
    #[test]
    fn resolve_atlas_by_spec_matches_id_and_case_insensitive_name_and_updates_filter_and_capture() {
        let atlases = vec![
            ActionAtlas {
                id: "019cf83d-0302-7c32-8308-dfefa7394341".into(),
                name: "vantage-point".into(),
                path: "/vantage-point".into(),
                writable: true,
                ..Default::default()
            },
            ActionAtlas {
                id: "atl_readonly_docs".into(),
                name: "Chronista Docs".into(),
                path: "/org/chronista-docs".into(),
                writable: false,
                ..Default::default()
            },
        ];

        // 1. Exact ID match
        assert_eq!(
            resolve_atlas_by_spec(&atlases, "019cf83d-0302-7c32-8308-dfefa7394341")
                .map(|a| a.id.as_str()),
            Some("019cf83d-0302-7c32-8308-dfefa7394341")
        );
        // 2. Name match (exact & case-insensitive, matching `.vp.kdl` `creo { atlas "vantage-point" }`)
        assert_eq!(
            resolve_atlas_by_spec(&atlases, "vantage-point").map(|a| a.id.as_str()),
            Some("019cf83d-0302-7c32-8308-dfefa7394341")
        );
        assert_eq!(
            resolve_atlas_by_spec(&atlases, "Vantage-Point").map(|a| a.id.as_str()),
            Some("019cf83d-0302-7c32-8308-dfefa7394341")
        );
        assert_eq!(
            resolve_atlas_by_spec(&atlases, "chronista docs").map(|a| a.id.as_str()),
            Some("atl_readonly_docs")
        );
        // 3. Path leaf slug match
        assert_eq!(
            resolve_atlas_by_spec(&atlases, "chronista-docs").map(|a| a.id.as_str()),
            Some("atl_readonly_docs")
        );
        assert!(resolve_atlas_by_spec(&atlases, "unknown-atlas").is_none());
        assert!(resolve_atlas_by_spec(&atlases, "   ").is_none());
        assert!(resolve_atlas_by_spec(&atlases, "/").is_none());
        assert!(resolve_atlas_by_spec(&atlases, "///").is_none());

        // Writable Atlas sets both filter_atlas_id and capture_atlas_id
        let rw_scope = compute_repo_actions_scope(
            Ok(Some("vantage-point".into())),
            &atlases,
            Some("old-filter"),
            Some("old-capture"),
        );
        assert_eq!(
            rw_scope.filter_atlas_id.as_deref(),
            Some("019cf83d-0302-7c32-8308-dfefa7394341")
        );
        assert_eq!(
            rw_scope.capture_atlas_id.as_deref(),
            Some("019cf83d-0302-7c32-8308-dfefa7394341")
        );
        assert_eq!(rw_scope.notice, None);

        // Read-only Atlas sets filter_atlas_id while keeping previous capture_atlas_id intact
        let ro_scope = compute_repo_actions_scope(
            Ok(Some("Chronista Docs".into())),
            &atlases,
            None,
            Some("019cf83d-0302-7c32-8308-dfefa7394341"),
        );
        assert_eq!(
            ro_scope.filter_atlas_id.as_deref(),
            Some("atl_readonly_docs")
        );
        assert_eq!(
            ro_scope.capture_atlas_id.as_deref(),
            Some("019cf83d-0302-7c32-8308-dfefa7394341")
        );

        // Unconfigured or unresolved repo keeps previous filter/capture and provides a guidance notice
        let unconfigured =
            compute_repo_actions_scope(Ok(None), &atlases, Some("prev-f"), Some("prev-c"));
        assert_eq!(unconfigured.filter_atlas_id.as_deref(), Some("prev-f"));
        assert_eq!(unconfigured.capture_atlas_id.as_deref(), Some("prev-c"));
        assert!(unconfigured.notice.is_some());
    }

    #[test]
    fn append_action_to_draft_formats_todo_and_preserves_existing_composer_draft() {
        assert_eq!(ACTIONS_BACK_TO_LANES_ICON, CreoIconName::ArrowLeft);
        assert_eq!(ACTION_IMPORT_TO_CHAT_ICON, CreoIconName::Chat);
        assert_eq!(
            append_action_to_draft("", "mem_1Ci6gTED", "  Keyline を揃える\n詳細メモ  "),
            "Todo (mem_1Ci6gTED): Keyline を揃える\n詳細メモ"
        );
        assert_eq!(
            append_action_to_draft("   \n ", "mem_123", "テスト追加"),
            "Todo (mem_123): テスト追加"
        );
        assert_eq!(
            append_action_to_draft("今の作業メモ   \n", "mem_456", "次の一手"),
            "今の作業メモ\n\nTodo (mem_456): 次の一手"
        );
    }

    #[test]
    fn resolve_import_chat_session_picks_focused_gui_or_falls_back_to_gui_sibling() {
        let mut state = crate::pane::SidebarState::default();
        let mut ui_focused = HashMap::new();
        assert_eq!(resolve_import_chat_session(&state, &ui_focused), None);

        let lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "state": "running",
            "sessions": {
                "root": 1,
                "focused": 1,
                "sessions": [
                    {"key": 1, "agent": "claude", "mode": "gui"},
                    {"key": 2, "agent": "shell", "mode": "tui"}
                ]
            }
        }))
        .unwrap();
        state.lanes_by_repo.insert("/repos/vp".into(), vec![lane]);
        state.active_lane_address = Some("vp/lane/lead".into());

        // GUI session focused -> direct import without pane focus switch
        ui_focused.insert("vp/lane/lead".into(), 1);
        assert_eq!(
            resolve_import_chat_session(&state, &ui_focused),
            Some(("vp/lane/lead".into(), 1, false))
        );

        // World lane must never be used as an Actions import target
        state.activity.world_path = Some("/repos/world".into());
        let world_lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "lead", "key": "world/lane/lead"},
            "state": "running",
            "sessions": {
                "root": 1,
                "focused": 1,
                "sessions": [{"key": 1, "agent": "claude", "mode": "gui"}]
            }
        }))
        .unwrap();
        state
            .lanes_by_repo
            .insert("/repos/world".into(), vec![world_lane]);
        state.active_lane_address = Some("world/lane/lead".into());
        assert_eq!(resolve_import_chat_session(&state, &ui_focused), None);
        state.active_lane_address = Some("vp/lane/lead".into());

        // TUI console focused -> resolves sibling GUI session #1 and flags UI focus switch
        ui_focused.insert("vp/lane/lead".into(), 2);
        assert_eq!(
            resolve_import_chat_session(&state, &ui_focused),
            Some(("vp/lane/lead".into(), 1, true))
        );

        // TUI-only lane -> None (no Chat composer to import into)
        let tui_only: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "shell-only", "key": "vp/lane/shell-only"},
            "state": "running",
            "sessions": {
                "root": 1,
                "focused": 1,
                "sessions": [
                    {"key": 1, "agent": "shell", "mode": "tui"}
                ]
            }
        }))
        .unwrap();
        state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![tui_only]);
        state.active_lane_address = Some("vp/lane/shell-only".into());
        assert_eq!(resolve_import_chat_session(&state, &ui_focused), None);
    }

    #[test]
    fn configured_repo_atlas_reads_and_validates_vp_kdl_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().to_str().unwrap();
        let path = dir.path().join(".vp.kdl");
        assert_eq!(configured_repo_atlas(repo), Ok(None));
        std::fs::write(&path, "creo { atlas 42; }\n").unwrap();
        assert!(configured_repo_atlas(repo).is_err());
        std::fs::write(&path, "creo { atlas \"vantage-point\"; }\n").unwrap();
        assert_eq!(
            configured_repo_atlas(repo),
            Ok(Some("vantage-point".into()))
        );
        // 複数所属は Primary（先頭）
        std::fs::write(&path, "creo { atlas \"creo-memories\" \"plugins\"; }\n").unwrap();
        assert_eq!(
            configured_repo_atlas(repo),
            Ok(Some("creo-memories".into()))
        );
        // 一部だけ不正なら残った Primary を使う。有効な所属が無いときだけ Err
        std::fs::write(&path, "creo { atlas \"a,b\" \"plugins\"; }\n").unwrap();
        assert_eq!(configured_repo_atlas(repo), Ok(Some("plugins".into())));
        std::fs::write(&path, "creo { atlas \"a,b\"; }\n").unwrap();
        assert!(configured_repo_atlas(repo).is_err());
    }

    #[test]
    fn open_actions_count_for_atlas_id_counts_only_open_items_for_resolved_atlas() {
        let mk = |id: &str, atlas_id: &str, done: bool| ActionItem {
            id: id.into(),
            atlas_id: Some(atlas_id.into()),
            kind: None,
            locked: None,
            client_id: None,
            text: id.into(),
            done,
            bucket: "nexts".into(),
            order: id.into(),
        };
        let items = vec![
            mk("1", "atl-vp", false),
            mk("2", "atl-vp", true),
            mk("3", "atl-creo", false),
        ];
        assert_eq!(open_actions_count_for_atlas_id(&items, None), None);
        assert_eq!(open_actions_count_for_atlas_id(&items, Some("  ")), None);
        assert_eq!(
            open_actions_count_for_atlas_id(&items, Some("atl-vp")),
            Some(1)
        );
        assert_eq!(
            open_actions_count_for_atlas_id(&items, Some("atl-empty")),
            Some(0)
        );
    }

    #[test]
    fn effective_repo_actions_atlas_spec_prefers_non_empty_local_and_falls_back_to_manifest() {
        assert_eq!(
            effective_repo_actions_atlas_spec(Some("atl-vp"), Err("bad kdl".into())),
            Ok(Some("atl-vp".into()))
        );
        assert_eq!(
            effective_repo_actions_atlas_spec(Some(""), Ok(Some("from-manifest".into()))),
            Ok(Some("from-manifest".into())),
            "ATLASES から外した PROCs の Repo でも .vp.kdl の Atlas で Actions ペインを開ける"
        );
        assert_eq!(
            effective_repo_actions_atlas_spec(None, Ok(Some("from-manifest".into()))),
            Ok(Some("from-manifest".into()))
        );
        assert_eq!(
            effective_repo_actions_atlas_spec(
                Some(" creo-memories , plugins"),
                Ok(Some("from-manifest".into()))
            ),
            Ok(Some("creo-memories".into())),
            "複数所属は Primary（先頭）で Actions をスコープする"
        );
    }

    #[test]
    fn compute_atlas_actions_scope_scopes_resolved_atlas_and_keeps_prev_when_unresolved() {
        let writable = compute_atlas_actions_scope(
            Some("atl-vp"),
            true,
            "Vantage Point",
            Some("prev-f"),
            Some("prev-c"),
        );
        assert_eq!(
            writable,
            RepoActionsScope {
                filter_atlas_id: Some("atl-vp".into()),
                capture_atlas_id: Some("atl-vp".into()),
                notice: None,
            }
        );

        let readonly = compute_atlas_actions_scope(
            Some("atl-ro"),
            false,
            "Read Only",
            Some("prev-f"),
            Some("prev-c"),
        );
        assert_eq!(readonly.filter_atlas_id.as_deref(), Some("atl-ro"));
        assert_eq!(readonly.capture_atlas_id.as_deref(), Some("prev-c"));
        assert_eq!(readonly.notice, None);

        let unresolved =
            compute_atlas_actions_scope(None, false, "Ghost Atlas", Some("prev-f"), Some("prev-c"));
        assert_eq!(unresolved.filter_atlas_id.as_deref(), Some("prev-f"));
        assert_eq!(unresolved.capture_atlas_id.as_deref(), Some("prev-c"));
        assert!(
            unresolved
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("Ghost Atlas"))
        );
    }
}
