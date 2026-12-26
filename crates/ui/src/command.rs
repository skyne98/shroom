//! Slash commands: what typing `/name` in the composer means.
//!
//! A command is a name, an optional argument hint and one line about what it
//! does. The handler is the chat's own [`Command`] — the same one the ctrl+k
//! palette runs — so a slash command is never a second implementation of a
//! feature, only a second way to ask for it.
//!
//! Names are matched exactly ([plus aliases](Spec::aliases)). Anything else
//! stays ordinary text, which is what keeps `/usr/bin/env python` a path
//! instead of a mystery command, and what lets a pasted line that happens to
//! start with a slash reach the model unchanged.

use crate::chat::Command;

/// One slash command.
#[derive(Debug)]
pub struct Spec {
    /// Without the slash.
    pub name: &'static str,
    /// Other spellings, without the slash.
    pub aliases: &'static [&'static str],
    /// What may follow the name, shown in the menu: `<condition>`, `[on|off]`.
    pub args: Option<&'static str>,
    /// One line, right of the name.
    pub about: &'static str,
    /// The key that does the same thing, right-aligned (`f1`, `ctrl+l`).
    pub key: &'static str,
    /// What running it does.
    pub run: Command,
}

impl Spec {
    /// The menu row: `/model <name>  Switch model…` and the key after a tab
    /// (the picker splits the label on it).
    pub fn label(&self) -> String {
        self.label_about(self.about)
    }

    /// The same row with a blurb the chat works out per frame ("Fold
    /// reasoning", "Show reasoning"): the name and key never change.
    pub fn label_about(&self, about: &str) -> String {
        let args = match self.args {
            Some(args) => format!(" {args}"),
            None => String::new(),
        };
        if self.key.is_empty() {
            format!("/{}{args}  {about}", self.name)
        } else {
            format!("/{}{args}  {about}\t{}", self.name, self.key)
        }
    }

    /// Whether `name` (already lowercased) is one of this command's aliases.
    fn answers_to(&self, name: &str) -> bool {
        self.aliases.contains(&name)
    }
}

/// The command a row of the one menu (`/` or ctrl+p) runs, if it has a name
/// that can be typed. The rows without one — the thinking levels, the sessions
/// themselves — exist only in the menu.
pub fn spec(run: Command) -> Option<&'static Spec> {
    ALL.iter().find(|spec| spec.run == run)
}

/// Every typed command, in the menu's order (stop only joins it while
/// something is running, and the rows with nothing to type sit between).
///
/// Plain names only, no arguments yet: `/thinking <level>` and the session
/// jumps are built per frame, where the current level and sessions are known.
pub static ALL: &[Spec] = &[
    Spec {
        name: "sessions",
        aliases: &["s"],
        args: None,
        about: "Switch session…",
        key: "ctrl+s",
        run: Command::Sessions,
    },
    Spec {
        name: "new",
        aliases: &[],
        args: None,
        about: "New session",
        key: "ctrl+n",
        run: Command::NewSession,
    },
    Spec {
        name: "model",
        aliases: &["models"],
        args: None,
        about: "Switch model…",
        key: "ctrl+l",
        run: Command::Models,
    },
    Spec {
        name: "thinking",
        aliases: &[],
        args: None,
        about: "Next thinking level",
        key: "shift+tab",
        run: Command::NextEffort,
    },
    Spec {
        name: "reasoning",
        aliases: &["details"],
        args: None,
        about: "Show or fold reasoning, tool calls and links",
        key: "ctrl+o",
        run: Command::ToggleThinking,
    },
    Spec {
        name: "settings",
        aliases: &["options", "config"],
        args: None,
        about: "Change a setting…",
        key: "",
        run: Command::Settings,
    },
    Spec {
        name: "copy",
        aliases: &[],
        args: None,
        about: "Copy the last code block",
        key: "ctrl+y",
        run: Command::CopyCode,
    },
    Spec {
        name: "rewind",
        aliases: &[],
        args: None,
        about: "Rewind to an earlier prompt…",
        key: "esc esc",
        run: Command::Rewind,
    },
    Spec {
        name: "usage",
        aliases: &["limits", "credits"],
        args: None,
        about: "What's left: rate limits, reset times, credit",
        key: "",
        run: Command::Usage,
    },
    Spec {
        name: "compact",
        aliases: &["summarize"],
        args: None,
        about: "Summarize the conversation now",
        key: "",
        run: Command::Compact,
    },
    Spec {
        name: "help",
        aliases: &["keys"],
        args: None,
        about: "Keys and symbols",
        key: "f1",
        run: Command::Help,
    },
    Spec {
        name: "key",
        aliases: &[],
        args: None,
        about: "Enter an API key…",
        key: "ctrl+k",
        run: Command::ApiKey,
    },
    Spec {
        name: "login",
        aliases: &["claude"],
        args: None,
        about: "Log in to Claude (Pro/Max)…",
        key: "",
        run: Command::ClaudeLogin,
    },
    Spec {
        name: "sidebar",
        aliases: &[],
        args: None,
        about: "Show or hide the sidebar",
        key: "ctrl+b",
        run: Command::Sidebar,
    },
    Spec {
        name: "density",
        aliases: &[],
        args: None,
        about: "Change the window's density",
        key: "",
        run: Command::Density,
    },
    Spec {
        name: "rename",
        aliases: &[],
        args: None,
        about: "Rename this session…",
        key: "f2",
        run: Command::RenameSession,
    },
    Spec {
        name: "delete",
        aliases: &[],
        args: None,
        about: "Delete this session…",
        key: "ctrl+w",
        run: Command::DeleteSession,
    },
    Spec {
        name: "stop",
        aliases: &[],
        args: None,
        about: "Stop the answer",
        key: "esc",
        run: Command::Stop,
    },
    Spec {
        name: "quit",
        aliases: &["q"],
        args: None,
        about: "Quit",
        key: "ctrl+q",
        run: Command::Quit,
    },
];

