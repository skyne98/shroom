//! Frame + send latency: cargo run -q --release -p shroom-ui --example frame-bench
use std::time::{Duration, Instant};

use shroom_ui::chat::{Chat, Key, Mods};

const NONE: Mods = Mods {
    ctrl: false,
    alt: false,
    shift: false,
};

fn typed(chat: &mut Chat, text: &str) {
    for c in text.chars() {
        chat.key(Key::Char(c), NONE);
    }
}

fn bench(label: &str, n: usize, mut f: impl FnMut()) {
    for _ in 0..3 {
        f();
    }
    let start = Instant::now();
    for _ in 0..n {
        f();
    }
    let per = start.elapsed().as_secs_f64() / n as f64 * 1e6;
    println!("{label:<44} {per:9.1} us");
}

fn main() {
    let turns: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(5000);
    let with_code = std::env::args().nth(2).map_or(true, |a| a != "nocode");
    let dir = std::env::temp_dir().join(format!("shroom-frame-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut chat = Chat::open_in(dir.clone());
    let mut body = String::new();
    for i in 0..turns {
        body.push_str(&format!("# Turn {i}\n\n"));
        body.push_str("Some **bold** prose with a [link](https://example.com) and inline code words here.\n\n");
        body.push_str("- first item\n- second item\n\n");
        if with_code {
            body.push_str("```rust\nfn f() -> u32 { 42 }\n```\n\n");
        } else {
            body.push_str("plain text\n\n");
        }
    }
    let t0 = Instant::now();
    chat.paste(&body);
    eprintln!("paste {turns} turns: {:?}", t0.elapsed());
    chat.key(Key::Enter, NONE);
    // also: a realistic multi-turn body (alternating prompt/answer groups)
    if std::env::args().nth(3).is_some() {
        let chat2_dir = dir.join("multi");
        std::fs::create_dir_all(&chat2_dir).unwrap();
        let mut chat2 = Chat::open_in(chat2_dir.clone());
        let mut msgs = String::new();
        for i in 0..turns {
            msgs.push_str(&shroom_ui::user_turn(&format!("question {i}")));
            msgs.push_str(&format!(
                "answer {i} with **bold** text and a result.\n\n```rust\nfn g{i}() {{ {i} }}\n```\n"
            ));
        }
        chat2.paste(&msgs);
        chat2.key(Key::Enter, NONE);
        for _ in 0..20 {
            chat2.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
        let t0 = Instant::now();
        chat2.frame(120, 40);
        eprintln!("multi-turn cold layout: {:?}", t0.elapsed());
        let t0 = Instant::now();
        chat2.frame(120, 40);
        eprintln!("multi-turn steady frame: {:?}", t0.elapsed());
    }
    for _ in 0..50 {
        chat.poll();
        std::thread::sleep(Duration::from_millis(10));
    }
    let t0 = Instant::now();
    chat.frame(120, 40);
    eprintln!("cold layout: {:?}", t0.elapsed());
    bench("steady frame (cached layout)", 60, || {
        std::hint::black_box(chat.frame(120, 40));
    });
    bench("frame pair resize 120<->121", 30, || {
        std::hint::black_box(chat.frame(121, 40));
        std::hint::black_box(chat.frame(120, 40));
    });
    for trial in 0..5 {
        typed(&mut chat, "hello there");
        let start = Instant::now();
        chat.key(Key::Enter, NONE);
        let after_key = start.elapsed();
        let frame = chat.frame(120, 40);
        let total = start.elapsed();
        println!(
            "send trial {trial}: key={:.1} us frame={:.1} us total={:.1} us rows={}",
            after_key.as_secs_f64() * 1e6,
            (total - after_key).as_secs_f64() * 1e6,
            total.as_secs_f64() * 1e6,
            frame.rows.len()
        );
        for _ in 0..30 {
            chat.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    bench("one keystroke char+bksp (no frame)", 200, || {
        chat.key(Key::Char('x'), NONE);
        chat.key(Key::Backspace, NONE);
    });
    bench("unhover + frame", 60, || {
        chat.unhover();
        std::hint::black_box(chat.frame(120, 40));
    });
    for trial in 0..3 {
        typed(&mut chat, &format!("append probe {trial}"));
        chat.key(Key::Enter, NONE);
        chat.poll();
        let start = Instant::now();
        let f = chat.frame(120, 40);
        println!(
            "append trial {trial}: first frame {:.1} us rows={}",
            start.elapsed().as_secs_f64() * 1e6,
            f.rows.len()
        );
        for _ in 0..20 {
            chat.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
