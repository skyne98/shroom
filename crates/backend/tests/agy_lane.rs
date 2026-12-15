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
        origin: None,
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
        "recover-test",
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
        "model-test",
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
    let result = agent.js(&args, &tx, &cancel).await;
    let took = started.elapsed();
    assert!(
        result.is_error,
        "a stopped program is an error result for agy"
    );
    let text = result.text;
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
        "stale-stop",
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
        "stale-stop",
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

/// A turn the user stops is stopped in agy too: shroom sends session/cancel
/// and reads off what agy still says for it, so the next turn's answer is
/// its own, not the stopped turn's late text.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn a_stopped_turn_is_cancelled_in_agy_and_does_not_leak() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    stub_on_path(&dir);
    let log = dir.join("stub.log");
    unsafe {
        std::env::set_var("SHROOM_STUB_LOG", &log);
        std::env::remove_var("SHROOM_STUB_DIE_ONCE");
    }
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Update>();

    let cancel1 = CancellationToken::new();
    let (js1, bound1) = JsTool::new(cancel1.clone());
    let model1 = Model::agy("gemini-4-neon-high").with_agy(
        "cancel-test",
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js1),
    );
    let agent1 = Arc::new(Agent::new(model1).cache_key("cancel-test"));
    let _ = bound1.set(agent1.clone());
    let stopper = cancel1.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        stopper.cancel();
    });
    let mut messages = vec![user("use long js please")];
    let stopped = agent1.run(&mut messages, &tx, &cancel1).await;
    assert!(stopped.is_err(), "the turn was stopped");

    // The next turn on the same lane gets its own answer.
    let cancel2 = CancellationToken::new();
    let (js2, bound2) = JsTool::new(cancel2.clone());
    let model2 = Model::agy("gemini-4-neon-high").with_agy(
        "cancel-test",
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js2),
    );
    let agent2 = Arc::new(Agent::new(model2).cache_key("cancel-test"));
    let _ = bound2.set(agent2.clone());
    messages.push(user("hello again"));
    let next = agent2.run(&mut messages, &tx, &cancel2).await;
    let answer = reply_text(&messages);
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    shroom_ai::agy::close("cancel-test");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        next.is_ok(),
        "the next turn ran: {:?} log {log_text:?}",
        next.err()
    );
    assert!(
        log_text.contains("cancel"),
        "agy was told to stop: {log_text:?}"
    );
    assert!(
        answer.starts_with("stub model") && !answer.contains("long"),
        "the next turn's answer is its own: {answer:?} log {log_text:?}"
    );
    assert_eq!(
        log_text.matches("session/new").count(),
        1,
        "the stopped turn kept its session: {log_text:?}"
    );
    // The last prompt is the new message (with its time stamp stamped
    // onto its tail, as every continuing turn carries) and nothing
    // from the stopped turn leaks in.
    let last_prompt = log_text.rsplit("prompt ").next().unwrap_or_default();
    assert!(
        last_prompt.contains("hello again\n[Current time: ") && !last_prompt.contains("long js"),
        "the next turn sent only the new message as its turn: {log_text:?}"
    );
}

