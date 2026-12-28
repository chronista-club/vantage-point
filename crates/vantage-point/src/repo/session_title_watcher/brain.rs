//! 命名の頭脳の切り替え。`bokka.kdl` の `brain` を呼び出しのたびに読み、
//! `local`（既定）は loopback の常駐推論へ、`haiku` / `hydrogen` はフロンティア CLI の 1 ターンへ回す。
//!
//! 外へ送る会話は命名窓（`prompt_context`）だけ。現在のタイトルは送らない。
//! クラウドが失敗してもローカルへは切り替えず、その回の命名を見送る。

use super::*;
use vp_bokka::chat::BokkaChatRole;
use vp_bokka::companions::FrontierEngine;

/// クラウドの命名 1 回（日本語の再試行込み）の上限。`vp lane rename --auto` の
/// 応答待ち（30 秒）より短くする。実測は Haiku が約 2 秒、Hydrogen が約 12 秒（2026-12-28）。
const CLOUD_NAMING_BUDGET: Duration = Duration::from_secs(25);

/// フロンティア CLI の 1 ターン（テストで差し替える）。
#[async_trait::async_trait]
pub(super) trait FrontierTitleRunner: Send + Sync {
    async fn run(
        &self,
        engine: FrontierEngine,
        model: &str,
        system: &str,
        user: &str,
    ) -> Result<String, String>;
}

struct CliRunner;

#[async_trait::async_trait]
impl FrontierTitleRunner for CliRunner {
    async fn run(
        &self,
        engine: FrontierEngine,
        model: &str,
        system: &str,
        user: &str,
    ) -> Result<String, String> {
        vp_bokka::frontier::run_frontier_turn(
            engine,
            Some(model),
            system,
            &[(BokkaChatRole::User, user)],
        )
        .await
    }
}

pub(super) struct BrainSwitchingInfer {
    local: Arc<dyn LocalTitleInfer>,
    cloud: Arc<dyn FrontierTitleRunner>,
    /// `None` は常に `local`。
    roles_path: Option<PathBuf>,
    /// 命名 1 回分として固定した頭脳と締め切り。
    pinned: Option<(vp_bokka::SessionNamingBrain, tokio::time::Instant)>,
}

impl BrainSwitchingInfer {
    pub(super) fn new(local: Arc<dyn LocalTitleInfer>, roles_path: Option<PathBuf>) -> Self {
        Self {
            local,
            cloud: Arc::new(CliRunner),
            roles_path,
            pinned: None,
        }
    }

    async fn cloud_title(
        &self,
        brain: vp_bokka::SessionNamingBrain,
        engine: FrontierEngine,
        model: &str,
        prompt_context: &str,
        strict_japanese: bool,
    ) -> Result<String, String> {
        let system = if strict_japanese {
            format!("{SYSTEM_PROMPT}{JAPANESE_REINFORCEMENT}")
        } else {
            SYSTEM_PROMPT.to_string()
        };
        let user = build_title_user_prompt(prompt_context, None, strict_japanese);
        let label = brain.label();
        let deadline = self.pinned.map_or_else(
            || tokio::time::Instant::now() + CLOUD_NAMING_BUDGET,
            |(_, at)| at,
        );
        // 期限切れで future を捨てると CLI も止まる（unix は process group ごと）。
        let raw = tokio::time::timeout_at(deadline, self.cloud.run(engine, model, &system, &user))
            .await
            .map_err(|_| {
                format!(
                    "{label} が {} 秒以内に答えませんでした",
                    CLOUD_NAMING_BUDGET.as_secs()
                )
            })?
            .map_err(|e| format!("{label}: {e}"))?;
        sanitize_generated_title(&raw).ok_or_else(|| {
            format!(
                "{label} の応答からタイトルを抽出できません (raw=\"{}\")",
                truncate_for_log(&raw, 80)
            )
        })
    }
}

#[async_trait::async_trait]
impl LocalTitleInfer for BrainSwitchingInfer {
    async fn generate_title(
        &self,
        prompt_context: &str,
        current_title: Option<&str>,
        strict_japanese: bool,
    ) -> Option<String> {
        self.generate_title_diag(prompt_context, current_title, strict_japanese)
            .await
            .ok()
    }

    async fn generate_title_diag(
        &self,
        prompt_context: &str,
        current_title: Option<&str>,
        strict_japanese: bool,
    ) -> Result<String, String> {
        let brain = self.brain();
        match brain.frontier_target() {
            None => {
                self.local
                    .generate_title_diag(prompt_context, current_title, strict_japanese)
                    .await
            }
            Some((engine, model)) => {
                self.cloud_title(brain, engine, model, prompt_context, strict_japanese)
                    .await
            }
        }
    }

