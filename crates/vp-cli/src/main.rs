use anyhow::Result;
use clap::{Parser, Subcommand};

use vantage_point::cli::{self, parse_debug_env};
use vantage_point::commands;
use vantage_point::config::Config;
use vantage_point::mcp;

#[cfg(feature = "midi")]
use commands::midi::MidiCommands;
use commands::pane::PaneCommands;
use vp_cli::lane;

#[derive(Parser)]
#[command(name = "vp")]
#[command(version)]
#[command(about = "Vantage Point Agent - AI協働開発プラットフォーム")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// 全 Process + daemon を一括再起動
    #[command(alias = "ra")]
    RestartAll,
    /// 稼働中のインスタンス一覧
    #[command(alias = "list")]
    Ps,
    /// session の「今なにを」を 1 行で報告（now-line、doc 51 §1 A3b）。
    /// 宛先は env（VP_REPO / VP_LANE / VP_SESSION_KEY）から自動導出 — AI が自分の
    /// shell tool からサブタスクの切れ目ごとに打つ想定
    Now {
        /// 「今なにを」の 1 行（例: "panic 箇所を特定中"）
        text: String,
        /// lane address または個体ハンドル（"<repo>/lead" / "<agent>@<3文字>" / "ses_..."）
        #[arg(long)]
        lane: Option<String>,
        /// session key または個体ハンドル（`<u32>` / `<agent>@<3文字>` / `ses_...`、省略時 VP_SESSION_KEY → root）
        #[arg(long)]
        session: Option<String>,
    },
    /// repos.kdl を現実と同期 — ghost repo (dir 実在せず) を除去
    Sync,
    /// 登録 repo を横断して整理整頓 — `.vp/` の規約外・孤児 worktree・回収できる lane・
    /// scratch の期限切れ・使っていない agy の会話・plugin の衛生診断と branch 掃除を描く。既定は読むだけ、`--apply` で回収
    Tidy(commands::tidy::TidyArgs),
    /// 設定と登録済みrepoを表示 / user 設定の読み書き（`vp config set …`）
    Config {
        /// 省略時は従来どおり「設定と登録 repo の表示」。
        #[command(subcommand)]
        cmd: Option<commands::config::ConfigCommands>,
    },
    /// MCPサーバーとして起動（stdio JSON-RPC）
    Mcp,
    /// self-update: GitHub Releasesから最新バイナリに更新
    Update {
        /// チェックのみ（適用しない）
        #[arg(long)]
        check: bool,
    },
    /// board 操作（コンテンツ表示・クリア・item 削除）
    #[command(subcommand)]
    Pane(PaneCommands),

    /// daemon 管理 — 全 Process を統括する常駐プロセス
    ///
    /// 旧 `vp main` alias は撤去 (main は lane 役割名に確定、語の衝突回避)。
    Daemon {
        /// 待ち受けポート番号（サブコマンド省略時に使用）
        #[arg(short, long, default_value_t = cli::daemon_port())]
        port: u16,
        /// サブコマンド（省略時は start として動作）
        #[command(subcommand)]
        command: Option<commands::daemon::DaemonCommands>,
    },

    /// wire accumulation messaging — `watch` (long-poll subscribe) / `send` / `watch-supervised` を提供。
    /// Claude Code Monitor の subscription source として使う想定 (wiremsg R5-2)。
    #[command(subcommand)]
    Wire(commands::wire::WireCommands),

    /// event log — agent の episodic memory（doc 27 §5-3）。
    ///
    /// `vp events [--since N]` で log 表示、`vp events emit --kind K` で push。
    /// build/test/lane lifecycle 等を agent の行動間に配り blind を解消する。
    Events(commands::events::EventsArgs),

    /// Chronista 共通 1 行 KDL v2 ログの横断 reader（`~/.local/state/chronista/log/*.kdl.log`）
    Logs(commands::logs::LogsArgs),

    /// Chronista 監視基盤のヘルス & ログ集計（Live Snapshot + 派生 SQLite 索引）
    Stats(commands::stats::StatsArgs),

    /// dev-flow primitives — lead × sub × Memory orchestration の core 操作
    ///
    /// `vp flow handoff <name> --task-spec <file or ->` で sub 作成 + wire_send + nudge を atomic に。
    /// `vp flow progress` で並列 sub の git status + 未読 wire を 1 view で表示。
    /// MCP tool (`mcp__vantage-point__flow_handoff` / `flow_progress`) と同 semantics。
    #[command(subcommand)]
    Flow(commands::flow::FlowCommands),

    /// MIDIハードウェア操作
    #[cfg(feature = "midi")]
    #[command(subcommand)]
    Midi(MidiCommands),

    /// SurrealDB デーモン管理
    #[command(subcommand)]
    Db(commands::db::DbCommands),

    /// Chains — 明示定義の chain（`.vp.kdl` の chain / `.vp/chains/*.luau`）を一覧・隔離実行（design 98）
    #[command(subcommand)]
    Chain(commands::chain::ChainCommands),

    /// 歩荷くん — ローカル SLM / Embedding を Hugging Face から山小屋 (~/.cache/vpcode/models/) へ荷揚げ・台帳管理（design 99）
    #[command(subcommand)]
    Bokka(commands::bokka::BokkaCommands),

    /// 保存済みの別 session を起こさずに観測する
    #[command(subcommand)]
    Observe(commands::observation::ObservationCommands),

    /// Sub Lane 管理（旧 vp ws、Phase 1 で統合）
    #[command(subcommand, alias = "ws", alias = "workspace")]
    Lane(LaneCommands),

    /// 登録 repo 管理 — daemon に直接 Unison RPC (add/remove/rename/enable/disable/reorder/list)
    #[command(subcommand)]
    Repos(commands::repos::ReposCommands),

    /// vp-app GUI 管理 (Mac 主軸切替: Rust + wry + xterm.js + creo-ui)
    #[command(subcommand)]
    App(commands::app::AppCommands),

    /// Creo ID 認証 — `vp auth login` / `vp auth logout` / `vp auth status`
    #[command(subcommand)]
    Auth(commands::auth::AuthCommands),

    /// Remote Machine（LAN / Tailscale 越しの接続）— `vp remote status` / `pair` / `revoke`
    #[command(subcommand)]
    Remote(commands::remote::RemoteCommands),

    /// Window screenshot — vp-app window を PNG 保存 (canonical screenshot 機構)
    #[command(alias = "screenshot")]
    Shot {
        /// 出力 path (default: <state>/scratch/shots/shot-latest.png)
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
        /// owner process name (default: vp-app)
        #[arg(short, long, default_value = "vp-app")]
        window: String,
        /// 候補 window の n 番目 (0-based、 default: 0 = frontmost)
        #[arg(short, long)]
        index: Option<usize>,
        /// title 部分一致でさらに絞り込む
        #[arg(short, long)]
        title: Option<String>,
        /// list mode: capture せず候補一覧を表示
        #[arg(long)]
        list: bool,
        /// 矩形 capture: "x,y,w,h" (screen 座標、 logical px)
        #[arg(long)]
        rect: Option<String>,
        /// 名付き region: sidebar / main / full (window 内 sub-region に解決)
        #[arg(long)]
        region: Option<String>,
        /// 時系列 capture mode: --interval + (--count or --duration) を一緒に指定
        #[arg(long)]
        series: bool,
        /// frame 間隔 (ex: "200ms" / "0.5s" / "1s")、 series mode 必須
        #[arg(long, default_value = "200ms")]
        interval: String,
        /// frame 数 (count or duration のどちらか必須)
        #[arg(long)]
        count: Option<u32>,
        /// 撮影時間 (ex: "5s" / "10s")、 count と排他
        #[arg(long)]
        duration: Option<String>,
        /// series 出力 dir (default: <state>/scratch/shots/series-{unix-ts}/)
        #[arg(long)]
        output_dir: Option<std::path::PathBuf>,
        /// layout で frame を 1 枚に compose: "MxN" / "vertical" (= "v") / "horizontal" (= "h")
        /// 出力 path は --output で指定 (未指定時 <output_dir>/composed.png)
        #[arg(long)]
        layout: Option<String>,
    },
}

