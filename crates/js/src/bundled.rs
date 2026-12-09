//! The fast tools shroom ships with.
//!
//! The package puts them on PATH (see `nix/package.nix`), and `shroom <name>`
//! runs one from this same table, so a model can call them without knowing
//! where they live. The table is what `shroom tools` prints, and the "instead
//! of" column is what the `sh` tool description tells the model to prefer.

use std::ffi::OsString;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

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
    /// The classic command it stands in for, when it stands in for one: this
    /// is the "instead of" column of the prompt's table. Empty when the tool
    /// is an addition rather than a replacement.
    pub instead: &'static str,
}

/// What ships, ordered roughly by how often a model reaches for one.
pub const TOOLS: &[Tool] = &[
    Tool {
        name: "rg",
        binary: "rg",
        prefix: &[],
        summary: "search files: grep, but faster, and skips target/",
        instead: "grep",
    },
    Tool {
        name: "fd",
        binary: "fd",
        prefix: &[],
        summary: "find files: find, but faster",
        instead: "find",
    },
    Tool {
        name: "ast-grep",
        binary: "ast-grep",
        prefix: &[],
        summary: "structural search and rewrite of code",
        instead: "",
    },
    Tool {
        name: "fselect",
        binary: "fselect",
        prefix: &[],
        summary: "find files with SQL syntax",
        instead: "",
    },
    Tool {
        name: "tokei",
        binary: "tokei",
        prefix: &[],
        summary: "lines of code by language",
        instead: "wc -l across a tree",
    },
    Tool {
        name: "typos",
        binary: "typos",
        prefix: &[],
        summary: "spelling mistakes in the tree",
        instead: "",
    },
    Tool {
        name: "hexyl",
        binary: "hexyl",
        prefix: &[],
        summary: "hex dump of a file",
        instead: "xxd",
    },
    Tool {
        name: "jaq",
        binary: "jaq",
        prefix: &[],
        summary: "jq for JSON, faster",
        instead: "jq",
    },
    Tool {
        name: "yq",
        binary: "yq",
        prefix: &[],
        summary: "query YAML, TOML and JSON",
        instead: "",
    },
    Tool {
        name: "fq",
        binary: "fq",
        prefix: &[],
        summary: "jq for binary formats",
        instead: "",
    },
    Tool {
        name: "qsv",
        binary: "qsv",
        prefix: &[],
        summary: "CSV: select, stats, frequency, join",
        instead: "awk or cut on CSV",
    },
    Tool {
        name: "huniq",
        binary: "huniq",
        prefix: &[],
        summary: "unique lines: sort -u, but faster",
        instead: "sort -u",
    },
    Tool {
        name: "b3sum",
        binary: "b3sum",
        prefix: &[],
        summary: "BLAKE3 checksums, faster than sha256sum",
        instead: "sha256sum",
    },
    Tool {
        name: "sd",
        binary: "sd",
        prefix: &[],
        summary: "sed for substitutions",
        instead: "sed -i",
    },
    Tool {
        name: "ruplacer",
        binary: "ruplacer",
        prefix: &[],
        summary: "rename across files, with a preview",
        instead: "sed -i across files",
    },
    Tool {
        name: "ouch",
        binary: "ouch",
        prefix: &[],
        summary: "zip, tar, gz in one command",
        instead: "tar and unzip",
    },
    Tool {
        name: "xcp",
        binary: "xcp",
        prefix: &[],
        summary: "copy big trees, in parallel",
        instead: "cp -r",
    },
    Tool {
        name: "trashy",
        binary: "trash",
        prefix: &[],
        summary: "rm that moves to the trash",
        instead: "rm -rf",
    },
    Tool {
        name: "dust",
        binary: "dust",
        prefix: &[],
        summary: "du, as a tree",
        instead: "du",
    },
    Tool {
        name: "procs",
        binary: "procs",
        prefix: &[],
        summary: "ps, easier to read",
        instead: "ps",
    },
    Tool {
        name: "hyperfine",
        binary: "hyperfine",
        prefix: &[],
        summary: "benchmark commands",
        instead: "time",
    },
    Tool {
        name: "just",
        binary: "just",
        prefix: &[],
        summary: "task runner for the repo",
        instead: "make",
    },
    Tool {
        name: "watchexec",
        binary: "watchexec",
        prefix: &[],
        summary: "watch files and rerun a command",
        instead: "sleep-polling loops",
    },
    Tool {
        name: "delta",
        binary: "delta",
        prefix: &[],
        summary: "readable git diffs",
        instead: "git diff",
    },
    Tool {
        name: "difft",
        binary: "difft",
        prefix: &[],
        summary: "structural diffs",
        instead: "git diff (structural)",
    },
    Tool {
        name: "jj",
        binary: "jj",
        prefix: &[],
        summary: "jujutsu: a git-compatible VCS",
        instead: "",
    },
    Tool {
        name: "nextest",
        binary: "cargo-nextest",
        prefix: &["nextest"],
        summary: "cargo test, faster (cargo nextest)",
        instead: "cargo test",
    },
    Tool {
        name: "sccache",
        binary: "sccache",
        prefix: &[],
        summary: "compiler cache (sccache --show-stats)",
        instead: "",
    },
    Tool {
        name: "nh",
        binary: "nh",
        prefix: &[],
        summary: "nix helper: build, switch, clean",
        instead: "",
    },
    Tool {
        name: "nvd",
        binary: "nvd",
        prefix: &[],
        summary: "diff two nix generations",
        instead: "",
    },
    Tool {
        name: "comma",
        binary: "comma",
        prefix: &[],
        summary: "run a program straight from nixpkgs",
        instead: "",
    },
    Tool {
        name: "nixfmt",
        binary: "nixfmt",
        prefix: &[],
        summary: "format nix files",
        instead: "",
    },
];

