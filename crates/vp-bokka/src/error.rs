use std::path::PathBuf;

use thiserror::Error;

/// `vp-bokka` の全操作で返す構造化エラー。
#[derive(Debug, Error)]
pub enum BokkaError {
    #[error("不正な repo_id '{raw}': {reason}（'<org>/<model>' の形式で指定してください）")]
    InvalidRepoId { raw: String, reason: String },

    #[error("不正な revision '{raw}': {reason}")]
    InvalidRevision { raw: String, reason: String },

    #[error("不正なターゲット名 '{raw}': {reason}")]
    InvalidTargetName { raw: String, reason: String },

    #[error("危険なリモートファイルパス '{path}' を拒否しました: {reason}")]
    UnsafeRemotePath { path: String, reason: String },

    #[error("パス '{path}' は許可されたルート '{root}' の外に出ます")]
    PathEscape { path: PathBuf, root: PathBuf },

    #[error("bokka.kdl の解析に失敗しました ({path}): {message}")]
    ConfigParse { path: PathBuf, message: String },

    #[error("ホームディレクトリを解決できません（VP_BOKKA_MODELS_DIR で明示してください）")]
    HomeDirUnavailable,

    #[error(
        "モデル '{repo_id}' へのアクセスが拒否されました (HTTP {status})。\n  対象 URL: {url}\n  Gated リポジトリの場合はブラウザでライセンスに同意し、環境変数 HF_TOKEN（または HUGGING_FACE_HUB_TOKEN）を設定してください。"
    )]
    GatedOrUnauthorized {
        repo_id: String,
        status: u16,
        url: String,
    },

    #[error("Hugging Face API エラー (HTTP {status}) [{url}]: {message}")]
    HttpStatus {
        status: u16,
        url: String,
        message: String,
    },

    #[error("HTTP 通信エラー [{url}]: {source}")]
    HttpTransport {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    #[error("Hugging Face API レスポンスの解析に失敗しました [{url}]: {message}")]
    ApiParse { url: String, message: String },

    #[error("Range レジューム応答が不正です [{url}]: {message}")]
    InvalidRangeResponse { url: String, message: String },

    #[error("ファイルサイズ不一致 ({path}): 期待={expected} bytes, 実測={actual} bytes")]
    SizeMismatch {
        path: String,
        expected: u64,
        actual: u64,
    },

    #[error("SHA-256 不一致 ({path}): 期待={expected}, 実測={actual}")]
    ChecksumMismatch {
        path: String,
        expected: String,
        actual: String,
    },

    #[error("モデル '{target}' は山小屋に見つかりません ({path})")]
    ModelNotFound { target: String, path: PathBuf },

    #[error(
        "'{target}' ({path}) は bokka 管理対象 (.bokka.json なし) ではありません。削除するには --force を指定してください"
    )]
    UnmanagedModel { target: String, path: PathBuf },

    #[error("不正な Bokka ID '{raw}': {reason}")]
    InvalidCompanionId { raw: String, reason: String },

    #[error("Bokka '{id}' の設定が不正です: {message}")]
    InvalidCompanion { id: String, message: String },

    #[error("Bokka '{id}' は見つかりません")]
    CompanionNotFound { id: String },

    #[error("予定 '{id}': {message}")]
    InvalidSchedule { id: String, message: String },

    #[error("予定 '{id}' は見つかりません")]
    ScheduleNotFound { id: String },

    #[error("{file} は読み込んだ後に変更されています")]
    CompanionConflict { file: String },

    #[error("{file} は長いため、Bokka が全文を読めていません")]
    CompanionPartialRead { file: String },

    #[error("{file} が上限サイズ（{max} bytes）を超えています")]
    CompanionFileTooLarge { file: String, max: u64 },

    #[error("{file} が UTF-8 ではありません")]
    CompanionDocNotUtf8 { file: String },

    #[error("I/O エラー ({context}): {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },

    #[error("JSON シリアライズ/デシリアライズ失敗 ({context}): {source}")]
    Json {
        context: String,
        #[source]
        source: serde_json::Error,
    },
}

pub type Result<T> = std::result::Result<T, BokkaError>;
