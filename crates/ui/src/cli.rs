//! The command line both front ends start from.
//!
//! The terminal app and the window take the same flags and report the same
//! name and version, so `shroom --help` reads the same wherever it is typed.
//! The window adds its own on top (see `Args` in `shroom-gpui`).

use clap::Parser;

/// What `shroom` takes.
#[derive(Parser, Clone, Debug, Default)]
#[command(
    name = "shroom",
    bin_name = "shroom",
    version,
    about = "A coding agent that runs programs in your working directory.",
    long_about = None,
    after_help = "Fast tools ship with shroom: `shroom tools` lists them, and `shroom rg -n foo` runs one."
)]
pub struct Args {
    /// Continue a session: the last one here, or the one with this id.
    #[arg(long, short = 'r', value_name = "ID", num_args = 0..=1)]
    pub resume: Option<Option<u64>>,
}

/// What `--resume` asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resume {
    /// The most recent session of this directory.
    Last,
    /// The session with this id.
    Session(u64),
}

/// `shroom tools` and `shroom <tool> …`, before the app starts: the exit
/// code when the arguments asked for a tool, `None` when they did not.
pub fn dispatch(args: impl IntoIterator<Item = std::ffi::OsString>) -> Option<i32> {
    shroom_js::bundled::dispatch(args)
}

impl Args {
    /// The session `--resume` asked to open, when it asked for one.
    pub fn resume(&self) -> Option<Resume> {
        match self.resume {
            None => None,
            Some(None) => Some(Resume::Last),
            Some(Some(id)) => Some(Resume::Session(id)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Args, Resume};
    use clap::{CommandFactory, Parser, error::ErrorKind};

    #[test]
    fn help_lists_what_there_is_and_nothing_else() {
        // Panics on a duplicate group or argument before the binary runs.
        Args::command().debug_assert();
        let help = Args::command().render_help().to_string();
        assert!(help.contains("Usage: shroom [OPTIONS]"), "{help}");
        assert!(
            help.contains("A coding agent that runs programs"),
            "the about line: {help}"
        );
        assert!(help.contains("--resume [<ID>]"), "{help}");
        assert!(help.contains("-h, --help"), "{help}");
        assert!(help.contains("-V, --version"), "{help}");
        // The bundled tools are how a model reaches the fast ones.
        assert!(help.contains("shroom tools"), "{help}");
        assert!(help.contains("shroom rg"), "{help}");
        // A help request is clap's DisplayHelp, not a parse failure.
        let err = Args::try_parse_from(["shroom", "--help"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        assert!(err.to_string().contains("Usage: shroom"), "{err}");
    }

    #[test]
    fn tool_arguments_are_not_flags() {
        use std::ffi::OsString;
        let args = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(super::dispatch(args(&["tools"])), Some(0));
        // Anything else is the app's: clap has the last word on it.
        assert_eq!(super::dispatch(args(&["--help"])), None);
        assert_eq!(super::dispatch(args(&["nope"])), None);
    }

    #[test]
    fn version_is_the_package_version_under_the_apps_name() {
        assert_eq!(
            Args::command().get_version(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        let err = Args::try_parse_from(["shroom", "--version"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DisplayVersion);
        assert_eq!(
            err.to_string().trim(),
            format!("shroom {}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn flags_parse_and_anything_else_is_an_error() {
        assert_eq!(Args::try_parse_from(["shroom"]).unwrap().resume(), None);
        assert_eq!(
            Args::try_parse_from(["shroom", "--resume"])
                .unwrap()
                .resume(),
            Some(Resume::Last)
        );
        assert_eq!(
            Args::try_parse_from(["shroom", "-r"]).unwrap().resume(),
            Some(Resume::Last)
        );
        assert_eq!(
            Args::try_parse_from(["shroom", "--resume", "42"])
                .unwrap()
                .resume(),
            Some(Resume::Session(42))
        );
        assert_eq!(
            Args::try_parse_from(["shroom", "-r", "42"])
                .unwrap()
                .resume(),
            Some(Resume::Session(42))
        );
        let err = Args::try_parse_from(["shroom", "--resume", "x"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ValueValidation);
        let err = Args::try_parse_from(["shroom", "--nope"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnknownArgument);
        let err = Args::try_parse_from(["shroom", "a prompt"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnknownArgument);
    }
}
