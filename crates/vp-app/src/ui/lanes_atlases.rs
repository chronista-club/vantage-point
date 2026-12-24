//! Lanes サイドバーの Atlas ジャンプ（design 97 §Atlas アイコンとポップオーバー）。
//!
//! 同じ Creo Atlas に属する兄弟 Repo へ、Repo 行のアイコンから飛ぶ（停止中なら起こして飛ぶ）。Atlas で
//! 一覧を区切ることはしない — 一覧の並びは `#1–#8` のピンと、
//! 未ピンの状況（`Need you` → `稼働中` → `Idle`）・熱量で決まる。
//!
//! 所属の正本は 2 階層: VP ローカル（`repos.kdl` の `atlas` 属性、[`crate::pane::RepoPaneState::atlas`]）→
//! `<repo>/.vp.kdl` の `creo { atlas }`。ローカルが `""` なら `.vp.kdl` に Atlas があっても所属なし。
//! 1 つの Repo は複数の Atlas に所属できる（先頭 = Primary）。

use std::collections::{HashMap, HashSet};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoIcon, CreoIconName, CreoIconSize, PresenceDot, PresenceState, logical_px,
    to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, MouseButton, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, Window, div,
};

use super::VpShell;
use super::actions_panel::{
    open_actions_count_for_atlas_spec, open_for_atlas, open_for_repo, resolve_atlas_by_spec,
};
use super::lanes_panel::{jump_to_running_repo, repo_presence, resume_repo_and_focus};
use crate::pane::{ActionAtlas, RepoPaneState};

/// Repo 行の Atlas ジャンプボタンの単色 Phosphor アイコン。
pub(crate) const ATLAS_JUMP_ICON: CreoIconName = CreoIconName::Globe;
/// 所属の編集で、所属中の Atlas に付けるチェック（単色 Phosphor）。
pub(crate) const ATLAS_MENU_CHECK_ICON: CreoIconName = CreoIconName::Check;
/// 所属の編集で、Primary の Atlas に添える控えめな印。
pub(crate) const ATLAS_PRIMARY_BADGE_LABEL: &str = "主";
/// 所属の編集で、Secondary を Primary に繰り上げる操作の文言。
pub(crate) const ATLAS_MAKE_PRIMARY_LABEL: &str = "主にする";

/// `Actions` ボタンの単色 Phosphor アイコン（L-Rail `NavSection::Actions` と同一正本）。
#[must_use]
pub(crate) fn atlas_header_actions_icon() -> CreoIconName {
    super::lrail::section_icon(super::NavSection::Actions)
}

/// Repo の実効の所属 Atlas 指定列（calculation、先頭 = Primary）。ローカル設定（`None` = 継承 / 空・空白だけ = 解除 /
/// それ以外 = カンマ区切りで完全上書き）を先に見て、継承なら `.vp.kdl` の `creo { atlas }` 列を使う。
#[must_use]
pub(crate) fn effective_atlas_specs(local: Option<&str>, manifest: &[String]) -> Vec<String> {
    match local {
        Some(raw) => vp_paths::atlas_list::parse_atlas_list(raw),
        None => vp_paths::atlas_list::normalize_atlas_list(manifest),
    }
}

/// Repo の Atlas 指定列を解決する（calculation、先頭 = Primary）。ID・表示名・slug の違う書き方で
/// 同じ Atlas を重ねて書いていても 1 つにする。
#[must_use]
pub(crate) fn resolve_repo_atlases(
    specs: &[String],
    catalog: &[ActionAtlas],
) -> Vec<AtlasIdentity> {
    let mut seen: Vec<AtlasIdentity> = Vec::new();
    for spec in specs {
        let identity = atlas_identity(spec, catalog);
        if !seen.iter().any(|existing| existing.key == identity.key) {
            seen.push(identity);
        }
    }
    seen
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

/// Atlas に所属する Repo 1 件（data）。
#[derive(Debug, Clone)]
pub(crate) struct AtlasMember {
    pub(crate) repo: RepoPaneState,
    /// 稼働リストに居る（楽観的な起動中を含む）。`false` なら `Paused`。
    pub(crate) running: bool,
}

/// 1 つの Atlas と、そこに所属する Repo 群（data）。複数 Atlas に所属する Repo は全部に入る。
#[derive(Debug, Clone)]
pub(crate) struct AtlasGroup {
    pub(crate) identity: AtlasIdentity,
    pub(crate) members: Vec<AtlasMember>,
}

/// 全 Repo を Atlas ごとにまとめる（calculation）。ポップオーバーの見出しの順は `atlas_order`
/// （`vp-app.kdl` の `atlas-order`）→ 登録順、見出しの中の Repo は登録順。
///
/// - `repos`: 登録順の全 Repo（稼働 + `Paused`。World は含めない）
/// - `specs`: Repo path → 実効の所属 Atlas 指定列（[`effective_atlas_specs`]）
#[must_use]
pub(crate) fn promote_to_atlases(
    repos: &[AtlasMember],
    specs: &HashMap<String, Vec<String>>,
    catalog: &[ActionAtlas],
    atlas_order: &[String],
) -> Vec<AtlasGroup> {
    let mut groups: Vec<AtlasGroup> = Vec::new();
    for member in repos {
        let Some(repo_specs) = specs.get(&member.repo.path) else {
            continue;
        };
        for identity in resolve_repo_atlases(repo_specs, catalog) {
            match groups.iter_mut().find(|g| g.identity.key == identity.key) {
                Some(group) => group.members.push(member.clone()),
                None => groups.push(AtlasGroup {
                    identity,
                    members: vec![member.clone()],
                }),
            }
        }
    }
    sort_atlas_groups(&mut groups, atlas_order);
    groups
}

/// 同じ Atlas を共有する兄弟 Repo が居る（自分以外に 1 件以上、稼働中・`Paused` を問わない）Repo の
/// path の集合（calculation）。
#[must_use]
pub(crate) fn repos_with_atlas_siblings(groups: &[AtlasGroup]) -> HashSet<&str> {
    groups
        .iter()
        .filter(|g| g.members.len() > 1)
        .flat_map(|g| g.members.iter().map(|m| m.repo.path.as_str()))
        .collect()
}

/// ポップオーバーの 1 見出しぶん（calculation の結果）。
#[derive(Debug, Clone)]
pub(crate) struct AtlasJumpSection<'a> {
    pub(crate) identity: &'a AtlasIdentity,
    /// 自分を除いた兄弟 Repo。稼働中が先、`Paused` が後（それぞれ登録順）。
    pub(crate) siblings: Vec<&'a AtlasMember>,
}