/// Two conversations with the same cache key but different lanes get two
/// agy sessions; a conversation without a lane gets a session per call and
/// leaves no lane behind. A fresh session is given shroom's instructions and
/// the conversation so far.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn lanes_are_kept_apart_and_fresh_sessions_get_the_history() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-lanes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    stub_on_path(&dir);
    let log = dir.join("stub.log");
    unsafe {
        std::env::set_var("SHROOM_STUB_LOG", &log);
        std::env::remove_var("SHROOM_STUB_DIE_ONCE");
    }
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let cancel = CancellationToken::new();
    let agent_on = |lane: Option<&str>| {
        let (js, bound) = JsTool::new(cancel.clone());
        let model = match lane {
            Some(lane) => Model::agy("gemini-4-neon-high").with_agy(
                lane,
                dir.clone(),
                shroom_backend::js_mcp_tools(),
                Arc::new(js),
            ),
            None => Model::agy("gemini-4-neon-high"),
        };
        let agent = Arc::new(Agent::new(model).cache_key("shared-key"));
        let _ = bound.set(agent.clone());
        agent
    };

    let mut one = vec![user("first sibling")];
    let mut two = vec![user("second sibling")];
    let a = agent_on(Some("lanes-test/agent-a1"));
    let b = agent_on(Some("lanes-test/agent-a2"));
    let (ra, rb) = tokio::join!(a.run(&mut one, &tx, &cancel), b.run(&mut two, &tx, &cancel));
    assert!(ra.is_ok() && rb.is_ok(), "{:?} {:?}", ra.err(), rb.err());
    let open = shroom_ai::agy::open_lanes();
    assert!(
        open.iter()
            .any(|lane| lane.starts_with("lanes-test/agent-a1 "))
            && open
                .iter()
                .any(|lane| lane.starts_with("lanes-test/agent-a2 ")),
        "one lane each: {open:?}"
    );
    shroom_ai::agy::close("lanes-test");
    let open = shroom_ai::agy::open_lanes();
    assert!(
        !open.iter().any(|lane| lane.starts_with("lanes-test")),
        "closing the chat's lane closed its subagents': {open:?}"
    );

    // A conversation agy has not seen (no lane: a fresh session per call).
    let mut later = vec![
        user("what is the falcon's name"),
        Message::assistant(vec![Content::Text {
            text: "it is Ferdinand".into(),
        }]),
        user("and the colour"),
    ];
    let c = agent_on(None);
    let rc = c.run(&mut later, &tx, &cancel).await;
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    let open = shroom_ai::agy::open_lanes();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(rc.is_ok(), "{:?} log {log_text:?}", rc.err());
    assert_eq!(
        log_text.matches("session/new").count(),
        3,
        "two siblings and one lane-less call, three sessions: {log_text:?}"
    );
    assert!(
        log_text.contains("history user: what is the falcon's name / assistant: it is Ferdinand"),
        "the fresh session got the conversation: {log_text:?}"
    );
    assert!(
        log_text.contains("prompt and the colour"),
        "the turn is the last user message: {log_text:?}"
    );
    assert!(
        log_text.matches("instructions").count() >= 3,
        "every fresh session got shroom's instructions: {log_text:?}"
    );
    assert!(
        open.iter().all(|lane| !lane.contains("shared-key")),
        "the lane-less call left no lane: {open:?}"
    );
}

/// A failed program is an error result for agy, not a success.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn a_failed_program_is_an_mcp_error() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-fail-{}", std::process::id()));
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
        "fail-test",
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js),
    );
    let agent = Arc::new(Agent::new(model).cache_key("fail-test"));
    let _ = bound.set(agent.clone());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let mut messages = vec![user("use failing js")];
    let run = agent.run(&mut messages, &tx, &cancel).await;
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    shroom_ai::agy::close("fail-test");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(run.is_ok(), "{:?}", run.err());
    assert!(
        log_text.contains("failing js isError True"),
        "agy was told the program failed: {log_text:?}"
    );
}

/// A slow MCP js program running past the stream's idle timeout must not
/// cancel or retry the turn, and agy's reported usage must include cached
/// prompt tokens in `Usage::input`.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn a_slow_mcp_program_does_not_trip_idle_timeout_and_counts_cached_input() {
    struct ResetIdle;
    impl Drop for ResetIdle {
        fn drop(&mut self) {
            // SAFETY: serialized by lock() with the other PATH/env tests.
            unsafe { std::env::remove_var("SHROOM_IDLE_SECS") };
        }
    }

    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-slow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    stub_on_path(&dir);
    let log = dir.join("stub.log");
    unsafe {
        std::env::set_var("SHROOM_STUB_LOG", &log);
        std::env::remove_var("SHROOM_STUB_DIE_ONCE");
        std::env::set_var("SHROOM_IDLE_SECS", "1");
    }
    let _reset = ResetIdle;

    let cancel = CancellationToken::new();
    let (js, bound) = JsTool::new(cancel.clone());
    let model = Model::agy("gemini-4-neon-high").with_agy(
        "slow-mcp-test",
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js),
    );
    let agent = Arc::new(Agent::new(model).cache_key("slow-mcp-test"));
    let _ = bound.set(agent.clone());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let mut messages = vec![user("use slow js")];
    let run = agent.run(&mut messages, &tx, &cancel).await;
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    shroom_ai::agy::close("slow-mcp-test");
    let _ = std::fs::remove_dir_all(&dir);

    let mut retried = false;
    while let Ok(update) = rx.try_recv() {
        if matches!(update, Update::Retry { .. }) {
            retried = true;
        }
    }
    let run = run.expect("slow MCP program should finish without stalling");
    assert!(!retried, "must not retry while MCP tool is running");
    assert!(
        !log_text.contains("cancel"),
        "agy must not receive session/cancel: {log_text:?}"
    );
    assert_eq!(
        log_text.matches("prompt use slow js").count(),
        1,
        "prompt sent once: {log_text:?}"
    );
    assert!(
        reply_text(&messages).contains("slept 0"),
        "slow program output reached reply: {messages:?}"
    );
    assert_eq!(
        run.usage.input, 110,
        "Usage::input includes cachedReadTokens (10 + 100)"
    );
    assert_eq!(run.usage.cache_read, 100);
    assert_eq!(run.usage.output, 8, "outputTokens (5) + thoughtTokens (3)");
}

