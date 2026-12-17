//! Lanes サイドバーの `ATLASES` 層（design 97 §ATLASES）— calculation。
//!
//! 同じ Creo Atlas に属する兄弟 Repo を、稼働中（`PROCs`）・停止中（`PAUSED`）に関係なく 1 つの枠に束ねる。
//! 昇格の正本は 2 階層: VP ローカル（`repos.kdl` の `atlas` 属性、[`crate::pane::RepoPaneState::atlas`]）→
//! `<repo>/.vp.kdl` の `creo { atlas }`。ローカルが `""` なら `.vp.kdl` に Atlas があっても昇格しない。
//!
//! 並びは空間記憶のために **位置固定**（熱対流させない）: Atlas グループは所属 Repo のうち登録順で最初に
//! 来るものの位置で、グループ内の Repo は登録順で並ぶ。

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, MouseButton, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, Window, div,
};

use super::VpShell;
use super::actions_panel::{
    ACTION_IMPORT_TO_CHAT_ICON, BUCKET_DEFS, CREO_UNLINKED_NOTICE, action_title, canonical_bucket,
    creo_capture_empty_hint, import_action_to_active_chat, open_for_atlas, persist_capture,
    resolve_atlas_by_spec, resolve_import_chat_session, toggle_item_done_and_persist,
};
use super::lanes_panel::{LanesPartition, ProcessingRepoGroup};
use crate::pane::{ActionAtlas, ActionItem, RepoPaneState};

/// `ATLASES` 層の見出しラベル。
pub(crate) const ATLASES_HEADER_LABEL: &str = "ATLASES";
/// Repo の Atlas 昇格 / 解除 `⋯` メニューに使う単色 Phosphor アイコン。
pub(crate) const ATLAS_MORE_MENU_ICON: CreoIconName = CreoIconName::DotsHorizontal;

/// Atlas グループ見出しの開閉シェブロン（単色 Phosphor）。
#[must_use]
pub(crate) const fn atlas_group_chevron_icon(collapsed: bool) -> CreoIconName {
    if collapsed {
        CreoIconName::ChevronRight
    } else {
        CreoIconName::ChevronDown
    }
}

/// Atlas グループ見出しの `Actions` ボタンの単色 Phosphor アイコン（L-Rail `NavSection::Actions` と同一正本）。
#[must_use]
pub(crate) fn atlas_header_actions_icon() -> CreoIconName {
    super::lrail::section_icon(super::NavSection::Actions)
}

/// Repo の実効 Atlas 指定（calculation）。ローカル設定（`None` = 継承 / 空白だけ = 解除 / それ以外 = 昇格）を
/// 先に見て、継承なら `.vp.kdl` の `creo { atlas }` を使う。昇格しないなら `None`。
#[must_use]
pub(crate) fn effective_atlas_spec(local: Option<&str>, manifest: Option<&str>) -> Option<String> {
    let chosen = match local {
        Some(raw) => raw,
        None => manifest?,
    };
    let spec = chosen.trim();
    (!spec.is_empty()).then(|| spec.to_string())
}

/// Atlas グループの同一性と見出し（calculation の結果）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AtlasIdentity {
    /// グループの鍵（解決できた Atlas は ID、解決できない指定は `spec:<小文字>`）。
    pub(crate) key: String,
    /// 見出しに出す名前（Atlas の表示名、解決できなければ指定文字列そのもの）。
    pub(crate) name: String,
    /// 解決できた Atlas の ID（Actions の絞り込み・取り込み先）。
    pub(crate) atlas_id: Option<String>,
    /// 解決できた Atlas に書き込めるか（Quick Capture を出すか）。
    pub(crate) writable: bool,
}

/// Atlas 指定を Creo の Atlas 一覧で解決する。ID・表示名・path slug のどれで書いても同じ Atlas なら同じ鍵になる。
/// 一覧が未取得（Creo 未連携など）でも、同じ指定どうしは大小文字を無視して 1 つに束ねる。
#[must_use]
pub(crate) fn atlas_identity(spec: &str, catalog: &[ActionAtlas]) -> AtlasIdentity {
    match resolve_atlas_by_spec(catalog, spec) {
        Some(atlas) => AtlasIdentity {
            key: atlas.id.clone(),
            name: if atlas.name.trim().is_empty() {
                spec.to_string()
            } else {
                atlas.name.clone()
            },
            atlas_id: Some(atlas.id.clone()),
            writable: atlas.writable,
        },
        None => AtlasIdentity {
            key: format!("spec:{}", spec.trim().to_lowercase()),
            name: spec.trim().to_string(),
            atlas_id: None,
            writable: false,
        },
    }
}

/// `ATLASES` の 1 Repo。稼働中は `PROCs` と同じ lane 行の塊を、停止中は Repo だけを持つ。
#[derive(Debug, Clone)]
pub(crate) enum AtlasMember {
    Running(ProcessingRepoGroup),
    Paused(RepoPaneState),
}

impl AtlasMember {
    #[must_use]
    pub(crate) fn repo(&self) -> &RepoPaneState {
        match self {
            Self::Running(g) => &g.repo,
            Self::Paused(r) => r,
        }
    }

    #[must_use]
    pub(crate) fn is_running(&self) -> bool {
        matches!(self, Self::Running(_))
    }
}

/// `ATLASES` の 1 グループ（= 1 つの Creo Atlas に昇格した Repo 群）。
#[derive(Debug, Clone)]
pub(crate) struct AtlasGroup {
    pub(crate) identity: AtlasIdentity,
    pub(crate) members: Vec<AtlasMember>,
}

