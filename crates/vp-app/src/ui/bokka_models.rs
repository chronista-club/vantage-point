//! Bokka Base の 3 タブ UI（`Overview` / `Models` / `Lab`）とモデル管理状態・操作。
//!
//! - `Overview` タブは `world_center.rs` が描画し、タブバーと `Models` / `Lab` タブ本体を本モジュールが担う。
//! - `Models` タブは `vp-bokka` の公開 API（`Bokka::from_env` / `pin` / `unpin` / `rm` / `check(true)` /
//!   `pull_with_progress` / `sync_with_progress` / `load_overview`）をすべてバックグラウンドで呼び出し、
//!   UI スレッドを絶対にブロックしない。
//! - `Lab` タブは PR 1 スコープでは PR 2 実装予定の案内と、Models タブで選択済みの比較対象チップを表示する。

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName, CreoIconSize, CreoInput,
    CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList, CreoSurface, CreoTheme,
    SurfaceElevation, SurfacePadding, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder,
};
use vp_bokka::overview::{BokkaOverview, ModelPill, ModelRow};
use vp_bokka::resident::{is_embedding_model_id, is_translation_model_id};
use vp_bokka::{
    CheckEntry, CheckReport, CheckStatus, PullProgress, RECOMMENDED_JP_CATALOG, format_bytes,
};

use super::VpShell;
use super::world_center::WorldSelection;

const BOKKA_SYNC_CHAIN_ID: &str = "bokka:sync";
const BOKKA_SYNC_LEASE_SECS: u64 = 600;
const DEFAULT_LAB_SELECTION_LIMIT: usize = 2;
const MAX_REPO_ID_LEN: usize = 257;
const MAX_BANNER_MESSAGE_CHARS: usize = 240;

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Sync 用 `ChainRun` の RAII 決済ガード。
/// `abort()` や panic 等で未決済のまま drop されたら必ず `cancel_run` で終端させる。
struct SyncChainGuard {
    store: vp_chains::ChainStore,
    run_id: Option<String>,
}

impl SyncChainGuard {
    fn new(store: vp_chains::ChainStore, run_id: Option<String>) -> Self {
        Self { store, run_id }
    }

    fn finish(mut self, summary: &str) {
        if let Some(run_id) = self.run_id.take() {
            let _ = vp_chains::driver::finish_external(&self.store, &run_id, Some(summary));
        }
    }

    fn fail(mut self, err: &str) {
        if let Some(run_id) = self.run_id.take() {
            let _ = vp_chains::driver::fail_external(&self.store, &run_id, err, None);
        }
    }
}

impl Drop for SyncChainGuard {
    fn drop(&mut self) {
        if let Some(run_id) = self.run_id.take() {
            let _ = vp_chains::worker::cancel_run(&self.store, &run_id);
        }
    }
}

/// `Bokka Base` 内の 3 タブ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum BokkaBaseTab {
    #[default]
    Overview,
    Models,
    Lab,
}

impl BokkaBaseTab {
    pub(crate) const ALL: [Self; 3] = [Self::Overview, Self::Models, Self::Lab];

    #[must_use]
    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Models => "models",
            Self::Lab => "lab",
        }
    }

    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Models => "Models",
            Self::Lab => "Lab",
        }
    }

    #[must_use]
    pub(crate) const fn icon(self) -> CreoIconName {
        match self {
            Self::Overview => CreoIconName::Compass,
            Self::Models => CreoIconName::Cpu,
            Self::Lab => CreoIconName::Flask,
        }
    }
}

/// 実行中のモデル転送種別。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelTransferKind {
    Pull { repo_id: String },
    Sync,
}

impl ModelTransferKind {
    #[must_use]
    pub(crate) fn heading(&self) -> String {
        match self {
            Self::Pull { repo_id } => format!("Pull: {repo_id}"),
            Self::Sync => "Sync: pin 済みモデル".to_string(),
        }
    }
}

/// `PullProgress<'_>` をチャネル送信用の所有型へ変換したもの。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TransferProgressUpdate {
    SyncTotalModels(usize),
    ModelStarted {
        repo_id: String,
        file_count: usize,
        total_bytes: u64,
    },
    FileSkipped {
        repo_id: String,
        path: String,
        size: u64,
    },
    FileDownloading {
        repo_id: String,
        path: String,
        size: Option<u64>,
    },
    FileDone {
        repo_id: String,
        path: String,
        size: u64,
    },
}

/// 進行中の `Pull` / `Sync` の UI 表示用スナップショット。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelTransferProgress {
    pub(crate) kind: ModelTransferKind,
    pub(crate) current_repo_id: Option<String>,
    pub(crate) current_file: Option<String>,
    pub(crate) current_file_size: Option<u64>,
    pub(crate) model_index: usize,
    pub(crate) model_total: Option<usize>,
    pub(crate) file_done_count: usize,
    pub(crate) file_total_count: usize,
    pub(crate) completed_bytes: u64,
    pub(crate) total_bytes: u64,
    pub(crate) phase_label: String,
}

impl ModelTransferProgress {
    #[must_use]
    pub(crate) fn new(kind: ModelTransferKind, model_total: Option<usize>) -> Self {
        let phase_label = match &kind {
            ModelTransferKind::Pull { .. } => "モデル情報を取得しています…".to_string(),
            ModelTransferKind::Sync => "pin 済みモデルを確認しています…".to_string(),
        };
        Self {
            kind,
            current_repo_id: None,
            current_file: None,
            current_file_size: None,
            model_index: 0,
            model_total,
            file_done_count: 0,
            file_total_count: 0,
            completed_bytes: 0,
            total_bytes: 0,
            phase_label,
        }
    }

    pub(crate) fn apply(&mut self, ev: TransferProgressUpdate) {
        match ev {
            TransferProgressUpdate::SyncTotalModels(total) => {
                self.model_total = Some(total);
            }
            TransferProgressUpdate::ModelStarted {
                repo_id,
                file_count,
                total_bytes,
            } => {
                self.model_index = self.model_index.saturating_add(1);
                self.current_repo_id = Some(repo_id);
                self.current_file = None;
                self.current_file_size = None;
                self.file_done_count = 0;
                self.file_total_count = file_count;
                self.completed_bytes = 0;
                self.total_bytes = total_bytes;
                self.phase_label = "ファイルを検証・取得中…".to_string();
            }
            TransferProgressUpdate::FileSkipped {
                repo_id,
                path,
                size,
            } => {
                self.current_repo_id = Some(repo_id);
                self.current_file = Some(path);
                self.current_file_size = Some(size);
                self.file_done_count = self.file_done_count.saturating_add(1);
                let next_bytes = self.completed_bytes.saturating_add(size);
                self.total_bytes = self.total_bytes.max(next_bytes);
                self.completed_bytes = next_bytes;
                self.phase_label = "検証済み（スキップ）".to_string();
            }
            TransferProgressUpdate::FileDownloading {
                repo_id,
                path,
                size,
            } => {
                self.current_repo_id = Some(repo_id);
                self.current_file = Some(path);
                self.current_file_size = size;
                self.phase_label = "ダウンロード中…".to_string();
            }
            TransferProgressUpdate::FileDone {
                repo_id,
                path,
                size,
            } => {
                self.current_repo_id = Some(repo_id);
                self.current_file = Some(path);
                self.current_file_size = Some(size);
                self.file_done_count = self.file_done_count.saturating_add(1);
                let next_bytes = self.completed_bytes.saturating_add(size);
                self.total_bytes = self.total_bytes.max(next_bytes);
                self.completed_bytes = next_bytes;
                self.phase_label = "取得完了".to_string();
            }
        }
    }

    /// 0.0..=1.0 の進捗率。バイト合計が不明な場合はファイル数ベースで算出する。
    #[must_use]
    pub(crate) fn progress_fraction(&self) -> f32 {
        if self.total_bytes > 0 {
            let ratio = (self.completed_bytes as f64) / (self.total_bytes as f64);
            ratio.clamp(0.0, 1.0) as f32
        } else if self.file_total_count > 0 {
            let ratio = (self.file_done_count as f64) / (self.file_total_count as f64);
            ratio.clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }

    /// 0..=100 の整数パーセント表示。
    #[must_use]
    pub(crate) fn progress_percent(&self) -> u32 {
        (self.progress_fraction() * 100.0).round().clamp(0.0, 100.0) as u32
    }

    /// 転送バイト数 / 全体サイズ（またはファイル進捗）の表示文字列。
    #[must_use]
    pub(crate) fn bytes_summary(&self) -> String {
        if self.total_bytes > 0 {
            format_transfer_bytes_pair(self.completed_bytes, self.total_bytes)
        } else if self.file_total_count > 0 {
            format!(
                "{} / {} ファイル",
                self.file_done_count, self.file_total_count
            )
        } else {
            "準備中…".to_string()
        }
    }
}

/// 転送バイト数と全体サイズの組を整形する。
#[must_use]
pub(crate) fn format_transfer_bytes_pair(done: u64, total: u64) -> String {
    format!("{} / {}", format_bytes(done), format_bytes(total))
}

/// Models タブ上部に表示する操作結果バナー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BokkaModelsBannerTone {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BokkaModelsBanner {
    pub(crate) tone: BokkaModelsBannerTone,
    pub(crate) message: String,
}

impl BokkaModelsBanner {
    #[must_use]
    pub(crate) fn info(message: impl Into<String>) -> Self {
        Self {
            tone: BokkaModelsBannerTone::Info,
            message: truncate_chars(&message.into(), MAX_BANNER_MESSAGE_CHARS),
        }
    }

    #[must_use]
    pub(crate) fn success(message: impl Into<String>) -> Self {
        Self {
            tone: BokkaModelsBannerTone::Success,
            message: truncate_chars(&message.into(), MAX_BANNER_MESSAGE_CHARS),
        }
    }

    #[must_use]
    pub(crate) fn error(message: impl Into<String>) -> Self {
        Self {
            tone: BokkaModelsBannerTone::Error,
            message: truncate_chars(&message.into(), MAX_BANNER_MESSAGE_CHARS),
        }
    }
}

/// `repo_id` 入力文字列を `vp_bokka::RepoId` で検証・正規化する。
pub(crate) fn validate_repo_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Hugging Face の repo_id（<org>/<model>）を入力してください".to_string());
    }
    if trimmed.len() > MAX_REPO_ID_LEN || trimmed.chars().count() > MAX_REPO_ID_LEN {
        let preview = truncate_chars(trimmed, 48);
        return Err(format!(
            "repo_id が長すぎます（上限 {MAX_REPO_ID_LEN} 文字）: {preview}"
        ));
    }
    vp_bokka::RepoId::parse(trimmed)
        .map(|id| id.as_str())
        .map_err(|e| e.to_string())
}

