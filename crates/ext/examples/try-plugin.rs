//! Runs the plugins in a directory through the hooks, so one can be tried
//! without starting the app:
//!
//!     cargo run -p shroom-ext --example try-plugin -- ~/.local/share/shroom/extensions
//!
//! Prints what came back from a view and from an action, how long a frame
//! costs with a long transcript, then writes the state down as quitting does.
//! Run it again after a rebuild: a plugin that migrates its state shows the
//! older one in its counters.

use std::path::PathBuf;
use std::time::Instant;

use shroom_core::{Action, Hooks, View};

fn main() {
    let dir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let data = std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    let home = std::env::var_os("HOME").expect("HOME");
                    PathBuf::from(home).join(".local/share")
                });
            data.join("shroom/extensions")
        });
    let mut ext = shroom_ext::Ext::load_dir(&dir);
    println!("{} plugin(s) in {}", ext.len(), dir.display());

    let mut view = View {
        title: "demo".into(),
        transcript: vec!["a line of chat".into()].into(),
        ..View::default()
    };
    for n in 1..=3 {
        ext.view(&mut view);
        let last = view.transcript.last().cloned().unwrap_or_default();
        println!("view {n}: {last}");
    }
    match ext.action(Action::New) {
        Some(action) => println!("action -> {action:?}"),
        None => println!("action dropped by a plugin"),
    }

    // A session someone has been talking in for a while: what a frame costs
    // when the plugin has to rewrite the whole view.
    let mut long = View {
        transcript: (0..2000)
            .map(|n| format!("line {n} of a long session"))
            .collect::<Vec<_>>()
            .into(),
        ..View::default()
    };
    let bytes = sonic_rs::to_vec(&long).map(|json| json.len()).unwrap_or(0);
    let start = Instant::now();
    for _ in 0..10 {
        ext.view(&mut long);
    }
    let frame = start.elapsed() / 10;
    println!("{bytes} bytes of transcript: {frame:?} a frame");

    // What the plugins add to the menu, and what the first one puts on
    // screen when it runs.
    let commands = ext.commands();
    for command in &commands {
        println!("command /{}: {}", command.name, command.about);
    }
    if let Some(command) = commands.first() {
        match ext.command(&command.name, "") {
            Some(dialog) => {
                println!("{}:", dialog.title);
                for line in &dialog.lines {
                    println!("  {line}");
                }
            }
            None => println!("/{}: nothing to show", command.name),
        }
    }

    ext.flush();
    println!("state written under {}", dir.join("state").display());
}
