//! The turn cap is the subagent's: the main agent works until it answers, a
//! capped run stops with a message the user can continue from.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use shroom_ai::{Kind, Message, Role};
use shroom_backend::{Agent, CancellationToken, Update};

/// Answers `rounds` tool calls, then a final answer; counts model requests.
async fn fake(rounds: usize) -> (String, Arc<AtomicUsize>) {
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    let url = common::serve(Arc::new(move |_body: &str| {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        if n < rounds {
            common::js("return 1")
        } else {
            common::text("done")
        }
    }))
    .await;
    (url, seen)
}

fn channel() -> tokio::sync::mpsc::UnboundedSender<Update> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    tx
}

#[tokio::test(flavor = "multi_thread")]
async fn the_main_agent_is_not_capped() {
    // More rounds than the old 24: it keeps going until it answers.
    let (url, seen) = fake(30).await;
    let agent = Agent::new(common::model(&url));
    let mut messages = vec![Message::user("go")];
    let run = agent
        .run(&mut messages, &channel(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(run.turns, 31);
    assert_eq!(run.message.text(), "done");
    assert_eq!(seen.load(Ordering::SeqCst), 31);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cap_stops_the_run_with_history_intact() {
    let (url, _) = fake(10).await;
    let mut agent = Agent::new(common::model(&url));
    agent.max_turns = Some(2);
    let mut messages = vec![Message::user("go")];
    let error = agent
        .run(&mut messages, &channel(), &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind, Kind::Other);
    assert!(
        error.message.contains("stopped after 2 tool rounds"),
        "{}",
        error.message
    );
    // Every call the model made was answered, so a continue is valid.
    let answered = messages.iter().filter(|m| m.role == Role::Tool).count();
    let calls: usize = messages.iter().map(|m| m.tool_calls().count()).sum();
    assert_eq!(answered, calls);
    assert_eq!(answered, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_read_only_streak_gets_one_reminder() {
    let (url, _) = fake(20).await;
    let agent = Agent::new(common::model(&url));
    let mut messages = vec![Message::user("go")];
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    agent
        .run(&mut messages, &tx, &CancellationToken::new())
        .await
        .unwrap();
    drop(tx);
    let mut nudges = 0;
    while let Some(update) = rx.recv().await {
        if matches!(update, Update::Nudge(_)) {
            nudges += 1;
        }
    }
    assert_eq!(nudges, 1, "once per streak, not every program after it");
    let reminded: Vec<usize> = messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .enumerate()
        .filter(|(_, m)| m.text().contains("changed no file"))
        .map(|(i, _)| i + 1)
        .collect();
    assert_eq!(reminded, vec![shroom_backend::IDLE_PROGRAMS]);
}

#[tokio::test(flavor = "multi_thread")]
async fn writing_a_file_resets_the_streak() {
    let dir = std::env::temp_dir().join(format!("shroom-nudge-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    // Every tenth program writes a file: the streak never reaches the cap.
    let url = common::serve(Arc::new(move |_body: &str| {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        if n >= 30 {
            common::text("done")
        } else if n % 10 == 9 {
            common::js(&format!("await write('n{n}.txt', 'x'); return 1"))
        } else {
            common::js("return 1")
        }
    }))
    .await;
    let agent = Agent::new(common::model(&url)).cwd(&dir);
    let mut messages = vec![Message::user("go")];
    agent
        .run(&mut messages, &channel(), &CancellationToken::new())
        .await
        .unwrap();
    assert!(
        !messages
            .iter()
            .any(|m| m.text().contains("changed no file")),
        "writes keep the streak short"
    );
    assert!(dir.join("n9.txt").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_model_call_knows_the_current_time() {
    let bodies: Arc<Mutex<Vec<String>>> = Arc::default();
    let recorded = bodies.clone();
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    let url = common::serve(Arc::new(move |body: &str| {
        recorded.lock().unwrap().push(body.to_string());
        let n = counter.fetch_add(1, Ordering::SeqCst);
        if n < 3 {
            common::js("return 1")
        } else {
            common::text("done")
        }
    }))
    .await;
    let agent = Agent::new(common::model(&url));
    let mut messages = vec![Message::user("go")];
    agent
        .run(&mut messages, &channel(), &CancellationToken::new())
        .await
        .unwrap();
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 4, "three tool rounds and the final answer");
    for body in bodies.iter() {
        assert!(
            body.contains("Current time:"),
            "unstamped request: {body:.200}"
        );
        assert!(
            body.contains(&format!("{}", chrono::Local::now().format("%Y-%m-%d"))),
            "today missing from request"
        );
    }
    // The stamp is outgoing-only: the stored history never carries it.
    assert!(
        !messages.iter().any(|m| m.text().contains("Current time:")),
        "history was rewritten with a stamp"
    );
}
