//! engine 軸の語彙（[`EngineKind`]）と gui chat engine の所有型（[`ChatHost`] / [`ChatEngineSlot`]）
//!
//! doc 37 §1（当時の名: Echoes）: **engine 軸 × Mode(surface) 軸**の直交格子で、engine = session に束縛される
//! identity、Mode = 切替可能な view。本 module は engine 軸の SSOT — agent 名 ↔ engine の対応と
//! 能力表明（chat 対応 / model 切替対応）をここに一元化し、`agent == "cursor"` のような
//! stringly 比較の散在（旧 lanes_state / unison_server / agent_spawner の 4 箇所）を畳む。
//!
//! [`ChatHost`] / [`ChatEngineSlot`] は旧 `lanes_state.rs` から移設（doc 33 の chat engine 所有を
//! conversation module に閉じ、chat スタック全体を他repo（GFP 等）へ切り出せる形にする）。

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::task::JoinHandle;

use super::acp_host::AcpAgentHost;
use super::codex_host::CodexAgentHost;
use super::event::ConversationEvent;
use super::host::{ClaudeHost, InFlight, PermissionDecision};
use super::vpcode_host::VpcodeHost;

/// engine 軸の語彙（どの頭脳か）。agent 名から導く。
///
/// - agent は DB / wire を流れる自由文字列（入口 allowlist なし）なので、engine 判定は必ず
///   [`EngineKind::from_agent`] を通す — 対応表をここ 1 箇所に閉じる。
/// - `None` = engine を持たない agent（`"shell"` / 退役 `"tmux"` / 未知名）。shell（login shell）のみ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineKind {
    /// agent=`"claude"` — claude。常駐 stream-json host（gui）+ claude TUI（tui）。
    Claude,
    /// agent=`"codex"` — OpenAI Codex CLI。常駐 RpcHost（gui、`codex app-server` — doc 41）
    /// + codex TUI（tui）。
    Codex,
    /// agent=`"grok"` — xAI Grok CLI。常駐 AcpAgentHost（gui、`grok agent stdio` = ACP —
    /// doc 42）+ grok TUI（tui、`-r` resume）。
    Grok,
    /// agent=`"opencode"` — opencode。常駐 AcpAgentHost（gui、`opencode acp` = grok と同 ACP —
    /// doc 43）+ opencode TUI（tui、`-s <id>` resume）。model / provider は opencode config が
    /// SSOT（local LLM 等 — VP は注入しない、doc 43 §3）。
    OpenCode,
    /// agent=`"agy"` — Google Antigravity CLI。常駐 AcpAgentHost（gui、`agy acp` = ACP —
    /// doc 88）+ agy TUI（tui、`--conversation <id>` resume）。
    Agy,
    /// Meta Muse Code: TUI + ACP stdio (doc 91).
    Muse,
    /// agent=`"vpcode"` — VP 自前 engine（常駐 VpcodeHost、`vpcode --vcp` = VCP JSONL）。
    /// **gui 専用**（TUI を持たない — tui slot では素の login shell に倒れる）。
    /// permission は無政策 engine（毎 tool 実行前に request、判定は VP 側 — VCP §8）。
    Vpcode,
}

impl EngineKind {
    /// 全 engine の列挙（`list_agents` 等の導出元）。
    ///
    /// 新 engine は [`Self::from_agent`] / [`Self::agent_name`] と併せてここにも足す —
    /// roundtrip テストが片側だけの追加（= GUI dropdown からの取りこぼし、moody 指摘）を
    /// コンパイル時 match 網羅性 + テストで検知する。
    pub const ALL: [EngineKind; 7] = [
        Self::Claude,
        Self::Codex,
        Self::Grok,
        Self::OpenCode,
        Self::Agy,
        Self::Muse,
        Self::Vpcode,
    ];

    /// agent 名 → engine。対応表の SSOT（新 engine はここに 1 行足す）。
    ///
    /// 撤去済み engine（`"cursor"` — sweep 6.5、doc 39 §7）は `None` に倒れる。
    /// disk / wire に残る旧 agent 文字列は shell（login shell）のみで graceful に受ける。
    pub fn from_agent(agent: &str) -> Option<Self> {
        match agent {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "grok" => Some(Self::Grok),
            "opencode" => Some(Self::OpenCode),
            "agy" => Some(Self::Agy),
            "muse" => Some(Self::Muse),
            "vpcode" => Some(Self::Vpcode),
            _ => None,
        }
    }

