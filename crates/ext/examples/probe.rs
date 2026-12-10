//! Drives a directory's plugins through every hook from a script, the way
//! the app does, so a plugin can be tested end to end without the app:
//!
//!     cargo run -p shroom-ext --example probe -- <dir> <script>
//!
//! The script has one step per line (# comments):
//!
//!     functions                      the functions and docs the plugins add
//!     call <session> <name> <json>   the model calls one (json: the args array)
//!     command <session> <name> <args...>
//!     panel <session>
//!     remind <session>
//!     settled <session> <json>       extra ctx fields, e.g. {"outcome":"done"}
//!     state                          what each plugin would hand on
//!     reload                         a new instance starts from that state

use std::path::PathBuf;

use shroom_core::Hooks;
use shroom_ext::Ext;

fn ctx(session: &str, extra: &str) -> String {
    let extra = extra.trim();
    let extra = extra
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or("")
        .trim();
    let sep = if extra.is_empty() { "" } else { "," };
    format!("{{\"session\":\"{session}\",\"now\":1700000000000{sep}{extra}}}")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("a plugin directory"));
    let script = std::fs::read_to_string(args.next().expect("a script")).expect("the script");
    let mut ext = Ext::load_dir(&dir);
    println!("{} plugin(s)", ext.len());
    for line in script.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        println!("\n> {line}");
        let mut words = line.splitn(4, ' ');
        let step = words.next().unwrap_or_default();
        let a = words.next().unwrap_or_default();
        let b = words.next().unwrap_or_default();
        let c = words.next().unwrap_or_default();
        match step {
            "functions" => {
                for functions in ext.functions() {
                    println!("{:?}\n{}", functions.names, functions.docs);
                }
            }
            "call" => match ext.call_function(b, c, &ctx(a, "")) {
                Ok(reply) => println!("{}", String::from_utf8_lossy(&reply)),
                Err(err) => println!("ERR {err}"),
            },
            "command" => {
                let rest = [c].join(" ");
                match ext.command_in(b, &rest, &ctx(a, "")) {
                    Some(dialog) => {
                        println!("[{}]", dialog.title);
                        for line in &dialog.lines {
                            println!("  {line}");
                        }
                        if let Some(next) = dialog.send {
                            println!("SEND note={:?}\n{}", next.note, next.prompt);
                        }
                    }
                    None => println!("(nothing)"),
                }
            }
            "panel" => {
                for (line, opens) in ext.panel(&ctx(a, "")) {
                    match opens {
                        Some(name) => println!("| {line}  (click: /{name})"),
                        None => println!("| {line}"),
                    }
                }
            }
            "remind" => {
                for text in ext.remind(&ctx(a, "")) {
                    println!("{text}");
                }
            }
            "settled" => {
                let rest = [b, c].join(" ");
                match ext.settled(&ctx(a, &rest)) {
                    Some(next) => println!("CONTINUE note={:?}\n{}", next.note, next.prompt),
                    None => println!("(settles)"),
                }
            }
            "state" => {
                ext.save();
                for entry in std::fs::read_dir(dir.join("state"))
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
                    println!(
                        "{}: {} bytes",
                        entry.file_name().to_string_lossy(),
                        text.len()
                    );
                }
            }
            "reload" => {
                ext.flush();
                drop(ext);
                ext = Ext::load_dir(&dir);
                println!("reloaded: {} plugin(s)", ext.len());
            }
            other => println!("unknown step {other}"),
        }
    }
}