/// おすすめカタログチップ一覧（`vp-bokka` の日本語圏 PLaMo-3 GGUF / Embedding 候補）。
#[must_use]
pub(crate) const fn recommended_catalog_ids() -> &'static [&'static str] {
    RECOMMENDED_JP_CATALOG
}

/// `pin` / `shelter` に置かれているが推論サーバー上に未ロードの行（safetensors 等・保存のみ）。
#[must_use]
pub(crate) fn is_stored_only_row(row: &ModelRow) -> bool {
    matches!(row.source.as_str(), "pin" | "shelter")
        && matches!(row.pill, ModelPill::Synced | ModelPill::Unmanaged)
}

/// `Chat で試す` を無効化すべきか（未ロードまたは汎用チャット非対応モデルは即実行不可）。
#[must_use]
pub(crate) fn is_try_chat_disabled(row: &ModelRow) -> bool {
    !is_lab_selectable_row(row)
}

/// モデル行が Embedding 系かどうか（`vp-bokka` の判定を共用）。
#[must_use]
pub(crate) fn is_embed_model_row(row: &ModelRow) -> bool {
    is_embedding_model_id(&row.name) || row.repo_id.as_deref().is_some_and(is_embedding_model_id)
}

/// モデル行が翻訳専用系かどうか（`vp-bokka` の判定を共用）。
#[must_use]
pub(crate) fn is_translation_model_row(row: &ModelRow) -> bool {
    is_translation_model_id(&row.name)
        || row.repo_id.as_deref().is_some_and(is_translation_model_id)
}

/// モデル行が `mmproj`（視覚投影器）かどうか。
#[must_use]
pub(crate) fn is_mmproj_model_row(row: &ModelRow) -> bool {
    row.name.to_ascii_lowercase().contains("mmproj")
        || row
            .repo_id
            .as_deref()
            .is_some_and(|r| r.to_ascii_lowercase().contains("mmproj"))
}

/// モデル行を `Lab` 比較対象・`Chat で試す` で実行選択してよいか。
/// 推論サーバーにロード済み（`ModelPill::Active`）かつ汎用チャット可能なモデルのみ `true`。
#[must_use]
pub(crate) fn is_lab_selectable_row(row: &ModelRow) -> bool {
    row.pill == ModelPill::Active
        && !is_embed_model_row(row)
        && !is_translation_model_row(row)
        && !is_mmproj_model_row(row)
        && vp_bokka::resident::chat_model_rank(&model_lab_key(row)).is_some()
}

/// モデル行を Lab 比較選択・`Chat で試す` へ渡すときの識別キー。
#[must_use]
pub(crate) fn model_lab_key(row: &ModelRow) -> String {
    row.repo_id.clone().unwrap_or_else(|| row.name.clone())
}

/// overview 上のモデル行が pin 済みかどうか。
#[must_use]
pub(crate) fn is_pinned_row(row: &ModelRow) -> bool {
    row.source == "pin"
}

/// `Bokka::rm(target, false)` に渡せる削除対象キー（未取得・`gguf`・`server` は対象外）。
#[must_use]
pub(crate) fn effective_rm_target(row: &ModelRow) -> Option<String> {
    if row.pill == ModelPill::NotInstalled {
        return None;
    }
    match row.source.as_str() {
        "pin" => row.repo_id.clone(),
        "shelter" => row.repo_id.clone(),
        _ => None,
    }
}

/// モデル行の状態バッジ（ラベルとバリアント）。
#[must_use]
pub(crate) fn model_row_badge(
    row: &ModelRow,
    check: Option<&CheckEntry>,
) -> (&'static str, CreoPillVariant) {
    if row.pill == ModelPill::Active {
        return ("Loaded", CreoPillVariant::Success);
    }
    if let Some(entry) = check {
        match entry.status {
            CheckStatus::UpdateAvailable => return ("Update", CreoPillVariant::Warning),
            CheckStatus::GatedLocked => return ("Gated", CreoPillVariant::Warning),
            CheckStatus::UpToDate => {
                return if row.pill == ModelPill::NotInstalled {
                    ("Not synced", CreoPillVariant::Warning)
                } else {
                    ("Synced", CreoPillVariant::Info)
                };
            }
            CheckStatus::NotInstalled => return ("Not synced", CreoPillVariant::Warning),
            CheckStatus::Error => {}
        }
    }
    match row.pill {
        ModelPill::Active => ("Loaded", CreoPillVariant::Success),
        ModelPill::Synced => ("Synced", CreoPillVariant::Info),
        ModelPill::NotInstalled => ("Not synced", CreoPillVariant::Warning),
        ModelPill::Unmanaged => ("Unmanaged", CreoPillVariant::Neutral),
    }
}

/// `CheckReport` の要約文。
#[must_use]
pub(crate) fn summarize_check_report(report: &CheckReport) -> String {
    let mut up_to_date = 0usize;
    let mut updates = 0usize;
    let mut not_installed = 0usize;
    let mut gated = 0usize;
    let mut errors = 0usize;
    for entry in &report.entries {
        match entry.status {
            CheckStatus::UpToDate => up_to_date += 1,
            CheckStatus::UpdateAvailable => updates += 1,
            CheckStatus::NotInstalled => not_installed += 1,
            CheckStatus::GatedLocked => gated += 1,
            CheckStatus::Error => errors += 1,
        }
    }
    let mut parts = Vec::new();
    if updates > 0 {
        parts.push(format!("更新あり {updates} 件"));
    }
    parts.push(format!("最新 {up_to_date} 件"));
    if not_installed > 0 {
        parts.push(format!("未取得 {not_installed} 件"));
    }
    if gated > 0 {
        parts.push(format!("Gated {gated} 件"));
    }
    if errors > 0 {
        parts.push(format!("エラー {errors} 件"));
    }
    format!("更新確認完了: {}", parts.join(" / "))
}

/// GPUI 非依存のモデル管理状態（ユニットテスト対象）。
#[derive(Debug, Default)]
pub(crate) struct BokkaModelsCore {
    pub(crate) active_tab: BokkaBaseTab,
    pub(crate) lab_selected_models: BTreeSet<String>,
    lab_defaults_initialized: bool,
    pub(crate) lab_selection_user_touched: bool,
    lab_needs_reseed_when_active: bool,
    pub(crate) confirm_rm_target: Option<String>,
    pub(crate) check_results: HashMap<String, CheckEntry>,
    pub(crate) check_in_flight: bool,
    pub(crate) transfer_progress: Option<ModelTransferProgress>,
    transfer_cancel: Option<Arc<AtomicBool>>,
    transfer_gen: u64,
    pub(crate) busy_models: BTreeSet<String>,
    pub(crate) banner: Option<BokkaModelsBanner>,
}

impl BokkaModelsCore {
    pub(crate) fn select_tab(&mut self, tab: BokkaBaseTab) {
        self.active_tab = tab;
        if tab != BokkaBaseTab::Models {
            self.confirm_rm_target = None;
        }
    }

    /// 現在推論サーバー上で `Active`（ロード済み）かつ汎用チャット可能なモデルだけに
    /// `lab_selected_models` を同期する。
    ///
    /// - 未ロード・翻訳専用・非チャットモデルのキーが選択に残っていれば自動で除外（prune）する。
    /// - 初期未設定・未操作のとき、または prune によって選択が空になったときは、
    ///   `active_chat_keys` 先頭から `DEFAULT_LAB_SELECTION_LIMIT` 件まで既定補充する。
    /// - ユーザーが手動で全解除した（prune が起きずに空になった）場合は勝手に再選択しない。
    pub(crate) fn sync_lab_selection_to_active(&mut self, active_chat_keys: &[String]) {
        let mut valid_active: Vec<String> = Vec::new();
        for key in active_chat_keys {
            if vp_bokka::resident::chat_model_rank(key).is_some() && !valid_active.contains(key) {
                valid_active.push(key.clone());
            }
        }

        let before_len = self.lab_selected_models.len();
        self.lab_selected_models
            .retain(|k| valid_active.iter().any(|a| a == k));
        let pruned_any = self.lab_selected_models.len() < before_len;

        // 一時的な空区間（瞬断・入れ替え中）で全件 prune された場合でも復帰時に再シードできるよう記録する。
        if pruned_any && self.lab_selected_models.is_empty() {
            self.lab_needs_reseed_when_active = true;
        }

        if valid_active.is_empty() {
            return;
        }
        let should_seed = !self.lab_defaults_initialized
            || !self.lab_selection_user_touched
            || (self.lab_needs_reseed_when_active && self.lab_selected_models.is_empty());
        if should_seed {
            self.lab_defaults_initialized = true;
            self.lab_needs_reseed_when_active = false;
            let target: BTreeSet<String> = valid_active
                .iter()
                .take(DEFAULT_LAB_SELECTION_LIMIT)
                .cloned()
                .collect();
            if self.lab_selected_models != target {
                self.lab_selected_models = target;
            }
        } else if !self.lab_selected_models.is_empty() {
            self.lab_needs_reseed_when_active = false;
        }
    }

    #[must_use]
    pub(crate) fn is_lab_selected(&self, model_key: &str) -> bool {
        self.lab_selected_models.contains(model_key)
    }

    /// 比較対象モデルをトグルし、トグル後の選択状態を返す。
    pub(crate) fn toggle_lab_model(&mut self, model_key: &str) -> bool {
        self.lab_defaults_initialized = true;
        self.lab_selection_user_touched = true;
        self.lab_needs_reseed_when_active = false;
        if self.lab_selected_models.remove(model_key) {
            false
        } else {
            self.lab_selected_models.insert(model_key.to_string());
            true
        }
    }

    pub(crate) fn request_rm(&mut self, target: &str) {
        self.confirm_rm_target = Some(target.to_string());
    }

    pub(crate) fn cancel_rm(&mut self) {
        self.confirm_rm_target = None;
    }

    #[must_use]
    pub(crate) fn is_confirming_rm(&self, target: &str) -> bool {
        self.confirm_rm_target.as_deref() == Some(target)
    }

    /// 二段階確認が完了した対象だけ消費して `true` を返す。
    pub(crate) fn take_confirmed_rm(&mut self, target: &str) -> bool {
        if self.confirm_rm_target.as_deref() == Some(target) {
            self.confirm_rm_target = None;
            true
        } else {
            false
        }
    }

    #[must_use]
    pub(crate) fn is_transfer_in_flight(&self) -> bool {
        self.transfer_progress.is_some()
    }

    #[must_use]
    pub(crate) fn is_model_busy(&self, key: &str) -> bool {
        self.busy_models.contains(key)
    }

    /// Pull / Sync を開始する。すでに実行中なら `None`（同時実行ガード）。
    pub(crate) fn begin_transfer(
        &mut self,
        kind: ModelTransferKind,
        model_total: Option<usize>,
    ) -> Option<(u64, Arc<AtomicBool>)> {
        if self.is_transfer_in_flight() {
            return None;
        }
        self.transfer_gen = self.transfer_gen.wrapping_add(1);
        let generation = self.transfer_gen;
        let cancel = Arc::new(AtomicBool::new(false));
        self.transfer_progress = Some(ModelTransferProgress::new(kind, model_total));
        self.transfer_cancel = Some(Arc::clone(&cancel));
        self.banner = None;
        Some((generation, cancel))
    }