    /// canonical な agent 名（[`Self::from_agent`] の逆写像）。
    pub fn agent_name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::OpenCode => "opencode",
            Self::Agy => "agy",
            Self::Muse => "muse",
            Self::Vpcode => "vpcode",
        }
    }

    /// GUI（sidebar `+ Add Sub` dropdown 等）向けの表示説明。
    pub fn description(self) -> &'static str {
        match self {
            Self::Claude => "VP Agent: claude 💬 — tui slot（login shell）+ Claude CLI 自動起動",
            Self::Codex => "VP Agent: Codex 🧮 — tui slot（login shell）+ codex (OpenAI) 自動起動",
            Self::Grok => "VP Agent: Grok ⚡ — tui slot（login shell）+ grok (xAI) 自動起動",
            Self::OpenCode => {
                "VP Agent: OpenCode 🧩 — tui slot（login shell）+ opencode 自動起動（model は opencode config）"
            }
            Self::Muse => "VP Agent: Muse — Meta Muse Code CLI（TUI / ACP chat）",
            Self::Agy => "VP Agent: Antigravity 🚀 — tui slot（login shell）+ agy 自動起動",
            Self::Vpcode => {
                "VP Agent: vpcode 🔬 — VP 自前 engine（Chat 専用、local LLM。VCP 常駐）"
            }
        }
    }

    /// gui（chat GUI）の host を持つか = console mode Chat を許すか。
    ///
    /// 常駐型のみ（doc 39 §7 の一枚岩: claude / codex / grok / opencode / agy — doc 41・42・43・88）。
    /// 全 engine が chat 対応だが、engine を持たない agent（shell / 未知）は host を持たない。
    pub fn chat_capable(self) -> bool {
        matches!(
            self,
            Self::Claude
                | Self::Codex
                | Self::Grok
                | Self::OpenCode
                | Self::Agy
                | Self::Muse
                | Self::Vpcode
        )
    }

    /// TUI（PtySlot 上の対話エージェント CLI）を持つ engine か。
    ///
    /// `Vpcode` は gui 専用（TUI slot では素の login shell に倒れる）であり、
    /// `EngineKind::from_agent(_) == None`（`"shell"` や未知名）も素の login shell のため、
    /// wire `lane_nudge`（PtySlot へのテキスト + Enter 注入）の対象にしてはならない。
    pub fn tui_agent_capable(self) -> bool {
        match self {
            Self::Claude | Self::Codex | Self::Grok | Self::OpenCode | Self::Agy | Self::Muse => {
                true
            }
            Self::Vpcode => false,
        }
    }

    /// user の投入に**画像**を混ぜられるか（chat 入力欄への貼り付け）。
    ///
    /// Claude は `-p --input-format stream-json` の user message に content 配列を渡す。
    /// Anthropic Messages API と同じ `{"type":"image","source":{"type":"base64",...}}` を
    /// そのまま受ける（2026-08-30 実測: 8x8 の赤 PNG を投入して「赤。」と回答・result success）。
    ///
    /// **能力表明**（`model_choices` の空/非空と同じ規律）: client はこれが false の lane で
    /// 貼り付け UI を出さない。押しても engine に無視されるだけの行き止まりを作らないため。
    /// Codex は app-server の image input（data URL）へ変換する。agy は ACP の image content
    /// block（`promptCapabilities.image: true`、doc 88 §6）。Grok も ACP image block を受ける
    /// （grok 1.0.89、2026-11-23 実測: 256×256 PNG を認識。8×8 は小さすぎるとして拒否）。
    /// 対応範囲: docs/spec/chat-image-input.md。他 engine が対応したらここに足す。
    pub fn image_capable(self) -> bool {
        matches!(
            self,
            Self::Claude | Self::Codex | Self::Grok | Self::Agy | Self::Muse
        )
    }

    /// VP から「model だけ」の指定を受ける engine か（`vp lane new --model` / config の
    /// `default-lane-model` / 旧 registry の `model` field の移行）。Codex は model 単独でなく
    /// effort との組でしか意味を持たず、Grok / OpenCode は engine 側で選ぶ。
    /// [`super::settings::EngineSettings::from_model`] と `settings_file::agent_accepts_model` が
    /// 共有する唯一の述語（catalog の空/非空は vpcode で環境依存になるので、ここでは使わない）。
    pub fn takes_model_intent(self) -> bool {
        matches!(self, Self::Claude | Self::Vpcode | Self::Agy | Self::Muse)
    }

    /// VP の model picker に出す選択肢（engine ごとの catalog — server が SSOT、client は
    /// 並べるだけ。mako 裁定 2026-07-27: model は成長し続け多 engine で頻度も増えるため、
    /// client の hardcode を廃してここに一元化）。
    ///
    /// **空 = VP からの model 切替なし**（client は picker を出さず、実測 model があれば
    /// read-only 表示に落とす）。切替可否の述語は別に持たない — この catalog の空/非空が
    /// 唯一の真実（旧 `model_switchable` は撤去）。
    ///
    /// codex は CLI 側に model 選択があるため v1 は空（`-m` 解禁 = catalog を足すだけ、PR-2）。
    /// grok も同様。opencode は model / provider を opencode config が管理するため注入しない
    /// （doc 43 §3 — 二重管理で SSOT が割れるのを避ける）。
    pub fn model_choices(self) -> Vec<Choice> {
        match self {
            // value = `--model` に渡る値。空文字 = 「engine 既定」（`--model` を注入しない）。
            //
            // ⚠️ **固有 id（`claude-opus-5-5` 等）は載せず、系列 alias だけを載せる**（2026-10-09、
            // mako「自動導出にはできないんだっけ」）。alias は claude CLI が常に系列の最新へ解決する
            // （`-p --model haiku` で modelUsage に `claude-haiku-5-5` が返ることを CC 2.1.295 で実測）ので、
            // 新 model が出ても VP 側の追随作業が要らない。固有 id の表は Opus 5.5（09-23）/
            // Sonnet 5.5（09-29）と出るたびに手で足しており、Haiku 5.5 で 3 度目に古びた。
            // 他の候補源は無い: claude CLI に model 列挙の subcommand は無く、binary の文字列は
            // legacy（4.x）も migration 用に同居していて「現行」を区別できない。Models API は
            // API key 前提で VP の経路（CLI / subscription）と合わない。
            // 特定の版に pin したい user は settings.kdl に固有 id を手で書ける（`is_valid_model`
            // は形式検証だけ）。
            Self::Claude => Choice::list(&[
                ("", "Default"),
                ("fable", "Fable (latest)"),
                ("opus", "Opus (latest)"),
                ("sonnet", "Sonnet (latest)"),
                ("haiku", "Haiku (latest)"),
            ]),
            // vpcode に「engine 既定」は無い（hello.model 必須）ので "" は載せない。
            // **候補は engine の endpoint から動的に引く**（[`super::vpcode_catalog`]）—
            // local LLM は user が落として消すので静的表は必ず現実と乖離する（2026-08-26 に
            // 実証: 静的 3 択のうち 1 つが消され、catalog に無い model が増えた）。
            // **先頭 = VP 既定**（session 未指定時の spawn fallback — vpcode_host の解決順）。
            Self::Vpcode => super::vpcode_catalog::choices(),
            Self::Codex | Self::Grok | Self::OpenCode | Self::Agy | Self::Muse => Vec::new(),
        }
    }

    /// effort picker の選択肢（model と同じ catalog 駆動。**空 = effort の概念なし** — client は
    /// picker を出さない）。値の語彙は engine が所有する（Claude = [`super::claude_settings`]、
    /// Codex は model ごとに動的なので roster でなく `codex_config` event で運ぶ）。
    pub fn effort_choices(self) -> Vec<Choice> {
        match self {
            Self::Claude => super::claude_settings::ClaudeSettings::effort_choices(),
            Self::Codex | Self::Grok | Self::OpenCode | Self::Agy | Self::Muse | Self::Vpcode => {
                Vec::new()
            }
        }
    }

    /// permission picker の選択肢（表記は claude TUI と同一の英語 — mako 裁定 2026-07-27）。
    ///
    /// **空 = 対話承認の概念なし**（[`ChatHost::set_permission_mode`] が bail する engine。
    /// client は picker を出さない）。codex の approval_policy / sandbox のような別語彙の
    /// 承認体系を将来 VP から触る場合も、その engine の catalog を足すだけで受かる。
    ///
    /// claude の集合と表記は TUI の shift+tab cycle 準拠（CC v2.1.200 で `default` の表示名は
    /// `manual` へ改名 — wire 値は `default` のまま両受理なので互換側を送る。順序も cycle と
    /// 同じ manual → accept edits → plan）。`auto` は account 条件付きだが解禁（mako 裁定
    /// 2026-07-31、lane の自走優先 — 未解禁 account では選んでも効かない可能性は承知の上。
    /// 位置は自律度の昇順で bypass の手前）。cycle 外の `dontAsk` は引き続き出さない
    /// （押しても効かない選択肢を並べない）。
    pub fn permission_choices(self) -> Vec<Choice> {
        match self {
            Self::Claude => Choice::list(&[
                ("default", "manual"),
                ("acceptEdits", "accept edits"),
                ("plan", "plan mode"),
                ("auto", "auto"),
                ("bypassPermissions", "bypass permissions"),
            ]),
            // vpcode は無政策 engine（毎 tool 実行前に request、VCP §8）— **政策は host 側**:
            // manual = 毎回 PromptCard / auto = host が request に即 allow を返す（カード不出。
            // tool_call event は別に流れるので実行の可視性は保たれる）。mako 要望 2026-08-23
            // 「全てに承認がいるね」。将来の allowlist 自動裁定もこの catalog に足すだけ。
            Self::Vpcode => Choice::list(&[("manual", "manual"), ("auto", "auto approve")]),
            Self::Codex | Self::Grok | Self::OpenCode | Self::Agy | Self::Muse => Vec::new(),
        }
    }
}

