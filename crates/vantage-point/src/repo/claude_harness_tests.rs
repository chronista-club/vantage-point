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
printf '%s' "$CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS" > '@DIR@/bg-ceiling'
printf '%s' "$CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING" > '@DIR@/checkpointing'
frame() { printf '{"type":"system","subtype":"session_title_changed","title":"%s","session_id":"s"}\n' "$1"; }
lifecycle() { printf '{"type":"command_lifecycle","command_uuid":"%s","state":"%s","uuid":"x","session_id":"s"}\n' "$1" "$2"; }
while IFS= read -r line; do
  printf '%s\n' "$line" >> '@DIR@/stdin.log'
  rid=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"subtype":"initialize"'*)
      [ -f '@DIR@/startup-title' ] && frame "$(cat '@DIR@/startup-title')"
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"models":[{"value":"default","displayName":"Default"}],"commands":[{"name":"clear","description":"Start over","argumentHint":"[name]","aliases":["reset"]}],"output_style":"Learning","available_output_styles":["default","Learning","Concise"]}}}\n' "$rid" ;;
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
    *'"subtype":"apply_flag_settings"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$rid" ;;
    *'"subtype":"file_suggestions"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"suggestions":[{"path":"src/"},{"path":"docs/a b.md"}],"cwd":"/x"}}}\n' "$rid" ;;
    *'"subtype":"get_task_output","task_id":"gone"'*)
      printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"get_task_output: no shell or Monitor task with that task_id in this session"}}\n' "$rid" ;;
    *'"subtype":"get_task_output"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"output":"cut\\nline 9\\n\\u001b[31mred\\u001b[0m\\n","total_bytes":1248907,"truncated":true,"task_id":"b1"}}}\n' "$rid" ;;
    *'"subtype":"stop_task"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$rid" ;;
    *'"subtype":"mcp_status"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"mcpServers":[{"name":"db","status":"failed","error":"ENOENT","config":{"env":{"TOKEN":"s3cret"}},"scope":"user"}]}}}\n' "$rid" ;;
    *'"serverName":"nope"'*)
      printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"Server not found: nope"}}\n' "$rid" ;;
    *'"subtype":"mcp_reconnect"'*|*'"subtype":"mcp_toggle"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$rid" ;;
    *'"subtype":"cancel_async_message"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"message_uuid":"\([^"]*\)".*/\1/p')
      if [ -f '@DIR@/too-late' ]; then
        lifecycle "$id" started; done=false
      else
        lifecycle "$id" cancelled; done=true
      fi
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"cancelled":%s}}}\n' "$rid" "$done" ;;
    *'"subtype":"rewind_files"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":%s}}\n' "$rid" "$(cat '@DIR@/rewind.json')" ;;
    *'take it now'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
      lifecycle "$id" queued; lifecycle "$id" started ;;
    *'wait in line'*)
      lifecycle "$(printf '%s\n' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')" queued ;;
    *'"text":"add-command"'*)
      printf '{"type":"system","subtype":"commands_changed","commands":[{"name":"clear"},{"name":"late","description":"new"}],"session_id":"s"}\n' ;;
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
        self.spawn_host_with(Default::default())
    }

    fn spawn_host_with(
        &self,
        settings: crate::conversation::claude_settings::ClaudeSettings,
    ) -> ClaudeHost {
        let notified = Arc::clone(&self.notified);
        ClaudeHost::spawn_with_projection_observer(
            ClaudeHostConfig {
                cwd: self.dir.to_string_lossy().into_owned(),
                repo: self.addr.repo.clone(),
                lane: "lead".into(),
                lane_label: "lead".into(),
                session_key: 1,
                resume_session_id: None,
                settings,
                permission_mode: None,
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
        // 0 は「活動未観測」で、寝かせる対象にならない。
        self.attach_with(host, pump, (Arc::new(1.into()), Default::default()))
            .await;
    }

    async fn attach_with(
        &self,
        host: ClaudeHost,
        pump: tokio::task::JoinHandle<()>,
        (last_event_at, turn_active): (
            Arc<std::sync::atomic::AtomicU64>,
            Arc<std::sync::atomic::AtomicBool>,
        ),
    ) {
        self.state
            .lane_pool
            .write()
            .await
            .insert_chat_engine_for_test(
                &self.addr,
                1,
                ChatEngineSlot {
                    host: ChatHost::Claude(Box::new(host)),
                    pump,
                    last_event_at,
                    turn_active,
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

    async fn call(&self, method: &str, payload: Value) -> Value {
        self.try_call(method, payload)
            .await
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    async fn try_call(&self, method: &str, mut payload: Value) -> Result<Value, String> {
        payload["lane"] = json!(self.addr.canonical());
        dispatch_repo_method(&self.state, method, payload).await
    }

    /// 送った `subtype` の request（届いた順）。
    fn requests(&self, subtype: &str) -> Vec<Value> {
        self.stdin()
            .into_iter()
            .map(|v| v["request"].clone())
            .filter(|r| r["subtype"] == subtype)
            .collect()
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
    // `ensure_chat_engine` が作る slot と同じく、活動の記録を pump と共有する。
    let activity = crate::conversation::engine::fresh_activity();
    let pump =
        crate::repo::conversation_pump::spawn_recovering_conversation_pump_with_title_watcher(
            rig.addr.canonical(),
            1,
            host.subscribe(),
            router,
            None,
            Arc::clone(&activity.0),
            Arc::clone(&activity.1),
            None,
            None,
            None,
            Some(host.context_link()),
            Some(host.prompt_suggestions()),
            host.send_queue(),
        );
    rig.attach_with(host, pump, activity).await;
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

#[tokio::test]
async fn file_suggestions_and_mcp_reach_the_live_host() {
    let rig = Rig::new("query").await;
    rig.start().await;
    let found = rig
        .call(
            "conversation_file_suggestions",
            json!({"session": 1, "query": "a b"}),
        )
        .await;
    assert_eq!(found["paths"], json!(["src/", "docs/a b.md"]));
    assert_eq!(rig.requests("file_suggestions")[0]["query"], "a b");

    let status = rig
        .call("conversation_mcp_status", json!({"session": 1}))
        .await;
    assert_eq!(status["servers"][0]["name"], "db");
    assert_eq!(status["servers"][0]["error"], "ENOENT");
    assert!(!status.to_string().contains("s3cret"), "{status}");

    rig.call(
        "conversation_mcp_reconnect",
        json!({"session": 1, "server": "db"}),
    )
    .await;
    rig.call(
        "conversation_mcp_toggle",
        json!({"session": 1, "server": "db", "enabled": false}),
    )
    .await;
    assert_eq!(
        rig.requests("mcp_reconnect"),
        [json!({"subtype": "mcp_reconnect", "serverName": "db"})]
    );
    assert_eq!(
        rig.requests("mcp_toggle"),
        [json!({"subtype": "mcp_toggle", "serverName": "db", "enabled": false})]
    );
    let err = rig
        .try_call(
            "conversation_mcp_reconnect",
            json!({"session": 1, "server": "nope"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("Server not found"), "CLI の理由を返す: {err}");
}

fn shell_started(id: &str, backgrounded: bool) -> Value {
    json!({"type": "system", "subtype": "task_started", "task_id": id, "tool_use_id": format!("toolu_{id}"),
        "description": format!("job {id}"), "is_backgrounded": backgrounded, "task_type": "local_bash"})
}

fn shell_ended(id: &str, status: &str) -> Value {
    json!({"type": "system", "subtype": "task_notification", "task_id": id,
        "tool_use_id": format!("toolu_{id}"), "status": status, "summary": "done", "duration_ms": 5})
}

/// 走っている shell は transcript に無いので、開き直した client に今の形で配り直す。
#[tokio::test]
async fn running_shells_are_redelivered_after_replay_and_finished_ones_are_not() {
    let rig = Rig::new("shells").await;
    let mut feed = start_with_feed(&rig).await;
    emit_frames(
        &rig,
        &[
            shell_started("b1", false),
            json!({"type": "system", "subtype": "task_updated", "task_id": "b1", "patch": {"is_backgrounded": true}}),
            shell_started("b2", true),
            shell_ended("b2", "completed"),
        ],
    )
    .await;
    while feed.next("shell_task").await["event"]["status"] != "completed" {}
    for conversation in [None, Some("no-such-transcript")] {
        session_registry::set_conversation("shells", "lead", "claude", 1, conversation).unwrap();
        rig.call("conversation_demand_start", json!({"session": 1}))
            .await;
        feed.next("replay_end").await;
        let mut shells = Vec::new();
        while let Ok((_, message)) = feed.0.try_recv() {
            let event = serde_json::to_value(message).unwrap()["event"].clone();
            if event["kind"] == "shell_task" {
                shells.push(event);
            }
        }
        assert_eq!(
            shells,
            [
                json!({"kind": "shell_task", "task_id": "b1", "tool_use_id": "toolu_b1",
                "status": "running", "description": "job b1", "backgrounded": true})
            ],
            "conversation={conversation:?}"
        );
    }
}

/// restart / reset は pump ごと落とすので `EngineExited` が届かない。shell は個別に閉じる。
#[tokio::test]
async fn dropping_the_engine_closes_its_shells_on_the_client() {
    let rig = Rig::new("drop-shells").await;
    let mut feed = start_with_feed(&rig).await;
    emit_frames(
        &rig,
        &[
            shell_started("b1", true),
            shell_started("b2", true),
            shell_ended("b2", "completed"),
        ],
    )
    .await;
    while feed.next("shell_task").await["event"]["status"] != "completed" {}
    crate::repo::lane::lifecycle::drop_closing_shells(&rig.state, &rig.addr, |_| ()).await;
    assert!(feed.0.try_recv().is_err(), "engine が残るなら閉じない");
    crate::repo::lane::lifecycle::drop_closing_shells(&rig.state, &rig.addr, |pool| {
        pool.drop_root_entities(&rig.addr)
    })
    .await;
    let closed = feed.next("shell_task").await;
    assert_eq!(closed["event"]["task_id"], "b1");
    assert_eq!(closed["event"]["status"], "stopped");
    assert!(
        feed.0.try_recv().is_err(),
        "終わっていた shell は閉じ直さない"
    );
}

fn suggested(text: &str) -> Value {
    json!({"type": "prompt_suggestion", "suggestion": text, "uuid": "u", "session_id": "s"})
}

fn turn_result() -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false, "session_id": "s"})
}

/// GUI に渡る JSON で、次の候補（取り下げは null）を待つ。
async fn next_suggestion(feed: &mut ContextFeed) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (_, message) = feed.0.recv().await.expect("router");
            let message = serde_json::to_value(message).unwrap();
            if message["type"] == "prompt_suggestion" {
                assert_eq!(message["session"], 1);
                assert!(message.get("event").is_none(), "会話の event に見せない");
                return message["suggestion"].clone();
            }
        }
    })
    .await
    .expect("prompt_suggestion が届かない")
}

fn assert_no_suggestion(feed: &mut ContextFeed) {
    while let Ok((_, message)) = feed.0.try_recv() {
        let message = serde_json::to_value(message).unwrap();
        assert_ne!(message["type"], "prompt_suggestion", "{message}");
    }
}

#[tokio::test]
async fn prompt_suggestion_reaches_the_client_and_is_withdrawn_on_submit() {
    let rig = Rig::new("suggest").await;
    let mut feed = start_with_feed(&rig).await;
    emit_frames(
        &rig,
        &[turn_result(), suggested("  "), suggested("run tests")],
    )
    .await;
    assert_eq!(next_suggestion(&mut feed).await, "run tests");

    // 送信で取り下げ、行き違いで届いた前の turn の候補は配らない。
    emit_frames(&rig, &[suggested("late")]).await;
    assert_eq!(next_suggestion(&mut feed).await, Value::Null);
    rig.settle().await;
    assert_no_suggestion(&mut feed);
}

/// 開き直した GUI に、前の候補を配り直さない。
#[tokio::test]
async fn prompt_suggestion_is_not_replayed() {
    let rig = Rig::new("suggest-replay").await;
    let mut feed = start_with_feed(&rig).await;
    emit_frames(&rig, &[turn_result(), suggested("old")]).await;
    assert_eq!(next_suggestion(&mut feed).await, "old");
    rig.call("conversation_demand_start", json!({"session": 1}))
        .await;
    rig.settle().await;
    assert_no_suggestion(&mut feed);

    // 開き直した後に届いた候補は、直前の turn のものなので出す。
    let suggestions = rig
        .state
        .lane_pool
        .read()
        .await
        .prompt_suggestions_for_test(&rig.addr, 1);
    suggestions.offer("fresh".into());
    assert_eq!(next_suggestion(&mut feed).await, "fresh");
}

/// restart / reset は pump ごと落とすので、候補も個別に取り下げる。
#[tokio::test]
async fn dropping_the_engine_withdraws_the_prompt_suggestion() {
    let rig = Rig::new("suggest-drop").await;
    let mut feed = start_with_feed(&rig).await;
    emit_frames(&rig, &[turn_result(), suggested("next")]).await;
    assert_eq!(next_suggestion(&mut feed).await, "next");
    crate::repo::lane::lifecycle::drop_closing_shells(&rig.state, &rig.addr, |_| ()).await;
    assert_no_suggestion(&mut feed);
    crate::repo::lane::lifecycle::drop_closing_shells(&rig.state, &rig.addr, |pool| {
        pool.drop_root_entities(&rig.addr)
    })
    .await;
    assert_eq!(next_suggestion(&mut feed).await, Value::Null);
}

/// engine を落とし始めてから届いた候補も残さない。
#[tokio::test]
async fn a_suggestion_arriving_while_the_engine_is_dropped_is_withdrawn() {
    let rig = Rig::new("suggest-race").await;
    let mut feed = start_with_feed(&rig).await;
    crate::repo::lane::lifecycle::drop_closing_shells(&rig.state, &rig.addr, |pool| {
        let suggestions = pool.prompt_suggestions_for_test(&rig.addr, 1);
        suggestions.observe(&crate::conversation::ConversationEvent::TurnCompleted {
            session_id: "s".into(),
            cost_usd: None,
            context_tokens: None,
            context_window: None,
        });
        suggestions.offer("late".into());
        pool.drop_root_entities(&rig.addr)
    })
    .await;
    let mut last = next_suggestion(&mut feed).await;
    while let Ok((_, message)) = feed.0.try_recv() {
        let message = serde_json::to_value(message).unwrap();
        if message["type"] == "prompt_suggestion" {
            last = message["suggestion"].clone();
        }
    }
    assert_eq!(last, Value::Null);
}

/// pump が配信の途中にいても、取り下げは必ずその後に届く。
#[tokio::test]
async fn the_withdrawal_waits_for_a_delivery_in_progress() {
    let rig = Rig::new("suggest-order").await;
    let mut feed = start_with_feed(&rig).await;
    let suggestions = rig
        .state
        .lane_pool
        .read()
        .await
        .prompt_suggestions_for_test(&rig.addr, 1);
    let delivering = suggestions.delivery().await;
    let (state, addr) = (Arc::clone(&rig.state), rig.addr.clone());
    let dropping = tokio::spawn(async move {
        crate::repo::lane::lifecycle::drop_closing_shells(&state, &addr, |pool| {
            pool.drop_root_entities(&addr)
        })
        .await;
    });
    rig.settle().await;
    assert_no_suggestion(&mut feed);
    drop(delivering);
    assert_eq!(next_suggestion(&mut feed).await, Value::Null);
    dropping.await.unwrap();
}

const FIRST: &str = "0b0f6a5e-6c1d-4f43-9f6e-2f1f1c0a9d11";
const SECOND: &str = "0b0f6a5e-6c1d-4f43-9f6e-2f1f1c0a9d12";

/// GUI に渡る JSON で、次の待ち行列（待っている id と、取り消した id）を待つ。
async fn next_queue(feed: &mut ContextFeed) -> (Vec<Value>, Vec<Value>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (_, message) = feed.0.recv().await.expect("router");
            let message = serde_json::to_value(message).unwrap();
            if message["type"] == "claude_send_queue" {
                assert_eq!(message["session"], 1);
                assert!(message.get("event").is_none(), "会話の event に見せない");
                return (
                    message["queued"].as_array().unwrap().clone(),
                    message["withdrawn"].as_array().unwrap().clone(),
                );
            }
        }
    })
    .await
    .expect("claude_send_queue が届かない")
}

