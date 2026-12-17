# Skills extension — plan

Status: implemented in the host (crates/ext/src/skills.rs, plus the skills plugin in extensions/skills). The bundled Phase 1 below is superseded by that host route; the rest describes the shipped semantics. Grounded in the current host (crates/ext,
crates/ui/src/chat.rs) and the two shipped extensions (extensions/tasks,
extensions/goal).

## What a skill is here

A skill is a directory containing a SKILL.md, following the open Agent
Skills format so skills written for Claude Code / pi drop in unchanged:

    my-skill/
      SKILL.md          frontmatter: name (required), description (required),
                        optional disable-model-invocation, license, metadata
                        —— then the instruction body
      scripts/  references/  assets/     optional, read on demand

Rules borrowed from the spec: name is [a-z0-9-], <=64 chars, matches the
directory; description says what it does AND when to use it, <=1024 chars.
Progressive disclosure in three levels: name+description always visible,
SKILL.md body loaded on activation, resource files loaded only when asked.

## The hard constraint (decides the architecture)

Plugins are sandboxed Extism wasm: Manifest::new + Plugin::new(manifest,
vec![], true) — no host functions, no allowed_paths. A plugin cannot scan
the filesystem or read a SKILL.md. Also, ctx built by plugin_ctx
(crates/ui/src/chat.rs) today is only {session, now}: session is
project_key(cwd) lossily encoded (--home-fox-x--), so the plugin cannot
even recover the project path, and cwd() moves when the agent cds.

So discovery and reading must be host work, at least eventually. The plan
is phased so something useful ships with zero host changes first.

## Phase 1 — bundled skills, pure extension (no host change)

Skills live in-repo and are compiled into the wasm at build time, exactly
like tasks/goal ship as AssemblyScript. Users cannot add their own yet;
this validates the UX/API before touching the host.

Files:
- extensions/skills/bundled/<name>/SKILL.md — seed skills in the repo
  (dogfood candidates: a write-the-plan skill, a review-the-diff skill).
- extensions/skills/codegen.ts — bun script run by build.sh before asc:
  scans bundled/, parses the frontmatter subset (name/description),
  validates (regex, lengths, name==dir, body cap), emits skills-data.ts
  (name/description/body/resources as string constants). Generated file
  is gitignored; a bad skill fails the build loudly, never silently.
- extensions/skills/skills.ts — the plugin (~500 lines, modelled on
  tasks.ts: per-session slot map keyed by ctx.session, KEEP_SLOTS prune,
  cached shroom_state string, stateChanged() discipline).
- extensions/build.sh — add skills to the default list; run codegen first.
- extensions/skills/probe.txt — scripted test via
  cargo run -p shroom-ext --example probe (functions/call/command/
  remind/panel verbs), same as tasks/goal testing.

Hooks used (all existing, no host change):
- shroom_functions: docs (small, static — explains the API, NOT the
  catalog) + names [skills.list, skills.load, skills.read, skills.unload].
  Catalog-in-docs was rejected: it would tax every session's system
  prompt forever; the catalog rides shroom_remind instead (below).
- shroom_call (model, via its js tool):
    skills.list()            -> [{name, description, scope, active}]
    skills.load({name})      -> marks active for the session, returns
                                {name, body, resources[]} (level 2)
    skills.read({name,path}) -> one resource file's text (level 3),
                                size-capped, binary rejected
    skills.unload({name})    -> deactivate for the session
  All replies via sdk reply.ok/fail; errors name the skill and choices.
- shroom_command: one menu entry, /skills (like /tasks and /goal; a
  per-skill /<name> entry is impossible dynamically because
  shroom_commands is asked once at plugin load).
    /skills                  card: every skill, desc, scope, active mark
    /skills <name> [args]    send{}: starts a run whose prompt is the
                             skill body (+ args: if the body uses $ARGUMENTS
                             it is substituted, else the args are appended),
                             note 'skill: <name>' shown in the transcript
    /skills off <name>|all   deactivate
- shroom_remind: first run of a session -> the catalog (name + desc,
  one line each— the level-1 disclosure); later runs -> only active
  skill names, so it stays cheap. A per-session flag in state.
- shroom_panel: one line per active skill above the composer
  ('skill plan'), clicking opens /skills (panel reply (line, opens)).
- shroom_init/shroom_state: persist per-session active sets; bundled
  catalog itself is code, not state.

