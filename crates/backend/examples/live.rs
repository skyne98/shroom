//! One live run against a real provider, printing thinking, text and tool calls.
//!
//!   DEEPSEEK_API_KEY=... cargo run -p shroom-backend --example live -- "your question" [effort]
//!   SHROOM_LIVE_MODEL=anthropic/claude-haiku-4-5 ... (any provider/model the app lists)

use shroom_ai::{Effort, Message, Model};
use shroom_backend::{Agent, Update};
use std::io::Write;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let question = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "Say hi in three words.".into());
    let effort = std::env::args()
        .nth(2)
        .and_then(|text| Effort::parse(&text));
    // Any model the app lists (models.dev cache plus providers.json).
    let dir = shroom_backend::Files::default_dir();
    // The Claude subscription login, as the app uses it.
    shroom_ai::claude::set_store(dir.join("claude.json"));
    let catalog = shroom_ai::catalog::Catalog::load(&dir.join("models.json"))
        .unwrap_or_default()
        .with_local(&dir.join("providers.json"));
    let model = std::env::var("SHROOM_LIVE_MODEL")
        .ok()
        .and_then(|key| catalog.find(&key)?.model())
        .unwrap_or_else(|| Model::deepseek("deepseek-flash"));
    // SHROOM_LIVE_WINDOW=40000: a small window, to exercise dropping old
    // results and compaction in the middle of a turn.
    let window: u64 = std::env::var("SHROOM_LIVE_WINDOW")
        .ok()
        .and_then(|w| w.parse().ok())
        .unwrap_or(0);
    let key = std::env::var("SHROOM_LIVE_MODEL").unwrap_or_default();
    let summarizer = shroom_backend::Summarizer {
        name: key.clone(),
        model: model.clone(),
        window: 200_000,
    };
    let agent = Agent::new(model).effort(effort).context(
        key,
        window,
        vec![summarizer],
        std::sync::Arc::default(),
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let printer = tokio::spawn(async move {
        let mut thinking = false;
        while let Some(update) = rx.recv().await {
            match update {
                Update::Thinking(delta) => {
                    if !thinking {
                        print!("\x1b[2m✻ ");
                        thinking = true;
                    }
                    print!("{delta}");
                }
                Update::Text(delta) => {
                    if thinking {
                        print!("\x1b[0m\n");
                        thinking = false;
                    }
                    print!("{delta}");
                }
                Update::Program { title } => println!("\n▸ js  {title}"),
                Update::CallProgress(tail) => {
                    println!("  progress: {}", tail.lines().last().unwrap_or_default())
                }
                Update::Call(call) if call.running => {}
                Update::Call(call) => println!(
                    "  {} {:<5} {}  {}",
                    if call.ok { "✓" } else { "✗" },
                    call.verb,
                    call.target,
                    call.info
                ),
                Update::ProgramDone { calls, secs, error } => {
                    println!(
                        "  └ {calls} calls · {secs:.1}s{}",
                        error.map(|e| format!(" · {e}")).unwrap_or_default()
                    )
                }
                Update::Retry {
                    attempt,
                    max,
                    secs,
                    reason,
                } => {
                    println!("\n↻ {reason} · retry {attempt}/{max} in {secs:.0}s")
                }
                Update::Nudge(programs) => {
                    println!("\n☞ {programs} programs without a change: reminded to write")
                }
                Update::Shed { calls, freed } => {
                    println!("\n⌫ dropped {calls} old tool results · {freed} tokens freed")
                }
                Update::Compacted { before, after, by } => {
                    println!("\n⟲ compacted {before} → {after} tokens · {by}")
                }
                Update::Steered(text) => println!("\n❯ {text}"),
                Update::Cwd(path) => println!("\n☞ working in {}", path.display()),
                Update::Job(text) => println!("\n◆ {text}"),
                Update::Shown(images) => {
                    for image in images {
                        println!("  ▣ {}", image.label(0));
                    }
                }
                Update::Usage(_)
                | Update::Checkpoint(_)
                | Update::Attempt
                | Update::Compacting
                | Update::Drafting { .. } => {}
            }
            let _ = std::io::stdout().flush();
        }
    });

    let mut messages = vec![Message::user(question)];
    let run = agent.run(&mut messages, &tx, &Default::default()).await?;
    drop(tx);
    printer.await?;
    let kinds: Vec<&str> = run
        .message
        .content
        .iter()
        .map(|content| match content {
            shroom_ai::Content::Text { .. } => "text",
            shroom_ai::Content::Thinking {
                signature: Some(_), ..
            } => "thinking(signed)",
            shroom_ai::Content::Thinking { .. } => "thinking",
            shroom_ai::Content::ToolCall { .. } => "tool_call",
            shroom_ai::Content::Image(_) => "image",
            shroom_ai::Content::ReasoningDetail { .. } => "reasoning_detail",
        })
        .collect();
    println!(
        "\x1b[0m\n---\nstop={:?} turns={} usage={:?}\ncontent: {}",
        run.stop,
        run.turns,
        run.usage,
        kinds.join(", ")
    );
    Ok(())
}