/// 3 層の投影（[`super::lanes_panel::partition_repos_and_lanes`]）から、昇格した Repo を `PROCs` / `PAUSED` から
/// 抜いて Atlas グループへ移す（calculation）。Selected カードの Repo（`focus`）はそのまま — 描く場所が変わるだけ。
///
/// - `registration_order`: Repo の登録順（[`super::lanes_panel::ordered_repos`] の path 列）。位置固定の基準
/// - `specs`: Repo path → 実効 Atlas 指定（[`effective_atlas_spec`] が `Some` の Repo だけ）
#[must_use]
pub(crate) fn promote_to_atlases(
    mut partition: LanesPartition,
    registration_order: &[String],
    specs: &HashMap<String, String>,
    catalog: &[ActionAtlas],
) -> (LanesPartition, Vec<AtlasGroup>) {
    if specs.is_empty() {
        return (partition, Vec::new());
    }
    let mut running: HashMap<String, ProcessingRepoGroup> = HashMap::new();
    partition.processing.retain(|g| {
        if specs.contains_key(&g.repo.path) {
            running.insert(g.repo.path.clone(), g.clone());
            false
        } else {
            true
        }
    });
    let mut paused: HashMap<String, RepoPaneState> = HashMap::new();
    partition.paused_repos.retain(|r| {
        if specs.contains_key(&r.path) {
            paused.insert(r.path.clone(), r.clone());
            false
        } else {
            true
        }
    });

    let mut groups: Vec<AtlasGroup> = Vec::new();
    for path in registration_order {
        let Some(spec) = specs.get(path) else {
            continue;
        };
        let member = if let Some(g) = running.remove(path) {
            AtlasMember::Running(g)
        } else if let Some(r) = paused.remove(path) {
            AtlasMember::Paused(r)
        } else {
            continue;
        };
        let identity = atlas_identity(spec, catalog);
        match groups.iter_mut().find(|g| g.identity.key == identity.key) {
            Some(group) => group.members.push(member),
            None => groups.push(AtlasGroup {
                identity,
                members: vec![member],
            }),
        }
    }
    (partition, groups)
}

/// 折りたたんだグループでも、Selected カードの Repo だけは見せる（今いる lane を見失わない）。
#[must_use]
pub(crate) fn visible_atlas_members<'a>(
    group: &'a AtlasGroup,
    collapsed: bool,
    selected_repo_path: Option<&str>,
) -> Vec<&'a AtlasMember> {
    group
        .members
        .iter()
        .filter(|m| !collapsed || selected_repo_path == Some(m.repo().path.as_str()))
        .collect()
}

/// Repo の `⋯` メニューの 1 項目（calculation の結果）。`value` は `repo:set_atlas` の `atlas` にそのまま渡す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AtlasMenuEntry {
    pub(crate) label: String,
    pub(crate) value: Option<String>,
    pub(crate) kind: AtlasMenuEntryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AtlasMenuEntryKind {
    /// この Atlas へ昇格 / 移動する。
    Promote,
    /// `ATLASES` から外す。
    Unpromote,
    /// ローカルの解除をやめて `.vp.kdl` の Atlas に戻す。
    RestoreManifest,
}

/// Repo の `⋯` メニューに並べる項目（calculation）。
///
/// - 昇格中: 「ATLASES から外す」+ 他の Atlas への移動。外すとき `.vp.kdl` に Atlas があれば `""`（明示的に解除）、
///   無ければ `None`（ローカル設定を消して `repos.kdl` を素に戻す）
/// - 未昇格: 各 Atlas への昇格（値は Atlas ID — 表示名の変更に強い）。ローカルで解除していて `.vp.kdl` に Atlas が
///   あれば、先頭に「`.vp.kdl` の Atlas に戻す」
#[must_use]
pub(crate) fn atlas_menu_entries(
    local: Option<&str>,
    manifest: Option<&str>,
    catalog: &[ActionAtlas],
) -> Vec<AtlasMenuEntry> {
    let manifest_spec = effective_atlas_spec(None, manifest);
    let current = effective_atlas_spec(local, manifest);
    let current_key = current.as_deref().map(|s| atlas_identity(s, catalog).key);
    let mut entries = Vec::new();
    match current.as_deref() {
        Some(_) => entries.push(AtlasMenuEntry {
            label: "ATLASES から外す".to_string(),
            value: if manifest_spec.is_some() {
                Some(String::new())
            } else {
                None
            },
            kind: AtlasMenuEntryKind::Unpromote,
        }),
        None => {
            if let Some(spec) = manifest_spec.as_deref() {
                entries.push(AtlasMenuEntry {
                    label: format!(
                        ".vp.kdl の Atlas に戻す（{}）",
                        atlas_identity(spec, catalog).name
                    ),
                    value: None,
                    kind: AtlasMenuEntryKind::RestoreManifest,
                });
            }
        }
    }
    for atlas in catalog {
        if current_key.as_deref() == Some(atlas.id.as_str()) {
            continue;
        }
        let name = if atlas.name.trim().is_empty() {
            atlas.id.clone()
        } else {
            atlas.name.clone()
        };
        entries.push(AtlasMenuEntry {
            label: name,
            value: Some(atlas.id.clone()),
            kind: AtlasMenuEntryKind::Promote,
        });
    }
    entries
}