/// Sub Lane コマンド（lane library への薄い wrapper）
#[derive(Subcommand)]
enum LaneCommands {
    /// Lane に残るローカルリンク集（CLI・MCP・サイドバー共通）
    Url {
        /// Lane 名 または repo/Lane。省略時は cwd から解決
        #[arg(long, global = true)]
        lane: Option<String>,
        #[command(subcommand)]
        operation: lane::urls::Operation,
    },
    /// 新しい Sub Lane を作成（worktree add + symlink + setup）
    New {
        /// Sub 名（= branch-step の slug `[a-z0-9-]+`）
        name: String,
        /// 作成するブランチ名。省略時は `wip/<name>`（branch-step: 枝名 = 段、slug = lane 名）
        branch: Option<String>,
        /// 既存 sub を上書き
        #[arg(long, short)]
        force: bool,
        /// 隔離方式: worktree (default、 main の .git 共有) / clone (独立 .git、 escape hatch)
        #[arg(long, value_enum, default_value = "worktree")]
        isolation: lane::commands::Isolation,
        /// worktree の分岐元 ref（未 push の local branch も可）。省略時は
        /// sub-files.kdl の base-ref → origin/HEAD → main
        #[arg(long)]
        base: Option<String>,
        /// lane の claude model alias（例: 'opus' / 'sonnet' / 'haiku'）を記録する。
        /// ⚠ `vp lane new` / `fork` の worktree は engine を起こさない（design 96 §4）ので、今は読む側が無い。
        /// engine 付きの lane は GUI / `vp flow handoff` で作り、model はそちらで指定する
        #[arg(long)]
        model: Option<String>,
    },
    /// 現在の dirty state を新しい Sub Lane に fork
    Fork {
        /// Sub 名（= branch-step の slug `[a-z0-9-]+`）
        name: String,
        /// 作成するブランチ名。省略時は `wip/<name>`（branch-step）
        branch: Option<String>,
        /// 既存 sub を上書き
        #[arg(long, short)]
        force: bool,
        /// 隔離方式: worktree (default) / clone (独立 .git、 escape hatch)
        #[arg(long, value_enum, default_value = "worktree")]
        isolation: lane::commands::Isolation,
        /// worktree の分岐元 ref（未 push の local branch も可）。省略時は
        /// sub-files.kdl の base-ref → origin/HEAD → main
        #[arg(long)]
        base: Option<String>,
        /// lane の claude model alias（例: 'opus' / 'sonnet' / 'haiku'）を記録する。
        /// ⚠ `vp lane new` / `fork` の worktree は engine を起こさない（design 96 §4）ので、今は読む側が無い。
        /// engine 付きの lane は GUI / `vp flow handoff` で作り、model はそちらで指定する
        #[arg(long)]
        model: Option<String>,
    },
    /// Sub Lane 一覧
    ///
    /// default は `<name>\t<branch>\t<path>` の tab-separated 簡易出力 (= fs scan、 repo 不要)。
    /// `--detail` で repo `/api/lanes` を query して MCP `list_lanes` 同等の JSON (= state /
    /// agent / pid / cwd / sub_status / mailbox_addresses 付き) を出力する (= repo 稼働中のみ)。
    #[command(alias = "list")]
    Ls {
        /// repo `/api/lanes` から MCP list_lanes 同等の詳細 JSON を取得して出力
        #[arg(long)]
        detail: bool,
    },
    /// Sub Lane のパスを表示
    Path {
        /// Sub 名
        name: String,
    },
    /// Sub Lane を削除
    Rm {
        /// 削除する Sub 名（--all 指定時は不要）
        name: Option<String>,
        /// 全 Sub Lane を削除
        #[arg(long)]
        all: bool,
        /// 確認なしで強制削除
        #[arg(long, short)]
        force: bool,
    },
    /// 全 Sub Lane の状態表示
    Status,
    /// branch が default branch (origin/HEAD) に merge 済の Sub Lane を削除（squash merge も検出）
    ///
    /// 判定は Repo Host（`host::farewell`）が 3 値（削除可能 / 保持 / 要判断）で出す。
    /// 要判断が続いている lane には「何回連続・初回いつ」が付く (doc 44 §7.5 の帳簿)。
    Cleanup {
        /// 確認なしで強制削除
        #[arg(long, short)]
        force: bool,
    },
    /// この repo の見送りの記録を新しい順に表示する (doc 44 §7.5、Repo Host の帳簿)
    ///
    /// 「いつ何を見送ったか」と「判断待ちがいつから何回続いているか」。帳簿は daemon が
    /// 専有する db/machine にあるので daemon 稼働が前提。
    History {
        /// 表示件数の上限 (0 = 無制限)
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// 現 repo の vp-app の active Lane を切り替える (= mcp__switch_lane の CLI pair、Unison-native)
    ///
    /// `name` は lane token: 'lead' (lead lane) or sub 名 (例: 'feat-api')。現 repo の
    /// local repo に `SwitchLane` を投げ、canvas channel 経由で vp-app がその lane を active 化する。
    /// 該当 repo の repo が稼働している必要あり。unknown lane は vp-app 受信側で no-op。
    Switch {
        /// active 化する lane token ('main' or sub 名)
        name: String,
    },
    /// この lane の最後の CC session id を表示 (R3-b、 conversation spawn の --resume 用)
    ///
    /// repo / lane は flag 優先、 無ければ VP_REPO / VP_LANE env から導出。
    /// 未記録 / env 不足なら何も出力せず exit 0 (caller は空文字で fallback 判定)。
    /// id の書き手は UserPromptSubmit hook (`vp wire hook-check`)。
    LastSession {
        /// repo 名 (省略時 VP_REPO env)
        #[arg(long)]
        repo: Option<String>,
        /// lane label: main / sub 名 (省略時 VP_LANE env)
        #[arg(long)]
        lane: Option<String>,
    },
    /// resume 失敗の観測記録 (`||` chain 中継専用 — 記録して常に exit 1)
    ///
    /// tui type-ahead `claude --resume 'X' … || vp lane resume-failed 'X' || claude …` から
    /// 呼ばれる。repo / lane は VP_REPO / VP_LANE env から導出。記録に失敗しても exit 1
    /// (chain の fresh fallback を止めない)。手動実行は想定しない。
    ResumeFailed {
        /// 失敗した resume 対象 (session id or 'continue')
        attempted: String,
    },
    /// lane console の現在画面を読む (tmux decoupling: 旧 `vp tmux capture` の後継)
    ///
    /// repo の slot ごとの Term grid (TermAttach) を render して返す。tmux 不要。
    /// doc 46 P5: slot は lane に 1 枚ではなく session ごと。`--session` で同居する別の
    /// console を読む (省略時は root = lane の代表)。枚数は `vp lane slots` で判る。
    Capture {
        /// lane address ("<repo>/lead" / "<repo>/sub/<name>") または個体ハンドル ("<agent>@<3文字>" / "ses_...")
        lane: Option<String>,
        /// lane address 明示（--session と同時検証したい場合など）
        #[arg(long = "lane", conflicts_with = "lane")]
        lane_flag: Option<String>,
        /// 読む slot の session key または個体ハンドル（`<u32>` / `<agent>@<3文字>` / `ses_...`、省略時 root）
        #[arg(long)]
        session: Option<String>,
    },
    /// lane が持つ console slot の一覧を表示 (doc 46 P5 — slot は session ごと)
    ///
    /// repo の in-memory な slot 実体を読む (session key / pid / 生死 / root か)。
    /// 「今この lane に端末が何枚あるか」を UI を通さずに確認する口。
    Slots {
        /// lane address ("<repo>/root" / "<repo>/sub/<name>")
        lane: String,
    },
    /// session の名前を変える（GUI のダブルクリック編集・chat の `/rename` と同じ正本）
    ///
    /// 名前は sidebar の CURRENT / PROCESSINGS / pin、Workspace ヘッダ、⌘K に出る。
    /// lane 内から呼ぶと自分の lane / session が対象（`VP_REPO` / `VP_LANE` / `VP_SESSION_KEY`）。
    /// 空文字または `--clear` で既定名（lead / slug）に戻す。
    /// `--auto` は歩荷くんに今の会話から日本語タイトル（15 文字以内）を付けさせる。頭脳は既定がローカル SLM で、
    /// `vp bokka role session-naming --brain` でクラウドを選んでいると会話の断片が外部へ送られる。
    Rename {
        /// 新しい名前（1 行・最大 80 文字に詰める）
        title: Option<String>,
        /// lane address（"<repo>/lead" / "<repo>/lane/<name>" / "<agent>@<3文字>"）。省略時は現在の lane
        #[arg(long)]
        lane: Option<String>,
        /// 対象 session（`<u32>` / `<agent>@<3文字>` / `ses_...`、省略時は自分の lane なら自分の session、`--lane` 指定時や外なら focused）
        #[arg(long)]
        session: Option<String>,
        /// 名前を外して既定名に戻す
        #[arg(long, conflicts_with = "title")]
        clear: bool,
        /// 歩荷くんの頭脳で会話から日本語タイトルを付ける（手動の名前は --force の時だけ上書き）
        #[arg(long, conflicts_with_all = ["title", "clear"])]
        auto: bool,
        /// --auto で手動の名前（Manual）も上書きする
        #[arg(long, requires = "auto")]
        force: bool,
        /// --auto の候補を表示するだけで保存しない
        #[arg(long, requires = "auto")]
        dry_run: bool,
        /// session:title Chain の phase（collect / infer / apply）。Chain から呼ぶ時に使う
        #[arg(long, requires = "auto", value_parser = ["collect", "infer", "apply"])]
        stage: Option<String>,
        /// session:title Chain の apply 段で前段の候補名をそのまま保存する
        #[arg(long, requires = "auto", hide = true)]
        proposed: Option<String>,
    },
    /// lane に console (slot) をもう 1 枚立てる (doc 46 P5 — 非 root session の producer)
    ///
    /// **新しい session を採番**してそこに console を立てる (doc 46 §1.5「Pane は必ず新しい
    /// session id で始まる」= session ↔ Pane は 1:1)。root (lane の代表 / mailbox の主) は
    /// 動かないので、既存の console はそのまま生き続ける。読むのは `vp lane capture --session`。
    SlotNew {
        /// lane address ("<repo>/root" / "<repo>/sub/<name>")
        lane: String,
        /// engine (agent 名: claude / codex / grok / opencode / agy / muse / shell。省略時は現 root の engine)
        #[arg(long)]
        agent: Option<String>,
    },
    /// lane の console (slot) を 1 枚閉じる ([`SlotNew`](LaneCommands::SlotNew) の対)
    ///
    /// GUI の名札 ✕ と**同じ動詞** (`conversation_session_remove`)。session を registry から取り除き、
    /// 実体 (PtySlot / chat engine) は reconcile が畳む (doc 53 §12.4)。replay も破棄される。
    /// **root は閉じられない** (lane の代表 = mailbox の主。素に戻すのは `vp lane restart --fresh`)。
    SlotClose {
        /// lane address ("<repo>/lead" / "<repo>/sub/<name>") または個体ハンドル ("<agent>@<3文字>" / "ses_...")
        lane: Option<String>,
        /// lane address 明示
        #[arg(long = "lane", conflicts_with = "lane")]
        lane_flag: Option<String>,
        /// 閉じる session（`<u32>` / `<agent>@<3文字>` / `ses_...`）
        #[arg(long)]
        session: Option<String>,
    },
    /// この repo の開発起点 lane を表示 / 設定する (doc 44 D4、Repo Host の帳簿)
    ///
    /// 引数なしで現在の起点を表示。lane 名を渡すとその lane を起点に指定する。
    /// 指定は **帳簿のポインタ書き換えだけ** — cwd も active lane も engine も動かない (D5)。
    /// 未指定なら予約名 `lead` が起点（従来挙動）。daemon (Daemon) 稼働が前提。
    Origin {
        /// 起点にする lane 名 (省略時は現在の起点を表示)
        name: Option<String>,
    },
    /// lane の claude / shell に text + Enter を注入。宛先が Chat session なら engine に 1 ターンとして送る (旧 `vp tmux send-keys` / `vp directmsg` の後継)
    Nudge {
        /// lane address（または個体ハンドル）、`--session <handle>` 単独指定時は注入テキスト
        first: String,
        /// 注入するテキスト（Enter は自動付与、submit 意味論は repo 側 deliver_nudge）
        second: Option<String>,
        /// lane address 明示
        #[arg(long = "lane")]
        lane_flag: Option<String>,
        /// 送り先 slot の session key または個体ハンドル（`<u32>` / `<agent>@<3文字>` / `ses_...`、省略時 root）
        #[arg(long)]
        session: Option<String>,
    },
}

fn configure_process(command: &Commands) -> cli::TracingRole {
    let is_daemon_server = matches!(
        command,
        Commands::Daemon { command: None, .. }
            | Commands::Daemon {
                command: Some(commands::daemon::DaemonCommands::Start { .. }),
                ..
            }
    );
    if is_daemon_server {
        if std::env::var("VP_DAEMON_LOG_FILE").map_or(true, |v| v.trim().is_empty()) {
            let default_log = vantage_point::config::chronista_log_file("vp-daemon");
            // main 冒頭・tokio runtime 起動前の single-thread 区間なので set_var は安全
            unsafe { std::env::set_var("VP_DAEMON_LOG_FILE", &default_log) };
        }
        cli::TracingRole::Daemon
    } else {
        // daemon → lane → CLI へ継承された file writer を外す。CLI の panic も stderr へ。
        // SAFETY: main 冒頭、他スレッド起動前にだけ呼ぶ。
        unsafe { std::env::remove_var("VP_DAEMON_LOG_FILE") };
        // Rust が無視する SIGPIPE を CLI だけ既定に戻し、head 等の早期切断は静かに終了。
        // daemon はクライアント切断で死なないよう、Rust の SIG_IGN を維持する。
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
        cli::TracingRole::Cli
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Commands::Ps);
    let tracing_role = configure_process(&command);

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    vantage_point::config::migrate_legacy_paths();

    let config = Config::load().unwrap_or_default();

    let debug_mode_for_tracing = parse_debug_env().unwrap_or_default();
    cli::init_tracing(debug_mode_for_tracing, tracing_role);

    match command {
        Commands::RestartAll => commands::restart_all::execute(),
        Commands::Ps => cli::list_instances(&config),
        Commands::Now {
            text,
            lane,
            session,
        } => commands::now::report(&text, lane.as_deref(), session.as_deref(), &config),
        Commands::Sync => commands::sync::execute(),
        Commands::Tidy(args) => commands::tidy::execute(args, &config),
        Commands::Config { cmd } => match cmd {
            None => commands::config::execute(&config),
            Some(cmd) => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(commands::config::execute_settings(cmd))
            }
        },
        Commands::Mcp => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(mcp::run_mcp_server())
        }
        Commands::Update { check } => commands::update::execute(check),
        Commands::Pane(cmd) => commands::pane::execute(cmd, &config),

