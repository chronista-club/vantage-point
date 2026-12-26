use super::*;
use crate::companions::{create_companion, save_context_md};
use crate::schedule::{RunStatus, ScheduleSpec, add_schedule, read_schedule_state, request_run};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn due(data: &Path, name: &str) -> String {
    let id = create_companion(data, name, BrainSpec::default())
        .unwrap()
        .id;
    let spec = ScheduleSpec::Every { minutes: 5 };
    let sid = add_schedule(data, &id, spec, "今日の予定は？", &Local::now())
        .unwrap()
        .id;
    request_run(data, &id, &sid).unwrap();
    id
}

fn status(data: &Path, id: &str) -> Option<RunStatus> {
    read_schedule_state(data, id).unwrap().runs["every-5m"].last_status
}

#[tokio::test]
async fn due_schedules_of_all_companions_run_one_at_a_time() {
    let d = tempfile::tempdir().unwrap();
    let ids = [due(d.path(), "a"), due(d.path(), "b"), due(d.path(), "c")];
    save_context_md(d.path(), "a", "役割: 執事", None).unwrap();
    let (running, seen) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    let (running, seen) = (&running, &seen);
    let brain = |turn: ScheduledTurn| async move {
        assert_eq!(running.fetch_add(1, Ordering::SeqCst), 0, "重ならない");
        tokio::time::sleep(Duration::from_millis(10)).await;
        running.fetch_sub(1, Ordering::SeqCst);
        assert_eq!(turn.history.last().unwrap().content, "今日の予定は？");
        seen.lock().unwrap().push(turn.system_prompt);
        Ok(TurnReply {
            brain: Some("m".into()),
            text: "<think>内緒</think>ありません".into(),
        })
    };
    run_due(d.path(), brain).await;
    run_due(d.path(), brain).await;
    let prompts = seen.lock().unwrap();
    assert_eq!(prompts.len(), 3, "1 件につき 1 回");
    assert!(prompts[0].contains("役割: 執事") && prompts[0].contains("5 分おき"));
    for id in &ids {
        let chat = load_chat(d.path(), id).unwrap();
        assert_eq!(chat.messages.len(), 2);
        assert_eq!(chat.messages[1].content, "ありません");
        assert_eq!(chat.messages[1].brain.as_deref(), Some("m"));
        assert_eq!(chat.messages[1].schedule.as_deref(), Some("every-5m"));
        assert_eq!(status(d.path(), id), Some(RunStatus::Ok));
    }
}

#[tokio::test]
async fn one_failure_or_empty_reply_does_not_stop_the_others() {
    let d = tempfile::tempdir().unwrap();
    let ids = [due(d.path(), "a"), due(d.path(), "b"), due(d.path(), "c")];
    let calls = AtomicUsize::new(0);
    let calls = &calls;
    run_due(d.path(), |_| async move {
        match calls.fetch_add(1, Ordering::SeqCst) {
            0 => Err("落ちた".to_string()),
            n => Ok(TurnReply {
                brain: None,
                text: if n == 1 { "" } else { "はい" }.into(),
            }),
        }
    })
    .await;
    let got: Vec<_> = ids.iter().map(|id| status(d.path(), id).unwrap()).collect();
    assert_eq!(got, [RunStatus::Error, RunStatus::Error, RunStatus::Ok]);
    assert!(load_chat(d.path(), &ids[0]).unwrap().messages.is_empty());
}

#[tokio::test]
async fn aborting_mid_run_drops_the_brain_and_never_repeats_the_run() {
    let d = tempfile::tempdir().unwrap();
    let id = due(d.path(), "a");
    let alive = Arc::new(());
    let (held, path) = (Arc::clone(&alive), d.path().to_path_buf());
    let task = tokio::spawn(async move {
        run_due(&path, move |_| {
            let held = Arc::clone(&held);
            async move {
                let _held = held;
                std::future::pending().await
            }
        })
        .await;
    });
    while status(d.path(), &id) != Some(RunStatus::Running) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    task.abort();
    let _ = task.await;
    assert_eq!(Arc::strong_count(&alive), 1, "実行中の頭脳ごと止まる");

    run_due(d.path(), |_| async {
        panic!("やり直してはいけない")
    })
    .await;
    assert_eq!(status(d.path(), &id), Some(RunStatus::Error));
}

#[tokio::test]
async fn a_brain_switched_after_the_claim_is_never_called() {
    let d = tempfile::tempdir().unwrap();
    let id = due(d.path(), "a");
    let claim = claim_next(d.path(), &id, &mut BTreeSet::new(), &Local::now())
        .unwrap()
        .unwrap();
    let brain = BrainSpec::Frontier {
        engine: crate::companions::FrontierEngine::Claude,
        model: None,
    };
    crate::companions::set_brain(d.path(), &id, brain).unwrap();
    let never = |_| async { panic!("送ってはいけない") };
    let e = run_claim(d.path(), &claim, &never).await.unwrap_err();
    assert!(e.contains("切り替わった"), "{e}");
}

#[test]
fn a_cut_off_stream_is_a_failure() {
    let (tx, rx) = async_channel::unbounded();
    tx.try_send(StreamEvent::Delta("途中".into())).unwrap();
    assert!(collect(&rx).is_err());
    tx.try_send(StreamEvent::Model("m".into())).unwrap();
    tx.try_send(StreamEvent::Delta("全部".into())).unwrap();
    tx.try_send(StreamEvent::Finished {
        model: None,
        elapsed_ms: 1,
        error: None,
    })
    .unwrap();
    let reply = collect(&rx).unwrap();
    assert_eq!(
        (reply.brain.as_deref(), reply.text.as_str()),
        (Some("m"), "全部")
    );
}
