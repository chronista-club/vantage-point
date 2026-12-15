use unison::network::{ProtocolCache, SchemaRegistry};

#[test]
fn observation_contract_matches_daemon_discovery() {
    let standalone = SchemaRegistry::from_kdl(include_str!("../schema/vp-observation.kdl"))
        .expect("observation schema");
    let daemon = registry();
    let left = standalone
        .channel("observation")
        .expect("standalone channel");
    let right = daemon.channel("observation").expect("daemon channel");
    assert_eq!(left.from, right.from);
    assert_eq!(left.lifetime, right.lifetime);
    assert_eq!(left.backend(), right.backend());
    assert_eq!(left.channel_id, right.channel_id);
    assert_eq!(left.events.len(), right.events.len());
    assert_eq!(left.requests.len(), right.requests.len());
    for request in &left.requests {
        let other = right
            .requests
            .iter()
            .find(|r| r.name == request.name)
            .expect("request missing in daemon");
        assert_eq!(request.readonly, other.readonly, "{}", request.name);
        assert_eq!(request.description, other.description, "{}", request.name);
        assert_eq!(request.destructive, other.destructive, "{}", request.name);
        assert_eq!(request.idempotent, other.idempotent, "{}", request.name);
        macro_rules! signature {
            ($fields:expr) => {
                $fields
                    .iter()
                    .map(|f| {
                        (
                            (
                                f.name.as_str(),
                                f.field_type_str.as_str(),
                                f.required,
                                f.description.as_deref(),
                                f.default_str.as_deref(),
                                f.items.as_deref(),
                                f.keys.as_deref(),
                                f.values.as_deref(),
                            ),
                            (
                                f.min,
                                f.max,
                                f.min_length,
                                f.max_length,
                                f.pattern.as_deref(),
                            ),
                        )
                    })
                    .collect::<Vec<_>>()
            };
        }
        assert_eq!(
            signature!(request.fields),
            signature!(other.fields),
            "{} inputs",
            request.name
        );
        assert_eq!(
            signature!(request.returns.as_ref().unwrap().fields),
            signature!(other.returns.as_ref().unwrap().fields),
            "{} outputs",
            request.name
        );
        assert_eq!(
            request.returns.as_ref().unwrap().name,
            other.returns.as_ref().unwrap().name
        );
    }
}

#[test]
fn repo_proxy_exposes_only_session_create_remove_mode_switch_and_lane_read() {
    let reg = registry();
    let channel = reg.channel("repo-proxy").expect("repo-proxy missing");
    let names: std::collections::BTreeSet<_> =
        channel.requests.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "conversation_session_create",
            "conversation_session_remove",
            "lanes_list",
            "session_set_mode",
        ]
        .into()
    );
    assert_eq!(channel.requests.len(), names.len());
    let source = include_str!("../src/repo/unison_server.rs");
    for request in &channel.requests {
        assert!(source.contains(&format!("\"{}\" =>", request.name)));
        let expected: &[(&str, &str, bool)] = match request.name.as_str() {
            "lanes_list" => &[("repo_path", "string", true)],
            "session_set_mode" => &[
                ("repo_path", "string", true),
                ("lane", "string", true),
                ("session", "int", true),
                ("mode", "string", true),
            ],
            "conversation_session_create" => &[
                ("repo_path", "string", true),
                ("lane", "string", true),
                ("agent", "string", false),
                ("focus", "bool", false),
            ],
            "conversation_session_remove" => &[
                ("repo_path", "string", true),
                ("lane", "string", true),
                ("session", "int", true),
            ],
            _ => unreachable!(),
        };
        assert_eq!(request.fields.len(), expected.len());
        for (name, ty, required) in expected {
            let field = request.fields.iter().find(|f| f.name == *name).unwrap();
            assert_eq!(field.field_type_str, *ty);
            assert_eq!(field.required, *required, "{}.{name}", request.name);
            match *name {
                "repo_path" => assert_eq!(field.min_length, Some(1)),
                "session" => {
                    assert_eq!(field.min, Some(1));
                    assert_eq!(field.max, Some(i64::from(u32::MAX)));
                }
                "mode" => assert_eq!(field.pattern.as_deref(), Some("^(tui|gui)$")),
                "agent" => {
                    let names = vantage_point::conversation::EngineKind::ALL
                        .into_iter()
                        .filter(|kind| kind.chat_capable())
                        .map(|kind| kind.agent_name())
                        .collect::<Vec<_>>()
                        .join("|");
                    assert_eq!(
                        field.pattern.as_deref(),
                        Some(format!("^({names})$").as_str())
                    );
                }
                "focus" => assert_eq!(field.default_str.as_deref(), Some("true")),
                "lane" if request.name.starts_with("conversation_session_") => {
                    assert_eq!(field.min_length, Some(1));
                }
                _ => {}
            }
        }
        assert_eq!(request.readonly, Some(request.name == "lanes_list"));
        let returns = request.returns.as_ref().expect("returns missing");
        let expected_returns: &[(&str, &str)] = match request.name.as_str() {
            "lanes_list" => &[("lanes", "json")],
            "session_set_mode" => &[
                ("status", "string"),
                ("lane", "string"),
                ("session", "int"),
                ("mode", "string"),
            ],
            "conversation_session_create" => {
                &[("status", "string"), ("lane", "string"), ("session", "int")]
            }
            "conversation_session_remove" => &[
                ("status", "string"),
                ("lane", "string"),
                ("session", "int"),
                ("focused", "json"),
            ],
            _ => unreachable!(),
        };
        assert_eq!(returns.fields.len(), expected_returns.len());
        for (name, ty) in expected_returns {
            let field = returns.fields.iter().find(|f| f.name == *name).unwrap();
            assert_eq!(field.field_type_str, *ty);
            assert!(field.required, "{}.returns.{name}", request.name);
        }
    }
}

