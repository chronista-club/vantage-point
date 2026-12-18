use super::state::RepoState;

/// start / stop は同じ操作。hook の向きは信じず、購読者数の level（`TopicRouter::demand_active`）に収束させる。
pub(crate) async fn handle_terminal_demand(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload
        .get("lane")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if lane.is_empty() {
        return Err("terminal_demand: lane 未指定".to_string());
    }
    if crate::repo::lane::parse_address(&lane).is_none() {
        return Err(format!("terminal_demand: lane パース失敗: {}", lane));
    }
    // client が画面を持っていないと名乗ったら replay を必ず流す（webview 準備前の replay は捨てられている）。
    let force_replay = payload
        .get("replay")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let r = if force_replay {
        crate::repo::terminal_pump::reconcile_lane_pumps_forcing_replay(
            &state.lane_pool,
            &state.terminal_pumps,
            &state.topic_router,
            &lane,
        )
        .await
    } else {
        state.reconcile_terminal_pumps(&lane).await
    };
    Ok(serde_json::json!({
        "status": "reconciled", "lane": lane,
        "attached": r.attached, "removed": r.removed, "kept": r.kept,
    }))
}

impl RepoState {
    pub(crate) async fn reconcile_terminal_pumps(
        &self,
        lane: &str,
    ) -> crate::repo::terminal_pump::PumpReconcile {
        crate::repo::terminal_pump::reconcile_lane_pumps(
            &self.lane_pool,
            &self.terminal_pumps,
            &self.topic_router,
            lane,
        )
        .await
    }

    pub(crate) async fn reconcile_lane(
        &self,
        addr: &crate::repo::lane::LaneAddress,
    ) -> crate::repo::lane::reconcile::LaneReconcile {
        crate::repo::lane::reconcile::reconcile_lane(
            &self.lane_pool,
            &self.terminal_pumps,
            &self.topic_router,
            addr,
        )
        .await
    }
}

pub(crate) async fn handle_terminal_write(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    use base64::Engine;
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("terminal_write: lane 未指定".to_string());
    }
    let data_b64 = payload.get("data").and_then(|v| v.as_str()).unwrap_or("");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_b64)
        .map_err(|e| format!("terminal_write: base64 decode 失敗: {}", e))?;
    vp_paths::term_trace("B:repo-recv", lane, &bytes);
    let Some(addr) = crate::repo::lane::parse_address(lane) else {
        return Err(format!("terminal_write: lane パース失敗: {}", lane));
    };
    let session = super::unison_server::payload_session_key("terminal_write", &payload)?;
    super::lane::lifecycle::ensure_lightweight_sub_adopted(state, &addr, None, None).await?;
    state
        .lane_pool
        .read()
        .await
        .write_to_lane(&addr, session, &bytes)
        .map_err(|e| format!("terminal_write 失敗: {}", e))?;
    Ok(serde_json::json!({"status": "ok", "lane": lane}))
}

pub(crate) async fn handle_terminal_resize(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("terminal_resize: lane 未指定".to_string());
    }
    // 0 / 極大値で PTY に不正 dims を渡さない（u64→u16 の silent wrap も防ぐ）。
    let cols = payload.get("cols").and_then(|v| v.as_u64()).unwrap_or(80);
    let rows = payload.get("rows").and_then(|v| v.as_u64()).unwrap_or(24);
    if cols == 0 || rows == 0 || cols > 1000 || rows > 1000 {
        return Err(format!(
            "terminal_resize: 不正な dims (cols={cols} rows={rows})"
        ));
    }
    let (cols, rows) = (cols as u16, rows as u16);
    let Some(addr) = crate::repo::lane::parse_address(lane) else {
        return Err(format!("terminal_resize: lane パース失敗: {}", lane));
    };
    state
        .lane_pool
        .read()
        .await
        .resize_lane(
            &addr,
            super::unison_server::payload_session_key("terminal_resize", &payload)?,
            cols,
            rows,
        )
        .map_err(|e| format!("terminal_resize 失敗: {}", e))?;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "cols": cols, "rows": rows}))
}

