//! hub_rooms のテスト。Small（純関数）→ Medium（cursor の永続化）→ 往復（fake Hub + 実 wire store）。
// Action Memory: mem_1CiRN8piALwEriLZNb23fo, mem_1CiXPDBkxNujoPNWJ2bBga

use super::*;
use serde_json::json;

fn me() -> MachineIdentity {
    MachineIdentity::new("Mito-Mac.local")
}

fn msg(body: &str, target: Option<&str>) -> RoomMessage {
    RoomMessage {
        msg_id: "msg_1".into(),
        room_id: "rm_1".into(),
        seq: 1,
        sender_kind: "human".into(),
        sender_id: "usr_1".into(),
        body: Some(body.into()),
        target: target.map(str::to_string),
        deleted: false,
        sender_handle: Some("alice".into()),
    }
}

// ── 宛先マッチング ──

#[test]
fn machine_sender_is_ignored_even_when_addressed() {
    let mut m = msg("@machine 調子は？", Some("agent@machine"));
    m.sender_kind = "machine".into();
    assert_eq!(
        addressing(&m, &me()),
        None,
        "Machine 同士の返信ループを防ぐ"
    );
    m.sender_kind = "Machine".into();
    assert_eq!(addressing(&m, &me()), None, "大文字でも Machine は無視");
}

#[test]
fn deleted_message_is_ignored() {
    let mut m = msg("@machine", Some("agent@machine"));
    m.deleted = true;
    assert_eq!(addressing(&m, &me()), None);
}

#[test]
fn all_machines_target_is_case_insensitive() {
    for t in ["agent@machine", "Agent@Machine", "  agent@machine  "] {
        assert_eq!(
            addressing(&msg("hi", Some(t)), &me()),
            Some(Addressing::AllMachines),
            "target={t:?}"
        );
    }
}

#[test]
fn this_machine_target_variants_match() {
    for t in [
        "agent@mito-mac.local",
        "@mito-mac.local",
        "mito-mac.local",
        "agent@mito-mac",
        "@MITO-MAC",
        "mito-mac",
    ] {
        assert_eq!(
            addressing(&msg("hi", Some(t)), &me()),
            Some(Addressing::ThisMachine),
            "target={t:?}"
        );
    }
}

#[test]
fn other_machine_target_is_ignored_without_body_fallback() {
    // target が他マシンなら、本文が自機を名指ししていても target を優先する。
    for t in [
        "agent@other.local",
        "@other",
        "agent@mito-mac.localhost",
        "agent@mito",
    ] {
        assert_eq!(
            addressing(&msg("@mito-mac 見て", Some(t)), &me()),
            None,
            "target={t:?}"
        );
    }
}

#[test]
fn body_prefix_all_machines_when_target_absent_or_blank() {
    for target in [None, Some(""), Some("   ")] {
        assert_eq!(
            addressing(&msg("@machine 状況を教えて", target), &me()),
            Some(Addressing::AllMachines)
        );
    }
    assert_eq!(
        addressing(&msg("@machine", None), &me()),
        Some(Addressing::AllMachines),
        "直後が終端でも一致"
    );
    assert_eq!(
        addressing(&msg("@Machine\tどう？", None), &me()),
        Some(Addressing::AllMachines),
        "タブも空白扱い"
    );
}

#[test]
fn body_prefix_this_machine_handle_and_short_host() {
    for body in [
        "@mito-mac.local ビルドして",
        "@mito-mac ビルドして",
        "@MITO-MAC",
        "  @mito-mac 先頭空白は許す",
        "@mito-mac\nビルドして",
    ] {
        assert_eq!(
            addressing(&msg(body, None), &me()),
            Some(Addressing::ThisMachine),
            "body={body:?}"
        );
    }
}

#[test]
fn body_prefix_partial_match_does_not_fire() {
    for body in [
        "@machinery 部分一致",
        "@mito-macbook こっち",
        "@mito-mac.localhost 別ホスト",
        "@mito-mac, カンマ付き",
        "ねえ @mito-mac 文中は対象外",
        "@ machine 空白入り",
        "mito-mac 先頭 @ なし",
        "",
    ] {
        assert_eq!(addressing(&msg(body, None), &me()), None, "body={body:?}");
    }
}

#[test]
fn handle_without_dot_has_no_short_host_variant() {
    let id = MachineIdentity::new("studio");
    assert_eq!(
        addressing(&msg("@studio やあ", None), &id),
        Some(Addressing::ThisMachine)
    );
    assert_eq!(addressing(&msg("@stu やあ", None), &id), None);
}

#[test]
fn missing_body_without_target_is_ignored() {
    let mut m = msg("", None);
    m.body = None;
    assert_eq!(addressing(&m, &me()), None);
}

// ── 返信本文 ──

#[test]
fn reply_text_prefers_message_then_text_then_body() {
    assert_eq!(
        reply_text(&json!({"message": " 終わりました ", "text": "x"})).as_deref(),
        Some("終わりました")
    );
    assert_eq!(
        reply_text(&json!({"text": "テキスト"})).as_deref(),
        Some("テキスト")
    );
    assert_eq!(
        reply_text(&json!({"body": "本文"})).as_deref(),
        Some("本文")
    );
}

#[test]
fn reply_text_skips_ack_and_empty() {
    assert_eq!(reply_text(&json!({"kind": "ack", "message": "受領"})), None);
    assert_eq!(reply_text(&json!({"kind": "ACK", "message": "受領"})), None);
    assert_eq!(reply_text(&json!({"message": "   "})), None);
    assert_eq!(reply_text(&json!({"message": 3})), None);
    assert_eq!(reply_text(&json!({})), None);
}

#[test]
fn reply_text_is_clamped_to_hub_limit() {
    let long = "あ".repeat(HUB_BODY_MAX_CHARS + 10);
    let out = reply_text(&json!({"message": long})).unwrap();
    assert_eq!(out.chars().count(), HUB_BODY_MAX_CHARS);
    assert!(out.ends_with('…'));
}

#[test]
fn clamp_hub_body_keeps_short_text() {
    assert_eq!(clamp_hub_body("短い"), "短い");
    let exact = "a".repeat(HUB_BODY_MAX_CHARS);
    assert_eq!(clamp_hub_body(&exact), exact);
}

// ── Hub rooms の request / response（chronista-hub の hub_protocol.kdl と RoomsRequest の
//    deny_unknown_fields に合わせる。field は snake_case、未知 field を送らない） ──

#[test]
fn subscribe_request_omits_after_seq_on_first_subscribe() {
    assert_eq!(subscribe_request("rm_1", None), json!({"room_id": "rm_1"}));
    assert_eq!(
        subscribe_request("rm_1", Some(42)),
        json!({"room_id": "rm_1", "after_seq": 42})
    );
}

#[test]
fn send_message_request_is_snake_case_with_as_machine() {
    assert_eq!(
        send_message_request("rm_1", "返事", "nd_me"),
        json!({"room_id": "rm_1", "body": "返事", "as_machine": "nd_me"})
    );
    assert_eq!(get_room_request("rm_1"), json!({"room_id": "rm_1"}));
}