const VP_DAEMON_KDL: &str = include_str!("../schema/vp-daemon.kdl");

const DAEMON_CHANNELS: &[&str] = &[
    "daemon-repo",
    "lanes",
    "gui",
    "repo-proxy",
    "daemon-device",
    "registry",
    "events",
    "daemon-control",
    "wire",
    "link",
    "daemon-usage",
    "observation",
];

const DAEMON_SERVER_RS: &str = include_str!("../src/daemon/server.rs");

#[test]
fn daemon_channels_const_matches_source() {
    let found: std::collections::BTreeSet<&str> = DAEMON_SERVER_RS
        .split(r#"register_channel(""#)
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    let declared: std::collections::BTreeSet<&str> = DAEMON_CHANNELS.iter().copied().collect();

    assert_eq!(
        found, declared,
        "DAEMON_CHANNELS が server.rs の register_channel 実態とずれている\
         （channel を増減したら本 const も更新すること）"
    );
}

fn registry() -> SchemaRegistry {
    SchemaRegistry::from_kdl(VP_DAEMON_KDL)
        .expect("vp-daemon.kdl は club-unison の SchemaParser で green にパースできる必要がある")
}

#[test]
fn parses_via_protocol_cache() {
    ProtocolCache::new(VP_DAEMON_KDL).unwrap_or_else(|e| {
        panic!("vp-daemon.kdl が enable_discovery(ProtocolCache::new) で parse できない: {e}")
    });
}

#[test]
fn channels_are_subset_of_daemon_registered() {
    for ch in registry().channels() {
        assert!(
            DAEMON_CHANNELS.contains(&ch.name.as_str()),
            "KDL の channel '{}' が daemon の register_channel 集合に無い（typo か、server.rs 側の追加漏れ／リネーム）",
            ch.name
        );
    }
}

#[test]
fn starter_channels_present() {
    let reg = registry();
    for want in ["registry", "events", "daemon-control"] {
        assert!(
            reg.channel(want).is_some(),
            "channel '{want}' が vp-daemon.kdl に無い"
        );
    }
}

#[test]
fn observation_channel_exposes_only_read_operations() {
    let reg = registry();
    let channel = reg.channel("observation").expect("observation missing");
    let names: std::collections::BTreeSet<_> = channel
        .requests
        .iter()
        .map(|request| request.name.as_str())
        .collect();
    assert_eq!(names, ["list", "inspect", "read"].into());
    assert!(
        channel
            .requests
            .iter()
            .all(|request| request.readonly == Some(true))
    );
}

#[test]
fn request_names_match_daemon_methods() {
    const REGISTRY_METHODS: &[&str] = &["list"];
    const EVENTS_METHODS: &[&str] = &["emit", "query"];
    let daemon_control_methods = extract_daemon_control_methods();

    let reg = registry();
    assert_requests_subset(&reg, "registry", REGISTRY_METHODS);
    assert_requests_subset(&reg, "events", EVENTS_METHODS);
    assert_requests_subset(&reg, "daemon-control", &daemon_control_methods);
}

// mutation は永続状態を変えるため、read-safe な合成 tool に自動公開しない。
const DAEMON_CONTROL_OMITTED_BY_DESIGN: &[&str] = &[
    "repos/list",
    "repos/add",
    "repos/remove",
    "repos/rename",
    "repos/set_enabled",
    "repos/reorder",
    "repos/start",
    "repos/stop",
    "repos/update",
    "repos/sync",
    "repos/reload",
    "repos/restart",
    "lanes/create",
    "lanes/set_active",
    // 見送りの記録を自由に書けると、起きていない見送りを履歴に残せてしまう。
    "host/farewell_observe",
    "host/farewell_reclaimed",
    "hub/reconnect",
    "ping",
    // vp-app 内部のフォールバック口（`ping` と同種）。HTTP `/api/health` と同一の応答で、loopback TCP :32000 が
    // 別プロセスに横取りされた時に QUIC 経由で診断を続けるためだけにある。agent の合成 tool には公開しない。
    "health",
    // lease の変更は使用中の機材を取り上げうるため、人の明示操作に限定する。
    "devices/midi-use",
    "devices/midi-nanokontrol",
    // ACTIONS の全体書き込みと明示削除は memory を消しうるため、agent の合成 tool に公開しない。
    "actions/save",
    "actions/refresh",
];

#[test]
fn daemon_control_methods_are_described_or_explicitly_omitted() {
    let reg = registry();
    let described: std::collections::BTreeSet<&str> = reg
        .channel("daemon-control")
        .expect("daemon-control が KDL に無い")
        .requests
        .iter()
        .map(|r| r.name.as_str())
        .collect();

    for method in extract_daemon_control_methods() {
        assert!(
            described.contains(method.as_str())
                || DAEMON_CONTROL_OMITTED_BY_DESIGN.contains(&method.as_str()),
            "daemon-control.{method} が KDL にも omission list にも無い\
             （露出させるなら schema/vp-daemon.kdl に request を足す、\
             露出させないなら DAEMON_CONTROL_OMITTED_BY_DESIGN に理由付きで足す）"
        );
    }
}

#[test]
fn omitted_methods_still_exist_in_source() {
    let found: std::collections::BTreeSet<String> =
        extract_daemon_control_methods().into_iter().collect();
    for omitted in DAEMON_CONTROL_OMITTED_BY_DESIGN {
        assert!(
            found.contains(*omitted),
            "DAEMON_CONTROL_OMITTED_BY_DESIGN の '{omitted}' が handle_daemon_control に無い\
             （method を撤去したら本 const からも消すこと）"
        );
    }
}

fn extract_daemon_control_methods() -> Vec<String> {
    let start = DAEMON_SERVER_RS
        .find("async fn handle_daemon_control")
        .expect("handle_daemon_control が server.rs に無い");
    let body = &DAEMON_SERVER_RS[start..];
    let end = body.find("\n}\n").map(|e| e + 2).unwrap_or(body.len());
    body[..end]
        .lines()
        .filter_map(|line| {
            let t = line.trim_start();
            let rest = t.strip_prefix('"')?;
            let (name, after) = rest.split_once('"')?;
            after
                .trim_start()
                .starts_with("=>")
                .then(|| name.to_string())
        })
        .collect()
}

fn assert_requests_subset<S: AsRef<str>>(reg: &SchemaRegistry, channel: &str, methods: &[S]) {
    let ch = reg
        .channel(channel)
        .unwrap_or_else(|| panic!("channel '{channel}' が KDL に無い"));
    for req in &ch.requests {
        assert!(
            methods.iter().any(|m| m.as_ref() == req.name),
            "channel '{channel}' の request '{}' が daemon の match method 集合に無い（method 文字列一致していない = dead tool）",
            req.name
        );
    }
}