/// `repo:set_atlas` の IPC 本文（calculation）。`atlas` が `None` なら属性ごと省く（= `.vp.kdl` に戻す）。
#[must_use]
pub(crate) fn build_set_atlas_ipc(repo_path: &str, atlas: Option<&str>) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("t".into(), serde_json::json!("repo:set_atlas"));
    obj.insert("path".into(), serde_json::json!(repo_path));
    if let Some(a) = atlas {
        obj.insert("atlas".into(), serde_json::json!(a));
    }
    serde_json::Value::Object(obj).to_string()
}

/// Atlas 見出しの `Actions` トグルの文言（未完了があれば件数を添える）。
#[must_use]
pub(crate) fn atlas_actions_label(open_count: Option<usize>) -> String {
    match open_count {
        Some(n) if n > 0 => format!("Actions · {n}"),
        _ => "Actions".to_string(),
    }
}

/// 見出しの Atlas 鍵ごとの開閉状態（data）。グループの折りたたみと、インライン Actions ドロワー（同時に 1 つ）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AtlasesViewState {
    pub(crate) collapsed: std::collections::HashSet<String>,
    pub(crate) open_actions: Option<String>,
    /// `⋯` の Atlas メニューを開いている Repo path（同時に 1 つ）。
    pub(crate) menu_repo: Option<String>,
}

impl AtlasesViewState {
    pub(crate) fn toggle_collapsed(&mut self, key: &str) {
        if !self.collapsed.remove(key) {
            self.collapsed.insert(key.to_string());
        }
    }

    #[must_use]
    pub(crate) fn is_collapsed(&self, key: &str) -> bool {
        self.collapsed.contains(key)
    }

    /// 同じ見出しなら閉じ、別の見出しなら付け替える。開くときはグループも展開する。
    pub(crate) fn toggle_actions(&mut self, key: &str) {
        if self.open_actions.as_deref() == Some(key) {
            self.open_actions = None;
        } else {
            self.open_actions = Some(key.to_string());
            self.collapsed.remove(key);
        }
    }

    #[must_use]
    pub(crate) fn is_actions_open(&self, key: &str) -> bool {
        self.open_actions.as_deref() == Some(key)
    }

    pub(crate) fn toggle_menu(&mut self, repo_path: &str) {
        if self.menu_repo.as_deref() == Some(repo_path) {
            self.menu_repo = None;
        } else {
            self.menu_repo = Some(repo_path.to_string());
        }
    }

    #[must_use]
    pub(crate) fn is_menu_open(&self, repo_path: &str) -> bool {
        self.menu_repo.as_deref() == Some(repo_path)
    }
}