    fn pin(&self) -> Option<Arc<dyn LocalTitleInfer>> {
        Some(Arc::new(Self {
            local: self.local.clone(),
            cloud: self.cloud.clone(),
            roles_path: self.roles_path.clone(),
            pinned: Some((
                self.brain(),
                tokio::time::Instant::now() + CLOUD_NAMING_BUDGET,
            )),
        }))
    }

    fn brain(&self) -> vp_bokka::SessionNamingBrain {
        if let Some((brain, _)) = self.pinned {
            return brain;
        }
        self.roles_path
            .as_deref()
            .map(vp_bokka::load_role_states)
            .unwrap_or_default()
            .session_naming_brain
    }

    async fn embed_text(&self, text: &str) -> Option<Vec<f32>> {
        self.local.embed_text(text).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vp_bokka::SessionNamingBrain;

    #[derive(Default)]
    struct FakeLocal(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl LocalTitleInfer for FakeLocal {
        async fn generate_title(&self, ctx: &str, _: Option<&str>, _: bool) -> Option<String> {
            self.0.lock().unwrap().push(format!("title:{ctx}"));
            Some("ローカル命名".into())
        }
        async fn embed_text(&self, text: &str) -> Option<Vec<f32>> {
            self.0.lock().unwrap().push(format!("embed:{text}"));
            Some(vec![1.0])
        }
    }

    /// `reply` が `None` なら返事をしない（タイムアウトの確認用）。
    struct FakeCloud {
        reply: Option<Result<String, String>>,
        calls: Mutex<Vec<(FrontierEngine, String, String, String)>>,
    }

    #[async_trait::async_trait]
    impl FrontierTitleRunner for FakeCloud {
        async fn run(
            &self,
            engine: FrontierEngine,
            model: &str,
            system: &str,
            user: &str,
        ) -> Result<String, String> {
            self.calls.lock().unwrap().push((
                engine,
                model.to_string(),
                system.to_string(),
                user.to_string(),
            ));
            match &self.reply {
                Some(r) => r.clone(),
                None => std::future::pending().await,
            }
        }
    }

    struct Rig {
        _tmp: tempfile::TempDir,
        path: PathBuf,
        local: Arc<FakeLocal>,
        cloud: Arc<FakeCloud>,
        infer: BrainSwitchingInfer,
    }

    fn rig(brain: SessionNamingBrain, reply: Option<Result<&str, &str>>) -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bokka.kdl");
        vp_bokka::set_session_naming_brain(&path, brain).unwrap();
        let local = Arc::new(FakeLocal::default());
        let cloud = Arc::new(FakeCloud {
            reply: reply.map(|r| r.map(str::to_string).map_err(str::to_string)),
            calls: Mutex::default(),
        });
        let infer = BrainSwitchingInfer {
            local: local.clone(),
            cloud: cloud.clone(),
            roles_path: Some(path.clone()),
            pinned: None,
        };
        Rig {
            _tmp: tmp,
            path,
            local,
            cloud,
            infer,
        }
    }

    #[tokio::test]
    async fn local_brain_and_missing_config_never_reach_the_cloud() {
        let r = rig(SessionNamingBrain::Local, Some(Ok("クラウド命名")));
        let got = generate_japanese_title_diag(&r.infer, "ctx", None).await;
        assert_eq!(got.as_deref(), Ok("ローカル命名"));

        std::fs::write(&r.path, "role {{{ broken").unwrap();
        let got = generate_japanese_title_diag(&r.infer, "ctx", None).await;
        assert_eq!(got.as_deref(), Ok("ローカル命名"));

        let no_path = BrainSwitchingInfer {
            local: r.local.clone(),
            cloud: r.cloud.clone(),
            roles_path: None,
            pinned: None,
        };
        assert_eq!(no_path.brain(), SessionNamingBrain::Local);
        assert!(r.cloud.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cloud_brain_sends_only_the_window_and_follows_the_file_per_call() {
        for (brain, engine, model) in [
            (SessionNamingBrain::Haiku, FrontierEngine::Claude, "haiku"),
            (
                SessionNamingBrain::Hydrogen,
                FrontierEngine::Agy,
                "gemini-4-hydrogen-low",
            ),
        ] {
            let r = rig(brain, Some(Ok("**クラウド命名**\n")));
            let got =
                generate_japanese_title_diag(&r.infer, "User: 窓の本文", Some("OLD-TITLE")).await;
            assert_eq!(got.as_deref(), Ok("クラウド命名"), "出力は同じ掃除を通る");
            let calls = r.cloud.calls.lock().unwrap().clone();
            assert_eq!(calls.len(), 1);
            let (e, m, system, user) = &calls[0];
            assert_eq!((*e, m.as_str()), (engine, model));
            assert_eq!(system, SYSTEM_PROMPT);
            assert_eq!(
                user,
                &build_title_user_prompt("User: 窓の本文", None, false)
            );
            assert!(r.local.0.lock().unwrap().is_empty());
            // embedding はいつもローカル
            assert!(r.infer.embed_text("x").await.is_some());

            vp_bokka::set_session_naming_brain(&r.path, SessionNamingBrain::Local).unwrap();
            let got = generate_japanese_title_diag(&r.infer, "ctx", None).await;
            assert_eq!(got.as_deref(), Ok("ローカル命名"));
            assert_eq!(r.cloud.calls.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn cloud_failure_is_not_retried_and_does_not_fall_back_to_local() {
        let r = rig(SessionNamingBrain::Haiku, Some(Err("Not logged in")));
        let err = generate_japanese_title_diag(&r.infer, "ctx", None)
            .await
            .unwrap_err();
        assert!(
            err.contains("Haiku") && err.contains("Not logged in"),
            "{err}"
        );
        assert_eq!(r.cloud.calls.lock().unwrap().len(), 1);
        assert!(r.local.0.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn cloud_call_is_cut_off_at_the_title_timeout() {
        let r = rig(SessionNamingBrain::Hydrogen, None);
        let started = tokio::time::Instant::now();
        let err = generate_japanese_title_diag(&r.infer, "ctx", None)
            .await
            .unwrap_err();
        assert!(err.contains("25 秒"), "{err}");
        assert_eq!(started.elapsed(), CLOUD_NAMING_BUDGET);
    }

    #[tokio::test]
    async fn english_only_cloud_reply_is_retried_with_the_japanese_reinforcement() {
        let r = rig(SessionNamingBrain::Haiku, Some(Ok("English only")));
        assert!(
            generate_japanese_title_diag(&r.infer, "ctx", None)
                .await
                .is_err()
        );
        let calls = r.cloud.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert!(calls[1].2.ends_with(JAPANESE_REINFORCEMENT));
    }

    #[tokio::test]
    async fn chain_log_names_the_cloud_destination() {
        let r = rig(SessionNamingBrain::Haiku, Some(Ok("クラウド命名")));
        let tmp = r._tmp.path().to_path_buf();
        let store = vp_chains::ChainStore::at(tmp.join("chains"));
        let target = SessionTitleTarget {
            state_dir: tmp.clone(),
            repo: "repo".into(),
            lane: "lead".into(),
            default_agent: "claude".into(),
            session: 1,
            cwd: Some(tmp.clone()),
        };
        let handle = Arc::new(
            SessionTitleHandle::with_components(
                target,
                WatcherPolicy::default(),
                Arc::new(r.infer),
                None,
                true,
            )
            .with_chain_store(Some(store.clone())),
        );
        let turn = "User: x\nAssistant: y".to_string();
        handle
            .on_external_snapshot_at(
                CompletedTurnSnapshot {
                    window_text: turn.clone(),
                    recent_text: turn,
                },
                1000,
            )
            .unwrap()
            .await
            .unwrap();
        let run = store.list().remove(0);
        let logs = vp_chains::driver::read_logs(&store, &run.run_id, 50).unwrap();
        assert!(logs.contains("クラウドの Haiku"), "{logs}");
        assert!(logs.contains("外部送信あり"), "{logs}");
    }

    #[tokio::test(start_paused = true)]
    async fn one_naming_keeps_its_brain_and_one_budget_across_the_retry() {
        let r = rig(SessionNamingBrain::Haiku, Some(Ok("English only")));
        let naming = r.infer.pin().expect("頭脳を固定した 1 回分");
        vp_bokka::set_session_naming_brain(&r.path, SessionNamingBrain::Local).unwrap();
        assert!(
            generate_japanese_title_diag(naming.as_ref(), "ctx", None)
                .await
                .is_err()
        );
        assert_eq!(r.cloud.calls.lock().unwrap().len(), 2, "再試行も同じ頭脳");
        assert!(r.local.0.lock().unwrap().is_empty());

        // 締め切りは 1 回の命名につき 1 つ（再試行で延びない）。
        let r = rig(SessionNamingBrain::Hydrogen, None);
        let naming = r.infer.pin().unwrap();
        tokio::time::advance(CLOUD_NAMING_BUDGET - Duration::from_secs(1)).await;
        let started = tokio::time::Instant::now();
        assert!(naming.generate_title_diag("ctx", None, true).await.is_err());
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }
}
