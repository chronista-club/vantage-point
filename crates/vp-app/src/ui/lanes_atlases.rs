//! Lanes サイドバーの `ATLASES` 層（design 97 §ATLASES）— calculation。
//!
//! 同じ Creo Atlas に属する兄弟 Repo を、稼働中（`PROCs`）・停止中（`PAUSED`）に関係なく 1 つの枠に束ねる。
//! 昇格の正本は 2 階層: VP ローカル（`repos.kdl` の `atlas` 属性、[`crate::pane::RepoPaneState::atlas`]）→
//! `<repo>/.vp.kdl` の `creo { atlas }`。ローカルが `""` なら `.vp.kdl` に Atlas があっても昇格しない。
//!
//! **Primary Atlas 配置 + 副 Atlas バッジ（Q2 = 案 1）**: 1 つの Repo が複数 Atlas に所属していても、
//! 配置するのは **Primary Atlas（先頭 1 つ）** の枠だけ（サイドバー全体で重複ゼロ）。
//! 残りの Atlas は `AtlasGroup::secondary_atlases` に保持し、行の副 Atlas バッジで補足する。
//! `expanded_atlas_key` 等の複数枠向け補助関数は既存互換・テストのため残す。
//!
//! 並びは空間記憶のために熱対流させない: `#1`–`#8` Pin を持つ Atlas グループを最小 Pin 番号昇順で
//! 先頭に並べ（同じ最小 Pin なら `atlas-order` → 登録順）、Pin を持たない Atlas グループはその下に
//! `vp-app.kdl` の `atlas-order` → 登録順で並ぶ。手動の `↑` / `↓` 並び替えは非 Pin グループ間のみ有効。
//! グループ内も Pin 済み Repo を Pin 番号順で先頭に並べ、残りは登録順。
//! 複数 Repo を持つグループは主 Repo と Sub レポに分かれ、Sub レポは既定折りたたみ
//! （`active` / `working` / `needs_you` がある場合は自動展開）。未分類枠 `"__unassigned__"` はフラット維持。

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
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
use super::devices_panel::PinSettings;
#[cfg(test)]
use super::lanes_panel::min_pin_slot_of_repo;
use super::lanes_panel::{LanesPartition, ProcessingRepoGroup, is_lane_needs_you, is_lane_working};
use crate::pane::{ActionAtlas, ActionItem, RepoPaneState, SidebarState};

/// `ATLASES` 層の見出しラベル。
pub(crate) const ATLASES_HEADER_LABEL: &str = "ATLASES";
/// Repo の Atlas 昇格 / 解除 `⋯` メニューに使う単色 Phosphor アイコン。
pub(crate) const ATLAS_MORE_MENU_ICON: CreoIconName = CreoIconName::DotsHorizontal;

/// `⋯` メニューで所属中の Atlas に付けるチェック（単色 Phosphor）。
pub(crate) const ATLAS_MENU_CHECK_ICON: CreoIconName = CreoIconName::Check;
/// `⋯` メニューで Primary の Atlas に添える控えめなバッジ。
pub(crate) const ATLAS_PRIMARY_BADGE_LABEL: &str = "主";
/// `⋯` メニューで Secondary を Primary に繰り上げる操作の文言。
pub(crate) const ATLAS_MAKE_PRIMARY_LABEL: &str = "主にする";
/// グループ見出しの並び替え（ホバー時だけ出す、単色 Phosphor）。
#[must_use]
pub(crate) const fn atlas_move_icon(dir: AtlasMoveDir) -> CreoIconName {
    match dir {
        AtlasMoveDir::Up => CreoIconName::ChevronUp,
        AtlasMoveDir::Down => CreoIconName::ChevronDown,
    }
}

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

/// Repo の実効の所属 Atlas 指定列（calculation、先頭 = Primary）。ローカル設定（`None` = 継承 / 空・空白だけ = 解除 /
/// それ以外 = カンマ区切りで完全上書き）を先に見て、継承なら `.vp.kdl` の `creo { atlas }` 列を使う。
#[must_use]
pub(crate) fn effective_atlas_specs(local: Option<&str>, manifest: &[String]) -> Vec<String> {
    match local {
        Some(raw) => vp_paths::atlas_list::parse_atlas_list(raw),
        None => vp_paths::atlas_list::normalize_atlas_list(manifest),
    }
}

/// Repo の所属 Atlas の鍵列（calculation、先頭 = Primary）。ID・表示名・slug の違う書き方で同じ Atlas を
/// 重ねて書いていても 1 つにする。
#[cfg(test)]
#[must_use]
pub(crate) fn atlas_keys_of(specs: &[String], catalog: &[ActionAtlas]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for spec in specs {
        let key = atlas_identity(spec, catalog).key;
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// 複数枠に居る Repo の Selected カードを開く枠の鍵（calculation）。
///
/// 最後にクリックした枠（`clicked_key`、その枠でクリックした Repo `clicked_repo`）がこの Repo の所属なら
/// その枠、それ以外（`⌘K`・ピン・外部からの選択、別の Repo をクリックした記録）は Primary の枠。
#[cfg(test)]
#[must_use]
pub(crate) fn expanded_atlas_key<'a>(
    repo_path: &str,
    repo_keys: &'a [String],
    clicked_key: Option<&str>,
    clicked_repo: Option<&str>,
) -> Option<&'a str> {
    if clicked_repo == Some(repo_path)
        && let Some(hit) = repo_keys.iter().find(|k| Some(k.as_str()) == clicked_key)
    {
        return Some(hit.as_str());
    }
    repo_keys.first().map(String::as_str)
}

/// `⋯` メニュー・行の状態の鍵を枠ごとに分ける（calculation）。同じ Repo が複数の Atlas 枠と `PROCs` に出ても
/// 開閉が混線しないよう、`scope`（Atlas 枠なら Atlas 鍵、それ以外は区画名）と Repo path を組にする。
#[must_use]
pub(crate) fn atlas_scope_key(scope: &str, repo_path: &str) -> String {
    format!("{scope}\u{1f}{repo_path}")
}

/// Atlas 枠の中で描く Repo の要素 ID 接頭辞（calculation）。同じ Repo が複数の枠に出ても GPUI の `ElementId` が
/// 衝突しないよう、Atlas 鍵で区切る。
#[must_use]
pub(crate) fn atlas_member_id_scope(atlas_key: &str) -> String {
    format!("atlas-{atlas_key}")
}

/// Atlas 枠の中に描く Repo の `⋯` メニューの鍵（calculation）。描画側は `RowScope::menu_key` に
/// [`atlas_member_id_scope`] を区画として渡して同じ文字列を組み立てる。高さの署名（[`atlas_layout_signature`]）は
/// これで見る（両者の一致はテストで固定）。
#[must_use]
pub(crate) fn atlas_frame_menu_key(atlas_key: &str, repo_path: &str) -> String {
    atlas_scope_key(&atlas_member_id_scope(atlas_key), repo_path)
}

/// Secondary 枠に並ぶ Repo の右に添える主所属ヒント（calculation）。この枠が Primary なら `None`。
#[cfg(test)]
#[must_use]
pub(crate) fn primary_atlas_hint(
    group_key: &str,
    repo_specs: &[String],
    catalog: &[ActionAtlas],
) -> Option<String> {
    let primary = atlas_identity(repo_specs.first()?, catalog);
    (primary.key != group_key).then_some(primary.name)
}

/// 1 つの Repo の実効 Atlas 所属（Q2 = 案 1: 配置は `primary` のみ、`secondary` はバッジで補足）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoAtlasMembership {
    pub(crate) primary: AtlasIdentity,
    pub(crate) secondary: Vec<AtlasIdentity>,
}

/// Repo の Atlas 指定列を解決し、先頭を `primary`、重複を除いた残りを `secondary` として返す（calculation）。
#[must_use]
pub(crate) fn resolve_repo_atlases(
    specs: &[String],
    catalog: &[ActionAtlas],
) -> Option<RepoAtlasMembership> {
    let mut seen: Vec<AtlasIdentity> = Vec::new();
    for spec in specs {
        let identity = atlas_identity(spec, catalog);
        if !seen.iter().any(|existing| existing.key == identity.key) {
            seen.push(identity);
        }
    }
    if seen.is_empty() {
        return None;
    }
    let primary = seen.remove(0);
    Some(RepoAtlasMembership {
        primary,
        secondary: seen,
    })
}