/// `repo_path` の行から開くポップオーバーの中身（calculation）。所属していなければ空。
#[must_use]
pub(crate) fn atlas_jump_sections<'a>(
    groups: &'a [AtlasGroup],
    repo_path: &str,
) -> Vec<AtlasJumpSection<'a>> {
    groups
        .iter()
        .filter(|g| g.members.iter().any(|m| m.repo.path == repo_path))
        .map(|g| {
            let mut siblings: Vec<&AtlasMember> = g
                .members
                .iter()
                .filter(|m| m.repo.path != repo_path)
                .collect();
            siblings.sort_by_key(|m| !m.running);
            AtlasJumpSection {
                identity: &g.identity,
                siblings,
            }
        })
        .collect()
}

/// Atlas アイコンの、行にホバーしていない時の不透明度（calculation、案 B）。選択中・ポップオーバーを
/// 開いている行は明るく、兄弟 Repo が居る行は薄く常時、居ない行は見せない（ホバーした時だけ出る）。
#[must_use]
pub(crate) const fn atlas_icon_rest_alpha(has_siblings: bool, emphasized: bool) -> f32 {
    if emphasized {
        ATLAS_ICON_LIT_ALPHA
    } else if has_siblings {
        0.38
    } else {
        0.0
    }
}

/// Atlas アイコンの、ホバー / 選択 / 展開時の不透明度。
pub(crate) const ATLAS_ICON_LIT_ALPHA: f32 = 0.9;

/// Atlas グループを `atlas_order` 順（未掲載は登録順の安定ソート）へ並べる。
fn sort_atlas_groups(groups: &mut [AtlasGroup], atlas_order: &[String]) {
    let order_pos = |key: &str| {
        atlas_order
            .iter()
            .position(|k| k == key)
            .unwrap_or(usize::MAX)
    };
    groups.sort_by_key(|g| order_pos(&g.identity.key));
}

/// 所属の編集の 1 項目（calculation の結果）。`value` は押したときに `repo:set_atlas` の `atlas` に
/// そのまま渡す運び形（`None` = ローカル設定を消す、`Some("")` = 解除、それ以外 = カンマ区切りの所属列）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AtlasMenuEntry {
    pub(crate) label: String,
    pub(crate) value: Option<String>,
    pub(crate) kind: AtlasMenuEntryKind,
    /// `Toggle` のとき、今この Atlas に所属しているか（チェックボックス）。
    pub(crate) checked: bool,
    /// `Toggle` のとき、この Atlas が Primary（先頭）か（`主` バッジ）。
    pub(crate) is_primary: bool,
    /// 所属中の Secondary のとき、「主にする」を押したときの運び形。
    pub(crate) make_primary_value: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AtlasMenuEntryKind {
    /// この Atlas への所属をチェックボックス式に足す / 外す。
    Toggle,
    /// すべての所属を外す。
    ClearAll,
    /// ローカル設定を消して `.vp.kdl` の所属に従う。
    RestoreManifest,
}

/// 所属列が空になったときの運び形（calculation）。`.vp.kdl` に Atlas があれば `""`（明示的に解除）、
/// 無ければ `None`（ローカル設定を消して `repos.kdl` を素に戻す — 実効は同じ「所属なし」）。
fn emptied_value(manifest: &[String]) -> Option<String> {
    if vp_paths::atlas_list::normalize_atlas_list(manifest).is_empty() {
        None
    } else {
        Some(String::new())
    }
}

/// 所属列を運び形へ（空なら [`emptied_value`]）。
fn list_value(list: &[String], manifest: &[String]) -> Option<String> {
    if list.is_empty() {
        emptied_value(manifest)
    } else {
        Some(vp_paths::atlas_list::join_atlas_list(list))
    }
}

