# A session on the mesh

A session is two things at once: **what the model sees** (the records in
`<conversations>/<doc>.log`) and **what the user sees** (the rendered
transcript, `Doc::body`). Sharing a session means sharing both, live, with
every app that opens it — and never losing an append to a race.

## The mesh

Three mycelium streams, one tag each. Nothing in them is shroom-specific
except the JSON shapes.

| stream | tag | entries |
| --- | --- | --- |
| `sessions` | `shroom.sessions` | one announcement per session: `{key, title, project}` |
| `session/<key>/view` | `shroom.view` | `View` ops: `{"op":"set","text":…}`, `{"op":"append","text":…}`, `{"op":"cut","len":…}` |
| `session/<key>/log` | `mycelium_agents::log` | `transcript::Record` JSON lines — mycelium-agents' own stream, unchanged |

`key` is `<device>.<doc>`: the device that made the session, and the
document id it has there. Session ids are per-device small integers, so the
pair is what makes them unique on the mesh.

The log is *mycelium-agents'* stream and stays exactly theirs, so their app
reads shroom's sessions and shroom reads theirs. A rewind or a compaction
rewrites the conversation, which an append-only stream cannot unsay, so the
one addition is a record they do not know:

```json
{"kind":"rewrite","records":[ … ]}
```

Their parser skips the line (their history stays longer until they add it);
shroom's `transcript::messages` folds it as "the conversation from here is
exactly these records", which makes the shared log read the same on every
device no matter how many rewinds it saw.

## Who writes what

* Every body change is an op. The local path publishes `append`/`cut` from
  `Chat::dispatch` — the single place a user's edit becomes state; the
  mirror's own edits go through `AppendTo`/`TruncateTo`, which do not
  publish, so ops never echo.
* Every save of the conversation publishes the records that are new since
  the last save, or a `rewrite` when the conversation no longer extends it
  (a rewind, a compaction).
* Remote ops are applied to the document with the id the key maps to; remote
  records go into the conversation (and its file) only when the session is
  not running a turn here, so a run in flight is never rewritten under it.

Because every participant publishes its own ops into one totally ordered
stream, every participant converges: replaying a session's streams from
zero reproduces its state exactly. That is also how a device that was
closed for a week catches up — no cursors, no "last seen" files.

## The seam between the app and its mesh

`shroom_mesh::Link` is the whole interface (`crates/mesh/src/sync.rs`). It
starts one thread with a current-thread runtime — the node, or the
connection, is made there — and the app never awaits anything:

```rust
let link = Link::open(Where::Serve(addr, data.join("mesh")), keys);
link.share(&key, &title, &project);
link.body(&key, &transcript_so_far);
link.log(&key, &records);
while let Some(heard) = link.poll() { … }
```

Both directions carry **snapshots**, never ops: `Ask::Body` is the whole
transcript, `Heard::Body` the whole transcript. That is what makes the seam
safe — applying the same snapshot twice does nothing, and a message can
never come back as a change:

* what goes on the wire is still an op, but the driver diffs the snapshot
  against what the stream holds and appends only the new part (`append`), or
  one entry that says what replaced it (`set`, `rewrite`);
* the entries a device appended are remembered (`Synced::own`), and a replay
  that comes back through the stream is not forwarded to the app —
  otherwise a second publish would arrive as a body that undoes it;
* a stream with nothing in it yet says nothing to the app: a device that
  opens a shared session must publish its text before it can read anyone's,
  and "empty" would otherwise wipe it.

That leaves one ordering rule: nothing is published before the replay is
done (`Update::Text(_, false, _)`), so the first diff is against the truth
and not against an empty string. A body published during the replay is held
(`pending_text`) and published when it finishes.

## Configuration

`<data>/mesh.json`, or the same JSON in `SHROOM_MESH`:

```json
{"serve": "0.0.0.0:7777"}
```

serves a node at that address (its log under `<data>/mesh`), and

```json
{"join": "100.64.0.1:7777"}
```
joins one another app serves. A second app on the same machine can use the
same `serve` line: the node is already bound, so it becomes a client of it.
`<data>/device` holds this device's 16 hex digits, made once.

## Discovery

`sessions` is read from the start. A key this device does not have becomes
a new local document (`Action::New`, renamed to the announced title),
with its key written to the store as `Slot::Shared` (`<doc>.shared`) — so
the key↔document map lives in the sessions themselves, not in an index
that can go stale.

## Off

Nothing in this file happens unless a mesh is configured (see above). Without
it, shroom keeps its sessions in files exactly as before: `Chat::poll` looks
for the config once, and a data directory without it is as local as it ever
was.