        Commands::Daemon { port, command } => {
            let cmd = command.unwrap_or(commands::daemon::DaemonCommands::Start { port });
            commands::daemon::execute(cmd)
        }
        #[cfg(feature = "midi")]
        Commands::Midi(cmd) => commands::midi::execute(cmd),
        Commands::Db(cmd) => commands::db::execute(cmd),

        Commands::Lane(cmd) => execute_lane(cmd),
        Commands::Chain(cmd) => commands::chain::execute(cmd),
        Commands::Bokka(cmd) => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(commands::bokka::run(cmd))
        }
        Commands::Observe(cmd) => commands::observation::execute(cmd),
        Commands::Repos(cmd) => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(commands::repos::execute(cmd))
        }
        Commands::App(cmd) => commands::app::execute(cmd),
        Commands::Auth(cmd) => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(commands::auth::execute(cmd))
        }
        Commands::Remote(cmd) => commands::remote::execute(cmd),
        Commands::Shot {
            output,
            window,
            index,
            title,
            list,
            rect,
            region,
            series,
            interval,
            count,
            duration,
            output_dir,
            layout,
        } => execute_shot(
            output, window, index, title, list, rect, region, series, interval, count, duration,
            output_dir, layout,
        ),
        Commands::Wire(cmd) => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(commands::wire::run(cmd))
        }
        Commands::Events(args) => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(commands::events::run(args))
        }
        Commands::Logs(args) => commands::logs::run(args),
        Commands::Stats(args) => commands::stats::run(args),
        Commands::Flow(cmd) => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(commands::flow::run(cmd))
        }
    }
}