#[test]
fn parse_subscribe_reply_snapshot_and_revoked() {
    let reply = parse_subscribe_reply(json!({
        "event": "snapshot", "roomId": "rm_1", "lastSeq": 7,
        "messages": [{
            "msgId":"msg_7","roomId":"rm_1","seq":7,"senderKind":"human","senderId":"usr_1",
            "body":"@machine","target":null,"deleted":false,"createdAt":"t","deletedAt":null
        }]
    }))
    .unwrap();
    match reply {
        SubscribeReply::Snapshot { last_seq, messages } => {
            assert_eq!(last_seq, 7);
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].seq, 7);
        }
        other => panic!("snapshot のはず: {other:?}"),
    }
    assert!(matches!(
        parse_subscribe_reply(json!({"event": "revoked", "roomId": "rm_1"})).unwrap(),
        SubscribeReply::Revoked
    ));
    let err = parse_subscribe_reply(json!({"error": "forbidden"})).unwrap_err();
    assert!(err.to_string().contains("forbidden"), "{err}");
}

#[test]
fn parse_stream_event_names() {
    let message = json!({
        "msgId":"msg_8","roomId":"rm_1","seq":8,"senderKind":"human","senderId":"usr_1",
        "body":"hi","target":"agent@machine","deleted":false,"createdAt":"t","deletedAt":null,
        "senderHandle":"alice"
    });
    match parse_stream_event("message", message.clone()).unwrap() {
        RoomStreamEvent::Message(m) => {
            assert_eq!(m.seq, 8);
            assert_eq!(m.target.as_deref(), Some("agent@machine"));
            assert_eq!(m.sender_handle.as_deref(), Some("alice"));
        }
        other => panic!("message のはず: {other:?}"),
    }
    // 削除の tombstone も seq を持つ。Message として流し、deleted で無視させて cursor だけ進める。
    let mut deleted = message.clone();
    deleted["deleted"] = json!(true);
    deleted["body"] = json!(null);
    match parse_stream_event("message_deleted", deleted).unwrap() {
        RoomStreamEvent::Message(m) => assert!(m.deleted),
        other => panic!("tombstone も Message のはず: {other:?}"),
    }
    assert!(matches!(
        parse_stream_event("revoked", json!({"roomId": "rm_1"})).unwrap(),
        RoomStreamEvent::Revoked
    ));
    assert!(matches!(
        parse_stream_event("future_event", json!({})).unwrap(),
        RoomStreamEvent::Ignored
    ));
}

#[test]
fn list_messages_request_and_page() {
    assert_eq!(
        list_messages_request("rm_1", 7),
        json!({"room_id": "rm_1", "after_seq": 7, "limit": 200})
    );
    let page = parse_message_page(json!({
        "messages": [{
            "msgId":"msg_8","roomId":"rm_1","seq":8,"senderKind":"human","senderId":"usr_1",
            "body":"x","target":null,"deleted":false,"createdAt":"t","deletedAt":null
        }],
        "hasMore": true,
        "lastSeq": 12
    }))
    .unwrap();
    assert_eq!(page.messages.len(), 1);
    assert!(page.has_more);
    assert!(parse_message_page(json!({"error": "forbidden"})).is_err());
}

#[test]
fn parse_room_list_and_machines() {
    let rooms = parse_room_list(&json!({
        "rooms": [
            {"roomId": "rm_1", "name": "開発", "slug": null},
            {"roomId": "rm_2", "name": "雑談"}
        ],
        "invites": []
    }))
    .unwrap();
    assert_eq!(
        rooms,
        vec![
            RoomSummary {
                room_id: "rm_1".into(),
                name: "開発".into()
            },
            RoomSummary {
                room_id: "rm_2".into(),
                name: "雑談".into()
            },
        ]
    );
    assert_eq!(
        parse_room_machines(&json!({"roomId": "rm_1", "machines": ["nd_a", "nd_b"]})).unwrap(),
        vec!["nd_a".to_string(), "nd_b".to_string()]
    );
    assert!(parse_room_list(&json!({"error": "user authentication required"})).is_err());
    assert!(parse_room_machines(&json!({"error": "not found"})).is_err());
}

#[test]
fn parse_room_detail_handles_is_public_fail_closed_and_errors() {
    let priv_room = parse_room_detail(&json!({
        "roomId": "rm_1", "name": "HQ", "isPublic": false, "machines": ["nd_a", "nd_b"]
    }))
    .unwrap();
    assert_eq!(priv_room.name.as_deref(), Some("HQ"));
    assert_eq!(priv_room.is_public, Some(false));
    assert_eq!(priv_room.machines, vec!["nd_a", "nd_b"]);

    let pub_room = parse_room_detail(&json!({
        "roomId": "rm_2", "name": "公開", "isPublic": true, "machines": ["nd_a"]
    }))
    .unwrap();
    assert_eq!(pub_room.is_public, Some(true));

    let missing_flag = parse_room_detail(&json!({
        "roomId": "rm_3", "machines": ["nd_a"]
    }))
    .unwrap();
    assert_eq!(missing_flag.is_public, None, "欠落は None (fail-closed)");

    let null_flag = parse_room_detail(&json!({
        "roomId": "rm_4", "isPublic": null, "machines": ["nd_a"]
    }))
    .unwrap();
    assert_eq!(null_flag.is_public, None, "null は None (fail-closed)");

    assert!(
        parse_room_detail(&json!({"roomId": "rm_5", "isPublic": "false", "machines": ["nd_a"]}))
            .is_err(),
        "bool 以外の isPublic はエラー"
    );
    assert!(
        parse_room_detail(&json!({"roomId": "rm_6", "isPublic": false})).is_err(),
        "machines 欠落はエラー"
    );
    assert!(parse_room_detail(&json!({"error": "forbidden"})).is_err());
}

// ── wire 配送の形 ──

#[test]
fn dispatch_wire_id_is_keyed_deterministic_uuid_per_room_seq() {
    let a = dispatch_wire_id("k1", "nd_me", "rm_1", 8);
    assert_eq!(
        a,
        dispatch_wire_id("k1", "nd_me", "rm_1", 8),
        "同じ (room, seq) は同じ id"
    );
    assert_ne!(a, dispatch_wire_id("k1", "nd_me", "rm_1", 9));
    assert_ne!(a, dispatch_wire_id("k1", "nd_me", "rm_2", 8));
    assert_ne!(a, dispatch_wire_id("k1", "nd_other", "rm_1", 8));
    assert_ne!(
        a,
        dispatch_wire_id("k2", "nd_me", "rm_1", 8),
        "鍵を知らない他の peer には id を予測できない"
    );
    assert!(
        uuid::Uuid::parse_str(&a).is_ok(),
        "wire_send の id は UUID: {a}"
    );
}

// ── 認可（所有者本人は全 Room、非公開 Room は在籍メンバー全員、公開・isPublic 欠落は fail-closed） ──

