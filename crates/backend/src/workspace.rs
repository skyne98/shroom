//! Where a subagent works.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// One agent's own place to work. Plain data: it is saved with the agent and
/// reported to the parent, so an app reads it without knowing how it was made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkout {
    pub path: PathBuf,
    pub branch: String,
}

/// Isolation, as the app does it. The default is a git worktree per agent;
/// the harness itself never assumes git, so an app that keeps its files some
/// other way (a copy, a container, a scratch directory) plugs its own in.
pub trait Workspace: Send + Sync {
    /// A place for `name` to work, made from `cwd` (or the one already there,
    /// when it is woken again).
    fn start(&self, cwd: &Path, name: &str) -> Result<Checkout, String>;
    /// The agent is done with it: clean up, or keep it — the returned
    /// checkout — when it holds work the parent still needs.
    fn finish(&self, checkout: &Checkout) -> Result<Option<Checkout>, String>;
}

/// Git worktrees under `.shroom/worktrees` of the repository around the
/// project, one `shroom/<name>` branch per agent.
pub struct Git;

impl Workspace for Git {
    fn start(&self, cwd: &Path, name: &str) -> Result<Checkout, String> {
        crate::git::worktree(cwd, name)
    }

    fn finish(&self, checkout: &Checkout) -> Result<Option<Checkout>, String> {
        Ok(if crate::git::remove_if_clean(checkout)? {
            None
        } else {
            Some(checkout.clone())
        })
    }
}

/// What an `Agents` uses unless the app sets its own.
pub fn default_workspace() -> Arc<dyn Workspace> {
    Arc::new(Git)
}
