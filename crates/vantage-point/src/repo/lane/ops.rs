use std::sync::Arc;

use crate::repo::state::RepoState;

pub(crate) async fn handle_lane_nudge(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("lane_nudge: lane 未指定".to_string());
    }
    let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let Some(addr) = crate::repo::lane::parse_address(lane) else {
        return Err(format!("lane_nudge: lane パース失敗: {}", lane));
    };
    let session = crate::repo::unison_server::payload_session_key("lane_nudge", &payload)?;
    let require_tui_agent = payload
        .get("require_tui_agent")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // `require_tui_agent=true` は DeliveryActor の自動 wire 配送専用。未採用の軽量 worktree を勝手に採用・起動しない。
    if !require_tui_agent {
        super::lifecycle::ensure_lightweight_sub_adopted(
            state,
            &addr,
            None,
            Some(crate::lane::session_registry::SessionMode::Gui),
        )
        .await?;
    }
    // 宛先が chat session なら PtySlot は無いので engine へ 1 ターンとして注入する（CLI は mode を知らずに叩く）。
    let (target, target_mode, target_agent) = {
        let pool = state.lane_pool.read().await;
        let info = pool
            .get(&addr)
            .ok_or_else(|| format!("lane_nudge 失敗: Lane not found: {addr}"))?;
        let reg = crate::lane::session_registry::load(
            &addr.repo,
            crate::repo::agent_spawner::lane_label(&addr),
            &info.agent,
        );
        let target = session.unwrap_or(reg.root);
        let entry = reg.sessions.iter().find(|entry| entry.key == target);
        let Some(entry) = entry else {
            let mut keys: Vec<_> = reg.sessions.iter().map(|entry| entry.key).collect();
            keys.sort_unstable();
            let available = keys
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "session {target} はこの lane にありません。今ある session: {available}"
            ));
        };
        (target, entry.mode, entry.agent.clone())
    };
    if matches!(target_mode, crate::lane::session_registry::SessionMode::Gui) {
        if text.is_empty() {
            return Err("lane_nudge: chat session には text が要る".to_string());
        }
        crate::repo::conversation_ops::ensure_and_submit_chat(
            state,
            "lane_nudge",
            lane,
            Some(target),
            text,
            crate::conversation::SubmitMedia::default(),
            crate::conversation::SubmitOrigin::Synthetic,
        )
        .await?;
        return Ok(serde_json::json!({"status": "ok", "lane": lane, "session": target}));
    }
    if require_tui_agent
        && !crate::conversation::engine::EngineKind::from_agent(&target_agent)
            .is_some_and(|k| k.tui_agent_capable())
    {
        return Err(format!(
            "lane_nudge 拒否: session {target} (agent={target_agent}) は対話 TUI エージェントを持たないため wire nudge を送れません"
        ));
    }
    // 解決済みの `Some(target)` に束縛し、さらに `deliver_nudge_checked` の各 write（pool read lock 下）でも
    // `require_tui_agent` を再検証して `nudge_lock` 待機や 50ms sleep 窓の TOCTOU を塞ぐ。
    crate::repo::lane::deliver_nudge_checked(
        &state.lane_pool,
        &addr,
        Some(target),
        text,
        require_tui_agent,
    )
    .await
    .map_err(|e| format!("lane_nudge 失敗: {}", e))?;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "session": session}))
}

pub(crate) async fn handle_lane_slots(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("lane_slots: lane 未指定".to_string());
    }
    let Some(addr) = crate::repo::lane::parse_address(lane) else {
        return Err(format!("lane_slots: lane パース失敗: {}", lane));
    };
    let pool = state.lane_pool.read().await;
    if pool.get(&addr).is_none() {
        return Err(format!("lane_slots: lane 不在: {lane}"));
    }
    let slots = pool.slot_inventory(&addr);
    Ok(serde_json::json!({
        "status": "ok",
        "lane": lane,
        "count": slots.len(),
        "slots": slots,
    }))
}

pub(crate) async fn handle_lane_slot_new(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("lane_slot_new: lane 未指定".to_string());
    }
    let Some(addr) = crate::repo::lane::parse_address(lane) else {
        return Err(format!("lane_slot_new: lane パース失敗: {}", lane));
    };
    let agent = payload.get("agent").and_then(|v| v.as_str());
    if !state.lane_pool.read().await.contains(&addr)
        && super::lifecycle::find_adoptable_lightweight_sub(state, &addr).is_some()
        && let Some(a) = agent.map(str::trim).filter(|s| !s.is_empty())
        && crate::conversation::EngineKind::from_agent(a).is_none()
        && a != "shell"
    {
        return Err(format!(
            "lane_slot_new: engine が未知の agent では console を立てられません（addr={addr}, agent={a}）。\
             engine を明示指定してください（conversation / codex / grok / opencode / shell）"
        ));
    }
    super::lifecycle::ensure_lightweight_sub_adopted(
        state,
        &addr,
        None,
        Some(crate::lane::session_registry::SessionMode::Gui),
    )
    .await?;
    let session = state
        .lane_pool
        .read()
        .await
        .create_console_session(&addr, agent)
        .map_err(|e| format!("lane_slot_new: {e}"))?;
    // ⚠️ pump もこの中で合わせる。client の terminal 購読は lane 単位 1 本で 2 枚目では demand エッジが
    // 立たないため、これが無いと入力は通るのに出力だけ永久に沈黙する。
    state.reconcile_lane(&addr).await;
    let (pid, count) = {
        let pool = state.lane_pool.read().await;
        let pid = pool
            .slot_pids(&addr)
            .into_iter()
            .find(|(k, _)| *k == session)
            .map(|(_, p)| p);
        (pid, pool.slot_sessions(&addr).len())
    };
    // これが無いと CLI / MCP から足した console が GUI の roster に出ない。
    super::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({
        "status": "ok",
        "lane": lane,
        "session": session,
        "pid": pid,
        "count": count,
    }))
}

