//! Live checks that signed thinking survives everything a session does to it:
//! tool calls, a second prompt, a save and reload, a forced compaction, a
//! change of effort, and reasoning left over from another provider.
//!
//!   SHROOM_LIVE_MODEL=anthropic/claude-haiku-5-5 cargo run -p shroom-backend --example thinking

use shroom_ai::{Content, Effort, Message};
use shroom_backend::{Agent, CancellationToken, Compactor, Summarizer, Update};
use std::sync::Arc;

fn signed(messages: &[Message]) -> usize {
    messages
        .iter()
        .flat_map(|m| &m.content)
        .filter(|c| {
            matches!(
                c,
                Content::Thinking {
                    signature: Some(_),
                    ..
                }
            )
        })
        .count()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = shroom_backend::Files::default_dir();
    shroom_ai::claude::set_store(dir.join("claude.json"));
    let catalog = shroom_ai::catalog::Catalog::load(&dir.join("models.json"))
        .unwrap_or_default()
        .with_local(&dir.join("providers.json"));
    let key = std::env::var("SHROOM_LIVE_MODEL").unwrap_or("anthropic/claude-haiku-5-5".into());
    let model = catalog.find(&key).and_then(|m| m.model()).expect("model");
    let work = std::env::temp_dir().join("shroom-thinking-live");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    std::fs::write(work.join("a.txt"), "alpha\n")?;
    std::fs::write(work.join("b.txt"), "beta\n")?;
    let summarizer = Summarizer {
        name: key.clone(),
        model: model.clone(),
        window: 200_000,
    };
    let agent = |effort| {
        Agent::new(model.clone()).cwd(&work).effort(effort).context(
            &key,
            200_000,
            vec![summarizer.clone()],
            Arc::new(Compactor::default()),
        )
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let cancel = CancellationToken::new();
    let mut messages = Vec::new();
    let step = |name: &str, ok: bool, detail: String| {
        println!("{} {name}: {detail}", if ok { "✓" } else { "✗" });
        ok
    };
    let mut all = true;

    // 1. Several tool rounds in one turn.
    // A long first prompt, so a forced compaction has real room to work.
    let pasted: String = (0..4_000)
        .map(|i| format!("{i:05} build step finished in {}ms\n", i % 97))
        .collect();
    messages.push(Message::user(format!(
        "Here is a build log for later:\n{pasted}\nFirst read a.txt. Then, in a separate later step, read b.txt. Then write c.txt containing the two words joined by a space, and say what you wrote."
    )));
    let run = agent(Some(Effort::High))
        .run(&mut messages, &tx, &cancel)
        .await;
    let n = signed(&messages);
    all &= step(
        "tool rounds",
        run.is_ok()
            && std::fs::read_to_string(work.join("c.txt")).is_ok_and(|t| t.contains("alpha")),
        format!(
            "{} · {n} signed thinking blocks · turns {:?}",
            run.as_ref()
                .map(|r| r.message.text())
                .unwrap_or_else(|e| e.message.clone())
                .chars()
                .take(80)
                .collect::<String>(),
            run.as_ref().map(|r| r.turns).ok()
        ),
    );

    // 2. A second prompt: every earlier block goes back.
    messages.push(Message::user(
        "What were the two words, and which file had which? Check b.txt again with a tool first.",
    ));
    let run = agent(Some(Effort::High))
        .run(&mut messages, &tx, &cancel)
        .await;
    all &= step(
        "second prompt",
        run.is_ok(),
        run.as_ref()
            .map(|r| r.message.text())
            .unwrap_or_else(|e| e.message.clone())
            .chars()
            .take(100)
            .collect(),
    );

    // 3. Saved and loaded, as a session is.
    let saved = serde_json::to_string(&messages)?;
    let mut messages: Vec<Message> = serde_json::from_str(&saved)?;
    all &= step(
        "reload",
        signed(&messages) == n.max(signed(&messages)),
        format!("{} signed after reload", signed(&messages)),
    );
    messages.push(Message::user(
        "Read a.txt once more and tell me its first letter.",
    ));
    let run = agent(Some(Effort::High))
        .run(&mut messages, &tx, &cancel)
        .await;
    all &= step(
        "after reload",
        run.is_ok(),
        run.as_ref()
            .map(|r| r.message.text())
            .unwrap_or_else(|e| e.message.clone())
            .chars()
            .take(100)
            .collect(),
    );

    // 4. Other effort levels, the same history.
    for effort in [Effort::Low, Effort::Medium] {
        messages.push(Message::user("Read b.txt and give me its last letter."));
        let run = agent(Some(effort)).run(&mut messages, &tx, &cancel).await;
        all &= step(
            &format!("effort {effort:?}"),
            run.is_ok(),
            run.as_ref()
                .map(|r| r.message.text())
                .unwrap_or_else(|e| e.message.clone())
                .chars()
                .take(100)
                .collect(),
        );
    }

    // 5. Reasoning from another provider, unsigned: it must be left out.
    messages.push(Message::user("Say ok."));
    messages.push(Message::assistant(vec![
        Content::Thinking {
            text: "DeepSeek's private reasoning".into(),
            signature: None,
        },
        Content::Text { text: "ok".into() },
    ]));
    messages.push(Message::user("Read a.txt and say its word."));
    let run = agent(Some(Effort::High))
        .run(&mut messages, &tx, &cancel)
        .await;
    all &= step(
        "unsigned leftovers",
        run.is_ok(),
        run.as_ref()
            .map(|r| r.message.text())
            .unwrap_or_else(|e| e.message.clone())
            .chars()
            .take(100)
            .collect(),
    );

    // 6. A forced compaction, then more work on top of it.
    let before = signed(&messages);
    let outcome = agent(Some(Effort::High)).compact(&mut messages).await;
    all &= step(
        "compact",
        !outcome.by.is_empty(),
        format!(
            "{} → {} tokens by {} · signed {before} → {}",
            outcome.before,
            outcome.after,
            outcome.by,
            signed(&messages)
        ),
    );
    let summary = messages[0].text();
    if std::env::var_os("SHOW_SUMMARY").is_some() {
        let _ = std::fs::write(std::env::temp_dir().join("shroom-summary.txt"), &summary);
    }
    all &= step(
        "summary has a plan",
        summary.to_lowercase().contains("next"),
        summary
            .lines()
            .filter(|l| l.starts_with('#') || l.starts_with("- **") || l.starts_with("**"))
            .take(8)
            .collect::<Vec<_>>()
            .join(" | "),
    );
    messages.push(Message::user(
        "Read b.txt and write d.txt with its word uppercased.",
    ));
    let run = agent(Some(Effort::High))
        .run(&mut messages, &tx, &cancel)
        .await;
    all &= step(
        "after compaction",
        run.is_ok()
            && std::fs::read_to_string(work.join("d.txt")).is_ok_and(|t| t.contains("BETA")),
        run.as_ref()
            .map(|r| r.message.text())
            .unwrap_or_else(|e| e.message.clone())
            .chars()
            .take(100)
            .collect(),
    );
    println!("{}", if all { "ALL OK" } else { "SOME FAILED" });
    Ok(())
}
