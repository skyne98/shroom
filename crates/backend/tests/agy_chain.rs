//! The agy chain end to end, with a stub agy (no model, no tokens): a real
//! lane, the real MCP server, JsTool running a real js program, and the reply.
//! The stub lives in tests/stub_agy.py and is put first on PATH.

use std::sync::{Arc, Mutex, OnceLock};

use shroom_ai::{Content, Message, Model, Role};
use shroom_backend::{Agent, JsTool, Update};
use tokio_util::sync::CancellationToken;

/// PATH is process-wide: this file's tests run one at a time. The guard is
/// held across awaits on purpose.
fn lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

fn stub_on_path(dir: &std::path::Path) {
    let stub = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stub_agy.py");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let agy = bin.join("agy");
    let _ = std::fs::remove_file(&agy);
    std::os::unix::fs::symlink(&stub, &agy).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut joined = std::ffi::OsString::from(bin);
    joined.push(":");
    joined.push(path);
    // SAFETY: the test lock above serializes the tests that change PATH.
    unsafe { std::env::set_var("PATH", joined) };
}

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![Content::Text { text: text.into() }],
        tool_call_id: None,
        origin: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn a_turn_calls_js_over_mcp_and_returns_the_answer() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-chain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    stub_on_path(&dir);
    let log = dir.join("stub.log");
    unsafe { std::env::set_var("SHROOM_STUB_LOG", &log) };

    let cancel = CancellationToken::new();
    let (js, bound) = JsTool::new(cancel.clone());
    let model = Model::agy("gemini-4-neon-high").with_agy(
        "chain-test",
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js),
    );
    let agent = Arc::new(Agent::new(model).cache_key("chain-test"));
    let _ = bound.set(agent.clone());

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let mut messages = vec![user("use js to multiply six by seven")];
    let result = agent.run(&mut messages, &tx, &cancel).await;
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    shroom_ai::agy::close("chain-test");
    let _ = std::fs::remove_dir_all(&dir);
    let mut updates = Vec::new();
    while let Ok(update) = rx.try_recv() {
        updates.push(update);
    }
    // agy's call shows in the turn like a native one: its program row, then
    // its end, before the answer.
    let program = updates
        .iter()
        .position(|update| matches!(update, Update::Program { title } if title == "stub"));
    let done = updates
        .iter()
        .position(|update| matches!(update, Update::ProgramDone { error: None, .. }));
    let text = updates
        .iter()
        .position(|update| matches!(update, Update::Text(text) if text.contains("42")));
    assert!(
        matches!((program, done, text), (Some(p), Some(d), Some(t)) if p < d && d < t),
        "the program's rows reached the turn's updates: {updates:?}"
    );

    assert!(result.is_ok(), "run failed: {:?}", result.err());

    // The call agy made over MCP is in the session's history with its result,
    // as if the model had asked for it: the run wrote it in, so whoever reads
    // the session next (another model, a reload) sees what ran.
    let (call, arguments) = messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|content| match content {
            Content::ToolCall {
                id,
                name,
                arguments,
                ..
            } if name == "js" => Some((id.clone(), arguments.clone())),
            _ => None,
        })
        .expect("the call agy made is in the history");
    assert!(
        arguments.to_string().contains("6*7"),
        "with what it ran: {arguments}"
    );
    let answered = messages
        .iter()
        .find(|message| message.role == Role::Tool)
        .expect("its result follows the call");
    assert_eq!(answered.tool_call_id.as_deref(), Some(call.as_str()));
    assert!(
        answered.text().contains("42"),
        "and the program's output: {answered:?}"
    );

    // And a reload keeps it: written to the session's log and read back, the
    // call and its result are still there.
    let reloaded = shroom_backend::transcript::messages(&shroom_backend::transcript::parse(
        &shroom_backend::transcript::write(&messages),
    ));
    assert!(
        reloaded
            .iter()
            .flat_map(|message| &message.content)
            .any(|content| matches!(content, Content::ToolCall { name, .. } if name == "js")),
        "the log keeps the call: {reloaded:?}"
    );
    assert!(
        reloaded
            .iter()
            .any(|message| message.role == Role::Tool && message.text().contains("42")),
        "and its result: {reloaded:?}"
    );

    let answer = messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .expect("an assistant reply");
    let text: String = answer
        .content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("42"),
        "the js program's output reached the reply: {text:?} log {log_text:?}"
    );
    assert!(
        log_text.contains("js result"),
        "agy got js output over MCP: {log_text:?}"
    );
}

/// The calls written into the history are agy's own work, which it already
/// knows: the next turn on the lane sends only what it has not seen.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn the_next_turn_sends_only_what_agy_has_not_seen() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-next-turn-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    stub_on_path(&dir);
    let log = dir.join("stub.log");
    unsafe {
        std::env::set_var("SHROOM_STUB_LOG", &log);
        std::env::remove_var("SHROOM_STUB_DIE_ONCE");
    }

    let cancel = CancellationToken::new();
    let (js, bound) = JsTool::new(cancel.clone());
    let model = Model::agy("gemini-4-neon-high").with_agy(
        "next-turn-test",
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js),
    );
    let agent = Arc::new(Agent::new(model).cache_key("next-turn-test"));
    let _ = bound.set(agent.clone());

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let mut messages = vec![user("use js to multiply six by seven")];
    let first = agent.run(&mut messages, &tx, &cancel).await;
    messages.push(user("now just answer"));
    let second = agent.run(&mut messages, &tx, &cancel).await;
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    shroom_ai::agy::close("next-turn-test");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        first.is_ok() && second.is_ok(),
        "{:?} {:?} log {log_text:?}",
        first.err(),
        second.err()
    );
    assert_eq!(
        log_text.matches("session/new").count(),
        1,
        "one session for the chat: {log_text:?}"
    );
    assert!(
        !log_text.contains("history"),
        "the second turn replayed what agy already had: {log_text:?}"
    );
}
