# shroom

```
shroom-tui   shroom-gpui        frontends: paint View, map input to Action
     \       /
    shroom-client              runtime: state + hooks + effect dispatch
          |
    shroom-core                state machine, Action/Effect/Event/View. no I/O, no pixels
          |
    shroom-backend             engine: executes effects (files today, daemon later)
          |
    shroom-ext                 wasm plugins on every action and every frame
```

| crate | role |
|---|---|
| shroom-core | domain, App reducer, view model. Pure. |
| shroom-client | Client: owns App, runs hooks, forwards effects to a Backend. |
| shroom-backend | the Backend: file store in ~/.local/share/shroom. |
| shroom-ext | extism host; Hooks impl that chains wasm plugins. |
| shroom-session | append-only JSONL log; `Hooks` impl that records every action and event. |
| shroom-tui | ratatui binary. |
| shroom-gpui | gpui binary (zeron fork: zeronsh/zui). |

A frontend only does two things: client.view() -> paint, input -> client.dispatch(action).
New feature = one Action in core, its Effect handler in backend, one arm per frontend paint.

## Extensions

Drop *.wasm into $XDG_DATA_HOME/shroom/extensions (or ~/.local/share/shroom/extensions).
Both hooks are optional, JSON in / JSON out, chained in load order:

- shroom_action(Action) -> Action: inspect or rewrite any action. Empty reply keeps it, null drops it.
- shroom_view(View) -> View: decorate every frame: rows, status, title.

The directory is watched: rebuild a plugin and it is live on the next frame, no
restart, no session lost (a plugin that fails to load is skipped, never run stale).
Only the plugin whose file changed starts again, so a neighbour keeps its state.

A plugin can also add commands to the one menu (the `/` and ctrl+p list):

- shroom_commands() -> [{"name": "demo", "about": "Open a card"}]: asked once,
  when the plugin starts. `/demo` then runs it, from the box or from the menu.
  Arguments are typed after the name (`/goal finish the export`): the menu
  filters on the name alone and steps out of the way at the first space, so
  the box holds the whole line and Enter runs it, arguments and all.
- shroom_command({"name": "demo", "args": "...", "ctx": {...}}) -> {"title":
  "demo", "lines": ["..."], "send"?: {"prompt", "note"}}: the card to put on
  screen, over everything, closed with esc (none without lines). `send` starts
  a run with that prompt; the transcript shows the note. An empty reply shows
  nothing.

And it can work with the model. Every hook below gets a ctx: {"session":
"<project>#<id>", "now": unix ms}, so a plugin keeps each session apart:

- shroom_functions() -> {"docs", "names": ["tasks.create", ...]}: functions
  the model may call from its js tool (`await tasks.create(...)`), taught by
  docs. Asked once, when the plugin starts.