Trust note for phase 1: bundled skills are this repo's code, reviewed
like the extension itself. No new surface.

## Phase 2 — disk skills (small host change)

The point of the format: users and projects drop in SKILL.md dirs.

Host (Rust, crates/ext + crates/ui/src/chat.rs):
1. plugin_ctx gains cwd (lossless). Sessions already track it
   (Chat::cwd, switch_project on AgentUpdate::Cwd), so this is a few
   lines and other plugins benefit too.
2. Catalog scan where the host loads plugins: walk skill roots, parse
   frontmatter (hand-rolled subset parser — name/description/
   disable-model-invocation only; no new YAML dep), in precedence order
   project > user > bundled-name-collision loses. Candidate roots:
     <cwd>/.shroom/skills/            (shroom-native, mirrors .shroom/)
     $XDG_DATA_HOME/shroom/skills/    (beside extensions/)
     optionally ~/.agents/skills/, <cwd>/.agents/skills/ for compat
   Catalog rides the existing ctx extra mechanism:— ctx.skills =
   [{name, description, dir, scope}] on remind/call/command/panel.
   Refresh per run start; a new skill appears next run, no restart
   (consistent with the watcher philosophy). Bad skills are skipped
   with the same never-fail-the-host posture as bad plugins.
3. Plugin merges host catalog over its bundled one (host dir wins a
   name collision), unchanged hook logic otherwise.

## Phase 3 — reading bodies/resources from disk (one host function)

skills.load for a disk skill needs its body. Options, in preference:
a. One Extism host Function in crates/ext (namespace shroom, e.g.
   shroom_read_file) registered at Plugin::new, gated to paths under
   catalogued skill dirs, rejecting .. escapes and symlinks out of the
   root, capped size (64 KB/read), under the existing 2s hook timeout.
   AS side declares it in sdk/io.ts style. Lazy, exact, and skills.read
   reuses it. This is the only genuinely new host surface.
b. Fallback if (a) plumbing fights back: host puts bodies into
   ctx.skillBody— rejected as primary design: the host would have to
   special-case skills.load arguments in generic code.

Security model (write it in extensions/README when shipping): a skill
is instructions, i.e. prompt-injection surface. Project-local skills in
a cloned repo are untrusted input— catalogued and visible, activatable
by user (/skills <name>) or model (skills.load) but never auto-run:
scripts inside a skill execute only if the model chooses to run them
with its normal tools, as with any text it reads. Activation is always
visible: panel line + transcript note + list mark. Fields the host
cannot enforce (allowed-tools) are not advertised v1.

## Semantics decisions baked in

- One /skills namespace, not /<skill> commands (host asks commands once).
- disable-model-invocation: true (Claude's field name, reused): model
  may not skills.load it; user /skills <name> still may. skills.list
  shows it marked user-only.
- Active = per session, until unload or session end (tasks pattern).
- Body is sent once (load reply or /skills send prompt); remind carries
  names only thereafter — token cost stays O(active skills), not
  O(catalog) per run. Compaction survival is the transcript's job, as
  with /goal objectives.
- Name collisions: project > user > bundled, shown once with scope.

## Milestones

M1 (this repo, no host change): codegen + skills.ts + 1-2 seed bundled
skills + build.sh + probe tests + extensions/README section. Done when:
/skills lists seeds, /skills <name> starts a run carrying the body,
the model can skills.load/skills.read mid-run, panel shows actives.

M2 (host): cwd in plugin_ctx + catalog scan + ctx.skills + precedence +
Rust tests (tempdir fixtures: scan, parse, precedence, skip-bad).

M3 (host): gated read host-function + traversal/symlink/size tests +
probe coverage for disk skills end-to-end.

M4 (polish, only if wanted): $ARGUMENTS done in M1; revisit per-skill
slash commands only if the host gains dynamic commands; skills for
mesh-shared sessions are already free (session-keyed state).

## Open questions (need a human call before M2)

1. Ship M1 alone first, or go straight to M2/M3? Disk skills are the
   actual point of the format; M1 mainly de-risks UX.
2. Roots: .shroom/skills only, or also .agents/skills (+ ~/.agents/)
   for Claude/pi compatibility?
3. May the model self-activate any skill (skills.load), or user-only
   activation in v1?
4. Seed bundled skills: which 1-2? (write-a-plan fits this repo's
   design-note habit; review-the-diff is the other obvious dogfood.)