pub(crate) async fn handle_lane_capture(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("lane_capture: lane 未指定".to_string());
    }
    let Some(addr) = crate::repo::lane::parse_address(lane) else {
        return Err(format!("lane_capture: lane パース失敗: {}", lane));
    };
    let session = crate::repo::unison_server::payload_session_key("lane_capture", &payload)?;
    let pool = state.lane_pool.read().await;
    let content = match pool.capture_lane(&addr, session) {
        Some(c) => c,
        None => {
            let available = pool.slot_sessions(&addr);
            let msg = match pool.get(&addr) {
                Some(_) if session.is_some_and(|k| !available.contains(&k)) => format!(
                    "lane_capture: 指定 session に console はありません（session={}, この lane の slot: {:?}）: {lane}",
                    session.unwrap_or(0),
                    available
                ),
                Some(_)
                    if pool.root_mode(&addr) == crate::lane::session_registry::SessionMode::Gui =>
                {
                    format!(
                        "lane_capture: chat mode の lane に console はありません（tui に切り替えると capture できます）: {lane}"
                    )
                }
                Some(_) => format!("lane_capture: console 未配線: {lane}"),
                None => format!("lane_capture: lane 不在: {lane}"),
            };
            return Err(msg);
        }
    };
    Ok(serde_json::json!({
        "status": "ok",
        "lane": lane,
        "session": session,
        "slots": pool.slot_sessions(&addr),
        "content": content,
    }))
}

pub(crate) async fn handle_lane_delete(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let address = payload
        .get("address")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("lane_delete: address 必須")?;
    let cleanup = payload
        .get("cleanup")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let addr = crate::repo::lane::parse_address(address)
        .ok_or_else(|| format!("lane_delete: invalid lane address: {}", address))?;
    match super::lifecycle::delete_lane_orchestrated(state, addr, cleanup).await {
        Ok(info) => Ok(serde_json::json!({
            "deleted": info.address,
            "pid": info.pid,
            "cleanup": info.cleanup_status,
        })),
        Err(e) => Err(e.to_string()),
    }
}

pub(crate) async fn handle_lane_restart(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let address = payload
        .get("address")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("lane_restart: address 必須")?;
    // wire は bool のまま互換維持（true = Reset で intent ごと素に戻す / false = restart で実体だけ捨てる）。
    let fresh = payload
        .get("fresh")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let addr = crate::repo::lane::parse_address(address)
        .ok_or_else(|| format!("lane_restart: invalid lane address: {}", address))?;
    if fresh {
        super::lifecycle::reset_lane_orchestrated(state, addr).await
    } else {
        super::lifecycle::restart_lane_orchestrated(state, addr).await
    }
}

pub(crate) async fn handle_lane_session_changed(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("lane_session_changed: lane 必須".to_string());
    }
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("lane_session_changed: invalid lane address: {lane}"))?;
    let Some(agent) = state
        .lane_pool
        .read()
        .await
        .get(&addr)
        .map(|l| l.agent.clone())
    else {
        return Err(format!("lane_session_changed: lane が存在しません: {lane}"));
    };
    // session_id 無し = 旧 hook / 旧 daemon からの変化通知のみ（enrich だけ行う）。
    if let Some(sid) = payload.get("session_id").and_then(|v| v.as_str()) {
        let engine = match payload.get("engine") {
            None => "claude",
            Some(v) => v
                .as_str()
                .filter(|s| matches!(*s, "claude" | "codex"))
                .ok_or_else(|| "lane_session_changed: invalid report engine".to_string())?,
        };
        use crate::lane::session_registry::{ConversationReport, ReportTarget, ReportTrigger};
        let trigger = match payload.get("event").and_then(|v| v.as_str()) {
            Some("issued") => ReportTrigger::Issued,
            _ => ReportTrigger::Spoken,
        };
        // session 不在でも root に丸めず Unspecified で渡す（実在しない session の報告が root に化けるのを registry が拒める）。
        let target = match crate::repo::unison_server::payload_session_key(
            "lane_session_changed",
            &payload,
        )? {
            Some(key) => ReportTarget::Session(key),
            None => ReportTarget::Unspecified,
        };
        let report = ConversationReport {
            target,
            conversation: sid,
            trigger,
        };
        let lane_label = crate::repo::agent_spawner::lane_label(&addr);
        if matches!(
            crate::conversation::EngineKind::from_agent(engine),
            Some(crate::conversation::EngineKind::Codex)
        ) {
            let ReportTarget::Session(key) = target else {
                return Err("lane_session_changed: Codex report requires session".to_string());
            };
            crate::lane::session_registry::record_codex_conversation_in(
                &crate::config::vp_state_dir(),
                &addr.repo,
                lane_label,
                &agent,
                key,
                sid,
            )
            .map_err(|e| format!("lane_session_changed: {e}"))?;
        } else {
            match crate::lane::session_registry::record_conversation(
                &addr.repo, lane_label, &agent, report,
            ) {
                Ok(outcome) => {
                    tracing::info!(
                        "conversation report: addr={addr} report={report:?} outcome={outcome:?}"
                    );
                }
                Err(e) => {
                    tracing::warn!("conversation report 適用失敗: addr={addr} err={e}");
                }
            }
        }
    }
    super::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({ "status": "ok", "lane": lane }))
}