#[cfg(all(test, unix))]
mod startup_tests;

#[cfg(test)]
mod logging_tests;

fn parse_duration(s: &str) -> Result<std::time::Duration, String> {
    let s = s.trim();
    if let Some(num) = s.strip_suffix("ms") {
        let n: u64 = num
            .trim()
            .parse()
            .map_err(|e| format!("bad ms value '{}': {}", num, e))?;
        Ok(std::time::Duration::from_millis(n))
    } else if let Some(num) = s.strip_suffix('s') {
        let n: f64 = num
            .trim()
            .parse()
            .map_err(|e| format!("bad s value '{}': {}", num, e))?;
        Ok(std::time::Duration::from_secs_f64(n))
    } else {
        Err(format!(
            "invalid duration '{}': expected 'Nms' / 'Ns' / 'N.Ns'",
            s
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_shot(
    output: Option<std::path::PathBuf>,
    window: String,
    index: Option<usize>,
    title: Option<String>,
    list: bool,
    rect: Option<String>,
    region: Option<String>,
    series: bool,
    interval: String,
    count: Option<u32>,
    duration: Option<String>,
    output_dir: Option<std::path::PathBuf>,
    layout: Option<String>,
) -> Result<()> {
    use vantage_point::screenshot::{
        CaptureFilter, Rect,
        compose::{Layout, compose},
        default_backend, region_for_name,
    };
    let backend = default_backend();
    let filter = CaptureFilter {
        owner: window,
        index,
        title_match: title,
    };

    if series {
        let interval_dur = parse_duration(&interval).map_err(|e| anyhow::anyhow!(e))?;
        let frame_count: u32 = match (count, duration.as_deref()) {
            (Some(c), None) => c,
            (None, Some(d)) => {
                let total = parse_duration(d).map_err(|e| anyhow::anyhow!(e))?;
                let n = (total.as_millis() / interval_dur.as_millis().max(1)) as u32;
                n.max(1)
            }
            (Some(_), Some(_)) => {
                anyhow::bail!("--series: --count と --duration は排他 (どちらか 1 つ指定)")
            }
            (None, None) => anyhow::bail!("--series は --count または --duration が必要"),
        };

        let target_rect: Rect = if let Some(rs) = rect {
            Rect::parse(&rs).map_err(|e| anyhow::anyhow!(e))?
        } else {
            let windows = backend
                .list_windows(&filter)
                .map_err(|e| anyhow::anyhow!(e))?;
            if windows.is_empty() {
                anyhow::bail!("no window with owner = {:?}", filter.owner);
            }
            let target = vantage_point::screenshot::pick_window(&windows, &filter)
                .map_err(|e| anyhow::anyhow!(e))?;
            if let Some(reg) = region {
                region_for_name(&reg, &target).ok_or_else(|| {
                    anyhow::anyhow!("unknown region {:?} (known: sidebar / main / full)", reg)
                })?
            } else {
                Rect {
                    x: target.x,
                    y: target.y,
                    w: target.width,
                    h: target.height,
                }
            }
        };

        let dir = output_dir.unwrap_or_else(|| {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            vantage_point::screenshot::default_series_dir(ts)
        });
        std::fs::create_dir_all(&dir)
            .map_err(|e| anyhow::anyhow!("mkdir {}: {}", dir.display(), e))?;

        let series_started = std::time::Instant::now();
        for i in 0..frame_count {
            let frame_path = dir.join(format!("frame-{:04}.png", i));
            backend
                .capture_rect(target_rect, Some(frame_path))
                .map_err(|e| anyhow::anyhow!(e))?;
            if i + 1 < frame_count {
                std::thread::sleep(interval_dur);
            }
        }

        let total_ms = series_started.elapsed().as_millis();
        eprintln!(
            "(series: {} frames @ {:?} interval, capture total {}ms — rect {}x{} at {},{})",
            frame_count,
            interval_dur,
            total_ms,
            target_rect.w,
            target_rect.h,
            target_rect.x,
            target_rect.y
        );

        if let Some(layout_str) = layout {
            let layout_spec = Layout::parse(&layout_str).map_err(|e| anyhow::anyhow!(e))?;
            let frame_paths: Vec<std::path::PathBuf> = (0..frame_count)
                .map(|i| dir.join(format!("frame-{:04}.png", i)))
                .collect();
            let compose_output = output.unwrap_or_else(|| dir.join("composed.png"));
            let compose_started = std::time::Instant::now();
            let (cw, ch) = compose(&frame_paths, layout_spec, &compose_output)
                .map_err(|e| anyhow::anyhow!(e))?;
            eprintln!(
                "(composed {}x{} from {} frames in {}ms — layout {})",
                cw,
                ch,
                frame_count,
                compose_started.elapsed().as_millis(),
                layout_str
            );
            println!("{}", compose_output.display());
            eprintln!("(frames remain at {})", dir.display());
        } else {
            println!("{}", dir.display());
        }
        return Ok(());
    }

    if list {
        let windows = backend
            .list_windows(&filter)
            .map_err(|e| anyhow::anyhow!(e))?;
        if windows.is_empty() {
            eprintln!(
                "(no window with owner = {:?}; is the app running?)",
                filter.owner
            );
            return Ok(());
        }
        println!("ID       OWNER       POSITION      SIZE         TITLE");
        for w in windows {
            println!(
                "{:<8} {:<11} {:>5},{:<5}    {:>4}x{:<4}   {}",
                w.id, w.owner, w.x, w.y, w.width, w.height, w.title
            );
        }
        return Ok(());
    }

    if let Some(rect_str) = rect {
        let r = Rect::parse(&rect_str).map_err(|e| anyhow::anyhow!(e))?;
        let result = backend
            .capture_rect(r, output)
            .map_err(|e| anyhow::anyhow!(e))?;
        println!("{}", result.path.display());
        eprintln!(
            "(rect captured {}x{} in {}ms — at {},{})",
            result.width, result.height, result.elapsed_ms, r.x, r.y
        );
        return Ok(());
    }
    if let Some(region_name) = region {
        let windows = backend
            .list_windows(&filter)
            .map_err(|e| anyhow::anyhow!(e))?;
        if windows.is_empty() {
            anyhow::bail!("no window with owner = {:?}", filter.owner);
        }
        let target = vantage_point::screenshot::pick_window(&windows, &filter)
            .map_err(|e| anyhow::anyhow!(e))?;
        let r = region_for_name(&region_name, &target).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown region {:?} (known: sidebar / main / full)",
                region_name
            )
        })?;
        let result = backend
            .capture_rect(r, output)
            .map_err(|e| anyhow::anyhow!(e))?;
        println!("{}", result.path.display());
        eprintln!(
            "(region '{}' captured {}x{} in {}ms — at {},{})",
            region_name, result.width, result.height, result.elapsed_ms, r.x, r.y
        );
        return Ok(());
    }

    let result = backend
        .capture(&filter, output)
        .map_err(|e| anyhow::anyhow!(e))?;
    println!("{}", result.path.display());
    eprintln!(
        "(captured {}x{} in {}ms — id={} title={:?})",
        result.width, result.height, result.elapsed_ms, result.window.id, result.window.title
    );
    Ok(())
}

fn execute_lane(cmd: LaneCommands) -> Result<()> {
    use lane::commands as ws;

    match cmd {
        LaneCommands::Url { lane, operation } => {
            let result = tokio::runtime::Runtime::new()?
                .block_on(lane::urls::run(operation, lane.as_deref()))
                .map_err(anyhow::Error::msg)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        LaneCommands::New {
            name,
            branch,
            force,
            isolation,
            base,
            model,
        } => {
            let branch = branch.unwrap_or_else(|| lane::config::default_branch_for(&name));
            ws::new_sub(
                &name,
                &branch,
                force,
                isolation,
                base.as_deref(),
                model.as_deref(),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            Ok(())
        }
        LaneCommands::Fork {
            name,
            branch,
            force,
            isolation,
            base,
            model,
        } => {
            let branch = branch.unwrap_or_else(|| lane::config::default_branch_for(&name));
            ws::fork_sub(
                &name,
                &branch,
                force,
                isolation,
                base.as_deref(),
                model.as_deref(),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            Ok(())
        }
        LaneCommands::Ls { detail } => {
            if detail {
                list_subs_detail()
            } else {
                ws::list_subs().map_err(|e| anyhow::anyhow!(e))
            }
        }
        LaneCommands::Path { name } => ws::sub_path(&name).map_err(|e| anyhow::anyhow!(e)),
        LaneCommands::Rm { name, all, force } => {
            if let Some(ref sub_name) = name
                && !all
                && try_sp_delete_sub(sub_name)
            {
                return Ok(());
            }
            ws::remove_sub(name.as_deref(), all, force).map_err(|e| anyhow::anyhow!(e))
        }
        LaneCommands::Status => ws::status_subs().map_err(|e| anyhow::anyhow!(e)),
        LaneCommands::Cleanup { force } => ws::cleanup_subs(force).map_err(|e| anyhow::anyhow!(e)),
        LaneCommands::History { limit } => {
            ws::show_farewell_history(limit).map_err(|e| anyhow::anyhow!(e))
        }
        LaneCommands::Switch { name } => switch_lane_via_quic(&name),
        LaneCommands::LastSession { repo, lane } => {
            let repo = repo.or_else(|| std::env::var("VP_REPO").ok());
            let lane = lane.or_else(|| std::env::var("VP_LANE").ok());
            if let (Some(p), Some(l)) = (repo, lane) {
                let reg = vantage_point::lane::session_registry::load(&p, &l, "claude");
                if let Some(id) = reg
                    .sessions
                    .iter()
                    .find(|s| s.key == reg.root)
                    .and_then(|s| s.conversation.as_deref())
                {
                    println!("{id}");
                }
            }
            Ok(())
        }
        LaneCommands::ResumeFailed { attempted } => {
            let repo = std::env::var("VP_REPO").unwrap_or_else(|_| "-".into());
            let lane = std::env::var("VP_LANE").unwrap_or_else(|_| "-".into());
            let _ = vantage_point::lane::resume_failure::append(&repo, &lane, &attempted);
            eprintln!(
                "[vp] resume 失敗: '{attempted}' を継げませんでした — fresh session に fallback します (log: resume_failures.log)"
            );
            std::process::exit(1);
        }
        LaneCommands::Capture {
            lane,
            lane_flag,
            session,
        } => {
            let config = Config::load().unwrap_or_default();
            let effective_lane = lane.as_deref().or(lane_flag.as_deref());
            commands::lane_ctl::capture(effective_lane, session.as_deref(), &config)
        }
        LaneCommands::Slots { lane } => {
            let config = Config::load().unwrap_or_default();
            commands::lane_ctl::slots(&lane, &config)
        }
        LaneCommands::SlotNew { lane, agent } => {
            let config = Config::load().unwrap_or_default();
            commands::lane_ctl::slot_new(&lane, agent.as_deref(), &config)
        }
        LaneCommands::SlotClose {
            lane,
            lane_flag,
            session,
        } => {
            let config = Config::load().unwrap_or_default();
            let effective_lane = lane.as_deref().or(lane_flag.as_deref());
            commands::lane_ctl::slot_close(effective_lane, session.as_deref(), &config)
        }
        LaneCommands::Rename {
            title,
            lane,
            session,
            clear,
            auto,
            force,
            dry_run,
            stage,
            proposed,
        } => {
            let config = Config::load().unwrap_or_default();
            if auto {
                return commands::lane_ctl::rename_auto(
                    lane.as_deref(),
                    session.as_deref(),
                    &commands::lane_ctl::AutoRenameOptions {
                        force,
                        dry_run,
                        stage: stage.as_deref(),
                        proposed: proposed.as_deref(),
                    },
                    &config,
                );
            }
            commands::lane_ctl::rename(
                title.as_deref(),
                clear,
                lane.as_deref(),
                session.as_deref(),
                &config,
            )
        }
        LaneCommands::Origin { name } => lane_origin(name.as_deref()),
        LaneCommands::Nudge {
            first,
            second,
            lane_flag,
            session,
        } => {
            let (effective_lane, effective_session, text) =
                resolve_nudge_cli_args(first, second, lane_flag, session)?;
            let config = Config::load().unwrap_or_default();
            commands::lane_ctl::nudge(
                effective_lane.as_deref(),
                effective_session.as_deref(),
                &text,
                &config,
            )
        }
    }
}

fn resolve_nudge_cli_args(
    first: String,
    second: Option<String>,
    lane_flag: Option<String>,
    session: Option<String>,
) -> Result<(Option<String>, Option<String>, String)> {
    match (second, lane_flag) {
        (Some(_), Some(_)) => {
            anyhow::bail!("vp lane nudge: 位置引数 <LANE> と --lane は同時に指定できません")
        }
        (Some(text), None) => Ok((Some(first), session, text)),
        (None, Some(lane)) => Ok((Some(lane), session, first)),
        (None, None) => {
            if session.is_some() {
                Ok((None, session, first))
            } else {
                anyhow::bail!(
                    "vp lane nudge: `<LANE> <TEXT>` または `--session <agent>@<3文字> <TEXT>` を指定してください"
                )
            }
        }
    }
}

fn list_subs_detail() -> Result<()> {
    let repo_root = lane::config::find_repo_root()
        .map_err(|e| anyhow::anyhow!("repo root 解決失敗 (--detail は repo 内が前提): {}", e))?;
    let repo_path = repo_root
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("repo path に invalid UTF-8"))?;

    let resp = vantage_point::commands::process_client::daemon_repo_request_blocking(
        cli::daemon_port(),
        repo_path,
        "lanes_list",
        serde_json::json!({}),
    )
    .map_err(|e| anyhow::anyhow!("lanes_list 失敗 (--detail は repo 稼働が前提): {}", e))?;

    println!(
        "{}",
        serde_json::to_string_pretty(&resp).unwrap_or_default()
    );
    Ok(())
}

fn switch_lane_via_quic(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("lane token is required (空文字不可)");
    }

    let repo_root = lane::config::find_repo_root()
        .map_err(|e| anyhow::anyhow!("find_repo_root failed: {}", e))?;
    let (Some(repo_name), Some(repo_path)) = (
        repo_root.file_name().and_then(|n| n.to_str()),
        repo_root.to_str(),
    ) else {
        anyhow::bail!("repo path contains invalid UTF-8");
    };

    let msg = vantage_point::protocol::RepoMessage::SwitchLane {
        lane: trimmed.to_string(),
    };
    let payload = serde_json::to_value(&msg)?;
    vantage_point::commands::process_client::daemon_repo_request_blocking(
        cli::daemon_port(),
        repo_path,
        "switch_lane",
        payload,
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "repo {} への switch_lane 送信失敗 (daemon repo-proxy): {}",
            repo_name,
            e
        )
    })?;

    println!(
        "switched active lane to '{}' (repo={}, via daemon repo-proxy)",
        trimmed, repo_name
    );
    Ok(())
}