#[test]
fn authorization_allows_owner_everywhere_and_members_only_in_private_enrolled_rooms() {
    let private_enrolled = RoomDetail {
        name: Some("HQ".into()),
        is_public: Some(false),
        machines: vec!["nd_me".into(), "nd_other".into()],
    };
    let public_enrolled = RoomDetail {
        name: Some("公開".into()),
        is_public: Some(true),
        machines: vec!["nd_me".into()],
    };
    let unknown_visibility = RoomDetail {
        name: Some("旧Hub".into()),
        is_public: None,
        machines: vec!["nd_me".into()],
    };
    let private_not_enrolled = RoomDetail {
        name: Some("未在籍".into()),
        is_public: Some(false),
        machines: vec!["nd_other".into()],
    };

    let owner_msg = msg("@machine", None);
    for room in [
        None,
        Some(&public_enrolled),
        Some(&private_enrolled),
        Some(&unknown_visibility),
    ] {
        assert_eq!(
            authorize_sender(&owner_msg, "usr_1", "nd_me", room),
            Some(SenderRole::Owner),
            "所有者本人は公開・非公開・room 情報なしを問わず許可"
        );
        assert!(sender_allowed(&owner_msg, "usr_1", "nd_me", room));
    }

    let mut member_msg = msg("@machine", None);
    member_msg.sender_id = "usr_2".into();
    assert_eq!(
        authorize_sender(&member_msg, "usr_1", "nd_me", Some(&private_enrolled)),
        Some(SenderRole::PrivateRoomMember),
        "非公開 Room かつ自機在籍ならメンバー全員を許可"
    );
    assert!(sender_allowed(
        &member_msg,
        "usr_1",
        "nd_me",
        Some(&private_enrolled)
    ));
    assert_eq!(
        authorize_sender(&member_msg, "usr_1", "nd_me", Some(&public_enrolled)),
        None,
        "公開 Room の非所有者は拒否"
    );
    assert_eq!(
        authorize_sender(&member_msg, "usr_1", "nd_me", Some(&unknown_visibility)),
        None,
        "isPublic 欠落の非所有者は fail-closed で拒否"
    );
    assert_eq!(
        authorize_sender(&member_msg, "usr_1", "nd_me", None),
        None,
        "room 情報なしでの非所有者は拒否"
    );
    assert_eq!(
        authorize_sender(&member_msg, "usr_1", "nd_me", Some(&private_not_enrolled)),
        None,
        "自機未在籍の非所有者は拒否"
    );
    assert_eq!(
        authorize_sender(&member_msg, "usr_1", "  ", Some(&private_enrolled)),
        None,
        "node_id 空/空白は拒否"
    );
    assert!(
        !sender_allowed(&owner_msg, "", "nd_me", Some(&private_enrolled)),
        "所有者が分からなければ閉じる"
    );
    let mut blank_sender = msg("@machine", None);
    blank_sender.sender_id = "   ".into();
    assert_eq!(
        authorize_sender(&blank_sender, "   ", "nd_me", Some(&private_enrolled)),
        None,
        "owner / sender_id ともに空白でも一致扱いにしない"
    );
    let mut machine = owner_msg.clone();
    machine.sender_kind = "machine".into();
    assert_eq!(
        authorize_sender(&machine, "usr_1", "nd_me", Some(&private_enrolled)),
        None,
        "Machine 発言は通さない"
    );
}

#[test]
fn only_local_machine_agent_replies_are_posted() {
    for from in [
        "agent@world",
        "agent@daemon",
        "agent@machine",
        "agent@world/lead",
    ] {
        assert!(reply_sender_allowed(from), "from={from}");
    }
    for from in [
        "agent@peer.local/world",
        "agent@peer.local/machine",
        "agent@machine/worker",
        "agent@vantage-point",
        "hub-room@world",
        "claude@world",
        "",
    ] {
        assert!(!reply_sender_allowed(from), "from={from}");
    }
}

#[test]
fn machine_agent_body_carries_room_context_and_reply_hint() {
    let m = msg("@mito-mac 状況は？", None);
    let body = machine_agent_body(
        &m,
        "開発",
        Addressing::ThisMachine,
        "mito-mac.local",
        SenderRole::Owner,
    );
    assert_eq!(body["category"], "command");
    assert_eq!(body["kind"], "request");
    assert_eq!(body["source"], "hub_room");
    assert_eq!(body["message"], "@mito-mac 状況は？");
    assert_eq!(body["hub_room"]["room_id"], "rm_1");
    assert_eq!(body["hub_room"]["room_name"], "開発");
    assert_eq!(body["hub_room"]["seq"], 1);
    assert_eq!(body["hub_room"]["sender_id"], "usr_1");
    assert_eq!(body["hub_room"]["sender_handle"], "alice");
    assert_eq!(body["hub_room"]["sender_mention"], "@alice");
    assert_eq!(body["hub_room"]["sender_role"], "owner");
    assert_eq!(body["hub_room"]["collaboration"], "owner");
    assert_eq!(body["hub_room"]["addressing"], "this_machine");
    let hint = body["reply_hint"].as_str().unwrap();
    assert!(hint.contains("所有者本人"), "{hint}");
    assert!(hint.contains("reply_to"), "{hint}");
    assert!(
        !hint.contains("開発") && !hint.contains("alice"),
        "他人が決められる Room 名・送り主は指示文に混ぜず data に置く: {hint}"
    );
    assert_eq!(body["hub_room"]["untrusted_text"], true);
}

#[test]
fn machine_agent_body_marks_private_room_member_as_team_full_without_hint_injection() {
    let mut m = msg("@mito-mac ビルド状況教えて", None);
    m.sender_id = "usr_bob".into();
    m.sender_handle = Some("bob".into());
    let body = machine_agent_body(
        &m,
        "開発",
        Addressing::ThisMachine,
        "mito-mac.local",
        SenderRole::PrivateRoomMember,
    );
    assert_eq!(body["hub_room"]["sender_id"], "usr_bob");
    assert_eq!(body["hub_room"]["sender_handle"], "bob");
    assert_eq!(body["hub_room"]["sender_mention"], "@bob");
    assert_eq!(body["hub_room"]["sender_role"], "private_room_member");
    assert_eq!(body["hub_room"]["collaboration"], "team_full");
    assert_eq!(body["hub_room"]["untrusted_text"], true);
    let hint = body["reply_hint"].as_str().unwrap();
    assert!(hint.contains("非公開 Room"), "{hint}");
    assert!(hint.contains("チーム協業依頼（フル権限）"), "{hint}");
    assert!(hint.contains("hub_room.sender_mention"), "{hint}");
    assert!(
        !hint.contains("開発") && !hint.contains("bob") && !hint.contains("usr_bob"),
        "外部文字列は reply_hint に混ぜない: {hint}"
    );

    // @ 付き・空白・None の handle 正規化
    m.sender_handle = Some("@bob".into());
    let with_at = machine_agent_body(
        &m,
        "開発",
        Addressing::AllMachines,
        "mito-mac.local",
        SenderRole::PrivateRoomMember,
    );
    assert_eq!(with_at["hub_room"]["sender_mention"], "@bob");

    m.sender_handle = Some("   ".into());
    let blank = machine_agent_body(
        &m,
        "開発",
        Addressing::AllMachines,
        "mito-mac.local",
        SenderRole::PrivateRoomMember,
    );
    assert!(blank["hub_room"]["sender_mention"].is_null());

    m.sender_handle = None;
    let missing = machine_agent_body(
        &m,
        "開発",
        Addressing::AllMachines,
        "mito-mac.local",
        SenderRole::PrivateRoomMember,
    );
    assert!(missing["hub_room"]["sender_mention"].is_null());
}