async fn send_waiting(rig: &Rig, id: &str) {
    rig.call(
        "conversation_submit",
        json!({"session": 1, "prompt": "wait in line", "client_user_message_id": id}),
    )
    .await;
}

fn waiting(id: &str) -> Value {
    json!({"id": id, "text": "wait in line", "image_count": 0})
}

#[tokio::test]
async fn a_queued_message_can_be_cancelled_until_claude_takes_it() {
    let rig = Rig::new("queue").await;
    let mut feed = start_with_feed(&rig).await;
    let cancel = |id: &str| json!({"session": 1, "message_id": id});
    send_waiting(&rig, FIRST).await;
    assert_eq!(next_queue(&mut feed).await, (vec![waiting(FIRST)], vec![]));
    assert_eq!(rig.users()[0]["uuid"], FIRST, "client の id をそのまま渡す");

    let result = rig.call("conversation_cancel_queued", cancel(FIRST)).await;
    assert_eq!(result, json!({"cancelled": true}));
    assert_eq!(next_queue(&mut feed).await, (vec![], vec![json!(FIRST)]));

    send_waiting(&rig, SECOND).await;
    assert_eq!(next_queue(&mut feed).await.0, [waiting(SECOND)]);
    std::fs::write(rig.dir.join("too-late"), "").unwrap();
    let result = rig.call("conversation_cancel_queued", cancel(SECOND)).await;
    assert_eq!(result, json!({"cancelled": false}));
    assert_eq!(
        next_queue(&mut feed).await,
        (vec![], vec![json!(FIRST)]),
        "渡った発話は取り消しに数えない"
    );
    assert!(
        rig.try_call("conversation_cancel_queued", json!({"session": 1}))
            .await
            .is_err()
    );
}