pub(crate) async fn handle_lane_create(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let req: super::lifecycle::CreateLaneReq = serde_json::from_value(payload)
        .map_err(|e| format!("lane_create: invalid payload: {}", e))?;
    let info = super::lifecycle::create_sub_orchestrated(state, req).await?;
    serde_json::to_value(&info).map_err(|e| format!("lane_create: LaneInfo serialize 失敗: {}", e))
}

async fn ledger_lane_refs(state: &Arc<RepoState>) -> Vec<crate::host::ledger::LaneRef> {
    state
        .lane_pool
        .read()
        .await
        .list()
        .into_iter()
        .map(|l| crate::host::ledger::LaneRef::new(l.id.to_string(), l.address.name))
        .collect()
}

pub(crate) async fn handle_lane_origin_get(
    state: &Arc<RepoState>,
) -> Result<serde_json::Value, String> {
    let lanes = ledger_lane_refs(state).await;
    let origin = crate::host::ledger::origin(state.vpdb.as_ref(), &state.repo_dir, &lanes).await;
    serde_json::to_value(&origin).map_err(|e| format!("lane_origin_get: serialize 失敗: {e}"))
}

pub(crate) async fn handle_lane_origin_set(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("lane_origin_set: lane 必須".to_string());
    }
    let lanes = ledger_lane_refs(state).await;
    crate::host::ledger::set_origin(state.vpdb.as_ref(), &state.repo_dir, lane, &lanes).await?;
    // 即 publish しないと 5s tick まで sidebar の star が動かない。
    let _ = state
        .system_event_tx
        .send(crate::repo::lane::SystemEvent::LanesProjectionChanged);
    let origin = crate::host::ledger::origin(state.vpdb.as_ref(), &state.repo_dir, &lanes).await;
    serde_json::to_value(&origin).map_err(|e| format!("lane_origin_set: serialize 失敗: {e}"))
}

pub(crate) async fn handle_lane_order_set(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let order: Vec<String> = payload
        .get("order")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if order.is_empty() {
        return Err("lane_order_set: order 必須".to_string());
    }
    let lanes = ledger_lane_refs(state).await;
    crate::host::ledger::set_lane_order(state.vpdb.as_ref(), &state.repo_dir, &order, &lanes)
        .await?;
    let _ = state
        .system_event_tx
        .send(crate::repo::lane::SystemEvent::LanesProjectionChanged);
    Ok(serde_json::json!({ "status": "ok", "count": order.len() }))
}

pub(crate) async fn handle_lanes_list(state: &Arc<RepoState>) -> Result<serde_json::Value, String> {
    let lanes = super::lifecycle::build_lanes_snapshot(state).await;
    // slot は in-memory の runtime 事実なので、永続形の LaneInfo には足さず snapshot に添える。
    let pool = state.lane_pool.read().await;
    let lanes: Vec<serde_json::Value> = lanes
        .iter()
        .map(|lane| {
            let mut v = serde_json::to_value(lane).unwrap_or_else(|_| serde_json::json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert(
                    "slots".to_string(),
                    serde_json::json!(pool.slot_sessions(&lane.address)),
                );
            }
            v
        })
        .collect();
    Ok(serde_json::json!({ "lanes": lanes }))
}

#[cfg(test)]
mod tests {
    use crate::repo::state::default_test_shell;

