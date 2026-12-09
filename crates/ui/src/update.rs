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
    /// How often it is looked at.
    every: Duration,
}

impl Watch {
    /// Watches this process's own launch path, when there is one to watch.
    pub fn new() -> Option<Self> {
        Self::watching(launch()?)
    }

    fn watching(path: PathBuf) -> Option<Self> {
        Some(Self {
            stamp: stamp(&path)?,
            path,
            seen: Instant::now(),
            every: EVERY,
        })
    }

    /// The binary to run instead, when the file we were started from has been
    /// replaced: a rebuild, or a profile link into a new store path.
    pub fn updated(&mut self) -> Option<PathBuf> {
        if self.seen.elapsed() < self.every {
            return None;
        }
        self.seen = Instant::now();
        let now = stamp(&self.path)?;
        if now == self.stamp {
            return None;
        }
        // A link caught mid-flip names nothing we could start: leave the stamp
        // alone and look again, rather than asking for a restart that cannot
        // happen (the session would end with the terminal torn down).
        runnable(&self.path).then(|| self.path.clone())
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
    let path = if path.components().count() > 1 {
        if path.is_absolute() {
            path
        } else {
            std::env::current_dir().ok()?.join(path)
        }
    } else {
        first(&path_dirs()?, &path)?
    };
    Some(profile(&path).unwrap_or(path))
}

/// `$PATH`, in order.
fn path_dirs() -> Option<Vec<PathBuf>> {
    Some(std::env::split_paths(&std::env::var_os("PATH")?).collect())
}

/// The first `dir/name` that names a file.
fn first(dirs: &[PathBuf], name: &Path) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Under Nix the wrapper hands the real binary its own store path as
/// `argv[0]`, and a store path never changes -- so the file we were started
/// from is not the one that flips when a rebuild lands. The profile link we
/// came through is: the first `$PATH` entry naming the same program that
/// resolves into the same store directory.
fn profile(launched: &Path) -> Option<PathBuf> {
    profile_in(launched, Path::new("/nix/store"), &path_dirs()?)
}

fn profile_in(launched: &Path, store: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    // The directory, not the file: `argv[0]` is the wrapper's link to the real
    // binary, and the one on `$PATH` is the wrapper itself. Both live in the
    // build's `bin`, which is what a rebuild replaces.
    let dir = std::fs::canonicalize(launched.parent()?).ok()?;
    if !dir.starts_with(store) {
        return None;
    }
    let name = plain_name(launched.file_name()?.to_str()?)?;
    let link = first(dirs, Path::new(&name))?;
    let target = std::fs::canonicalize(&link).ok()?;
    (target.parent()? == dir).then_some(link)
}

/// `.shroom-tui-wrapped_` is what the Nix wrapper names the binary; the link
/// on `$PATH` is `shroom-tui`.
fn plain_name(file: &str) -> Option<String> {
    let name = file.trim_start_matches('.');
    let name = name.strip_suffix('_').unwrap_or(name);
    let name = name.strip_suffix("-wrapped").unwrap_or(name);
    (!name.is_empty()).then(|| name.to_owned())
}

/// Whether `path` names something we could start: a file with an execute bit.
fn runnable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// (device, inode) of what `path` names now, symlinks followed: a replaced
/// file has a new inode even when it is the same size.
fn stamp(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// Stops and reaps any open `agy` child processes right before `exec`ing a new
/// shroom binary, so no defunct zombies or ephemeral temp homes survive the
/// restart (persistent session homes stay on disk for `session/resume`).
pub fn before_restart() {
    shroom_harness::ai::agy::close_all();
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
    fn nix_names_the_same_program_differently() {
        assert_eq!(
            super::plain_name(".shroom-tui-wrapped_").as_deref(),
            Some("shroom-tui")
        );
        assert_eq!(
            super::plain_name(".shroom-gpui-wrapped_").as_deref(),
            Some("shroom-gpui")
        );
        assert_eq!(
            super::plain_name("shroom-tui").as_deref(),
            Some("shroom-tui")
        );
        assert_eq!(super::plain_name(""), None);
    }

    #[test]
    fn a_store_path_is_watched_through_the_profile_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = std::env::temp_dir().join(format!("shroom-profile-{}", std::process::id()));
        let store = root.join("store");
        let (old, other) = (store.join("old/bin"), store.join("other/bin"));
        for dir in [&old, &other] {
            std::fs::create_dir_all(dir).unwrap();
            let exe = dir.join(".shroom-tui-wrapped_");
            std::fs::write(&exe, "binary").unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            symlink(".shroom-tui-wrapped_", dir.join("shroom-tui")).unwrap();
        }
        let profile = root.join("profile/bin");
        std::fs::create_dir_all(&profile).unwrap();
        let link = profile.join("shroom-tui");
        symlink(old.join("shroom-tui"), &link).unwrap();

        // The wrapper hands the binary its own store path: the profile link is
        // the one that flips when a rebuild lands.
        assert_eq!(
            super::profile_in(
                &old.join(".shroom-tui-wrapped_"),
                &store,
                &[profile.clone()]
            ),
            Some(link),
            "started from the store: watch the link we came through"
        );
        // A PATH entry into another build is not the one we came through.
        assert_eq!(
            super::profile_in(&old.join(".shroom-tui-wrapped_"), &store, &[other.clone()]),
            None
        );
        // Started from somewhere outside the store: watch it as it is.
        let plain = root.join("shroom-tui");
        std::fs::write(&plain, "binary").unwrap();
        assert_eq!(
            super::profile_in(&plain, &store, &[profile.clone()]),
            None,
            "a nix store is not where this came from"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_swap_that_cannot_start_is_not_a_restart() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("shroom-swap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("shroom-tui");
        let replace = |mode: u32| {
            let next = dir.join("next");
            std::fs::write(&next, "binary").unwrap();
            std::fs::set_permissions(&next, std::fs::Permissions::from_mode(mode)).unwrap();
            std::fs::rename(&next, &bin).unwrap();
        };
        replace(0o755);
        let mut watch = super::Watch::watching(bin.clone()).unwrap();
        watch.every = std::time::Duration::ZERO;
        assert_eq!(watch.updated(), None, "nothing changed");
        replace(0o644);
        assert_eq!(watch.updated(), None, "a file we could not start");
        replace(0o755);
        assert_eq!(watch.updated(), Some(bin.clone()), "now it can be started");
        assert_eq!(
            watch.updated(),
            Some(bin.clone()),
            "noticed again each look until a client acts on it"
        );
        let _ = std::fs::remove_dir_all(dir);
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