/// `PINNED · #1–#8` 行向けの Atlas バッジ文言（例: `"Vantage Point"` / `"Vantage Point +1"`）。
#[must_use]
pub(crate) fn format_repo_atlas_badge(membership: &RepoAtlasMembership) -> String {
    if membership.secondary.is_empty() {
        membership.primary.name.clone()
    } else {
        format!(
            "{} +{}",
            membership.primary.name,
            membership.secondary.len()
        )
    }
}

/// `OTHERS` の Primary Atlas 枠内で副 Atlas を控えめに示すバッジ文言（0 件なら `None`）。
/// 例: `"+plugins"` / `"+plugins +1"`。
#[must_use]
pub(crate) fn format_secondary_atlas_badge(secondaries: &[AtlasIdentity]) -> Option<String> {
    let first = secondaries.first()?;
    if secondaries.len() == 1 {
        Some(format!("+{}", first.name))
    } else {
        Some(format!("+{} +{}", first.name, secondaries.len() - 1))
    }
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
    /// 各メンバー Repo path → 副 Atlas 一覧（Q2 = 案 1: 配置は primary 1 つ、副はバッジで補足）。
    pub(crate) secondary_atlases: HashMap<String, Vec<AtlasIdentity>>,
}

impl AtlasGroup {
    /// 指定 Repo の副 Atlas 一覧（なければ空スライス）。
    #[must_use]
    pub(crate) fn secondary_atlases_of(&self, repo_path: &str) -> &[AtlasIdentity] {
        self.secondary_atlases
            .get(repo_path)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

/// 3 層の投影（[`super::lanes_panel::partition_repos_and_lanes`]）から、昇格した Repo を `PROCs` / `PAUSED` から
/// 抜いて **Primary Atlas（先頭 1 つ）** のグループへ移す（calculation、Q2 = 案 1）。
/// 複数 Atlas に所属している Repo でも配置は primary の 1 枠のみで、残りは `group.secondary_atlases` に保持する。
/// Selected カードの Repo（`focus`）はそのまま — 描く場所が変わるだけ。
///
/// - `registration_order`: Repo の登録順（[`super::lanes_panel::ordered_repos`] の path 列）。位置固定の基準
/// - `specs`: Repo path → 実効の所属 Atlas 指定列（[`effective_atlas_specs`] が空でない Repo だけ）
/// - `atlas_order`: グループの並び（`vp-app.kdl` の `atlas-order`、Atlas 鍵 → 登録順）。
///   `OTHERS` 側は生 `pins` に依存せず、ピン済み lane は `filter_pinned_from_atlases` で除外される（Q1 = 案 A）。
#[must_use]
pub(crate) fn promote_to_atlases(
    mut partition: LanesPartition,
    registration_order: &[String],
    specs: &HashMap<String, Vec<String>>,
    catalog: &[ActionAtlas],
    atlas_order: &[String],
    _pins: &PinSettings,
) -> (LanesPartition, Vec<AtlasGroup>) {
    let promoted = |path: &str| specs.get(path).is_some_and(|v| !v.is_empty());
    if !specs.values().any(|v| !v.is_empty()) {
        return (partition, Vec::new());
    }
    let mut running: HashMap<String, ProcessingRepoGroup> = HashMap::new();
    partition.processing.retain(|g| {
        if promoted(&g.repo.path) {
            running.insert(g.repo.path.clone(), g.clone());
            false
        } else {
            true
        }
    });
    let mut paused: HashMap<String, RepoPaneState> = HashMap::new();
    partition.paused_repos.retain(|r| {
        if promoted(&r.path) {
            paused.insert(r.path.clone(), r.clone());
            false
        } else {
            true
        }
    });

    let mut groups: Vec<AtlasGroup> = Vec::new();
    for path in registration_order {
        let Some(repo_specs) = specs.get(path) else {
            continue;
        };
        let Some(membership) = resolve_repo_atlases(repo_specs, catalog) else {
            continue;
        };
        let member = if let Some(g) = running.remove(path) {
            AtlasMember::Running(g)
        } else if let Some(r) = paused.remove(path) {
            AtlasMember::Paused(r)
        } else {
            continue;
        };
        let primary_id = membership.primary;
        let secondaries = membership.secondary;
        match groups.iter_mut().find(|g| g.identity.key == primary_id.key) {
            Some(group) => {
                group.members.push(member);
                if !secondaries.is_empty() {
                    group.secondary_atlases.insert(path.clone(), secondaries);
                }
            }
            None => {
                let mut secondary_atlases = HashMap::new();
                if !secondaries.is_empty() {
                    secondary_atlases.insert(path.clone(), secondaries);
                }
                groups.push(AtlasGroup {
                    identity: primary_id,
                    members: vec![member],
                    secondary_atlases,
                });
            }
        }
    }
    sort_atlas_groups(&mut groups, atlas_order);
    (partition, groups)
}

/// `#1–#8` にピン留めされた `(repo_path, lane_key)` を Atlas グループから lane 単位で除外する（Q1 = 案 A, Q3 = 案 1）。
/// 稼働中 Repo の全 lane が除外されたらその Repo を外し、メンバーが 0 件になった Atlas 枠は非表示にする。
#[must_use]
pub(crate) fn filter_pinned_from_atlases(
    groups: Vec<AtlasGroup>,
    pinned: &HashSet<(String, String)>,
) -> Vec<AtlasGroup> {
    if pinned.is_empty() {
        return groups;
    }
    groups
        .into_iter()
        .filter_map(|mut group| {
            let mut surviving = Vec::with_capacity(group.members.len());
            for member in group.members {
                match member {
                    AtlasMember::Paused(r) => surviving.push(AtlasMember::Paused(r)),
                    AtlasMember::Running(mut pg) => {
                        let repo_path = pg.repo.path.clone();
                        pg.rows.retain(|row| {
                            row.lane.as_ref().is_none_or(|lane| {
                                !pinned.contains(&(repo_path.clone(), lane.address.key()))
                            })
                        });
                        if !pg.rows.is_empty() {
                            surviving.push(AtlasMember::Running(pg));
                        }
                    }
                }
            }
            if surviving.is_empty() {
                return None;
            }
            let alive_paths: HashSet<String> =
                surviving.iter().map(|m| m.repo().path.clone()).collect();
            group
                .secondary_atlases
                .retain(|path, _| alive_paths.contains(path));
            group.members = surviving;
            Some(group)
        })
        .collect()
}

/// Atlas グループ内の Repo が持つ最小の Pin 番号（`1..=8`）。テスト互換ヘルパー。
#[cfg(test)]
#[must_use]
pub(crate) fn min_pin_number_of_atlas_group(
    group: &AtlasGroup,
    pins: &PinSettings,
) -> Option<usize> {
    group
        .members
        .iter()
        .filter_map(|m| min_pin_slot_of_repo(pins, &m.repo().path))
        .min()
}

/// `OTHERS` の Atlas グループを `atlas_order` 順（未掲載は登録順の安定ソート）へ並べる。
/// Q1 = 案 A によりピン済み lane は `PINNED` へ抜けるため、生 `pins` で順序をロックしない。
fn sort_atlas_groups(groups: &mut [AtlasGroup], atlas_order: &[String]) {
    let order_pos = |key: &str| {
        atlas_order
            .iter()
            .position(|k| k == key)
            .unwrap_or(usize::MAX)
    };
    groups.sort_by_key(|g| order_pos(&g.identity.key));
}

/// 手動 `↑` / `↓` 並び替えの対象になる `OTHERS` の全 Atlas グループの鍵列（表示順）。
/// Q1 = 案 A によりピン済み lane は上段 `PINNED` へ抜けるため、生 `pins` によるロックは行わない。
#[must_use]
pub(crate) fn unpinned_atlas_keys(groups: &[AtlasGroup]) -> Vec<String> {
    groups.iter().map(|g| g.identity.key.clone()).collect()
}

/// Sub レポの自動折りたたみを適用しない未分類 / Atlas なし枠か。
#[must_use]
pub(crate) fn is_unassigned_atlas_key(key: &str) -> bool {
    let trimmed = key.trim();
    trimmed.is_empty()
        || trimmed == "__unassigned__"
        || trimmed.eq_ignore_ascii_case("spec:__unassigned__")
}

/// 名前一致用の正規化（英数字のみ小文字化）。`"Vantage Point"` と `"vantage-point"` を同じ扱いにする。
fn normalize_atlas_match_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Atlas グループ内の Repo を「主 Repo」と「Sub レポ」に分けた結果。
#[derive(Debug, Clone)]
pub(crate) struct AtlasGroupRepoPartition<'a> {
    pub(crate) primary: Vec<&'a AtlasMember>,
    pub(crate) sub: Vec<&'a AtlasMember>,
}

/// 同一 Atlas グループ内の Repo を「主 Repo（Primary）」と「Sub レポ（Sub）」に分類する（calculation）。
///
/// 1. グループ内に Repo が 1 件のみ → そのまま主 Repo（Sub なし）。
/// 2. 未分類グループ `"__unassigned__"` や Atlas なし枠 → 折りたたまず全件を主 Repo。
/// 3. Atlas 名（または表示名）に一致する Repo（なければ先頭 1 件）を主 Repo、残りを Sub レポ。
///    Q1 = 案 A により `OTHERS` の Repo は生 `pins` に依存せず安定分類する。
#[must_use]
pub(crate) fn partition_atlas_group_repos<'a>(
    group: &'a AtlasGroup,
) -> AtlasGroupRepoPartition<'a> {
    if group.members.len() <= 1 || is_unassigned_atlas_key(&group.identity.key) {
        return AtlasGroupRepoPartition {
            primary: group.members.iter().collect(),
            sub: Vec::new(),
        };
    }

    let atlas_norm = normalize_atlas_match_name(&group.identity.name);
    let primary_idx = if atlas_norm.is_empty() {
        0
    } else {
        group
            .members
            .iter()
            .position(|m| normalize_atlas_match_name(&m.repo().name) == atlas_norm)
            .unwrap_or(0)
    };
    let mut primary = Vec::with_capacity(1);
    let mut sub = Vec::with_capacity(group.members.len().saturating_sub(1));
    for (idx, member) in group.members.iter().enumerate() {
        if idx == primary_idx {
            primary.push(member);
        } else {
            sub.push(member);
        }
    }
    AtlasGroupRepoPartition { primary, sub }
}

