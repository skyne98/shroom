//! The session's records are the format `mycelium-agents` writes to
//! `session/<id>/log`: a conversation written here reads back in another app,
//! and its log reads back here.

use serde_json::json;
use shroom_ai::{Content, Image, Message};
use shroom_backend::transcript::{self, Block, Record, Stop};

fn conversation() -> Vec<Message> {
    vec![
        Message::user("what is in a.txt?"),
        Message::assistant(vec![
            Content::Thinking {
                text: "check the file".into(),
                signature: Some("sig-1".into()),
            },
            Content::ToolCall {
                id: "t1".into(),
                name: "read".into(),
                arguments: json!({ "path": "a.txt" }),
                thought_signatures: Vec::new(),
            },
        ]),
        Message::tool("t1", "one\ntwo\n"),
        Message::assistant(vec![Content::Text {
            text: "two lines".into(),
        }]),
    ]
}

#[test]
fn a_conversation_round_trips_through_its_records() {
    let messages = conversation();
    let text = transcript::write(&messages);
    let records = transcript::parse(&text);
    assert_eq!(records.len(), 4, "one record per message: {text}");
    assert_eq!(transcript::messages(&records), messages);
}

#[test]
fn thinking_signatures_survive_and_prompts_keep_their_images() {
    let image = Image {
        path: "/tmp/image-1.png".into(),
        mime: "image/png".into(),
        width: 40,
        height: 30,
        original: Some((80, 60)),
        name: "clipboard".into(),
        file: None,
        data: None,
    };
    let messages = vec![
        Message {
            role: shroom_ai::Role::User,
            content: vec![
                Content::Text {
                    text: "what is this?".into(),
                },
                Content::Image(image.clone()),
            ],
            tool_call_id: None,
            origin: None,
        },
        Message::assistant(vec![Content::Thinking {
            text: "a picture".into(),
            signature: None,
        }]),
    ];
    let records = transcript::parse(&transcript::write(&messages));
    assert_eq!(transcript::messages(&records), messages);
    // A provider that does not sign its reasoning still writes the field, so
    // another app's parser (which requires it) reads the line.
    let thinking = serde_json::to_value(&records[1]).unwrap();
    assert_eq!(thinking["content"][0]["signature"], json!(""), "{thinking}");
}

#[test]
fn reasoning_details_survive_a_save_and_a_reload() {
    // OpenRouter's blocks are the provider's own reasoning (signed, encrypted,
    // summarized). They are useless to a reader but must be kept byte for byte:
    // the gateway refuses a turn whose details changed, and the model loses its
    // plan across tool calls without them.
    let encrypted = json!({
        "type": "reasoning.encrypted",
        "data": "eyJlbmNyeXB0ZWQiOiB0cnVlfQ==",
        "id": "reasoning-encrypted-1",
        "index": 1
    });
    let summary = json!({
        "type": "reasoning.summary",
        "summary": "broke the problem into parts",
        "index": 0
    });
    let messages = vec![
        Message::user("go"),
        Message::assistant(vec![
            Content::ReasoningDetail {
                data: summary.clone(),
            },
            Content::Text {
                text: "done".into(),
            },
            Content::ReasoningDetail {
                data: encrypted.clone(),
            },
        ]),
    ];
    let records = transcript::parse(&transcript::write(&messages));
    assert_eq!(transcript::messages(&records), messages);
    // And in the order the provider gave them.
    let Some(Record::AssistantMessage { content, .. }) = records.get(1) else {
        panic!("assistant record")
    };
    let details: Vec<&serde_json::Value> = content
        .iter()
        .filter_map(|block| match block {
            Block::ReasoningDetail { data } => Some(data),
            _ => None,
        })
        .collect();
    assert_eq!(details, vec![&summary, &encrypted]);
}

#[test]
fn another_apps_log_reads_back_here() {
    // Written by mycelium-agents (M7): exact field names, kinds and blocks.
    let log = concat!(
        r#"{"kind":"user_message","author":"u-1","device":"d-1","text":"list the files"}"#,
        "\n",
        r#"{"kind":"assistant_message","message_id":"msg_1","model":"claude-opus-5-5","content":[{"type":"thinking","thinking":"look around","signature":"sig"},{"type":"tool_use","id":"t1","name":"ls","input":{"path":"."}}],"stop_reason":"tool_use","usage":{"input_tokens":11,"output_tokens":7,"cache_creation_input_tokens":0,"cache_read_input_tokens":11}}"#,
        "\n",
        r#"{"kind":"tool_results","results":[{"tool_use_id":"t1","content":"a.txt\nb.txt","is_error":false}]}"#,
        "\n",
        r#"{"kind":"assistant_message","message_id":"msg_2","model":"claude-opus-5-5","content":[{"type":"text","text":"two files"},{"type":"compaction","content":"(summary of earlier work)"}],"stop_reason":"end_turn","usage":{"input_tokens":20,"output_tokens":3,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}"#,
    );
    let records = transcript::parse(log);
    assert_eq!(records.len(), 4, "every line parsed");
    let messages = transcript::messages(&records);
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0].text(), "list the files");
    assert_eq!(
        messages[1].content,
        vec![
            Content::Thinking {
                text: "look around".into(),
                signature: Some("sig".into()),
            },
            Content::ToolCall {
                id: "t1".into(),
                name: "ls".into(),
                arguments: json!({ "path": "." }),
                thought_signatures: Vec::new(),
            },
        ]
    );
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("t1"));
    assert_eq!(messages[2].text(), "a.txt\nb.txt");
    // A compaction block is another app's summary: read it as text, never lost.
    assert_eq!(messages[3].text(), "two files(summary of earlier work)");
}

#[test]
fn what_another_app_cannot_read_yet_is_kept_in_extra_fields() {
    let messages = vec![Message::user("hi")];
    let records = transcript::records(&messages);
    let value = serde_json::to_value(&records[0]).unwrap();
    for field in ["author", "device", "text"] {
        assert!(value.get(field).is_some(), "{field} missing: {value}");
    }
    let assistant = Record::AssistantMessage {
        message_id: String::new(),
        model: String::new(),
        origin: None,
        content: vec![Block::Text {
            text: "hello".into(),
        }],
        stop_reason: Stop::EndTurn,
        usage: Default::default(),
    };
    let value = serde_json::to_value(&assistant).unwrap();
    for field in ["message_id", "model", "stop_reason", "usage"] {
        assert!(value.get(field).is_some(), "{field} missing: {value}");
    }
    assert_eq!(value["usage"]["input_tokens"], json!(0));
}