- shroom_call({"name", "args": [...], "ctx"}) -> {"ok": value, "text": "log
  line"} or {"error": "..."}: one call (2 s at most).
- shroom_remind(ctx) -> {"text"}: added to the message that starts a run.
- shroom_settled(ctx + {"outcome": "done" | "stopped" | "error", "turns",
  "tokens", "auto", "can_continue"}) -> {"prompt", "note"}: a run ended; a
  prompt starts the next one (only after "done", never more than 100 in a row).
- shroom_panel(ctx) -> {"lines": [...]}: rows above the message box.

State carries over rebuilds and restarts through two more optional exports:

- shroom_state() -> JSON: the state to hand on. Asked before an instance is
  replaced or removed, at quit, before the app execs into a new build, and every
  two seconds (written only when it changed).
- shroom_init(old: JSON | null): called once at start with what the previous
  instance last handed on (null the very first time): migrate it into the new
  shape here. A non-zero return refuses to start; the plugin is skipped and its
  old state is kept for the next build.

It lives in extensions/state/<name>.json (written atomically), so a plugin can
also be removed and put back without losing it.

shroom's own extensions, **tasks** (a task list the model keeps, `/tasks`)
and **goal** (`/goal <objective>`: the model works run after run until it
proves the goal done), are in [extensions](extensions), with a small SDK:
`cd extensions && ./build.sh` builds and installs them (bun). To drive a
plugin through these hooks from a script, see
`cargo run -p shroom-ext --example probe`.

A worked example is in [crates/ext/samples/assemblyscript](crates/ext/samples/assemblyscript):
it appends a line to the transcript every frame, counts actions, and migrates
its own state from the old shape. Bun builds it. To try a plugin without
starting the app, `cargo run -p shroom-ext --example try-plugin` runs
everything in the extensions directory through the hooks and prints what a
frame costs.

## Install (Nix)

```sh
nix run github:skyne98/shroom            # terminal app (shroom)
nix run github:skyne98/shroom#desktop    # desktop app (shroom-gpui)
nix profile install github:skyne98/shroom
```

NixOS flake: add the input `shroom.url = "github:skyne98/shroom"` (with
`shroom.inputs.nixpkgs.follows = "nixpkgs"`, and `shroom.inputs.crane.follows`
if you have crane already) and put
`inputs.shroom.packages.${system}.default` in your packages, or use
`overlays.default`. The desktop app gets a launcher entry.

The build is two derivations (crane): `packages.deps` is every dependency,
compiled from `Cargo.toml` and `Cargo.lock` alone, and the package builds
shroom's own crates on top of it. A code change rebuilds in about 30 s instead
of 4 min; only a change to the lockfile or a manifest builds the dependencies
again. Push `.#deps` to a binary cache and nobody compiles them twice. API keys come from
the environment (`DEEPSEEK_API_KEY`, `ANTHROPIC_API_KEY`, ...).

## Run

```sh
cargo run -p shroom-tui
cargo run -p shroom-gpui      # NixOS: scripts/dev.sh cargo run -p shroom-gpui
```

`scripts/dev.sh` is NixOS-only: it puts fontconfig/freetype/xkbcommon on
`PKG_CONFIG_PATH` and `LD_LIBRARY_PATH`, which gpui needs to build and launch.
The terminal client needs no system libs.

Each launch starts a fresh session; earlier ones are in the session list
(ctrl+s). `shroom --resume` (or `cargo run -p shroom-tui -- --resume`) opens
the most recently used session of the current directory instead.

```sh
shroom --help          # every flag, as clap renders it
shroom --version       # shroom 0.1.0
shroom --resume        # -r: the last session of this directory
shroom --resume 42     # that session; a restart into a new binary uses this
shroom-gpui --gallery  # the window's component gallery, instead of a chat
```

A new binary on disk (`nixos-rebuild switch`, `cargo build`) is picked up on its
own: shroom watches the file it was started from, and once nothing is running
and the prompt is empty it replaces itself with the new one, on the same
session.

The window is compact by default, using Material's density scale as Flutter
does on desktops: lists, fields, chips and buttons are 8 px shorter, with the
same type, icons and side padding, and mouse targets are the controls'
own size. Dialogs and menus keep their full size. `/density` (or the
palette) cycles compact, default and comfortable; the choice is remembered.

## Mouse

Both frontends take the pointer the same way, since the frame carries the
targets:

- a folded step lifts to a band under the pointer, its mark in the accent;
  a click opens that step alone (another click on its `▾` header folds it
  back), and the pointer anywhere in the opened step lifts its header.
  ctrl+o opens every step;
- in an opened step each tool call shows what it returned, compactly: the
  first line of its output and how many more lines there are (`⎿ test a ... ok
  +40 lines`). A click on the call or that line shows all of it, up to 40
  lines with the middle cut out of longer ones; another click folds it back;
- a code panel lights its `copy` button from anywhere over the block; clicking
  the head copies the code (the terminal sends it as OSC 52, so it works over
  ssh), clicking the code itself selects a line;
- dragging selects transcript text, ctrl+c copies the selection; the wheel
  scrolls what is under it. In a terminal, shift+drag still selects the
  terminal's own way, and scrolling is a step rather than a glide (a grid has
  no pixels to slide over; the window still glides).