/// `/name args` → the command and everything after the name.
///
/// `None` when the text is not a command at all: no leading slash, an empty or
/// unknown name, or a name holding anything but letters, digits and dashes —
/// so `/usr/bin/env` and `/etc/hosts` are arguments, not commands.
pub fn parse(text: &str) -> Option<(&'static Spec, &str)> {
    let text = text.trim();
    let rest = text.strip_prefix('/')?;
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() {
        return None;
    }
    let name = name.to_ascii_lowercase();
    Some((find(ALL, &name)?, rest[end..].trim()))
}

/// The command called `name`, or failing that the one listing it as an alias.
///
/// A name always beats another command's alias: adding `/config` later must
/// not silently take `/config` away from whatever promised it first. (Two
/// commands sharing a name is caught by a test, not by luck of the order.)
fn find<'a>(table: &'a [Spec], name: &str) -> Option<&'a Spec> {
    let named = table.iter().find(|spec| spec.name == name);
    named.or_else(|| table.iter().find(|spec| spec.answers_to(name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Option<(&'static str, &str)> {
        parse(text).map(|(spec, args)| (spec.name, args))
    }

    #[test]
    fn a_name_alone_is_a_command() {
        assert_eq!(parsed("/help"), Some(("help", "")));
    }

    #[test]
    fn arguments_follow_the_name() {
        assert_eq!(parsed("/rename my session"), Some(("rename", "my session")));
        assert_eq!(parsed("  /quit  now  "), Some(("quit", "now")));
    }

    #[test]
    fn aliases_and_case_fold() {
        assert_eq!(parsed("/S"), Some(("sessions", "")));
        assert_eq!(parsed("/MODELS"), Some(("model", "")));
    }

    #[test]
    fn a_name_beats_another_commands_alias() {
        let table = [
            Spec {
                name: "config",
                aliases: &[],
                args: None,
                about: "The config command",
                key: "",
                run: Command::Help,
            },
            Spec {
                name: "settings",
                aliases: &["config"],
                args: None,
                about: "Listed as config too",
                key: "",
                run: Command::Settings,
            },
        ];
        assert_eq!(find(&table, "config").unwrap().name, "config");
        assert_eq!(find(&table, "settings").unwrap().name, "settings");
        assert!(find(&table, "nope").is_none());
    }

    #[test]
    fn settings_answers_to_its_aliases() {
        assert_eq!(parsed("/settings"), Some(("settings", "")));
        assert_eq!(parsed("/options"), Some(("settings", "")));
        assert_eq!(parsed("/config"), Some(("settings", "")));
        assert_eq!(
            parsed("/compaction"),
            None,
            "compaction is a settings row now"
        );
    }

    #[test]
    fn no_two_commands_share_a_way_to_be_typed() {
        let mut seen: Vec<&str> = Vec::new();
        for spec in ALL {
            for name in std::iter::once(spec.name).chain(spec.aliases.iter().copied()) {
                assert!(!seen.contains(&name), "{name} is claimed twice");
                seen.push(name);
            }
        }
    }

    #[test]
    fn paths_are_not_commands() {
        assert_eq!(parsed("/usr/bin/env python"), None);
        assert_eq!(parsed("/etc/hosts"), None);
    }

    #[test]
    fn unknown_or_empty_names_are_text() {
        assert_eq!(parsed("/nope"), None);
        assert_eq!(parsed("/"), None);
        assert_eq!(parsed("/ help"), None);
        assert_eq!(parsed("help"), None);
        assert_eq!(parsed("no /help"), None);
    }

    #[test]
    fn every_command_has_a_labelled_row() {
        for spec in ALL {
            let label = spec.label();
            assert!(label.starts_with(&format!("/{} ", spec.name)), "{label}");
            assert!(label.contains(spec.about), "{label}");
            assert!(
                crate::fuzzy(spec.name, &label).is_some(),
                "typing /{} must find {label}",
                spec.name
            );
        }
    }
}