impl Tool {
    /// How a model types it: the name, or `cargo <subcommand>` for a cargo
    /// plugin.
    pub fn called(&self) -> String {
        if self.binary.starts_with("cargo-") {
            format!("cargo {}", self.prefix.join(" "))
        } else {
            self.name.to_string()
        }
    }
}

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
        "Fast tools ship with shroom: `shroom <name> [args]` runs one; they are on PATH too.",
    );
    out.push('\n');
    out.push('\n');
    for tool in TOOLS {
        let instead = if tool.instead.is_empty() {
            "—"
        } else {
            tool.instead
        };
        out.push_str(&format!(
            "  {:<12} {:<26} {}",
            tool.name, instead, tool.summary
        ));
        if !installed(tool.binary) {
            out.push_str("  (missing)");
        }
        out.push('\n');
    }
    out.push('\n');
    out.push_str("`shroom <name> --help` for usage.");
    out.push('\n');
    out
}

/// The "instead of" table the prompt carries: every tool with a classic
/// command behind it, wrapped to a readable width.
pub fn prefer() -> String {
    let pairs: Vec<String> = TOOLS
        .iter()
        .filter(|tool| !tool.instead.is_empty())
        .map(|tool| format!("{} → {}", tool.instead, tool.called()))
        .collect();
    let mut out = String::from(
        "Prefer these over the classic commands when they fit (all on PATH; `shroom tools` lists everything):",
    );
    out.push('\n');
    let mut line = String::new();
    for pair in pairs {
        if !line.is_empty() && line.len() + 2 + pair.len() > 92 {
            out.push_str(&line);
            out.push('\n');
            line.clear();
        }
        if !line.is_empty() {
            line.push_str(", ");
        }
        line.push_str(&pair);
    }
    if !line.is_empty() {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(
        "A JSON or CSV one-off that would have been `python3 -c` is `jaq` or `qsv`. For a long wait do not sleep-poll: start it with `interactive: true` and use `jobs.wait`, or watch with `watchexec`.",
    );
    out.push('\n');
    out
}

/// The `sh` tool description: the functions, then the table of what to prefer.
pub fn prompt() -> &'static str {
    static PROMPT: LazyLock<String> = LazyLock::new(|| {
        let mut out = String::from(crate::TOOLS);
        out.push('\n');
        out.push_str(&prefer());
        out
    });
    &PROMPT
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
    use super::{TOOLS, command, dispatch, find, prefer, prompt, table};
    use std::ffi::OsString;

    #[test]
    fn every_tool_has_a_name_a_binary_and_a_summary() {
        for tool in TOOLS {
            assert!(!tool.name.is_empty(), "a name");
            assert!(!tool.binary.is_empty(), "a binary for {}", tool.name);
            assert!(!tool.summary.is_empty(), "a summary for {}", tool.name);
            assert!(!tool.summary.contains('\n'), "{}: one line only", tool.name);
            assert!(
                !tool.instead.contains('\n'),
                "{}: the instead column is one line",
                tool.name
            );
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
            if !tool.instead.is_empty() {
                assert!(
                    table.contains(tool.instead),
                    "{} shows what it replaces",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn the_prompt_names_what_to_use_instead() {
        let prompt = prompt();
        assert!(prompt.starts_with(crate::TOOLS), "the functions come first");
        for tool in TOOLS.iter().filter(|tool| !tool.instead.is_empty()) {
            let pair = format!("{} → {}", tool.instead, tool.called());
            assert!(prompt.contains(&pair), "{pair} is in the prompt");
        }
        assert!(prompt.contains("jobs.wait"), "the wait advice");
        assert!(prompt.contains("qsv"), "the JSON/CSV advice");
    }

    #[test]
    fn prefer_keeps_its_lines_short() {
        for line in prefer().lines() {
            assert!(line.len() <= 200, "a line ran long: {line}");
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
