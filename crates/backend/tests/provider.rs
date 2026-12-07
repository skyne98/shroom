//! An app that is not shroom brings its own transport: the run loop, the
//! tools and compaction above it are the same, and nothing reaches the
//! network.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use shroom_ai::{Content, Context, Cost, Event, EventStream, Message, Model, StopReason, Usage};
use shroom_backend::{Agent, CancellationToken, Provider, Update};

struct Scripted {
    calls: AtomicUsize,
    answer: &'static str,
}

impl Provider for Scripted {
    fn stream(&self, _model: &Model, _context: &Context) -> EventStream {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = self.answer;
        shroom_ai::faux(vec![
            Event::TextDelta {
                index: 0,
                delta: answer.into(),
            },
            Event::Done {
                message: Message::assistant(vec![Content::Text {
                    text: answer.into(),
                }]),
                stop: StopReason::EndTurn,
                usage: Usage::default(),
                cost: Cost::default(),
            },
        ])
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_streams_from_the_apps_own_transport() {
    let provider = Arc::new(Scripted {
        calls: AtomicUsize::new(0),
        answer: "from the app",
    });
    let agent = Agent::new(Model::compatible("http://127.0.0.1:9", "KEY", "fake"))
        .provider(provider.clone());

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let streamed = tokio::spawn(async move {
        let mut text = String::new();
        while let Some(update) = rx.recv().await {
            if let Update::Text(delta) = update {
                text.push_str(&delta);
            }
        }
        text
    });

    let mut messages = vec![Message::user("hi")];
    let run = agent
        .run(&mut messages, &tx, &CancellationToken::new())
        .await
        .expect("a run");
    drop(tx);

    assert_eq!(run.message.text(), "from the app");
    assert_eq!(run.stop, StopReason::EndTurn);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(streamed.await.unwrap(), "from the app");
}