/// GUI は、turn を始めたと知らされた発話にだけ「ファイルを戻す」を出す。
#[tokio::test]
async fn a_message_that_starts_a_turn_is_announced() {
    let rig = Rig::new("turn-start").await;
    let mut feed = start_with_feed(&rig).await;
    rig.call(
        "conversation_submit",
        json!({"session": 1, "prompt": "take it now", "client_user_message_id": FIRST}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (_, message) = feed.0.recv().await.expect("router");
            let message = serde_json::to_value(message).unwrap();
            if message["turn_starts"] == json!([FIRST]) {
                assert_eq!(message["type"], "claude_send_queue");
                assert_eq!(message["queued"], json!([]));
                break;
            }
        }
    })
    .await
    .expect("turn_starts が届かない");
}

fn rewind(dry_run: bool) -> Value {
    json!({"session": 1, "user_message_id": FIRST, "dry_run": dry_run})
}

#[tokio::test]
async fn files_are_previewed_and_rewound_without_restarting_the_engine() {
    let rig = Rig::new("rewind").await;
    rig.start().await;
    let checkpointing = std::fs::read_to_string(rig.dir.join("checkpointing")).unwrap();
    assert_eq!(checkpointing, "1");
    let reply = |v: Value| std::fs::write(rig.dir.join("rewind.json"), v.to_string()).unwrap();
    let method = "conversation_rewind_files";

    reply(json!({"canRewind": true, "filesChanged": ["/w/a.rs"], "insertions": 3, "deletions": 1}));
    assert_eq!(
        rig.call(method, rewind(true)).await,
        json!({"can_rewind": true, "files_changed": ["/w/a.rs"],
            "insertions": 3, "deletions": 1, "skipped_links": 0})
    );
    reply(json!({"canRewind": true, "skippedLinks": 2}));
    let done = rig.call(method, rewind(false)).await;
    assert_eq!(
        (&done["can_rewind"], &done["skipped_links"]),
        (&json!(true), &json!(2))
    );
    reply(json!({"canRewind": false, "error": "No file checkpoint found for this message."}));
    let refused = rig.call(method, rewind(true)).await;
    assert_eq!(
        refused["error"],
        "No file checkpoint found for this message."
    );
    reply(json!({"canRewind": true}));
    assert!(
        rig.try_call(method, rewind(true)).await.is_err(),
        "変更なしと読まない"
    );

    assert_eq!(
        rig.requests("rewind_files"),
        [true, false, true, true].map(|dry_run| json!({
            "subtype": "rewind_files", "user_message_id": FIRST, "dry_run": dry_run
        }))
    );
    assert_eq!(rig.requests("initialize").len(), 1, "再起動しない");
}