#[cfg(test)]
mod tests {
    use crate::repo::state::default_test_shell;

    #[tokio::test]
    async fn terminal_demand_start_routes_pty_output_then_stop() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::protocol::RepoMessage;
        use crate::repo::lane::LaneAddress;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let state = build_test_app_state().await;
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let addr = LaneAddress::root("vp");
        let lane = addr.to_string();

        {
            let (slot, rx) =
                PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("PTY spawn");
            state
                .lane_pool
                .write()
                .await
                .insert_pty_slot(addr.clone(), None, slot, rx);
        }

        let topic = format!("repo/terminal/data/{}/out", lane.replace('/', "~"));
        let (sub_id, mut srx) = state.topic_router.subscribe(&topic).await;

        let started = dispatch_repo_method(
            &state,
            "terminal_demand_start",
            serde_json::json!({ "lane": lane }),
        )
        .await
        .expect("demand_start");
        assert_eq!(started["status"], "reconciled");
        assert_eq!(started["attached"], 1);
        assert!(
            state.terminal_pumps.read().await.contains_key(&lane),
            "pump が登録される"
        );

        let (rtopic, msg) = tokio::time::timeout(Duration::from_secs(5), srx.recv())
            .await
            .expect("PTY 出力が terminal topic に届かない (timeout)")
            .expect("topic channel closed");
        assert_eq!(rtopic, topic);
        assert!(matches!(msg, RepoMessage::LaneTerminalOutput { .. }));

        state.topic_router.unsubscribe(sub_id).await;
        let stopped = dispatch_repo_method(
            &state,
            "terminal_demand_stop",
            serde_json::json!({ "lane": lane }),
        )
        .await
        .expect("demand_stop");
        assert_eq!(stopped["status"], "reconciled");
        assert_eq!(stopped["removed"], 1);
        assert!(
            !state.terminal_pumps.read().await.contains_key(&lane),
            "pump が除去される"
        );