    pub(crate) fn apply_transfer_event(
        &mut self,
        generation: u64,
        ev: TransferProgressUpdate,
    ) -> bool {
        if self.transfer_gen != generation {
            return false;
        }
        if self
            .transfer_cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Acquire))
        {
            return false;
        }
        if let Some(progress) = self.transfer_progress.as_mut() {
            progress.apply(ev);
            true
        } else {
            false
        }
    }

    /// 実行中の転送をキャンセルし、UI 状態をクリーンに戻す。
    pub(crate) fn cancel_transfer(&mut self) -> bool {
        if self.transfer_progress.is_none() && self.transfer_cancel.is_none() {
            return false;
        }
        if let Some(cancel) = self.transfer_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.transfer_progress = None;
        self.transfer_gen = self.transfer_gen.wrapping_add(1);
        self.banner = Some(BokkaModelsBanner::info(
            "転送をキャンセルしました（途中ファイル .part は次回の Pull / Sync で再開できます）",
        ));
        true
    }

    pub(crate) fn finish_transfer(&mut self, generation: u64, banner: BokkaModelsBanner) -> bool {
        if self.transfer_gen != generation {
            return false;
        }
        self.transfer_progress = None;
        self.transfer_cancel = None;
        self.banner = Some(banner);
        true
    }

    /// ワーカーが `Finished` を送らずに異常終了したとき、同一世代が未決済のまま残っていれば復旧する。
    pub(crate) fn fail_stale_transfer(
        &mut self,
        generation: u64,
        banner: BokkaModelsBanner,
    ) -> bool {
        if self.transfer_gen != generation || self.transfer_progress.is_none() {
            return false;
        }
        self.transfer_progress = None;
        self.transfer_cancel = None;
        self.banner = Some(banner);
        true
    }

    pub(crate) fn record_check_report(&mut self, report: CheckReport) {
        let summary = summarize_check_report(&report);
        self.check_results.clear();
        for entry in report.entries {
            self.check_results.insert(entry.repo_id.clone(), entry);
        }
        self.check_in_flight = false;
        self.banner = Some(BokkaModelsBanner::success(summary));
    }

    pub(crate) fn record_check_error(&mut self, err: String) {
        self.check_in_flight = false;
        self.banner = Some(BokkaModelsBanner::error(format!("更新確認失敗: {err}")));
    }
}

/// GPUI 状態ラッパ（`VpShell` に保持）。
pub(crate) struct BokkaModelsState {
    pub(crate) core: BokkaModelsCore,
    pub(crate) repo_input: Entity<CreoInput>,
    pub(crate) models_scroll: ScrollHandle,
    pub(crate) lab_scroll: ScrollHandle,
    /// `bokka.kdl` 書込と `rm` を直列化して Lost Update / 競合を防ぐ共有ロック。
    pub(crate) config_write_lock: Arc<tokio::sync::Mutex<()>>,
    active_transfer_abort: Option<tokio::task::AbortHandle>,
}

impl Drop for BokkaModelsState {
    fn drop(&mut self) {
        if let Some(cancel) = self.core.transfer_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        if let Some(handle) = self.active_transfer_abort.take() {
            handle.abort();
        }
    }
}

impl BokkaModelsState {
    pub(crate) fn new(cx: &mut Context<VpShell>) -> Self {
        let weak = cx.weak_entity();
        let repo_input = cx.new(|cx| {
            CreoInput::new("<org>/<model>（例: pfnet/plamo-3-0.8b-fin-instruct）", cx).on_submit(
                move |_text, window, cx| {
                    let weak = weak.clone();
                    window.defer(cx, move |_window, cx| {
                        let _ = weak.update(cx, |shell, cx| {
                            if shell.bokka_models.repo_input.read(cx).is_composing() {
                                return;
                            }
                            shell.trigger_bokka_pin_and_pull(cx);
                        });
                    });
                },
            )
        });
        let mut last_empty = true;
        cx.observe(&repo_input, move |_, input, cx| {
            let is_empty = input.read(cx).text().trim().is_empty();
            if is_empty != last_empty {
                last_empty = is_empty;
                cx.notify();
            }
        })
        .detach();

        Self {
            core: BokkaModelsCore::default(),
            repo_input,
            models_scroll: ScrollHandle::new(),
            lab_scroll: ScrollHandle::new(),
            config_write_lock: Arc::new(tokio::sync::Mutex::new(())),
            active_transfer_abort: None,
        }
    }

    fn abort_transfer_handle(&mut self) {
        if let Some(handle) = self.active_transfer_abort.take() {
            handle.abort();
        }
    }
}

fn load_overview_blocking(env: &vp_bokka::BokkaEnv) -> BokkaOverview {
    let state_dir = vp_paths::vp_state_dir();
    let home = dirs::home_dir();
    vp_bokka::overview::load_overview(env, &state_dir, home.as_deref())
}

fn map_pull_progress(ev: PullProgress<'_>) -> TransferProgressUpdate {
    match ev {
        PullProgress::ModelStarted {
            repo_id,
            file_count,
            total_bytes,
            ..
        } => TransferProgressUpdate::ModelStarted {
            repo_id: repo_id.to_string(),
            file_count,
            total_bytes,
        },
        PullProgress::FileSkipped {
            repo_id,
            path,
            size,
        } => TransferProgressUpdate::FileSkipped {
            repo_id: repo_id.to_string(),
            path: path.to_string(),
            size,
        },
        PullProgress::FileDownloading {
            repo_id,
            path,
            size,
        } => TransferProgressUpdate::FileDownloading {
            repo_id: repo_id.to_string(),
            path: path.to_string(),
            size,
        },
        PullProgress::FileDone { repo_id, file } => TransferProgressUpdate::FileDone {
            repo_id: repo_id.to_string(),
            path: file.path.clone(),
            size: file.size,
        },
    }
}

enum TransferTaskEvent {
    Progress(TransferProgressUpdate),
    Finished(Box<Result<(BokkaOverview, String), String>>),
}

impl VpShell {
    pub(crate) fn select_bokka_base_tab(&mut self, tab: BokkaBaseTab, cx: &mut Context<Self>) {
        self.bokka_models.core.select_tab(tab);
        cx.notify();
    }

    pub(crate) fn set_bokka_repo_input(
        &mut self,
        repo_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = repo_id.to_string();
        self.bokka_models
            .repo_input
            .update(cx, |input, cx| input.set_text(value, window, cx));
        self.bokka_models.core.banner = None;
        cx.notify();
    }

    pub(crate) fn toggle_bokka_lab_model(&mut self, model_key: &str, cx: &mut Context<Self>) {
        if !self.bokka_models.core.is_lab_selected(model_key)
            && self.bokka_models.core.lab_selected_models.len() >= super::bokka_lab::MAX_LAB_MODELS
        {
            self.bokka_models.core.banner = Some(BokkaModelsBanner::info(format!(
                "比較対象は最大 {} モデルまで選択できます（既存のモデルを解除してから追加してください）",
                super::bokka_lab::MAX_LAB_MODELS
            )));
            cx.notify();
            return;
        }
        let _ = self.bokka_models.core.toggle_lab_model(model_key);
        cx.notify();
    }

    pub(crate) fn try_bokka_model_in_chat(&mut self, model_id: &str, cx: &mut Context<Self>) {
        self.bokka_chat
            .set_preferred_model_override(Some(model_id.to_string()));
        self.select_world_target(WorldSelection::BokkaChat, cx);
    }

    pub(crate) fn cancel_bokka_transfer(&mut self, cx: &mut Context<Self>) {
        if self.bokka_models.core.cancel_transfer() {
            self.bokka_models.abort_transfer_handle();
            self.world_panel.sync_in_flight = false;
            self.world_panel.invalidate_overview();
            self.refresh_chain_runs(cx);
            cx.notify();
        }
    }