/// 省略を実行と読むと、確認していないファイルを書き換える。
#[tokio::test]
async fn an_incomplete_rewind_request_never_reaches_the_engine() {
    let rig = Rig::new("rewind-invalid").await;
    let method = "conversation_rewind_files";
    assert!(
        rig.try_call(method, rewind(true)).await.is_err(),
        "眠っている engine は起こさない"
    );
    rig.start().await;
    for payload in [
        json!({"session": 1, "user_message_id": FIRST}),
        json!({"session": 1, "user_message_id": FIRST, "dry_run": "false"}),
        json!({"session": 1, "user_message_id": "", "dry_run": true}),
        json!({"session": 1, "dry_run": true}),
        json!({"user_message_id": FIRST, "dry_run": true}),
    ] {
        assert!(
            rig.try_call(method, payload.clone()).await.is_err(),
            "{payload}"
        );
    }
    assert!(rig.requests("rewind_files").is_empty());
}

/// 確認を出した後に、別の client や wire が turn を始めることがある。
#[tokio::test]
async fn files_are_not_rewound_while_claude_is_working() {
    use crate::conversation::ConversationEvent as E;
    let rig = Rig::new("rewind-busy").await;
    rig.start().await;
    std::fs::write(
        rig.dir.join("rewind.json"),
        r#"{"canRewind":true,"filesChanged":[]}"#,
    )
    .unwrap();
    let progress = &rig.state.topic_router.conversation_progress;
    let lane = rig.addr.canonical();
    progress.observe(&lane, 1, &E::MessageChunk { text: "x".into() });
    let method = "conversation_rewind_files";
    let refused = rig.call(method, rewind(false)).await;
    assert_eq!(refused["can_rewind"], false);
    assert!(refused["error"].is_string());
    assert!(rig.requests("rewind_files").is_empty());
    assert_eq!(
        rig.call(method, rewind(true)).await["can_rewind"],
        true,
        "下見はできる"
    );

    progress.observe(
        &lane,
        1,
        &E::TurnCompleted {
            session_id: "s".into(),
            cost_usd: None,
            context_tokens: None,
            context_window: None,
        },
    );
    assert_eq!(rig.call(method, rewind(false)).await["can_rewind"], true);
}

