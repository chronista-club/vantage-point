//! 稼働中の `ClaudeHost` と VP の間の契約（synthetic 注入 / session 名の双方向同期）を、
//! 実 CLI 2.1.355 で観測した frame の形を返す fake claude で確かめる。
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::conversation::{ChatEngineSlot, ChatHost, ClaudeHost, ClaudeHostConfig};
use crate::lane::session_registry::{self, SessionEntry, SessionMode, TitleOrigin};
use crate::repo::lane::LaneAddress;
use crate::repo::state::{RepoState, build_test_app_state, insert_test_lane};
use crate::repo::unison_server::dispatch_repo_method;

/// stdin を全行 log に残す。rename_session には実 CLI と同じ順（title frame → 応答）で返し、
/// `/rename X` という発話には title frame だけを返す。
const FAKE_CLAUDE: &str = r#"#!/bin/sh
case "$*" in *--input-format*) ;; *) exit 1 ;; esac
frame() { printf '{"type":"system","subtype":"session_title_changed","title":"%s","session_id":"s"}\n' "$1"; }
while IFS= read -r line; do
  printf '%s\n' "$line" >> '@DIR@/stdin.log'
  rid=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"subtype":"initialize"'*)
      [ -f '@DIR@/startup-title' ] && frame "$(cat '@DIR@/startup-title')"
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"models":[{"value":"default","displayName":"Default"}]}}}\n' "$rid" ;;
    *'"subtype":"rename_session"'*)
      t=$(printf '%s\n' "$line" | sed -n 's/.*"title":"\([^"]*\)".*/\1/p')
      if [ -f '@DIR@/interleave' ]; then frame "$(cat '@DIR@/interleave')"; rm '@DIR@/interleave'; fi
      [ -f '@DIR@/die-on-rename' ] && exit 0
      if [ -f '@DIR@/reject' ]; then
        printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"rejected"}}\n' "$rid"
        continue
      fi
      frame "$t"
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$rid" ;;
    *'"subtype":"get_context_usage"'*)
      if [ -f '@DIR@/hold' ]; then
        rm '@DIR@/hold'
        printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":%s}}\n' "$rid" "$(cat '@DIR@/context.json')" > '@DIR@/held-reply'
        continue
      fi
      [ -f '@DIR@/context-error' ] && printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"busy"}}\n' "$rid" && continue
      [ -f '@DIR@/context.json' ] && printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":%s}}\n' "$rid" "$(cat '@DIR@/context.json')" ;;
    *'"subtype":"set_model"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$rid" ;;
    *'"text":"turn"'*)
      cat '@DIR@/turn.jsonl'
      [ -f '@DIR@/held-reply' ] && cat '@DIR@/held-reply' && rm '@DIR@/held-reply' ;;
    *'"text":"die"'*) exit 0 ;;
    *'/rename '*)
      frame "$(printf '%s\n' "$line" | sed -n 's/.*\/rename \([^"]*\)".*/\1/p')" ;;
  esac
done
"#;

struct Rig {
    state: Arc<RepoState>,
    addr: LaneAddress,
    dir: PathBuf,
    notified: Arc<AtomicUsize>,
    _isolated: crate::test_env::StateDirGuard,
}

impl Rig {
    async fn new(repo: &str) -> Self {
        let isolated = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, repo, SessionMode::Gui).await;
        let dir = isolated.path().to_path_buf();
        let script = dir.join("fake-claude");
        std::fs::write(
            &script,
            FAKE_CLAUDE.replace("@DIR@", &dir.to_string_lossy()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            state,
            addr,
            dir,
            notified: Arc::default(),
            _isolated: isolated,
        }
    }

    /// host を起こして pool に載せ、initialize の応答（= catalog 通知 1 回）まで待つ。
    async fn start(&self) {
        let host = self.spawn_host();
        let pump = tokio::spawn(async {});
        self.attach(host, pump).await;
    }