/// picker の選択肢 1 件（server が能力として表明する wire 型 — client は並べるだけ）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    /// engine に渡る値（model id / permission mode。model の空文字 = engine 既定）。
    pub value: String,
    /// 表示ラベル。
    pub label: String,
}

impl Choice {
    /// (value, label) の静的表から catalog を組む。
    fn list(pairs: &[(&str, &str)]) -> Vec<Choice> {
        pairs
            .iter()
            .map(|(v, l)| Choice {
                value: (*v).to_string(),
                label: (*l).to_string(),
            })
            .collect()
    }
}

/// chat engine の 1 スロット（host と、その ConversationEvent を topic に流す pump）。
///
/// drop = engine 停止（host teardown + pump abort）。
pub struct ChatEngineSlot {
    pub host: ChatHost,
    pub pump: JoinHandle<()>,
    /// 最終 event 時刻 (epoch ms、0 = まだ無い)。書き手は pump（event ごと store）、
    /// 読み手は roster enrich（`LanePool::session_activity`）。tui の
    /// `PtySlot::last_output_at_ms` と対の gui 側活動源。
    pub last_event_at: Arc<std::sync::atomic::AtomicU64>,
    /// turn が進行中か（書き手は pump の `turn_activity_of`）。idle teardown が
    /// 「暇な engine だけ寝かせる」ための guard。⚠️ **活動時刻だけでは足りない** —
    /// 長い tool 実行中は engine が無音になるため（`turn_activity_of` の doc）。
    pub turn_active: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for ChatEngineSlot {
    fn drop(&mut self) {
        // engine 停止（codex は app-server kill、claude は Child kill_on_drop に委ねる）。
        self.host.stop();
        // pump は broadcast Closed で自然終了するが、即時性のため明示 abort する。
        self.pump.abort();
    }
}

/// gui の chat engine host（engine ごとに turn 駆動が違う enum、Pre-MVP は dyn 抽象を作らない）。
///
/// - [`ChatHost::Claude`]: 常駐 stream-json host（stdin 連投、1 プロセスが会話を保持）。
/// - [`ChatHost::Codex`]: 常駐 JSONL JSON-RPC host（`codex app-server`、doc 41）。
/// - [`ChatHost::Grok`]: 常駐 ACP host（`grok agent stdio`、doc 42）。
/// - [`ChatHost::OpenCode`]: 常駐 ACP host（`opencode acp`、doc 43。grok と同じ AcpAgentHost で、
///   [`AcpEngine`] パラメタだけが違う）。
/// - [`ChatHost::Agy`]: 常駐 ACP host（`agy acp`、doc 88。同じ AcpAgentHost）。
///
/// GUI 語彙 [`ConversationEvent`] は全 engine 共通なので、pump / topic 配線・chatview は engine
/// 非依存のまま。variant 名は engine 名（doc 37 当時の語彙: Echoes = namespace、claude = engine —
/// 旧 `Echoes` variant の二重意味をここで清算）。
pub enum ChatHost {
    Claude(ClaudeHost),
    Codex(CodexAgentHost),
    Grok(AcpAgentHost),
    OpenCode(AcpAgentHost),
    Agy(AcpAgentHost),
    Muse(AcpAgentHost),
    /// vpcode（VCP 常駐、doc = vpcode_host）。
    Vpcode(VpcodeHost),
}

impl ChatHost {
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ConversationEvent> {
        match self {
            ChatHost::Claude(h) => h.subscribe(),
            ChatHost::Codex(h) => h.subscribe(),
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.subscribe()
            }
            ChatHost::Vpcode(h) => h.subscribe(),
        }
    }

