//! The fast tools shroom ships with.
//!
//! The package puts them on PATH (see `nix/package.nix`), and `shroom <name>`
//! runs one from this same table, so a model can call them without knowing
//! where they live. The table is what `shroom tools` prints, and the `sh` tool
//! description points at the ones worth preferring.

use std::ffi::OsString;
use std::process::{Command, Stdio};

/// One tool the package ships: the name to call it by, the binary behind it,
/// and what it is for.
pub struct Tool {
    /// What `shroom <name>` answers to.
    pub name: &'static str,
    /// The executable, as it is called on PATH.
    pub binary: &'static str,
    /// Arguments that turn the binary into the tool (a cargo subcommand).
    pub prefix: &'static [&'static str],
    /// One line for `shroom tools`.
    pub summary: &'static str,
}

/// What ships, ordered roughly by how often a model reaches for one.
pub const TOOLS: &[Tool] = &[
    Tool {
        name: "rg",
        binary: "rg",
        prefix: &[],
        summary: "search files: grep, but faster, and skips target/",
    },
    Tool {
        name: "fd",
        binary: "fd",
        prefix: &[],
        summary: "find files: find, but faster",
    },
    Tool {
        name: "ast-grep",
        binary: "ast-grep",
        prefix: &[],
        summary: "structural search and rewrite of code",
    },
    Tool {
        name: "fselect",
        binary: "fselect",
        prefix: &[],
        summary: "find files with SQL syntax",
    },
    Tool {
        name: "tokei",
        binary: "tokei",
        prefix: &[],
        summary: "lines of code by language",
    },
    Tool {
        name: "typos",
        binary: "typos",
        prefix: &[],
        summary: "spelling mistakes in the tree",
    },
    Tool {
        name: "hexyl",
        binary: "hexyl",
        prefix: &[],
        summary: "hex dump of a file",
    },
    Tool {
        name: "jaq",
        binary: "jaq",
        prefix: &[],
        summary: "jq for JSON, faster",
    },
    Tool {
        name: "yq",
        binary: "yq",
        prefix: &[],
        summary: "query YAML, TOML and JSON",
    },
    Tool {
        name: "fq",
        binary: "fq",
        prefix: &[],
        summary: "jq for binary formats",
    },
    Tool {
        name: "qsv",
        binary: "qsv",
        prefix: &[],
        summary: "CSV: select, stats, frequency, join",
    },
    Tool {
        name: "huniq",
        binary: "huniq",
        prefix: &[],
        summary: "unique lines: sort -u, but faster",
    },
    Tool {
        name: "b3sum",
        binary: "b3sum",
        prefix: &[],
        summary: "BLAKE3 checksums, faster than sha256sum",
    },
    Tool {
        name: "sd",
        binary: "sd",
        prefix: &[],
        summary: "sed for substitutions",
    },
    Tool {
        name: "ruplacer",
        binary: "ruplacer",
        prefix: &[],
        summary: "rename across files, with a preview",
    },
    Tool {
        name: "ouch",
        binary: "ouch",
        prefix: &[],
        summary: "zip, tar, gz in one command",
    },
    Tool {
        name: "xcp",
        binary: "xcp",
        prefix: &[],
        summary: "copy big trees, in parallel",
    },
    Tool {
        name: "trashy",
        binary: "trashy",
        prefix: &[],
        summary: "rm that moves to the trash",
    },
    Tool {
        name: "dust",
        binary: "dust",
        prefix: &[],
        summary: "du, as a tree",
    },
    Tool {
        name: "procs",
        binary: "procs",
        prefix: &[],
        summary: "ps, easier to read",
    },
    Tool {
        name: "hyperfine",
        binary: "hyperfine",
        prefix: &[],
        summary: "benchmark commands",
    },
    Tool {
        name: "just",
        binary: "just",
        prefix: &[],
        summary: "task runner for the repo",
    },
    Tool {
        name: "watchexec",
        binary: "watchexec",
        prefix: &[],
        summary: "watch files and rerun a command",
    },
    Tool {
        name: "delta",
        binary: "delta",
        prefix: &[],
        summary: "readable git diffs",
    },
    Tool {
        name: "difft",
        binary: "difft",
        prefix: &[],
        summary: "structural diffs",
    },
    Tool {
        name: "jj",
        binary: "jj",
        prefix: &[],
        summary: "jujutsu: a git-compatible VCS",
    },
    Tool {
        name: "nextest",
        binary: "cargo-nextest",
        prefix: &["nextest"],
        summary: "cargo test, faster (cargo nextest)",
    },
    Tool {
        name: "sccache",
        binary: "sccache",
        prefix: &[],
        summary: "compiler cache (sccache --show-stats)",
    },
    Tool {
        name: "nh",
        binary: "nh",
        prefix: &[],
        summary: "nix helper: build, switch, clean",
    },
    Tool {
        name: "nvd",
        binary: "nvd",
        prefix: &[],
        summary: "diff two nix generations",
    },
    Tool {
        name: "comma",
        binary: "comma",
        prefix: &[],
        summary: "run a program straight from nixpkgs",
    },
    Tool {
        name: "nixfmt",
        binary: "nixfmt",
        prefix: &[],
        summary: "format nix files",
    },
];