    fn spawn_host(&self) -> ClaudeHost {
        let notified = Arc::clone(&self.notified);
        ClaudeHost::spawn_with_projection_observer(
            ClaudeHostConfig {
                cwd: self.dir.to_string_lossy().into_owned(),
                repo: self.addr.repo.clone(),
                lane: "lead".into(),
                lane_label: "lead".into(),
                session_key: 1,
                resume_session_id: None,
                settings: Default::default(),
                claude_cli_path: Some(self.dir.join("fake-claude").to_string_lossy().into()),
            },
            None,
            Some(Arc::new(move || {
                notified.fetch_add(1, Ordering::SeqCst);
            })),
        )
        .expect("spawn")
    }

    async fn attach(&self, host: ClaudeHost, pump: tokio::task::JoinHandle<()>) {
        self.state
            .lane_pool
            .write()
            .await
            .insert_chat_engine_for_test(
                &self.addr,
                1,
                ChatEngineSlot {
                    host: ChatHost::Claude(host),
                    pump,
                    last_event_at: Default::default(),
                    turn_active: Default::default(),
                },
            );
        self.until("initialize 応答", |r| r.notified() >= 1).await;
    }

    fn notified(&self) -> usize {
        self.notified.load(Ordering::SeqCst)
    }

    fn stdin(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("stdin.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    fn renames(&self) -> Vec<String> {
        self.stdin()
            .iter()
            .filter(|v| v["request"]["subtype"] == "rename_session")
            .map(|v| v["request"]["title"].as_str().unwrap().to_string())
            .collect()
    }

    fn users(&self) -> Vec<Value> {
        self.stdin()
            .into_iter()
            .filter(|v| v["type"] == "user")
            .collect()
    }

    fn entry(&self) -> SessionEntry {
        session_registry::load(&self.addr.repo, "lead", "claude").sessions[0].clone()
    }

    async fn until(&self, what: &str, cond: impl Fn(&Self) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !cond(self) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{what} に届かない: renames={:?} entry={:?}",
                self.renames(),
                self.entry().title
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 連鎖が無いことを見るための静止待ち。
    async fn settle(&self) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    async fn call(&self, method: &str, mut payload: Value) -> Value {
        payload["lane"] = json!(self.addr.canonical());
        dispatch_repo_method(&self.state, method, payload)
            .await
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }
}

#[tokio::test]
async fn only_automatic_injection_is_marked_synthetic() {
    let rig = Rig::new("syn").await;
    rig.start().await;
    rig.call("conversation_submit", json!({"prompt": "人の発話"}))
        .await;
    rig.call("conversation_nudge", json!({"text": "wire 配送"}))
        .await;
    rig.call("lane_nudge", json!({"text": "手動 nudge"})).await;
    rig.until("3 発話", |r| r.users().len() == 3).await;
    let users = rig.users();
    assert!(
        users[0].get("isSynthetic").is_none(),
        "人の発話には付けない: {}",
        users[0]
    );
    for (i, text) in [(1, "wire 配送"), (2, "手動 nudge")] {
        assert_eq!(users[i]["isSynthetic"], true, "{}", users[i]);
        assert_eq!(users[i]["message"]["content"][0]["text"], text);
    }
}

#[tokio::test]
async fn vp_rename_reaches_engine_once_and_echo_does_not_loop() {
    let rig = Rig::new("push").await;
    rig.start().await;
    let before = rig.notified();
    rig.call("session_set_title", json!({"session": 1, "title": "設計"}))
        .await;
    rig.until("rename 1 回", |r| r.renames().len() == 1).await;
    rig.settle().await;
    assert_eq!(rig.renames(), ["設計"], "往復は 1 回で収束する");
    assert_eq!(rig.notified(), before, "自分の echo で再投影しない");

    // 同名の再設定は engine に送らず、解除も送らない（CLI は空の title を拒否する）。
    rig.call("session_set_title", json!({"session": 1, "title": "設計"}))
        .await;
    rig.call("session_set_title", json!({"session": 1, "title": null}))
        .await;
    rig.settle().await;
    assert_eq!(rig.renames(), ["設計"]);
    assert_eq!(rig.entry().title, None);
}

#[tokio::test]
async fn auto_title_reaches_engine_and_echo_keeps_auto_origin() {
    let rig = Rig::new("auto").await;
    rig.start().await;
    rig.call(
        "session_auto_title",
        json!({"session": 1, "stage": "apply", "proposed": "設計の相談"}),
    )
    .await;
    rig.until("rename 1 回", |r| r.renames().len() == 1).await;
    rig.settle().await;
    let entry = rig.entry();
    assert_eq!(rig.renames(), [entry.title.clone().unwrap()]);
    assert_eq!(
        entry.title_origin,
        Some(TitleOrigin::Auto),
        "echo で Manual に昇格させると、以後の自動命名が止まる"
    );
}

/// GUI chat のターン完了で走る裏の自動命名も、同じ host に届く。
#[tokio::test]
async fn background_naming_handle_pushes_saved_title() {
    use crate::repo::session_title_watcher::{SessionTitleHandle, SessionTitleTarget};
    let rig = Rig::new("bg").await;
    rig.start().await;
    let handle = SessionTitleHandle::for_session(
        SessionTitleTarget {
            state_dir: crate::config::vp_state_dir(),
            repo: "bg".into(),
            lane: "lead".into(),
            default_agent: "claude".into(),
            session: 1,
            cwd: None,
        },
        None,
    );
    let engine = rig
        .state
        .lane_pool
        .read()
        .await
        .claude_live_config_handle(&rig.addr, 1)
        .unwrap();
    handle.bind_engine(engine);
    handle.apply_proposed_title("裏の命名", false, false).await;
    rig.until("rename 1 回", |r| r.renames().len() == 1).await;
    assert_eq!(rig.renames(), ["裏の命名"]);
}

#[tokio::test]
async fn engine_rename_updates_registry_once_and_is_not_sent_back() {
    let rig = Rig::new("pull").await;
    rig.start().await;
    let before = rig.notified();
    for _ in 0..2 {
        rig.call("conversation_submit", json!({"prompt": "/rename 調査"}))
            .await;
    }
    rig.until("registry 反映", |r| {
        r.entry().title.as_deref() == Some("調査")
    })
    .await;
    rig.settle().await;
    assert_eq!(rig.entry().title_origin, Some(TitleOrigin::Manual));
    assert_eq!(rig.notified(), before + 1, "同名の 2 通目は変更なし");
    assert_eq!(rig.renames(), Vec::<String>::new(), "engine へ送り返さない");
}

/// resume 直後の frame は変更ではなく現在値の申告。休眠中に VP で変えた名前を古い名前で潰さない。
#[tokio::test]
async fn name_changed_while_dormant_wins_over_startup_frame() {
    let rig = Rig::new("wake").await;
    session_registry::set_title("wake", "lead", "claude", Some(1), Some("新しい名前")).unwrap();
    std::fs::write(rig.dir.join("startup-title"), "古い名前").unwrap();
    rig.start().await;
    rig.until("起動時の同期", |r| r.renames().len() == 1).await;
    rig.settle().await;
    assert_eq!(rig.renames(), ["新しい名前"]);
    assert_eq!(rig.entry().title.as_deref(), Some("新しい名前"));
}

/// VP で名前を解除した session を起こしても、engine に残る旧名で復活させない。
#[tokio::test]
async fn cleared_title_is_not_revived_by_startup_frame() {
    let rig = Rig::new("clear").await;
    std::fs::write(rig.dir.join("startup-title"), "古い名前").unwrap();
    rig.start().await;
    rig.settle().await;
    assert_eq!(rig.entry().title, None);
}

/// VP の rename の処理前に engine 側で別名が付いても、両者は最後に処理された名前で一致する。
#[tokio::test]
async fn interleaved_engine_rename_converges_to_engine_final_name() {
    let rig = Rig::new("race").await;
    rig.start().await;
    std::fs::write(rig.dir.join("interleave"), "割り込み").unwrap();
    rig.call("session_set_title", json!({"session": 1, "title": "VP 側"}))
        .await;
    rig.until("rename 1 回", |r| r.renames().len() == 1).await;
    rig.settle().await;
    assert_eq!(rig.renames(), ["VP 側"]);
    assert_eq!(rig.entry().title.as_deref(), Some("VP 側"));
}

#[tokio::test]
async fn finished_engine_does_not_fail_registry_update() {
    let rig = Rig::new("dead").await;
    rig.start().await;
    let engine = {
        let pool = rig.state.lane_pool.read().await;
        pool.claude_live_config_handle(&rig.addr, 1).unwrap()
    };
    rig.call("conversation_submit", json!({"prompt": "die"}))
        .await;
    rig.until("process の終了", |_| engine.is_finished()).await;
    // slot が残ったまま（idle 回収の前）と、回収された後。
    rig.call(
        "session_set_title",
        json!({"session": 1, "title": "終了後"}),
    )
    .await;
    assert_eq!(rig.entry().title.as_deref(), Some("終了後"));
    rig.state
        .lane_pool
        .write()
        .await
        .drop_chat_engine(&rig.addr, Some(1));
    rig.call(
        "session_set_title",
        json!({"session": 1, "title": "休眠中"}),
    )
    .await;
    assert_eq!(rig.entry().title.as_deref(), Some("休眠中"));
}

/// engine が受け取らなくても VP での改名は取り消さず、再送も連鎖させない。
#[tokio::test]
async fn rename_without_acceptance_keeps_vp_name_and_does_not_retry() {
    for failure in ["reject", "die-on-rename"] {
        let rig = Rig::new("refused").await;
        rig.start().await;
        let before = rig.notified();
        std::fs::write(rig.dir.join(failure), "").unwrap();
        rig.call(
            "session_set_title",
            json!({"session": 1, "title": "一つ目"}),
        )
        .await;
        rig.until("rename 1 回", |r| r.renames().len() == 1).await;
        rig.settle().await;
        assert_eq!(rig.renames(), ["一つ目"], "{failure}");
        assert_eq!(rig.entry().title.as_deref(), Some("一つ目"), "{failure}");
        assert_eq!(rig.notified(), before, "{failure}");

        // 前の送信が閉じていて、次の改名を塞がない。
        rig.call(
            "session_set_title",
            json!({"session": 1, "title": "二つ目"}),
        )
        .await;
        assert_eq!(rig.entry().title.as_deref(), Some("二つ目"), "{failure}");
        if failure == "reject" {
            rig.until("次の rename", |r| r.renames().len() == 2).await;
        }
    }
}

/// 拒否された送信の間に engine 側で付いた名前には、registry が 1 回だけ揃う。
#[tokio::test]
async fn rejected_rename_settles_on_name_left_in_engine() {
    let rig = Rig::new("reject").await;
    rig.start().await;
    let before = rig.notified();
    std::fs::write(rig.dir.join("interleave"), "割り込み").unwrap();
    std::fs::write(rig.dir.join("reject"), "").unwrap();
    rig.call("session_set_title", json!({"session": 1, "title": "VP 側"}))
        .await;
    rig.until("engine の名前", |r| {
        r.entry().title.as_deref() == Some("割り込み")
    })
    .await;
    rig.settle().await;
    assert_eq!(rig.renames(), ["VP 側"], "再送を連鎖させない");
    assert_eq!(rig.notified(), before + 1);
}

/// context の event だけを読む購読者。
struct ContextFeed(tokio::sync::mpsc::Receiver<(String, crate::protocol::RepoMessage)>);

impl ContextFeed {
    /// GUI に渡る JSON で、次の `kind` を待つ。
    async fn next(&mut self, kind: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (_, message) = self.0.recv().await.expect("router");
                let message = serde_json::to_value(message).unwrap();
                if message["event"]["kind"] == kind {
                    return message;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{kind} が届かない"))
    }

    fn assert_no_context(&mut self) {
        while let Ok((_, message)) = self.0.try_recv() {
            let message = serde_json::to_value(message).unwrap();
            assert_ne!(message["event"]["kind"], "context_usage", "{message}");
        }
    }
}

/// `start` と同じだが、本物の pump で router まで流す。
async fn start_with_feed(rig: &Rig) -> ContextFeed {
    let router = Arc::clone(&rig.state.topic_router);
    let topic = format!(
        "repo/conversation/data/{}/event",
        rig.addr.canonical().replace('/', "~")
    );
    let (_, rx) = router.subscribe(&topic).await;
    let host = rig.spawn_host();
    let pump =
        crate::repo::conversation_pump::spawn_recovering_conversation_pump_with_title_watcher(
            rig.addr.canonical(),
            1,
            host.subscribe(),
            router,
            None,
            Default::default(),
            Default::default(),
            None,
            None,
            None,
            Some(host.context_link()),
        );
    rig.attach(host, pump).await;
    ContextFeed(rx)
}

fn context_response(tokens: u64, window: u64) -> String {
    json!({
        "totalTokens": tokens, "maxTokens": window, "rawMaxTokens": window,
        "categories": [{"id": "messages", "name": "Messages", "tokens": tokens, "kind": "used"}],
    })
    .to_string()
}

fn assert_context(message: &Value, tokens: u64, window: u64) {
    assert_eq!(message["event"]["context_tokens"], tokens, "{message}");
    assert_eq!(message["event"]["context_window"], window, "{message}");
    assert_eq!(message["context_breakdown"][0]["id"], "messages");
    assert_eq!(message["context_breakdown"][0]["tokens"], tokens);
}

#[tokio::test]
async fn context_arrives_before_the_first_turn_and_after_each_turn() {
    let rig = Rig::new("ctx").await;
    std::fs::write(rig.dir.join("context.json"), context_response(300, 900)).unwrap();
    let mut feed = start_with_feed(&rig).await;
    assert_context(&feed.next("context_usage").await, 300, 900);
    assert!(rig.users().is_empty(), "turn を起こさない");

    // 開き直した GUI には、内訳を消す ReplayStart より後に、取り直した値が届く。
    std::fs::write(rig.dir.join("context.json"), context_response(350, 900)).unwrap();
    rig.call("conversation_demand_start", json!({"session": 1}))
        .await;
    feed.next("replay_end").await;
    assert_context(&feed.next("context_usage").await, 350, 900);

    std::fs::write(rig.dir.join("context.json"), context_response(400, 900)).unwrap();
    std::fs::write(
        rig.dir.join("turn.jsonl"),
        concat!(
            r#"{"type":"result","subtype":"success","is_error":false,"session_id":"s","modelUsage":{"m":{"contextWindow":1000}}}"#,
            "\n"
        ),
    )
    .unwrap();
    rig.call("conversation_submit", json!({"prompt": "turn"}))
        .await;
    let done = feed.next("turn_completed").await;
    assert_eq!(
        done["event"]["context_window"], 900,
        "分母は get_context_usage に揃える"
    );
    assert!(done.get("context_breakdown").is_none());
    assert_context(&feed.next("context_usage").await, 400, 900);

    // model を替えると分母が変わるので、turn を待たずに取り直す。
    std::fs::write(rig.dir.join("context.json"), context_response(400, 200)).unwrap();
    let engine = rig
        .state
        .lane_pool
        .read()
        .await
        .claude_live_config_handle(&rig.addr, 1)
        .unwrap();
    engine.set_model(Some("haiku")).await.unwrap();
    assert_context(&feed.next("context_usage").await, 400, 200);
}

/// 取り直しに失敗したら、前の turn の値を開き直した GUI に配らない。
#[tokio::test]
async fn stale_context_is_not_replayed_after_a_failed_refresh() {
    let rig = Rig::new("ctxstale").await;
    std::fs::write(rig.dir.join("context.json"), context_response(300, 900)).unwrap();
    let mut feed = start_with_feed(&rig).await;
    feed.next("context_usage").await;
    std::fs::write(rig.dir.join("context-error"), "").unwrap();
    std::fs::write(
        rig.dir.join("turn.jsonl"),
        concat!(
            r#"{"type":"result","subtype":"success","is_error":false,"session_id":"s"}"#,
            "\n"
        ),
    )
    .unwrap();
    rig.call("conversation_submit", json!({"prompt": "turn"}))
        .await;
    feed.next("turn_completed").await;
    rig.settle().await;
    rig.call("conversation_demand_start", json!({"session": 1}))
        .await;
    feed.next("replay_end").await;
    rig.settle().await;
    feed.assert_no_context();
}

/// turn の前に頼んだ応答が turn の後に届いても、進んだゲージを戻さない（次の取り直しが失敗しても）。
#[tokio::test]
async fn context_requested_before_the_turn_ended_is_discarded() {
    let rig = Rig::new("ctxlate").await;
    std::fs::write(rig.dir.join("context.json"), context_response(300, 900)).unwrap();
    std::fs::write(rig.dir.join("hold"), "").unwrap();
    std::fs::write(rig.dir.join("context-error"), "").unwrap();
    std::fs::write(
        rig.dir.join("turn.jsonl"),
        concat!(
            r#"{"type":"result","subtype":"success","is_error":false,"session_id":"s"}"#,
            "\n"
        ),
    )
    .unwrap();
    let mut feed = start_with_feed(&rig).await;
    rig.until("応答の保留", |r| r.dir.join("held-reply").exists())
        .await;
    rig.call("conversation_submit", json!({"prompt": "turn"}))
        .await;
    feed.next("turn_completed").await;
    rig.until("応答の放出", |r| !r.dir.join("held-reply").exists())
        .await;
    rig.settle().await;
    feed.assert_no_context();
}

/// `get_context_usage` を知らない CLI では、従来どおり turn 完了の値だけが届く。
#[tokio::test]
async fn context_falls_back_to_turn_completed_without_support() {
    let rig = Rig::new("ctxold").await;
    std::fs::write(
        rig.dir.join("turn.jsonl"),
        concat!(
            r#"{"type":"result","subtype":"success","is_error":false,"session_id":"s","modelUsage":{"m":{"contextWindow":1000}}}"#,
            "\n"
        ),
    )
    .unwrap();
    let mut feed = start_with_feed(&rig).await;
    rig.call("conversation_submit", json!({"prompt": "turn"}))
        .await;
    let done = feed.next("turn_completed").await;
    assert_eq!(done["event"]["context_window"], 1000);
}

fn can_use_tool(id: &str, tool: &str, input: Value) -> Value {
    json!({
        "type": "control_request", "request_id": id,
        "request": {"subtype": "can_use_tool", "tool_name": tool, "input": input},
    })
}

/// 質問 `q1` と承認 `p1` をこの順で出し、両方が購読者に届くまで待つ。
async fn ask_two(rig: &Rig, feed: &mut ContextFeed) {
    emit_frames(
        rig,
        &[
            can_use_tool(
                "q1",
                "AskUserQuestion",
                json!({"questions": [{"question": "どれ?", "header": "色", "options": [{"label": "赤"}]}]}),
            ),
            can_use_tool("p1", "Bash", json!({"command": "ls"})),
        ],
    )
    .await;
    assert_eq!(
        feed.next("question").await["event"]["request_id"],
        json!("q1")
    );
    assert_eq!(
        feed.next("permission_request").await["event"]["request_id"],
        json!("p1")
    );
}

/// engine の stdout に frame を流させる。
async fn emit_frames(rig: &Rig, frames: &[Value]) {
    let lines: String = frames.iter().map(|f| format!("{f}\n")).collect();
    std::fs::write(rig.dir.join("turn.jsonl"), lines).unwrap();
    rig.call("conversation_submit", json!({"prompt": "turn"}))
        .await;
}

async fn answer(rig: &Rig, id: &str) -> Result<Value, String> {
    dispatch_repo_method(
        &rig.state,
        "conversation_respond",
        json!({"lane": rig.addr.canonical(), "session": 1, "request_id": id, "behavior": "allow"}),
    )
    .await
}

fn responses(rig: &Rig) -> Vec<String> {
    rig.stdin()
        .iter()
        .filter(|v| v["type"] == "control_response")
        .map(|v| v["response"]["request_id"].as_str().unwrap().to_string())
        .collect()
}

/// 開き直した client に届く列の、`ReplayEnd` より後の対話カード。
async fn cards_after_replay(rig: &Rig, feed: &mut ContextFeed) -> Vec<(String, String)> {
    rig.call("conversation_demand_start", json!({"session": 1}))
        .await;
    feed.next("replay_end").await;
    let mut cards = Vec::new();
    while let Ok((_, message)) = feed.0.try_recv() {
        let event = serde_json::to_value(message).unwrap()["event"].clone();
        if let Some(id) = event["request_id"].as_str() {
            cards.push((event["kind"].as_str().unwrap().to_string(), id.to_string()));
        }
    }
    cards
}

fn card(kind: &str, id: &str) -> (String, String) {
    (kind.into(), id.into())
}

#[tokio::test]
async fn unanswered_cards_are_redelivered_in_order_after_replay_end() {
    let rig = Rig::new("cards").await;
    let mut feed = start_with_feed(&rig).await;
    ask_two(&rig, &mut feed).await;
    // 会話 id の無い session と、transcript を読む session の両方の経路。
    for conversation in [None, Some("no-such-transcript")] {
        session_registry::set_conversation("cards", "lead", "claude", 1, conversation).unwrap();
        assert_eq!(
            cards_after_replay(&rig, &mut feed).await,
            [card("question", "q1"), card("permission_request", "p1")],
            "conversation={conversation:?}"
        );
    }
    answer(&rig, "q1").await.unwrap();
    feed.next("permission_cancelled").await;
    assert_eq!(
        cards_after_replay(&rig, &mut feed).await,
        [card("permission_request", "p1")],
        "回答済みは配り直さない"
    );
}

#[tokio::test]
async fn answering_closes_the_card_everywhere_and_a_second_answer_is_refused() {
    let rig = Rig::new("answer").await;
    let mut feed = start_with_feed(&rig).await;
    ask_two(&rig, &mut feed).await;

    answer(&rig, "p1").await.unwrap();
    let closed = feed.next("permission_cancelled").await;
    assert_eq!(
        closed["event"]["request_id"], "p1",
        "答えた要求だけを閉じる"
    );
    rig.until("回答", |r| responses(r) == ["p1"]).await;

    for id in ["p1", "unknown"] {
        assert!(
            answer(&rig, id).await.is_err(),
            "{id} への回答は受け付けない"
        );
    }
    rig.settle().await;
    assert_eq!(responses(&rig), ["p1"], "engine へ余分な応答を送らない");
    assert!(answer(&rig, "q1").await.is_ok(), "残りの要求には答えられる");
}

/// engine が自分で取り下げた要求（中断など）も、答えた要求と同じに扱う。
#[tokio::test]
async fn request_withdrawn_by_the_engine_is_closed_refused_and_not_redelivered() {
    use crate::conversation::progress::ProgressPhase;
    let rig = Rig::new("withdrawn").await;
    let mut feed = start_with_feed(&rig).await;
    emit_frames(&rig, &[can_use_tool("p1", "Bash", json!({}))]).await;
    feed.next("permission_request").await;
    emit_frames(
        &rig,
        &[json!({"type": "control_cancel_request", "request_id": "p1"})],
    )
    .await;
    let closed = feed.next("permission_cancelled").await;
    assert_eq!(closed["event"]["request_id"], "p1");
    let progress = rig
        .state
        .topic_router
        .conversation_progress
        .view(&rig.addr.canonical(), 1)
        .unwrap();
    assert_ne!(progress.phase, ProgressPhase::Requesting);
    assert!(answer(&rig, "p1").await.is_err());
    assert_eq!(cards_after_replay(&rig, &mut feed).await, []);
}
