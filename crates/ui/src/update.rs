//! Updates: the file shroom was started from changes when a rebuild lands, or
//! when a profile link flips into a new store path. The client restarts into
//! the new binary once the session is idle, opening the same session.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often the launch path is looked at.
const EVERY: Duration = Duration::from_secs(1);

/// Watches the file this process was started from.
pub struct Watch {
    /// As started, unresolved: under Nix this is the wrapper the profile links
    /// to, and resolving it again on every look is the point.
    path: PathBuf,
    /// (device, inode) of that file at startup.
    stamp: (u64, u64),
    /// When it was last looked at.
    seen: Instant,
}

impl Watch {
    /// Watches this process's own launch path, when there is one to watch.
    pub fn new() -> Option<Self> {
        let path = launch()?;
        let stamp = stamp(&path)?;
        Some(Self {
            path,
            stamp,
            seen: Instant::now(),
        })
    }

    /// The binary to run instead, when the file we were started from has been
    /// replaced: a rebuild, or a profile link into a new store path.
    pub fn updated(&mut self) -> Option<PathBuf> {
        if self.seen.elapsed() < EVERY {
            return None;
        }
        self.seen = Instant::now();
        (stamp(&self.path)? != self.stamp).then(|| self.path.clone())
    }
}

/// This process's launch path: `argv[0]`, found through `$PATH` when it is a
/// bare name, and left unresolved so a symlink is followed afresh each time.
fn launch() -> Option<PathBuf> {
    let arg = std::env::args_os().next()?;
    if arg.is_empty() {
        return None;
    }
    let path = PathBuf::from(&arg);
    if path.components().count() > 1 {
        return Some(if path.is_absolute() {
            path
        } else {
            std::env::current_dir().ok()?.join(path)
        });
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&path))
        .find(|candidate| candidate.is_file())
}

/// (device, inode) of what `path` names now, symlinks followed: a replaced
/// file has a new inode even when it is the same size.
fn stamp(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// The command line for the new binary: ours, without what `--resume` said,
/// and with this session.
pub fn restart_args(args: &[OsString], session: u64) -> Vec<OsString> {
    let mut out: Vec<OsString> = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let text = arg.to_string_lossy();
        if text == "--resume" || text == "-r" {
            // The value is optional: only a number is one.
            if rest.clone().next().is_some_and(|next| is_id(next)) {
                rest.next();
            }
            continue;
        }
        if text.starts_with("--resume=") {
            continue;
        }
        out.push(arg.clone());
    }
    out.push("--resume".into());
    out.push(session.to_string().into());
    out
}

fn is_id(arg: &OsString) -> bool {
    arg.to_str().is_some_and(|text| text.parse::<u64>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::{restart_args, stamp};
    use std::ffi::OsString;

    fn args(texts: &[&str]) -> Vec<OsString> {
        texts.iter().map(OsString::from).collect()
    }

    fn text(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn a_restart_keeps_the_flags_and_names_the_session() {
        assert_eq!(text(&restart_args(&[], 7)), ["--resume", "7"]);
        assert_eq!(
            text(&restart_args(&args(&["--resume"]), 7)),
            ["--resume", "7"]
        );
        assert_eq!(
            text(&restart_args(&args(&["--resume", "3"]), 7)),
            ["--resume", "7"]
        );
        assert_eq!(
            text(&restart_args(&args(&["--resume=3"]), 7)),
            ["--resume", "7"]
        );
        assert_eq!(
            text(&restart_args(&args(&["-r", "3", "--gallery"]), 7)),
            ["--gallery", "--resume", "7"]
        );
        // No value: the flag after it is not one.
        assert_eq!(
            text(&restart_args(&args(&["-r", "--gallery"]), 7)),
            ["--gallery", "--resume", "7"]
        );
    }

    #[test]
    fn a_rebuilt_file_is_a_new_file() {
        let dir = std::env::temp_dir().join(format!("shroom-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("first");
        let second = dir.join("second");
        std::fs::write(&first, "same").unwrap();
        std::fs::write(&second, "same").unwrap();
        assert_eq!(stamp(&first), stamp(&first));
        assert_ne!(stamp(&first), stamp(&second), "same bytes, other file");
        assert_eq!(stamp(&dir.join("missing")), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