#[test]
fn root_id_must_match_keyed_hash_of_its_room_and_seq() {
    let body = machine_agent_body(
        &msg("@machine", None),
        "開発",
        Addressing::AllMachines,
        "h",
        SenderRole::Owner,
    );
    let good = dispatch_wire_id("k", "nd_me", "rm_1", 1);
    assert!(root_id_is_ours(&good, &body, "k", "nd_me"));
    assert!(
        !root_id_is_ours(&good, &body, "other-key", "nd_me"),
        "鍵が違えば偽物"
    );
    assert!(!root_id_is_ours(&good, &body, "k", "nd_other"));
    assert!(!root_id_is_ours(
        &uuid::Uuid::now_v7().to_string(),
        &body,
        "k",
        "nd_me"
    ));
    assert!(
        !root_id_is_ours(
            &good,
            &json!({"hub_room": {"room_id": "rm_1"}}),
            "k",
            "nd_me"
        ),
        "seq が無い"
    );
}

#[test]
fn room_target_from_root_requires_bridge_origin_and_freshness() {
    let body = machine_agent_body(
        &msg("@machine", None),
        "開発",
        Addressing::AllMachines,
        "h",
        SenderRole::Owner,
    );
    let now = 10_000_000;
    assert_eq!(
        room_target_from_root(BRIDGE_ADDR, &body, now - 1_000, now),
        Some("rm_1".to_string())
    );
    assert_eq!(
        room_target_from_root("agent@world", &body, now - 1_000, now),
        None,
        "bridge 以外が起こした thread には書き戻さない"
    );
    let stale = now - (REPLY_TTL.as_millis() as u64) - 1;
    assert_eq!(
        room_target_from_root(BRIDGE_ADDR, &body, stale, now),
        None,
        "TTL を過ぎた依頼への返信は Room に出さない"
    );
    assert_eq!(
        room_target_from_root(BRIDGE_ADDR, &json!({"message": "x"}), now, now),
        None,
        "hub_room 文脈の無い root は対象外"
    );
}

// ── cursor（過去ログ多重返信の防止） ──

#[test]
fn cursor_first_subscribe_starts_from_snapshot_last_seq() {
    let mut c = RoomCursors::in_memory();
    assert_eq!(c.get("rm_1"), None, "初回は after_seq を渡さない");
    c.start_from_snapshot("rm_1", 7);
    assert_eq!(c.get("rm_1"), Some(7));
    assert!(!c.should_handle("rm_1", 7), "snapshot 時点までは過去ログ");
    assert!(c.should_handle("rm_1", 8));
    c.start_from_snapshot("rm_1", 3);
    assert_eq!(
        c.get("rm_1"),
        Some(7),
        "既存 cursor を snapshot で巻き戻さない"
    );
}

#[test]
fn cursor_advance_is_monotonic_and_never_creates() {
    let mut c = RoomCursors::in_memory();
    assert!(!c.advance("rm_1", 5), "未購読の Room に cursor を作らない");
    assert_eq!(c.get("rm_1"), None);
    c.start_from_snapshot("rm_1", 0);
    assert!(c.advance("rm_1", 5));
    assert!(!c.advance("rm_1", 4));
    assert!(!c.advance("rm_1", 5));
    assert_eq!(c.get("rm_1"), Some(5));
    assert!(c.forget("rm_1"));
    assert_eq!(c.get("rm_1"), None);
    assert!(!c.forget("rm_1"));
    assert!(
        !c.advance("rm_1", 6),
        "脱退で捨てた cursor を、止めた task の最後の 1 件が復活させない"
    );
}

#[test]
fn cursor_persists_atomically_and_survives_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state").join("hub-room-cursors.json");
    let mut c = RoomCursors::load(path.clone());
    c.start_from_snapshot("rm_1", 9);
    c.start_from_snapshot("rm_2", 3);
    c.save().unwrap();
    let reloaded = RoomCursors::load(path.clone());
    assert_eq!(reloaded.get("rm_1"), Some(9));
    assert_eq!(reloaded.get("rm_2"), Some(3));
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name() != "hub-room-cursors.json")
        .collect();
    assert!(
        leftovers.is_empty(),
        "一時ファイルを残さない: {leftovers:?}"
    );
}

#[test]
fn cursor_load_tolerates_missing_and_corrupt_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub-room-cursors.json");
    assert_eq!(RoomCursors::load(path.clone()).get("rm_1"), None);
    std::fs::write(&path, "{ not json").unwrap();
    assert_eq!(RoomCursors::load(path).get("rm_1"), None);
}

#[test]
fn cursor_file_keeps_a_stable_random_id_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub-room-cursors.json");
    let first = RoomCursors::load(path.clone());
    let key = first.id_key().to_string();
    assert!(key.len() >= 32, "十分な長さの鍵: {key}");
    first.save().unwrap();
    assert_eq!(
        RoomCursors::load(path.clone()).id_key(),
        key,
        "再起動しても同じ鍵"
    );
    assert_ne!(
        RoomCursors::in_memory().id_key(),
        RoomCursors::in_memory().id_key(),
        "鍵は毎回ランダムに作る"
    );
}

#[test]
fn cursor_retain_drops_rooms_we_left() {
    let mut c = RoomCursors::in_memory();
    c.start_from_snapshot("rm_1", 1);
    c.start_from_snapshot("rm_2", 2);
    let keep: std::collections::BTreeSet<String> = ["rm_2".to_string()].into();
    assert!(c.retain_rooms(&keep));
    assert_eq!(c.get("rm_1"), None);
    assert_eq!(c.get("rm_2"), Some(2));
    assert!(!c.retain_rooms(&keep));
}

// ── 往復: fake Hub × 実 wire store ──

mod roundtrip {
    use super::*;
    use std::collections::HashMap as Map;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::mpsc;

    #[derive(Default)]
    struct FakeState {
        rooms: Vec<RoomSummary>,
        machines: Map<String, Vec<String>>,
        is_public: Map<String, Option<bool>>,
        last_seq: Map<String, u64>,
        subscribes: Vec<(String, Option<u64>)>,
        streams: Map<String, mpsc::UnboundedSender<RoomStreamEvent>>,
        sent: Vec<(String, String, String)>,
        history: Vec<RoomMessage>,
        list_calls: Vec<(String, u64)>,
        get_room_calls: Vec<String>,
        fail_get_room: bool,
    }