/// Sub レポ折りたたみ領域を展開すべきか（calculation）。
/// 手動展開に加えて、`active`（選択中）/ `working` / `needs_you` のいずれかが Sub レポにあれば
/// 見落とし防止のため自動展開する。
#[must_use]
pub(crate) const fn should_expand_sub_repos(
    manually_expanded: bool,
    sub_has_active: bool,
    sub_has_working: bool,
    sub_has_needs_you: bool,
) -> bool {
    manually_expanded || sub_has_active || sub_has_working || sub_has_needs_you
}

/// 展開状態の Atlas グループについて、主 Repo / Sub レポの分類と実効の展開状態をまとめた計算結果。
/// `render_atlas_group_card` と `atlas_layout_signature` が同じ計算結果を共有する。
#[derive(Debug, Clone)]
pub(crate) struct AtlasGroupDisplayState<'a> {
    pub(crate) primary: Vec<&'a AtlasMember>,
    pub(crate) sub: Vec<&'a AtlasMember>,
    pub(crate) auto_expanded: bool,
    pub(crate) sub_expanded: bool,
}

#[must_use]
pub(crate) fn resolve_atlas_group_display<'a>(
    group: &'a AtlasGroup,
    selected_repo_path: Option<&str>,
    expands_here: bool,
    manually_expanded: bool,
    sidebar_state: &SidebarState,
    wire_unread_counts: &HashMap<String, usize>,
) -> AtlasGroupDisplayState<'a> {
    let partitioned = partition_atlas_group_repos(group);
    let sub_has_active = partitioned
        .sub
        .iter()
        .any(|m| expands_here && selected_repo_path == Some(m.repo().path.as_str()));
    let sub_has_working = partitioned.sub.iter().any(|m| match m {
        AtlasMember::Running(pg) => pg
            .rows
            .iter()
            .filter_map(|r| r.lane.as_ref())
            .any(is_lane_working),
        AtlasMember::Paused(_) => false,
    });
    let sub_has_needs_you = partitioned.sub.iter().any(|m| match m {
        AtlasMember::Running(pg) => pg
            .rows
            .iter()
            .filter_map(|r| r.lane.as_ref())
            .any(|l| is_lane_needs_you(sidebar_state, wire_unread_counts, l)),
        AtlasMember::Paused(_) => false,
    });
    let auto_expanded = sub_has_active || sub_has_working || sub_has_needs_you;
    let sub_expanded = should_expand_sub_repos(
        manually_expanded,
        sub_has_active,
        sub_has_working,
        sub_has_needs_you,
    );
    AtlasGroupDisplayState {
        primary: partitioned.primary,
        sub: partitioned.sub,
        auto_expanded,
        sub_expanded,
    }
}

/// グループの並び替えの向き。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AtlasMoveDir {
    Up,
    Down,
}

/// 見出しの `↑` / `↓` を押せるか（calculation）。先頭は上へ、末尾は下へ動かせない。
#[must_use]
pub(crate) fn atlas_move_enabled(displayed: &[String], key: &str, dir: AtlasMoveDir) -> bool {
    let Some(idx) = displayed.iter().position(|k| k == key) else {
        return false;
    };
    match dir {
        AtlasMoveDir::Up => idx > 0,
        AtlasMoveDir::Down => idx + 1 < displayed.len(),
    }
}

/// グループを 1 つ上 / 下へ動かした後の `atlas-order`（calculation）。動かせなければ `None`。
///
/// 今の表示順（`displayed`）で隣と入れ替えたうえで、一時的に 0 件非表示になっている保存済みの鍵
/// （`saved` にあって `displayed` に無い鍵）は元の相対位置（アンカー）を保持する。
#[must_use]
pub(crate) fn moved_atlas_order(
    displayed: &[String],
    saved: &[String],
    key: &str,
    dir: AtlasMoveDir,
) -> Option<Vec<String>> {
    if !atlas_move_enabled(displayed, key, dir) {
        return None;
    }
    let idx = displayed.iter().position(|k| k == key)?;
    let mut next_displayed = displayed.to_vec();
    match dir {
        AtlasMoveDir::Up => next_displayed.swap(idx, idx - 1),
        AtlasMoveDir::Down => next_displayed.swap(idx, idx + 1),
    }
    if saved.is_empty() {
        return Some(next_displayed);
    }
    let visible_set: HashSet<&str> = displayed.iter().map(String::as_str).collect();
    let mut disp_iter = next_displayed.into_iter();
    let mut merged: Vec<String> = Vec::with_capacity(saved.len().max(displayed.len()));
    for k in saved {
        if visible_set.contains(k.as_str()) {
            if let Some(next_k) = disp_iter.next() {
                merged.push(next_k);
            }
        } else if !merged.contains(k) {
            merged.push(k.clone());
        }
    }
    merged.extend(disp_iter);
    Some(merged)
}

/// 折りたたんだグループでも、Selected カードの Repo だけは見せる（今いる lane を見失わない）。
/// 複数枠に居る Repo は、Selected を開く枠（`expanded_key`）でだけ見せる（二重に見せない）。
#[must_use]
pub(crate) fn visible_atlas_members<'a>(
    group: &'a AtlasGroup,
    collapsed: bool,
    selected_repo_path: Option<&str>,
    expanded_key: Option<&str>,
) -> Vec<&'a AtlasMember> {
    group
        .members
        .iter()
        .filter(|m| {
            !collapsed
                || (selected_repo_path == Some(m.repo().path.as_str())
                    && expanded_key == Some(group.identity.key.as_str()))
        })
        .collect()
}

/// Repo の `⋯` メニューの 1 項目（calculation の結果）。`value` は押したときに `repo:set_atlas` の `atlas` に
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
    /// すべての所属を外して `PROCs` へ戻す。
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