/// 所属の編集に並べる項目（calculation）。
///
/// 1. Creo の各 Atlas をチェックボックス式に（所属中はチェック、Primary には `主`、Secondary には「主にする」）。
///    足すときは実効の列の末尾に Atlas ID（表示名の変更に強い）を足し、外すときはその Atlas に当たる指定を除く。
///    Creo 一覧に無い指定で所属している分も、外せるよう後ろに並べる
/// 2. 所属があれば「所属をすべて解除」
/// 3. ローカル設定があり `.vp.kdl` に所属が書かれていれば「`.vp.kdl` に従う」
#[must_use]
pub(crate) fn atlas_menu_entries(
    local: Option<&str>,
    manifest: &[String],
    catalog: &[ActionAtlas],
) -> Vec<AtlasMenuEntry> {
    let current = effective_atlas_specs(local, manifest);
    let current_keys: Vec<String> = current
        .iter()
        .map(|s| atlas_identity(s, catalog).key)
        .collect();
    let without = |key: &str| -> Vec<String> {
        current
            .iter()
            .zip(&current_keys)
            .filter(|(_, k)| k.as_str() != key)
            .map(|(s, _)| s.clone())
            .collect()
    };
    let toggle_entry = |key: &str, label: String, add_spec: &str| -> AtlasMenuEntry {
        let position = current_keys.iter().position(|k| k == key);
        match position {
            Some(idx) => {
                let rest = without(key);
                let make_primary_value = (idx > 0).then(|| {
                    let mut moved = vec![current[idx].clone()];
                    moved.extend(rest.iter().cloned());
                    vp_paths::atlas_list::join_atlas_list(&moved)
                });
                AtlasMenuEntry {
                    label,
                    value: list_value(&rest, manifest),
                    kind: AtlasMenuEntryKind::Toggle,
                    checked: true,
                    is_primary: idx == 0,
                    make_primary_value,
                }
            }
            None => {
                let added = vp_paths::atlas_list::with_atlas_added(&current, add_spec);
                AtlasMenuEntry {
                    label,
                    value: list_value(&added, manifest),
                    kind: AtlasMenuEntryKind::Toggle,
                    checked: false,
                    is_primary: false,
                    make_primary_value: None,
                }
            }
        }
    };

    let mut entries = Vec::new();
    for atlas in catalog {
        let name = if atlas.name.trim().is_empty() {
            atlas.id.clone()
        } else {
            atlas.name.clone()
        };
        entries.push(toggle_entry(&atlas.id, name, &atlas.id));
    }
    // Creo 一覧に無い指定（未連携・未取得・タイプミス）で所属している分
    for (spec, key) in current.iter().zip(&current_keys) {
        if catalog.iter().any(|a| a.id == *key) {
            continue;
        }
        entries.push(toggle_entry(key, spec.clone(), spec));
    }
    if !current.is_empty() {
        entries.push(AtlasMenuEntry {
            label: "所属をすべて解除".to_string(),
            value: emptied_value(manifest),
            kind: AtlasMenuEntryKind::ClearAll,
            checked: false,
            is_primary: false,
            make_primary_value: None,
        });
    }
    let manifest_specs = vp_paths::atlas_list::normalize_atlas_list(manifest);
    if local.is_some() && !manifest_specs.is_empty() {
        let names: Vec<String> = manifest_specs
            .iter()
            .map(|s| atlas_identity(s, catalog).name)
            .collect();
        entries.push(AtlasMenuEntry {
            label: format!(".vp.kdl に従う（{}）", names.join(", ")),
            value: None,
            kind: AtlasMenuEntryKind::RestoreManifest,
            checked: false,
            is_primary: false,
            make_primary_value: None,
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

/// Atlas 見出しの `Actions` ボタンの文言（未完了があれば件数を添える）。
#[must_use]
pub(crate) fn atlas_actions_label(open_count: Option<usize>) -> String {
    match open_count {
        Some(n) if n > 0 => format!("Actions · {n}"),
        _ => "Actions".to_string(),
    }
}

/// Atlas ポップオーバーの状態（data）。同時に開くのは 1 つ。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct AtlasPopoverState {
    /// 開いている Repo の path。
    open_repo: Option<String>,
    /// 「所属 Atlas を編集…」を開いている。
    editing: bool,
    /// ポップオーバーの外側を押して閉じた、その押下（Repo path と window 座標）。
    dismissed_by: Option<(String, (f32, f32))>,
    /// 次のクリックで開き直さない（自分のボタンを押して閉じた直後）。
    swallow_click: bool,
}

impl AtlasPopoverState {
    #[must_use]
    pub(crate) fn is_open(&self, repo_path: &str) -> bool {
        self.open_repo.as_deref() == Some(repo_path)
    }

    #[must_use]
    pub(crate) fn open_repo(&self) -> Option<&str> {
        self.open_repo.as_deref()
    }

    pub(crate) fn close(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn toggle_editing(&mut self) {
        self.editing = !self.editing;
    }

    /// 外側を押して閉じる。押した先が自分のボタンなら、同じ押下が続けて [`Self::press_button`] に届く。
    pub(crate) fn dismiss(&mut self, at: (f32, f32)) {
        let repo = self.open_repo.take();
        self.close();
        self.dismissed_by = repo.map(|r| (r, at));
    }

    /// Atlas ボタンを押した。直前に同じ押下で閉じていれば、離した時のクリックで開き直さない。
    pub(crate) fn press_button(&mut self, repo_path: &str, at: (f32, f32)) {
        self.swallow_click = self
            .dismissed_by
            .take()
            .is_some_and(|(repo, pos)| repo == repo_path && pos == at);
    }

    /// Atlas ボタンのクリック（押して離した）。
    pub(crate) fn click_button(&mut self, repo_path: &str) {
        if std::mem::take(&mut self.swallow_click) {
            return;
        }
        let was_open = self.is_open(repo_path);
        self.close();
        if !was_open {
            self.open_repo = Some(repo_path.to_string());
        }
    }
}

/// ポップオーバー下部の所属の編集（チェックボックス式の追加 / 解除・`主`・「主にする」）。
fn render_atlas_membership_editor(
    shell: &VpShell,
    repo_path: &str,
    local_atlas: Option<&str>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let badge = shell.repo_badge(repo_path);
    let catalog = &shell.ui.sidebar_state.activity.actions_atlases;
    let entries = atlas_menu_entries(local_atlas, &badge.creo_atlases, catalog);
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let text_fg = to_rgba(theme.text_primary);
    let sub_fg = to_rgba(theme.text_secondary);
    let muted_fg = to_rgba(theme.text_tertiary);

    let mut menu = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(logical_px(2.0));
    if entries.is_empty() {
        return menu
            .child(
                div()
                    .px(logical_px(8.0))
                    .py(logical_px(4.0))
                    .text_size(logical_px(10.0))
                    .text_color(muted_fg)
                    .child("Creo Memories 連携後に Atlas を選べます"),
            )
            .into_any_element();
    }
    let toggle_count = entries
        .iter()
        .filter(|e| e.kind == AtlasMenuEntryKind::Toggle)
        .count();
    let mut shown_footer_divider = false;
    for (idx, entry) in entries.into_iter().enumerate() {
        if entry.kind != AtlasMenuEntryKind::Toggle && !shown_footer_divider {
            shown_footer_divider = true;
            if toggle_count > 0 {
                menu = menu.child(
                    div()
                        .w_full()
                        .h(logical_px(1.0))
                        .my(logical_px(2.0))
                        .bg(to_rgba(theme.surface_border_subtle)),
                );
            }
        }
        let send = |value: Option<String>, target_repo: String| {
            move |shell: &mut VpShell,
                  _ev: &gpui::ClickEvent,
                  _win: &mut Window,
                  cx: &mut Context<VpShell>| {
                cx.stop_propagation();
                let ipc = build_set_atlas_ipc(&target_repo, value.as_deref());
                shell.send_sidebar_ipc(&ipc);
                cx.notify();
            }
        };

        let mut row = div()
            .id(SharedString::from(format!(
                "repo-atlas-entry-{repo_path}-{idx}"
            )))
            .role(Role::Button)
            .aria_label(SharedString::from(match entry.kind {
                AtlasMenuEntryKind::Toggle if entry.checked => {
                    format!("Remove from Atlas {}", entry.label)
                }
                AtlasMenuEntryKind::Toggle => format!("Add to Atlas {}", entry.label),
                _ => entry.label.clone(),
            }))
            .px(logical_px(6.0))
            .py(logical_px(3.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .flex()
            .items_center()
            .gap(logical_px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(send(entry.value.clone(), repo_path.to_string())));

        if entry.kind == AtlasMenuEntryKind::Toggle {
            // チェックボックス（単色 Phosphor の Check を枠の中に）
            let mut check = div()
                .flex_shrink_0()
                .w(logical_px(13.0))
                .h(logical_px(13.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .border_1()
                .border_color(to_rgba(if entry.checked {
                    theme.text_secondary
                } else {
                    theme.surface_border
                }))
                .flex()
                .items_center()
                .justify_center();
            if entry.checked {
                check = check.child(
                    CreoIcon::new(ATLAS_MENU_CHECK_ICON)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_primary)),
                );
            }
            row = row.child(check);
        }
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(if entry.kind == AtlasMenuEntryKind::Toggle {
                    text_fg
                } else {
                    sub_fg
                })
                .truncate()
                .child(SharedString::from(entry.label.clone())),
        );
        if entry.is_primary {
            row = row.child(
                div()
                    .flex_shrink_0()
                    .px(logical_px(4.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .text_size(logical_px(9.5))
                    .line_height(logical_px(13.0))
                    .text_color(muted_fg)
                    .child(ATLAS_PRIMARY_BADGE_LABEL),
            );
        }
        if let Some(primary_value) = entry.make_primary_value.clone() {
            let promote_hover_fg = to_rgba(theme.text_primary);
            row = row.child(
                div()
                    .id(SharedString::from(format!(
                        "repo-atlas-make-primary-{repo_path}-{idx}"
                    )))
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!(
                        "Make {} the primary Atlas",
                        entry.label
                    )))
                    .flex_shrink_0()
                    .px(logical_px(4.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .text_size(logical_px(9.5))
                    .line_height(logical_px(13.0))
                    .text_color(muted_fg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg).text_color(promote_hover_fg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(send(Some(primary_value), repo_path.to_string())))
                    .child(ATLAS_MAKE_PRIMARY_LABEL),
            );
        }
        menu = menu.child(row);
    }

    menu.into_any_element()
}

/// Atlas ボタンとポップオーバーの描画の入力（data）。
pub(crate) struct AtlasButtonOpts<'a> {
    pub(crate) repo_path: &'a str,
    /// `repos.kdl` のローカル設定（所属の編集の入力）。
    pub(crate) local_atlas: Option<&'a str>,
    pub(crate) groups: &'a [AtlasGroup],
    pub(crate) has_siblings: bool,
    /// この行が選択中（開いている間は自動で明るくなる）。
    pub(crate) selected: bool,
    /// 行の `group` 名（行にホバーしたらアイコンを明るくする）。
    pub(crate) hover_group: SharedString,
    pub(crate) sidebar_width: f32,
}

/// Repo 行の Atlas ボタン。押すと兄弟 Repo へのジャンプと `Actions`、所属の編集を浮かせて開く。
pub(crate) fn render_atlas_button(
    shell: &VpShell,
    opts: &AtlasButtonOpts<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let open = shell.lanes_panel.atlas_popover.is_open(opts.repo_path);
    let press_path = opts.repo_path.to_string();
    let click_path = opts.repo_path.to_string();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let button = div()
        .id(SharedString::from(format!(
            "lane-atlas-btn-{}",
            opts.repo_path
        )))
        .role(Role::Button)
        .aria_label("Open Atlas siblings")
        .w(logical_px(19.0))
        .h(logical_px(19.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .opacity(atlas_icon_rest_alpha(
            opts.has_siblings,
            opts.selected || open,
        ))
        .group_hover(opts.hover_group.clone(), |s| {
            s.opacity(ATLAS_ICON_LIT_ALPHA)
        })
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |shell, ev: &gpui::MouseDownEvent, _win, cx| {
                cx.stop_propagation();
                shell
                    .lanes_panel
                    .atlas_popover
                    .press_button(&press_path, point_key(ev.position));
            }),
        )
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            cx.stop_propagation();
            shell.lanes_panel.sub_menu.clear();
            shell.lanes_panel.atlas_popover.click_button(&click_path);
            cx.notify();
        }))
        .child(
            CreoIcon::new(ATLAS_JUMP_ICON)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_secondary)),
        );

    let mut wrap = div().flex_shrink_0().flex().items_start().child(button);
    if open {
        // 一覧の行の高さを変えないよう、行の外へ浮かせる。幅はサイドバーに収め、右端をボタンに揃える
        // （native の子 WebView はこの浮き要素より上に描かれるので、Center 側へはみ出させない）
        wrap = wrap.child(gpui::deferred(
            gpui::anchored()
                .anchor(gpui::Anchor::TopRight)
                .snap_to_window_with_margin(logical_px(8.0))
                .child(render_atlas_popover(shell, opts, cx)),
        ));
    }
    wrap.into_any_element()
}

fn point_key(p: gpui::Point<gpui::Pixels>) -> (f32, f32) {
    (p.x.as_f32(), p.y.as_f32())
}

fn render_atlas_popover(
    shell: &VpShell,
    opts: &AtlasButtonOpts<'_>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let muted_fg = to_rgba(theme.text_tertiary);
    let divider = || {
        div()
            .w_full()
            .h(logical_px(1.0))
            .flex_shrink_0()
            .my(logical_px(2.0))
            .bg(to_rgba(theme.surface_border_subtle))
    };
    let hint = |text: &'static str| {
        div()
            .px(logical_px(6.0))
            .py(logical_px(3.0))
            .text_size(logical_px(10.0))
            .text_color(muted_fg)
            .child(text)
    };

    let mut menu = div()
        .id("lane-atlas-popover")
        .occlude()
        .mt(logical_px(22.0))
        .w(logical_px((opts.sidebar_width - 40.0).clamp(160.0, 260.0)))
        .max_h(logical_px(360.0))
        .overflow_y_scroll()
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
        })
        .on_mouse_down_out(cx.listener(|shell, ev: &gpui::MouseDownEvent, _win, cx| {
            shell
                .lanes_panel
                .atlas_popover
                .dismiss(point_key(ev.position));
            cx.notify();
        }));

    let sections = atlas_jump_sections(opts.groups, opts.repo_path);
    if sections.is_empty() {
        let repo = opts.repo_path.to_string();
        menu = menu.child(render_popover_header(
            "Atlas 未設定".into(),
            "none",
            atlas_actions_label(None),
            move |shell, cx| open_for_repo(shell, &repo, cx),
            cx,
        ));
    }
    for (idx, section) in sections.iter().enumerate() {
        if idx > 0 {
            menu = menu.child(divider());
        }
        let count = open_actions_count_for_atlas_spec(shell, section.identity.atlas_id.as_deref());
        let identity = section.identity.clone();
        menu = menu.child(render_popover_header(
            format!("Atlas · {}", section.identity.name).into(),
            &section.identity.key,
            atlas_actions_label(count),
            move |shell, cx| open_for_atlas(shell, &identity, cx),
            cx,
        ));
        if section.siblings.is_empty() {
            menu = menu.child(hint("ほかの Repo はありません"));
        }
        for sibling in &section.siblings {
            menu = menu.child(render_sibling_row(
                shell,
                &section.identity.key,
                sibling,
                cx,
            ));
        }
    }

    let editing = shell.lanes_panel.atlas_popover.editing;
    let edit_hover = to_rgba(theme.surface_bg_emphasis);
    menu = menu.child(divider()).child(
        div()
            .id("lane-atlas-edit-toggle")
            .role(Role::Button)
            .aria_label("Edit Atlas membership")
            .flex_shrink_0()
            .px(logical_px(6.0))
            .py(logical_px(3.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .cursor_pointer()
            .hover(move |s| s.bg(edit_hover))
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                cx.stop_propagation();
                shell.lanes_panel.atlas_popover.toggle_editing();
                cx.notify();
            }))
            .child(
                CreoIcon::new(if editing {
                    CreoIconName::ChevronDown
                } else {
                    CreoIconName::ChevronRight
                })
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_tertiary)),
            )
            .child(
                div()
                    .text_size(logical_px(10.0))
                    .text_color(muted_fg)
                    .child("所属 Atlas を編集…"),
            ),
    );
    if editing {
        menu = menu.child(render_atlas_membership_editor(
            shell,
            opts.repo_path,
            opts.local_atlas,
            cx,
        ));
    }
    menu.into_any_element()
}

