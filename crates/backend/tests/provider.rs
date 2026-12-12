//! An app that is not shroom brings its own transport: the run loop, the
//! tools and compaction above it are the same, and nothing reaches the
//! network.

use std::time::Duration;

use futures_util::StreamExt;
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

/// A first byte slower than the stall wait stalls the attempt, and the
/// retry (with a longer wait) lands it: the turn must not die at the
/// first wall.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_byte_past_the_stall_wait_succeeds_on_the_retry() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            // SAFETY: nothing else in this binary reads the variable.
            unsafe { std::env::remove_var("SHROOM_IDLE_SECS") };
        }
    }
    unsafe { std::env::set_var("SHROOM_IDLE_SECS", "1") };
    let _reset = Reset;

    struct SlowFirst {
        calls: AtomicUsize,
    }
    impl Provider for SlowFirst {
        fn stream(&self, _model: &Model, _context: &Context) -> EventStream {
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            let delay = if first {
                Duration::from_millis(1600)
            } else {
                Duration::from_millis(10)
            };
            let text = Event::TextDelta {
                index: 0,
                delta: "slow".into(),
            };
            let done = Event::Done {
                message: Message::assistant(vec![Content::Text {
                    text: "slow".into(),
                }]),
                stop: StopReason::EndTurn,
                usage: Usage::default(),
                cost: Cost::default(),
            };
            Box::pin(
                futures_util::stream::once(async move {
                    tokio::time::sleep(delay).await;
                    Ok(text)
                })
                .chain(futures_util::stream::iter(vec![Ok(done)])),
            )
        }
    }

    let provider = Arc::new(SlowFirst {
        calls: AtomicUsize::new(0),
    });
    let agent = Agent::new(Model::compatible("http://127.0.0.1:9", "KEY", "fake"))
        .provider(provider.clone());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    let mut messages = vec![Message::user("hi")];
    let run = agent
        .run(&mut messages, &tx, &CancellationToken::new())
        .await
        .expect("the slow first byte is waited out on the retry");
    assert_eq!(run.message.text(), "slow");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    let mut retries = Vec::new();
    while let Ok(update) = rx.try_recv() {
        if let Update::Retry {
            attempt,
            max,
            reason,
            ..
        } = update
        {
            retries.push((attempt, max, reason));
        }
    }
    assert_eq!(retries.len(), 1, "{retries:?}");
    assert_eq!(retries[0].0, 2);
    assert!(retries[0].2.contains("silent"), "{retries:?}");
}
