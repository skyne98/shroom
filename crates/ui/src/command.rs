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
        let args = match self.args {
            Some(args) => format!(" {args}"),
            None => String::new(),
        };
        if self.key.is_empty() {
            format!("/{}{args}  {}", self.name, self.about)
        } else {
            format!("/{}{args}  {}\t{}", self.name, self.about, self.key)
        }
    }

    /// Whether `name` (already lowercased) is this command.
    fn answers_to(&self, name: &str) -> bool {
        self.name == name || self.aliases.contains(&name)
    }
}

/// Every typed command, in menu order.
///
/// Only the ones that take no argument: `/thinking <level>` and the session
/// jumps are built per frame in the palette, where the current level is known.
pub static ALL: &[Spec] = &[
    Spec {
        name: "help",
        aliases: &["keys"],
        args: None,
        about: "Keys and symbols",
        key: "f1",
        run: Command::Help,
    },
    Spec {
        name: "sessions",
        aliases: &["s"],
        args: None,
        about: "Switch session",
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
        about: "Switch model",
        key: "ctrl+l",
        run: Command::Models,
    },
    Spec {
        name: "rewind",
        aliases: &[],
        args: None,
        about: "Back to an earlier prompt",
        key: "esc esc",
        run: Command::Rewind,
    },
    Spec {
        name: "reasoning",
        aliases: &["details"],
        args: None,
        about: "Show or fold reasoning and tool calls",
        key: "ctrl+o",
        run: Command::ToggleThinking,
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
        name: "sidebar",
        aliases: &[],
        args: None,
        about: "Show or hide the sidebar",
        key: "ctrl+b",
        run: Command::Sidebar,
    },
    Spec {
        name: "rename",
        aliases: &[],
        args: None,
        about: "Rename this session",
        key: "f2",
        run: Command::RenameSession,
    },
    Spec {
        name: "delete",
        aliases: &[],
        args: None,
        about: "Delete this session",
        key: "ctrl+w",
        run: Command::DeleteSession,
    },
    Spec {
        name: "key",
        aliases: &[],
        args: None,
        about: "Enter an API key",
        key: "ctrl+k",
        run: Command::ApiKey,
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
    let spec = ALL.iter().find(|spec| spec.answers_to(&name))?;
    Some((spec, rest[end..].trim()))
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
