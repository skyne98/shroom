//! In-band agent status reports for terminal hosts (OSC 7501).
//!
//! A terminal host such as Herdr watches the pane's PTY output—including
//! across ssh and tmux—for these escape sequences. Terminals that do not
//! know the protocol ignore them.

/// The application name a host associates with this program.
const APP: &str = "shroom";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    Working,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
        }
    }

    fn sequence(self) -> String {
        format!("\x1b]7501;state={}:app={APP}\x1b\\", self.name())
    }
}

/// Sends only changes of state, and clears the pane when the program leaves.
#[derive(Default)]
pub(crate) struct Reporter {
    sent: Option<State>,
}

impl Reporter {
    /// The sequence to write when `working` differs from the last sent state.
    pub(crate) fn update(&mut self, working: bool) -> Option<String> {
        let state = if working { State::Working } else { State::Idle };
        if self.sent == Some(state) {
            return None;
        }
        self.sent = Some(state);
        Some(state.sequence())
    }

    /// Release the pane on exit, after anything was reported.
    pub(crate) fn clear(&mut self) -> Option<String> {
        self.sent
            .take()
            .map(|_| "\x1b]7501;state=clear\x1b\\".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_only_state_changes_and_clears_on_exit() {
        let mut reports = Reporter::default();
        assert_eq!(
            reports.update(true).as_deref(),
            Some("\x1b]7501;state=working:app=shroom\x1b\\")
        );
        assert_eq!(reports.update(true), None);
        assert_eq!(
            reports.update(false).as_deref(),
            Some("\x1b]7501;state=idle:app=shroom\x1b\\")
        );
        assert_eq!(reports.update(false), None);
        assert_eq!(
            reports.clear().as_deref(),
            Some("\x1b]7501;state=clear\x1b\\")
        );
        assert_eq!(reports.clear(), None);
    }

    #[test]
    fn reports_again_after_clear() {
        let mut reports = Reporter::default();
        assert!(reports.update(false).is_some());
        assert!(reports.clear().is_some());
        assert!(reports.update(false).is_some());
    }
}