    pub(crate) fn trigger_bokka_pin_and_pull(&mut self, cx: &mut Context<Self>) {
        if self.bokka_models.core.is_transfer_in_flight() || self.world_panel.sync_in_flight {
            return;
        }
        let raw = self.bokka_models.repo_input.read(cx).text().to_string();
        let repo_id = match validate_repo_id(&raw) {
            Ok(id) => id,
            Err(err) => {
                self.bokka_models.core.banner = Some(BokkaModelsBanner::error(err));
                cx.notify();
                return;
            }
        };
        let Some((generation, cancel)) = self.bokka_models.core.begin_transfer(
            ModelTransferKind::Pull {
                repo_id: repo_id.clone(),
            },
            Some(1),
        ) else {
            return;
        };
        self.bokka_models.core.cancel_rm();
        self.world_panel.sync_in_flight = true;
        self.world_panel.last_bokka_error = None;
        self.bokka_models.abort_transfer_handle();

        let lock = Arc::clone(&self.bokka_models.config_write_lock);
        let (tx, rx) = async_channel::unbounded::<TransferTaskEvent>();
        let join = self.runtime.rt_handle.spawn(async move {
            let result = async {
                let bokka = vp_bokka::Bokka::from_env().map_err(|e| e.to_string())?;
                if cancel.load(Ordering::Acquire) {
                    return Err("キャンセルされました".to_string());
                }
                {
                    let _guard = lock.lock().await;
                    let bokka_pin = bokka.clone();
                    let repo_pin = repo_id.clone();
                    tokio::task::spawn_blocking(move || bokka_pin.pin(&repo_pin, None))
                        .await
                        .map_err(|e| e.to_string())?
                        .map_err(|e| e.to_string())?;
                }
                if cancel.load(Ordering::Acquire) {
                    return Err("キャンセルされました".to_string());
                }
                let tx_prog = tx.clone();
                let report = bokka
                    .pull_with_progress(&repo_id, None, false, |ev| {
                        let _ =
                            tx_prog.try_send(TransferTaskEvent::Progress(map_pull_progress(ev)));
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                let env = bokka.env().clone();
                let ov = tokio::task::spawn_blocking(move || load_overview_blocking(&env))
                    .await
                    .map_err(|e| e.to_string())?;
                let msg = format!(
                    "Pin & Pull 完了: {} ({} ファイル / {})",
                    report.repo_id,
                    report.files.len(),
                    format_bytes(report.total_bytes)
                );
                Ok((ov, msg))
            }
            .await;
            if !cancel.load(Ordering::Acquire) {
                let _ = tx.send(TransferTaskEvent::Finished(Box::new(result))).await;
            }
        });
        self.bokka_models.active_transfer_abort = Some(join.abort_handle());

        cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let keep_going = this
                    .update(cx, |shell, cx| match ev {
                        TransferTaskEvent::Progress(update) => {
                            if shell
                                .bokka_models
                                .core
                                .apply_transfer_event(generation, update)
                            {
                                cx.notify();
                            }
                            true
                        }
                        TransferTaskEvent::Finished(res) => {
                            let applied = match *res {
                                Ok((ov, msg)) => {
                                    shell.world_panel.set_overview(ov);
                                    shell.bokka_models.core.finish_transfer(
                                        generation,
                                        BokkaModelsBanner::success(msg),
                                    )
                                }
                                Err(err) => {
                                    let applied = shell.bokka_models.core.finish_transfer(
                                        generation,
                                        BokkaModelsBanner::error(format!("Pin & Pull 失敗: {err}")),
                                    );
                                    if applied {
                                        shell.world_panel.last_bokka_error = Some(err);
                                    }
                                    applied
                                }
                            };
                            if applied {
                                shell.bokka_models.active_transfer_abort = None;
                                shell.world_panel.sync_in_flight = false;
                                cx.notify();
                            }
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
            // ワーカー panic 等で Finished が届かずチャネルが閉じた場合の固着復旧
            let _ = this.update(cx, |shell, cx| {
                if shell.bokka_models.core.fail_stale_transfer(
                    generation,
                    BokkaModelsBanner::error("Pin & Pull が予期せず中断しました"),
                ) {
                    shell.bokka_models.active_transfer_abort = None;
                    shell.world_panel.sync_in_flight = false;
                    shell.world_panel.invalidate_overview();
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn trigger_bokka_sync_with_progress(&mut self, cx: &mut Context<Self>) {
        if self.bokka_models.core.is_transfer_in_flight() || self.world_panel.sync_in_flight {
            return;
        }
        let Some((generation, cancel)) = self
            .bokka_models
            .core
            .begin_transfer(ModelTransferKind::Sync, None)
        else {
            return;
        };
        self.bokka_models.core.cancel_rm();
        self.world_panel.sync_in_flight = true;
        self.world_panel.last_bokka_error = None;
        self.bokka_models.abort_transfer_handle();

        let repo_root = self
            .rrail_ui
            .chains
            .entries_repo
            .clone()
            .or_else(|| {
                self.ui
                    .sidebar_state
                    .activity
                    .world_path
                    .as_deref()
                    .map(PathBuf::from)
            })
            .unwrap_or_else(vp_paths::vp_state_dir);

        let lock = Arc::clone(&self.bokka_models.config_write_lock);
        let (tx, rx) = async_channel::unbounded::<TransferTaskEvent>();
        let join = self.runtime.rt_handle.spawn(async move {
            let result = async {
                let bokka = vp_bokka::Bokka::from_env().map_err(|e| e.to_string())?;
                if cancel.load(Ordering::Acquire) {
                    return Err("キャンセルされました".to_string());
                }
                let pin_count = {
                    let _guard = lock.lock().await;
                    let bokka_init = bokka.clone();
                    tokio::task::spawn_blocking(move || -> Result<usize, String> {
                        let _ = bokka_init.init(false).map_err(|e| e.to_string())?;
                        let cfg = vp_bokka::BokkaConfig::load(&bokka_init.env().config_path)
                            .map_err(|e| e.to_string())?
                            .unwrap_or_default();
                        Ok(cfg.pins.len())
                    })
                    .await
                    .map_err(|e| e.to_string())??
                };
                if cancel.load(Ordering::Acquire) {
                    return Err("キャンセルされました".to_string());
                }
                let _ = tx.try_send(TransferTaskEvent::Progress(
                    TransferProgressUpdate::SyncTotalModels(pin_count),
                ));

                let store = vp_chains::ChainStore::from_env();
                let begun = vp_chains::driver::begin_external(
                    &store,
                    &repo_root,
                    vp_chains::driver::BeginRequest {
                        chain_id: BOKKA_SYNC_CHAIN_ID.to_string(),
                        label: Some("Bokka Base · Sync".to_string()),
                        phases: vec!["Check Pins".into(), "Sync Models".into()],
                        slot: Some("bokka-sync".to_string()),
                        ttl_secs: Some(BOKKA_SYNC_LEASE_SECS),
                        notify_to: None,
                        max_rounds: None,
                    },
                )
                .ok();
                let guard = SyncChainGuard::new(
                    store.clone(),
                    begun.as_ref().map(|run| run.run_id.clone()),
                );
                if cancel.load(Ordering::Acquire) {
                    return Err("キャンセルされました".to_string());
                }
                if let Some(ref run) = begun {
                    let _ = vp_chains::driver::step_external(
                        &store,
                        &run.run_id,
                        None,
                        Some("pin 済みモデルを Bokka Base へ同期しています"),
                        Some(BOKKA_SYNC_LEASE_SECS),
                    );
                }

                let tx_prog = tx.clone();
                match bokka
                    .sync_with_progress(false, |ev| {
                        let _ =
                            tx_prog.try_send(TransferTaskEvent::Progress(map_pull_progress(ev)));
                    })
                    .await
                {
                    Ok(report) => {
                        let summary = format!("{} モデル同期完了", report.models.len());
                        guard.finish(&summary);
                        let env = bokka.env().clone();
                        let ov = tokio::task::spawn_blocking(move || load_overview_blocking(&env))
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok((ov, summary))
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        guard.fail(&msg);
                        Err(msg)
                    }
                }
            }
            .await;
            if !cancel.load(Ordering::Acquire) {
                let _ = tx.send(TransferTaskEvent::Finished(Box::new(result))).await;
            }
        });
        self.bokka_models.active_transfer_abort = Some(join.abort_handle());

        cx.spawn(async move |this, cx| {
            let mut finished_cleanly = false;
            while let Ok(ev) = rx.recv().await {
                let keep_going = this
                    .update(cx, |shell, cx| match ev {
                        TransferTaskEvent::Progress(update) => {
                            if shell
                                .bokka_models
                                .core
                                .apply_transfer_event(generation, update)
                            {
                                cx.notify();
                            }
                            true
                        }
                        TransferTaskEvent::Finished(res) => {
                            let applied = match *res {
                                Ok((ov, msg)) => {
                                    shell.world_panel.set_overview(ov);
                                    shell.bokka_models.core.finish_transfer(
                                        generation,
                                        BokkaModelsBanner::success(msg),
                                    )
                                }
                                Err(err) => {
                                    let applied = shell.bokka_models.core.finish_transfer(
                                        generation,
                                        BokkaModelsBanner::error(format!("Sync 失敗: {err}")),
                                    );
                                    if applied {
                                        shell.world_panel.last_bokka_error = Some(err);
                                    }
                                    applied
                                }
                            };
                            if applied {
                                finished_cleanly = true;
                                shell.bokka_models.active_transfer_abort = None;
                                shell.world_panel.sync_in_flight = false;
                                shell.refresh_chain_runs(cx);
                                cx.notify();
                            }
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
            // ワーカー終了直後（SyncChainGuard::drop による cancel_run 確定後）に
            // 未決済復旧およびキャンセル時の chain runs 再取得を確実に反映する。
            let _ = this.update(cx, |shell, cx| {
                if shell.bokka_models.core.fail_stale_transfer(
                    generation,
                    BokkaModelsBanner::error("Sync が予期せず中断しました"),
                ) {
                    shell.bokka_models.active_transfer_abort = None;
                    shell.world_panel.sync_in_flight = false;
                    shell.world_panel.invalidate_overview();
                    shell.refresh_chain_runs(cx);
                    cx.notify();
                } else if !finished_cleanly {
                    shell.refresh_chain_runs(cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn trigger_bokka_check_updates(&mut self, cx: &mut Context<Self>) {
        if self.bokka_models.core.check_in_flight {
            return;
        }
        self.bokka_models.core.check_in_flight = true;
        self.bokka_models.core.banner = None;
        let rt = self.runtime.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let bokka = vp_bokka::Bokka::from_env().map_err(|e| e.to_string())?;
                    bokka.check(true).await.map_err(|e| e.to_string())
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r);
            let _ = this.update(cx, |shell, cx| {
                match res {
                    Ok(report) => shell.bokka_models.core.record_check_report(report),
                    Err(err) => shell.bokka_models.core.record_check_error(err),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn trigger_bokka_pin(&mut self, repo_id: String, cx: &mut Context<Self>) {
        if self.bokka_models.core.is_transfer_in_flight()
            || self.world_panel.sync_in_flight
            || self.bokka_models.core.is_model_busy(&repo_id)
        {
            return;
        }
        self.bokka_models.core.cancel_rm();
        self.bokka_models.core.busy_models.insert(repo_id.clone());
        let rt = self.runtime.rt_handle.clone();
        let lock = Arc::clone(&self.bokka_models.config_write_lock);
        let target = repo_id.clone();
        cx.spawn(async move |this, cx| {
            let res = async {
                let _guard = lock.lock().await;
                rt.spawn_blocking(move || -> Result<(BokkaOverview, String), String> {
                    let bokka = vp_bokka::Bokka::from_env().map_err(|e| e.to_string())?;
                    let pin = bokka.pin(&target, None).map_err(|e| e.to_string())?;
                    let ov = load_overview_blocking(bokka.env());
                    Ok((ov, format!("Pin 完了: {}", pin.repo_id)))
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
            }
            .await;
            let _ = this.update(cx, |shell, cx| {
                shell.bokka_models.core.busy_models.remove(&repo_id);
                match res {
                    Ok((ov, msg)) => {
                        shell.world_panel.set_overview(ov);
                        shell.bokka_models.core.banner = Some(BokkaModelsBanner::success(msg));
                    }
                    Err(err) => {
                        shell.bokka_models.core.banner =
                            Some(BokkaModelsBanner::error(format!("Pin 失敗: {err}")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn trigger_bokka_unpin(&mut self, repo_id: String, cx: &mut Context<Self>) {
        if self.bokka_models.core.is_transfer_in_flight()
            || self.world_panel.sync_in_flight
            || self.bokka_models.core.is_model_busy(&repo_id)
        {
            return;
        }
        self.bokka_models.core.cancel_rm();
        self.bokka_models.core.busy_models.insert(repo_id.clone());
        let rt = self.runtime.rt_handle.clone();
        let lock = Arc::clone(&self.bokka_models.config_write_lock);
        let target = repo_id.clone();
        cx.spawn(async move |this, cx| {
            let res = async {
                let _guard = lock.lock().await;
                rt.spawn_blocking(move || -> Result<(BokkaOverview, String), String> {
                    let bokka = vp_bokka::Bokka::from_env().map_err(|e| e.to_string())?;
                    let unpin = bokka.unpin(&target).map_err(|e| e.to_string())?;
                    let ov = load_overview_blocking(bokka.env());
                    Ok((ov, format!("Unpin 完了: {}", unpin.repo_id)))
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
            }
            .await;
            let _ = this.update(cx, |shell, cx| {
                shell.bokka_models.core.busy_models.remove(&repo_id);
                match res {
                    Ok((ov, msg)) => {
                        shell.world_panel.set_overview(ov);
                        shell.bokka_models.core.banner = Some(BokkaModelsBanner::success(msg));
                    }
                    Err(err) => {
                        shell.bokka_models.core.banner =
                            Some(BokkaModelsBanner::error(format!("Unpin 失敗: {err}")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn trigger_bokka_rm_confirmed(&mut self, target: String, cx: &mut Context<Self>) {
        if self.bokka_models.core.is_transfer_in_flight() || self.world_panel.sync_in_flight {
            self.bokka_models.core.cancel_rm();
            self.bokka_models.core.banner = Some(BokkaModelsBanner::info(
                "転送中はモデルを削除できません。停止または完了後に実行してください。",
            ));
            cx.notify();
            return;
        }
        if !self.bokka_models.core.take_confirmed_rm(&target) {
            return;
        }
        if self.bokka_models.core.is_model_busy(&target) {
            return;
        }
        self.bokka_models.core.busy_models.insert(target.clone());
        let rt = self.runtime.rt_handle.clone();
        let lock = Arc::clone(&self.bokka_models.config_write_lock);
        let rm_target = target.clone();
        cx.spawn(async move |this, cx| {
            let res = async {
                let _guard = lock.lock().await;
                rt.spawn_blocking(move || -> Result<(BokkaOverview, String), String> {
                    let bokka = vp_bokka::Bokka::from_env().map_err(|e| e.to_string())?;
                    let rm = bokka.rm(&rm_target, false).map_err(|e| e.to_string())?;
                    let ov = load_overview_blocking(bokka.env());
                    Ok((ov, format!("削除完了: {}", rm.target)))
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
            }
            .await;
            let _ = this.update(cx, |shell, cx| {
                shell.bokka_models.core.busy_models.remove(&target);
                match res {
                    Ok((ov, msg)) => {
                        shell.bokka_models.core.lab_selected_models.remove(&target);
                        shell.world_panel.set_overview(ov);
                        shell.bokka_models.core.banner = Some(BokkaModelsBanner::success(msg));
                    }
                    Err(err) => {
                        shell.bokka_models.core.banner =
                            Some(BokkaModelsBanner::error(format!("削除失敗: {err}")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

// ── 描画 ────────────────────────────────────────────────────────────────────────────────────

/// Bokka Base ヘッダー直下の 3 タブバー（`Overview` / `Models (N)` / `Lab`）。
pub(crate) fn render_bokka_base_tabs(
    active_tab: BokkaBaseTab,
    model_count: usize,
    lab_count: usize,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let mut bar = div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS))
        .pb(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle));

    for tab in BokkaBaseTab::ALL {
        let selected = tab == active_tab;
        let bg = to_rgba(if selected {
            theme.brand_primary_subtle
        } else {
            theme.surface_surface
        });
        let border = to_rgba(if selected {
            theme.brand_primary
        } else {
            theme.surface_border_subtle
        });
        let fg = to_rgba(if selected {
            theme.text_primary
        } else {
            theme.text_secondary
        });
        let icon_color = to_hsla(if selected {
            theme.brand_primary
        } else {
            theme.text_tertiary
        });
        let weight = if selected {
            gpui::FontWeight::BOLD
        } else {
            gpui::FontWeight::NORMAL
        };

        let mut chip = div()
            .id(SharedString::from(format!("bokka-base-tab-{}", tab.id())))
            .cursor_pointer()
            .px(logical_px(tokens::SPACING_S))
            .py(logical_px(5.0))
            .rounded(logical_px(tokens::RADIUS_S))
            .border_1()
            .border_color(border)
            .bg(bg)
            .flex()
            .items_center()
            .gap(logical_px(6.0))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .font_weight(weight)
            .text_color(fg)
            .hover(move |s| if selected { s } else { s.bg(hover_bg) })
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.select_bokka_base_tab(tab, cx);
            }))
            .child(
                CreoIcon::new(tab.icon())
                    .size(CreoIconSize::Xs)
                    .color(icon_color),
            )
            .child(tab.label());

        if tab == BokkaBaseTab::Models {
            chip = chip.child(
                CreoPill::new(SharedString::from(format!("{model_count}")))
                    .variant(if selected {
                        CreoPillVariant::Brand
                    } else {
                        CreoPillVariant::Neutral
                    })
                    .size(CreoPillSize::S),
            );
        } else if tab == BokkaBaseTab::Lab && lab_count > 0 {
            chip = chip.child(
                CreoPill::new(SharedString::from(format!("{lab_count}")))
                    .variant(if selected {
                        CreoPillVariant::Brand
                    } else {
                        CreoPillVariant::Neutral
                    })
                    .size(CreoPillSize::S),
            );
        }

        bar = bar.child(chip);
    }

    bar.into_any_element()
}

/// `Models` タブ本体（Pin & Pull フォーム・カタログチップ・進捗バー・チャット / Embedding モデル一覧）。
pub(crate) fn render_bokka_models_tab(
    shell: &VpShell,
    overview: &BokkaOverview,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> Vec<AnyElement> {
    let core = &shell.bokka_models.core;
    let transfer_in_flight = core.is_transfer_in_flight() || shell.world_panel.sync_in_flight;
    let mut sections: Vec<AnyElement> = Vec::new();

    // 操作結果バナー
    if let Some(banner) = core.banner.as_ref() {
        let (icon, accent) = match banner.tone {
            BokkaModelsBannerTone::Info => (CreoIconName::Info, theme.semantic_info),
            BokkaModelsBannerTone::Success => (CreoIconName::Check, theme.semantic_success),
            BokkaModelsBannerTone::Error => (CreoIconName::Warning, theme.semantic_error),
        };
        sections.push(
            div()
                .id("bokka-models-banner")
                .w_full()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(accent))
                .bg(to_rgba(theme.surface_bg_subtle))
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            div().flex_shrink_0().child(
                                CreoIcon::new(icon)
                                    .size(CreoIconSize::Xs)
                                    .color(to_hsla(accent)),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(banner.message.clone())),
                        ),
                )
                .child(
                    div().flex_shrink_0().child(
                        CreoButton::new("bokka-models-banner-dismiss", "閉じる")
                            .variant(CreoButtonVariant::Ghost)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(|shell, _ev, _win, cx| {
                                shell.bokka_models.core.banner = None;
                                cx.notify();
                            })),
                    ),
                )
                .into_any_element(),
        );
    }

    // 転送進捗バー & キャンセル
    if let Some(progress) = core.transfer_progress.as_ref() {
        let fraction = progress.progress_fraction();
        let percent = progress.progress_percent();
        let model_step = progress
            .model_total
            .filter(|&total| total > 0)
            .map(|total| format!(" ({}/{total})", progress.model_index.max(1).min(total)))
            .unwrap_or_default();
        let target_label = progress
            .current_repo_id
            .as_deref()
            .unwrap_or("準備中")
            .to_string();
        let file_line = match progress.current_file.as_deref() {
            Some(file) => {
                if let Some(sz) = progress.current_file_size {
                    format!("{file} ({}) · {}", format_bytes(sz), progress.phase_label)
                } else {
                    format!("{file} · {}", progress.phase_label)
                }
            }
            None => progress.phase_label.clone(),
        };

        let progress_card = CreoSurface::new()
            .elevation(SurfaceElevation::Card)
            .padding(SurfacePadding::M)
            .map_div(|d| {
                d.w_full()
                    .flex()
                    .flex_col()
                    .gap(logical_px(tokens::SPACING_XS))
            })
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_S))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_XS))
                            .min_w_0()
                            .child(
                                CreoIcon::new(CreoIconName::ArrowsClockwise)
                                    .size(CreoIconSize::Xs)
                                    .color(to_hsla(theme.brand_primary)),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(to_rgba(theme.text_primary))
                                    .truncate()
                                    .child(SharedString::from(format!(
                                        "{}{model_step}",
                                        progress.kind.heading()
                                    ))),
                            )
                            .child(
                                CreoPill::new(SharedString::from(format!("{percent}%")))
                                    .variant(CreoPillVariant::Info)
                                    .size(CreoPillSize::S),
                            ),
                    )
                    .child(
                        CreoButton::new("bokka-models-transfer-cancel", "停止")
                            .variant(CreoButtonVariant::Secondary)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(|shell, _ev, _win, cx| {
                                shell.cancel_bokka_transfer(cx);
                            })),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(logical_px(6.0))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .bg(to_rgba(theme.surface_bg_subtle))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(gpui::relative(fraction))
                            .bg(to_rgba(theme.brand_primary)),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_S))
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(format!("{target_label} · {file_line}"))),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(SharedString::from(progress.bytes_summary())),
                    ),
            );
        sections.push(progress_card.into_any_element());
    }

    // Pin & Pull フォーム + おすすめカタログチップ + Check Updates / Sync
    let input_empty = shell
        .bokka_models
        .repo_input
        .read(cx)
        .text()
        .trim()
        .is_empty();
    let check_in_flight = core.check_in_flight;
    let hover_bg = to_rgba(theme.surface_bg_emphasis);

    let mut catalog_chips = div()
        .w_full()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("おすすめカタログ:"),
        );
    for (idx, &cat_id) in recommended_catalog_ids().iter().enumerate() {
        let fill_id = cat_id.to_string();
        catalog_chips = catalog_chips.child(
            div()
                .id(SharedString::from(format!("bokka-models-catalog-{idx}")))
                .cursor_pointer()
                .px(logical_px(8.0))
                .py(logical_px(3.0))
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .bg(to_rgba(theme.surface_surface))
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |shell, _ev, win, cx| {
                    shell.set_bokka_repo_input(&fill_id, win, cx);
                }))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(cat_id),
        );
    }

    let form_card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_S))
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoIcon::new(CreoIconName::PushPin)
                                .size(CreoIconSize::S)
                                .color(to_hsla(theme.text_secondary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child("Pin & Pull"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoButton::new(
                                "bokka-models-check-updates",
                                if check_in_flight {
                                    "確認中…"
                                } else {
                                    "Check Updates"
                                },
                            )
                            .variant(CreoButtonVariant::Secondary)
                            .size(CreoButtonSize::S)
                            .disabled(check_in_flight)
                            .on_click(cx.listener(
                                |shell, _ev, _win, cx| {
                                    shell.trigger_bokka_check_updates(cx);
                                },
                            )),
                        )
                        .child(
                            CreoButton::new(
                                "bokka-models-sync",
                                if transfer_in_flight {
                                    "転送中…"
                                } else {
                                    "Sync"
                                },
                            )
                            .variant(if overview.pins_synced {
                                CreoButtonVariant::Secondary
                            } else {
                                CreoButtonVariant::Primary
                            })
                            .size(CreoButtonSize::S)
                            .disabled(transfer_in_flight)
                            .on_click(cx.listener(
                                |shell, _ev, _win, cx| {
                                    shell.trigger_bokka_sync_with_progress(cx);
                                },
                            )),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(shell.bokka_models.repo_input.clone()),
                )
                .child(
                    CreoButton::new("bokka-models-pin-and-pull", "Pin & Pull")
                        .variant(CreoButtonVariant::Primary)
                        .size(CreoButtonSize::S)
                        .disabled(transfer_in_flight || input_empty)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.trigger_bokka_pin_and_pull(cx);
                        })),
                ),
        )
        .child(catalog_chips)
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("*-GGUF は複数ファイルを含むため、LM Studio 等で Q4_K_M 等を 1 本入れると軽量です"),
        );
    sections.push(form_card.into_any_element());

    // モデル一覧（チャット / Embedding — 単一正本: world_center::split_models_by_kind）
    let (chat_models, embed_models) = super::world_center::split_models_by_kind(&overview.models);

    let mut list_body = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_M));

    if overview.models.is_empty() {
        list_body = list_body.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("モデルが未配置です（Pin & Pull または Sync で既定モデルを荷揚げします）"),
        );
    } else {
        if !chat_models.is_empty() {
            let mut group = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_secondary))
                        .child(SharedString::from(format!(
                            "チャットモデル一覧 ({})",
                            chat_models.len()
                        ))),
                );
            for (idx, row) in chat_models.iter().enumerate() {
                group = group.child(render_interactive_model_row(
                    format!("bokka-models-chat-{idx}"),
                    row,
                    true,
                    shell,
                    theme,
                    cx,
                ));
            }
            list_body = list_body.child(group);
        }
        if !embed_models.is_empty() {
            let mut group = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_secondary))
                        .child(SharedString::from(format!(
                            "Embedding モデル一覧 ({})",
                            embed_models.len()
                        ))),
                );
            for (idx, row) in embed_models.iter().enumerate() {
                group = group.child(render_interactive_model_row(
                    format!("bokka-models-embed-{idx}"),
                    row,
                    false,
                    shell,
                    theme,
                    cx,
                ));
            }
            list_body = list_body.child(group);
        }
    }

    let models_card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_S))
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoIcon::new(CreoIconName::Cpu)
                                .size(CreoIconSize::S)
                                .color(to_hsla(theme.text_secondary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(format!(
                                    "モデル一覧（チャット / Embedding） ({})",
                                    overview.models.len()
                                ))),
                        ),
                )
                .child(
                    CreoPill::new(if overview.pins_synced {
                        "同期済み"
                    } else {
                        "未同期あり"
                    })
                    .variant(if overview.pins_synced {
                        CreoPillVariant::Success
                    } else {
                        CreoPillVariant::Warning
                    })
                    .size(CreoPillSize::S),
                ),
        )
        .child(list_body);
    sections.push(models_card.into_any_element());

    sections
}

fn render_interactive_model_row(
    id: String,
    row: &ModelRow,
    is_chat: bool,
    shell: &VpShell,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let core = &shell.bokka_models.core;
    let check_entry = row
        .repo_id
        .as_deref()
        .and_then(|rid| core.check_results.get(rid));
    let (badge_label, badge_variant) = model_row_badge(row, check_entry);
    let size_text = if row.bytes > 0 {
        format_bytes(row.bytes)
    } else {
        "—".to_string()
    };
    let lab_key = model_lab_key(row);
    let lab_selected = core.is_lab_selected(&lab_key);
    let pinned = is_pinned_row(row);
    let repo_id_opt = row.repo_id.clone();
    let rm_target_opt = effective_rm_target(row);
    let transfer_in_flight = core.is_transfer_in_flight() || shell.world_panel.sync_in_flight;
    let row_busy = repo_id_opt
        .as_deref()
        .is_some_and(|r| core.is_model_busy(r))
        || rm_target_opt
            .as_deref()
            .is_some_and(|t| core.is_model_busy(t));
    let mutate_disabled = row_busy || transfer_in_flight;
    let hover_bg = to_rgba(theme.surface_bg_emphasis);

    let mut actions = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS));

    let is_translation = is_translation_model_row(row);
    let lab_selectable = is_lab_selectable_row(row);

    if is_chat && !is_translation {
        if lab_selectable {
            let toggle_key = lab_key.clone();
            let chip_bg = to_rgba(if lab_selected {
                theme.brand_primary_subtle
            } else {
                theme.surface_surface
            });
            let chip_border = to_rgba(if lab_selected {
                theme.brand_primary
            } else {
                theme.surface_border_subtle
            });
            let chip_fg = to_rgba(if lab_selected {
                theme.text_primary
            } else {
                theme.text_secondary
            });
            actions = actions.child(
                div()
                    .id(SharedString::from(format!("{id}-lab-toggle")))
                    .cursor_pointer()
                    .px(logical_px(8.0))
                    .py(logical_px(4.0))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .border_1()
                    .border_color(chip_border)
                    .bg(chip_bg)
                    .hover(move |s| if lab_selected { s } else { s.bg(hover_bg) })
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.toggle_bokka_lab_model(&toggle_key, cx);
                    }))
                    .flex()
                    .items_center()
                    .gap(logical_px(4.0))
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(chip_fg)
                    .child(
                        CreoIcon::new(if lab_selected {
                            CreoIconName::Check
                        } else {
                            CreoIconName::Plus
                        })
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(if lab_selected {
                            theme.brand_primary
                        } else {
                            theme.text_tertiary
                        })),
                    )
                    .child(if lab_selected {
                        "Lab 比較中"
                    } else {
                        "Lab 比較"
                    }),
            );
        } else {
            actions = actions.child(
                CreoButton::new(SharedString::from(format!("{id}-lab-disabled")), "Lab 比較")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .disabled(true),
            );
        }

        let try_model_id = lab_key.clone();
        let try_disabled = is_try_chat_disabled(row);
        actions = actions.child(
            CreoButton::new(SharedString::from(format!("{id}-try-chat")), "Chat で試す")
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .disabled(try_disabled)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.try_bokka_model_in_chat(&try_model_id, cx);
                })),
        );
    }

    // Pin / Unpin
    if let Some(rid) = repo_id_opt {
        if pinned {
            actions = actions.child(
                CreoButton::new(SharedString::from(format!("{id}-unpin")), "Unpin")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .disabled(mutate_disabled)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.trigger_bokka_unpin(rid.clone(), cx);
                    })),
            );
        } else {
            actions = actions.child(
                CreoButton::new(SharedString::from(format!("{id}-pin")), "Pin")
                    .variant(CreoButtonVariant::Secondary)
                    .size(CreoButtonSize::S)
                    .disabled(mutate_disabled)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.trigger_bokka_pin(rid.clone(), cx);
                    })),
            );
        }
    } else {
        actions = actions.child(
            CreoButton::new(SharedString::from(format!("{id}-pin-disabled")), "Pin")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .disabled(true),
        );
    }

    // Rm（二段階インライン確認）
    if let Some(target) = rm_target_opt {
        if core.is_confirming_rm(&target) {
            let confirm_target = target.clone();
            actions = actions
                .child(
                    CreoButton::new(SharedString::from(format!("{id}-rm-confirm")), "削除する")
                        .variant(CreoButtonVariant::Danger)
                        .size(CreoButtonSize::S)
                        .disabled(mutate_disabled)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.trigger_bokka_rm_confirmed(confirm_target.clone(), cx);
                        })),
                )
                .child(
                    CreoButton::new(SharedString::from(format!("{id}-rm-cancel")), "キャンセル")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.bokka_models.core.cancel_rm();
                            cx.notify();
                        })),
                );
        } else {
            actions = actions.child(
                CreoButton::new(SharedString::from(format!("{id}-rm")), "Rm")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .disabled(mutate_disabled)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.bokka_models.core.request_rm(&target);
                        cx.notify();
                    })),
            );
        }
    }

    let mut meta_line = div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(theme.text_tertiary))
        .child(SharedString::from(format!("source: {}", row.source)))
        .child(SharedString::from("·"))
        .child(SharedString::from(size_text));

    if let Some(entry) = check_entry
        && let Some(msg) = entry.message.as_deref().filter(|s| !s.is_empty())
    {
        meta_line = meta_line
            .child(SharedString::from("·"))
            .child(SharedString::from(msg.to_string()));
    }

    div()
        .id(SharedString::from(id))
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .rounded(logical_px(tokens::RADIUS_S))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .bg(to_rgba(theme.surface_surface))
        .flex()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_S))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(logical_px(2.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .min_w_0()
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(to_rgba(theme.text_primary))
                                .truncate()
                                .child(SharedString::from(row.name.clone())),
                        )
                        .child(
                            CreoPill::new(badge_label)
                                .variant(badge_variant)
                                .size(CreoPillSize::S),
                        )
                        .when(is_translation, |d| {
                            d.child(
                                CreoPill::new("翻訳専用")
                                    .variant(CreoPillVariant::Neutral)
                                    .size(CreoPillSize::S),
                            )
                        })
                        .when(is_stored_only_row(row), |d| {
                            d.child(
                                CreoPill::new("保存のみ")
                                    .variant(CreoPillVariant::Neutral)
                                    .size(CreoPillSize::S),
                            )
                        }),
                )
                .child(meta_line),
        )
        .child(actions)
        .into_any_element()
}