/// Repo の `⋯` メニューに並べる項目（calculation）。
///
/// 1. Creo の各 Atlas をチェックボックス式に（所属中はチェック、Primary には `主`、Secondary には「主にする」）。
///    足すときは実効の列の末尾に Atlas ID（表示名の変更に強い）を足し、外すときはその Atlas に当たる指定を除く。
///    Creo 一覧に無い指定で所属している分も、外せるよう後ろに並べる
/// 2. 所属があれば「すべて解除（`PROCs` へ戻す）」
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
            label: "すべて解除（PROCs へ戻す）".to_string(),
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
    /// `⋯` の Atlas メニューを開いている枠と Repo（[`atlas_scope_key`]、同時に 1 つ）。
    pub(crate) menu_repo: Option<String>,
    /// 最後に Repo をクリックした Atlas 枠の鍵（テスト互換・複数枠時代）。
    #[cfg(test)]
    pub(crate) selected_atlas_key: Option<String>,
    /// `selected_atlas_key` の枠でクリックした Repo の path（テスト互換・複数枠時代）。
    #[cfg(test)]
    pub(crate) selected_atlas_repo: Option<String>,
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

    /// `scope_key` は [`atlas_scope_key`]。
    pub(crate) fn toggle_menu(&mut self, scope_key: &str) {
        if self.menu_repo.as_deref() == Some(scope_key) {
            self.menu_repo = None;
        } else {
            self.menu_repo = Some(scope_key.to_string());
        }
    }

    #[must_use]
    pub(crate) fn is_menu_open(&self, scope_key: &str) -> bool {
        self.menu_repo.as_deref() == Some(scope_key)
    }

    /// Atlas 枠の中で Repo をクリックした（その枠で Selected を開く）。枠外からの選択は [`Self::forget_frame_click`]。
    #[cfg(test)]
    pub(crate) fn remember_frame_click(&mut self, atlas_key: &str, repo_path: &str) {
        self.selected_atlas_key = Some(atlas_key.to_string());
        self.selected_atlas_repo = Some(repo_path.to_string());
    }

    /// 枠外（`PROCs`・`PAUSED`・`⌘K`・ピン）から別の Repo を選んだ（Selected は Primary 枠で開く）。
    #[cfg(test)]
    pub(crate) fn forget_frame_click(&mut self) {
        self.selected_atlas_key = None;
        self.selected_atlas_repo = None;
    }

    /// `repo_path`（所属鍵 `repo_keys`）の Selected を開く枠の鍵（[`expanded_atlas_key`]）。
    #[cfg(test)]
    #[must_use]
    pub(crate) fn expanded_key_for<'a>(
        &self,
        repo_path: &str,
        repo_keys: &'a [String],
    ) -> Option<&'a str> {
        expanded_atlas_key(
            repo_path,
            repo_keys,
            self.selected_atlas_key.as_deref(),
            self.selected_atlas_repo.as_deref(),
        )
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

/// `home_keys`: Repo path → その Repo を見せに行く枠の鍵（Selected を開く枠、ふだんは Primary）。
/// `prefix_len`: `ATLASES` より前に並ぶ子要素数（`PINNED · #1–#8` 見出し・各行 + `OTHERS` 見出し）。
#[must_use]
pub(crate) fn compute_shared_scroll_layout_with_prefix(
    prefix_len: usize,
    atlas_groups: &[AtlasGroup],
    home_keys: &HashMap<String, String>,
) -> SharedScrollLayout {
    if atlas_groups.is_empty() {
        // prefix + PROCs 見出し、その次から PROCs の各 Repo
        return SharedScrollLayout {
            processings_base_idx: prefix_len + 1,
            atlas_item_by_repo: HashMap::new(),
        };
    }
    // prefix + ATLASES 見出し、+1..=N: 各 AtlasGroup、+N+1: PROCs 見出し、+N+2..: PROCs の各 Repo
    let mut atlas_item_by_repo: HashMap<String, usize> = HashMap::new();
    for (idx, group) in atlas_groups.iter().enumerate() {
        let item_idx = prefix_len + 1 + idx;
        for member in &group.members {
            let path = member.repo().path.clone();
            let is_home = home_keys.get(&path) == Some(&group.identity.key);
            if is_home {
                atlas_item_by_repo.insert(path, item_idx);
            } else {
                atlas_item_by_repo.entry(path).or_insert(item_idx);
            }
        }
    }
    SharedScrollLayout {
        processings_base_idx: prefix_len + 2 + atlas_groups.len(),
        atlas_item_by_repo,
    }
}

/// `home_keys`: Repo path → その Repo を見せに行く枠の鍵（Selected を開く枠、ふだんは Primary）。複数枠に居る Repo の
/// 視界外 reveal は、その枠へスクロールする。
#[cfg(test)]
#[must_use]
pub(crate) fn compute_shared_scroll_layout(
    atlas_groups: &[AtlasGroup],
    home_keys: &HashMap<String, String>,
) -> SharedScrollLayout {
    compute_shared_scroll_layout_with_prefix(0, atlas_groups, home_keys)
}

/// `ATLASES` ブロックの縦寸に影響する状態の署名（calculation）。
/// 前フレームと署名が異なるときは、下流 `PROCs` の開始 Y 座標自体が動くためその 1 コマだけ FLIP グライドを抑止する。
/// `expanded_key` は Selected の Repo のカードを開く枠（[`expanded_atlas_key`]）。
pub(crate) struct AtlasLayoutSignatureInputs<'a> {
    pub(crate) atlas_groups: &'a [AtlasGroup],
    pub(crate) view: &'a AtlasesViewState,
    pub(crate) selected_repo_path: Option<&'a str>,
    pub(crate) expanded_key: Option<&'a str>,
    pub(crate) open_drawer_item_count: usize,
    pub(crate) expanded_sub_repos: &'a std::collections::HashSet<String>,
    pub(crate) sidebar_state: &'a SidebarState,
    pub(crate) wire_unread_counts: &'a HashMap<String, usize>,
}

#[must_use]
pub(crate) fn atlas_layout_signature(inputs: &AtlasLayoutSignatureInputs<'_>) -> u64 {
    let mut hasher = DefaultHasher::new();
    inputs.atlas_groups.len().hash(&mut hasher);
    for group in inputs.atlas_groups {
        let key = group.identity.key.as_str();
        key.hash(&mut hasher);
        let collapsed = inputs.view.is_collapsed(key);
        collapsed.hash(&mut hasher);
        let drawer_open = inputs.view.is_actions_open(key);
        drawer_open.hash(&mut hasher);
        if drawer_open {
            inputs.open_drawer_item_count.hash(&mut hasher);
        }
        let hash_member = |member: &AtlasMember, h: &mut DefaultHasher| {
            let path = member.repo().path.as_str();
            path.hash(h);
            member.is_running().hash(h);
            let is_selected_here =
                inputs.selected_repo_path == Some(path) && inputs.expanded_key == Some(key);
            is_selected_here.hash(h);
            if let AtlasMember::Running(pg) = member {
                let view_selected = if is_selected_here {
                    inputs.selected_repo_path
                } else {
                    None
                };
                let view_tag = match super::lanes_panel::processings_group_view(pg, view_selected) {
                    super::lanes_panel::ProcessingGroupView::Selected => 0u8,
                    super::lanes_panel::ProcessingGroupView::RootOnly(_) => 1u8,
                    super::lanes_panel::ProcessingGroupView::AllRows => 2u8,
                };
                view_tag.hash(h);
                pg.rows.len().hash(h);
            }
            inputs
                .view
                .is_menu_open(&atlas_frame_menu_key(key, path))
                .hash(h);
        };
        if collapsed {
            let visible =
                visible_atlas_members(group, true, inputs.selected_repo_path, inputs.expanded_key);
            visible.len().hash(&mut hasher);
            for member in visible {
                hash_member(member, &mut hasher);
            }
        } else {
            let display = resolve_atlas_group_display(
                group,
                inputs.selected_repo_path,
                inputs.expanded_key == Some(key),
                inputs.expanded_sub_repos.contains(key),
                inputs.sidebar_state,
                inputs.wire_unread_counts,
            );
            display.primary.len().hash(&mut hasher);
            display.sub.len().hash(&mut hasher);
            display.sub_expanded.hash(&mut hasher);
            display.auto_expanded.hash(&mut hasher);
            for member in &display.primary {
                hash_member(member, &mut hasher);
            }
            if display.sub_expanded {
                for member in &display.sub {
                    hash_member(member, &mut hasher);
                }
            }
        }
    }
    hasher.finish()
}

