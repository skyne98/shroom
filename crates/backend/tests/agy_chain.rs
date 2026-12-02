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