/// 応答を待つ間に lock を握ると、同じ repo の全 lane が止まる。
#[tokio::test]
async fn waiting_for_a_rewind_does_not_hold_the_lane_pool() {
    let rig = Rig::new("rewind-lock").await;
    rig.start().await;
    let fifo = rig.dir.join("rewind.json");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let call = async { rig.call("conversation_rewind_files", rewind(false)).await };
    let meanwhile = async {
        rig.until("request", |r| r.requests("rewind_files").len() == 1)
            .await;
        let free = tokio::time::timeout(Duration::from_secs(5), rig.state.lane_pool.write()).await;
        assert!(free.is_ok(), "lane_pool が空かない");
        drop(free);
        tokio::fs::write(&fifo, r#"{"canRewind":true}"#)
            .await
            .unwrap();
    };
    let (done, ()) = tokio::join!(call, meanwhile);
    assert_eq!(done["can_rewind"], true);
}

/// 開き直した GUI は、送った発話の控えを持たない。
#[tokio::test]
async fn queued_messages_are_redelivered_after_replay_and_closed_with_the_engine() {
    let rig = Rig::new("queue-replay").await;
    let mut feed = start_with_feed(&rig).await;
    send_waiting(&rig, FIRST).await;
    assert_eq!(next_queue(&mut feed).await.0, [waiting(FIRST)]);
    rig.call("conversation_demand_start", json!({"session": 1}))
        .await;
    assert_eq!(next_queue(&mut feed).await.0, [waiting(FIRST)]);
    crate::repo::lane::lifecycle::drop_closing_shells(&rig.state, &rig.addr, |pool| {
        pool.drop_root_entities(&rig.addr)
    })
    .await;
    assert_eq!(
        next_queue(&mut feed).await,
        (vec![], vec![]),
        "engine と一緒に終わった発話は取り消しではない"
    );
}

/// 順番を待つ間に進んだ状態を配る。先に読んでおくと、古い一覧が最後に届く。
#[tokio::test]
async fn a_queue_delivery_reads_the_list_after_its_turn_comes() {
    let rig = Rig::new("queue-order").await;
    let mut feed = start_with_feed(&rig).await;
    let queue = rig.state.lane_pool.read().await.lane_send_queues(&rig.addr)[0]
        .1
        .clone();
    let delivering = queue.delivery().await;
    send_waiting(&rig, FIRST).await;
    rig.settle().await;
    queue.observe_line(
        &json!({"type": "command_lifecycle", "command_uuid": FIRST, "state": "cancelled"})
            .to_string(),
    );
    drop(delivering);
    assert_eq!(next_queue(&mut feed).await, (vec![], vec![json!(FIRST)]));
}

/// 一覧の本文は「編集」で入力欄へ戻るので、VP の前置きを含まず、人が書いたタグは削らない。
#[tokio::test]
async fn the_listed_text_is_exactly_what_was_typed() {
    let rig = Rig::new("queue-text").await;
    *rig.state.wire_unread_override.lock().unwrap() =
        Some(Arc::new(|_| Box::pin(async { (2, None) })));
    let mut feed = start_with_feed(&rig).await;
    let typed = "wait in line: <system-reminder> の扱い";
    rig.call(
        "conversation_submit",
        json!({"session": 1, "prompt": typed, "client_user_message_id": FIRST}),
    )
    .await;
    assert_eq!(next_queue(&mut feed).await.0[0]["text"], typed);
    let sent = rig.users()[0]["message"]["content"][0]["text"].clone();
    assert!(sent.as_str().unwrap().contains("[VP wire]"), "{sent}");
}

/// VP の自動注入を、人が取り消せる発話として見せない。
#[tokio::test]
async fn injected_messages_are_not_listed_as_queued() {
    let rig = Rig::new("queue-synthetic").await;
    rig.start().await;
    crate::repo::conversation_ops::ensure_and_submit_chat(
        &rig.state,
        "nudge",
        &rig.addr.canonical(),
        Some(1),
        "wait in line",
        Default::default(),
        crate::conversation::SubmitOrigin::Synthetic,
    )
    .await
    .unwrap();
    rig.until("発話", |r| !r.users().is_empty()).await;
    rig.settle().await;
    assert!(rig.users()[0]["uuid"].is_string());
    let queues = rig.state.lane_pool.read().await.lane_send_queues(&rig.addr);
    assert!(queues[0].1.snapshot().queued.is_empty());
}

/// エコーを transcript の commit と数えると、生成中の本文が replay から落ちる。
#[tokio::test]
async fn an_echo_keeps_the_reply_in_progress_for_replay() {
    use crate::conversation::ConversationEvent as E;
    let rig = Rig::new("queue-echo").await;
    let host = rig.spawn_host();
    let mut events = host.subscribe();
    let delta = |text: &str| {
        json!({"type": "stream_event", "event": {"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": text}}})
    };
    let frames = [
        json!({"type": "stream_event", "event": {"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}}),
        delta("one"),
        json!({"type": "user", "uuid": FIRST, "isReplay": true, "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user"}]}}),
        delta("two"),
    ];
    let lines: String = frames.iter().map(|f| format!("{f}\n")).collect();
    std::fs::write(rig.dir.join("turn.jsonl"), lines).unwrap();
    host.submit("turn").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                E::UserMessage { text } => panic!("二重表示になる: {text}"),
                E::MessageChunk { text } if text == "two" => break,
                _ => {}
            }
        }
    })
    .await
    .expect("本文が届かない");
    assert_eq!(
        host.in_flight().tail,
        ["one", "two"].map(|t| E::MessageChunk { text: t.into() })
    );
}

/// 知らない option を渡すと CLI は起動しないので、対応する CLI にだけ渡す。
#[tokio::test]
async fn unknown_option_is_told_apart_from_other_failures() {
    let dir = tempfile::tempdir().unwrap();
    for (name, stderr, supported) in [
        ("old", "error: unknown option '--prompt-suggestions'", false),
        (
            "new",
            "Error: --prompt-suggestions requires --print and --output-format=stream-json",
            true,
        ),
    ] {
        let script = dir.path().join(name);
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho \"{stderr}\" >&2\nexit 1\n"),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            crate::conversation::host::probe_flag(
                &script.to_string_lossy(),
                "--prompt-suggestions"
            ),
            supported,
            "{name}"
        );
    }
}

/// 無音の背景 Bash が走る engine を寝かせると、その Bash の結果が失われる。
#[tokio::test]
async fn background_shell_keeps_the_idle_engine_awake() {
    for (frames, dropped) in [
        (vec![shell_started("b1", true)], vec![]),
        (
            vec![shell_started("b1", true), shell_ended("b1", "failed")],
            vec![1],
        ),
    ] {
        let rig = Rig::new("bg-awake").await;
        let lines: String = frames.iter().map(|f| format!("{f}\n")).collect();
        std::fs::write(rig.dir.join("turn.jsonl"), lines).unwrap();
        // RPC で送ると slot が turn 中になり、shell の有無を見分けられない。
        let host = rig.spawn_host();
        let mut events = host.subscribe();
        host.submit("turn").await.unwrap();
        for _ in &frames {
            while !matches!(
                events.recv().await.unwrap(),
                crate::conversation::ConversationEvent::ShellTask { .. }
            ) {}
        }
        rig.attach(host, tokio::spawn(async {})).await;
        let mut pool = rig.state.lane_pool.write().await;
        assert_eq!(pool.drop_idle_chat_engines(&rig.addr, u64::MAX), dropped);
    }
}

