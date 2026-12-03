# A test extension, in AssemblyScript

Every frame it adds one line to the bottom of the transcript:

    [asm-ext] 42 frames, 7 actions

It counts the actions it is handed and passes them on unchanged, and it keeps
both counters as its state, so a rebuild (or a restart) carries them over. The
state it starts from may be an older shape: v1 was a bare number of frames.

## Building

    ./build.sh

That installs the compiler with `bun` (pinned by `bun.lock`), compiles
`src/plugin.ts`, and installs `build/asm-ext.wasm` into
`${XDG_DATA_HOME:-~/.local/share}/shroom/extensions`, where shroom looks for
extensions. It is live within a quarter second -- no restart, no rebuild of the
app. Remove that file to stop it running; `state/asm-ext.json` next to it is
kept (and handed to whatever replaces it).

`bun install` on its own is enough for an editor: the build script does it too.

`/asm-demo` — in the ctrl+p menu, or typed — puts a card on screen with the
two counters on it; esc closes it.

## Trying it without the app

    cargo run -p shroom-ext --example try-plugin

From the repository root: it loads every plugin in the extensions directory,
runs a few frames and an action through the hooks, prints what came back, what
a frame costs with a couple of thousand lines of transcript, and what each
command answers, then writes the state down. Running it twice shows the counters carried over; editing the
state file to the v1 shape (`42`) and running again shows the migration.

## How it talks to shroom

The hooks are JSON in, JSON out, and all of them are optional:

| export | when |
| --- | --- |
| `shroom_init(old)` | once, at load, with the state the last instance handed on, or `null`. Returning non-zero refuses to start. |
| `shroom_view(view)` | every frame; the reply replaces the view (an empty reply keeps it) |
| `shroom_action(action)` | every action; `null` in the reply drops it |
| `shroom_state()` | the state to hand on: every couple of seconds, on replace and at quit |
| `shroom_commands()` | once, at start: the commands it adds to the menu, `[{"name","about"}]` |
| `shroom_command({"name","args"})` | when one is run: the card to show, `{"title","lines"}` |

Two things are worth knowing before writing another one:

- **The plugin's own memory is not the host's.** extism keeps the kernel's
  memory, and a plugin reads and writes it through `input_load_u8`,
  `store_u8`, `alloc` and friends -- a byte or a u64 at a time. That is why
  `copy()` here moves eight bytes a call, and why rewriting a whole view has a
  price worth measuring (see the example).
- **JSON in, JSON out means the whole payload is copied.** A view is
  `{"title":..,"rows":[..],"status":..,"prompt":..,"transcript":[..]}`, in that
  order, so appending a line is: copy everything up to the closing `]}`, add
  `, "<line>"` (a bare `"<line>"` when the transcript is empty), close. No
  JSON parser needed, and nothing else in the view is disturbed.

The compiler wants an `abort` of its own (`--use abort=src/plugin/abort`);
left out, the module imports `env.abort`, which the host does not provide and
the plugin would not load.
