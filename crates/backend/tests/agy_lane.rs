//! Lane lifecycle on the stub agy: a crashed turn must not leave a dead lane
//! behind, and the chosen model must reach agy.

mod common;

use std::sync::{Arc, Mutex, OnceLock};

use shroom_ai::{Content, Message, Model, Role};
use shroom_backend::{Agent, CancellationToken, JsTool, Update};

/// PATH and the stub's env are process-wide: these tests run one at a time.
/// The guard is held across awaits on purpose.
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
    std::os::unix::fs::symlink(&stub, bin.join("agy")).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut joined = std::ffi::OsString::from(bin);
    joined.push(":");
    joined.push(path);
    // SAFETY: this test binary runs only these tests, in one test.
    unsafe { std::env::set_var("PATH", joined) };
}

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![Content::Text { text: text.into() }],
        tool_call_id: None,
    }
}

fn reply_text(messages: &[Message]) -> String {
    messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .map(|m| {
            m.content
                .iter()
                .filter_map(|c| match c {
                    Content::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn a_crashed_turn_is_retried_on_a_fresh_lane() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-recover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    stub_on_path(&dir);
    let log = dir.join("stub.log");
    let die = dir.join("died-once");
    unsafe {
        std::env::set_var("SHROOM_STUB_LOG", &log);
        std::env::set_var("SHROOM_STUB_DIE_ONCE", &die);
    }

    let cancel = CancellationToken::new();
    let (js, bound) = JsTool::new(cancel.clone());
    let model = Model::agy("gemini-4-neon-high").with_agy(
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js),
    );
    let agent = Arc::new(Agent::new(model).cache_key("recover-test"));
    let _ = bound.set(agent.clone());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Update>();

    // agy dies mid-turn. The agent's retry must open a fresh lane and finish
    // the turn, not hammer the dead one.
    let mut first = vec![user("hello")];
    let run = agent.run(&mut first, &tx, &cancel).await;
    let answer = reply_text(&first);
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        run.is_ok(),
        "the crash is retried on a fresh lane: {:?} log {log_text:?}",
        run.err()
    );
    assert!(
        answer.contains("stub model"),
        "the retried turn got an answer: {answer:?}"
    );
    let sessions = log_text.matches("session/new").count();
    assert_eq!(
        sessions, 2,
        "the crash opened a second session (fresh lane): {log_text:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn the_chosen_model_reaches_agy() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-model-{}", std::process::id()));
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
    // The user picked the flash model; agy must be told that, not its default.
    let model = Model::agy("gemini-3.8-flash-low").with_agy(
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js),
    );
    let agent = Arc::new(Agent::new(model).cache_key("model-test"));
    let _ = bound.set(agent.clone());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let mut messages = vec![user("which model")];
    let run = agent.run(&mut messages, &tx, &cancel).await;
    let answer = reply_text(&messages);
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(run.is_ok(), "{:?}", run.err());
    assert!(
        log_text.contains("set_model gemini-3.8-flash-low"),
        "agy got the chosen model: {log_text:?}"
    );
    assert!(
        answer.contains("gemini-3.8-flash-low"),
        "the reply came from the chosen model: {answer:?}"
    );
}

/// A cancelled js program stops within a second, instead of running on until
/// its 600-second limit: the cancel reaches the engine's interrupt check.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn a_cancelled_js_program_stops_at_once() {
    let agent = Arc::new(Agent::new(Model::agy("gemini-4-neon-high")).cache_key("stop-test"));
    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        stopper.cancel();
    });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let args = serde_json::json!({"title": "long", "code": "let n = 0; for (let i = 0; i < 2000000000; i++) { n += i } return 'done ' + n"});
    let started = std::time::Instant::now();
    let text = agent.js(&args, &tx, &cancel).await;
    let took = started.elapsed();
    assert!(
        took < std::time::Duration::from_secs(5),
        "stopped at once: took {took:?}"
    );
    assert!(
        text.contains("cancelled by the user") || text.contains("stopped by the user"),
        "a user stop reads as a stop: {text:?}"
    );
    assert!(
        !text.contains("done "),
        "the program did not finish: {text:?}"
    );
}

/// Turn 2 reuses turn 1's lane. Stopping turn 2 must stop its own long js
/// program; before the per-turn handler, the lane still held turn 1's token.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn a_stop_in_a_later_turn_stops_its_own_js_program() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-stale-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    stub_on_path(&dir);
    let log = dir.join("stub.log");
    unsafe {
        std::env::set_var("SHROOM_STUB_LOG", &log);
        std::env::remove_var("SHROOM_STUB_DIE_ONCE");
    }
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Update>();

    // Turn 1 on the chat: it completes and its token is never cancelled.
    let cancel1 = CancellationToken::new();
    let (js1, bound1) = JsTool::new(cancel1.clone());
    let model1 = Model::agy("gemini-4-neon-high").with_agy(
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js1),
    );
    let agent1 = Arc::new(Agent::new(model1).cache_key("stale-stop"));
    let _ = bound1.set(agent1.clone());
    // Turn 1 answers at once (the stub replies to any plain prompt).
    let mut first = vec![user("hello")];
    let turn1 = agent1.run(&mut first, &tx, &cancel1).await;
    assert!(turn1.is_ok(), "turn 1 completes: {:?}", turn1.err());

    // Turn 2 on the same chat runs a long js program; the user stops turn 2.
    let cancel2 = CancellationToken::new();
    let (js2, bound2) = JsTool::new(cancel2.clone());
    let model2 = Model::agy("gemini-4-neon-high").with_agy(
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js2),
    );
    let agent2 = Arc::new(Agent::new(model2).cache_key("stale-stop"));
    let _ = bound2.set(agent2.clone());
    let stopper = cancel2.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        stopper.cancel();
    });
    let started = std::time::Instant::now();
    let mut second = vec![user("use long js please")];
    let _ = agent2.run(&mut second, &tx, &cancel2).await;
    let took = started.elapsed();
    // The stopped program's answer reaches the stub: it stopped, it did not
    // run to the end on a token that nobody cancels.
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        took < std::time::Duration::from_secs(10),
        "turn 2's stop reached its program: took {took:?} log {log_text:?}"
    );
    assert!(
        log_text.contains("long js result"),
        "the stopped program reported back: {log_text:?}"
    );
    assert!(
        log_text.contains("long js result error"),
        "the program was stopped, not finished: {log_text:?}"
    );
}