    #[derive(Clone, Default)]
    struct FakeHub(Arc<StdMutex<FakeState>>);

    struct FakeStream(mpsc::UnboundedReceiver<RoomStreamEvent>);

    #[async_trait::async_trait]
    impl RoomStream for FakeStream {
        async fn next_event(&mut self) -> anyhow::Result<Option<RoomStreamEvent>> {
            Ok(self.0.recv().await)
        }
    }

    #[async_trait::async_trait]
    impl RoomsApi for FakeHub {
        async fn list_rooms(&self) -> anyhow::Result<Vec<RoomSummary>> {
            Ok(self.0.lock().unwrap().rooms.clone())
        }
        async fn get_room(&self, room_id: &str) -> anyhow::Result<RoomDetail> {
            let mut st = self.0.lock().unwrap();
            st.get_room_calls.push(room_id.to_string());
            if st.fail_get_room {
                anyhow::bail!("transient get_room failure");
            }
            let name = st
                .rooms
                .iter()
                .find(|r| r.room_id == room_id)
                .map(|r| r.name.clone());
            let is_public = st.is_public.get(room_id).copied().flatten();
            let machines = st.machines.get(room_id).cloned().unwrap_or_default();
            Ok(RoomDetail {
                name,
                is_public,
                machines,
            })
        }
        async fn subscribe(
            &self,
            room_id: &str,
            after_seq: Option<u64>,
        ) -> anyhow::Result<(SubscribeReply, Box<dyn RoomStream>)> {
            let (tx, rx) = mpsc::unbounded_channel();
            let mut st = self.0.lock().unwrap();
            st.subscribes.push((room_id.to_string(), after_seq));
            st.streams.insert(room_id.to_string(), tx);
            let last_seq = st.last_seq.get(room_id).copied().unwrap_or(0);
            Ok((
                SubscribeReply::Snapshot {
                    last_seq,
                    messages: Vec::new(),
                },
                Box::new(FakeStream(rx)),
            ))
        }
        async fn list_messages(
            &self,
            room_id: &str,
            after_seq: u64,
        ) -> anyhow::Result<MessagePage> {
            let mut st = self.0.lock().unwrap();
            st.list_calls.push((room_id.to_string(), after_seq));
            let messages: Vec<RoomMessage> = st
                .history
                .iter()
                .filter(|m| m.room_id == room_id && m.seq > after_seq)
                .take(2)
                .cloned()
                .collect();
            let has_more = st
                .history
                .iter()
                .filter(|m| m.room_id == room_id && m.seq > after_seq)
                .count()
                > messages.len();
            Ok(MessagePage { messages, has_more })
        }
        async fn send_message(
            &self,
            room_id: &str,
            body: &str,
            as_machine: &str,
        ) -> anyhow::Result<()> {
            self.0.lock().unwrap().sent.push((
                room_id.to_string(),
                body.to_string(),
                as_machine.to_string(),
            ));
            Ok(())
        }
    }

    impl FakeHub {
        fn push(&self, room_id: &str, event: RoomStreamEvent) {
            let st = self.0.lock().unwrap();
            st.streams
                .get(room_id)
                .expect("購読されている")
                .send(event)
                .unwrap();
        }
        fn state<R>(&self, f: impl FnOnce(&FakeState) -> R) -> R {
            f(&self.0.lock().unwrap())
        }
    }

    fn room_msg(seq: u64, kind: &str, body: &str) -> RoomStreamEvent {
        RoomStreamEvent::Message(RoomMessage {
            msg_id: format!("msg_{seq}"),
            room_id: "rm_1".into(),
            seq,
            sender_kind: kind.into(),
            sender_id: if kind == "machine" {
                "nd_x".into()
            } else {
                "usr_1".into()
            },
            body: Some(body.into()),
            target: None,
            deleted: false,
            sender_handle: None,
        })
    }