const IDLE_MS: u64 = 15 * 60_000;

async fn last_activity(rig: &Rig) -> u64 {
    rig.state.lane_pool.read().await.session_activity(&rig.addr)[&1]
}

async fn sleep_at(rig: &Rig, now_ms: u64) -> Vec<u32> {
    crate::repo::conversation_replay::sleep_idle_engines(&rig.state, &rig.addr, now_ms).await
}

/// 開いて replay しただけの engine。会話 id の有無は、控えから配る経路と transcript の経路。
/// vpcode は replay の経路だけを見る（host はどれも偽の claude）。
#[tokio::test]
async fn a_replayed_engine_without_a_turn_sleeps_after_the_idle_time() {
    for (agent, conversation) in [
        ("claude", None),
        ("claude", Some("no-such-transcript")),
        ("vpcode", None),
    ] {
        let rig = Rig::new("replayed-idle").await;
        let mut registry = session_registry::load(&rig.addr.repo, "lead", "claude");
        registry.sessions[0].agent = agent.into();
        let base = crate::config::vp_state_dir();
        session_registry::save_in(&base, &rig.addr.repo, "lead", &registry).unwrap();
        session_registry::set_conversation(&rig.addr.repo, "lead", "claude", 1, conversation)
            .unwrap();
        let mut feed = start_with_feed(&rig).await;
        rig.call("conversation_demand_start", json!({"session": 1}))
            .await;
        feed.next("replay_end").await;
        rig.settle().await;
        let last = last_activity(&rig).await;
        assert!(
            sleep_at(&rig, last + IDLE_MS - 1).await.is_empty(),
            "{agent}/{conversation:?}: 猶予の間は起きている"
        );
        assert_eq!(
            sleep_at(&rig, last + IDLE_MS).await,
            [1],
            "{agent}/{conversation:?}"
        );
    }
}

/// 表示の demand で起こした engine も、同じ猶予で寝る（slot は全 engine が `ensure_chat_engine` で作る）。
#[tokio::test]
async fn an_engine_started_by_demand_sleeps_after_the_idle_time() {
    let rig = Rig::new("demand-idle").await;
    let cli = rig.dir.join("fake-claude").to_string_lossy().into_owned();
    rig.state.lane_pool.write().await.claude_cli_for_test = Some(cli);
    rig.call("conversation_demand_start", json!({"session": 1}))
        .await;
    rig.settle().await;
    let last = last_activity(&rig).await;
    assert!(sleep_at(&rig, last + IDLE_MS - 1).await.is_empty());
    assert_eq!(sleep_at(&rig, last + IDLE_MS).await, [1]);
}

/// 長い tool の実行中は、未確定の本文が無い。replay がそれを turn の終わりと読むと、実行中の engine を落とす。
#[tokio::test]
async fn a_replay_during_a_silent_tool_does_not_end_the_turn() {
    let rig = Rig::new("silent-tool").await;
    let mut feed = start_with_feed(&rig).await;
    // 会話 id があると、replay は transcript と未確定の本文から組み立てる。
    session_registry::set_conversation("silent-tool", "lead", "claude", 1, Some("no-such"))
        .unwrap();
    let stream = |event: Value| json!({"type": "stream_event", "event": event});
    emit_frames(
        &rig,
        &[
            stream(json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}})),
            stream(json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": "{\"command\":\"make\"}"}})),
            stream(json!({"type": "content_block_stop", "index": 0})),
        ],
    )
    .await;
    feed.next("tool_call").await;
    rig.call("conversation_demand_start", json!({"session": 1}))
        .await;
    assert_eq!(feed.next("replay_end").await["event"]["in_flight"], false);
    assert!(sleep_at(&rig, u64::MAX).await.is_empty());
}

/// 裏の作業の質問は、turn が終わった後も残る。
#[tokio::test]
async fn an_unanswered_card_keeps_the_engine_awake_after_the_turn_ends() {
    let rig = Rig::new("card-awake").await;
    let mut feed = start_with_feed(&rig).await;
    ask_two(&rig, &mut feed).await;
    emit_frames(&rig, &[turn_result()]).await;
    feed.next("turn_completed").await;
    rig.settle().await;
    assert!(sleep_at(&rig, u64::MAX).await.is_empty());
}

#[tokio::test]
async fn only_the_view_subscription_keeps_an_idle_engine_awake() {
    use crate::repo::topic_router::TopicRouter;
    let rig = Rig::new("view-awake").await;
    let _sidebar = start_with_feed(&rig).await;
    let router = Arc::clone(&rig.state.topic_router);
    let view = TopicRouter::conversation_view_topic(&rig.addr.canonical());
    assert_eq!(view, "repo/conversation/view/view-awake~lane~lead/active");

    let (first, _rx1) = router.subscribe(&view).await;
    let (second, _rx2) = router.subscribe(&view).await;
    assert!(sleep_at(&rig, u64::MAX).await.is_empty(), "表示中");
    // 別々の task で届く stop は、開き直した後に着くことがある。
    rig.state
        .lane_pool
        .read()
        .await
        .set_last_activity_for_test(&rig.addr, 1, 1);
    let late = rig.call("conversation_demand_stop", json!({})).await;
    assert_eq!(
        late["status"], "kept",
        "遅れた stop で表示中の engine を落とさない"
    );
    router.unsubscribe(first).await;
    assert!(
        sleep_at(&rig, u64::MAX).await.is_empty(),
        "もう 1 つの window が表示中"
    );
    router.unsubscribe(second).await;
    assert_eq!(
        sleep_at(&rig, u64::MAX).await,
        [1],
        "sidebar の購読だけでは起こしておかない"
    );
}

#[tokio::test]
async fn a_submission_counts_as_activity() {
    let rig = Rig::new("submit-activity").await;
    let _feed = start_with_feed(&rig).await;
    rig.state
        .lane_pool
        .read()
        .await
        .set_last_activity_for_test(&rig.addr, 1, 1);
    rig.call("conversation_submit", json!({"prompt": "hello"}))
        .await;
    assert!(last_activity(&rig).await > 1);
}