/// `Lab` タブ本体（`bokka_lab.rs` のモデル比較ラボ実装へ委譲）。
pub(crate) fn render_bokka_lab_tab(
    shell: &VpShell,
    overview: &BokkaOverview,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> Vec<AnyElement> {
    super::bokka_lab::render_bokka_lab_tab(shell, overview, theme, cx)
}

/// `CreoScrollList`（`flex_col` + `overflow_y_scroll`）の直接の子要素が
/// Taffy 既定の `flex_shrink: 1` で縦に潰されないよう保護するラッパー。
#[must_use]
pub(crate) fn bokka_scroll_child_wrapper(item: AnyElement) -> gpui::Div {
    div().w_full().min_w_0().flex_shrink_0().child(item)
}

/// Bokka Base ページ内で各タブ用の `CreoScrollList` を返す際に使用するスクロールハンドル。
#[must_use]
pub(crate) fn render_bokka_tab_scroll(
    id: &'static str,
    scroll: &ScrollHandle,
    children: Vec<AnyElement>,
) -> AnyElement {
    let wrapped: Vec<AnyElement> = children
        .into_iter()
        .map(|item| bokka_scroll_child_wrapper(item).into_any_element())
        .collect();
    CreoScrollList::new(id)
        .gap(CreoListGap::M)
        .padding(SurfacePadding::L)
        .track_scroll(scroll)
        .children(wrapped)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, repo_id: Option<&str>, pill: ModelPill, source: &str) -> ModelRow {
        ModelRow {
            name: name.to_string(),
            repo_id: repo_id.map(str::to_string),
            pill,
            bytes: 1_000,
            source: source.to_string(),
        }
    }

    #[test]
    fn bokka_base_tab_defaults_and_switches_cleanly() {
        let mut core = BokkaModelsCore::default();
        assert_eq!(core.active_tab, BokkaBaseTab::Overview);
        core.request_rm("pfnet/plamo-embedding-1b");

        core.select_tab(BokkaBaseTab::Models);
        assert_eq!(core.active_tab, BokkaBaseTab::Models);
        assert!(core.is_confirming_rm("pfnet/plamo-embedding-1b"));

        // 別タブへ移ると削除確認状態は安全にクリアされる
        core.select_tab(BokkaBaseTab::Lab);
        assert_eq!(core.active_tab, BokkaBaseTab::Lab);
        assert!(!core.is_confirming_rm("pfnet/plamo-embedding-1b"));
    }

    #[test]
    fn lab_selection_seeds_top_two_and_toggles() {
        let mut core = BokkaModelsCore::default();
        let active = vec![
            "pfnet/plamo-3-0.8b-fin-instruct".to_string(),
            "pfnet/Qwen3-1.7B-pfn-qfin".to_string(),
            "pfnet/plamo-3-translate-2b".to_string(),
            "qwen3.8-27b-mlx".to_string(),
        ];
        core.sync_lab_selection_to_active(&active);
        assert_eq!(core.lab_selected_models.len(), 2);
        assert!(core.is_lab_selected("pfnet/plamo-3-0.8b-fin-instruct"));
        assert!(core.is_lab_selected("pfnet/Qwen3-1.7B-pfn-qfin"));
        assert!(!core.is_lab_selected("pfnet/plamo-3-translate-2b"));

        // 手動で解除 → 別 Active モデルを追加後に再同期してもユーザー操作を上書きしない
        assert!(!core.toggle_lab_model("pfnet/Qwen3-1.7B-pfn-qfin"));
        assert!(core.toggle_lab_model("qwen3.8-27b-mlx"));
        core.sync_lab_selection_to_active(&active);
        assert!(!core.is_lab_selected("pfnet/Qwen3-1.7B-pfn-qfin"));
        assert!(core.is_lab_selected("qwen3.8-27b-mlx"));
    }

    #[test]
    fn lab_selection_tracks_active_changes_and_dedups_keys() {
        let mut core = BokkaModelsCore::default();
        let active = vec![
            "qwen3.8-27b-mlx".to_string(),
            "qwen3.8-27b-mlx".to_string(),
            "google/gemma-4-e4b".to_string(),
            "openai/gpt-oss-20b".to_string(),
            "qwen/qwen2.5-coder-14b".to_string(),
            "llama-3.2-3b".to_string(),
        ];

        // Active 1 件 → 複数件増加・重複キー・片方アンロードに追従する
        core.sync_lab_selection_to_active(&["qwen3.8-27b-mlx".to_string()]);
        assert_eq!(core.lab_selected_models.len(), 1);
        assert!(core.is_lab_selected("qwen3.8-27b-mlx"));

        core.sync_lab_selection_to_active(&active);
        assert_eq!(core.lab_selected_models.len(), 2);
        assert!(core.is_lab_selected("qwen3.8-27b-mlx"));
        assert!(core.is_lab_selected("google/gemma-4-e4b"));

        // 片方アンロードされたら残った Active + 次の Active へ自動更新
        core.sync_lab_selection_to_active(&[
            "qwen3.8-27b-mlx".to_string(),
            "openai/gpt-oss-20b".to_string(),
        ]);
        assert_eq!(core.lab_selected_models.len(), 2);
        assert!(core.is_lab_selected("qwen3.8-27b-mlx"));
        assert!(core.is_lab_selected("openai/gpt-oss-20b"));
        assert!(!core.is_lab_selected("google/gemma-4-e4b"));

        // ユーザーが手動で切り替えた後は、その Active モデルが生きている限り上書きしない
        let mut core2 = BokkaModelsCore::default();
        core2.sync_lab_selection_to_active(&active);
        assert!(!core2.toggle_lab_model("google/gemma-4-e4b"));
        assert!(core2.toggle_lab_model("llama-3.2-3b"));
        assert!(core2.lab_selection_user_touched);
        core2.sync_lab_selection_to_active(&active);
        assert!(core2.is_lab_selected("qwen3.8-27b-mlx"));
        assert!(core2.is_lab_selected("llama-3.2-3b"));
        assert!(!core2.is_lab_selected("google/gemma-4-e4b"));
    }

    #[test]
    fn stored_only_and_try_chat_disabled_distinguish_loaded_rows() {
        let pin_synced = row(
            "pfnet/plamo-3-0.8b-fin-instruct",
            Some("pfnet/plamo-3-0.8b-fin-instruct"),
            ModelPill::Synced,
            "pin",
        );
        assert!(is_stored_only_row(&pin_synced));
        assert!(is_try_chat_disabled(&pin_synced));

        let shelter_unmanaged = row("local-sf", None, ModelPill::Unmanaged, "shelter");
        assert!(is_stored_only_row(&shelter_unmanaged));
        assert!(is_try_chat_disabled(&shelter_unmanaged));

        let gguf_unloaded = row("local/qwen3-4b.gguf", None, ModelPill::Unmanaged, "gguf");
        assert!(!is_stored_only_row(&gguf_unloaded));
        assert!(is_try_chat_disabled(&gguf_unloaded));

        let mmproj_active = row("mmproj-qwen3-4b.gguf", None, ModelPill::Active, "server");
        assert!(is_try_chat_disabled(&mmproj_active));

        let pin_active = row(
            "pfnet/plamo-3-0.8b-fin-instruct",
            Some("pfnet/plamo-3-0.8b-fin-instruct"),
            ModelPill::Active,
            "pin",
        );
        assert!(!is_stored_only_row(&pin_active));
        assert!(!is_try_chat_disabled(&pin_active));

        let server_active = row("qwen3.8-27b-mlx", None, ModelPill::Active, "server");
        assert!(!is_stored_only_row(&server_active));
        assert!(!is_try_chat_disabled(&server_active));

        let pin_not_installed = row(
            "pfnet/plamo-3-0.8b-fin-instruct",
            Some("pfnet/plamo-3-0.8b-fin-instruct"),
            ModelPill::NotInstalled,
            "pin",
        );
        assert!(!is_stored_only_row(&pin_not_installed));
        assert!(is_try_chat_disabled(&pin_not_installed));

        let translate_active = row("plamo-2-translate", None, ModelPill::Active, "server");
        assert!(is_translation_model_row(&translate_active));
        assert!(!is_lab_selectable_row(&translate_active));
        assert!(is_try_chat_disabled(&translate_active));

        let translate_pin_synced = row(
            "pfnet/plamo-3-translate-2b",
            Some("pfnet/plamo-3-translate-2b"),
            ModelPill::Synced,
            "pin",
        );
        assert!(is_translation_model_row(&translate_pin_synced));
        assert!(is_stored_only_row(&translate_pin_synced));
        assert!(!is_lab_selectable_row(&translate_pin_synced));
        assert!(is_try_chat_disabled(&translate_pin_synced));
    }

    #[test]
    fn sync_lab_selection_to_active_prunes_unloaded_and_translation_models() {
        let mut core = BokkaModelsCore::default();
        // 手動で未ロードと翻訳専用が入ってしまった状態を再現
        core.toggle_lab_model("pfnet/plamo-3-0.8b-fin-instruct");
        core.toggle_lab_model("plamo-2-translate");
        core.toggle_lab_model("qwen3.8-27b-mlx");

        let active = vec![
            "qwen3.8-27b-mlx".to_string(),
            "google/gemma-4-e4b".to_string(),
            "plamo-2-translate".to_string(),
        ];
        // 未ロード・翻訳専用だけ prune され、有効な手動選択 qwen3.8-27b-mlx は残る
        core.sync_lab_selection_to_active(&active);
        assert_eq!(core.lab_selected_models.len(), 1);
        assert!(core.is_lab_selected("qwen3.8-27b-mlx"));
        assert!(!core.is_lab_selected("pfnet/plamo-3-0.8b-fin-instruct"));
        assert!(!core.is_lab_selected("plamo-2-translate"));

        // ユーザーが手動で全解除した場合（prune が起きない）は勝手に再補充しない
        core.toggle_lab_model("qwen3.8-27b-mlx");
        assert!(core.lab_selected_models.is_empty());
        core.sync_lab_selection_to_active(&active);
        assert!(core.lab_selected_models.is_empty());

        // 選択中モデルがアンロードされて prune により空になったら、他の Active で既定補充
        core.toggle_lab_model("old-model-unloaded");
        core.sync_lab_selection_to_active(&active);
        assert_eq!(core.lab_selected_models.len(), 2);
        assert!(core.is_lab_selected("qwen3.8-27b-mlx"));
        assert!(core.is_lab_selected("google/gemma-4-e4b"));

        // Active が 0 件なら未ロードモデルをシードせず空になる
        let mut fresh = BokkaModelsCore::default();
        fresh.sync_lab_selection_to_active(&[]);
        assert!(fresh.lab_selected_models.is_empty());

        // 手動トグル後 → 一時的な Active 空区間（瞬断・入れ替え中） → Active 復帰で再シードされる
        let mut transient = BokkaModelsCore::default();
        transient.sync_lab_selection_to_active(&active);
        assert!(!transient.toggle_lab_model("google/gemma-4-e4b"));
        assert!(transient.lab_selection_user_touched);
        assert!(transient.is_lab_selected("qwen3.8-27b-mlx"));
        // 1 フレームだけ Active が空になる（全件 prune される）
        transient.sync_lab_selection_to_active(&[]);
        assert!(transient.lab_selected_models.is_empty());
        // Active 復帰時は空のまま固着せず既定補充される
        transient.sync_lab_selection_to_active(&active);
        assert_eq!(transient.lab_selected_models.len(), 2);
        assert!(transient.is_lab_selected("qwen3.8-27b-mlx"));
        assert!(transient.is_lab_selected("google/gemma-4-e4b"));
        // その後ユーザーが意図的に全解除したときは勝手に再シードしない
        transient.toggle_lab_model("qwen3.8-27b-mlx");
        transient.toggle_lab_model("google/gemma-4-e4b");
        assert!(transient.lab_selected_models.is_empty());
        transient.sync_lab_selection_to_active(&active);
        assert!(transient.lab_selected_models.is_empty());
    }

    #[test]
    fn bokka_scroll_child_wrapper_disables_flex_shrink() {
        let mut wrapper = bokka_scroll_child_wrapper(div().into_any_element());
        let style = wrapper.style();
        assert_eq!(style.flex_shrink, Some(0.0));
        assert_eq!(style.min_size.width, Some(gpui::px(0.0).into()));
    }

    #[test]
    fn two_step_rm_confirmation_requires_matching_confirmed_target() {
        let mut core = BokkaModelsCore::default();
        assert!(!core.take_confirmed_rm("pfnet/plamo-embedding-1b"));

        core.request_rm("pfnet/plamo-embedding-1b");
        assert!(core.is_confirming_rm("pfnet/plamo-embedding-1b"));
        assert!(!core.take_confirmed_rm("pfnet/other-model"));
        assert!(core.is_confirming_rm("pfnet/plamo-embedding-1b"));

        core.cancel_rm();
        assert!(!core.take_confirmed_rm("pfnet/plamo-embedding-1b"));

        core.request_rm("pfnet/plamo-embedding-1b");
        assert!(core.take_confirmed_rm("pfnet/plamo-embedding-1b"));
        assert!(!core.is_confirming_rm("pfnet/plamo-embedding-1b"));
        assert!(!core.take_confirmed_rm("pfnet/plamo-embedding-1b"));
    }

    #[test]
    fn transfer_progress_bytes_percent_cancel_and_concurrency_guard() {
        let mut core = BokkaModelsCore::default();
        let (generation, cancel) = core
            .begin_transfer(
                ModelTransferKind::Pull {
                    repo_id: "pfnet/plamo-3-0.8b-fin-instruct".into(),
                },
                Some(1),
            )
            .expect("first transfer starts");
        // 実行中は重複開始不可
        assert!(core.begin_transfer(ModelTransferKind::Sync, None).is_none());

        assert!(core.apply_transfer_event(
            generation,
            TransferProgressUpdate::ModelStarted {
                repo_id: "pfnet/plamo-3-0.8b-fin-instruct".into(),
                file_count: 2,
                total_bytes: 1_000,
            }
        ));
        assert!(core.apply_transfer_event(
            generation,
            TransferProgressUpdate::FileDownloading {
                repo_id: "pfnet/plamo-3-0.8b-fin-instruct".into(),
                path: "weights.safetensors".into(),
                size: Some(750),
            }
        ));
        assert_eq!(
            core.transfer_progress.as_ref().unwrap().progress_percent(),
            0
        );
        assert!(core.apply_transfer_event(
            generation,
            TransferProgressUpdate::FileDone {
                repo_id: "pfnet/plamo-3-0.8b-fin-instruct".into(),
                path: "weights.safetensors".into(),
                size: 750,
            }
        ));
        let prog = core.transfer_progress.as_ref().unwrap();
        assert_eq!(prog.progress_percent(), 75);
        assert_eq!(prog.bytes_summary(), "750 B / 1000 B");

        // キャンセルすると AtomicBool が立ち、後続イベントは無視され再開始できる
        assert!(core.cancel_transfer());
        assert!(cancel.load(Ordering::Acquire));
        assert!(!core.is_transfer_in_flight());
        assert!(!core.apply_transfer_event(
            generation,
            TransferProgressUpdate::FileDone {
                repo_id: "pfnet/plamo-3-0.8b-fin-instruct".into(),
                path: "config.json".into(),
                size: 250,
            }
        ));
        assert!(!core.finish_transfer(generation, BokkaModelsBanner::success("stale")));
        assert!(core.begin_transfer(ModelTransferKind::Sync, None).is_some());
    }

    #[test]
    fn progress_fraction_falls_back_to_file_count_and_clamps() {
        let mut prog = ModelTransferProgress::new(ModelTransferKind::Sync, Some(2));
        prog.apply(TransferProgressUpdate::ModelStarted {
            repo_id: "org/m".into(),
            file_count: 4,
            total_bytes: 0,
        });
        assert_eq!(prog.progress_percent(), 0);
        prog.apply(TransferProgressUpdate::FileSkipped {
            repo_id: "org/m".into(),
            path: "a".into(),
            size: 0,
        });
        prog.apply(TransferProgressUpdate::FileDone {
            repo_id: "org/m".into(),
            path: "b".into(),
            size: 0,
        });
        assert_eq!(prog.progress_percent(), 50);
        assert_eq!(prog.bytes_summary(), "2 / 4 ファイル");
    }

    #[test]
    fn repo_id_validation_and_row_helpers_work_properly() {
        assert_eq!(
            validate_repo_id("  pfnet/plamo-3-0.8b-fin-instruct  "),
            Ok("pfnet/plamo-3-0.8b-fin-instruct".to_string())
        );
        assert!(validate_repo_id("").is_err());
        assert!(validate_repo_id("no-slash").is_err());
        assert!(validate_repo_id("../etc/passwd").is_err());

        let pinned_synced = row(
            "pfnet/plamo-embedding-1b",
            Some("pfnet/plamo-embedding-1b"),
            ModelPill::Synced,
            "pin",
        );
        assert!(is_embed_model_row(&pinned_synced));
        assert!(is_pinned_row(&pinned_synced));
        assert_eq!(
            effective_rm_target(&pinned_synced),
            Some("pfnet/plamo-embedding-1b".into())
        );
        assert_eq!(
            model_row_badge(&pinned_synced, None),
            ("Synced", CreoPillVariant::Info)
        );
        let update_entry = CheckEntry {
            repo_id: "pfnet/plamo-embedding-1b".into(),
            revision: "main".into(),
            pinned: true,
            status: CheckStatus::UpdateAvailable,
            local_sha: Some("aaa".into()),
            remote_sha: Some("bbb".into()),
            remote_total_bytes: Some(123),
            remote_file_count: Some(2),
            message: None,
        };
        assert_eq!(
            model_row_badge(&pinned_synced, Some(&update_entry)),
            ("Update", CreoPillVariant::Warning)
        );

        let not_installed = row(
            "pfnet/plamo-3-0.8b-fin-instruct",
            Some("pfnet/plamo-3-0.8b-fin-instruct"),
            ModelPill::NotInstalled,
            "pin",
        );
        assert!(!is_embed_model_row(&not_installed));
        assert!(effective_rm_target(&not_installed).is_none());
        assert_eq!(
            model_row_badge(&not_installed, None),
            ("Not synced", CreoPillVariant::Warning)
        );

        let gguf = row("local/model.gguf", None, ModelPill::Active, "gguf");
        assert!(effective_rm_target(&gguf).is_none());
        assert_eq!(
            model_row_badge(&gguf, None),
            ("Loaded", CreoPillVariant::Success)
        );
    }

    #[test]
    fn validate_repo_id_rejects_overlong_input_and_banner_truncates() {
        let overlong = format!("org/{}", "a".repeat(MAX_REPO_ID_LEN));
        let err = validate_repo_id(&overlong).expect_err("overlong repo_id must be rejected");
        assert!(err.contains("長すぎます"));
        assert!(err.chars().count() < 120);

        let long_msg = "x".repeat(MAX_BANNER_MESSAGE_CHARS + 50);
        let banner = BokkaModelsBanner::error(long_msg);
        assert_eq!(banner.message.chars().count(), MAX_BANNER_MESSAGE_CHARS + 1);
        assert!(banner.message.ends_with('…'));
    }

    #[test]
    fn lab_seed_excludes_mmproj_and_embeddings_and_transfer_expands_total_bytes() {
        let mut core = BokkaModelsCore::default();
        let mixed = vec![
            "mmproj-model-f16.gguf".to_string(),
            "BAAI/bge-m3".to_string(),
            "intfloat/e5-small".to_string(),
            "BAAI/bge-reranker-base".to_string(),
            "pfnet/plamo-3-0.8b-fin-instruct".to_string(),
            "pfnet/Qwen3-1.7B-pfn-qfin".to_string(),
            "pfnet/plamo-3-translate-2b".to_string(),
        ];
        core.sync_lab_selection_to_active(&mixed);
        assert_eq!(core.lab_selected_models.len(), 2);
        assert!(core.is_lab_selected("pfnet/plamo-3-0.8b-fin-instruct"));
        assert!(core.is_lab_selected("pfnet/Qwen3-1.7B-pfn-qfin"));

        // 合計サイズ超過時も completed_bytes <= total_bytes が保たれ、total_bytes が拡張される
        let mut prog = ModelTransferProgress::new(ModelTransferKind::Sync, Some(1));
        prog.apply(TransferProgressUpdate::ModelStarted {
            repo_id: "org/m".into(),
            file_count: 2,
            total_bytes: 500,
        });
        prog.apply(TransferProgressUpdate::FileDone {
            repo_id: "org/m".into(),
            path: "a.bin".into(),
            size: 600,
        });
        assert_eq!(prog.completed_bytes, 600);
        assert_eq!(prog.total_bytes, 600);
        assert_eq!(prog.progress_percent(), 100);
        prog.apply(TransferProgressUpdate::FileSkipped {
            repo_id: "org/m".into(),
            path: "b.bin".into(),
            size: 200,
        });
        assert_eq!(prog.completed_bytes, 800);
        assert_eq!(prog.total_bytes, 800);
        assert_eq!(prog.bytes_summary(), "800 B / 800 B");
    }

    #[test]
    fn fail_stale_transfer_recovers_only_matching_active_generation() {
        let mut core = BokkaModelsCore::default();
        let (gen1, _cancel1) = core
            .begin_transfer(ModelTransferKind::Sync, None)
            .expect("sync starts");
        // 別世代は無視
        assert!(!core.fail_stale_transfer(gen1 + 1, BokkaModelsBanner::error("wrong")));
        assert!(core.is_transfer_in_flight());

        // 同一世代が未決済なら復旧する
        assert!(core.fail_stale_transfer(gen1, BokkaModelsBanner::error("worker died")));
        assert!(!core.is_transfer_in_flight());
        assert_eq!(
            core.banner.as_ref().map(|b| b.message.as_str()),
            Some("worker died")
        );

        // 既に完了/復旧済みなら二重適用しない
        assert!(!core.fail_stale_transfer(gen1, BokkaModelsBanner::error("dup")));
    }

    #[test]
    fn sync_chain_guard_cancels_unfinished_run_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let store = vp_chains::ChainStore::at(tmp.path().to_path_buf());
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let run = vp_chains::driver::begin_external(
            &store,
            &repo_root,
            vp_chains::driver::BeginRequest {
                chain_id: BOKKA_SYNC_CHAIN_ID.to_string(),
                label: Some("Bokka Base · Sync".to_string()),
                phases: vec!["Check Pins".into(), "Sync Models".into()],
                slot: Some("bokka-sync".to_string()),
                ttl_secs: Some(BOKKA_SYNC_LEASE_SECS),
                notify_to: None,
                max_rounds: None,
            },
        )
        .unwrap();
        {
            let _guard = SyncChainGuard::new(store.clone(), Some(run.run_id.clone()));
            // finish/fail せずに drop（abort/panic 相当）
        }
        let reloaded = store.load(&run.run_id).unwrap();
        assert_eq!(reloaded.state, vp_chains::ChainRunState::Cancelled);
    }
}
