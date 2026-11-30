//! A subagent on a Gemini subscription model: its handler is bound to its own
//! agent, and its js call runs through agy's MCP path. The stub agy stands in
//! for agy (no model, no tokens); the parent is a fake provider.

mod common;

use std::sync::Arc;
use std::time::Duration;

use shroom_ai::{Message, Model};
use shroom_backend::agents::{DOCS, Spec, Status};
use shroom_backend::{Agent, Agents, CancellationToken, Update};

#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_on_the_subscription_answers_from_its_own_js_call() {
    let stub = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stub_agy.py");
    let dir = std::env::temp_dir().join(format!("shroom-agy-sub-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::os::unix::fs::symlink(&stub, dir.join("bin/agy")).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut joined = std::ffi::OsString::from(dir.join("bin"));
    joined.push(":");
    joined.push(path);
    // SAFETY: this test binary runs only this test.
    unsafe { std::env::set_var("PATH", joined) };

    // The parent (a fake provider) spawns a child on the subscription model
    // with a task the stub answers by calling js, then waits for its report.
    let url = common::serve(Arc::new(|body: &str| {
        if body.contains("GOT:") {
            common::text("parent done")
        } else if body.contains("SPAWNED:") {
            common::js("const r = await agents.wait('a1'); return 'GOT:' + r.status + '|' + r.report")
        } else {
            common::js("const s = await agents.spawn('use js to multiply six by seven', { model: 'google-sub/gemini-4-neon-high', title: 'Multiply' }); return 'SPAWNED:' + s")
        }
    }))
    .await;

    let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
    let agents = Arc::new(Agents::new(Some(dir.join("agents")), Some(events)));
    let spec = Spec {
        cwd: dir.clone(),
        effort: None,
        compactor: Arc::default(),
        summarizers: Vec::new(),
        model: "fake/fake".into(),
        resolve: Arc::new({
            let url = url.clone();
            move |key: &str| {
                if key == "google-sub/gemini-4-neon-high" {
                    Some((Model::agy("gemini-4-neon-high"), 0))
                } else {
                    Some((common::model(&url), 0))
                }
            }
        }),
        images: dir.join("images"),
    };
    let parent = Agent::new(common::model(&url)).host(agents.host("s1", spec), DOCS);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let mut messages = vec![Message::user("delegate it")];
    let run = parent
        .run(&mut messages, &tx, &CancellationToken::new())
        .await;
    let report = messages
        .iter()
        .filter(|m| m.role == shroom_ai::Role::Tool)
        .map(Message::text)
        .collect::<Vec<_>>()
        .join(" | ");
    let info = agents
        .list("s1")
        .into_iter()
        .find(|info| info.id == "a1")
        .map(|info| (info.status, info.report));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(run.is_ok(), "parent run failed: {:?}", run.err());
    let (status, child_report) = info.expect("the child exists");
    assert_eq!(status, Status::Idle, "the child finished: {report}");
    assert!(
        child_report.contains("42"),
        "the child's own js result is its answer: {child_report:?}"
    );
}

/// One subagent on the real Gemini subscription (spends model tokens; run
/// with --ignored). It answers with a word the task does not echo.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "spends model tokens on the real agy"]
async fn a_real_subagent_on_the_subscription_answers() {
    let dir = std::env::temp_dir().join(format!("shroom-agy-live-sub-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let key = std::env::var("SHROOM_LIVE_MODEL")
        .unwrap_or_else(|_| "google-sub/gemini-4-neon-low".to_string());
    let id = key.trim_start_matches("google-sub/").to_string();
    let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
    let agents = Arc::new(Agents::new(Some(dir.join("agents")), Some(events)));
    let spec = Spec {
        cwd: dir.clone(),
        effort: None,
        compactor: Arc::default(),
        summarizers: Vec::new(),
        model: key.clone(),
        resolve: Arc::new(move |wanted: &str| {
            wanted
                .starts_with("google-sub/")
                .then(|| (Model::agy(wanted.trim_start_matches("google-sub/")), 0))
        }),
        images: dir.join("images"),
    };
    let spawned = agents.spawn(
        "s1",
        "Answer with exactly: falcon",
        Some("Bird"),
        false,
        false,
        None,
        &spec,
    );
    let info = match spawned {
        Ok(info) => info,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&dir);
            panic!("spawn failed: {err} (model {id})");
        }
    };
    let done = agents.wait("s1", &info.id, Duration::from_secs(240)).await;
    let _ = std::fs::remove_dir_all(&dir);
    let info = done.expect("the subagent finished");
    println!("SUBAGENT {:?} {:?}", info.status, info.report);
    assert_eq!(info.status, Status::Idle, "report: {:?}", info.report);
    assert!(
        info.report.to_lowercase().contains("falcon"),
        "the subagent answered: {:?}",
        info.report
    );
}