#[tokio::test]
async fn shell_output_and_stop_reach_the_live_host() {
    let rig = Rig::new("shell-ops").await;
    rig.start().await;
    let task = |id: &str| json!({"session": 1, "task_id": id});
    let output = rig.call("conversation_task_output", task("b1")).await;
    assert_eq!(
        output,
        json!({"output": "line 9\nred\n", "total_bytes": 1248907, "truncated": true}),
        "切れた先頭行と端末の制御列は落とす"
    );
    let err = rig
        .try_call("conversation_task_output", task("gone"))
        .await
        .unwrap_err();
    assert!(err.contains("no shell"), "CLI の理由を返す: {err}");
    rig.call("conversation_task_stop", task("b1")).await;
    assert_eq!(
        rig.requests("stop_task"),
        [json!({"subtype": "stop_task", "task_id": "b1"})]
    );
    for payload in [json!({"session": 1}), task("")] {
        assert!(
            rig.try_call("conversation_task_stop", payload)
                .await
                .is_err()
        );
    }
    assert_eq!(rig.requests("stop_task").len(), 1);
    let ceiling = std::fs::read_to_string(rig.dir.join("bg-ceiling")).unwrap();
    // 親の明示値を渡す実行と、未設定・空の既定値を使う実行の両方を検証する。
    let expected = std::env::var("CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| crate::conversation::host::BG_WAIT_CEILING_MS.to_string());
    assert_eq!(ceiling, expected);
}

#[tokio::test]
async fn queries_validate_and_never_wake_a_sleeping_engine() {
    let rig = Rig::new("asleep").await;
    for (method, payload) in [
        (
            "conversation_file_suggestions",
            json!({"session": 1, "query": ""}),
        ),
        ("conversation_mcp_status", json!({"session": 1})),
        ("conversation_file_suggestions", json!({"session": 1})),
        ("conversation_file_suggestions", json!({"query": "x"})),
        ("conversation_mcp_reconnect", json!({"session": 1})),
        (
            "conversation_task_output",
            json!({"session": 1, "task_id": "b1"}),
        ),
        (
            "conversation_task_stop",
            json!({"session": 1, "task_id": "b1"}),
        ),
        (
            "conversation_mcp_toggle",
            json!({"session": 1, "server": "db"}),
        ),
    ] {
        assert!(
            rig.try_call(method, payload.clone()).await.is_err(),
            "{method} {payload}"
        );
    }
    let none = rig
        .call("conversation_commands", json!({"session": 1}))
        .await;
    assert_eq!(none["commands"], json!([]));
    assert!(rig.stdin().is_empty());
}

#[tokio::test]
async fn commands_follow_the_changes_the_cli_announces() {
    let rig = Rig::new("commands").await;
    rig.start().await;
    let first = rig
        .call("conversation_commands", json!({"session": 1}))
        .await;
    assert_eq!(
        first["commands"],
        json!([{"name": "clear", "description": "Start over", "argument_hint": "[name]", "aliases": ["reset"]}])
    );
    rig.call("conversation_submit", json!({"prompt": "add-command"}))
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let now = rig
            .call("conversation_commands", json!({"session": 1}))
            .await;
        if now["commands"][1]["name"] == "late" {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{now}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn permission_mode_survives_the_engine_and_later_setting_changes() {
    let rig = Rig::new("perm").await;
    rig.start().await;
    rig.call(
        "conversation_set_permission_mode",
        json!({"session": 1, "mode": "plan"}),
    )
    .await;
    assert_eq!(rig.entry().permission_mode.as_deref(), Some("plan"));
    rig.call(
        "conversation_set_settings",
        json!({"session": 1, "settings": {"claude": {"output_style": "Concise"}}}),
    )
    .await;
    assert_eq!(rig.entry().permission_mode.as_deref(), Some("plan"));
}

#[tokio::test]
async fn a_permission_mode_that_cannot_be_saved_is_not_applied() {
    let rig = Rig::new("permfail").await;
    rig.start().await;
    let sessions = crate::config::vp_state_dir().join("conversation_sessions");
    std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o555)).unwrap();
    let result = rig
        .try_call(
            "conversation_set_permission_mode",
            json!({"session": 1, "mode": "plan"}),
        )
        .await;
    std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(result.is_err(), "保存できなければ成功と返さない");
    // 先に頼んだものが届いていれば、後の要求より前に stdin に載っている。
    rig.call(
        "conversation_set_permission_mode",
        json!({"session": 1, "mode": "auto"}),
    )
    .await;
    rig.until("mode の要求", |r| {
        !r.requests("set_permission_mode").is_empty()
    })
    .await;
    let sent: Vec<Value> = rig
        .requests("set_permission_mode")
        .into_iter()
        .map(|r| r["mode"].clone())
        .collect();
    assert_eq!(sent, [json!("auto")]);
    assert_eq!(rig.entry().permission_mode.as_deref(), Some("auto"));
}

#[tokio::test]
async fn output_style_switches_live_and_returns_to_the_inherited_one() {
    let rig = Rig::new("style").await;
    rig.start().await;
    let set = |claude: Value| json!({"session": 1, "settings": {"claude": claude}});
    let saved = |rig: &Rig| {
        rig.entry()
            .settings
            .and_then(|s| s.claude().cloned())
            .and_then(|c| c.output_style)
    };
    rig.call(
        "conversation_set_settings",
        set(json!({"output_style": "Concise"})),
    )
    .await;
    assert_eq!(saved(&rig).as_deref(), Some("Concise"));

    let err = rig
        .try_call(
            "conversation_set_settings",
            set(json!({"output_style": "Nope"})),
        )
        .await
        .unwrap_err();
    assert!(err.contains("Nope"), "{err}");
    assert_eq!(saved(&rig).as_deref(), Some("Concise"));

    rig.call("conversation_set_settings", set(json!({}))).await;
    assert_eq!(saved(&rig), None);
    let sent: Vec<Value> = rig
        .requests("apply_flag_settings")
        .into_iter()
        .map(|r| r["settings"].clone())
        .collect();
    assert_eq!(
        sent,
        [
            json!({"outputStyle": "Concise"}),
            json!({"outputStyle": null})
        ],
        "変えた key だけを送り、CLI が黙って受ける未知の style は送らない"
    );
}

/// 保存済みの style は、最初の発話より先に、`initialize` の後で渡す。
#[tokio::test]
async fn saved_output_style_is_applied_before_the_first_prompt() {
    let rig = Rig::new("boot-style").await;
    let host = rig.spawn_host_with(crate::conversation::claude_settings::ClaudeSettings {
        output_style: Some("Concise".into()),
        ..Default::default()
    });
    host.submit("最初の発話").await.unwrap();
    rig.until("発話", |r| r.users().len() == 1).await;
    let order: Vec<String> = rig
        .stdin()
        .iter()
        .filter(|v| v["request"]["subtype"] != "get_context_usage")
        .map(|v| {
            let subtype = v["request"]["subtype"].as_str();
            subtype.or(v["type"].as_str()).unwrap().to_string()
        })
        .collect();
    assert_eq!(order, ["initialize", "apply_flag_settings", "user"]);
}

/// 実 CLI との契約。turn は起こさない。使い捨ての cwd なので `mcp_toggle` の保存先も使い捨てになる。
#[tokio::test]
#[ignore = "requires claude CLI"]
async fn real_cli_answers_the_control_requests_we_depend_on() {
    use crate::conversation::claude_settings::ClaudeSettings;
    let _state = crate::test_env::state_dir_async().await;
    let dir = tempfile::tempdir().unwrap();
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("docs/日本語 メモ.md", "x");
    write(
        ".mcp.json",
        r#"{"mcpServers":{"vp-broken":{"command":"/nonexistent/x"}}}"#,
    );
    write(
        ".claude/settings.json",
        r#"{"enableAllProjectMcpServers":true,"outputStyle":"Concise"}"#,
    );
    let host = ClaudeHost::spawn(ClaudeHostConfig {
        permission_mode: None,
        cwd: dir.path().to_string_lossy().into_owned(),
        repo: "real-cli".into(),
        lane: "lead".into(),
        lane_label: "lead".into(),
        session_key: 1,
        resume_session_id: None,
        settings: ClaudeSettings {
            output_style: Some("Learning".into()),
            ..Default::default()
        },
        claude_cli_path: None,
    })
    .unwrap();
    let handle = host.config_handle();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let catalog = loop {
        if let Some(catalog) = handle.catalog() {
            break catalog;
        }
        assert!(tokio::time::Instant::now() < deadline, "initialize の応答");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(catalog.default_output_style.as_deref(), Some("Concise"));
    assert!(catalog.output_styles.iter().any(|s| s == "Learning"));
    let clear = catalog.commands.iter().find(|c| c.name == "clear").unwrap();
    assert!(!clear.description.is_empty() && !clear.aliases.is_empty());

    let current = ClaudeSettings {
        output_style: Some("Learning".into()),
        ..Default::default()
    };
    let inherit = ClaudeSettings::default();
    let cleared = handle.apply_settings(&current, &inherit).await;
    assert_eq!(cleared, Ok(inherit));

    let paths = handle.file_suggestions("日本").await.unwrap();
    assert_eq!(paths, ["docs/日本語 メモ.md"]);

    let status = async || {
        let servers = handle.mcp_status().await.unwrap();
        let found = servers.into_iter().find(|s| s.name == "vp-broken");
        found.expect("project の MCP server").status
    };
    assert!(handle.mcp_reconnect("vp-broken").await.is_err());
    assert_eq!(status().await, "failed");
    handle.mcp_toggle("vp-broken", false).await.unwrap();
    assert_eq!(status().await, "disabled");
}

/// 実 CLI との契約（背景 Bash）。安い model で turn を 1 回起こす。
#[tokio::test]
#[ignore = "requires claude CLI and login"]
async fn real_cli_background_bash_is_tracked_read_and_stopped() {
    use crate::conversation::ConversationEvent as E;
    use crate::conversation::claude_settings::ClaudeSettings;
    let _state = crate::test_env::state_dir_async().await;
    let dir = tempfile::tempdir().unwrap();
    let host = ClaudeHost::spawn(ClaudeHostConfig {
        permission_mode: None,
        cwd: dir.path().to_string_lossy().into_owned(),
        repo: "real-cli-shell".into(),
        lane: "lead".into(),
        lane_label: "lead".into(),
        session_key: 1,
        resume_session_id: None,
        settings: ClaudeSettings {
            model: Some("haiku".into()),
            ..Default::default()
        },
        claude_cli_path: None,
    })
    .unwrap();
    let mut events = host.subscribe();
    let mut next = async |want: &dyn Fn(&E) -> bool| {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let event = events.recv().await.unwrap();
                if want(&event) {
                    return event;
                }
            }
        })
        .await
        .expect("event が届かない")
    };
    host.submit(
        "Use Bash with run_in_background=true to run exactly: echo vp-probe; sleep 60 — then reply OK without waiting.",
    )
    .await
    .unwrap();
    next(&|e| matches!(e, E::EngineStatus { status: Some(s) } if s == "requesting")).await;
    let started = next(&|e| {
        matches!(
            e,
            E::ShellTask {
                backgrounded: Some(true),
                ..
            }
        )
    })
    .await;
    let E::ShellTask { task_id, .. } = started else {
        unreachable!()
    };
    next(&|e| {
        matches!(
            e,
            E::TurnOutcome {
                duration_ms: Some(_),
                ..
            }
        )
    })
    .await;
    assert!(host.shells().any_in_background());
    let handle = host.config_handle();
    let output = handle.task_output(&task_id).await.unwrap();
    assert!(output.output.contains("vp-probe"), "{output:?}");
    handle.stop_task(&task_id).await.unwrap();
    next(
        &|e| matches!(e, E::ShellTask { status, duration_ms: Some(_), .. } if status == "stopped"),
    )
    .await;
    assert!(!host.shells().any_in_background());
    assert!(handle.task_output("nope").await.is_err());
}