fn lane_origin(name: Option<&str>) -> Result<()> {
    let repo_root = lane::config::find_repo_root()
        .map_err(|e| anyhow::anyhow!("repo root 解決失敗 (repo 内で実行してください): {}", e))?;
    let Some(repo_path) = repo_root.to_str() else {
        anyhow::bail!("repo path contains invalid UTF-8");
    };

    let (method, payload) = match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => ("lane_origin_set", serde_json::json!({ "lane": n })),
        None => ("lane_origin_get", serde_json::json!({})),
    };

    let resp = vantage_point::commands::process_client::daemon_repo_request_blocking(
        cli::daemon_port(),
        repo_path,
        method,
        payload,
    )
    .map_err(|e| anyhow::anyhow!("{} 失敗 (daemon repo-proxy): {}", method, e))?;

    let origin: vantage_point::host::ledger::Origin = serde_json::from_value(resp)
        .map_err(|e| anyhow::anyhow!("{} の応答を解釈できません: {}", method, e))?;

    use vantage_point::host::ledger::OriginSource;
    match &origin.source {
        OriginSource::Default => println!("開発起点: {} (既定 — 未指定)", origin.name),
        OriginSource::Pinned => println!("開発起点: {} (指定済)", origin.name),
        OriginSource::Dangling { lane_id } => println!(
            "開発起点: {} (既定に復帰 — 指定されていた lane が見つかりません: id={})",
            origin.name, lane_id
        ),
    }
    Ok(())
}