/// Atlas グループ見出しの `↑` / `↓`（action）。今の表示順から次の `atlas-order` を計算し、`vp-app.kdl` へ即時保存する。
pub(crate) fn move_atlas_group(
    shell: &mut VpShell,
    displayed: &[String],
    key: &str,
    dir: AtlasMoveDir,
    cx: &mut Context<VpShell>,
) {
    let Some(next) = moved_atlas_order(displayed, &shell.ui.settings.atlas_order, key, dir) else {
        return;
    };
    shell.ui.settings.atlas_order = next;
    if let Err(err) = shell.ui.settings.save() {
        tracing::warn!(error = %err, "failed to save atlas_order to vp-app.kdl");
        shell.ui.last_error = Some(format!("Atlas の並びの保存に失敗しました: {err}"));
    }
    cx.notify();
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

/// Repo の `⋯` から開く Atlas 所属メニュー（チェックボックス式の追加 / 解除・`主` バッジ・「主にする」、ゴミ箱アイコン 0 個）。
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
    let entries = atlas_menu_entries(local_atlas, &badge.creo_atlases, catalog);
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let text_fg = to_rgba(theme.text_primary);
    let sub_fg = to_rgba(theme.text_secondary);
    let muted_fg = to_rgba(theme.text_tertiary);

    let mut menu = div()
        .id(SharedString::from(format!("repo-atlas-menu-{uid}")))
        .occlude()
        .min_w(logical_px(172.0))
        .max_w(logical_px(240.0))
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

    let toggle_count = entries
        .iter()
        .filter(|e| e.kind == AtlasMenuEntryKind::Toggle)
        .count();
    if toggle_count > 0 {
        menu = menu.child(
            div()
                .px(logical_px(8.0))
                .pt(logical_px(2.0))
                .pb(logical_px(1.0))
                .text_size(logical_px(9.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(muted_fg)
                .child("所属する Atlas"),
        );
    }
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
                shell.lanes_panel.atlases.menu_repo = None;
                shell
                    .lanes_panel
                    .spatial
                    .borrow_mut()
                    .refresh_processings_order();
                let ipc = build_set_atlas_ipc(&target_repo, value.as_deref());
                shell.send_sidebar_ipc(&ipc);
                cx.notify();
            }
        };

        let mut row = div()
            .id(SharedString::from(format!("repo-atlas-entry-{uid}-{idx}")))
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
                        "repo-atlas-make-primary-{uid}-{idx}"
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

    fn empty_pins() -> PinSettings {
        PinSettings {
            slots: vec![None; crate::ui::devices_panel::PIN_SLOT_COUNT],
            colors: vec![
                "#3b82f6".into(),
                "#10b981".into(),
                "#f59e0b".into(),
                "#ec4899".into(),
                "#8b5cf6".into(),
                "#06b6d4".into(),
                "#f97316".into(),
                "#84cc16".into(),
            ],
            dim_gain: 0.25,
        }
    }

    fn pins_of(entries: &[(usize, &str, &str)]) -> PinSettings {
        let mut pins = empty_pins();
        for &(slot_idx, path, addr) in entries {
            pins.slots[slot_idx] = Some(crate::ui::devices_panel::PinLaneTarget {
                path: path.into(),
                address: addr.into(),
            });
        }
        pins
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
    fn atlas_keys_of_unifies_spellings_and_keeps_primary_first() {
        assert_eq!(
            atlas_keys_of(
                &strs(&["vantage-point", "atl-creo", "Vantage Point"]),
                &catalog()
            ),
            strs(&["atl-vp", "atl-creo"])
        );
        assert_eq!(
            atlas_keys_of(&strs(&["Plugins"]), &catalog()),
            strs(&["spec:plugins"])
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
            atlas_keys_of(&strs(&["atl_1ChxrBym7q9VjxrjgEgibR", "Field Club"]), &cat),
            strs(&["01a26cfe-2493-7394-93e7-a2c6b976a7d8"])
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
        let specs = specs_of(&[
            ("/r/vp", &["atl-vp"]),
            ("/r/portal", &["Vantage Point"]),
            ("/r/plugin", &["vantage-point"]),
        ]);

        let (rest, groups) = promote_to_atlases(
            partition,
            &registration(&state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
        );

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
        let specs = specs_of(&[
            ("/r/misc", &["atl-creo"]),
            ("/r/other", &["atl-vp"]),
            ("/r/portal", &["atl-creo"]),
        ]);
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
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
            &[],
            &empty_pins(),
        );
        assert!(groups.is_empty());
        assert_eq!(rest.processing.len(), 3);
        assert_eq!(rest.paused_repos.len(), 2);
    }

    #[test]
    fn collapsed_group_still_shows_the_selected_repo() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[("/r/vp", &["atl-vp"]), ("/r/portal", &["atl-vp"])]);
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
        );
        let g = &groups[0];
        assert_eq!(visible_atlas_members(g, false, None, None).len(), 2);
        assert!(visible_atlas_members(g, true, None, None).is_empty());
        let shown: Vec<&str> = visible_atlas_members(g, true, Some("/r/vp"), Some("atl-vp"))
            .into_iter()
            .map(|m| m.repo().path.as_str())
            .collect();
        assert_eq!(shown, vec!["/r/vp"]);
        assert!(
            visible_atlas_members(g, true, Some("/r/vp"), Some("atl-creo")).is_empty(),
            "Selected を別の枠で開いているなら、折りたたんだこの枠には出さない（二重に見せない）"
        );
    }

    #[test]
    fn multi_atlas_repo_places_only_in_primary_and_keeps_secondary_metadata() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[
            ("/r/vp", &["atl-vp", "plugins"]),
            ("/r/portal", &["atl-creo", "Plugins", "creo"]),
            ("/r/plugin", &["plugins"]),
        ]);
        let (rest, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
        );
        let procs: Vec<&str> = rest
            .processing
            .iter()
            .map(|g| g.repo.path.as_str())
            .collect();
        assert_eq!(
            procs,
            vec!["/r/other"],
            "1 つでも所属があれば PROCs から抜く"
        );
        let paused: Vec<&str> = rest.paused_repos.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paused, vec!["/r/misc"], "停止中も同じ");

        let layout: Vec<(&str, Vec<&str>)> = groups
            .iter()
            .map(|g| {
                (
                    g.identity.key.as_str(),
                    g.members.iter().map(|m| m.repo().path.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            layout,
            vec![
                ("atl-vp", vec!["/r/vp"]),
                ("atl-creo", vec!["/r/portal"]),
                ("spec:plugins", vec!["/r/plugin"]),
            ],
            "Q2 = 案 1: 各 Repo は primary Atlas（先頭 1 つ）の枠にだけ配置し、副 Atlas は重複させない"
        );
        let vp_sec: Vec<&str> = groups[0]
            .secondary_atlases_of("/r/vp")
            .iter()
            .map(|a| a.key.as_str())
            .collect();
        assert_eq!(vp_sec, vec!["spec:plugins"]);
        assert_eq!(
            format_secondary_atlas_badge(groups[0].secondary_atlases_of("/r/vp")).as_deref(),
            Some("+plugins")
        );
        let portal_sec: Vec<&str> = groups[1]
            .secondary_atlases_of("/r/portal")
            .iter()
            .map(|a| a.key.as_str())
            .collect();
        assert_eq!(
            portal_sec,
            vec!["spec:plugins"],
            "別表記で primary と同一の creo は副 Atlas から重複除去される"
        );
        assert!(groups[2].secondary_atlases_of("/r/plugin").is_empty());
        assert_eq!(
            format_secondary_atlas_badge(groups[2].secondary_atlases_of("/r/plugin")),
            None
        );

        let membership =
            resolve_repo_atlases(&strs(&["atl-vp", "plugins", "atl-creo"]), &catalog())
                .expect("membership");
        assert_eq!(format_repo_atlas_badge(&membership), "Vantage Point +2");
    }

    #[test]
    fn filter_pinned_from_atlases_drops_pinned_lanes_and_hides_empty_groups() {
        let mut state = sidebar();
        state.lanes_by_repo.insert(
            "/r/plugin".to_string(),
            vec![lane("plugin", "lead"), lane("plugin", "sub-feat")],
        );
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[("/r/vp", &["atl-vp"]), ("/r/plugin", &["atl-creo"])]);
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
        );
        assert_eq!(groups.len(), 2);

        // /r/vp の全 lane（lead）と /r/plugin の sub-feat のみピン留め
        let pinned: HashSet<(String, String)> = [
            ("/r/vp".to_string(), "vp/lead".to_string()),
            ("/r/plugin".to_string(), "plugin/sub-feat".to_string()),
        ]
        .into_iter()
        .collect();
        let filtered = filter_pinned_from_atlases(groups, &pinned);
        // atl-vp は 0 件になったので枠ごと非表示
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].identity.key, "atl-creo");
        match &filtered[0].members[0] {
            AtlasMember::Running(pg) => {
                let lanes: Vec<String> = pg
                    .rows
                    .iter()
                    .filter_map(|r| r.lane.as_ref().map(|l| l.address.key()))
                    .collect();
                assert_eq!(lanes, vec!["plugin/lead"]);
            }
            AtlasMember::Paused(_) => panic!("expected running member"),
        }
    }

    #[test]
    fn atlas_order_puts_listed_groups_first_then_the_rest_by_first_appearance() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[
            ("/r/vp", &["atl-vp"]),
            ("/r/portal", &["plugins"]),
            ("/r/other", &["atl-creo"]),
            ("/r/plugin", &["misc-atlas"]),
        ]);
        let run = |order: &[String]| -> Vec<String> {
            promote_to_atlases(
                partition_repos_and_lanes(&state, &spatial),
                &registration(&state),
                &specs,
                &catalog(),
                order,
                &empty_pins(),
            )
            .1
            .into_iter()
            .map(|g| g.identity.key)
            .collect()
        };
        assert_eq!(
            run(&[]),
            strs(&["atl-vp", "atl-creo", "spec:plugins", "spec:misc-atlas"])
        );
        assert_eq!(
            run(&strs(&["atl-creo", "spec:plugins", "gone"])),
            strs(&["atl-creo", "spec:plugins", "atl-vp", "spec:misc-atlas"]),
            "書かれたグループが先（今は無い鍵は無視）、残りは初登場順"
        );
    }

    #[test]
    fn moved_atlas_order_swaps_neighbours_and_keeps_absent_saved_keys_in_place() {
        let shown = strs(&["atl-vp", "spec:plugins", "atl-creo"]);
        assert!(!atlas_move_enabled(&shown, "atl-vp", AtlasMoveDir::Up));
        assert!(atlas_move_enabled(&shown, "atl-vp", AtlasMoveDir::Down));
        assert!(!atlas_move_enabled(&shown, "atl-creo", AtlasMoveDir::Down));
        assert!(!atlas_move_enabled(&shown, "missing", AtlasMoveDir::Up));

        assert_eq!(
            moved_atlas_order(&shown, &[], "atl-creo", AtlasMoveDir::Up),
            Some(strs(&["atl-vp", "atl-creo", "spec:plugins"]))
        );
        assert_eq!(
            moved_atlas_order(
                &shown,
                &strs(&["atl-vp", "gone", "spec:plugins", "atl-creo"]),
                "atl-vp",
                AtlasMoveDir::Down
            ),
            Some(strs(&["spec:plugins", "gone", "atl-vp", "atl-creo"])),
            "一時的に 0 件非表示の保存済みキーは末尾へ落とさず相対位置を保持する"
        );
        assert_eq!(
            moved_atlas_order(
                &shown,
                &strs(&["gone", "atl-vp"]),
                "atl-vp",
                AtlasMoveDir::Down
            ),
            Some(strs(&["gone", "spec:plugins", "atl-vp", "atl-creo"])),
            "先頭側にあった非表示キーも先頭アンカーを維持する"
        );
        assert_eq!(
            moved_atlas_order(&shown, &[], "atl-vp", AtlasMoveDir::Up),
            None
        );
        assert_eq!(
            moved_atlas_order(&shown, &[], "atl-creo", AtlasMoveDir::Down),
            None
        );
    }

    #[test]
    fn expanded_atlas_key_uses_clicked_frame_only_for_that_repo_else_primary() {
        let keys = strs(&["atl-vp", "spec:plugins"]);
        assert_eq!(
            expanded_atlas_key("/r/vp", &keys, None, None),
            Some("atl-vp"),
            "枠外からの選択は Primary"
        );
        assert_eq!(
            expanded_atlas_key("/r/vp", &keys, Some("spec:plugins"), Some("/r/vp")),
            Some("spec:plugins"),
            "クリックした枠"
        );
        assert_eq!(
            expanded_atlas_key("/r/vp", &keys, Some("spec:plugins"), Some("/r/other")),
            Some("atl-vp"),
            "別の Repo をクリックした記録は効かない"
        );
        assert_eq!(
            expanded_atlas_key("/r/vp", &keys, Some("atl-creo"), Some("/r/vp")),
            Some("atl-vp"),
            "所属していない枠の記録は効かない"
        );
        assert_eq!(expanded_atlas_key("/r/vp", &[], None, None), None);

        let mut view = AtlasesViewState::default();
        view.remember_frame_click("spec:plugins", "/r/vp");
        assert_eq!(view.expanded_key_for("/r/vp", &keys), Some("spec:plugins"));
        view.forget_frame_click();
        assert_eq!(view.expanded_key_for("/r/vp", &keys), Some("atl-vp"));
    }

    #[test]
    fn scope_keys_and_member_id_scopes_never_collide_across_frames() {
        let a = atlas_scope_key("atlas-atl-vp", "/r/vp");
        let b = atlas_scope_key("atlas-spec:plugins", "/r/vp");
        let procs = atlas_scope_key("procs", "/r/vp");
        assert_ne!(a, b);
        assert_ne!(a, procs);
        assert_ne!(
            atlas_member_id_scope("atl-vp"),
            atlas_member_id_scope("spec:plugins")
        );
        // 区切りは path に現れない制御文字なので、scope と path の境目がずれても同じ鍵にならない
        assert_ne!(atlas_scope_key("a", "b/c"), atlas_scope_key("a/b", "c"));
    }

    #[test]
    fn primary_hint_appears_only_in_secondary_frames() {
        let specs = strs(&["vantage-point", "plugins"]);
        assert_eq!(primary_atlas_hint("atl-vp", &specs, &catalog()), None);
        assert_eq!(
            primary_atlas_hint("spec:plugins", &specs, &catalog()).as_deref(),
            Some("Vantage Point")
        );
        assert_eq!(primary_atlas_hint("atl-vp", &[], &catalog()), None);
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

        let vp_in_vp = atlas_scope_key("atlas-atl-vp", "/r/vp");
        let vp_in_plugins = atlas_scope_key("atlas-spec:plugins", "/r/vp");
        v.toggle_menu(&vp_in_vp);
        assert!(v.is_menu_open(&vp_in_vp));
        assert!(
            !v.is_menu_open(&vp_in_plugins),
            "同じ Repo でも別の枠のメニューは開かない"
        );
        v.toggle_menu(&vp_in_plugins);
        assert!(!v.is_menu_open(&vp_in_vp));
        v.toggle_menu(&vp_in_plugins);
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
        let empty_layout = compute_shared_scroll_layout(&[], &HashMap::new());
        assert_eq!(
            empty_layout.processings_base_idx, 1,
            "PROCs header(0) + PROCs rows(1..)"
        );
        assert!(empty_layout.atlas_item_by_repo.is_empty());

        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[
            ("/r/vp", &["atl-vp"]),
            ("/r/portal", &["atl-vp"]),
            ("/r/misc", &["atl-creo"]),
        ]);
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
        );
        let layout = compute_shared_scroll_layout(&groups, &HashMap::new());
        // 0: ATLASES header, 1: group[0](atl-vp), 2: group[1](atl-creo), 3: PROCs header, 4..: PROCs rows
        assert_eq!(layout.processings_base_idx, 4);
        assert_eq!(layout.atlas_item_by_repo.get("/r/vp"), Some(&1));
        assert_eq!(layout.atlas_item_by_repo.get("/r/portal"), Some(&1));
        assert_eq!(layout.atlas_item_by_repo.get("/r/misc"), Some(&2));
    }

    #[test]
    fn shared_scroll_layout_reveals_repo_in_its_primary_frame_with_prefix() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[
            ("/r/vp", &["atl-vp", "atl-creo"]),
            ("/r/portal", &["atl-creo"]),
        ]);
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
        );
        // 0: header, 1: atl-vp (/r/vp), 2: atl-creo (/r/portal)
        let primary_home: HashMap<String, String> =
            [("/r/vp".to_string(), "atl-vp".to_string())].into();
        assert_eq!(
            compute_shared_scroll_layout(&groups, &primary_home)
                .atlas_item_by_repo
                .get("/r/vp"),
            Some(&1)
        );
        assert_eq!(
            compute_shared_scroll_layout(&groups, &primary_home)
                .atlas_item_by_repo
                .get("/r/portal"),
            Some(&2)
        );
        // prefix_len = 4 (PINNED header + 2 pinned rows + OTHERS header)
        let prefixed = compute_shared_scroll_layout_with_prefix(4, &groups, &primary_home);
        assert_eq!(prefixed.atlas_item_by_repo.get("/r/vp"), Some(&5));
        assert_eq!(prefixed.atlas_item_by_repo.get("/r/portal"), Some(&6));
        assert_eq!(prefixed.processings_base_idx, 8);
    }

    #[test]
    fn atlas_layout_signature_changes_when_drawer_collapse_menu_or_members_change() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[
            ("/r/vp", &["atl-vp", "atl-creo"]),
            ("/r/portal", &["atl-vp"]),
        ]);
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
        );
        let mut view = AtlasesViewState::default();
        let mut expanded_subs = std::collections::HashSet::new();
        let wire_unread = HashMap::new();
        let sig = |view: &AtlasesViewState,
                   selected: Option<&str>,
                   expanded: Option<&str>,
                   drawer_items: usize,
                   expanded_subs: &std::collections::HashSet<String>,
                   sidebar: &SidebarState| {
            atlas_layout_signature(&AtlasLayoutSignatureInputs {
                atlas_groups: &groups,
                view,
                selected_repo_path: selected,
                expanded_key: expanded,
                open_drawer_item_count: drawer_items,
                expanded_sub_repos: expanded_subs,
                sidebar_state: sidebar,
                wire_unread_counts: &wire_unread,
            })
        };
        let base_sig = sig(&view, Some("/r/other"), None, 0, &expanded_subs, &state);
        assert_ne!(
            base_sig,
            sig(
                &view,
                Some("/r/vp"),
                Some("atl-vp"),
                0,
                &expanded_subs,
                &state
            ),
            "ATLASES 内で Selected カードが開閉したら高さが変わる"
        );
        assert_ne!(
            sig(
                &view,
                Some("/r/vp"),
                Some("atl-vp"),
                0,
                &expanded_subs,
                &state
            ),
            sig(&view, Some("/r/vp"), None, 0, &expanded_subs, &state),
            "Selected を開く枠が外れれば高さの配分が変わる"
        );
        view.toggle_collapsed("atl-vp");
        let collapsed_sig = sig(&view, Some("/r/other"), None, 0, &expanded_subs, &state);
        assert_ne!(base_sig, collapsed_sig);
        view.toggle_actions("atl-vp");
        let drawer_sig = sig(&view, Some("/r/other"), None, 2, &expanded_subs, &state);
        assert_ne!(base_sig, drawer_sig);
        assert_ne!(
            drawer_sig,
            sig(&view, Some("/r/other"), None, 3, &expanded_subs, &state),
            "ドロワー内の Action 件数が変われば高さが変わる"
        );
        // 描画側と同じ鍵（RowScope に atlas_member_id_scope を渡したもの）で開く
        view.toggle_menu(&atlas_scope_key(&atlas_member_id_scope("atl-vp"), "/r/vp"));
        assert_ne!(
            drawer_sig,
            sig(&view, Some("/r/other"), None, 2, &expanded_subs, &state),
            "ATLASES 内の ⋯ メニューが開閉すれば高さが変わる"
        );
        expanded_subs.insert("atl-vp".to_string());
        assert_ne!(
            sig(&view, Some("/r/other"), None, 2, &expanded_subs, &state),
            sig(
                &view,
                Some("/r/other"),
                None,
                2,
                &std::collections::HashSet::new(),
                &state
            ),
            "Sub レポ折りたたみの開閉で高さが変わる"
        );
        // Sub レポが working に変化して自動展開された場合も署名が変わる
        let mut working_state = state.clone();
        if let Some(p) = working_state
            .processes
            .iter_mut()
            .find(|p| p.path == "/r/portal")
        {
            p.state = Some("running".to_string());
        }
        working_state.lanes_by_repo.insert(
            "/r/portal".to_string(),
            vec![
                serde_json::from_value(serde_json::json!({
                    "address": {"repo": "portal", "name": "lead", "key": "portal/lane/lead"},
                    "flow_state": "working"
                }))
                .unwrap(),
            ],
        );
        let (_, working_groups) = promote_to_atlases(
            partition_repos_and_lanes(&working_state, &spatial),
            &registration(&working_state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
        );
        let base_unexpanded = atlas_layout_signature(&AtlasLayoutSignatureInputs {
            atlas_groups: &groups,
            view: &AtlasesViewState::default(),
            selected_repo_path: Some("/r/other"),
            expanded_key: None,
            open_drawer_item_count: 0,
            expanded_sub_repos: &std::collections::HashSet::new(),
            sidebar_state: &state,
            wire_unread_counts: &wire_unread,
        });
        let auto_expanded_sig = atlas_layout_signature(&AtlasLayoutSignatureInputs {
            atlas_groups: &working_groups,
            view: &AtlasesViewState::default(),
            selected_repo_path: Some("/r/other"),
            expanded_key: None,
            open_drawer_item_count: 0,
            expanded_sub_repos: &std::collections::HashSet::new(),
            sidebar_state: &working_state,
            wire_unread_counts: &wire_unread,
        });
        assert_ne!(
            base_unexpanded, auto_expanded_sig,
            "Sub レポ自動展開（working）でも高さ署名が変わる"
        );
        // AllRows の残存 sub-lane 行数が変わった場合も署名が変わる（FLIP 抑止）
        let mut two_sub_state = state.clone();
        two_sub_state.lanes_by_repo.insert(
            "/r/vp".to_string(),
            vec![lane("vp", "sub-1"), lane("vp", "sub-2")],
        );
        let (_, two_sub_groups) = promote_to_atlases(
            partition_repos_and_lanes(&two_sub_state, &spatial),
            &registration(&two_sub_state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
        );
        let mut three_sub_state = state.clone();
        three_sub_state.lanes_by_repo.insert(
            "/r/vp".to_string(),
            vec![
                lane("vp", "sub-1"),
                lane("vp", "sub-2"),
                lane("vp", "sub-3"),
            ],
        );
        let (_, three_sub_groups) = promote_to_atlases(
            partition_repos_and_lanes(&three_sub_state, &spatial),
            &registration(&three_sub_state),
            &specs,
            &catalog(),
            &[],
            &empty_pins(),
        );
        let two_sub_sig = atlas_layout_signature(&AtlasLayoutSignatureInputs {
            atlas_groups: &two_sub_groups,
            view: &AtlasesViewState::default(),
            selected_repo_path: Some("/r/other"),
            expanded_key: None,
            open_drawer_item_count: 0,
            expanded_sub_repos: &std::collections::HashSet::new(),
            sidebar_state: &two_sub_state,
            wire_unread_counts: &wire_unread,
        });
        let three_sub_sig = atlas_layout_signature(&AtlasLayoutSignatureInputs {
            atlas_groups: &three_sub_groups,
            view: &AtlasesViewState::default(),
            selected_repo_path: Some("/r/other"),
            expanded_key: None,
            open_drawer_item_count: 0,
            expanded_sub_repos: &std::collections::HashSet::new(),
            sidebar_state: &three_sub_state,
            wire_unread_counts: &wire_unread,
        });
        assert_ne!(
            two_sub_sig, three_sub_sig,
            "AllRows の行数変化でも高さ署名が変わる"
        );
        assert_eq!(
            atlas_frame_menu_key("atl-vp", "/r/vp"),
            atlas_scope_key(&atlas_member_id_scope("atl-vp"), "/r/vp")
        );
    }

    #[test]
    fn unpinned_atlas_keys_allows_reordering_all_others_groups_even_with_stale_pins() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[
            ("/r/vp", &["atl-vp"]),
            ("/r/portal", &["atl-creo"]),
            ("/r/other", &["unpinned-a"]),
            ("/r/misc", &["unpinned-b"]),
        ]);
        // /r/portal の旧ピンが残っていても、OTHERS の全グループで ↑/↓ 並び替えが可能
        let pins = pins_of(&[(0, "/r/portal", "portal/lane/lead")]);
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &strs(&["spec:unpinned-b", "spec:unpinned-a"]),
            &pins,
        );
        let displayed = unpinned_atlas_keys(&groups);
        assert_eq!(
            displayed,
            strs(&["spec:unpinned-b", "spec:unpinned-a", "atl-vp", "atl-creo"])
        );
        assert!(atlas_move_enabled(&displayed, "atl-creo", AtlasMoveDir::Up));
        assert!(!atlas_move_enabled(
            &displayed,
            "atl-creo",
            AtlasMoveDir::Down
        ));
        assert!(!atlas_move_enabled(
            &displayed,
            "spec:unpinned-b",
            AtlasMoveDir::Up
        ));
        assert!(atlas_move_enabled(
            &displayed,
            "spec:unpinned-b",
            AtlasMoveDir::Down
        ));
        // ピン抜け後 Atlas を ↑ で動かすと即座に atlas_order が更新される
        assert_eq!(
            moved_atlas_order(&displayed, &[], "atl-creo", AtlasMoveDir::Up),
            Some(strs(&[
                "spec:unpinned-b",
                "spec:unpinned-a",
                "atl-creo",
                "atl-vp"
            ]))
        );
    }

    #[test]
    fn promote_orders_primary_atlas_groups_by_atlas_order_ignoring_raw_pins() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[
            ("/r/vp", &["atl-vp", "atl-creo"]),
            ("/r/other", &["atl-creo"]),
        ]);
        let pins = pins_of(&[
            (2, "/r/vp", "vp/lane/lead"),
            (0, "/r/other", "other/lane/lead"),
        ]);
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &strs(&["atl-vp", "atl-creo"]),
            &pins,
        );
        let keys: Vec<&str> = groups.iter().map(|g| g.identity.key.as_str()).collect();
        // Q1 = 案 A: OTHERS は生 pins ではなく atlas_order 順
        assert_eq!(keys, vec!["atl-vp", "atl-creo"]);
        assert_eq!(groups[0].secondary_atlases_of("/r/vp")[0].key, "atl-creo");
    }

    #[test]
    fn promote_orders_groups_by_atlas_order_then_registration_regardless_of_pins() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[
            ("/r/vp", &["atl-vp"]),
            ("/r/portal", &["atl-creo"]),
            ("/r/other", &["unpinned-a"]),
            ("/r/plugin", &["atl-vp"]),
            ("/r/misc", &["unpinned-b"]),
        ]);
        let pins = pins_of(&[
            (0, "/r/portal", "portal/lane/lead"),
            (2, "/r/plugin", "plugin/lane/lead"),
            (4, "/r/vp", "vp/lane/lead"),
        ]);
        let atlas_order = strs(&["spec:unpinned-b", "atl-vp", "spec:unpinned-a"]);
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &atlas_order,
            &pins,
        );
        let keys: Vec<&str> = groups.iter().map(|g| g.identity.key.as_str()).collect();
        // atlas_order[0..3] -> unlisted (atl-creo) in registration order
        assert_eq!(
            keys,
            vec!["spec:unpinned-b", "atl-vp", "spec:unpinned-a", "atl-creo"]
        );
        assert_eq!(min_pin_number_of_atlas_group(&groups[3], &pins), Some(1));
        assert_eq!(min_pin_number_of_atlas_group(&groups[1], &pins), Some(3));
        assert_eq!(min_pin_number_of_atlas_group(&groups[0], &pins), None);
        // Inside atl-vp, members preserve registration order (/r/vp, /r/plugin)
        let vp_members: Vec<&str> = groups[1]
            .members
            .iter()
            .map(|m| m.repo().path.as_str())
            .collect();
        assert_eq!(vp_members, vec!["/r/vp", "/r/plugin"]);
    }

    #[test]
    fn promote_preserves_registration_order_within_atlas_group_ignoring_raw_pins() {
        let state = sidebar();
        let spatial = LanesSpatialState::new();
        let specs = specs_of(&[
            ("/r/vp", &["atl-vp"]),
            ("/r/portal", &["atl-vp"]),
            ("/r/plugin", &["atl-vp"]),
        ]);
        let pins = pins_of(&[(3, "/r/plugin", "plugin/lane/lead")]);
        let (_, groups) = promote_to_atlases(
            partition_repos_and_lanes(&state, &spatial),
            &registration(&state),
            &specs,
            &catalog(),
            &[],
            &pins,
        );
        let members: Vec<&str> = groups[0]
            .members
            .iter()
            .map(|m| m.repo().path.as_str())
            .collect();
        assert_eq!(members, vec!["/r/vp", "/r/portal", "/r/plugin"]);
    }

    #[test]
    fn partition_atlas_group_repos_handles_single_name_match_fallback_and_unassigned() {
        let member = |path: &str, name: &str| {
            let mut r = RepoPaneState::new(path, name);
            r.state = Some("running".into());
            AtlasMember::Paused(r)
        };
        let make_group = |key: &str, name: &str, members: Vec<AtlasMember>| AtlasGroup {
            identity: AtlasIdentity {
                key: key.into(),
                name: name.into(),
                atlas_id: None,
                writable: false,
            },
            members,
            secondary_atlases: HashMap::new(),
        };

        // 1. Single repo -> primary only
        let single = make_group("atl-vp", "Vantage Point", vec![member("/r/a", "alpha")]);
        let p = partition_atlas_group_repos(&single);
        assert_eq!(p.primary.len(), 1);
        assert!(p.sub.is_empty());

        // 2. Matching atlas name (normalized) is primary regardless of stale pins
        let match_group = make_group(
            "atl-vp",
            "Vantage Point",
            vec![
                member("/r/portal", "vp-portal"),
                member("/r/vp", "vantage-point"),
                member("/r/docs", "vp-docs"),
            ],
        );
        let p = partition_atlas_group_repos(&match_group);
        let prim: Vec<&str> = p.primary.iter().map(|m| m.repo().path.as_str()).collect();
        let sub: Vec<&str> = p.sub.iter().map(|m| m.repo().path.as_str()).collect();
        assert_eq!(prim, vec!["/r/vp"]);
        assert_eq!(sub, vec!["/r/portal", "/r/docs"]);

        // 3. No matching name -> first repo is primary
        let fallback = make_group(
            "atl-vp",
            "Vantage Point",
            vec![member("/r/x", "xray"), member("/r/y", "yankee")],
        );
        let p = partition_atlas_group_repos(&fallback);
        let prim: Vec<&str> = p.primary.iter().map(|m| m.repo().path.as_str()).collect();
        let sub: Vec<&str> = p.sub.iter().map(|m| m.repo().path.as_str()).collect();
        assert_eq!(prim, vec!["/r/x"]);
        assert_eq!(sub, vec!["/r/y"]);

        // 4. Unassigned / empty atlas group -> never folds
        for key in ["__unassigned__", "spec:__unassigned__", ""] {
            let unassigned = make_group(
                key,
                "Unassigned",
                vec![member("/r/x", "xray"), member("/r/y", "yankee")],
            );
            let p = partition_atlas_group_repos(&unassigned);
            assert_eq!(p.primary.len(), 2, "key={key:?} must stay flat");
            assert!(p.sub.is_empty(), "key={key:?} must not fold");
        }
    }

    #[test]
    fn should_expand_sub_repos_respects_manual_and_attention_states() {
        assert!(!should_expand_sub_repos(false, false, false, false));
        assert!(should_expand_sub_repos(true, false, false, false));
        assert!(should_expand_sub_repos(false, true, false, false));
        assert!(should_expand_sub_repos(false, false, true, false));
        assert!(should_expand_sub_repos(false, false, false, true));
        assert!(should_expand_sub_repos(true, true, true, true));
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
        assert_eq!(atlas_move_icon(AtlasMoveDir::Up), CreoIconName::ChevronUp);
        assert_eq!(
            atlas_move_icon(AtlasMoveDir::Down),
            CreoIconName::ChevronDown
        );
        assert_eq!(ATLAS_MENU_CHECK_ICON, CreoIconName::Check);
    }
}
