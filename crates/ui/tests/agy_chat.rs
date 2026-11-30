//! One whole turn through the chat's own path: the settings choose a Gemini
//! subscription model, the worker opens an agy lane, agy calls js over MCP,
//! and the answer reaches the transcript. The stub agy stands in (no tokens).

use std::time::{Duration, Instant};

use shroom_ui::chat::{Chat, Key, Mods};

#[test]
fn a_subscription_turn_reaches_the_transcript() {
    let root = std::env::temp_dir().join(format!("shroom-agy-chat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stub =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../backend/tests/stub_agy.py");
    std::os::unix::fs::symlink(&stub, bin.join("agy")).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut joined = std::ffi::OsString::from(&bin);
    joined.push(":");
    joined.push(path);
    // SAFETY: this test binary runs only this test.
    unsafe { std::env::set_var("PATH", joined) };
    let log = root.join("stub.log");
    unsafe { std::env::set_var("SHROOM_STUB_LOG", &log) };

    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("settings.json"),
        r#"{"model":"google-sub/gemini-4-neon-high"}"#,
    )
    .unwrap();
    let mut chat = Chat::open_in(data);

    chat.paste("use js to multiply six by seven");
    chat.key(Key::Enter, Mods::default());

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut seen = String::new();
    while Instant::now() < deadline {
        chat.poll();
        let frame = chat.frame(120, 50);
        seen = frame
            .rows
            .iter()
            .map(|row| row.iter().map(|run| run.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        if seen.contains("stub answer 42") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        seen.contains("stub answer 42"),
        "the answer is in the transcript: {seen}\nlog {log_text}"
    );
    assert!(
        log_text.contains("js result 42"),
        "agy's js call ran over MCP: {log_text}"
    );
}

/// One turn against the real agy (spends model tokens; run with --ignored):
/// the same chat path as the stub test, no stub on PATH.
#[test]
#[ignore = "spends model tokens on the real agy"]
fn a_real_subscription_turn_reaches_the_transcript() {
    let root = std::env::temp_dir().join(format!("shroom-agy-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let model = std::env::var("SHROOM_LIVE_MODEL")
        .unwrap_or_else(|_| "google-sub/gemini-4-neon-low".to_string());
    std::fs::write(
        data.join("settings.json"),
        format!(r#"{{"model":"{model}"}}"#),
    )
    .unwrap();
    let mut chat = Chat::open_in(data);
    // The answer must be a word the prompt does not echo in an answer row.
    chat.paste("Reply with exactly: kestrel");
    chat.key(Key::Enter, Mods::default());
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut seen = String::new();
    let mut answered = false;
    while Instant::now() < deadline {
        chat.poll();
        let frame = chat.frame(120, 50);
        let rows: Vec<String> = frame
            .rows
            .iter()
            .map(|row| row.iter().map(|run| run.text.as_str()).collect::<String>())
            .collect();
        seen = rows.join("\n");
        // An answer row is the word alone, after any marker glyph. The
        // prompt row starts with ">", and the status bar with a key hint.
        answered = rows.iter().any(|row| {
            let text = row.trim_start_matches(|c: char| !c.is_alphanumeric());
            text.to_lowercase().starts_with("kestrel")
        });
        let thinking = seen.contains("Thinking…");
        if answered && !thinking {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let _ = std::fs::remove_dir_all(&root);
    println!("MODEL {model}\nTRANSCRIPT\n{seen}");
    assert!(answered, "the live answer is in the transcript");
}