fn try_sp_delete_sub(sub_name: &str) -> bool {
    let repo_root = match lane::config::find_repo_root() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("  repo delete skipped (repo root resolve failed: {e})");
            return false;
        }
    };
    let (Some(repo_name), Some(repo_path)) = (
        repo_root.file_name().and_then(|n| n.to_str()),
        repo_root.to_str(),
    ) else {
        eprintln!("  repo delete skipped (repo path に invalid UTF-8)");
        return false;
    };

    let address = format!("{repo_name}/sub/{sub_name}");
    let payload = serde_json::json!({ "address": address, "cleanup": true });

    match vantage_point::commands::process_client::daemon_repo_request_blocking(
        cli::daemon_port(),
        repo_path,
        "lane_delete",
        payload,
    ) {
        Ok(resp) => {
            let pid = resp.get("pid").and_then(|p| p.as_u64()).unwrap_or(0);
            let cleanup = resp
                .get("cleanup")
                .and_then(|c| c.as_str())
                .unwrap_or("(skipped)");
            eprintln!("削除: {address} (repo orchestrated: pid={pid} cleanup={cleanup})");
            true
        }
        Err(e) => {
            eprintln!("  repo delete failed ({e}), falling back to fs-only");
            false
        }
    }
}

#[cfg(test)]
mod cli_session_handle_tests {
    use super::*;