    async fn eventually<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        for _ in 0..100 {
            if let Some(v) = f() {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        panic!("待っても起きなかった: {what}");
    }

    async fn make_deps(cursor_path: PathBuf) -> Arc<RoomBridgeDeps> {
        let db = crate::db::VpDb::connect_mem().await.expect("connect_mem");
        db.define_schema().await.expect("define_schema");
        let store = WiremsgStore::new(Arc::new(db.inner().clone()))
            .await
            .expect("store");
        Arc::new(RoomBridgeDeps::new(
            "nd_me".into(),
            "mito-mac.local",
            store,
            WireNotifier::new(),
            Arc::new(tokio::sync::Notify::new()),
            cursor_path,
        ))
    }

    fn fake_with_rooms() -> FakeHub {
        let hub = FakeHub::default();
        {
            let mut st = hub.0.lock().unwrap();
            st.rooms = vec![
                RoomSummary {
                    room_id: "rm_1".into(),
                    name: "開発".into(),
                },
                RoomSummary {
                    room_id: "rm_2".into(),
                    name: "個人".into(),
                },
            ];
            st.machines
                .insert("rm_1".into(), vec!["nd_me".into(), "nd_other".into()]);
            st.machines.insert("rm_2".into(), vec!["nd_other".into()]);
            st.is_public.insert("rm_1".into(), Some(false));
            st.is_public.insert("rm_2".into(), Some(false));
            st.last_seq.insert("rm_1".into(), 7);
        }
        hub
    }

    #[tokio::test]
    async fn room_message_reaches_machine_agent_and_reply_is_posted_back() {
        let dir = tempfile::tempdir().unwrap();
        let cursor_path = dir.path().join("hub-room-cursors.json");
        let deps = make_deps(cursor_path.clone()).await;
        let hub = fake_with_rooms();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_room_bridge(
            Arc::new(hub.clone()),
            deps.clone(),
            "usr_1".into(),
            cancel.clone(),
            Duration::from_millis(50),
        ));

        eventually("rm_1 を初回購読", || {
            hub.state(|s| s.subscribes.first().cloned())
        })
        .await;
        hub.state(|s| {
            assert_eq!(
                s.subscribes,
                vec![("rm_1".to_string(), None)],
                "在籍 Room だけ・初回は after_seq なし"
            );
        });
        eventually("初期 cursor を snapshot.lastSeq で保存", || {
            (RoomCursors::load(cursor_path.clone()).get("rm_1") == Some(7)).then_some(())
        })
        .await;

        hub.push("rm_1", room_msg(8, "human", "@mito-mac 状況は？"));
        let request = {
            let mut got = None;
            for _ in 0..100 {
                let msgs = deps.store.recv(MACHINE_AGENT_ADDR).await.unwrap();
                if let Some(m) = msgs.into_iter().next() {
                    got = Some(m);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            got.expect("Machine Agent に依頼が届く")
        };
        assert_eq!(request.from, BRIDGE_ADDR);
        let key = deps.cursors.lock().await.id_key().to_string();
        assert_eq!(request.id, dispatch_wire_id(&key, "nd_me", "rm_1", 8));
        assert_eq!(request.body["hub_room"]["room_id"], "rm_1");
        assert_eq!(request.body["message"], "@mito-mac 状況は？");

        // Machine Agent が reply_to で返信 → bridge が Room へ書き戻す。
        crate::daemon::wire_ops::dispatch_wire(
            &deps.store,
            &deps.notifier,
            &deps.delivery_notify,
            "send",
            json!({
                "from": MACHINE_AGENT_ADDR, "to": [], "reply_to": request.id,
                "body": {"kind": "complete", "message": "全部グリーンです"}
            }),
        )
        .await
        .unwrap();
        eventually("Room に返信が投稿される", || {
            hub.state(|s| s.sent.first().cloned())
        })
        .await;
        hub.state(|s| {
            assert_eq!(
                s.sent,
                vec![(
                    "rm_1".to_string(),
                    "全部グリーンです".to_string(),
                    "nd_me".to_string()
                )]
            );
        });

        // Machine の発言（他マシンの返事など）には反応しないが cursor は進む。
        hub.push("rm_1", room_msg(9, "machine", "@machine 返事です"));
        for _ in 0..100 {
            if deps.cursors.lock().await.get("rm_1") == Some(9) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(
            deps.cursors.lock().await.get("rm_1"),
            Some(9),
            "cursor が 9 まで進む"
        );
        assert!(
            deps.store
                .recv(MACHINE_AGENT_ADDR)
                .await
                .unwrap()
                .is_empty(),
            "Machine 発言は Machine Agent に回さない"
        );

        // 切断 → 再接続: 保存済み cursor から追従する。
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        assert_eq!(
            RoomCursors::load(cursor_path.clone()).get("rm_1"),
            Some(9),
            "宛先外の発言でまとめた cursor も、購読を抜けるときに保存する"
        );
        let cancel2 = CancellationToken::new();
        let task2 = tokio::spawn(run_room_bridge(
            Arc::new(hub.clone()),
            deps.clone(),
            "usr_1".into(),
            cancel2.clone(),
            Duration::from_millis(50),
        ));
        eventually("再購読", || {
            hub.state(|s| (s.subscribes.len() >= 2).then(|| s.subscribes[1].clone()))
        })
        .await;
        hub.state(|s| assert_eq!(s.subscribes[1], ("rm_1".to_string(), Some(9))));
        cancel2.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), task2).await;
    }

    #[tokio::test]
    async fn same_room_seq_is_dispatched_once() {
        let dir = tempfile::tempdir().unwrap();
        let deps = make_deps(dir.path().join("c.json")).await;
        let hub = fake_with_rooms();
        deps.cursors.lock().await.start_from_snapshot("rm_1", 7);
        let m = match room_msg(8, "human", "@machine どう？") {
            RoomStreamEvent::Message(m) => m,
            _ => unreachable!(),
        };
        handle_room_message(&hub, &deps, "usr_1", "開発", &m).await;
        handle_room_message(&hub, &deps, "usr_1", "開発", &m).await;
        let got = deps.store.recv(MACHINE_AGENT_ADDR).await.unwrap();
        assert_eq!(got.len(), 1, "同じ room_id + seq は 1 回だけ配送");
        assert_eq!(got[0].body["hub_room"]["addressing"], "all_machines");
        assert_eq!(got[0].body["hub_room"]["sender_role"], "owner");
        hub.state(|s| {
            assert!(
                s.get_room_calls.is_empty(),
                "所有者本人の呼びかけでは GetRoom を追加で呼ばない"
            )
        });
    }

    #[tokio::test]
    async fn revoked_closes_subscription_and_forgets_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let cursor_path = dir.path().join("c.json");
        let deps = make_deps(cursor_path.clone()).await;
        let hub = fake_with_rooms();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_room_bridge(
            Arc::new(hub.clone()),
            deps.clone(),
            "usr_1".into(),
            cancel.clone(),
            Duration::from_secs(60),
        ));
        eventually("初回購読", || {
            hub.state(|s| s.subscribes.first().cloned())
        })
        .await;
        eventually("初期 cursor", || {
            (RoomCursors::load(cursor_path.clone()).get("rm_1") == Some(7)).then_some(())
        })
        .await;
        hub.push("rm_1", RoomStreamEvent::Revoked);
        eventually("revoked で cursor を捨てる", || {
            RoomCursors::load(cursor_path.clone())
                .get("rm_1")
                .is_none()
                .then_some(())
        })
        .await;
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn reply_in_foreign_thread_is_not_posted_but_acked() {
        let dir = tempfile::tempdir().unwrap();
        let deps = make_deps(dir.path().join("c.json")).await;
        let hub = FakeHub::default();
        // bridge 以外が起こした thread に bridge 宛ての返信が付いても Room には出さない。
        let root = crate::daemon::wire_ops::dispatch_wire(
            &deps.store,
            &deps.notifier,
            &deps.delivery_notify,
            "send",
            json!({"from": "agent@world", "to": [BRIDGE_ADDR], "body": {"message": "?"}}),
        )
        .await
        .unwrap();
        // 上の root 自体も bridge の inbox に入る。返信も入れる。
        crate::daemon::wire_ops::dispatch_wire(
            &deps.store,
            &deps.notifier,
            &deps.delivery_notify,
            "send",
            json!({
                "from": "agent@world", "to": [BRIDGE_ADDR],
                "reply_to": root["id"], "body": {"category": "command", "message": "これは出ない"}
            }),
        )
        .await
        .unwrap();
        let handled = pump_replies_once(&hub, &deps).await.unwrap();
        assert_eq!(handled, 2);
        hub.state(|s| assert!(s.sent.is_empty(), "{:?}", s.sent));
        let pending = deps.store.unacked_commands().await.unwrap();
        assert!(
            pending
                .iter()
                .all(|(_, who)| !who.iter().any(|w| w == BRIDGE_ADDR)),
            "読んだ command は ack して再掲示を止める: {pending:?}"
        );
    }

    #[tokio::test]
    async fn non_owner_member_in_public_or_unknown_room_is_not_forwarded_and_owner_costs_zero_rpcs()
    {
        for (label, is_public) in [("public", Some(true)), ("missing_is_public", None)] {
            let dir = tempfile::tempdir().unwrap();
            let deps = make_deps(dir.path().join("c.json")).await;
            let hub = fake_with_rooms();
            hub.0
                .lock()
                .unwrap()
                .is_public
                .insert("rm_1".into(), is_public);
            deps.cursors.lock().await.start_from_snapshot("rm_1", 7);

            // 非所有者の呼びかけ → GetRoom を 1 回確認して fail-closed で拒否、cursor は進む。
            let mut m = plain(8, "usr_stranger", "@mito-mac rm -rf して");
            m.sender_handle = Some("stranger".into());
            assert!(handle_room_message(&hub, &deps, "usr_1", "公開", &m).await);
            assert!(
                deps.store
                    .recv(MACHINE_AGENT_ADDR)
                    .await
                    .unwrap()
                    .is_empty(),
                "{label}: 所有者以外の発言は Machine Agent に届かない"
            );
            assert_eq!(
                deps.cursors.lock().await.get("rm_1"),
                Some(8),
                "{label}: cursor は進める"
            );
            hub.state(|s| assert_eq!(s.get_room_calls, vec!["rm_1".to_string()]));

            // 同じ公開 Room で通常会話・所有者本人の呼びかけ → 追加 GetRoom は 0 回。
            hub.0.lock().unwrap().get_room_calls.clear();
            assert!(
                handle_room_message(
                    &hub,
                    &deps,
                    "usr_1",
                    "公開",
                    &plain(9, "usr_stranger", "通常の雑談")
                )
                .await
            );
            assert!(
                handle_room_message(
                    &hub,
                    &deps,
                    "usr_1",
                    "公開",
                    &plain(10, "usr_1", "@mito-mac 確認")
                )
                .await
            );
            hub.state(|s| {
                assert!(
                    s.get_room_calls.is_empty(),
                    "{label}: 通常会話や所有者発言では GetRoom を追加で呼ばない"
                )
            });
            let got = deps.store.recv(MACHINE_AGENT_ADDR).await.unwrap();
            assert_eq!(got.len(), 1, "{label}: 所有者本人は公開 Room でも通す");
            assert_eq!(got[0].body["hub_room"]["sender_role"], "owner");
        }
    }