/// Switching Gemini models / effort levels stays on the same agy session via
/// `session/set_model` instead of spawning a cold session and replaying history.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn switching_gemini_models_reuses_the_same_agy_session() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-switch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    stub_on_path(&dir);
    let log = dir.join("stub.log");
    unsafe {
        std::env::set_var("SHROOM_STUB_LOG", &log);
        std::env::remove_var("SHROOM_STUB_DIE_ONCE");
    }
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let cancel = CancellationToken::new();

    let (js1, bound1) = JsTool::new(cancel.clone());
    let model1 = Model::agy("gemini-4-neon-high").with_agy(
        "switch-test",
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js1),
    );
    let agent1 = Arc::new(Agent::new(model1).cache_key("switch-test"));
    let _ = bound1.set(agent1.clone());
    let mut messages = vec![user("turn one")];
    agent1
        .run(&mut messages, &tx, &cancel)
        .await
        .expect("turn 1");

    // Switch to another Gemini model on the same lane.
    let (js2, bound2) = JsTool::new(cancel.clone());
    let model2 = Model::agy("gemini-3.8-flash-low").with_agy(
        "switch-test",
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js2),
    );
    let agent2 = Arc::new(Agent::new(model2).cache_key("switch-test"));
    let _ = bound2.set(agent2.clone());
    messages.push(user("turn two on flash"));
    agent2
        .run(&mut messages, &tx, &cancel)
        .await
        .expect("turn 2");

    let answer = reply_text(&messages);
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    shroom_ai::agy::close("switch-test");
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(
        log_text.matches("session/new").count(),
        1,
        "model switch reused the existing agy session: {log_text:?}"
    );
    assert!(
        log_text.contains("set_model gemini-3.8-flash-low"),
        "switched model in place: {log_text:?}"
    );
    assert!(
        answer.contains("gemini-3.8-flash-low"),
        "turn 2 ran on the new model: {answer:?}"
    );
    assert!(
        !log_text.contains("history"),
        "turn 2 did not replay conversation_so_far: {log_text:?}"
    );
}

