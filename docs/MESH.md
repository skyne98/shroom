# A session on the mesh

A session is two things at once: **what the model sees** (the records in
`Slot::Log`) and **what the user sees** (the rendered transcript,
`Doc::body`). Sharing a session means sharing both, live, with every app
that opens it — and never losing an append to a race.

## Where sessions live

Sessions are always kept in a durable local Mycelium node under
`<data>/mycelium`, whether or not a mesh is configured. There are no
session files to migrate by hand: the old `<project>/conversations/*` files
(and `models/*.json`) are imported once at startup, verified, and removed.

Each project gets one Mycelium map, named from a hash of the project path.
The map holds a session's slots as `<doc>.<extension>`:

| slot | extension | contents |
| --- | --- | --- |
| `Document` | `.doc` | the rendered document (title and transcript) as JSON |
| `Conversation` | `.json` | the conversation the model sees, exactly as sent |
| `Live` | `.live` | a run in flight, until its answer joins the session |
| `Log` | `.log` | the conversation as transcript records |
| `Shared` | `.shared` | the session's key on the mesh; its presence means "shared" |
| `Model` | `.model` | the model and thinking level the session last used |

The last-used timestamp is stored beside the document (`<doc>.used`).

## App state lives on Mycelium too

Everything else the app keeps is in the same local Mycelium node, in the
`shroom.app` map, and is replicated when a mesh is configured through the
`shroom.shared.state` map. Values are last-writer-wins envelopes with
device/timestamp tie-breaking, including tombstones, so offline devices
converge. The keys are:

| key | contents |
| --- | --- |
| `settings` | model pick, effort, thinking, sidebar, density and compaction models (JSON) |
| `model:<session key>` | the selected model and thinking for one shared session |
| `keys` | provider API keys entered in the app (JSON object) |
| `limits` | per-model context limits (JSON) |
| `providers` / `models` / `models_at` | custom providers and the cached models.dev catalog |
| `claude` | Claude subscription auth |
| `ext/<name>.wasm` | extension wasm bytes |
| `ext-state/<id>` | extension-saved state |
| `image/<hash>.<ext>` | prepared image bytes (content-addressed) |
| `agent/<scope>/<id>` | persisted subagent snapshots for a session |
| `timing` | local action telemetry |

Bootstrap values that belong to this device alone live in the local
`shroom.local` map: `device`. Legacy files (`settings.json`,
`keys.env`, `providers.json`, `models.json`, `claude.json`,
`extensions/`, `images/`, `sessions/`, `device`, project
`conversations/` and `models/`, and project `agents/`) are imported
once at startup and removed; an old `mesh.json` is simply deleted.

Git snapshots used for rewind and the external `agy` home are local
working state, not shared app state; they live under
`<data>/mycelium/checkpoints` and `<data>/mycelium/agy`.

## The mesh

When Shroom finds its tailnet through Tailscale, every session becomes
shared automatically — sessions
already in the store are announced when the mesh opens, and sessions created
later are announced immediately. The same session also appears on three
Mycelium streams, one tag each. Nothing in them is shroom-specific except
the JSON shapes.

| stream | tag | entries |
| --- | --- | --- |
| `sessions` | `shroom.sessions` | one announcement per session: `{key, title, project}` |
| `session/<key>/view` | `shroom.view` | `View` ops: `{"op":"set","text":…}` and `{"op":"append","text":…}` |
| `session/<key>/log` | `mycelium_agents::log` | `transcript::Record` JSON lines — mycelium-agents' own stream, unchanged |
| `shroom.shared.state` | (key/value map) | app state from the table above, replicated live |

`key` is `<device>.<project>.<doc>`: the device that made the session,
the project it lives in on that device, and the document id. Document ids
are per-project small integers, so all three parts matter. Sessions created
before project names were added keep their old `<device>.<doc>` key; both
forms are followed and displayed the same way. `project` in an announcement
is informational — the receiving app opens a newly discovered session in
its current project.

The log is *mycelium-agents'* stream and stays exactly theirs, so their app
reads shroom's conversation logs and shroom reads theirs. A rewind or a compaction
rewrites the conversation, which an append-only stream cannot unsay, so the
one addition is a record they do not know:

