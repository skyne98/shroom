//! Children that cannot touch our terminal.
//!
//! agy asks the terminal for its device attributes (`ESC [ > c`) and reads
//! the answer before it does anything. A reply is bytes on the same pty the
//! app reads its keys from, so it races with the prompt: when agy is still
//! holding the queue, the app reads the rest of the reply and types it into
//! the input (`1;10;0c`, once per query). A child in a session of its own has
//! no controlling terminal, so `/dev/tty` cannot be opened and nothing is
//! asked. Its stdin, stdout and stderr pipes keep working.

use std::process::Command;

/// Runs `command` in a session of its own: no controlling terminal, hence no
/// `/dev/tty` to write to or read from.
pub fn detach(command: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe, and this closure runs between
        // fork and exec in the child, where nothing else is shared yet.
        unsafe {
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
    }
    command
}

#[cfg(test)]
mod tests {
    use super::detach;
    use std::process::Command;

    #[test]
    fn a_detached_child_has_no_terminal_to_ask() {
        // Whatever terminal the tests run under, the child does not get it.
        let mut command = Command::new("sh");
        command.args(["-c", "exec 3</dev/tty"]);
        let output = detach(&mut command).output().expect("sh runs");
        assert!(!output.status.success(), "the child still had /dev/tty");
    }
}
