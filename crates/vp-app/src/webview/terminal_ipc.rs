use crate::event_proxy::EventLoopProxy;

use crate::events::AppEvent;

fn parse_session(parsed: &serde_json::Value) -> Option<u32> {
    parsed
        .get("session")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n >= 1)
}

pub fn handle_ipc_message(msg: &str, proxy: &EventLoopProxy<AppEvent>) {
    let parsed: serde_json::Value = match serde_json::from_str(msg) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("terminal IPC JSON パース失敗: {}", e);
            return;
        }
    };

    match parsed.get("t").and_then(|v| v.as_str()) {
        Some("midi:use") => {
            let _ = proxy.send_event(AppEvent::MidiUseCommand {
                payload: parsed
                    .get("payload")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({})),
            });
        }
        Some("ready") => {
            // 外から「GUI が使える」を待つ信号は webview 側の `[vp-bundle] ready` ログ。
            // ここで tracing::info! を足しても default filter（この module は warn）で出ない。
            tracing::debug!("webview ready");
            let _ = proxy.send_event(AppEvent::WebviewReady);
        }
        Some("term:write") => {
            let lane = parsed.get("lane").and_then(|v| v.as_str());
            let data = parsed.get("data").and_then(|v| v.as_str());
            if let (Some(lane), Some(data)) = (lane, data) {
                let _ = proxy.send_event(AppEvent::TerminalWrite {
                    lane: lane.to_string(),
                    session: parse_session(&parsed).unwrap_or(0),
                    data: data.to_string(),
                });
            }
        }
        Some("term:resize") => {
            let lane = parsed.get("lane").and_then(|v| v.as_str());
            let cols = parsed.get("cols").and_then(|v| v.as_u64());
            let rows = parsed.get("rows").and_then(|v| v.as_u64());
            if let (Some(lane), Some(cols), Some(rows)) = (lane, cols, rows) {
                let _ = proxy.send_event(AppEvent::TerminalResize {
                    lane: lane.to_string(),
                    session: parse_session(&parsed).unwrap_or(0),
                    cols: cols as u16,
                    rows: rows as u16,
                });
            }
        }
        Some("conversation:codex_input") => {
            if let (Some(lane), Some(session), Some(thread), Some(request)) = (
                parsed["lane"].as_str(),
                parse_session(&parsed),
                parsed["thread_id"].as_str(),
                parsed["request_id"].as_str(),
            ) {
                let _ = proxy.send_event(AppEvent::ConversationCodexInput {
                    lane: lane.into(),
                    session,
                    thread_id: thread.into(),
                    request_id: request.into(),
                    action: parsed["action"].clone(),
                });
            }
        }
        Some("conversation:submit") => {
            let lane = parsed.get("lane").and_then(|v| v.as_str());
            let prompt = parsed.get("prompt").and_then(|v| v.as_str());
            if let (Some(lane), Some(prompt)) = (lane, prompt) {
                let _ = proxy.send_event(AppEvent::ConversationSubmit {
                    request_id: parsed
                        .get("request_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    lane: lane.to_string(),
                    prompt: prompt.to_string(),
                    session: parse_session(&parsed),
                    images: parsed
                        .get("images")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default(),
                });
            }
        }
        Some("conversation:respond") => {
            let lane = parsed.get("lane").and_then(|v| v.as_str());
            let request_id = parsed.get("request_id").and_then(|v| v.as_str());
            if let (Some(lane), Some(request_id)) = (lane, request_id) {
                let _ = proxy.send_event(AppEvent::ConversationRespond {
                    lane: lane.to_string(),
                    request_id: request_id.to_string(),
                    session: parse_session(&parsed),
                    answers: parsed.get("answers").cloned(),
                    behavior: parsed
                        .get("behavior")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    message: parsed
                        .get("message")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                });
            }
        }
        Some("conversation:interrupt") => {
            if let Some(lane) = parsed.get("lane").and_then(|v| v.as_str()) {
                let _ = proxy.send_event(AppEvent::ConversationInterrupt {
                    lane: lane.to_string(),
                    session: parse_session(&parsed),
                });
            }
        }
        Some("conversation:set_permission_mode") => {
            let lane = parsed.get("lane").and_then(|v| v.as_str());
            let mode = parsed.get("mode").and_then(|v| v.as_str());
            if let (Some(lane), Some(mode)) = (lane, mode) {
                let _ = proxy.send_event(AppEvent::ConversationSetPermissionMode {
                    lane: lane.to_string(),
                    mode: mode.to_string(),
                    session: parse_session(&parsed),
                });
            }
        }
        Some("session:set_mode") => {
            let lane = parsed.get("lane").and_then(|v| v.as_str());
            let session = parsed.get("session").and_then(serde_json::Value::as_u64);
            let mode = parsed.get("mode").and_then(|v| v.as_str());
            if let (Some(lane), Some(session), Some(mode)) = (lane, session, mode) {
                let _ = proxy.send_event(AppEvent::SessionSetMode {
                    lane: lane.to_string(),
                    session: session as u32,
                    mode: mode.to_string(),
                });
            } else {
                tracing::warn!("session:set_mode skip — lane / session / mode が揃っていない");
            }
        }
        Some("console:new_session") => {
            if let Some(lane) = parsed.get("lane").and_then(|v| v.as_str()) {
                let opt = |k: &str| {
                    parsed
                        .get(k)
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                };
                let _ = proxy.send_event(AppEvent::ConsoleNewSession {
                    lane: lane.to_string(),
                    engine: opt("engine"),
                    mode: opt("mode"),
                });
            }
        }
        Some("console:switch_root") => {
            if let (Some(lane), Some(session)) = (
                parsed.get("lane").and_then(|v| v.as_str()),
                parsed.get("session").and_then(|v| v.as_u64()),
            ) {
                let _ = proxy.send_event(AppEvent::ConsoleSwitchRoot {
                    lane: lane.to_string(),
                    session,
                });
            }
        }
        Some("conversation:set_settings") => {
            if let (Some(lane), Some(session)) = (
                parsed.get("lane").and_then(|v| v.as_str()),
                parsed.get("session").and_then(|v| v.as_u64()),
            ) {
                let _ = proxy.send_event(AppEvent::ConversationSetSettings {
                    lane: lane.to_string(),
                    session,
                    settings: parsed
                        .get("settings")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                    request_id: parsed
                        .get("request_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                });
            }
        }
        Some("conversation:session_focus") => {
            let lane = parsed.get("lane").and_then(|v| v.as_str());
            let session = parsed.get("session").and_then(|v| v.as_u64());
            if let (Some(lane), Some(session)) = (lane, session) {
                let _ = proxy.send_event(AppEvent::ConversationSessionFocus {
                    lane: lane.to_string(),
                    session: session as u32,
                });
            }
        }
        // ⚠️ webview/ipc_route.rs の `is_main_ipc_tag` allowlist と両方更新する（片側だと sidebar IPC へ流れて黙って落ちる）。
        Some("conversation:demand_start") => {
            if let Some(lane) = parsed.get("lane").and_then(|v| v.as_str()) {
                let _ = proxy.send_event(AppEvent::ConversationDemandStart {
                    lane: lane.to_string(),
                });
            }
        }
        Some("conversation:session_remove") => {
            let lane = parsed.get("lane").and_then(|v| v.as_str());
            let session = parsed.get("session").and_then(|v| v.as_u64());
            if let (Some(lane), Some(session)) = (lane, session) {
                let _ = proxy.send_event(AppEvent::ConversationSessionRemove {
                    lane: lane.to_string(),
                    session: session as u32,
                });
            }
        }
        Some("conversation:agents_fetch") => {
            if let Some(lane) = parsed.get("lane").and_then(|v| v.as_str()) {
                let req = parsed
                    .get("req")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let _ = proxy.send_event(AppEvent::AgentsFetch {
                    lane: lane.to_string(),
                    req,
                });
            }
        }
        Some("ink:snapshot") => {
            // rect は webview 論理座標 = WKWebView の座標系なので Retina 換算は不要。
            if let Some(r) = parsed.get("rect") {
                let get = |k: &str| r.get(k).and_then(|v| v.as_f64());
                if let (Some(x), Some(y), Some(w), Some(h)) =
                    (get("x"), get("y"), get("w"), get("h"))
                {
                    let _ = proxy.send_event(AppEvent::InkSnapshot {
                        rect: crate::webview::ink_snapshot::InkRect { x, y, w, h },
                    });
                }
            }
        }
        Some(tag @ ("voice:start" | "voice:stop")) => {
            if let (Some(lane), Some(session)) = (
                parsed.get("lane").and_then(|v| v.as_str()),
                parse_session(&parsed),
            ) {
                let lane = lane.to_string();
                let _ = proxy.send_event(if tag == "voice:start" {
                    AppEvent::VoiceStart { lane, session }
                } else {
                    AppEvent::VoiceStop { lane, session }
                });
            }
        }
        Some("debuglog:watch") => {
            if let Some(source) = parsed.get("source").and_then(|v| v.as_str()) {
                let _ = proxy.send_event(AppEvent::DebugLogWatch {
                    source: source.to_string(),
                });
            }
        }
        Some("pane:stow") => {
            if let (Some(lane), Some(state)) = (
                parsed.get("lane").and_then(|v| v.as_str()),
                parsed.get("state").filter(|v| v.is_object()),
            ) {
                let _ = proxy.send_event(AppEvent::PaneStow {
                    lane: lane.to_owned(),
                    state: state.clone(),
                });
            }
        }
        Some("shell:layout") => {
            let num = |k: &str| parsed.get(k).and_then(|v| v.as_f64());
            if let Some(sidebar_width) = num("sidebar_width") {
                let _ = proxy.send_event(AppEvent::ShellLayout {
                    sidebar_width,
                    sidebar_form: parsed
                        .get("sidebar_form")
                        .and_then(|v| v.as_str())
                        .unwrap_or("full")
                        .to_string(),
                    right_sidebar_open: parsed
                        .get("right_sidebar_open")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    right_sidebar_pct: num("right_sidebar_pct"),
                });
            }
        }
        Some("debuglog:unwatch") => {
            let _ = proxy.send_event(AppEvent::DebugLogUnwatch);
        }
        Some("copy") => {
            if let Some(data) = parsed.get("d").and_then(|v| v.as_str()) {
                match arboard::Clipboard::new() {
                    Ok(mut cb) => match cb.set_text(data) {
                        Ok(_) => {
                            tracing::info!("[clipboard] copy via arboard: {} chars", data.len())
                        }
                        Err(e) => tracing::warn!("[clipboard] arboard set_text failed: {}", e),
                    },
                    Err(e) => tracing::warn!("[clipboard] arboard init failed: {}", e),
                }
            }
        }
        Some("open-url") => {
            // webview 由来の URL は http(s) のみ OS に渡す（file:// 等を開かせない）。
            if let Some(url) = parsed.get("url").and_then(|v| v.as_str()) {
                if url.starts_with("http://") || url.starts_with("https://") {
                    match webbrowser::open(url) {
                        Ok(_) => tracing::info!("[link] open in browser: {}", url),
                        Err(e) => {
                            tracing::warn!("[link] webbrowser::open failed: {} ({})", url, e)
                        }
                    }
                } else {
                    tracing::warn!("[link] 非 http(s) scheme は open しない: {}", url);
                }
            }
        }
        Some("paste:request") => {
            let text = match arboard::Clipboard::new() {
                Ok(mut cb) => match cb.get_text() {
                    Ok(t) => {
                        tracing::info!("[clipboard] paste via arboard: {} chars", t.len());
                        t
                    }
                    Err(e) => {
                        tracing::warn!("[clipboard] arboard get_text failed: {}", e);
                        String::new()
                    }
                },
                Err(e) => {
                    tracing::warn!("[clipboard] arboard init (paste) failed: {}", e);
                    String::new()
                }
            };
            let _ = proxy.send_event(AppEvent::PasteText(text));
        }
        Some("debug") => {
            if let Some(msg) = parsed.get("msg").and_then(|v| v.as_str()) {
                tracing::info!("[xterm debug] {}", msg);
            }
        }
        Some("osc:notification") => {
            let lane = parsed
                .get("lane")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let code = parsed.get("code").and_then(|v| v.as_u64()).unwrap_or(99) as u32;
            if let Some(lane) = lane {
                let _ = proxy.send_event(AppEvent::OscNotification { lane, code });
            }
        }
        Some("board:delete") => {
            let _ = proxy.send_event(AppEvent::BoardMutate {
                method: "board_delete_item".to_string(),
                body: parsed.clone(),
            });
        }
        Some("board:clear") => {
            let _ = proxy.send_event(AppEvent::BoardMutate {
                method: "board_clear".to_string(),
                body: parsed.clone(),
            });
        }
        Some("board:cursor") => {
            let _ = proxy.send_event(AppEvent::BoardMutate {
                method: "board_set_cursor".to_string(),
                body: parsed.clone(),
            });
        }
        // ⚠️ code pane の tag は `is_main_ipc_tag` の allowlist と対で更新する。
        Some("code:list") => {
            if let Some(lane) = parsed.get("lane").and_then(|v| v.as_str()) {
                let _ = proxy.send_event(AppEvent::CodeList {
                    lane: lane.to_string(),
                });
            }
        }
        Some("lane:prs_fetch") => {
            if let Some(lane) = parsed.get("lane").and_then(|v| v.as_str()) {
                let _ = proxy.send_event(AppEvent::LanePrsFetch {
                    lane: lane.to_string(),
                });
            }
        }
        Some("code:read") => {
            if let (Some(lane), Some(rel_path)) = (
                parsed.get("lane").and_then(|v| v.as_str()),
                parsed.get("rel_path").and_then(|v| v.as_str()),
            ) {
                let _ = proxy.send_event(AppEvent::CodeRead {
                    lane: lane.to_string(),
                    rel_path: rel_path.to_string(),
                });
            }
        }
        Some("console") => {
            let level = parsed
                .get("level")
                .and_then(|v| v.as_str())
                .unwrap_or("log");
            let text = parsed.get("text").and_then(|v| v.as_str()).unwrap_or("");
            match level {
                "error" => tracing::error!(target: "webview", "{}", text),
                "warn" => tracing::warn!(target: "webview", "{}", text),
                "debug" => tracing::debug!(target: "webview", "{}", text),
                _ => tracing::info!(target: "webview", "{}", text),
            }
        }
        other => {
            tracing::debug!("terminal IPC: unknown type {:?}", other);
        }
    }
}