        let (sub_id2, _srx2) = state.topic_router.subscribe(&topic).await;
        dispatch_repo_method(
            &state,
            "terminal_demand_start",
            serde_json::json!({ "lane": lane }),
        )
        .await
        .expect("demand_start 2");
        let lying_stop = dispatch_repo_method(
            &state,
            "terminal_demand_stop",
            serde_json::json!({ "lane": lane }),
        )
        .await
        .expect("lying stop");
        assert_eq!(lying_stop["removed"], 0, "購読が残る限り stop は畳まない");
        assert!(
            state.terminal_pumps.read().await.contains_key(&lane),
            "pump は維持される"
        );
        state.topic_router.unsubscribe(sub_id2).await;
    }

    #[tokio::test]
    async fn terminal_demand_start_without_lane_is_graceful() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let res = dispatch_repo_method(
            &state,
            "terminal_demand_start",
            serde_json::json!({ "lane": "vp/lead" }),
        )
        .await
        .expect("demand_start");
        assert_eq!(res["status"], "reconciled");
        assert_eq!(res["attached"], 0);
        assert!(state.terminal_pumps.read().await.is_empty());
    }

    #[tokio::test]
    async fn terminal_write_reaches_pty_and_resize_ok() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::repo::lane::LaneAddress;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use base64::Engine;
        use std::time::Duration;

        let state = build_test_app_state().await;
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let addr = LaneAddress::root("vp");
        let lane = addr.to_string();

        {
            let (slot, rx) =
                PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("PTY spawn");
            state
                .lane_pool
                .write()
                .await
                .insert_pty_slot(addr.clone(), None, slot, rx);
        }

        let mut out = state
            .lane_pool
            .read()
            .await
            .subscribe_output(&addr, None)
            .expect("subscribe_output");

        tokio::time::sleep(Duration::from_millis(500)).await;

        let echo_cmd: &[u8] = if cfg!(windows) {
            b"echo VP_S3_OK\r"
        } else {
            b"echo VP_S3_OK\n"
        };
        let data = base64::engine::general_purpose::STANDARD.encode(echo_cmd);
        let res = dispatch_repo_method(
            &state,
            "terminal_write",
            serde_json::json!({ "lane": lane, "data": data }),
        )
        .await
        .expect("terminal_write");
        assert_eq!(res["status"], "ok");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut found = false;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(1), out.recv()).await {
                Ok(Ok(bytes)) => {
                    let text = String::from_utf8_lossy(&bytes);
                    // ConPTY は DSR（`\x1b[6n`）の応答を受け取るまで描画を進めないので、端末役として応答する。
                    if text.contains("\u{1b}[6n") {
                        let dsr = base64::engine::general_purpose::STANDARD.encode(b"\x1b[1;1R");
                        let _ = dispatch_repo_method(
                            &state,
                            "terminal_write",
                            serde_json::json!({ "lane": lane, "data": dsr }),
                        )
                        .await;
                    }
                    if text.contains("VP_S3_OK") {
                        found = true;
                        break;
                    }
                }
                Ok(Err(_)) => break,
                Err(_) => continue,
            }
        }
        assert!(found, "terminal_write の入力が PTY 出力に反映されない");

        let res = dispatch_repo_method(
            &state,
            "terminal_resize",
            serde_json::json!({ "lane": lane, "cols": 120, "rows": 40 }),
        )
        .await
        .expect("terminal_resize");
        assert_eq!(res["status"], "ok");
        assert_eq!(res["cols"], 120);
        assert_eq!(res["rows"], 40);
    }

    #[tokio::test]
    async fn replay_on_attach_restores_screen_for_sub_lane() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::protocol::RepoMessage;
        use crate::repo::lane::LaneAddress;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use base64::Engine;
        use std::time::Duration;

        let state = build_test_app_state().await;
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let addr = LaneAddress::sub("vp", "feat-replay");
        let lane = addr.to_string();
        assert_eq!(lane, "vp/lane/feat-replay");

        {
            let (slot, rx) =
                PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("PTY spawn");
            state
                .lane_pool
                .write()
                .await
                .insert_pty_slot(addr.clone(), None, slot, rx);
        }

        let marker = "VP_SUB_REPLAY_MARKER";
        let echo_cmd: Vec<u8> = if cfg!(windows) {
            format!("echo {marker}\r").into_bytes()
        } else {
            format!("echo {marker}\n").into_bytes()
        };
        {
            let pool = state.lane_pool.write().await;
            pool.write_to_lane(&addr, None, &echo_cmd)
                .expect("write to PTY");
        }

        tokio::time::sleep(Duration::from_millis(800)).await;

        let topic = format!("repo/terminal/data/{}/out", lane.replace('/', "~"));
        let (_sub_id, mut srx) = state.topic_router.subscribe(&topic).await;

        let res = dispatch_repo_method(
            &state,
            "terminal_demand_start",
            serde_json::json!({ "lane": lane }),
        )
        .await
        .expect("demand_start");
        assert_eq!(res["status"], "reconciled");
        assert_eq!(res["attached"], 1, "sub lane に pump が張れるはず");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut seen = String::new();
        let mut found = false;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(1), srx.recv()).await {
                Ok(Some((
                    got_topic,
                    RepoMessage::LaneTerminalOutput {
                        lane: l,
                        session: _,
                        data,
                        ..
                    },
                ))) => {
                    assert_eq!(got_topic, topic);
                    assert_eq!(l, lane, "message は full lane address を載せる");
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .expect("base64");
                    seen.push_str(&String::from_utf8_lossy(&bytes));
                    if seen.contains(marker) {
                        found = true;
                        break;
                    }
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        assert!(
            found,
            "sub lane の後発 attach で replay されず画面が復元しない (seen={seen:?})"
        );
    }

    #[tokio::test]
    async fn reconcile_covers_all_sessions() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::protocol::RepoMessage;
        use crate::repo::lane::LaneAddress;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use base64::Engine;
        use std::time::Duration;

        let state = build_test_app_state().await;
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let addr = LaneAddress::sub("vp", "feat-multi");
        let lane = addr.to_string();

        {
            let mut pool = state.lane_pool.write().await;
            let (s0, rx0) =
                PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("spawn root");
            pool.insert_pty_slot(addr.clone(), None, s0, rx0);
            let (s2, rx2) = PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("spawn s2");
            pool.insert_pty_slot(addr.clone(), Some(2), s2, rx2);
        }
        let sessions = state.lane_pool.read().await.slot_sessions(&addr);
        assert_eq!(sessions.len(), 2, "root + session 2 の 2 枚");
        let root_key = *sessions.iter().find(|&&k| k != 2).expect("root key");

        let nl = if cfg!(windows) { "\r" } else { "\n" };
        {
            let pool = state.lane_pool.write().await;
            pool.write_to_lane(&addr, None, format!("echo VP_ROOT_MARK{nl}").as_bytes())
                .expect("write root");
            pool.write_to_lane(&addr, Some(2), format!("echo VP_SESS2_MARK{nl}").as_bytes())
                .expect("write s2");
        }
        tokio::time::sleep(Duration::from_millis(800)).await;

        let topic = format!("repo/terminal/data/{}/out", lane.replace('/', "~"));
        let (_sub, mut srx) = state.topic_router.subscribe(&topic).await;
        dispatch_repo_method(
            &state,
            "terminal_demand_start",
            serde_json::json!({ "lane": lane }),
        )
        .await
        .expect("demand_start");

        let mut by_session: std::collections::HashMap<u32, String> =
            std::collections::HashMap::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(1), srx.recv()).await {
                Ok(Some((_t, RepoMessage::LaneTerminalOutput { session, data, .. }))) => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .expect("base64");
                    by_session
                        .entry(session)
                        .or_default()
                        .push_str(&String::from_utf8_lossy(&bytes));
                    let root_ok = by_session
                        .get(&root_key)
                        .is_some_and(|s| s.contains("VP_ROOT_MARK"));
                    let s2_ok = by_session
                        .get(&2)
                        .is_some_and(|s| s.contains("VP_SESS2_MARK"));
                    if root_ok && s2_ok {
                        break;
                    }
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        assert!(
            by_session
                .get(&root_key)
                .is_some_and(|s| s.contains("VP_ROOT_MARK")),
            "root session の出力が root_key stamp で届く (got={by_session:?})"
        );
        assert!(
            by_session
                .get(&2)
                .is_some_and(|s| s.contains("VP_SESS2_MARK")),
            "session 2 の出力が session=2 stamp で届く (got={by_session:?})"
        );
        assert!(
            !by_session
                .get(&root_key)
                .is_some_and(|s| s.contains("VP_SESS2_MARK")),
            "root stream に session 2 のマーカーが混ざらない"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconnecting_client_gets_replay_even_when_slot_is_unchanged() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::protocol::RepoMessage;
        use crate::repo::lane::LaneAddress;
        use crate::repo::state::build_test_app_state;
        use base64::Engine;
        use std::time::Duration;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let addr = LaneAddress::sub("vp", "feat-reconnect");
        let lane = addr.to_string();
        let topic = format!("repo/terminal/data/{}/out", lane.replace('/', "~"));

        {
            let mut pool = state.lane_pool.write().await;
            let (slot, rx) = PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("spawn");
            pool.insert_pty_slot(addr.clone(), None, slot, rx);
            pool.write_to_lane(&addr, None, b"echo VP_RECONNECT_MARK\n")
                .expect("write");
        }
        tokio::time::sleep(Duration::from_millis(600)).await;

        let (sub1, _rx1) = state.topic_router.subscribe(&topic).await;
        state.reconcile_terminal_pumps(&lane).await;
        let pid_before = {
            let pumps = state.terminal_pumps.read().await;
            pumps
                .get(&lane)
                .and_then(|m| m.values().next())
                .map(|p| p.slot_pid)
        };
        assert!(pid_before.is_some(), "前提: pump が張られている");

        // ここで待たないと ② が replay でなく live 出力を拾い、pid だけの判定でも緑になる。
        tokio::time::sleep(Duration::from_millis(800)).await;
        drop(_rx1);

        // 旧購読の掃除は QUIC idle timeout 待ちで遅れるので、ここでは外さない（実機と同じ形）。
        let (_sub2, mut rx2) = state.topic_router.subscribe(&topic).await;
        state.reconcile_terminal_pumps(&lane).await;

        let mut seen = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(400), rx2.recv()).await {
                Ok(Some((_t, RepoMessage::LaneTerminalOutput { data, .. }))) => {
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&data) {
                        seen.push_str(&String::from_utf8_lossy(&bytes));
                    }
                    if seen.contains("VP_RECONNECT_MARK") {
                        break;
                    }
                }
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        assert!(
            seen.contains("VP_RECONNECT_MARK"),
            "再購読した client に replay が届く（slot は同じでも購読者が変われば流し直す）: got={seen:?}"
        );

        let pid_after = {
            let pumps = state.terminal_pumps.read().await;
            pumps
                .get(&lane)
                .and_then(|m| m.values().next())
                .map(|p| p.slot_pid)
        };
        assert_eq!(
            pid_after, pid_before,
            "slot は差し替えていない（pump の張り直しだけ）"
        );
        state.topic_router.unsubscribe(sub1).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconcile_touches_only_the_swapped_slot_leaving_siblings_alone() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::protocol::RepoMessage;
        use crate::repo::lane::LaneAddress;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use base64::Engine;
        use std::time::Duration;

        let state = build_test_app_state().await;
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let addr = LaneAddress::sub("vp", "feat-scoped");
        let lane = addr.to_string();

        {
            let mut pool = state.lane_pool.write().await;
            let (s0, rx0) = PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("root");
            pool.insert_pty_slot(addr.clone(), None, s0, rx0);
            let (s2, rx2) = PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("s2");
            pool.insert_pty_slot(addr.clone(), Some(2), s2, rx2);
            pool.write_to_lane(&addr, None, b"echo VP_A\n")
                .expect("w root");
        }
        let sessions = state.lane_pool.read().await.slot_sessions(&addr);
        let root_key = *sessions.iter().find(|&&k| k != 2).expect("root key");
        let topic = format!("repo/terminal/data/{}/out", lane.replace('/', "~"));
        let (_sub, mut srx) = state.topic_router.subscribe(&topic).await;
        dispatch_repo_method(
            &state,
            "terminal_demand_start",
            serde_json::json!({ "lane": lane }),
        )
        .await
        .expect("demand_start");
        let (root_task, sibling_task) = {
            let pumps = state.terminal_pumps.read().await;
            let lane_pumps = &pumps[&lane];
            (
                lane_pumps[&root_key].handle.id(),
                lane_pumps[&2].handle.id(),
            )
        };

        let idle = state.reconcile_terminal_pumps(&lane).await;
        assert_eq!(
            (idle.attached, idle.removed, idle.kept),
            (0, 0, 2),
            "無変化の reconcile は全 pump を keep する"
        );

        let (mut s2b, mut rx2b) =
            PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("s2b");
        s2b.write(b"echo VP_B2\n").expect("w s2b");
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut bytes = Vec::new();
            while !bytes.windows(b"VP_B2".len()).any(|w| w == b"VP_B2") {
                bytes.extend(rx2b.recv().await.expect("replacement PTY output"));
            }
        })
        .await
        .expect("replacement snapshot contains marker");
        state
            .lane_pool
            .write()
            .await
            .insert_pty_slot(addr.clone(), Some(2), s2b, rx2b);

        let swapped = state.reconcile_terminal_pumps(&lane).await;
        {
            let pumps = state.terminal_pumps.read().await;
            let lane_pumps = &pumps[&lane];
            // slot_pid だけでは同じ PTY への張り直しを検出できない。task ID で確かめる。
            assert_eq!(
                lane_pumps[&root_key].handle.id(),
                root_task,
                "触っていない root の pump を張り直してはいけない"
            );
            assert_ne!(lane_pumps[&2].handle.id(), sibling_task);
            assert!(!lane_pumps[&root_key].handle.is_finished());
            assert!(!lane_pumps[&2].handle.is_finished());
            assert_eq!(lane_pumps.len(), 2);
        }
        assert_eq!(
            (swapped.attached, swapped.removed, swapped.kept),
            (1, 1, 1),
            "差し替わった session 2 だけ attach、root は keep"
        );

        tokio::time::timeout(Duration::from_secs(2), async {
            let mut replay = Vec::new();
            loop {
                let (_topic, msg) = srx.recv().await.expect("terminal topic open");
                if let RepoMessage::LaneTerminalOutput {
                    session: 2,
                    data,
                    live: false,
                    ..
                } = msg
                {
                    replay.extend(
                        base64::engine::general_purpose::STANDARD
                            .decode(data)
                            .expect("base64 replay"),
                    );
                    if replay.windows(b"VP_B2".len()).any(|w| w == b"VP_B2") {
                        break;
                    }
                }
            }
            assert!(replay.starts_with(b"\x1b[H\x1b[2J\x1b[3J"));
        })
        .await
        .expect("差し替わった session 2 に clear + replay が届く");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn late_restored_slot_gets_pump_on_next_reconcile() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::protocol::RepoMessage;
        use crate::repo::lane::LaneAddress;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use base64::Engine;
        use std::time::Duration;

        let state = build_test_app_state().await;
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let addr = LaneAddress::sub("vp", "feat-late");
        let lane = addr.to_string();

        {
            let mut pool = state.lane_pool.write().await;
            let (s0, rx0) = PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("lead");
            pool.insert_pty_slot(addr.clone(), None, s0, rx0);
        }
        let topic = format!("repo/terminal/data/{}/out", lane.replace('/', "~"));
        let (_sub, mut srx) = state.topic_router.subscribe(&topic).await;
        dispatch_repo_method(
            &state,
            "terminal_demand_start",
            serde_json::json!({ "lane": lane }),
        )
        .await
        .expect("demand_start");
        assert_eq!(
            state
                .terminal_pumps
                .read()
                .await
                .get(&lane)
                .map(|m| m.len()),
            Some(1),
            "edge 時点では root の 1 本だけ"
        );

        {
            let mut pool = state.lane_pool.write().await;
            let (s2, rx2) = PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("s2");
            pool.insert_pty_slot(addr.clone(), Some(2), s2, rx2);
            pool.write_to_lane(&addr, Some(2), b"echo VP_LATE_MARK\n")
                .expect("w s2");
        }
        tokio::time::sleep(Duration::from_millis(600)).await;

        let r = state.reconcile_terminal_pumps(&lane).await;
        assert_eq!(
            (r.attached, r.removed, r.kept),
            (1, 0, 1),
            "後から現れた slot だけ attach、既存 root pump は無傷"
        );

        let mut seen2 = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(400), srx.recv()).await {
                Ok(Some((
                    _t,
                    RepoMessage::LaneTerminalOutput {
                        session: 2, data, ..
                    },
                ))) => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .expect("base64");
                    seen2.push_str(&String::from_utf8_lossy(&bytes));
                    if seen2.contains("VP_LATE_MARK") {
                        break;
                    }
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        assert!(
            seen2.contains("VP_LATE_MARK"),
            "後から復元された slot の出力が届く（旧実装は永久に沈黙）(seen={seen2:?})"
        );
    }

    #[tokio::test]
    async fn terminal_write_unknown_lane_errs() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use base64::Engine;

        let state = build_test_app_state().await;
        let data = base64::engine::general_purpose::STANDARD.encode(b"x");
        let res = dispatch_repo_method(
            &state,
            "terminal_write",
            serde_json::json!({ "lane": "vp/lead", "data": data }),
        )
        .await;
        assert!(res.is_err(), "PtySlot 無 lane への write は Err");
    }
}
