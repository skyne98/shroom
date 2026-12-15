//! A program calls what the app installed and nothing else: no `read`, no
//! `sh`, whatever the default set is.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use shroom_ai::{Content, Context, Cost, Event, EventStream, Message, Model, StopReason, Usage};
use shroom_backend::{Agent, CancellationToken, Provider};
use shroom_js::{Answered, Done, Env, Tools};

/// The app's only function: `echo(text)`.
struct Echo {
    calls: AtomicUsize,
    seen: Mutex<Vec<Value>>,
}

impl Tools for Echo {
    fn docs(&self) -> &str {
        "echo(text) -> the text back"
    }

    fn prelude(&self) -> &str {
        "globalThis.echo = __tool('echo');"
    }

    fn target(&self, _name: &str, args: &[Value]) -> String {
        args.first().map(Value::to_string).unwrap_or_default()
    }

    fn call<'a>(
        &'a self,
        _env: &'a Arc<Env>,
        _id: usize,
        _name: &'a str,
        args: Vec<Value>,
    ) -> Answered<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let value = args.first().cloned().unwrap_or(Value::Null);
        self.seen.lock().unwrap().push(value.clone());
        Box::pin(async move {
            let done: Done = Ok((value, "echoed".into()));
            (done, None)
        })
    }
}

/// Answers `code` calls in order, then a final text.
struct Scripted {
    code: Vec<&'static str>,
    calls: AtomicUsize,
}

fn tool_call(index: usize, code: &str) -> Event {
    let message = Message::assistant(vec![Content::ToolCall {
        id: format!("c{index}"),
        name: "js".into(),
        arguments: json!({ "title": "A program", "code": code }),
        thought_signatures: Vec::new(),
    }]);
    Event::Done {
        message,
        stop: StopReason::ToolUse,
        usage: Usage::default(),
        cost: Cost::default(),
    }
}

impl Provider for Scripted {
    fn stream(&self, _model: &Model, _context: &Context) -> EventStream {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        match self.code.get(n) {
            Some(code) => shroom_ai::faux(vec![tool_call(n, code)]),
            None => shroom_ai::faux(vec![Event::Done {
                message: Message::assistant(vec![Content::Text {
                    text: "done".into(),
                }]),
                stop: StopReason::EndTurn,
                usage: Usage::default(),
                cost: Cost::default(),
            }]),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_calls_the_apps_tools_and_no_others() {
    let echo = Arc::new(Echo {
        calls: AtomicUsize::new(0),
        seen: Mutex::new(Vec::new()),
    });
    let provider = Arc::new(Scripted {
        code: vec!["return echo('hi')", "return read('Cargo.toml')"],
        calls: AtomicUsize::new(0),
    });
    let agent = Agent::new(Model::compatible("http://127.0.0.1:9", "KEY", "fake"))
        .provider(provider)
        .tools(echo.clone());

    assert!(
        agent.system.contains("echo(text)"),
        "the prompt documents the app's tools: {}",
        agent.system
    );
    assert!(
        !agent.system.contains("read(path"),
        "and not the built-in ones"
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let mut messages = vec![Message::user("go")];
    agent
        .run(&mut messages, &tx, &CancellationToken::new())
        .await
        .expect("a run");

    assert_eq!(echo.calls.load(Ordering::SeqCst), 1);
    assert_eq!(echo.seen.lock().unwrap()[0], json!("hi"));
    let results: String = messages
        .iter()
        .filter(|message| message.role == shroom_ai::Role::Tool)
        .map(Message::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        results.contains("hi"),
        "the echo result reached the model: {results}"
    );
    assert!(
        results.contains("read is not defined"),
        "and read is not there: {results}"
    );
}

/// A program that `cd`s takes the run with it: the next program of the same
/// run starts in the new directory, and the app is told (so it can attach the
/// session there).
#[tokio::test(flavor = "multi_thread")]
async fn a_cd_moves_the_run_and_is_reported() {
    let dir = std::env::temp_dir().join(format!("shroom-cd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("here.txt"), "in sub").unwrap();
    std::fs::write(dir.join("outer.txt"), "outside").unwrap();
    let provider = Arc::new(Scripted {
        code: vec![
            "await cd('sub'); return 1",
            "return (await ls('.')).join(',') + '|' + (await sh('pwd')).out",
        ],
        calls: AtomicUsize::new(0),
    });
    let agent = Agent::new(Model::compatible("http://127.0.0.1:9", "KEY", "fake"))
        .provider(provider)
        .cwd(&dir);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let updates = tokio::spawn(async move {
        let mut moves = Vec::new();
        while let Some(update) = rx.recv().await {
            if let shroom_backend::Update::Cwd(path) = update {
                moves.push(path);
            }
        }
        moves
    });
    let mut messages = vec![Message::user("go")];
    agent
        .run(&mut messages, &tx, &CancellationToken::new())
        .await
        .expect("a run");
    drop(tx);
    let moves = updates.await.unwrap();
    let real = std::fs::canonicalize(&sub).unwrap();
    assert_eq!(moves.as_slice(), [real.clone()], "the app is told once");
    assert_eq!(*agent.cwd.lock().unwrap(), real, "the run moved");
    let results: String = messages
        .iter()
        .filter(|message| message.role == shroom_ai::Role::Tool)
        .map(Message::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        results.contains("here.txt") && !results.contains("outer.txt"),
        "the second program ran in the new directory: {results}"
    );
    assert!(
        results.contains(&real.display().to_string()),
        "and so did its shell: {results}"
    );
    let _ = std::fs::remove_dir_all(dir);
}