```json
{"kind":"rewrite","records":[ … ]}
```

`transcript::messages` folds it as "the conversation from here is exactly
these records"; mycelium-agents folds it the same way, so the shared log
reads the same on every device no matter how many rewinds it saw.

## Who writes what

* Every body change is a `View` snapshot across the seam. The driver diffs
  it against what the stream holds: a prefix extension becomes one
  `append`; anything else (a rewind or replacement) becomes one `set`.
  The mirror's own edits go through `AppendTo`/`TruncateTo`, which do not
  publish, so remote changes never echo back.
* Every save of the conversation publishes a `Record` snapshot. The driver
  folds existing rewrites, compares the conversation messages, does nothing
  for metadata-only differences, appends only the new tail for an exact
  extension, and writes one `rewrite` when the conversation no longer
  extends the stream. A rewrite in the stream is therefore never repeated by
  every later save.
* Remote text and records are applied only when the session is not running
  a turn here, so a run in flight is never rewritten under it.

Because every participant publishes its own snapshots into one totally
ordered stream, every participant converges: replaying a session's streams
from zero reproduces its state exactly. That is also how a device that was
closed for a week catches up — no cursors, no "last seen" files.

## The seam between the app and its mesh

`shroom_mesh::Link` is the whole interface (`crates/mesh/src/sync.rs`).
It starts one thread with a current-thread runtime — the node, or the
connection, is made there — and the app never awaits anything:

```rust
let at = Where::Tailnet(data.join("mycelium").join("mesh"));
let link = Link::open_shared(at, keys, app);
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
  against what the stream holds and appends only the new part (`append`),
  or one entry that says what replaced it (`set`, `rewrite`);
* the entries a device appended are remembered per stream, and a replay
  that comes back through the stream is not forwarded to the app — even
  when the replay ends on this device's own entry after an earlier remote
  one, the earlier remote change is still delivered;
* failed appends are kept pending and retried, rather than advancing what
  the device believes the stream holds;
* a stream with nothing in it yet says nothing to the app: a device that
  opens a shared session publishes its non-empty local text and log before
  it reads anyone's, and "empty" would otherwise wipe it.

That leaves one ordering rule: nothing is published before the replay is
done (`Update::Text(_, false, _)`), so the first diff is against the truth
and not against an empty string. A body or log published during the replay
is held (`pending_text`, `pending_records`) and diffed when it finishes.
Replay errors are retried rather than silently disabling the session.

## Configuration: none

With Tailscale running and logged in, Shroom needs no configuration. It
opens itself as a Mycelium app (`mycelium::App`): Mycelium itself discovers
this machine and the other online machines on the tailnet, derives the shared
cluster secret and port from the app name, probes the other machines, joins
an existing Shroom node, or serves one itself if none exists (its log under
`<data>/mycelium/mesh`). Another app on the same machine connects to the
local node. If Tailscale is not running, Shroom stays local and retries in
the background until Tailscale comes up.

Discovery and sync use Mycelium's authenticated QUIC streams inside the
tailnet. The tailnet itself (WireGuard and Tailscale ACLs) is the trust
boundary: anyone on the tailnet who runs Shroom can join. When two machines
start together, the lowest tailnet address keeps serving and the other
becomes its client.

The local `device` entry in `shroom.local` holds this device's 16 hex
digits, made once (a legacy `<data>/device` file is imported and removed).
There is no network configuration to set: tests use the loopback
`Where::Serve` / `Where::Join` forms directly.

## Discovery

`sessions` is read from the start. A key this device does not have becomes
a new local document (`Action::New`, renamed to the announced title),
with its key written to the store as `Slot::Shared` — so the
key↔document map lives in the sessions themselves, not in an index that can
go stale. Every local session is announced automatically; session names,
bodies, logs and model picks all follow the mesh. A device's own deleted
sessions are not resurrected by a replay.

## Off

Without Tailscale running, no stream is opened and nothing leaves the
machine, but sessions and app state still use the durable local Mycelium
node described above. When Tailscale comes up, Shroom automatically joins
the tailnet mesh without restarting: it announces every existing session and
starts mirroring app state and sessions onto streams.