    pub fn in_flight(&self) -> InFlight {
        match self {
            ChatHost::Claude(h) => h.in_flight(),
            ChatHost::Codex(h) => h.in_flight(),
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.in_flight()
            }
            ChatHost::Vpcode(h) => h.in_flight(),
        }
    }

    /// 最後に観測した `SessionInit`（replay で配り直す用）。
    ///
    /// Claude / ACP 系（grok / opencode / agy）は host が保持する最新の `SessionInit`
    /// （model / permission_mode / slash_commands / command_docs）を返す。
    pub fn session_init(&self) -> Option<ConversationEvent> {
        match self {
            ChatHost::Claude(h) => h.session_init(),
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.session_init()
            }
            ChatHost::Codex(_) | ChatHost::Vpcode(_) => None,
        }
    }

    /// ACP engine の設定面（engine が出した configOptions + 直近の失敗、doc 88 §6）。
    ///
    /// roster（`LaneSessionView.acp_config`）の供給源。ACP 以外と、configOptions を出さない
    /// ACP engine は `None`（GUI は engine 別 panel の有無で描き分ける — Model / Mode の panel を持つのは agy / muse）。
    pub fn acp_config(&self) -> Option<super::acp_config::AcpConfigView> {
        match self {
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.config_view()
            }
            ChatHost::Claude(_) | ChatHost::Codex(_) | ChatHost::Vpcode(_) => None,
        }
    }

    /// engine が終了していて、作り直すしかない host か（ACP engine — agent-chat 設計書 01
    /// 「呼び手の規則」）。他の engine は false（Claude / Codex / vpcode は、次の送信の自己修復と
    /// 各 host の作りで扱う）。
    pub fn exited(&self) -> bool {
        match self {
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.exited()
            }
            ChatHost::Claude(_) | ChatHost::Codex(_) | ChatHost::Vpcode(_) => false,
        }
    }

    /// 履歴を host から受け取る口（ACP engine だけが持つ）。pump の起動時に 1 度だけ取り出す。
    pub fn take_replay_port(&self) -> Option<super::replay_source::ReplayPort> {
        match self {
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.take_replay_port()
            }
            ChatHost::Claude(_) | ChatHost::Codex(_) | ChatHost::Vpcode(_) => None,
        }
    }

    /// 履歴の配り直しを pump に頼む（ACP engine）。頼めたら true。ACP 以外は false
    /// （Claude は transcript、Codex は `request_history`、vpcode は replay_log）。
    pub fn request_replay(&self) -> bool {
        match self {
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.request_replay()
            }
            ChatHost::Claude(_) | ChatHost::Codex(_) | ChatHost::Vpcode(_) => false,
        }
    }

    /// engine の process を立て直して履歴を読み直す（ACP engine。他の書き手が会話を進めた後の口、
    /// agent-chat 設計書 01「呼び手の規則」）。turn の最中は Err。
    ///
    /// ⚠️ 呼び手は無い（[`super::acp_host::AcpAgentHost::restart`] の doc）。
    pub async fn restart_engine(&self) -> anyhow::Result<()> {
        match self {
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.restart().await.map_err(anyhow::Error::msg)
            }
            ChatHost::Claude(_) | ChatHost::Codex(_) | ChatHost::Vpcode(_) => {
                anyhow::bail!("このエンジンは立て直しの口を持ちません")
            }
        }
    }

    pub fn commit_seq(&self) -> u64 {
        match self {
            ChatHost::Claude(h) => h.commit_seq(),
            ChatHost::Codex(h) => h.commit_seq(),
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.commit_seq()
            }
            ChatHost::Vpcode(h) => h.commit_seq(),
        }
    }

    pub fn pid(&self) -> Option<u32> {
        match self {
            ChatHost::Claude(h) => h.pid(),
            ChatHost::Codex(h) => h.pid(),
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.pid()
            }
            ChatHost::Vpcode(h) => h.pid(),
        }
    }

    pub async fn submit(&self, prompt: &str) -> anyhow::Result<()> {
        self.submit_with_images(prompt, &[]).await
    }

    /// 画像を添えて投入する（chat 入力欄への貼り付け）。
    ///
    /// ⚠️ **画像を運べるのは Claude / Codex / Grok / agy / Muse**（[`EngineKind::image_capable`]）。他 engine には
    /// 画像を渡す先が無いので **text だけを投入する**（黙って捨てる）。client は
    /// `image_capable` が false の lane で貼り付け UI を出さないので、ここに画像が
    /// 来るのは異常系（新 engine 追加時の取り残し等）— log で気付けるようにする。
    pub async fn submit_with_images(
        &self,
        prompt: &str,
        images: &[super::host::ImageInput],
    ) -> anyhow::Result<()> {
        match self {
            ChatHost::Claude(h) => h.submit_with_images(prompt, images).await,
            ChatHost::Codex(h) => {
                h.submit_images_with_activity(prompt, images, None, None)
                    .await
            }
            ChatHost::Grok(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.submit_with_images(prompt, images).await
            }
            other => {
                if !images.is_empty() {
                    tracing::warn!(
                        "画像 {} 枚を捨てて text だけ投入する（engine が image_capable でない）",
                        images.len()
                    );
                }
                match other {
                    ChatHost::OpenCode(h) => h.submit(prompt).await,
                    ChatHost::Vpcode(h) => h.submit(prompt).await,
                    ChatHost::Claude(_)
                    | ChatHost::Codex(_)
                    | ChatHost::Grok(_)
                    | ChatHost::Agy(_)
                    | ChatHost::Muse(_) => {
                        unreachable!("上の arm で処理済み")
                    }
                }
            }
        }
    }

    pub async fn interrupt(&self) -> anyhow::Result<()> {
        match self {
            ChatHost::Claude(h) => h.interrupt().await,
            ChatHost::Codex(h) => h.interrupt().await,
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.interrupt().await
            }
            ChatHost::Vpcode(h) => h.interrupt().await,
        }
    }

    /// 明示 teardown（[`ChatEngineSlot`] Drop から呼ぶ）。codex / vpcode は host kill、
    /// claude は Child kill_on_drop に委ねる（host drop 時に停止）。grok / opencode / agy は共有 host に
    /// 停止を命じる（会話の確定を待っている最中でも、すぐに process を止める）。
    pub fn stop(&mut self) {
        match self {
            // ClaudeHost の Child は kill_on_drop(true) なので host drop で停止する。
            ChatHost::Claude(_) => {}
            ChatHost::Codex(h) => h.stop(),
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.stop()
            }
            ChatHost::Vpcode(h) => h.stop(),
        }
    }

    /// engine ごとの逆方向の質問・permission request へ回答する。
    pub async fn respond_permission(
        &self,
        request_id: &str,
        decision: PermissionDecision,
    ) -> anyhow::Result<()> {
        match self {
            ChatHost::Claude(h) => h.respond_permission(request_id, decision).await,
            ChatHost::Codex(h) => h.respond_permission(request_id, decision).await,
            // vpcode は無政策 engine（VCP §8）— 毎 tool の permission_request にここで答える。
            // 既存 PromptCard / conversation_respond 経路がそのまま使える（handoff の要点）。
            ChatHost::Vpcode(h) => h.respond_permission(request_id, decision).await,
            // ACP engine は構造化質問（`elicitation/create` → Question）への回答だけを運ぶ。
            // tool の承認は host の政策（`auto_allow`）が答えるので、PromptCard には来ない。
            ChatHost::Grok(h) | ChatHost::OpenCode(h) | ChatHost::Agy(h) | ChatHost::Muse(h) => {
                h.respond_permission(request_id, decision).await
            }
        }
    }

    /// permission mode の動的切替（claude = engine へ control_request / vpcode = host 内政策）。
    pub async fn set_permission_mode(&self, mode: &str) -> anyhow::Result<()> {
        match self {
            ChatHost::Claude(h) => h.set_permission_mode(mode).await,
            ChatHost::Vpcode(h) => h.set_permission_mode(mode),
            ChatHost::Codex(_)
            | ChatHost::Grok(_)
            | ChatHost::OpenCode(_)
            | ChatHost::Agy(_)
            | ChatHost::Muse(_) => {
                anyhow::bail!("このエンジンは対話承認/permission mode を持ちません")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // mem_1ChTGsc5BoJHRTqsjN5M4p
    #[test]
    fn muse_registration_and_model_intent() {
        let kind = EngineKind::from_agent("muse").expect("Muse must be registered");
        assert!(EngineKind::ALL.contains(&kind));
        assert!(kind.chat_capable());
        assert!(kind.image_capable());
        assert!(kind.takes_model_intent());
        assert!(kind.model_choices().is_empty());
        let settings =
            super::super::settings::EngineSettings::from_model(kind, "muse-wonder-1.0".into())
                .unwrap();
        assert_eq!(
            serde_json::to_value(settings).unwrap(),
            serde_json::json!({"muse": {"model": "muse-wonder-1.0"}})
        );
    }
    #[test]
    fn image_input_capability_table() {
        // mem_1ChKFMEwUYWj5Qs6VLVkU4: roster 経由で貼り付け UI を開く能力表。
        for (engine, expected) in [
            (EngineKind::Claude, true),
            (EngineKind::Codex, true),
            (EngineKind::Grok, true),
            (EngineKind::OpenCode, false),
            (EngineKind::Agy, true),
            (EngineKind::Vpcode, false),
        ] {
            assert_eq!(engine.image_capable(), expected, "{engine:?}");
        }
    }
    use super::*;

    /// ALL ⇄ from_agent ⇄ agent_name の roundtrip（片側だけ足した engine を検知する防壁）。
    #[test]
    fn all_engines_roundtrip_through_stand_name() {
        for k in EngineKind::ALL {
            assert_eq!(
                EngineKind::from_agent(k.agent_name()),
                Some(k),
                "agent_name → from_agent が roundtrip しない: {k:?}"
            );
            assert!(!k.description().is_empty());
        }
    }

    /// agent 名 → engine 対応表の固定（drift 検知）。
    #[test]
    fn from_stand_maps_all_known_stands() {
        assert_eq!(EngineKind::from_agent("claude"), Some(EngineKind::Claude));
        // 旧名 "hd" の alias は命名エピック 6/9 で撤去（未知値として graceful に落ちる）
        assert_eq!(EngineKind::from_agent("hd"), None);
        assert_eq!(EngineKind::from_agent("codex"), Some(EngineKind::Codex));
        assert_eq!(EngineKind::from_agent("grok"), Some(EngineKind::Grok));
        assert_eq!(
            EngineKind::from_agent("opencode"),
            Some(EngineKind::OpenCode)
        );
        assert_eq!(EngineKind::from_agent("agy"), Some(EngineKind::Agy));
        assert_eq!(EngineKind::from_agent("shell"), None);
        assert_eq!(
            EngineKind::from_agent("tmux"),
            None,
            "退役 agent は shell のみ"
        );
        assert_eq!(EngineKind::from_agent(""), None);
    }

    /// graceful degradation: 撤去済み engine（cursor — sweep 6.5）の旧 agent 文字列は
    /// `None` に倒れる（disk / wire に残っても shell のみで受け、chat 不可・中立 chip）。
    #[test]
    fn removed_engines_degrade_to_none() {
        assert_eq!(EngineKind::from_agent("cursor"), None, "cursor は撤去済み");
    }

    /// 能力表: 全 engine が chat 対応。model / permission の catalog は claude と vpcode が
    /// 非空（空/非空が切替可否の唯一の真実 — 旧 `model_switchable` 述語は catalog に畳んだ）。
    #[test]
    fn capability_table() {
        assert!(EngineKind::Claude.chat_capable());
        assert!(EngineKind::Codex.chat_capable());
        assert!(EngineKind::Grok.chat_capable());
        assert!(EngineKind::OpenCode.chat_capable());
        assert!(EngineKind::Agy.chat_capable());

        assert!(!EngineKind::Claude.model_choices().is_empty());
        assert!(EngineKind::Grok.model_choices().is_empty());
        assert!(EngineKind::Codex.model_choices().is_empty());
        // opencode の model は opencode config が SSOT（VP は注入しない、doc 43 §3）。
        assert!(EngineKind::OpenCode.model_choices().is_empty());
        assert!(EngineKind::Agy.model_choices().is_empty());
        // vpcode の catalog は **engine endpoint から動的**（vpcode_catalog）。テスト環境に
        // LM Studio は居ないので空になる = 「VP から切替不可」に倒れるのが正しい挙動。
        // 中身の検証は vpcode_catalog の単体テスト（parse の純関数）が持つ。
        // ここで固定するのは「engine 既定を意味する空文字を載せない」契約だけ。
        assert!(
            EngineKind::Vpcode
                .model_choices()
                .iter()
                .all(|c| !c.value.is_empty()),
            "vpcode に engine 既定は無いので空 value を載せない"
        );

        // effort の catalog は claude のみ（語彙は claude_settings が所有。Codex は model ごとに
        // 動的なので roster でなく codex_config で運び、ここは空 = picker を出さない）。
        assert!(!EngineKind::Claude.effort_choices().is_empty());
        for k in [
            EngineKind::Codex,
            EngineKind::Grok,
            EngineKind::OpenCode,
            EngineKind::Agy,
            EngineKind::Vpcode,
        ] {
            assert!(
                k.effort_choices().is_empty(),
                "{k:?} は effort picker を出さない"
            );
        }

        // permission mode は claude のみ（他 engine は ChatHost::set_permission_mode が bail）。
        // 表記は TUI と同一（v2.1.200 の manual 改名を反映）、wire 値は互換の "default"。
        // auto は 2026-07-31 解禁（mako 裁定 — lane 自走優先）。
        let perms = EngineKind::Claude.permission_choices();
        assert_eq!(
            perms
                .iter()
                .map(|c| (c.value.as_str(), c.label.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("default", "manual"),
                ("acceptEdits", "accept edits"),
                ("plan", "plan mode"),
                ("auto", "auto"),
                ("bypassPermissions", "bypass permissions"),
            ],
        );
        assert!(EngineKind::Codex.permission_choices().is_empty());
        assert!(EngineKind::Grok.permission_choices().is_empty());
        assert!(EngineKind::OpenCode.permission_choices().is_empty());
        assert!(EngineKind::Agy.permission_choices().is_empty());
        // vpcode の permission 政策は host 側（manual = 毎カード / auto = host 即 allow）。
        // wire 値は VpcodeHost::set_permission_mode の受理語彙と対（片側更新を検知する固定）。
        assert_eq!(
            EngineKind::Vpcode
                .permission_choices()
                .iter()
                .map(|c| c.value.as_str())
                .collect::<Vec<_>>(),
            vec!["manual", "auto"],
        );
        // TUI 対話エージェントを持つのは Vpcode 以外の 6 engine のみ（Vpcode は Chat 専用）。
        for k in EngineKind::ALL {
            assert_eq!(k.tui_agent_capable(), k != EngineKind::Vpcode);
        }
    }
}