/// A lane with a persistent `agy_home` survives `close_all()` (simulating a
/// shroom restart or idle eviction) by calling `session/resume` without
/// replaying `<conversation_so_far>` or `<shroom_instructions>`.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn persistent_agy_home_resumes_across_close_without_replaying_history() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-resume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let home = dir.join("agy-home");
    std::fs::create_dir_all(&dir).unwrap();
    stub_on_path(&dir);
    let log = dir.join("stub.log");
    unsafe {
        std::env::set_var("SHROOM_STUB_LOG", &log);
        std::env::remove_var("SHROOM_STUB_DIE_ONCE");
    }
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let cancel = CancellationToken::new();

    let (js1, bound1) = JsTool::new(cancel.clone());
    let model1 = Model::agy("gemini-4-neon-high")
        .with_agy(
            "resume-test",
            dir.clone(),
            shroom_backend::js_mcp_tools(),
            Arc::new(js1),
        )
        .with_agy_home(home.clone());
    let agent1 = Arc::new(Agent::new(model1).cache_key("resume-test"));
    let _ = bound1.set(agent1.clone());
    let mut messages = vec![user("use js to multiply")];
    agent1
        .run(&mut messages, &tx, &cancel)
        .await
        .expect("turn 1");

    // Simulate shroom restart: kill and drop every open agy process.
    shroom_ai::agy::close_all();
    assert!(
        home.join("shroom-lane.json").exists(),
        "persistent home kept saved lane state across close_all"
    );

    let (js2, bound2) = JsTool::new(cancel.clone());
    let model2 = Model::agy("gemini-4-neon-high")
        .with_agy(
            "resume-test",
            dir.clone(),
            shroom_backend::js_mcp_tools(),
            Arc::new(js2),
        )
        .with_agy_home(home.clone());
    let agent2 = Arc::new(Agent::new(model2).cache_key("resume-test"));
    let _ = bound2.set(agent2.clone());
    messages.push(user("after restart"));
    agent2
        .run(&mut messages, &tx, &cancel)
        .await
        .expect("turn 2");

    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    shroom_ai::agy::close_all();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(
        log_text.matches("session/new").count(),
        1,
        "only the first turn opened a new session: {log_text:?}"
    );
    assert_eq!(
        log_text.matches("session/resume stub-session").count(),
        1,
        "second turn resumed the persisted session: {log_text:?}"
    );
    assert_eq!(
        log_text.matches("instructions").count(),
        1,
        "instructions sent once, not replayed on resume: {log_text:?}"
    );
    assert!(
        !log_text.contains("history"),
        "resumed turn did not replay conversation_so_far: {log_text:?}"
    );
}

/// Stopping a long agy turn mid-run still checkpoints and persists every MCP
/// tool call that finished before the stop, and syncs the lane so the next
/// turn sends only the new prompt.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)] // the process-wide PATH guard
async fn cancelled_agy_turn_persists_completed_mcp_calls_and_checkpoints() {
    let _guard = lock();
    let dir = std::env::temp_dir().join(format!("shroom-agy-cancel-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    stub_on_path(&dir);
    let log = dir.join("stub.log");
    unsafe {
        std::env::set_var("SHROOM_STUB_LOG", &log);
        std::env::remove_var("SHROOM_STUB_DIE_ONCE");
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let cancel1 = CancellationToken::new();
    let (js1, bound1) = JsTool::new(cancel1.clone());
    let model1 = Model::agy("gemini-4-neon-high").with_agy(
        "cancel-mcp-test",
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js1),
    );
    let agent1 = Arc::new(
        Agent::new(model1)
            .cache_key("cancel-mcp-test")
            .checkpoints(),
    );
    let _ = bound1.set(agent1.clone());
    let stopper = cancel1.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        stopper.cancel();
    });
    let mut messages = vec![user("use two js then long")];
    let stopped = agent1.run(&mut messages, &tx, &cancel1).await;
    assert!(stopped.is_err(), "turn was stopped during second js call");

    let mut checkpoints = 0usize;
    while let Ok(update) = rx.try_recv() {
        if let Update::Checkpoint(saved) = update
            && saved
                .iter()
                .any(|m| m.role == Role::Tool && m.text().contains("42"))
        {
            checkpoints += 1;
        }
    }
    assert!(
        checkpoints >= 1,
        "first completed MCP call emitted a checkpoint before cancel"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text().contains("42")),
        "completed MCP call survived cancellation in messages: {messages:?}"
    );

    // Next turn on the same lane sends only the new prompt (no replay).
    let cancel2 = CancellationToken::new();
    let (js2, bound2) = JsTool::new(cancel2.clone());
    let model2 = Model::agy("gemini-4-neon-high").with_agy(
        "cancel-mcp-test",
        dir.clone(),
        shroom_backend::js_mcp_tools(),
        Arc::new(js2),
    );
    let agent2 = Arc::new(Agent::new(model2).cache_key("cancel-mcp-test"));
    let _ = bound2.set(agent2.clone());
    messages.push(user("continue cleanly"));
    let next = agent2.run(&mut messages, &tx, &cancel2).await;
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    shroom_ai::agy::close("cancel-mcp-test");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(next.is_ok(), "next turn succeeded: {:?}", next.err());
    assert_eq!(log_text.matches("session/new").count(), 1);
    assert!(
        !log_text.contains("history"),
        "next turn did not replay persisted MCP calls: {log_text:?}"
    );
}