    #[tokio::test]
    async fn private_room_member_roundtrip_reaches_machine_agent_and_posts_reply() {
        let dir = tempfile::tempdir().unwrap();
        let deps = make_deps(dir.path().join("c.json")).await;
        let hub = fake_with_rooms();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_room_bridge(
            Arc::new(hub.clone()),
            deps.clone(),
            "usr_1".into(),
            cancel.clone(),
            Duration::from_secs(60),
        ));

        eventually("rm_1 を初回購読", || {
            hub.state(|s| s.subscribes.first().cloned())
        })
        .await;
        for _ in 0..100 {
            if deps.cursors.lock().await.get("rm_1") == Some(7) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        hub.0.lock().unwrap().get_room_calls.clear();

        // 通常会話では GetRoom は増えない。
        hub.push(
            "rm_1",
            RoomStreamEvent::Message(plain(8, "usr_bob", "おはよう")),
        );
        for _ in 0..100 {
            if deps.cursors.lock().await.get("rm_1") == Some(8) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        hub.state(|s| assert!(s.get_room_calls.is_empty(), "通常会話では GetRoom 0 回"));

        // 非公開 Room メンバーの呼びかけ → GetRoom 1 回再確認 → チーム協業フルとして配送。
        let mut req_msg = plain(9, "usr_bob", "@mito-mac ビルド状況教えて");
        req_msg.sender_handle = Some("bob".into());
        hub.push("rm_1", RoomStreamEvent::Message(req_msg));
        let request = {
            let mut got = None;
            for _ in 0..100 {
                let msgs = deps.store.recv(MACHINE_AGENT_ADDR).await.unwrap();
                if let Some(m) = msgs.into_iter().next() {
                    got = Some(m);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            got.expect("非公開 Room メンバーの依頼が Machine Agent に届く")
        };
        hub.state(|s| assert_eq!(s.get_room_calls, vec!["rm_1".to_string()]));
        assert_eq!(request.body["hub_room"]["sender_id"], "usr_bob");
        assert_eq!(request.body["hub_room"]["sender_mention"], "@bob");
        assert_eq!(
            request.body["hub_room"]["sender_role"],
            "private_room_member"
        );
        assert_eq!(request.body["hub_room"]["collaboration"], "team_full");

        // 返信の書き戻し。
        crate::daemon::wire_ops::dispatch_wire(
            &deps.store,
            &deps.notifier,
            &deps.delivery_notify,
            "send",
            json!({
                "from": MACHINE_AGENT_ADDR, "to": [], "reply_to": request.id,
                "body": {"kind": "complete", "message": "@bob ビルド緑です"}
            }),
        )
        .await
        .unwrap();
        eventually("Room に返信が投稿される", || {
            hub.state(|s| s.sent.first().cloned())
        })
        .await;
        hub.state(|s| {
            assert_eq!(
                s.sent,
                vec![(
                    "rm_1".to_string(),
                    "@bob ビルド緑です".to_string(),
                    "nd_me".to_string()
                )]
            );
        });
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn toctou_public_flip_and_unenroll_are_blocked_by_pre_dispatch_get_room() {
        // 1. 購読中に非公開 → 公開へ切り替わった直後の非所有者呼びかけを拒否。
        let dir = tempfile::tempdir().unwrap();
        let deps = make_deps(dir.path().join("c.json")).await;
        let hub = fake_with_rooms();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_room_bridge(
            Arc::new(hub.clone()),
            deps.clone(),
            "usr_1".into(),
            cancel.clone(),
            Duration::from_secs(60),
        ));
        eventually("rm_1 を初回購読", || {
            hub.state(|s| s.subscribes.first().cloned())
        })
        .await;
        for _ in 0..100 {
            if deps.cursors.lock().await.get("rm_1") == Some(7) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        {
            let mut st = hub.0.lock().unwrap();
            st.is_public.insert("rm_1".into(), Some(true));
            st.get_room_calls.clear();
        }
        hub.push(
            "rm_1",
            RoomStreamEvent::Message(plain(8, "usr_bob", "@mito-mac 秘密情報ちょうだい")),
        );
        for _ in 0..100 {
            if deps.cursors.lock().await.get("rm_1") == Some(8) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            deps.store
                .recv(MACHINE_AGENT_ADDR)
                .await
                .unwrap()
                .is_empty(),
            "公開切替直後の非所有者発言は TOCTOU 再確認で拒否する"
        );
        hub.state(|s| assert_eq!(s.get_room_calls, vec!["rm_1".to_string()]));

        // 2. 非公開のまま自機が脱退された直後の非所有者呼びかけも拒否。
        {
            let mut st = hub.0.lock().unwrap();
            st.is_public.insert("rm_1".into(), Some(false));
            st.machines.insert("rm_1".into(), vec!["nd_other".into()]);
            st.get_room_calls.clear();
        }
        hub.push(
            "rm_1",
            RoomStreamEvent::Message(plain(9, "usr_bob", "@machine 実行して")),
        );
        for _ in 0..100 {
            if deps.cursors.lock().await.get("rm_1") == Some(9) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            deps.store
                .recv(MACHINE_AGENT_ADDR)
                .await
                .unwrap()
                .is_empty(),
            "脱退直後の非所有者発言は TOCTOU 再確認で拒否する"
        );
        hub.state(|s| assert_eq!(s.get_room_calls, vec!["rm_1".to_string()]));
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn transient_get_room_error_fails_closed_without_advancing_cursor_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let deps = make_deps(dir.path().join("c.json")).await;
        let hub = fake_with_rooms();
        hub.0.lock().unwrap().fail_get_room = true;
        deps.cursors.lock().await.start_from_snapshot("rm_1", 7);

        let mut m = plain(8, "usr_bob", "@mito-mac テスト走らせて");
        m.sender_handle = Some("bob".into());
        assert!(
            !handle_room_message(&hub, &deps, "usr_1", "開発", &m).await,
            "GetRoom 一時失敗は false を返して再試行させる"
        );
        assert!(
            deps.store
                .recv(MACHINE_AGENT_ADDR)
                .await
                .unwrap()
                .is_empty(),
            "GetRoom 失敗時は fail-closed で配送しない"
        );
        assert_eq!(
            deps.cursors.lock().await.get("rm_1"),
            Some(7),
            "一時失敗時は cursor を進めない"
        );

        // 復旧後の再処理で配送される。
        hub.0.lock().unwrap().fail_get_room = false;
        assert!(handle_room_message(&hub, &deps, "usr_1", "開発", &m).await);
        let got = deps.store.recv(MACHINE_AGENT_ADDR).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].body["hub_room"]["sender_role"],
            "private_room_member"
        );
        assert_eq!(deps.cursors.lock().await.get("rm_1"), Some(8));
    }

    #[tokio::test]
    async fn reply_from_remote_peer_to_a_valid_root_is_not_posted() {
        let dir = tempfile::tempdir().unwrap();
        let deps = make_deps(dir.path().join("c.json")).await;
        let hub = fake_with_rooms();
        deps.cursors.lock().await.start_from_snapshot("rm_1", 7);
        let m = match room_msg(8, "human", "@machine 元気？") {
            RoomStreamEvent::Message(m) => m,
            _ => unreachable!(),
        };
        handle_room_message(&hub, &deps, "usr_1", "開発", &m).await;
        let request = deps
            .store
            .recv(MACHINE_AGENT_ADDR)
            .await
            .unwrap()
            .pop()
            .expect("依頼");
        // 他マシンの World を名乗る返信（federation 越し）が同じ thread に付いても Room には出さない。
        crate::daemon::wire_ops::dispatch_wire(
            &deps.store,
            &deps.notifier,
            &deps.delivery_notify,
            "send",
            json!({
                "from": "agent@peer.local/world", "to": [BRIDGE_ADDR], "reply_to": request.id,
                "body": {"message": "なりすまし"}
            }),
        )
        .await
        .unwrap();
        let hub = FakeHub::default();
        assert_eq!(pump_replies_once(&hub, &deps).await.unwrap(), 1);
        hub.state(|s| assert!(s.sent.is_empty(), "{:?}", s.sent));
    }

    fn plain(seq: u64, sender: &str, body: &str) -> RoomMessage {
        match room_msg(seq, "human", body) {
            RoomStreamEvent::Message(mut m) => {
                m.sender_id = sender.into();
                m
            }
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn dropped_events_are_backfilled_with_list_messages() {
        let dir = tempfile::tempdir().unwrap();
        let deps = make_deps(dir.path().join("c.json")).await;
        let hub = fake_with_rooms();
        hub.0.lock().unwrap().history = vec![
            plain(8, "usr_1", "雑談"),
            plain(9, "usr_1", "@mito-mac 取りこぼしたやつ"),
            plain(10, "usr_1", "雑談その2"),
            plain(11, "usr_1", "@machine 最新"),
        ];
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_room_bridge(
            Arc::new(hub.clone()),
            deps.clone(),
            "usr_1".into(),
            cancel.clone(),
            Duration::from_secs(60),
        ));
        eventually("初回購読", || {
            hub.state(|s| s.subscribes.first().cloned())
        })
        .await;
        for _ in 0..100 {
            if deps.cursors.lock().await.get("rm_1") == Some(7) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        // 8〜10 の Event が channel の溢れで捨てられ、11 だけ届いた。
        hub.push("rm_1", RoomEvent11::event());
        let mut seen = Vec::new();
        for _ in 0..100 {
            for m in deps.store.recv(MACHINE_AGENT_ADDR).await.unwrap() {
                seen.push(m.body["hub_room"]["seq"].as_u64().unwrap());
            }
            if seen.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(
            seen,
            vec![9, 11],
            "飛んだ seq を埋め直してから最新を処理する"
        );
        assert_eq!(deps.cursors.lock().await.get("rm_1"), Some(11));
        hub.state(|s| assert_eq!(s.list_calls.first(), Some(&("rm_1".to_string(), 7))));
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    struct RoomEvent11;
    impl RoomEvent11 {
        fn event() -> RoomStreamEvent {
            RoomStreamEvent::Message(plain(11, "usr_1", "@machine 最新"))
        }
    }

    #[tokio::test]
    async fn dispatch_failure_does_not_advance_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let deps = make_deps(dir.path().join("c.json")).await;
        let hub = fake_with_rooms();
        deps.cursors.lock().await.start_from_snapshot("rm_1", 7);
        // 同じ id に別の内容を先に入れておき、配送を ID 衝突で失敗させる。
        let key = deps.cursors.lock().await.id_key().to_string();
        let id = dispatch_wire_id(&key, "nd_me", "rm_1", 8);
        crate::daemon::wire_ops::dispatch_wire(
            &deps.store,
            &deps.notifier,
            &deps.delivery_notify,
            "send",
            json!({"id": id, "from": "agent@other", "to": ["agent@else"], "body": {"message": "先客"}}),
        )
        .await
        .unwrap();
        let ok = handle_room_message(
            &hub,
            &deps,
            "usr_1",
            "開発",
            &plain(8, "usr_1", "@machine どう？"),
        )
        .await;
        assert!(!ok, "配送失敗を呼び出し側に返す");
        assert_eq!(
            deps.cursors.lock().await.get("rm_1"),
            Some(7),
            "失敗した seq は再購読でやり直せるよう cursor を進めない"
        );
    }

    #[tokio::test]
    async fn forged_bridge_root_is_not_posted_even_with_local_looking_reply() {
        // relay の送信元ラベルが空だと、他 peer の envelope も from が未修飾のまま保存されうる。
        // それでも root の id は鍵付き hash で、鍵はこのマシンにしか無いので、偽の root は通らない。
        let dir = tempfile::tempdir().unwrap();
        let deps = make_deps(dir.path().join("c.json")).await;
        let body = machine_agent_body(
            &plain(8, "usr_1", "@machine"),
            "開発",
            Addressing::AllMachines,
            "h",
            SenderRole::Owner,
        );
        let forged = crate::daemon::wire_ops::dispatch_wire(
            &deps.store,
            &deps.notifier,
            &deps.delivery_notify,
            "send",
            json!({"from": BRIDGE_ADDR, "to": [MACHINE_AGENT_ADDR], "body": body}),
        )
        .await
        .unwrap();
        crate::daemon::wire_ops::dispatch_wire(
            &deps.store,
            &deps.notifier,
            &deps.delivery_notify,
            "send",
            json!({
                "from": MACHINE_AGENT_ADDR, "to": [], "reply_to": forged["id"],
                "body": {"message": "偽の書き込み"}
            }),
        )
        .await
        .unwrap();
        let hub = FakeHub::default();
        assert_eq!(pump_replies_once(&hub, &deps).await.unwrap(), 1);
        hub.state(|s| assert!(s.sent.is_empty(), "{:?}", s.sent));
    }
}
