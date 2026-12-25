#[derive(Debug, Clone)]
pub enum AppEvent {
    FleetFeedback(serde_json::Value),
    ActionsRefreshResult(crate::generated::sidebar_ipc::ActionsRefreshResult),
    LocalUrlsResult(crate::generated::sidebar_ipc::LocalUrlsResult),
    ReposLoaded(Vec<crate::daemon_wire::RepoInfo>),
    ReposError(String),
    ActivityUpdate {
        snap: Box<crate::pane::ActivitySnapshot>,
        poll_gen: u64,
    },
    SidebarIpc(String),
    /// `resp` が mpsc なのは AppEvent の Clone derive と両立させるため（oneshot は Clone 不可）。
    EditorCommand {
        op: String,
        field_id: Option<String>,
        value: Option<serde_json::Value>,
        resp: tokio::sync::mpsc::UnboundedSender<String>,
    },
    MenuClicked(muda::MenuId),
    LanesLoaded {
        repo_path: String,
        lanes: Vec<crate::daemon_wire::LaneInfo>,
        /// `None` なら受け手は前回値を保つ — 既定値に落とすと起点を指定済の repo で ⭐ が明滅する。
        origin: Option<String>,
    },
    LanesError {
        repo_path: String,
        message: String,
    },
    LaneRespawnFailed {
        address: String,
    },
    UpdateFlowPhase(bool),
    AuthFlowPhase(crate::flows::auth::AuthPhase),
    UpdateCheckResult(crate::generated::sidebar_ipc::UpdateCheckResult),
    WireHistoryResult {
        address: String,
        payload: serde_json::Value,
    },
    /// キャンセルは `None` = 既存値を保持（「空にした」と取り違えると設定が黙って消える）。
    SettingsRepoRootPicked(Option<String>),
    /// `None` = daemon に届かなかった（未設定の空 object とは UI の出し方が違う）。
    /// `seq` は window ごとの FIFO キュー発行順、`client_seq` は WebView 側の操作番号（settings:result へエコーして楽観更新の後着上書きを防ぐ）。
    SettingsDaemonFetched {
        seq: u64,
        client_seq: i64,
        fetched: Option<serde_json::Value>,
    },
    OscNotification {
        lane: String,
        code: u32,
    },
    SubCreateResult {
        repo_path: String,
        name: String,
        error: Option<String>,
    },
    AgentsResult {
        repo_path: String,
        agents: Vec<crate::daemon_wire::AgentInfo>,
        error: Option<String>,
    },
    VoiceStart {
        lane: String,
        session: u32,
    },
    VoiceStop {
        lane: String,
        session: u32,
    },
    VoiceResult {
        lane: String,
        session: u32,
        result: Result<String, String>,
    },
    ResolveSessionTitles,
    CodeList {
        lane: String,
    },
    CodeRead {
        lane: String,
        rel_path: String,
    },
    CodeEntriesResult {
        lane: String,
        entries: Vec<crate::file_explorer::Entry>,
        truncated: bool,
    },
    LanePrsFetch {
        lane: String,
    },
    LanePrsResult {
        lane: String,
        payload: serde_json::Value,
    },
    CodeFileResult {
        lane: String,
        rel_path: String,
        payload: serde_json::Value,
    },
    CanvasMessage {
        repo_path: String,
        message: serde_json::Value,
    },
    MidiUseCommand {
        payload: serde_json::Value,
    },
    MidiUseResult {
        payload: serde_json::Value,
    },
    DeviceEvent {
        payload: serde_json::Value,
    },
    UsageUpdated(crate::usage::UsageSnapshot),
    /// `midi-pins.json` の中身が変わった（書き手はこの app 自身のこともある）。
    MidiPinsChanged(serde_json::Value),
    BoardMutate {
        method: String,
        body: serde_json::Value,
    },
    BoardMutateFailed {
        method: String,
        /// 操作した Board item（`item_id` を持つ操作だけ。実行中表示の解除に使う）
        item_id: Option<String>,
        error: String,
    },
    /// Board 操作の成功（実行中表示を解く。`item_id` を持つ操作だけ送る）
    BoardMutateDone {
        method: String,
        item_id: Option<String>,
    },
    /// Board item が参照する Creo memory を Creo Web で開く（URL は daemon に引く）
    BoardCreoOpen {
        memory_id: String,
    },
    /// Board の Browser 子 WebView がページ遷移した（URL バー同期と item 別 URL 保持用）
    BoardBrowserNavigated {
        item_id: String,
        epoch: u64,
        url: String,
    },
    BoardRead {
        repo_path: String,
        lane: Option<String>,
    },
    BoardReadResult {
        repo_path: String,
        lane: Option<String>,
        payload: serde_json::Value,
    },
    TerminalOutput {
        lane: String,
        session: u32,
        data: String,
        live: bool,
    },
    TerminalWrite {
        lane: String,
        session: u32,
        data: String,
    },
    TerminalResize {
        lane: String,
        session: u32,
        cols: u16,
        rows: u16,
    },
    ConversationEvent {
        lane: String,
        event: serde_json::Value,
        session: u32,
    },
    ConversationCodexInput {
        lane: String,
        session: u32,
        thread_id: String,
        request_id: String,
        action: serde_json::Value,
    },
    ConversationSubmit {
        request_id: String,
        lane: String,
        prompt: String,
        session: Option<u32>,
        images: Vec<serde_json::Value>,
    },
    ConversationRespond {
        lane: String,
        request_id: String,
        session: Option<u32>,
        answers: Option<serde_json::Value>,
        behavior: Option<String>,
        message: Option<String>,
    },
    ConversationInterrupt {
        lane: String,
        session: Option<u32>,
    },
    ConversationSetPermissionMode {
        lane: String,
        mode: String,
        session: Option<u32>,
    },
    /// 宛先は引数で運ぶ — 「focus してから送る」分割はレースになる。
    SessionSetMode {
        lane: String,
        session: u32,
        mode: String,
    },
    SessionModeApplied {
        lane: String,
        session: u32,
        mode: String,
    },
    ConsoleNewSession {
        lane: String,
        engine: Option<String>,
        mode: Option<String>,
    },
    ConsoleNewSessionFailed {
        lane: String,
        error: String,
    },
    ConsoleSwitchRoot {
        lane: String,
        session: u64,
        prev_root: Option<u32>,
    },
    ConsoleSwitchRootFailed {
        lane: String,
        attempted_session: u64,
        prev_root: Option<u32>,
        error: String,
    },
    /// session 名の保存を daemon に依頼する（sidebar は楽観更新済み）。
    SessionSetTitle {
        lane: String,
        session: u32,
        title: Option<String>,
        prev_title: Option<String>,
    },
    SessionSetTitleFailed {
        lane: String,
        session: u32,
        attempted: Option<String>,
        prev_title: Option<String>,
        error: String,
    },
    ConversationSetSettings {
        lane: String,
        session: u64,
        settings: serde_json::Value,
        request_id: Option<String>,
    },
    ConversationDemandStart {
        lane: String,
    },
    ConversationSessionFocus {
        lane: String,
        session: u32,
    },
    ConversationSessionRemove {
        lane: String,
        session: u32,
    },
    /// 会話を分岐する。`message_id` は起点の応答（無ければ最新）、`to_lane` は新しい Sub-lane で開くか。
    ConversationFork {
        lane: String,
        session: u32,
        message_id: Option<String>,
        to_lane: bool,
    },
    /// 分岐の結果。Ok は開いた先の lane。
    ConversationForkFinished {
        lane: String,
        session: u32,
        to_lane: bool,
        result: Result<String, String>,
    },
    AgentsFetch {
        lane: String,
        req: Option<String>,
    },
    Agents {
        lane: String,
        payload: serde_json::Value,
        req: Option<String>,
    },
    DebugLogWatch {
        source: String,
    },
    PaneStow {
        lane: String,
        state: serde_json::Value,
    },
    /// 確定時のみ送られる（pointermove ごとだと session.json を resize 頻度で書くことになる）。
    ShellLayout {
        sidebar_width: f64,
        sidebar_form: String,
        right_sidebar_open: bool,
        right_sidebar_pct: Option<f64>,
        rrail_drawer_width: Option<f64>,
    },
    DebugLogUnwatch,
    /// `generation` で退場直前の旧 tail が送った残 chunk を棄てる。
    DebugLogChunk {
        source: String,
        reset: bool,
        lines: Vec<String>,
        generation: u64,
    },
}
