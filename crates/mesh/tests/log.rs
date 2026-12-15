//! One session, two clients: what one app appends, the other reads — and a
//! watcher sees it land.

use std::net::SocketAddr;
use std::time::Duration;

use serde_json::json;
use shroom_backend::transcript::{Block, Record, Stop, ToolResult, Usage};
use shroom_mesh::Mesh;

fn free_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn temp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("shroom-mesh-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn prompt(text: &str) -> Record {
    Record::UserMessage {
        author: "u-1".into(),
        device: "d-1".into(),
        text: text.into(),
        images: Vec::new(),
    }
}

fn answer(text: &str) -> Record {
    Record::AssistantMessage {
        message_id: "msg-1".into(),
        model: "fake".into(),
        origin: None,
        content: vec![Block::Text { text: text.into() }],
        stop_reason: Stop::EndTurn,
        usage: Usage::default(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_apps_read_one_session_and_one_sees_it_live() {
    let dir = temp("shared");
    let addr = free_addr();
    let (node, one) = Mesh::serve(addr, &dir).await.unwrap();

    let calls = Record::AssistantMessage {
        message_id: "msg-2".into(),
        model: "fake".into(),
        origin: None,
        content: vec![Block::ToolUse {
            id: "t1".into(),
            name: "ls".into(),
            input: json!({ "path": "." }),
            thought_signatures: Vec::new(),
        }],
        stop_reason: Stop::ToolUse,
        usage: Usage::default(),
    };
    let results = Record::ToolResults {
        results: vec![ToolResult {
            tool_use_id: "t1".into(),
            content: "a.txt".into(),
            is_error: false,
        }],
    };
    one.append("s1", &[prompt("what is here?"), calls.clone(), results])
        .await
        .unwrap();

    // Another app, over the socket: the same session, the same records.
    let two = Mesh::connect(addr).await.unwrap();
    let back = two.read("s1").await.unwrap();
    assert_eq!(back.len(), 3, "{back:?}");
    assert_eq!(back[0], prompt("what is here?"));
    assert_eq!(back[1], calls);
    assert!(matches!(back[2], Record::ToolResults { .. }));

    // And what the other app writes by its own name: mycelium-agents keeps
    // its log the same way, a JSON line per entry on this stream with this
    // tag, so an entry written here is one shroom reads.
    let agents = one
        .db()
        .stream::<String>(&shroom_mesh::log_name("s1"))
        .type_tag("mycelium_agents::log");
    let spoken = Record::MidSystemMessage {
        author: "u-1".into(),
        text: "from the other app".into(),
    };
    agents
        .append(&serde_json::to_string(&spoken).unwrap())
        .await
        .unwrap();
    let back = two.read("s1").await.unwrap();
    assert_eq!(back.len(), 4, "{back:?}");
    assert_eq!(back[3], spoken);

    // Live: what one appends after the reader opened it still arrives.
    let mut watch = two.watch("s1", 0).await.unwrap();
    one.append("s1", &[answer("a text file")]).await.unwrap();
    let mut seen = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(10), watch.recv()).await {
            Ok(Some((_, record))) if record == answer("a text file") => {
                seen = Some(record);
                break;
            }
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(_) => break,
        }
    }
    assert_eq!(seen, Some(answer("a text file")), "the answer arrived live");

    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}