    #[test]
    fn clap_parses_capture_nudge_slot_close_with_session_handles() {
        let cli = Cli::try_parse_from(["vp", "lane", "capture", "--session", "agy@JCt"])
            .expect("capture without lane");
        match cli.command {
            Some(Commands::Lane(LaneCommands::Capture {
                lane,
                lane_flag,
                session,
            })) => {
                assert_eq!(lane, None);
                assert_eq!(lane_flag, None);
                assert_eq!(session.as_deref(), Some("agy@JCt"));
            }
            _ => panic!("expected Capture"),
        }

        let cli =
            Cli::try_parse_from(["vp", "lane", "nudge", "--session", "agy@JCt", "hello world"])
                .expect("nudge without lane");
        match cli.command {
            Some(Commands::Lane(LaneCommands::Nudge {
                first,
                second,
                lane_flag,
                session,
            })) => {
                let (l, s, t) = resolve_nudge_cli_args(first, second, lane_flag, session).unwrap();
                assert_eq!(l, None);
                assert_eq!(s.as_deref(), Some("agy@JCt"));
                assert_eq!(t, "hello world");
            }
            _ => panic!("expected Nudge"),
        }

        let cli = Cli::try_parse_from([
            "vp",
            "lane",
            "nudge",
            "vantage-point/lead",
            "hello",
            "--session",
            "2",
        ])
        .expect("legacy positional nudge");
        match cli.command {
            Some(Commands::Lane(LaneCommands::Nudge {
                first,
                second,
                lane_flag,
                session,
            })) => {
                let (l, s, t) = resolve_nudge_cli_args(first, second, lane_flag, session).unwrap();
                assert_eq!(l.as_deref(), Some("vantage-point/lead"));
                assert_eq!(s.as_deref(), Some("2"));
                assert_eq!(t, "hello");
            }
            _ => panic!("expected Nudge"),
        }

        let cli = Cli::try_parse_from(["vp", "lane", "slot-close", "--session", "agy@JCt"])
            .expect("slot-close without lane");
        assert!(matches!(
            cli.command,
            Some(Commands::Lane(LaneCommands::SlotClose {
                lane: None,
                session: Some(ref s),
                ..
            })) if s == "agy@JCt"
        ));
    }
}