/// ポップオーバーの見出し（Atlas 名 + 右端の `Actions`）。
fn render_popover_header(
    title: SharedString,
    key: &str,
    actions_label: String,
    open_actions: impl Fn(&mut VpShell, &mut Context<VpShell>) + 'static,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let hover_fg = to_rgba(theme.text_primary);
    div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .pl(logical_px(6.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(4.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(10.0))
                .line_height(logical_px(14.0))
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(title),
        )
        .child(
            div()
                .id(SharedString::from(format!("lane-atlas-actions-{key}")))
                .role(Role::Button)
                .aria_label("Open Actions for this Atlas")
                .flex_shrink_0()
                .h(logical_px(19.0))
                .px(logical_px(5.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .flex()
                .items_center()
                .gap(logical_px(3.0))
                .cursor_pointer()
                .text_size(logical_px(10.0))
                .text_color(to_rgba(theme.text_secondary))
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    cx.stop_propagation();
                    shell.lanes_panel.atlas_popover.close();
                    open_actions(shell, cx);
                }))
                .child(
                    CreoIcon::new(atlas_header_actions_icon())
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_tertiary)),
                )
                .child(SharedString::from(actions_label)),
        )
        .into_any_element()
}

/// 兄弟 Repo の 1 行。稼働中はその lane へ飛び、`Paused` は起こしてから移る。
fn render_sibling_row(
    shell: &VpShell,
    atlas_key: &str,
    member: &AtlasMember,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let running = member.running;
    let path = member.repo.path.clone();
    let name = shell.repo_badge(&path).display_name(&member.repo.name);
    let uid = format!("{atlas_key}-{path}");
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let mut row = div()
        .id(SharedString::from(format!("lane-atlas-sibling-{uid}")))
        .role(Role::Button)
        .aria_label(SharedString::from(if running {
            format!("Go to {name}")
        } else {
            format!("Resume and focus {name}")
        }))
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .px(logical_px(6.0))
        .py(logical_px(3.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            cx.stop_propagation();
            shell.lanes_panel.atlas_popover.close();
            if running {
                jump_to_running_repo(shell, &path, cx);
            } else {
                resume_repo_and_focus(shell, path.clone(), cx);
            }
        }))
        .child(
            div().flex_shrink_0().child(
                PresenceDot::new(
                    SharedString::from(format!("lane-atlas-sibling-dot-{uid}")),
                    if running {
                        repo_presence(member.repo.state.as_deref())
                    } else {
                        PresenceState::Offline
                    },
                )
                .diameter(6.0),
            ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(if running {
                    theme.text_primary
                } else {
                    theme.text_tertiary
                }))
                .truncate()
                .child(SharedString::from(name)),
        );
    if !running {
        row = row.child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(10.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child("起動 ▶"),
        );
    }
    row.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atlas(id: &str, name: &str, path: &str, writable: bool) -> ActionAtlas {
        ActionAtlas {
            id: id.into(),
            name: name.into(),
            path: path.into(),
            writable,
            ..Default::default()
        }
    }

    fn catalog() -> Vec<ActionAtlas> {
        vec![
            atlas("atl-vp", "Vantage Point", "/products/vantage-point", true),
            atlas("atl-creo", "Creo", "/products/creo", false),
        ]
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// Repo path → 所属指定列（先頭 = Primary）。
    fn specs_of(pairs: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), strs(v)))
            .collect()
    }

    fn member(path: &str, running: bool) -> AtlasMember {
        AtlasMember {
            repo: RepoPaneState::new(path, path.rsplit('/').next().unwrap_or(path)),
            running,
        }
    }

    /// vp・plugins・hub（停止中）が Vantage Point、hub と creo が Creo、solo は 1 件だけの Atlas、bare は所属なし。
    fn sample_groups(order: &[&str]) -> Vec<AtlasGroup> {
        let repos = [
            member("/r/vp", true),
            member("/r/hub", false),
            member("/r/plugins", true),
            member("/r/creo", true),
            member("/r/solo", true),
            member("/r/bare", true),
        ];
        let specs = specs_of(&[
            ("/r/vp", &["vantage-point"]),
            ("/r/hub", &["atl-vp", "Creo"]),
            ("/r/plugins", &["Vantage Point"]),
            ("/r/creo", &["creo"]),
            ("/r/solo", &["Unknown"]),
        ]);
        promote_to_atlases(&repos, &specs, &catalog(), &strs(order))
    }

    fn paths<'a>(members: &[&'a AtlasMember]) -> Vec<&'a str> {
        members.iter().map(|m| m.repo.path.as_str()).collect()
    }

    #[test]
    fn repo_joins_every_atlas_it_belongs_to_across_spellings() {
        let groups = sample_groups(&[]);
        let shape: Vec<(&str, usize)> = groups
            .iter()
            .map(|g| (g.identity.key.as_str(), g.members.len()))
            .collect();
        assert_eq!(
            shape,
            [("atl-vp", 3), ("atl-creo", 2), ("spec:unknown", 1)],
            "ID・表示名・slug の違う書き方は同じ Atlas、hub は両方に入る"
        );
        // 同じ Atlas を別の書き方で重ねて書いても 1 回だけ
        assert_eq!(
            resolve_repo_atlases(&strs(&["vantage-point", "atl-vp", "Creo"]), &catalog())
                .iter()
                .map(|a| a.key.as_str())
                .collect::<Vec<_>>(),
            ["atl-vp", "atl-creo"]
        );
    }

    #[test]
    fn saved_atlas_order_decides_section_order_then_registration() {
        let keys: Vec<String> = sample_groups(&["spec:unknown", "atl-creo"])
            .into_iter()
            .map(|g| g.identity.key)
            .collect();
        assert_eq!(keys, ["spec:unknown", "atl-creo", "atl-vp"]);
    }

    #[test]
    fn jump_sections_list_running_siblings_first_then_paused_without_self() {
        let groups = sample_groups(&[]);
        let vp = atlas_jump_sections(&groups, "/r/vp");
        assert_eq!(vp.len(), 1);
        assert_eq!(vp[0].identity.name, "Vantage Point");
        assert_eq!(
            paths(&vp[0].siblings),
            ["/r/plugins", "/r/hub"],
            "登録順では hub が先でも、停止中は後ろ"
        );
        assert!(!vp[0].siblings[1].running);
        // 複数所属は Atlas ごとに見出しが出る
        let hub = atlas_jump_sections(&groups, "/r/hub");
        assert_eq!(hub.len(), 2);
        assert_eq!(paths(&hub[0].siblings), ["/r/vp", "/r/plugins"]);
        assert_eq!(paths(&hub[1].siblings), ["/r/creo"]);
        // 兄弟 0 件でも見出し（Actions への入口）は出る。所属なしは空
        let solo = atlas_jump_sections(&groups, "/r/solo");
        assert_eq!(solo.len(), 1);
        assert!(solo[0].siblings.is_empty());
        assert!(atlas_jump_sections(&groups, "/r/bare").is_empty());
    }

    #[test]
    fn atlas_icon_is_faint_with_siblings_and_hidden_without() {
        let groups = sample_groups(&[]);
        let with = repos_with_atlas_siblings(&groups);
        // 停止中の兄弟しか居なくても「兄弟あり」
        for path in ["/r/vp", "/r/hub", "/r/plugins", "/r/creo"] {
            assert!(with.contains(path), "{path}");
        }
        assert!(!with.contains("/r/solo") && !with.contains("/r/bare"));

        let faint = atlas_icon_rest_alpha(true, false);
        assert!(faint > 0.0 && faint < ATLAS_ICON_LIT_ALPHA);
        assert_eq!(atlas_icon_rest_alpha(false, false), 0.0);
        assert_eq!(atlas_icon_rest_alpha(true, true), ATLAS_ICON_LIT_ALPHA);
        assert_eq!(atlas_icon_rest_alpha(false, true), ATLAS_ICON_LIT_ALPHA);
    }

    #[test]
    fn popover_toggles_and_switches_between_repos() {
        let mut s = AtlasPopoverState::default();
        s.click_button("/r/vp");
        assert!(s.is_open("/r/vp"));
        s.toggle_editing();
        assert!(s.editing);
        s.click_button("/r/creo");
        assert_eq!(s.open_repo(), Some("/r/creo"));
        assert!(!s.editing, "別の Repo を開いたら編集は閉じた状態から");
        s.click_button("/r/creo");
        assert_eq!(s.open_repo(), None);
    }

    #[test]
    fn pressing_the_own_button_while_open_closes_instead_of_reopening() {
        let mut s = AtlasPopoverState::default();
        s.click_button("/r/vp");
        // 自分のボタンは「外側」でもある: 閉じる → 同じ押下がボタンに届く → 離してクリック
        s.dismiss((10.0, 20.0));
        s.press_button("/r/vp", (10.0, 20.0));
        s.click_button("/r/vp");
        assert_eq!(s.open_repo(), None);
        // その次のクリックでは開く
        s.press_button("/r/vp", (10.0, 20.0));
        s.click_button("/r/vp");
        assert!(s.is_open("/r/vp"));

        // 無関係な場所を押して閉じた後は、次の 1 クリックで開く
        s.dismiss((300.0, 400.0));
        s.press_button("/r/vp", (10.0, 20.0));
        s.click_button("/r/vp");
        assert!(s.is_open("/r/vp"));

        // 開いたまま別の Repo のボタンを押したら、そちらへ付け替わる
        s.dismiss((10.0, 60.0));
        s.press_button("/r/creo", (10.0, 60.0));
        s.click_button("/r/creo");
        assert!(s.is_open("/r/creo"));
    }

    #[test]
    fn effective_atlas_specs_prefer_local_then_manifest_and_honour_opt_out() {
        assert!(effective_atlas_specs(None, &[]).is_empty());
        assert_eq!(effective_atlas_specs(None, &strs(&[" vp "])), strs(&["vp"]));
        assert!(effective_atlas_specs(None, &strs(&["  "])).is_empty());
        assert_eq!(
            effective_atlas_specs(Some("creo"), &strs(&["vp", "plugins"])),
            strs(&["creo"]),
            "ローカルは .vp.kdl を完全に上書き（足し合わせない）"
        );
        assert!(
            effective_atlas_specs(Some(""), &strs(&["vp"])).is_empty(),
            "明示的な解除"
        );
        assert!(effective_atlas_specs(Some(" "), &[]).is_empty());
        assert_eq!(
            effective_atlas_specs(Some(" creo-memories , plugins,CREO-MEMORIES"), &[]),
            strs(&["creo-memories", "plugins"]),
            "カンマ区切りの複数所属、先頭 = Primary、重複除去"
        );
        assert_eq!(
            effective_atlas_specs(None, &strs(&["vp", "plugins", "VP"])),
            strs(&["vp", "plugins"])
        );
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

    #[test]
    fn atlas_identity_resolves_entid_spec_against_uuid_catalog() {
        let cat = vec![atlas(
            "01a26cfe-2493-7394-93e7-a2c6b976a7d8",
            "Field Club",
            "/field-club",
            true,
        )];
        let id = atlas_identity("atl_1ChxrBym7q9VjxrjgEgibR", &cat);
        assert_eq!(id.name, "Field Club");
        assert_eq!(id.key, "01a26cfe-2493-7394-93e7-a2c6b976a7d8");
        assert_eq!(
            resolve_repo_atlases(&strs(&["atl_1ChxrBym7q9VjxrjgEgibR", "Field Club"]), &cat)
                .into_iter()
                .map(|a| a.key)
                .collect::<Vec<_>>(),
            strs(&["01a26cfe-2493-7394-93e7-a2c6b976a7d8"])
        );
    }

    fn toggles(entries: &[AtlasMenuEntry]) -> Vec<(&str, bool, bool)> {
        entries
            .iter()
            .filter(|e| e.kind == AtlasMenuEntryKind::Toggle)
            .map(|e| (e.label.as_str(), e.checked, e.is_primary))
            .collect()
    }

    #[test]
    fn menu_for_unpromoted_repo_offers_unchecked_atlases_that_add_by_id() {
        let entries = atlas_menu_entries(None, &[], &catalog());
        assert_eq!(
            toggles(&entries),
            vec![("Vantage Point", false, false), ("Creo", false, false)]
        );
        assert_eq!(entries[0].value.as_deref(), Some("atl-vp"));
        assert_eq!(entries[1].value.as_deref(), Some("atl-creo"));
        assert!(
            entries.iter().all(|e| e.kind == AtlasMenuEntryKind::Toggle),
            "所属もローカル設定も無ければ「解除」「.vp.kdl に従う」は出さない"
        );
    }

    #[test]
    fn menu_checks_current_atlases_marks_primary_and_toggles_append_or_remove() {
        // ローカルで vp(Primary) + plugins(一覧外)
        let entries = atlas_menu_entries(Some("vantage-point,plugins"), &[], &catalog());
        assert_eq!(
            toggles(&entries),
            vec![
                ("Vantage Point", true, true),
                ("Creo", false, false),
                ("plugins", true, false),
            ],
            "Creo 一覧に無い所属も外せるよう後ろに出す"
        );
        // Primary を外すと plugins が繰り上がる
        assert_eq!(entries[0].value.as_deref(), Some("plugins"));
        assert_eq!(
            entries[0].make_primary_value, None,
            "Primary に「主にする」は無い"
        );
        // 未所属の Creo を足すと末尾（ID で）
        assert_eq!(
            entries[1].value.as_deref(),
            Some("vantage-point,plugins,atl-creo")
        );
        // Secondary の plugins: 外す / 主にする
        assert_eq!(entries[2].value.as_deref(), Some("vantage-point"));
        assert_eq!(
            entries[2].make_primary_value.as_deref(),
            Some("plugins,vantage-point")
        );
        let clear = entries
            .iter()
            .find(|e| e.kind == AtlasMenuEntryKind::ClearAll)
            .expect("所属があれば「すべて解除」");
        assert_eq!(
            clear.value, None,
            ".vp.kdl に所属が無ければローカル設定ごと消す"
        );
        assert!(
            entries
                .iter()
                .all(|e| e.kind != AtlasMenuEntryKind::RestoreManifest),
            ".vp.kdl に所属が無ければ「従う」は出さない"
        );
    }

    #[test]
    fn menu_removing_the_last_manifest_atlas_opts_out_explicitly() {
        // `.vp.kdl` 由来の単一所属を外す → "" で明示的に解除（属性を消すと .vp.kdl でまた昇格してしまう）
        let entries = atlas_menu_entries(None, &strs(&["vantage-point"]), &catalog());
        assert_eq!(entries[0].label, "Vantage Point");
        assert!(entries[0].checked && entries[0].is_primary);
        assert_eq!(entries[0].value.as_deref(), Some(""));
        let clear = entries
            .iter()
            .find(|e| e.kind == AtlasMenuEntryKind::ClearAll)
            .unwrap();
        assert_eq!(clear.value.as_deref(), Some(""));
        assert!(
            entries
                .iter()
                .all(|e| e.kind != AtlasMenuEntryKind::RestoreManifest),
            "ローカル設定が無ければ既に .vp.kdl に従っている"
        );
    }

    #[test]
    fn menu_offers_restore_when_local_setting_overrides_manifest() {
        let entries = atlas_menu_entries(Some(""), &strs(&["vantage-point", "creo"]), &catalog());
        assert_eq!(
            toggles(&entries),
            vec![("Vantage Point", false, false), ("Creo", false, false)]
        );
        let restore = entries.last().unwrap();
        assert_eq!(restore.kind, AtlasMenuEntryKind::RestoreManifest);
        assert_eq!(restore.value, None);
        assert!(restore.label.contains("Vantage Point") && restore.label.contains("Creo"));
        assert!(
            entries
                .iter()
                .all(|e| e.kind != AtlasMenuEntryKind::ClearAll),
            "所属が無ければ「すべて解除」は出さない"
        );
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
    fn actions_label_shows_open_count_only_when_positive() {
        assert_eq!(atlas_actions_label(None), "Actions");
        assert_eq!(atlas_actions_label(Some(0)), "Actions");
        assert_eq!(atlas_actions_label(Some(3)), "Actions · 3");
    }
}