    #[tokio::test]
    async fn lane_nudge_dispatch_error_paths() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let res =
            dispatch_repo_method(&state, "lane_nudge", serde_json::json!({ "text": "x" })).await;
        assert!(res.is_err(), "lane 未指定は Err: {res:?}");
        let res = dispatch_repo_method(
            &state,
            "lane_nudge",
            serde_json::json!({ "lane": "%3", "text": "x" }),
        )
        .await;
        assert!(res.is_err(), "parse 不能 lane は Err: {res:?}");
        let res = dispatch_repo_method(
            &state,
            "lane_nudge",
            serde_json::json!({ "lane": "vp/lead", "text": "x" }),
        )
        .await;
        assert!(res.is_err(), "PtySlot 無 lane への nudge は Err: {res:?}");
    }

    #[tokio::test]
    async fn lane_nudge_routes_chat_session_to_engine() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::state::{build_test_app_state, insert_test_lane};
        use crate::repo::unison_server::dispatch_repo_method;

        let _isolated = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let absent_cwd = std::env::temp_dir()
            .join("vp-absent-engine-cwd")
            .to_string_lossy()
            .into_owned();
        let mut addrs = Vec::new();
        for (repo, root_mode) in [
            ("nudge-sub", SessionMode::Tui),
            ("nudge-root", SessionMode::Gui),
        ] {
            let addr = insert_test_lane(&state, repo, root_mode).await;
            let mut pool = state.lane_pool.write().await;
            let mut lane = pool.get(&addr).unwrap().clone();
            lane.cwd = absent_cwd.clone();
            pool.insert(lane);
            addrs.push(addr);
        }
        let chat_key = session_registry::create(
            "nudge-sub",
            "lead",
            "claude",
            "claude",
            SessionMode::Gui,
            false,
        )
        .unwrap();

        for (addr, session) in [(&addrs[0], Some(chat_key)), (&addrs[1], None)] {
            let mut payload = serde_json::json!({ "lane": addr.to_string(), "text": "x" });
            if let Some(key) = session {
                payload["session"] = serde_json::json!(key);
            }
            let err = dispatch_repo_method(&state, "lane_nudge", payload)
                .await
                .expect_err("engine は起動できないので Err");
            assert!(
                !err.contains("PtySlot"),
                "chat session を PtySlot へ送った: {err}"
            );
        }

        let shell_key = session_registry::create(
            "nudge-sub",
            "lead",
            "claude",
            "shell",
            SessionMode::Tui,
            false,
        )
        .unwrap();
        let err = dispatch_repo_method(
            &state,
            "lane_nudge",
            serde_json::json!({
                "lane": addrs[0].to_string(),
                "session": shell_key,
                "text": "x",
                "require_tui_agent": true,
            }),
        )
        .await
        .expect_err("require_tui_agent=true では shell セッションを拒否する");
        assert!(
            err.contains("対話 TUI エージェントを持たない"),
            "shell 拒否理由を返すこと: {err}"
        );
    }

    #[tokio::test]
    async fn lane_nudge_to_missing_session_lists_existing_sessions() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::state::{build_test_app_state, insert_test_lane};
        use crate::repo::unison_server::dispatch_repo_method;

        let _isolated = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "nudge-missing", SessionMode::Tui).await;
        let chat_key = session_registry::create(
            "nudge-missing",
            "lead",
            "claude",
            "codex",
            SessionMode::Gui,
            false,
        )
        .unwrap();

        let missing = chat_key + 7;
        let err = dispatch_repo_method(
            &state,
            "lane_nudge",
            serde_json::json!({ "lane": addr.to_string(), "text": "x", "session": missing }),
        )
        .await
        .expect_err("存在しない session は Err");
        assert!(!err.contains("PtySlot"), "console 経路に落ちた: {err}");
        assert!(
            err.contains(&format!("session {missing} はこの lane にありません")),
            "無いことを言っていない: {err}"
        );
        assert!(
            err.contains(&format!("今ある session: 1, {chat_key}")),
            "今ある session 番号を並べていない: {err}"
        );
    }

    #[tokio::test]
    async fn lane_nudge_closed_session_lists_sorted_registry() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::state::{build_test_app_state, insert_test_lane};
        use crate::repo::unison_server::dispatch_repo_method;

        let _isolated = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "nudge-closed", SessionMode::Tui).await;
        for _ in 2..=10 {
            session_registry::create(
                "nudge-closed",
                "lead",
                "claude",
                "codex",
                SessionMode::Gui,
                false,
            )
            .unwrap();
        }
        session_registry::remove("nudge-closed", "lead", "claude", 3).unwrap();
        let mut reg = session_registry::load("nudge-closed", "lead", "claude");
        reg.sessions.reverse();
        session_registry::save_in(&crate::config::vp_state_dir(), "nudge-closed", "lead", &reg)
            .unwrap();

        let err = dispatch_repo_method(
            &state,
            "lane_nudge",
            serde_json::json!({ "lane": addr.to_string(), "text": "x", "session": 3 }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            "session 3 はこの lane にありません。今ある session: 1, 2, 4, 5, 6, 7, 8, 9, 10"
        );

        for session in [None, Some(1)] {
            let err = dispatch_repo_method(
                &state,
                "lane_nudge",
                serde_json::json!({ "lane": addr.to_string(), "text": "x", "session": session }),
            )
            .await
            .unwrap_err();
            assert!(err.contains("Lane has no PtySlot"), "{err}");
        }
    }

    #[tokio::test]
    async fn lane_capture_dispatch_error_paths() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        // chat 案内の分岐が registry を直読するため、state dir を隔離する。
        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let res = dispatch_repo_method(&state, "lane_capture", serde_json::json!({})).await;
        assert!(res.is_err(), "lane 未指定は Err: {res:?}");
        let res = dispatch_repo_method(
            &state,
            "lane_capture",
            serde_json::json!({ "lane": "some-label" }),
        )
        .await;
        assert!(res.is_err(), "parse 不能 lane は Err: {res:?}");

        let res = dispatch_repo_method(
            &state,
            "lane_capture",
            serde_json::json!({ "lane": "vp/lead" }),
        )
        .await;
        let err = res.expect_err("pool 不在 lane の capture は Err");
        assert!(
            err.contains("lane 不在"),
            "pool 不在は『lane 不在』を返す: {err}"
        );

        let addr = LaneAddress::sub("vp", "chat-x");
        crate::lane::session_registry::set_root_mode(
            "vp",
            "chat-x",
            "claude",
            crate::lane::session_registry::SessionMode::Gui,
        )
        .expect("test registry へ root mode を書けること");
        {
            let mut pool = state.lane_pool.write().await;
            pool.insert(LaneInfo {
                id: Default::default(),
                address: addr.clone(),
                state: LaneState::Running,
                agent: "claude".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                pid: None,
                cwd: std::env::temp_dir().to_string_lossy().to_string(),
                sub_status: None,
                branch: None,
                cc_session_id: None,
                sessions: None,
                engine_session_id: None,
                agent_name: None,
                flow_state: None,
            });
        }
        let res = dispatch_repo_method(
            &state,
            "lane_capture",
            serde_json::json!({ "lane": addr.to_string() }),
        )
        .await;
        let err = res.expect_err("chat mode lane の capture は Err");
        assert!(
            err.contains("chat mode"),
            "chat mode lane は専用メッセージを返す: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lane_slots_lists_every_session_slot() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;

        let addr = LaneAddress::root("vp");
        let res = dispatch_repo_method(
            &state,
            "lane_slots",
            serde_json::json!({ "lane": addr.to_string() }),
        )
        .await;
        assert!(
            res.expect_err("pool 不在 lane は Err")
                .contains("lane 不在"),
            "pool に居ない lane は『lane 不在』"
        );

        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        {
            let mut pool = state.lane_pool.write().await;
            pool.insert(LaneInfo {
                id: Default::default(),
                address: addr.clone(),
                state: LaneState::Running,
                agent: "shell".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                pid: None,
                cwd: cwd.clone(),
                sub_status: None,
                branch: None,
                cc_session_id: None,
                sessions: None,
                engine_session_id: None,
                agent_name: None,
                flow_state: None,
            });
            for key in [1u32, 2] {
                let (slot, rx) = PtySlot::spawn(
                    &cwd,
                    "/bin/sh",
                    &["-c".to_string(), "cat".to_string()],
                    &[],
                    80,
                    24,
                    None,
                )
                .expect("PTY spawn");
                pool.insert_pty_slot(addr.clone(), Some(key), slot, rx);
            }
        }

        let res = dispatch_repo_method(
            &state,
            "lane_slots",
            serde_json::json!({ "lane": addr.to_string() }),
        )
        .await
        .expect("lane_slots");
        assert_eq!(res["count"], 2, "同居する slot の枚数が読める: {res}");
        assert_eq!(res["slots"][0]["session"], 1);
        assert_eq!(
            res["slots"][0]["root"], true,
            "#1 が root（registry 既定形）"
        );
        assert_eq!(res["slots"][1]["session"], 2);
        assert_eq!(res["slots"][1]["root"], false);

        let res = dispatch_repo_method(
            &state,
            "lane_capture",
            serde_json::json!({ "lane": addr.to_string(), "session": 2 }),
        )
        .await
        .expect("capture #2");
        assert_eq!(res["session"], 2);
        assert_eq!(res["slots"], serde_json::json!([1, 2]));

        let err = dispatch_repo_method(
            &state,
            "lane_capture",
            serde_json::json!({ "lane": addr.to_string(), "session": 9 }),
        )
        .await
        .expect_err("不在 session の capture は Err");
        assert!(
            err.contains("この lane の slot") && err.contains("[1, 2]"),
            "存在する slot を案内する: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lane_slot_new_adds_a_console_visible_in_lane_slots() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = LaneAddress::root("vp");
        let lane = addr.to_string();

        for payload in [
            serde_json::json!({}),
            serde_json::json!({ "lane": "%3" }),
            serde_json::json!({ "lane": lane.clone() }),
        ] {
            let res = dispatch_repo_method(&state, "lane_slot_new", payload.clone()).await;
            assert!(res.is_err(), "入口検査: {payload} は Err: {res:?}");
        }

        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        {
            let mut pool = state.lane_pool.write().await;
            pool.insert(LaneInfo {
                id: Default::default(),
                address: addr.clone(),
                state: LaneState::Running,
                agent: "shell".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                pid: None,
                cwd: cwd.clone(),
                sub_status: None,
                branch: None,
                cc_session_id: None,
                sessions: None,
                engine_session_id: None,
                agent_name: None,
                flow_state: None,
            });
            let (slot, rx) = PtySlot::spawn(
                &cwd,
                "/bin/sh",
                &["-c".to_string(), "cat".to_string()],
                &[],
                80,
                24,
                None,
            )
            .expect("PTY spawn");
            pool.insert_pty_slot(addr.clone(), Some(1), slot, rx);
        }

        let res = dispatch_repo_method(
            &state,
            "lane_slot_new",
            serde_json::json!({ "lane": lane.clone() }),
        )
        .await
        .expect("lane_slot_new");
        assert_eq!(res["session"], 2, "新 session を採番して立てる: {res}");
        assert_eq!(res["count"], 2, "この lane の console は 2 枚に: {res}");

        let res = dispatch_repo_method(
            &state,
            "lane_slots",
            serde_json::json!({ "lane": lane.clone() }),
        )
        .await
        .expect("lane_slots");
        assert_eq!(res["count"], 2, "`vp lane slots` に 2 枚出る: {res}");
        assert_eq!(res["slots"][1]["session"], 2);
        assert_eq!(res["slots"][1]["root"], false, "同居人であって代表ではない");
        assert_eq!(res["slots"][1]["alive"], true);

        let res = dispatch_repo_method(
            &state,
            "lane_capture",
            serde_json::json!({ "lane": lane, "session": 2 }),
        )
        .await
        .expect("capture #2");
        assert_eq!(res["session"], 2);
    }

    /// MCP / CLI の idempotent 判定が "Lane not found" の文字列に依存している。
    #[tokio::test]
    async fn lane_delete_removes_sub_and_idempotent() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let addr = LaneAddress::sub("vp", "chore");
        let address = addr.to_string();

        {
            let (slot, rx) =
                PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("PTY spawn");
            let mut pool = state.lane_pool.write().await;
            pool.insert(LaneInfo {
                id: Default::default(),
                address: addr.clone(),
                state: LaneState::Running,
                agent: "claude".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                pid: None,
                cwd: cwd.clone(),
                sub_status: None,
                branch: None,
                cc_session_id: None,
                sessions: None,
                engine_session_id: None,
                agent_name: None,
                flow_state: None,
            });
            pool.insert_pty_slot(addr.clone(), None, slot, rx);
        }

        let res = dispatch_repo_method(
            &state,
            "lane_delete",
            serde_json::json!({ "address": address, "cleanup": false }),
        )
        .await
        .expect("lane_delete");
        assert_eq!(res["deleted"], address);

        assert!(
            state
                .lane_pool
                .read()
                .await
                .subscribe_output(&addr, None)
                .is_none(),
            "lane_delete 後も PtySlot が pool に残っている"
        );

        let err = dispatch_repo_method(
            &state,
            "lane_delete",
            serde_json::json!({ "address": address, "cleanup": false }),
        )
        .await
        .expect_err("既に消えた lane の delete は Err (LaneNotFound)");
        assert!(
            err.contains("Lane not found"),
            "Err message に LaneNotFound が含まれる (MCP/CLI の idempotent 判定が依存): {err}"
        );
    }

    #[tokio::test]
    async fn lane_delete_rejects_lead() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let err = dispatch_repo_method(
            &state,
            "lane_delete",
            serde_json::json!({ "address": "vp/lead" }),
        )
        .await
        .expect_err("lead の delete は Err");
        assert!(
            err.contains("lead"),
            "lead delete は LeadCannotBeDeleted: {err}"
        );
    }

    #[tokio::test]
    async fn lane_restart_unknown_lane_errs() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let res = dispatch_repo_method(
            &state,
            "lane_restart",
            serde_json::json!({ "address": "vp/sub/ghost" }),
        )
        .await;
        assert!(res.is_err(), "存在しない lane の restart は Err");
    }

    #[tokio::test]
    async fn lane_session_changed_unknown_lane_errs() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let res = dispatch_repo_method(
            &state,
            "lane_session_changed",
            serde_json::json!({ "lane": "vp/sub/ghost" }),
        )
        .await;
        assert!(res.is_err(), "存在しない lane の session 変化通知は Err");
    }

    #[tokio::test]
    async fn lane_session_changed_emits_enriched_lane_update() {
        use crate::repo::lane::info::Diff;
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState, SystemEvent};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        state.lane_pool.write().await.insert(LaneInfo {
            id: Default::default(),
            address: LaneAddress::root("vp"),
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-07-17T00:00:00Z".to_string(),
            pid: Some(1),
            cwd: state_dir.path().to_string_lossy().to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });
        crate::lane::session_registry::set_conversation("vp", "lead", "claude", 1, Some("sid-new"))
            .expect("record conversation");

        let mut rx = state.system_event_tx.subscribe();
        let res = dispatch_repo_method(
            &state,
            "lane_session_changed",
            serde_json::json!({ "lane": "vp/lead" }),
        )
        .await
        .expect("lane_session_changed ok");
        assert_eq!(res["status"], "ok");

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("Diff::Update が 1s 以内に届く")
            .expect("broadcast recv");
        match event {
            SystemEvent::Lane(Diff::Update { payload }) => {
                assert_eq!(payload.address, LaneAddress::root("vp"));
                assert_eq!(
                    payload.engine_session_id.as_deref(),
                    Some("sid-new"),
                    "emit 時に state file の現値で re-enrich される"
                );
            }
            other => panic!("expected Diff::Update, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn lane_session_changed_records_conversation_report_into_registry() {
        use crate::repo::lane::info::Diff;
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState, SystemEvent};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        state.lane_pool.write().await.insert(LaneInfo {
            id: Default::default(),
            address: LaneAddress::root("vp"),
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-07-18T00:00:00Z".to_string(),
            pid: Some(1),
            cwd: state_dir.path().to_string_lossy().to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });

        let mut rx = state.system_event_tx.subscribe();
        dispatch_repo_method(
            &state,
            "lane_session_changed",
            serde_json::json!({
                "lane": "vp/lead",
                "session_id": "sid-issued",
                "event": "issued",
            }),
        )
        .await
        .expect("lane_session_changed ok");

        let reg = crate::lane::session_registry::load("vp", "lead", "claude");
        let root_conv = reg
            .sessions
            .iter()
            .find(|s| s.key == reg.root)
            .and_then(|s| s.conversation.as_deref().map(str::to_string));
        assert_eq!(
            root_conv.as_deref(),
            Some("sid-issued"),
            "issued 報告が fresh root に即記録される（発行時点点灯の核。書き手は registry に漏斗化 —\
             doc 40 PR-2 で旧 store への直書き経路そのものが撤去済み）"
        );

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("Diff::Update が 1s 以内に届く")
            .expect("broadcast recv");
        match event {
            SystemEvent::Lane(Diff::Update { payload }) => {
                assert_eq!(payload.engine_session_id.as_deref(), Some("sid-issued"));
                assert_eq!(
                    payload.cc_session_id.as_deref(),
                    Some("sid-issued"),
                    "root=claude なので channel D 契約（cc_session_id）にも同値が載る"
                );
                let sessions = payload.sessions.expect("sessions snapshot が同梱される");
                assert_eq!(sessions.root, 1);
            }
            other => panic!("expected Diff::Update, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn lane_session_changed_records_into_reported_session() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        state.lane_pool.write().await.insert(LaneInfo {
            id: Default::default(),
            address: LaneAddress::root("vp"),
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-07-22T00:00:00Z".to_string(),
            pid: Some(1),
            cwd: state_dir.path().to_string_lossy().to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });
        crate::lane::session_registry::set_conversation(
            "vp",
            "lead",
            "claude",
            1,
            Some("sid-root"),
        )
        .expect("root conversation");
        let k2 = crate::lane::session_registry::create(
            "vp",
            "lead",
            "claude",
            "claude",
            crate::lane::session_registry::SessionMode::Tui,
            false,
        )
        .expect("create #2");

        dispatch_repo_method(
            &state,
            "lane_session_changed",
            serde_json::json!({
                "lane": "vp/lead",
                "session_id": "sid-roommate",
                "event": "spoken",
                "session": k2,
            }),
        )
        .await
        .expect("lane_session_changed ok");

        let reg = crate::lane::session_registry::load("vp", "lead", "claude");
        assert_eq!(
            reg.sessions[0].conversation.as_deref(),
            Some("sid-root"),
            "同居人の報告で root の会話 id（= root の --resume 先）が化けない"
        );
        assert_eq!(
            reg.sessions[1].conversation.as_deref(),
            Some("sid-roommate"),
            "報告は名乗った session に着地する"
        );

        dispatch_repo_method(
            &state,
            "lane_session_changed",
            serde_json::json!({
                "lane": "vp/lead",
                "session_id": "sid-ghost",
                "event": "spoken",
                "session": 99,
            }),
        )
        .await
        .expect("lane_session_changed ok（記録はしないが配線は成功）");
        let reg = crate::lane::session_registry::load("vp", "lead", "claude");
        assert_eq!(
            reg.sessions[0].conversation.as_deref(),
            Some("sid-root"),
            "実在しない session の報告は root に化けない"
        );
        assert_eq!(reg.sessions.len(), 2, "session は増えない");
    }

    #[tokio::test]
    async fn codex_console_report_is_saved_for_the_next_spawn() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = LaneAddress::root("vp");
        state.lane_pool.write().await.insert(LaneInfo {
            id: Default::default(),
            address: addr.clone(),
            state: LaneState::Running,
            agent: "claude".into(),
            created_at: "2026-09-11T00:00:00Z".into(),
            pid: Some(1),
            cwd: dir.path().to_string_lossy().into_owned(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });
        session_registry::set_conversation("vp", "lead", "claude", 1, Some("claude-original"))
            .unwrap();
        let key =
            session_registry::create("vp", "lead", "claude", "codex", SessionMode::Tui, false)
                .unwrap();
        let thread = "01a08ffe-b1f3-7e52-98f0-830c87a5d4b1";
        dispatch_repo_method(
            &state,
            "lane_session_changed",
            serde_json::json!({
                "lane": "vp/lead", "session": key, "session_id": thread,
                "event": "issued", "engine": "codex"
            }),
        )
        .await
        .unwrap();

        let reg = session_registry::load("vp", "lead", "claude");
        assert_eq!(
            reg.sessions[0].conversation.as_deref(),
            Some("claude-original")
        );
        assert_eq!(reg.sessions[1].conversation.as_deref(), Some(thread));
        let command = crate::repo::agent_spawner::build_agent_command_for_session(
            "claude",
            &addr,
            dir.path(),
            Some(key),
        );
        assert!(
            command
                .initial_input
                .unwrap()
                .contains(&format!("resume --no-daemon '{thread}'"))
        );
    }

    #[tokio::test]
    async fn codex_console_invalid_reports_leave_saved_thread_unchanged() {
        use crate::lane::session_registry;
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        let dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        state.lane_pool.write().await.insert(LaneInfo {
            id: Default::default(),
            address: LaneAddress::root("vp"),
            state: LaneState::Running,
            agent: "codex".into(),
            created_at: "2026-09-11T00:00:00Z".into(),
            pid: Some(1),
            cwd: dir.path().to_string_lossy().into_owned(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });
        let thread = "01a09005-f22f-7dd3-9e7b-0ad53926478b";
        session_registry::set_conversation("vp", "lead", "codex", 1, Some(thread)).unwrap();
        let original = session_registry::load("vp", "lead", "codex");
        for fields in [
            serde_json::json!({"engine":"codex"}),
            serde_json::json!({"engine":"codex", "session":99}),
            serde_json::json!({"engine":"codex", "session":0}),
            serde_json::json!({"engine":"codex", "session":"invalid"}),
            serde_json::json!({"engine":"other", "session":1}),
            serde_json::json!({"engine":null, "session":1}),
        ] {
            let mut payload = fields;
            payload["lane"] = "vp/lead".into();
            payload["session_id"] = "01a09000-d2c2-7392-9214-782dec85a872".into();
            payload["event"] = "issued".into();
            assert!(
                dispatch_repo_method(&state, "lane_session_changed", payload)
                    .await
                    .is_err()
            );
            assert_eq!(session_registry::load("vp", "lead", "codex"), original);
        }
        dispatch_repo_method(
            &state,
            "lane_session_changed",
            serde_json::json!({
                "lane":"vp/lead", "session":1, "session_id":"claude-report", "event":"spoken"
            }),
        )
        .await
        .unwrap();
        assert_eq!(session_registry::load("vp", "lead", "codex"), original);
    }

    #[tokio::test]
    async fn lanes_list_returns_lanes_array() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let res = dispatch_repo_method(&state, "lanes_list", serde_json::json!({}))
            .await
            .expect("lanes_list dispatch");
        assert!(
            res.get("lanes").map(|s| s.is_array()).unwrap_or(false),
            "lanes_list は {{lanes:[...]}} 形で返る: {res}"
        );
    }

    #[tokio::test]
    async fn lane_create_rejects_reserved_name() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let err = dispatch_repo_method(
            &state,
            "lane_create",
            serde_json::json!({ "name": crate::repo::lane::ROOT_LANE_NAME }),
        )
        .await
        .expect_err("予約名は Err");
        assert!(
            err.contains(crate::repo::lane::ROOT_LANE_NAME) && err.contains("reserved"),
            "error は予約名である旨を含む: {err}"
        );

        let err = dispatch_repo_method(
            &state,
            "lane_create",
            serde_json::json!({ "kind": "sub", "name": "  " }),
        )
        .await
        .expect_err("空 name は Err");
        assert!(err.contains("empty"), "name 制約で弾かれる: {err}");
    }

    #[tokio::test]
    async fn lane_slot_new_attaches_pump_to_the_new_slot() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let addr = LaneAddress::sub("vp", "feat-slotpump");
        let lane = addr.to_string();

        {
            let mut pool = state.lane_pool.write().await;
            pool.insert(LaneInfo {
                id: Default::default(),
                address: addr.clone(),
                state: LaneState::Running,
                agent: "shell".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                pid: None,
                cwd: cwd.clone(),
                sub_status: None,
                branch: None,
                cc_session_id: None,
                sessions: None,
                engine_session_id: None,
                agent_name: None,
                flow_state: None,
            });
            let (slot, rx) =
                PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("spawn root");
            pool.insert_pty_slot(addr.clone(), None, slot, rx);
        }
        let topic = format!("repo/terminal/data/{}/out", lane.replace('/', "~"));
        let (_sub, _srx) = state.topic_router.subscribe(&topic).await;
        dispatch_repo_method(
            &state,
            "terminal_demand_start",
            serde_json::json!({ "lane": lane }),
        )
        .await
        .expect("demand_start");
        let pumps_before = state
            .terminal_pumps
            .read()
            .await
            .get(&lane)
            .map(|m| m.len())
            .unwrap_or(0);
        assert_eq!(pumps_before, 1, "root の pump が 1 本張られている");

        let res = dispatch_repo_method(
            &state,
            "lane_slot_new",
            serde_json::json!({ "lane": lane, "agent": "shell" }),
        )
        .await
        .expect("lane_slot_new");
        let new_session = res["session"].as_u64().expect("session") as u32;

        tokio::time::sleep(Duration::from_millis(200)).await;
        let pumps = state.terminal_pumps.read().await;
        let lane_pumps = pumps.get(&lane).expect("lane の pump map");
        assert_eq!(
            lane_pumps.len(),
            2,
            "root + 新 session の 2 本（got keys={:?}）",
            lane_pumps.keys().collect::<Vec<_>>()
        );
        assert!(
            lane_pumps.contains_key(&new_session),
            "新 session の pump がある（無いと出力が永久に届かない）"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lightweight_worktree_adopts_on_nudge_slot_new_and_restart_while_missing_keeps_lane_not_found()
     {
        use crate::repo::lane::LaneAddress;
        use crate::repo::state::build_test_app_state_with;
        use crate::repo::unison_server::dispatch_repo_method;
        use serde_json::json;

        let _isolated = crate::test_env::state_dir_async().await;
        let repo = tempfile::tempdir().unwrap();
        let lanes_dir = crate::lane::config::repo_lanes_dir(repo.path());
        std::fs::create_dir_all(lanes_dir.join("nudge-sub")).unwrap();
        std::fs::create_dir_all(lanes_dir.join("slot-sub")).unwrap();
        std::fs::create_dir_all(lanes_dir.join("restart-sub")).unwrap();

        // 外部 AI CLI に依存せず実 PTY で検証するため nudge-sub / restart-sub の root は shell に設定。
        crate::lane::session_registry::set_root_mode(
            "vp",
            "nudge-sub",
            "shell",
            crate::lane::session_registry::SessionMode::Tui,
        )
        .unwrap();
        crate::lane::agent_store::record("vp", "nudge-sub", "shell").unwrap();
        crate::lane::session_registry::set_root_mode(
            "vp",
            "restart-sub",
            "shell",
            crate::lane::session_registry::SessionMode::Tui,
        )
        .unwrap();
        crate::lane::agent_store::record("vp", "restart-sub", "shell").unwrap();

        let mut state = build_test_app_state_with(repo.path().to_str().unwrap(), None).await;
        std::sync::Arc::get_mut(&mut state).unwrap().repo_name = "vp".into();

        // 1. lane_slot_new (未初期化の軽量 worktree に shell slot 追加 → root #1 は Gui、#2 のみ PTY 起動)
        let slot_res = dispatch_repo_method(
            &state,
            "lane_slot_new",
            json!({ "lane": "vp/lane/slot-sub", "agent": "shell" }),
        )
        .await
        .expect("lane_slot_new adopts lightweight sub");
        assert_eq!(slot_res["status"], "ok");
        assert_eq!(slot_res["session"], 2);
        assert_eq!(
            slot_res["count"], 1,
            "追加した #2 のみ PTY が立ち、未起動だった #1 の TUI は勝手に立たない"
        );

        // 2. lane_nudge
        let nudge_res = dispatch_repo_method(
            &state,
            "lane_nudge",
            json!({ "lane": "vp/lane/nudge-sub", "text": "echo hi" }),
        )
        .await
        .expect("lane_nudge adopts lightweight sub");
        assert_eq!(nudge_res["status"], "ok");
        assert!(
            state
                .lane_pool
                .read()
                .await
                .contains(&LaneAddress::sub("vp", "nudge-sub"))
        );

        // 3. lane_restart
        let restart_res = dispatch_repo_method(
            &state,
            "lane_restart",
            json!({ "address": "vp/lane/restart-sub", "fresh": false }),
        )
        .await
        .expect("lane_restart adopts lightweight sub");
        assert_eq!(restart_res["restarted"], "vp/lane/restart-sub");

        // 4. 実在しない sub は引き続き "Lane not found"
        for (method, payload) in [
            (
                "lane_nudge",
                json!({ "lane": "vp/lane/missing", "text": "x" }),
            ),
            (
                "lane_slot_new",
                json!({ "lane": "vp/lane/missing", "agent": "shell" }),
            ),
            (
                "lane_restart",
                json!({ "address": "vp/lane/missing", "fresh": false }),
            ),
        ] {
            let err = dispatch_repo_method(&state, method, payload)
                .await
                .expect_err("non-existent sub must fail");
            assert!(
                err.contains("Lane not found"),
                "{method} must preserve 'Lane not found': {err}"
            );
        }

        let mut pool = state.lane_pool.write().await;
        pool.remove(&LaneAddress::sub("vp", "slot-sub"));
        pool.remove(&LaneAddress::sub("vp", "nudge-sub"));
        pool.remove(&LaneAddress::sub("vp", "restart-sub"));
    }
}
