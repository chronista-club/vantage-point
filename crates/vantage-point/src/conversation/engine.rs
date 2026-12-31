use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::task::JoinHandle;

use super::acp_host::AcpAgentHost;
use super::codex_host::CodexAgentHost;
use super::event::ConversationEvent;
use super::host::{ClaudeHost, InFlight, PermissionDecision};
use super::vpcode_host::VpcodeHost;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineKind {
    Claude,
    Codex,
    Grok,
    OpenCode,
    Agy,
    Muse,
    Bokka,
    Vpcode,
}

impl EngineKind {
    pub const ALL: [EngineKind; 8] = [
        Self::Claude,
        Self::Codex,
        Self::Grok,
        Self::OpenCode,
        Self::Agy,
        Self::Muse,
        Self::Bokka,
        Self::Vpcode,
    ];

    pub fn from_agent(agent: &str) -> Option<Self> {
        match agent {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "grok" => Some(Self::Grok),
            "opencode" => Some(Self::OpenCode),
            "agy" => Some(Self::Agy),
            "muse" => Some(Self::Muse),
            "bokka" => Some(Self::Bokka),
            "vpcode" => Some(Self::Vpcode),
            _ => None,
        }
    }

    pub fn agent_name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::OpenCode => "opencode",
            Self::Agy => "agy",
            Self::Muse => "muse",
            Self::Bokka => "bokka",
            Self::Vpcode => "vpcode",
        }
    }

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
            Self::Bokka => "VP Agent: Bokka — ローカル常駐 SLM（ACP chat 専用、loopback のみ）",
            Self::Vpcode => {
                "VP Agent: vpcode 🔬 — VP 自前 engine（Chat 専用、local LLM。VCP 常駐）"
            }
        }
    }

    pub fn chat_capable(self) -> bool {
        matches!(
            self,
            Self::Claude
                | Self::Codex
                | Self::Grok
                | Self::OpenCode
                | Self::Agy
                | Self::Muse
                | Self::Bokka
                | Self::Vpcode
        )
    }

    pub fn tui_agent_capable(self) -> bool {
        match self {
            Self::Claude | Self::Codex | Self::Grok | Self::OpenCode | Self::Agy | Self::Muse => {
                true
            }
            Self::Bokka | Self::Vpcode => false,
        }
    }

    pub fn image_capable(self) -> bool {
        matches!(
            self,
            Self::Claude | Self::Codex | Self::Grok | Self::Agy | Self::Muse
        )
    }

    /// 画像のほかに受け付けるファイル（PDF・音声・動画）。None なら画像だけ、または添付なし。
    ///
    /// roster で広告するための静的な表。動いている agy が古くて受け付けない時は、送る直前に
    /// `promptCapabilities` を見て断る（[`super::AcpConfigHandle::check_media`]）。
    pub fn attachment_support(self) -> Option<super::AttachmentSupport> {
        (self == Self::Agy).then(super::AttachmentSupport::agy)
    }

    // Codex の model は effort と組で扱い、Grok / OpenCode / Bokka の model は engine 側で選ぶ。
    pub fn takes_model_intent(self) -> bool {
        matches!(self, Self::Claude | Self::Vpcode | Self::Agy | Self::Muse)
    }

    pub fn model_choices(self) -> Vec<Choice> {
        match self {
            Self::Vpcode => super::vpcode_catalog::choices(),
            // Claude は initialize の catalog から投影し、Codex / ACP 系も各 engine の live 設定を読む。
            Self::Claude
            | Self::Codex
            | Self::Grok
            | Self::OpenCode
            | Self::Agy
            | Self::Muse
            | Self::Bokka => Vec::new(),
        }
    }

    pub fn effort_choices(self) -> Vec<Choice> {
        match self {
            // Claude の effort 候補は選択中 model ごとに initialize catalog から投影する。
            Self::Claude
            | Self::Codex
            | Self::Grok
            | Self::OpenCode
            | Self::Agy
            | Self::Muse
            | Self::Bokka
            | Self::Vpcode => Vec::new(),
        }
    }

    // Claude の表示名 manual に対し、wire には互換値 default を送る。
    pub fn permission_choices(self) -> Vec<Choice> {
        match self {
            Self::Claude => Choice::list(&[
                ("default", "manual"),
                ("acceptEdits", "accept edits"),
                ("plan", "plan mode"),
                ("auto", "auto"),
                ("bypassPermissions", "bypass permissions"),
            ]),
            Self::Vpcode => Choice::list(&[("manual", "manual"), ("auto", "auto approve")]),
            Self::Codex | Self::Grok | Self::OpenCode | Self::Agy | Self::Muse | Self::Bokka => {
                Vec::new()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub value: String,
    pub label: String,
}

impl Choice {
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

pub struct ChatEngineSlot {
    pub host: ChatHost,
    pub pump: JoinHandle<()>,
    pub last_event_at: Arc<std::sync::atomic::AtomicU64>,
    // 長い tool 実行中は無音になるため、最終活動時刻だけで idle と判定しない。
    pub turn_active: Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 起動した engine の（活動時刻, turn 中か）。
///
/// 起動しただけの engine も、起動時刻から数えて暇になれば寝かせる。最初の event までの窓は起動時刻が守る。
/// turn 中かは投入か turn の event だけが立てる。true で始めると、turn の無い engine が永久に寝ない。
/// replay で下ろすこともできない: Claude の未確定の本文は、長い tool の実行中も空なので turn の終わりと区別できない。
pub(crate) fn fresh_activity() -> (
    Arc<std::sync::atomic::AtomicU64>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    (Arc::new(now_ms().into()), Arc::new(false.into()))
}

impl ChatEngineSlot {
    /// 発話・回答の投入も活動に数える（最初の event が出るまで、古い活動時刻で寝かせない）。
    pub(crate) fn touch(&self) {
        self.last_event_at
            .store(now_ms(), std::sync::atomic::Ordering::Relaxed);
    }
}

impl Drop for ChatEngineSlot {
    fn drop(&mut self) {
        self.host.stop();
        // pump は broadcast Closed で自然終了するが、即時性のため明示 abort する。
        self.pump.abort();
    }
}

/// chat engine へ渡す発話の出どころ。呼び手に必ず選ばせ、自動注入が人の発話に紛れるのを防ぐ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOrigin<'a> {
    /// 人が Composer から送った発話。`client_id` は Codex が履歴との突き合わせに、Claude が発話の `uuid` に使う。
    /// `typed` は VP が前置きを足す前の本文（足していなければ `None`）。
    Human {
        client_id: Option<&'a str>,
        typed: Option<&'a str>,
    },
    /// wire 配送・nudge など、VP が代理で流し込む発話。
    Synthetic,
}

impl<'a> SubmitOrigin<'a> {
    #[cfg(test)]
    pub(crate) const HUMAN: Self = Self::Human {
        client_id: None,
        typed: None,
    };

    pub fn is_synthetic(self) -> bool {
        matches!(self, Self::Synthetic)
    }

    pub fn client_id(self) -> Option<&'a str> {
        match self {
            Self::Human { client_id, .. } => client_id,
            Self::Synthetic => None,
        }
    }

    pub fn typed(self) -> Option<&'a str> {
        match self {
            Self::Human { typed, .. } => typed,
            Self::Synthetic => None,
        }
    }
}

pub enum ChatHost {
    Claude(Box<ClaudeHost>),
    Codex(CodexAgentHost),
    Grok(AcpAgentHost),
    OpenCode(AcpAgentHost),
    Agy(AcpAgentHost),
    Muse(AcpAgentHost),
    Bokka(AcpAgentHost),
    Vpcode(VpcodeHost),
}

impl ChatHost {
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ConversationEvent> {
        match self {
            ChatHost::Claude(h) => h.subscribe(),
            ChatHost::Codex(h) => h.subscribe(),
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.subscribe(),
            ChatHost::Vpcode(h) => h.subscribe(),
        }
    }

    pub fn in_flight(&self) -> InFlight {
        match self {
            ChatHost::Claude(h) => h.in_flight(),
            ChatHost::Codex(h) => h.in_flight(),
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.in_flight(),
            ChatHost::Vpcode(h) => h.in_flight(),
        }
    }

    /// Context の内訳を持つのは Claude だけ。
    pub(crate) fn context_link(&self) -> Option<super::ContextLink> {
        match self {
            ChatHost::Claude(h) => Some(h.context_link()),
            _ => None,
        }
    }

    /// 次の発話の候補を出すのは Claude だけ。
    pub(crate) fn prompt_suggestions(&self) -> Option<super::PromptSuggestions> {
        match self {
            ChatHost::Claude(h) => Some(h.prompt_suggestions()),
            _ => None,
        }
    }

    /// 送った発話の行方が分かるのは、対応する Claude の CLI だけ。
    pub(crate) fn send_queue(&self) -> Option<super::SendQueue> {
        match self {
            ChatHost::Claude(h) => h.send_queue(),
            _ => None,
        }
    }

    pub fn session_init(&self) -> Option<ConversationEvent> {
        match self {
            ChatHost::Claude(h) => h.session_init(),
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.session_init(),
            ChatHost::Codex(_) | ChatHost::Vpcode(_) => None,
        }
    }

    /// replay の後に配り直す未回答の要求。ACP は pump が控えから配り直すので、ここには出ない。
    pub fn pending_interaction_events(&self) -> Vec<ConversationEvent> {
        match self {
            ChatHost::Claude(h) => h.pending_interaction_events(),
            _ => Vec::new(),
        }
    }

    /// replay の後に配り直す、走っている shell。
    pub fn running_shell_events(&self) -> Vec<ConversationEvent> {
        match self {
            ChatHost::Claude(h) => h.shells().events(),
            _ => Vec::new(),
        }
    }

    pub fn has_background_shell(&self) -> bool {
        matches!(self, ChatHost::Claude(h) if h.shells().any_in_background())
    }

    /// host 自身が知っている turn の有無。pump が `turn_active` へ写す値は、replay の間に来た発話を
    /// 知らない古い控えのことがある。`false` は「turn が無い」ではなく「host からは分からない」も含む。
    pub fn is_busy(&self) -> bool {
        match self {
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.is_busy(),
            ChatHost::Codex(h) => h.is_busy(),
            ChatHost::Claude(_) | ChatHost::Vpcode(_) => false,
        }
    }

    /// 利用者の回答を待っている要求があるか。ACP は pump が控えのカードから `turn_active` に反映する。
    /// Vpcode の承認は turn の中でしか出ない。
    pub fn awaits_answer(&self) -> bool {
        match self {
            ChatHost::Claude(h) => !h.pending_interaction_events().is_empty(),
            ChatHost::Codex(h) => h.awaits_answer(),
            _ => false,
        }
    }

    pub fn acp_config(&self) -> Option<super::acp_config::AcpConfigView> {
        match self {
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.config_view(),
            ChatHost::Claude(_) | ChatHost::Codex(_) | ChatHost::Vpcode(_) => None,
        }
    }

    pub fn exited(&self) -> bool {
        match self {
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.exited(),
            ChatHost::Codex(h) => h.exited(),
            ChatHost::Claude(_) | ChatHost::Vpcode(_) => false,
        }
    }

    pub fn take_replay_port(&self) -> Option<super::replay_source::ReplayPort> {
        match self {
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.take_replay_port(),
            ChatHost::Claude(_) | ChatHost::Codex(_) | ChatHost::Vpcode(_) => None,
        }
    }

    pub fn request_replay(&self) -> bool {
        match self {
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.request_replay(),
            ChatHost::Claude(_) | ChatHost::Codex(_) | ChatHost::Vpcode(_) => false,
        }
    }

    pub async fn restart_engine(&self) -> anyhow::Result<()> {
        match self {
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.restart().await.map_err(anyhow::Error::msg),
            ChatHost::Claude(_) | ChatHost::Codex(_) | ChatHost::Vpcode(_) => {
                anyhow::bail!("このエンジンは立て直しの口を持ちません")
            }
        }
    }

    pub fn commit_seq(&self) -> u64 {
        match self {
            ChatHost::Claude(h) => h.commit_seq(),
            ChatHost::Codex(h) => h.commit_seq(),
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.commit_seq(),
            ChatHost::Vpcode(h) => h.commit_seq(),
        }
    }

    pub fn pid(&self) -> Option<u32> {
        match self {
            ChatHost::Claude(h) => h.pid(),
            ChatHost::Codex(h) => h.pid(),
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.pid(),
            ChatHost::Vpcode(h) => h.pid(),
        }
    }

    #[cfg(test)]
    pub async fn submit(&self, prompt: &str) -> anyhow::Result<()> {
        self.submit_with_images(prompt, &[]).await
    }

    #[cfg(test)]
    pub async fn submit_with_images(
        &self,
        prompt: &str,
        images: &[super::host::ImageInput],
    ) -> anyhow::Result<()> {
        self.submit_from(
            SubmitOrigin::HUMAN,
            prompt,
            super::SubmitMedia::images(images),
        )
        .await
    }

    pub async fn submit_from(
        &self,
        origin: SubmitOrigin<'_>,
        prompt: &str,
        media: super::SubmitMedia<'_>,
    ) -> anyhow::Result<()> {
        let super::SubmitMedia { images, files } = media;
        // 画像と違い、捨てて text だけを送ることはしない（利用者には届いたように見える）。
        anyhow::ensure!(
            files.is_empty() || matches!(self, ChatHost::Agy(_)),
            "このエンジンはファイルの添付に対応していません"
        );
        match self {
            ChatHost::Agy(h) if !files.is_empty() => h.submit_with_files(prompt, images, files),
            ChatHost::Claude(h) => h.submit_with_images(prompt, images, origin).await,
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
                    ChatHost::Bokka(h) => {
                        vp_bokka::resident::touch();
                        h.submit(prompt).await
                    }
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
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.interrupt().await,
            ChatHost::Vpcode(h) => h.interrupt().await,
        }
    }

    pub fn stop(&mut self) {
        match self {
            // ClaudeHost の Child は kill_on_drop(true) なので host drop で停止する。
            ChatHost::Claude(_) => {}
            ChatHost::Codex(h) => h.stop(),
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.stop(),
            ChatHost::Vpcode(h) => h.stop(),
        }
    }

    pub async fn respond_permission(
        &self,
        request_id: &str,
        decision: PermissionDecision,
    ) -> anyhow::Result<()> {
        match self {
            ChatHost::Claude(h) => h.respond_permission(request_id, decision).await,
            ChatHost::Codex(h) => h.respond_permission(request_id, decision).await,
            ChatHost::Vpcode(h) => h.respond_permission(request_id, decision).await,
            // ACP engine は構造化質問（`elicitation/create` → Question）への回答だけを運ぶ。
            // tool の承認は host の政策（`auto_allow`）が答えるので、PromptCard には来ない。
            ChatHost::Grok(h)
            | ChatHost::OpenCode(h)
            | ChatHost::Agy(h)
            | ChatHost::Muse(h)
            | ChatHost::Bokka(h) => h.respond_permission(request_id, decision).await,
        }
    }

    pub async fn set_permission_mode(&self, mode: &str) -> anyhow::Result<()> {
        match self {
            ChatHost::Claude(h) => h.set_permission_mode(mode).await,
            ChatHost::Vpcode(h) => h.set_permission_mode(mode),
            ChatHost::Codex(_)
            | ChatHost::Grok(_)
            | ChatHost::OpenCode(_)
            | ChatHost::Agy(_)
            | ChatHost::Muse(_)
            | ChatHost::Bokka(_) => {
                anyhow::bail!("このエンジンは対話承認/permission mode を持ちません")
            }
        }
    }
}

#[cfg(test)]
mod tests {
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
    fn only_agy_advertises_file_attachments() {
        for engine in EngineKind::ALL {
            let support = engine.attachment_support();
            assert_eq!(support.is_some(), engine == EngineKind::Agy, "{engine:?}");
        }
        // agy 1.6.4 の実測。24 MiB は断られる。
        let agy = EngineKind::Agy.attachment_support().unwrap();
        assert_eq!(agy.max_bytes, 20 * 1024 * 1024);
        assert_eq!(agy.max_total_bytes, 30 * 1024 * 1024);
        assert!(!agy.media_types.iter().any(|m| m.starts_with("image/")));
    }
    #[test]
    fn image_input_capability_table() {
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

    #[test]
    fn from_stand_maps_all_known_stands() {
        assert_eq!(EngineKind::from_agent("claude"), Some(EngineKind::Claude));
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

    #[test]
    fn removed_engines_degrade_to_none() {
        assert_eq!(EngineKind::from_agent("cursor"), None, "cursor は撤去済み");
    }

    #[test]
    fn capability_table() {
        assert!(EngineKind::Claude.chat_capable());
        assert!(EngineKind::Codex.chat_capable());
        assert!(EngineKind::Grok.chat_capable());
        assert!(EngineKind::OpenCode.chat_capable());
        assert!(EngineKind::Agy.chat_capable());

        assert!(
            EngineKind::Claude.model_choices().is_empty(),
            "Claude の model 候補は固定表ではなく initialize catalog から投影する"
        );
        assert!(EngineKind::Grok.model_choices().is_empty());
        assert!(EngineKind::Codex.model_choices().is_empty());
        assert!(EngineKind::OpenCode.model_choices().is_empty());
        assert!(EngineKind::Agy.model_choices().is_empty());
        assert!(
            EngineKind::Vpcode
                .model_choices()
                .iter()
                .all(|c| !c.value.is_empty()),
            "vpcode に engine 既定は無いので空 value を載せない"
        );

        for k in EngineKind::ALL {
            assert!(
                k.effort_choices().is_empty(),
                "{k:?} は静的な固定 effort 表を持たない"
            );
        }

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
        assert_eq!(
            EngineKind::Vpcode
                .permission_choices()
                .iter()
                .map(|c| c.value.as_str())
                .collect::<Vec<_>>(),
            vec!["manual", "auto"],
        );
        for k in EngineKind::ALL {
            assert_eq!(
                k.tui_agent_capable(),
                !matches!(k, EngineKind::Vpcode | EngineKind::Bokka)
            );
        }
    }

    #[test]
    fn bokka_registration_and_capabilities() {
        let kind = EngineKind::from_agent("bokka").expect("Bokka must be registered");
        assert!(EngineKind::ALL.contains(&kind));
        assert_eq!(kind.agent_name(), "bokka");
        assert!(kind.chat_capable());
        assert!(!kind.tui_agent_capable());
        assert!(!kind.image_capable());
        assert!(!kind.takes_model_intent());
        assert!(kind.model_choices().is_empty());
        assert!(kind.effort_choices().is_empty());
        assert!(kind.permission_choices().is_empty());
    }
}