/// 指定した `atlas_id` の未完了（Open）Action を、`BUCKET_DEFS` 順 → `order` → `id` で整列して返す（calculation）。
#[must_use]
pub(crate) fn open_atlas_actions_sorted<'a>(
    items: &'a [ActionItem],
    atlas_id: Option<&str>,
) -> Vec<&'a ActionItem> {
    let Some(target) = atlas_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let bucket_rank = |raw: &str| -> usize {
        let canon = canonical_bucket(raw);
        BUCKET_DEFS
            .iter()
            .position(|(id, _)| *id == canon)
            .unwrap_or(BUCKET_DEFS.len())
    };
    let mut out: Vec<&'a ActionItem> = items
        .iter()
        .filter(|item| !item.done && item.atlas_id.as_deref() == Some(target))
        .collect();
    out.sort_by(|a, b| {
        bucket_rank(&a.bucket)
            .cmp(&bucket_rank(&b.bucket))
            .then_with(|| a.order.cmp(&b.order))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// `ATLASES` と `PROCs` を流す単一共通縦スクロール（`processings_scroll`）の子インデックス対応表（calculation）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedScrollLayout {
    /// スクロール直下の子要素のうち、`PROCs` の先頭 Repo が始まる index。
    pub(crate) processings_base_idx: usize,
    /// `ATLASES` に昇格した Repo path → その所属 `AtlasGroup` のスクロール子 index。
    pub(crate) atlas_item_by_repo: HashMap<String, usize>,
}

#[must_use]
pub(crate) fn compute_shared_scroll_layout(atlas_groups: &[AtlasGroup]) -> SharedScrollLayout {
    if atlas_groups.is_empty() {
        // 0: PROCs 見出し、1..: PROCs の各 Repo
        return SharedScrollLayout {
            processings_base_idx: 1,
            atlas_item_by_repo: HashMap::new(),
        };
    }
    // 0: ATLASES 見出し、1..=N: 各 AtlasGroup、N + 1: PROCs 見出し、N + 2..: PROCs の各 Repo
    let mut atlas_item_by_repo = HashMap::new();
    for (idx, group) in atlas_groups.iter().enumerate() {
        let item_idx = 1 + idx;
        for member in &group.members {
            atlas_item_by_repo.insert(member.repo().path.clone(), item_idx);
        }
    }
    SharedScrollLayout {
        processings_base_idx: 2 + atlas_groups.len(),
        atlas_item_by_repo,
    }
}

/// `ATLASES` ブロックの縦寸に影響する状態の署名（calculation）。
/// 前フレームと署名が異なるときは、下流 `PROCs` の開始 Y 座標自体が動くためその 1 コマだけ FLIP グライドを抑止する。
#[must_use]
pub(crate) fn atlas_layout_signature(
    atlas_groups: &[AtlasGroup],
    view: &AtlasesViewState,
    selected_repo_path: Option<&str>,
    open_drawer_item_count: usize,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    atlas_groups.len().hash(&mut hasher);
    for group in atlas_groups {
        group.identity.key.hash(&mut hasher);
        let collapsed = view.is_collapsed(&group.identity.key);
        collapsed.hash(&mut hasher);
        let drawer_open = view.is_actions_open(&group.identity.key);
        drawer_open.hash(&mut hasher);
        if drawer_open {
            open_drawer_item_count.hash(&mut hasher);
        }
        let visible = visible_atlas_members(group, collapsed, selected_repo_path);
        visible.len().hash(&mut hasher);
        for member in visible {
            let path = member.repo().path.as_str();
            path.hash(&mut hasher);
            member.is_running().hash(&mut hasher);
            (selected_repo_path == Some(path)).hash(&mut hasher);
            view.is_menu_open(path).hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// インライン `Actions` ドロワーの Quick Capture 送信（Enter / 追加ボタン共通）。
pub(crate) fn submit_atlas_inline_capture(
    shell: &mut VpShell,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) {
    let Some(open_key) = shell.lanes_panel.atlases.open_actions.clone() else {
        return;
    };
    let target_atlas_id = shell
        .ui
        .sidebar_state
        .activity
        .actions_atlases
        .iter()
        .find(|a| a.id == open_key && a.writable)
        .map(|a| a.id.clone());
    let Some(atlas_id) = target_atlas_id else {
        return;
    };
    let raw_text = shell
        .lanes_panel
        .atlas_capture_input
        .read(cx)
        .text()
        .to_string();
    if persist_capture(shell, &raw_text, &atlas_id).is_some() {
        shell
            .lanes_panel
            .atlas_capture_input
            .update(cx, |input, cx| input.set_text("", window, cx));
        cx.notify();
    }
}

/// Repo の `⋯` から開く Atlas 昇格 / 移動 / 解除コンテクストメニュー（ゴミ箱アイコン 0 個）。
pub(crate) fn render_repo_atlas_context_menu(
    shell: &VpShell,
    uid: &str,
    repo_path: &str,
    local_atlas: Option<&str>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let badge = shell.repo_badge(repo_path);
    let catalog = &shell.ui.sidebar_state.activity.actions_atlases;
    let entries = atlas_menu_entries(local_atlas, badge.creo_atlas.as_deref(), catalog);
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let text_fg = to_rgba(theme.text_primary);
    let sub_fg = to_rgba(theme.text_secondary);
    let muted_fg = to_rgba(theme.text_tertiary);
    let currently_promoted =
        effective_atlas_spec(local_atlas, badge.creo_atlas.as_deref()).is_some();

    let mut menu = div()
        .id(SharedString::from(format!("repo-atlas-menu-{uid}")))
        .occlude()
        .min_w(logical_px(156.0))
        .max_w(logical_px(224.0))
        .p(logical_px(4.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(to_rgba(theme.surface_surface))
        .border_1()
        .border_color(to_rgba(theme.surface_border))
        .shadow_sm()
        .flex()
        .flex_col()
        .gap(logical_px(2.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        });

    if entries.is_empty() {
        menu = menu
            .child(
                div()
                    .px(logical_px(8.0))
                    .py(logical_px(4.0))
                    .text_size(logical_px(10.0))
                    .text_color(muted_fg)
                    .child("Creo Memories 連携後に Atlas を選べます"),
            )
            .child(
                div()
                    .id(SharedString::from(format!("repo-atlas-open-actions-{uid}")))
                    .role(Role::Button)
                    .aria_label("Open Actions pane")
                    .px(logical_px(8.0))
                    .py(logical_px(4.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .flex()
                    .items_center()
                    .gap(logical_px(6.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                        cx.stop_propagation();
                        shell.lanes_panel.atlases.menu_repo = None;
                        shell.select_section(super::NavSection::Actions, cx);
                        cx.notify();
                    }))
                    .child(
                        CreoIcon::new(atlas_header_actions_icon())
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.text_secondary)),
                    )
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(text_fg)
                            .child("Actions ペインを開く"),
                    ),
            );
        return menu.into_any_element();
    }

    let mut shown_promote_heading = false;
    for (idx, entry) in entries.into_iter().enumerate() {
        if entry.kind == AtlasMenuEntryKind::Promote && !shown_promote_heading {
            shown_promote_heading = true;
            if idx > 0 {
                menu = menu.child(
                    div()
                        .w_full()
                        .h(logical_px(1.0))
                        .my(logical_px(2.0))
                        .bg(to_rgba(theme.surface_border_subtle)),
                );
            }
            menu = menu.child(
                div()
                    .px(logical_px(8.0))
                    .pt(logical_px(2.0))
                    .pb(logical_px(1.0))
                    .text_size(logical_px(9.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(muted_fg)
                    .child(if currently_promoted {
                        "別の Atlas へ移動"
                    } else {
                        "ATLASES へ昇格"
                    }),
            );
        }

        let target_repo = repo_path.to_string();
        let value = entry.value.clone();
        let label = entry.label;
        let is_unpromote = entry.kind == AtlasMenuEntryKind::Unpromote;
        menu = menu.child(
            div()
                .id(SharedString::from(format!("repo-atlas-entry-{uid}-{idx}")))
                .role(Role::Button)
                .aria_label(SharedString::from(label.clone()))
                .px(logical_px(8.0))
                .py(logical_px(4.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .flex()
                .items_center()
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    shell.lanes_panel.atlases.menu_repo = None;
                    shell
                        .lanes_panel
                        .spatial
                        .borrow_mut()
                        .refresh_processings_order();
                    let ipc = build_set_atlas_ipc(&target_repo, value.as_deref());
                    shell.send_sidebar_ipc(&ipc);
                    cx.notify();
                }))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if is_unpromote { sub_fg } else { text_fg })
                        .truncate()
                        .child(SharedString::from(label)),
                ),
        );
    }

    menu.into_any_element()
}

/// Atlas グループ見出し直下にインラインで展開する `Actions` ドロワー。
/// `Lanes` 画面のまま兄弟 Repo を見ながら完了トグル・Chat Composer への取り込み・Quick Capture・`Actions` ペインへのジャンプを行える。
pub(crate) fn render_atlas_inline_actions_drawer(
    shell: &VpShell,
    identity: &AtlasIdentity,
    all_items: &[ActionItem],
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let act = &shell.ui.sidebar_state.activity;
    let creo_state = act
        .auth_targets
        .get("creo")
        .map(String::as_str)
        .unwrap_or("");
    let creo_valid = matches!(creo_state, "valid" | "credentialed");
    let open_items = open_atlas_actions_sorted(all_items, identity.atlas_id.as_deref());
    let can_import_to_chat =
        resolve_import_chat_session(&shell.ui.sidebar_state, &shell.ui_focused_session).is_some();

    let mut drawer = div()
        .id(SharedString::from(format!(
            "atlas-actions-drawer-{}",
            identity.key
        )))
        .w_full()
        .min_w_0()
        .px(logical_px(tokens::SPACING_XS))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .bg(to_rgba(theme.surface_bg_base))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    // 1. Quick Capture 行（書き込み可能 Atlas のとき）または状態ヒント
    if identity.atlas_id.is_some() && identity.writable {
        let draft_non_empty = !shell
            .lanes_panel
            .atlas_capture_input
            .read(cx)
            .text()
            .trim()
            .is_empty();
        drawer = drawer.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .gap(logical_px(4.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(shell.lanes_panel.atlas_capture_input.clone()),
                )
                .child(
                    CreoButton::new(
                        SharedString::from(format!("atlas-inline-capture-btn-{}", identity.key)),
                        "追加",
                    )
                    .variant(CreoButtonVariant::Secondary)
                    .size(CreoButtonSize::S)
                    .disabled(!draft_non_empty)
                    .on_click(cx.listener(|shell, _ev, window, cx| {
                        submit_atlas_inline_capture(shell, window, cx);
                    })),
                ),
        );
    } else {
        let hint = if !creo_valid && all_items.is_empty() {
            CREO_UNLINKED_NOTICE.to_string()
        } else if identity.atlas_id.is_none() {
            format!("Atlas \"{}\" が Creo 一覧に見つかりません", identity.name)
        } else {
            creo_capture_empty_hint(creo_valid).to_string()
        };
        drawer = drawer.child(
            div()
                .w_full()
                .px(logical_px(2.0))
                .text_size(logical_px(10.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(hint)),
        );
    }

    // 2. 未完了 Action 一覧（完了トグル + `[Chat] 取り込む`）
    if identity.atlas_id.is_some() {
        if open_items.is_empty() {
            drawer = drawer.child(
                div()
                    .w_full()
                    .px(logical_px(4.0))
                    .py(logical_px(2.0))
                    .text_size(logical_px(10.5))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("未完了の Action はありません"),
            );
        } else {
            let mut list = div()
                .id(SharedString::from(format!(
                    "atlas-actions-scroll-{}",
                    identity.key
                )))
                .w_full()
                .max_h(logical_px(176.0))
                .overflow_y_scroll()
                .track_scroll(&shell.lanes_panel.atlas_actions_scroll)
                .flex()
                .flex_col()
                .gap(logical_px(2.0));

            for (idx, item) in open_items.into_iter().enumerate() {
                let item_id = item.id.clone();
                let title = {
                    let t = action_title(&item.text);
                    if t.is_empty() { "(無題)" } else { t }.to_string()
                };
                let locked = item.locked.unwrap_or(false);
                let mut check_btn = div()
                    .id(SharedString::from(format!(
                        "atlas-action-toggle-{}-{idx}-{}",
                        identity.key, item.id
                    )))
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!("Mark '{title}' done")))
                    .w(logical_px(15.0))
                    .h(logical_px(15.0))
                    .flex_shrink_0()
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border))
                    .flex()
                    .items_center()
                    .justify_center();
                if !locked {
                    check_btn = check_btn.cursor_pointer().on_click(cx.listener(
                        move |shell, _ev, _win, cx| {
                            toggle_item_done_and_persist(shell, item_id.clone(), cx);
                        },
                    ));
                } else {
                    check_btn = check_btn.opacity(0.45);
                }

                let import_id = item.id.clone();
                let import_text = item.text.clone();
                let hover_bg = to_rgba(theme.surface_bg_emphasis);
                let hover_fg = to_rgba(theme.text_primary);
                let mut import_btn = div()
                    .id(SharedString::from(format!(
                        "atlas-action-import-{}-{idx}-{}",
                        identity.key, item.id
                    )))
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!(
                        "Import '{}' into chat composer",
                        title
                    )))
                    .flex_shrink_0()
                    .h(logical_px(19.0))
                    .px(logical_px(5.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .flex()
                    .items_center()
                    .gap(logical_px(2.5))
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
                    import_btn = import_btn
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
                    import_btn = import_btn.opacity(0.4);
                }

                let row = div()
                    .w_full()
                    .min_w_0()
                    .px(logical_px(4.0))
                    .py(logical_px(3.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(to_rgba(theme.surface_surface))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(4.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(logical_px(6.0))
                            .child(check_btn)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                    .text_color(to_rgba(theme.text_primary))
                                    .truncate()
                                    .child(SharedString::from(title)),
                            ),
                    )
                    .child(import_btn);
                list = list.child(row);
            }
            drawer = drawer.child(list);
        }
    }

    // 3. フッター: 全画面 `Actions` ペインへのジャンプ
    let jump_identity = identity.clone();
    let jump_hover_bg = to_rgba(theme.surface_bg_emphasis);
    let jump_hover_fg = to_rgba(theme.text_primary);
    drawer = drawer.child(
        div().w_full().flex().items_center().justify_end().child(
            div()
                .id(SharedString::from(format!(
                    "atlas-open-full-actions-{}",
                    identity.key
                )))
                .role(Role::Button)
                .aria_label("Open full Actions pane for this Atlas")
                .h(logical_px(20.0))
                .px(logical_px(6.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .flex()
                .items_center()
                .gap(logical_px(3.5))
                .cursor_pointer()
                .text_size(logical_px(10.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_tertiary))
                .hover(move |s| s.bg(jump_hover_bg).text_color(jump_hover_fg))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    open_for_atlas(shell, &jump_identity, cx);
                }))
                .child(
                    CreoIcon::new(atlas_header_actions_icon())
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_tertiary)),
                )
                .child("Actions ペインで開く"),
        ),
    );

    drawer.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;
    use crate::pane::SidebarState;
    use crate::ui::lanes_panel::{LanesSpatialState, partition_repos_and_lanes};

    fn atlas(id: &str, name: &str, path: &str, writable: bool) -> ActionAtlas {
        ActionAtlas {
            id: id.into(),
            name: name.into(),
            path: path.into(),
            writable,
            ..Default::default()
        }
    }

    fn repo(path: &str, state: &str) -> RepoPaneState {
        let mut r = RepoPaneState::new(path, path.rsplit('/').next().unwrap_or(path));
        r.state = Some(state.to_string());
        r
    }

    fn lane(repo: &str, name: &str) -> LaneInfo {
        serde_json::from_value(serde_json::json!({"address": {"repo": repo, "name": name}}))
            .expect("LaneInfo")
    }

    fn catalog() -> Vec<ActionAtlas> {
        vec![
            atlas("atl-vp", "Vantage Point", "/products/vantage-point", true),
            atlas("atl-creo", "Creo", "/products/creo", false),
        ]
    }

    #[test]
    fn effective_atlas_spec_prefers_local_then_manifest_and_honours_opt_out() {
        assert_eq!(effective_atlas_spec(None, None), None);
        assert_eq!(
            effective_atlas_spec(None, Some(" vp ")).as_deref(),
            Some("vp")
        );
        assert_eq!(effective_atlas_spec(None, Some("  ")), None);
        assert_eq!(
            effective_atlas_spec(Some("creo"), Some("vp")).as_deref(),
            Some("creo"),
            "ローカルが先"
        );
        assert_eq!(
            effective_atlas_spec(Some(""), Some("vp")),
            None,
            "明示的な解除"
        );
        assert_eq!(effective_atlas_spec(Some(" "), None), None);
    }

    #[test]
    fn atlas_identity_unifies_id_name_and_slug_and_falls_back_to_spec() {
        let cat = catalog();
        let by_id = atlas_identity("atl-vp", &cat);
        let by_name = atlas_identity("vantage point", &cat);
        let by_slug = atlas_identity("vantage-point", &cat);
        assert_eq!(by_id.key, "atl-vp");
        assert_eq!(by_name, by_id);
        assert_eq!(by_slug, by_id);
        assert_eq!(by_id.name, "Vantage Point");
        assert!(by_id.writable);

        let unresolved = atlas_identity("Unknown-Atlas", &[]);
        assert_eq!(unresolved.key, "spec:unknown-atlas");
        assert_eq!(unresolved.name, "Unknown-Atlas");
        assert_eq!(unresolved.atlas_id, None);
        assert_eq!(
            atlas_identity("unknown-atlas", &[]).key,
            unresolved.key,
            "一覧が無くても同じ指定は 1 つに束ねる"
        );
    }

    /// 登録順: vp(running) / other(running) / portal(paused) / plugin(running) / misc(paused)
    fn sidebar() -> SidebarState {
        let mut s = SidebarState {
            processes: vec![
                repo("/r/vp", "running"),
                repo("/r/other", "running"),
                repo("/r/portal", "stopped"),
                repo("/r/plugin", "running"),
                repo("/r/misc", "stopped"),
            ],
            ..Default::default()
        };
        for p in ["/r/vp", "/r/other", "/r/plugin"] {
            s.lanes_by_repo.insert(
                p.to_string(),
                vec![lane(p.rsplit('/').next().unwrap(), "lead")],
            );
        }
        s
    }

    fn registration(state: &SidebarState) -> Vec<String> {
        state.processes.iter().map(|p| p.path.clone()).collect()
    }

    #[test]
    fn promote_moves_running_and_paused_siblings_into_one_fixed_group() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let partition = partition_repos_and_lanes(&state, &spatial);
        let specs: HashMap<String, String> = [
            ("/r/vp", "atl-vp"),
            ("/r/portal", "Vantage Point"),
            ("/r/plugin", "vantage-point"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let (rest, groups) =
            promote_to_atlases(partition, &registration(&state), &specs, &catalog());

        // PROCs / PAUSED からは抜ける
        let procs: Vec<&str> = rest
            .processing
            .iter()
            .map(|g| g.repo.path.as_str())
            .collect();
        assert_eq!(procs, vec!["/r/other"]);
        let paused: Vec<&str> = rest.paused_repos.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paused, vec!["/r/misc"]);

        // ID・名前・slug の違う書き方でも 1 グループ、登録順のまま（停止中も隣に並ぶ）
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].identity.name, "Vantage Point");
        let members: Vec<(&str, bool)> = groups[0]
            .members
            .iter()
            .map(|m| (m.repo().path.as_str(), m.is_running()))
            .collect();
        assert_eq!(
            members,
            vec![("/r/vp", true), ("/r/portal", false), ("/r/plugin", true)]
        );
        // Selected カード（focus）は昇格しても変わらない
        assert_eq!(
            rest.focus.as_ref().map(|f| f.repo.path.as_str()),
            Some("/r/vp")
        );
    }

    #[test]
    fn promote_orders_groups_by_first_registered_member_regardless_of_activity() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs: HashMap<String, String> = [
            ("/r/misc", "atl-creo"),
            ("/r/other", "atl-vp"),
            ("/r/portal", "atl-creo"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
        );
        let keys: Vec<&str> = groups.iter().map(|g| g.identity.key.as_str()).collect();
        // other(2 番目) の atl-vp が先、portal(3 番目) の atl-creo が後。停止中だけの Atlas も出る
        assert_eq!(keys, vec!["atl-vp", "atl-creo"]);
        let creo: Vec<&str> = groups[1]
            .members
            .iter()
            .map(|m| m.repo().path.as_str())
            .collect();
        assert_eq!(creo, vec!["/r/portal", "/r/misc"]);
    }

    #[test]
    fn promote_without_specs_keeps_partition_untouched() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let (rest, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &HashMap::new(),
            &catalog(),
        );
        assert!(groups.is_empty());
        assert_eq!(rest.processing.len(), 3);
        assert_eq!(rest.paused_repos.len(), 2);
    }

    #[test]
    fn collapsed_group_still_shows_the_selected_repo() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs: HashMap<String, String> = [("/r/vp", "atl-vp"), ("/r/portal", "atl-vp")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
        );
        let g = &groups[0];
        assert_eq!(visible_atlas_members(g, false, None).len(), 2);
        assert!(visible_atlas_members(g, true, None).is_empty());
        let shown: Vec<&str> = visible_atlas_members(g, true, Some("/r/vp"))
            .into_iter()
            .map(|m| m.repo().path.as_str())
            .collect();
        assert_eq!(shown, vec!["/r/vp"]);
    }

    #[test]
    fn menu_for_unpromoted_repo_lists_atlases_by_id() {
        let entries = atlas_menu_entries(None, None, &catalog());
        assert_eq!(
            entries,
            vec![
                AtlasMenuEntry {
                    label: "Vantage Point".into(),
                    value: Some("atl-vp".into()),
                    kind: AtlasMenuEntryKind::Promote,
                },
                AtlasMenuEntry {
                    label: "Creo".into(),
                    value: Some("atl-creo".into()),
                    kind: AtlasMenuEntryKind::Promote,
                },
            ]
        );
    }

    #[test]
    fn menu_unpromote_opts_out_only_when_manifest_would_promote_again() {
        // `.vp.kdl` 由来の昇格を外す → "" で明示的に解除
        let from_manifest = atlas_menu_entries(None, Some("vantage-point"), &catalog());
        assert_eq!(from_manifest[0].kind, AtlasMenuEntryKind::Unpromote);
        assert_eq!(from_manifest[0].value.as_deref(), Some(""));
        // 今いる Atlas は移動先に出さない
        assert!(
            from_manifest
                .iter()
                .all(|e| e.value.as_deref() != Some("atl-vp"))
        );

        // ローカルだけの昇格を外す → None（repos.kdl を素に戻す）
        let local_only = atlas_menu_entries(Some("atl-creo"), None, &catalog());
        assert_eq!(local_only[0].kind, AtlasMenuEntryKind::Unpromote);
        assert_eq!(local_only[0].value, None);
        assert_eq!(local_only.len(), 2, "外す + Vantage Point への移動");
    }

    #[test]
    fn menu_offers_restore_when_locally_opted_out_of_manifest_atlas() {
        let entries = atlas_menu_entries(Some(""), Some("vantage-point"), &catalog());
        assert_eq!(entries[0].kind, AtlasMenuEntryKind::RestoreManifest);
        assert_eq!(entries[0].value, None);
        assert!(entries[0].label.contains("Vantage Point"));
        assert_eq!(entries.len(), 3, "戻す + 2 つの Atlas");
    }

    #[test]
    fn set_atlas_ipc_omits_atlas_for_inherit() {
        let promote: serde_json::Value =
            serde_json::from_str(&build_set_atlas_ipc("/r/vp", Some("atl-vp"))).unwrap();
        assert_eq!(promote["t"], "repo:set_atlas");
        assert_eq!(promote["path"], "/r/vp");
        assert_eq!(promote["atlas"], "atl-vp");
        let inherit: serde_json::Value =
            serde_json::from_str(&build_set_atlas_ipc("/r/vp", None)).unwrap();
        assert!(inherit.get("atlas").is_none());
        let opt_out: serde_json::Value =
            serde_json::from_str(&build_set_atlas_ipc("/r/vp", Some(""))).unwrap();
        assert_eq!(opt_out["atlas"], "");
    }

    #[test]
    fn view_state_toggles_drawer_exclusively_and_expands_group() {
        let mut v = AtlasesViewState::default();
        v.toggle_collapsed("a");
        assert!(v.is_collapsed("a"));
        v.toggle_actions("a");
        assert!(v.is_actions_open("a"));
        assert!(!v.is_collapsed("a"), "ドロワーを開くとグループも開く");
        v.toggle_actions("b");
        assert!(
            !v.is_actions_open("a") && v.is_actions_open("b"),
            "同時に 1 つ"
        );
        v.toggle_actions("b");
        assert_eq!(v.open_actions, None);

        v.toggle_menu("/r/vp");
        assert!(v.is_menu_open("/r/vp"));
        v.toggle_menu("/r/other");
        assert!(!v.is_menu_open("/r/vp"));
        v.toggle_menu("/r/other");
        assert_eq!(v.menu_repo, None);
    }

    #[test]
    fn actions_label_shows_open_count_only_when_positive() {
        assert_eq!(atlas_actions_label(None), "Actions");
        assert_eq!(atlas_actions_label(Some(0)), "Actions");
        assert_eq!(atlas_actions_label(Some(3)), "Actions · 3");
    }

    #[test]
    fn open_atlas_actions_sorted_orders_by_canonical_bucket_then_order_then_id() {
        let mk = |id: &str, atlas_id: &str, done: bool, bucket: &str, order: &str| {
            crate::pane::ActionItem {
                id: id.into(),
                atlas_id: Some(atlas_id.into()),
                kind: None,
                locked: None,
                client_id: None,
                text: format!("title-{id}"),
                done,
                bucket: bucket.into(),
                order: order.into(),
            }
        };
        let items = vec![
            mk("todo-1", "atl-vp", false, "todos", "0"),
            mk("next-b", "atl-vp", false, "nexts", "2"),
            mk("next-a", "atl-vp", false, "nexts", "1"),
            mk("curr-1", "atl-vp", false, "currents", "9"),
            mk("done-1", "atl-vp", true, "currents", "0"),
            mk("other-1", "atl-creo", false, "currents", "0"),
        ];
        let ids: Vec<&str> = open_atlas_actions_sorted(&items, Some("atl-vp"))
            .into_iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(ids, vec!["curr-1", "next-a", "next-b", "todo-1"]);
        assert!(open_atlas_actions_sorted(&items, None).is_empty());
    }

    #[test]
    fn shared_scroll_layout_computes_processings_base_index_and_atlas_item_map() {
        let empty_layout = compute_shared_scroll_layout(&[]);
        assert_eq!(
            empty_layout.processings_base_idx, 1,
            "PROCs header(0) + PROCs rows(1..)"
        );
        assert!(empty_layout.atlas_item_by_repo.is_empty());

        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs: HashMap<String, String> = [
            ("/r/vp", "atl-vp"),
            ("/r/portal", "atl-vp"),
            ("/r/misc", "atl-creo"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
        );
        let layout = compute_shared_scroll_layout(&groups);
        // 0: ATLASES header, 1: group[0](atl-vp), 2: group[1](atl-creo), 3: PROCs header, 4..: PROCs rows
        assert_eq!(layout.processings_base_idx, 4);
        assert_eq!(layout.atlas_item_by_repo.get("/r/vp"), Some(&1));
        assert_eq!(layout.atlas_item_by_repo.get("/r/portal"), Some(&1));
        assert_eq!(layout.atlas_item_by_repo.get("/r/misc"), Some(&2));
    }

    #[test]
    fn atlas_layout_signature_changes_when_drawer_collapse_menu_or_members_change() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs: HashMap<String, String> = [("/r/vp", "atl-vp"), ("/r/portal", "atl-vp")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
        );
        let mut view = AtlasesViewState::default();
        let base_sig = atlas_layout_signature(&groups, &view, Some("/r/other"), 0);
        assert_ne!(
            base_sig,
            atlas_layout_signature(&groups, &view, Some("/r/vp"), 0),
            "ATLASES 内で Selected カードが開閉したら高さが変わる"
        );
        view.toggle_collapsed("atl-vp");
        let collapsed_sig = atlas_layout_signature(&groups, &view, Some("/r/other"), 0);
        assert_ne!(base_sig, collapsed_sig);
        view.toggle_actions("atl-vp");
        let drawer_sig = atlas_layout_signature(&groups, &view, Some("/r/other"), 2);
        assert_ne!(base_sig, drawer_sig);
        assert_ne!(
            drawer_sig,
            atlas_layout_signature(&groups, &view, Some("/r/other"), 3),
            "ドロワー内の Action 件数が変われば高さが変わる"
        );
        view.toggle_menu("/r/vp");
        assert_ne!(
            drawer_sig,
            atlas_layout_signature(&groups, &view, Some("/r/other"), 2),
            "ATLASES 内の ⋯ メニューが開閉すれば高さが変わる"
        );
    }

    #[test]
    fn atlas_icons_use_single_monochrome_phosphor_source_of_truth() {
        use creo_ui_gpui::CreoIconName;
        assert_eq!(
            atlas_header_actions_icon(),
            crate::ui::lrail::section_icon(crate::ui::NavSection::Actions)
        );
        assert_eq!(atlas_header_actions_icon(), CreoIconName::Tray);
        assert_eq!(ATLAS_MORE_MENU_ICON, CreoIconName::DotsHorizontal);
        assert_eq!(atlas_group_chevron_icon(false), CreoIconName::ChevronDown);
        assert_eq!(atlas_group_chevron_icon(true), CreoIconName::ChevronRight);
    }
}
