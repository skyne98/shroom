# Changing the working directory

The model works in one directory: paths in the `js` tool resolve against it, `sh` runs
there, and the session is kept in that directory's project (`projects/<key>/` under the
data dir, keyed by the path). A session that has to work in another directory asks for
it, and the session moves: that is the whole point of the tool, so it is one of the
first functions in the tool list.

    cd(path) -> string    the session's working directory from now on: every later
                          call here, every later run, and the session itself (it
                          moves to that directory's project)

It is a session-level move, not a shell `cd` and not a way to reach a directory for one
call: paths and `sh({cwd})` already do that, and a `cd` in the middle of a program is a
move, not a shell builtin. It is for when the work itself belongs elsewhere: the project
migrated to another checkout, or the session's focus moved to another repo.

## What follows a `cd`

- **The program**: `env.cwd` is a cell, so `read`/`write`/`edit`/`ls`/`sh` (and the
  confinement of `write`/`edit` to the root) resolve against the new directory from
  the next call on. An `sh({cwd})` stays one call in another directory.
- **The run**: the sandbox reports the final cwd in `Outcome.cwd`; the agent takes it
  as `self.cwd` (a cell, since a program only borrows the agent) and sends
  `Update::Cwd` once. Later programs in the same run start there, and so does every
  run after it, since the worker builds each run in the process cwd. A subagent
  spawned in the same run still gets the directory that run started in, and a
  subagent's own `cd` moves its run but not the session (the app reads subagent
  updates only for the rows it shows).
- **The session**: the app moves it. `Chat::switch_project(cwd)` sets the process cwd
  (the header, the empty screen and the next worker job read it), points `project`
  and the store at `projects/<key(cwd)>`, moves the session's slots there, and
  reloads the client from that directory, so the sidebar shows where the session now
  lives. The moved session is selected again afterwards.
- **What stays**: the session's checkpoints and subagent files (they are snapshots of
  the old checkout), and any background job already running. Plugins that key their
  own state by session number (the goal extension does) keep it under the old one
  when the moved session had to take a new id.

## Names

Sessions are named by a number per project (`<id>.doc`, `<id>.json`, `<id>.log`,
and the rest of the slots in the project's Mycelium map), so the target project may
already have a session with the moved one's id. The moved
session then takes the next free id and the app re-keys what it keeps per session
(`Chat::rekey`), so a switch never overwrites anyone. The run that is still going
when the session moves keeps naming the old id in its messages, so the app remembers
the rename (`Chat::renamed`) and reads them under the new one.

## Tests

- `crates/js`: a program that `cd`s sees the new directory from the next call on; a
  file or a missing path throws; the final cwd comes back in the outcome.
- `crates/backend/tests/tools.rs`: a model that `cd`s gets `Update::Cwd`, and its next
  program runs in the new directory.
- `crates/ui`: `Chat::switch_project` moves the session's files, re-roots the project
  and store, and re-keys on a collision.