- folding or opening a step while scrolled up keeps it where it is on screen;
  ctrl+o keeps the top of the view in place.
- the terminal adds a few [tachyonfx](https://ratatui.rs/ecosystem/tachyonfx/)
  flourishes: popups sweep open and dissolve away over a dimmed screen, the
  working line shimmers, and an update restarts with a dissolve.
  `SHROOM_REDUCED_MOTION=1` turns them off.
- in a list popup the pointer highlights a row and a click picks it; a click
  outside closes it. The welcome screen's example tasks are clickable too.
- the status bar's right side is three controls: the session name (ctrl+s),
  the model (ctrl+l) and its thinking level (ctrl+t); the one under the
  pointer is underlined.
- the usage card closes with its `×` (`/usage` shows it again).
- in a terminal, a mouse selection also goes to the primary selection and a
  middle click pastes it (wl-clipboard or xclip). Hovering a scrollbar shows
  its track.

## Keys worth knowing

- **enter** sends; **shift+enter**, **alt+enter** or **ctrl+j** (for
  terminals that can't tell shift+enter apart) start a new line.
- **alt+↑ / alt+↓** step through this session's earlier prompts; past the
  newest, what you were typing comes back.
- In lists: **pgup/pgdn** page, **home/end** jump, **ctrl+u** clears the
  filter.
- Editing works as in a browser textarea: **ctrl+←/→** move by word,
  **shift** with any motion selects (**ctrl+shift+←/→** by word,
  **shift+home/end**, **ctrl+shift+home/end** to either end),
  **ctrl+backspace / ctrl+delete** delete a word, **shift+delete** cuts the
  selection. The readline keys **alt+b / alt+f / alt+d** work too.
- **ctrl+c** copies the selection (else clears the box; twice quits);
  **ctrl+shift+c** and **ctrl+insert** only copy. **ctrl+v**,
  **ctrl+shift+v** and **shift+insert** paste.
- A pasted or dropped image goes in at the caret as `[Image #1]`, and the
  model sees it right there in the message; backspace or delete takes the
  token and the image together (ctrl+z brings them back).
- **f1** lists every key.

Terminals keep some ctrl+shift keys for themselves (kitty: copy, tabs,
scrolling, font size). shroom sets the kitty user variable `shroom` while it
runs, so kitty.conf can hand them over only then:

```
map --when-focus-on var:shroom kitty_mod+c copy_or_noop
map --when-focus-on var:shroom kitty_mod+z
map --when-focus-on var:shroom kitty_mod+left
map --when-focus-on var:shroom kitty_mod+right
map --when-focus-on var:shroom kitty_mod+up
map --when-focus-on var:shroom kitty_mod+down
map --when-focus-on var:shroom kitty_mod+home
map --when-focus-on var:shroom kitty_mod+end
map --when-focus-on var:shroom kitty_mod+delete
map --when-focus-on var:shroom kitty_mod+backspace
```

## Terminal integration

- The title shows the session, with `✻` while the model works. A run that
  finishes while the terminal is unfocused rings the bell and sends a
  desktop notification (OSC 777, or OSC 9 on kitty and iTerm).
- Frames are drawn as synchronized updates, so nothing tears.
- Copying uses OSC 52 (wrapped for tmux), plus wl-copy/xclip/pbcopy on a
  local display. Pasting tries wl-paste, xclip, xsel and pbpaste, each with
  a timeout.
- The theme paints its own background; `SHROOM_TRANSPARENT=1` lets the
  terminal's show through.
- Short notices (`✓ copied`) go after about 3 s, others after 8 s.
