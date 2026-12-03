//! Calls one hook of one plugin and prints the reply (or the error):
//!
//!     cargo run -p shroom-ext --example call-hook -- plugin.wasm shroom_commands '{}'

use extism::{Function, Manifest, Plugin, Wasm};

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(path), Some(hook)) = (args.next(), args.next()) else {
        eprintln!("usage: call-hook <plugin.wasm> <hook> [input]");
        std::process::exit(2);
    };
    let input = args.next().unwrap_or_default();
    let manifest = Manifest::new([Wasm::file(&path)]);
    let mut plugin = match Plugin::new(manifest, Vec::<Function>::new(), true) {
        Ok(plugin) => plugin,
        Err(err) => {
            eprintln!("load: {err:#}");
            std::process::exit(1);
        }
    };
    match plugin.call::<&str, Vec<u8>>(&hook, &input) {
        Ok(reply) => println!("{}", String::from_utf8_lossy(&reply)),
        Err(err) => {
            eprintln!("{hook}: {err:#}");
            std::process::exit(1);
        }
    }
}
