use std::sync::Arc;

use vantage_point::capability::WiremsgStore;
use vantage_point::db::VpDb;

async fn make_store() -> WiremsgStore {
    let db = VpDb::connect_mem().await.expect("kv-mem connect");
    db.define_schema().await.expect("schema define");
    WiremsgStore::new(Arc::new(db.inner().clone()))
        .await
        .expect("WiremsgStore::new")
}

fn body(text: &str) -> serde_json::Value {
    serde_json::json!({ "text": text })
}

#[tokio::test]
async fn schema_sql_root_send_recv() {
    let store = make_store().await;
    let root = store
        .send_root("alice@vp", &["bob@vp".to_string()], body("hi"))
        .await
        .expect("send_root");

    let unread = store.recv("bob@vp").await.expect("recv");
    assert_eq!(unread.len(), 1, "起点 message が未読で届く");
    assert_eq!(unread[0].id, root.id);
    assert!(unread[0].prev.is_none(), "root の prev は None");
    assert_eq!(unread[0].local_seq, 1, "最初の message の local_seq は 1");
}

#[tokio::test]
async fn schema_sql_reply_threading() {
    let store = make_store().await;
    let root = store
        .send_root("alice@vp", &["bob@vp".to_string()], body("q"))
        .await
        .expect("send_root");

    let _ = store.recv("bob@vp").await.expect("bob recv root");

    let reply = store
        .send_reply("alice@vp", &["bob@vp".to_string()], body("a"), &root.id)
        .await
        .expect("send_reply");
    assert_eq!(reply.prev.as_deref(), Some(root.id.as_str()), "prev = root");

    let unread = store.recv("bob@vp").await.expect("bob recv reply");
    assert_eq!(unread.len(), 1, "reply 1 件");
    assert_eq!(unread[0].id, reply.id);
}

#[tokio::test]
async fn schema_sql_cursor_semantics() {
    let store = make_store().await;
    store
        .send_root("alice@vp", &["bob@vp".to_string()], body("x"))
        .await
        .expect("send_root");

    let alice = store.recv("alice@vp").await.expect("alice recv");
    assert!(alice.is_empty(), "送信者は自分の root message を読まない");

    let bob = store.recv("bob@vp").await.expect("bob recv");
    assert_eq!(bob.len(), 1, "受信者は起点 message を読む");

    let bob2 = store.recv("bob@vp").await.expect("bob recv 2");
    assert!(bob2.is_empty(), "cursor 前進後は再配信なし");
}

#[tokio::test]
async fn schema_sql_new_participant_sees_messages_from_join() {
    let store = make_store().await;
    let root = store
        .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
        .await
        .expect("send_root");
    let reply = store
        .send_reply(
            "alice@vp",
            &["bob@vp".to_string(), "carol@vp".to_string()],
            body("reply"),
            &root.id,
        )
        .await
        .expect("send_reply");

    let carol = store.recv("carol@vp").await.expect("carol recv");
    assert_eq!(
        carol.len(),
        1,
        "途中参加者は参加時点以降の message のみ受信"
    );
    assert_eq!(carol[0].id, reply.id, "受信するのは reply");
    assert!(carol[0].id != root.id, "参加前の root は受信しない");
}

#[tokio::test]
async fn schema_sql_reply_all_expansion() {
    let store = make_store().await;
    let root = store
        .send_root(
            "alice@vp",
            &["bob@vp".to_string(), "carol@vp".to_string()],
            body("root"),
        )
        .await
        .expect("send_root");

    let reply = store
        .send_reply("bob@vp", &[], body("reply"), &root.id)
        .await
        .expect("send_reply");
    assert!(reply.to.contains(&"alice@vp".to_string()), "alice に展開");
    assert!(reply.to.contains(&"carol@vp".to_string()), "carol に展開");
    assert!(!reply.to.contains(&"bob@vp".to_string()), "from は除外");

    let carol = store.recv("carol@vp").await.expect("carol recv");
    assert!(
        carol.iter().any(|m| m.id == reply.id),
        "carol が reply-all で reply を受信"
    );
}

#[tokio::test]
async fn schema_sql_wire_thread_ancestor_chain() {
    let store = make_store().await;
    let root = store
        .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
        .await
        .expect("send_root");
    let r1 = store
        .send_reply("bob@vp", &[], body("r1"), &root.id)
        .await
        .expect("r1");
    let r2 = store
        .send_reply(
            "alice@vp",
            &["bob@vp".to_string(), "carol@vp".to_string()],
            body("r2"),
            &r1.id,
        )
        .await
        .expect("r2");

    let carol = store.recv("carol@vp").await.expect("carol recv");
    assert_eq!(carol.len(), 1, "途中参加者は参加時点以降のみ受信");

    let chain = store.ancestor_chain(&r2.id).await.expect("ancestor_chain");
    let ids: Vec<&str> = chain.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![root.id.as_str(), r1.id.as_str(), r2.id.as_str()],
        "系譜は root-first (chronological) で root→r1→r2"
    );

    let carol_again = store.recv("carol@vp").await.expect("carol recv 2");
    assert!(
        carol_again.is_empty(),
        "ancestor_chain は cursor を触らない (read-only)"
    );
}
