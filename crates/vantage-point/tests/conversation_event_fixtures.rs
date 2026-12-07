use vantage_point::conversation::ConversationEvent;

#[test]
fn shared_protocol_is_the_consumer_event_type() {
    let event = agent_chat_protocol::ConversationEvent::MessageChunk {
        text: "hello".into(),
    };
    let consumer: ConversationEvent = event;
    assert_eq!(serde_json::to_value(consumer).unwrap()["text"], "hello");
}