/// The tool called `name`, when shroom ships one.
pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// A command that runs `tool` with `args`.
pub fn command(tool: &Tool, args: impl IntoIterator<Item = OsString>) -> Command {
    let mut command = Command::new(tool.binary);
    command.args(tool.prefix).args(args);
    command
}

/// Whether `binary` is on PATH (the packaged build always has them).
pub fn installed(binary: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(binary).is_file())
}

/// The text `shroom tools` prints.
pub fn table() -> String {
    let mut out = String::from(
        "Fast tools ship with shroom: `shroom <name> [args]` runs one; they are on PATH too.\n\n",
    );
    for tool in TOOLS {
        out.push_str(&format!("  {:<12} {}", tool.name, tool.summary));
        if !installed(tool.binary) {
            out.push_str("  (missing)");
        }
        out.push('\n');
    }
    out.push_str("\n`shroom <name> --help` for usage.\n");
    out
}

/// Handles `shroom tools` and `shroom <tool> …`: the exit code, or `None`
/// when the arguments are not a tool call and the app should start.
pub fn dispatch(args: impl IntoIterator<Item = OsString>) -> Option<i32> {
    let mut args = args.into_iter();
    let first = args.next()?;
    let name = first.to_string_lossy();
    if name == "tools" {
        print!("{}", table());
        return Some(0);
    }
    let tool = find(&name)?;
    let mut command = command(tool, args);
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    match command.status() {
        Ok(status) => Some(status.code().unwrap_or(1)),
        Err(err) => {
            eprintln!("shroom: {}: {err}", tool.name);
            Some(127)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{TOOLS, command, dispatch, find, table};
    use std::ffi::OsString;

    #[test]
    fn every_tool_has_a_name_a_binary_and_a_summary() {
        for tool in TOOLS {
            assert!(!tool.name.is_empty(), "a name");
            assert!(!tool.binary.is_empty(), "a binary for {}", tool.name);
            assert!(!tool.summary.is_empty(), "a summary for {}", tool.name);
            assert!(!tool.summary.contains('\n'), "{}: one line only", tool.name);
        }
    }

    #[test]
    fn names_are_unique() {
        for (at, tool) in TOOLS.iter().enumerate() {
            for other in &TOOLS[at + 1..] {
                assert_ne!(tool.name, other.name, "{} twice", tool.name);
            }
        }
    }

    #[test]
    fn find_answers_by_name() {
        assert_eq!(find("rg").map(|tool| tool.binary), Some("rg"));
        assert_eq!(find("difft").map(|tool| tool.binary), Some("difft"));
        assert!(find("nope").is_none());
    }

    #[test]
    fn a_tool_with_a_prefix_keeps_it() {
        let nextest = find("nextest").expect("nextest ships");
        let command = command(nextest, [OsString::from("run"), OsString::from("-p")]);
        assert_eq!(command.get_program(), "cargo-nextest");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["nextest", "run", "-p"]
        );
    }

    #[test]
    fn the_table_lists_every_tool() {
        let table = table();
        for tool in TOOLS {
            assert!(table.contains(tool.name), "{} is in the table", tool.name);
            assert!(
                table.contains(tool.summary),
                "{} has its summary",
                tool.name
            );
        }
    }

    #[test]
    fn only_tool_arguments_are_ours() {
        assert_eq!(dispatch([OsString::from("tools")]), Some(0));
        assert_eq!(dispatch([OsString::from("nope")]), None);
        assert_eq!(dispatch([OsString::from("--help")]), None);
        assert_eq!(dispatch(Vec::<OsString>::new()), None);
    }
}
