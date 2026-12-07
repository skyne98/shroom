# shroom's extensions

Two extensions that ship with shroom, in AssemblyScript, and the SDK they share.
`./build.sh` builds them with bun and installs them into
`$XDG_DATA_HOME/shroom/extensions`; a running shroom loads the new build within
a quarter second, its state carried over.

## tasks

A task list the model keeps while it works, one per session. In its `js` tool
the model calls `tasks.create`, `tasks.update`, `tasks.list` and `tasks.get`
(after Claude Code's task tools: statuses pending → in_progress → completed, or
deleted; tasks can wait on others, cycles refused; every call is checked whole
before anything changes). The panel above the message box shows the task in
progress and the tally. If the model leaves the list alone for 3 runs (1 while a
task is in progress), its next message carries a reminder with the open tasks.

`/tasks` shows the list; `/tasks add <subject>`, `done <id>`, `drop <id>`,
`clear` change it.

## goal

`/goal <objective>` sets the session's goal and starts on it. After each run
that ends well the next starts by itself, with Codex's continuation prompt (the
objective as untrusted data, the budget, a completion audit), until:

- the model proves it done: `goal.complete({id, evidence})`;
- the model reports the same blocker in 3 runs in a row: `goal.block({id, reason})`;
- 500 runs on its own (`/goal runs <n>` sets it for one goal, `default`
  puts it back), 3 runs in a row without a tool call, or the token budget
  (then one last run to wrap up);
- you stop a run (esc), or one fails.

`/goal` shows its state and the earlier goals; `/goal pause`, `resume`,
`clear`, `runs <n>`, `budget <500k|2M|off>`.

## SDK

`sdk/`: `json.ts` (a value tree, parser and writer), `io.ts` (input and output
as UTF-8, and the `abort` every build uses), `reply.ts` (the replies shroom
reads), `text.ts`. To test without the app:

```sh
NO_INSTALL=1 ./build.sh
mkdir -p /tmp/x && cp build/tasks.wasm /tmp/x
cargo run -p shroom-ext --example probe -- /tmp/x script.txt
```
