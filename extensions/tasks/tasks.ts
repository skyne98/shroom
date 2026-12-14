// tasks: a task list the model keeps while it works, shown above the
// message box. Claude Code's task tools, adapted to shroom's one js tool:
// the model calls tasks.create / tasks.update / tasks.list / tasks.get
// from its programs, the user sees the list (/tasks) and can change it.
//
// Each session has its own list (the ctx names the session), kept in the
// plugin's state, so it survives compaction, a reload and a restart.

import { Json, parse, stringify, ARR, NUM, OBJ, STR } from "../sdk/json";
import { inputJson, output, outputJson } from "../sdk/io";
import { card, fail, nothing, ok, panel, remind } from "../sdk/reply";
import { afterFirstWord, clip, firstWord, neutral, oneLine, plural } from "../sdk/text";

const VERSION = 1;
/// Runs without the task functions before the model is shown its list again.
const REMIND_EVERY = 3;
/// The same while a task is in progress: a stale "in progress" is the
/// common slip, so it is caught after one run.
const REMIND_ACTIVE = 1;
/// Tasks a reminder echoes at most.
const REMIND_MAX = 10;
/// Sessions kept; the least recently touched go first.
const KEEP_BOARDS = 200;

const PENDING = "pending";
const ACTIVE = "in_progress";
const DONE = "completed";
const DELETED = "deleted";

class Task {
  id: i32 = 0;
  subject: string = "";
  description: string = "";
  /// What the panel shows while it runs ("Running the tests").
  activeForm: string = "";
  status: string = PENDING;
  /// Ids this one waits on.
  blockedBy: Array<i32> = new Array<i32>();
  created: f64 = 0;
  updated: f64 = 0;
}

class Board {
  next: i32 = 1;
  tasks: Array<Task> = new Array<Task>();
  /// Runs since the model last used the task functions.
  idle: i32 = 0;
  touched: f64 = 0;
}

let boards = new Map<string, Board>();

// --- the list ---------------------------------------------------------------

function sessionOf(ctx: Json | null): string {
  if (ctx == null) return "default";
  const key = ctx.str("session");
  return key.length > 0 ? key : "default";
}

function nowOf(ctx: Json | null): f64 {
  return ctx == null ? 0 : ctx.num("now");
}

function boardOf(ctx: Json | null): Board | null {
  const key = sessionOf(ctx);
  return boards.has(key) ? boards.get(key) : null;
}

function boardFor(ctx: Json | null): Board {
  const key = sessionOf(ctx);
  if (boards.has(key)) return boards.get(key);
  const board = new Board();
  board.touched = nowOf(ctx);
  boards.set(key, board);
  prune();
  return board;
}

/// Drops the least recently touched sessions past KEEP_BOARDS.
function prune(): void {
  while (boards.size > KEEP_BOARDS) {
    const keys = boards.keys();
    let oldest = keys[0];
    for (let i = 1; i < keys.length; i++) {
      const touched = boards.get(keys[i]).touched;
      const oldestTouched = boards.get(oldest).touched;
      if (touched < oldestTouched) oldest = keys[i];
    }
    boards.delete(oldest);
  }
}

function find(board: Board, id: i32): Task | null {
  for (let i = 0; i < board.tasks.length; i++) {
    if (board.tasks[i].id == id) return board.tasks[i];
  }
  return null;
}

function isOpen(task: Task): bool {
  return task.status == PENDING || task.status == ACTIVE;
}

/// The tasks this one still waits on (a finished or deleted one no longer
/// holds it up).
function waitsOn(board: Board, task: Task): Array<i32> {
  const ids = new Array<i32>();
  for (let i = 0; i < task.blockedBy.length; i++) {
    const other = find(board, task.blockedBy[i]);
    if (other != null && isOpen(other)) ids.push(other.id);
  }
  return ids;
}

/// Tasks that wait on this one.
function blocks(board: Board, id: i32): Array<i32> {
  const ids = new Array<i32>();
  for (let i = 0; i < board.tasks.length; i++) {
    const task = board.tasks[i];
    if (task.status != DELETED && task.blockedBy.includes(id)) ids.push(task.id);
  }
  return ids;
}

/// Whether following blockedBy from start reaches target.
function reaches(board: Board, start: i32, target: i32): bool {
  const stack = new Array<i32>();
  const seen = new Array<i32>();
  stack.push(start);
  while (stack.length > 0) {
    const id = stack.pop();
    if (id == target) return true;
    if (seen.includes(id)) continue;
    seen.push(id);
    const task = find(board, id);
    if (task == null) continue;
    for (let i = 0; i < task.blockedBy.length; i++) stack.push(task.blockedBy[i]);
  }
  return false;
}

function counts(board: Board): Array<i32> {
  let done = 0;
  let total = 0;
  for (let i = 0; i < board.tasks.length; i++) {
    const task = board.tasks[i];
    if (task.status == DELETED) continue;
    total++;
    if (task.status == DONE) done++;
  }
  return [done, total];
}

function openCount(board: Board): i32 {
  let n = 0;
  for (let i = 0; i < board.tasks.length; i++) if (isOpen(board.tasks[i])) n++;
  return n;
}

function ids(list: Array<i32>): string {
  const parts = new Array<string>();
  for (let i = 0; i < list.length; i++) parts.push("#" + list[i].toString());
  return parts.join(", ");
}

/// An id the model (or the user) wrote: 3, "3" or "#3"; -1 when it is none.
function idOf(value: Json | null): i32 {
  if (value == null) return -1;
  if (value.kind == NUM) return <i32>value.n;
  if (value.kind == STR) {
    let text = value.s.trim();
    if (text.startsWith("#")) text = text.substring(1);
    if (text.length == 0) return -1;
    for (let i = 0; i < text.length; i++) {
      const c = text.charCodeAt(i);
      if (c < 48 || c > 57) return -1;
    }
    return I32.parseInt(text);
  }
  return -1;
}

function isStatus(status: string): bool {
  return status == PENDING || status == ACTIVE || status == DONE || status == DELETED;
}

// --- JSON in and out --------------------------------------------------------

function taskJson(board: Board, task: Task, full: bool): Json {
  const out = Json.newObj().setNum("id", task.id).setStr("subject", task.subject).setStr("status", task.status);
  if (task.activeForm.length > 0) out.setStr("activeForm", task.activeForm);
  if (full && task.description.length > 0) out.setStr("description", task.description);
  if (full) {
    out.set("blockedBy", Json.ofInts(task.blockedBy));
    out.set("blocks", Json.ofInts(blocks(board, task.id)));
  }
  const waiting = waitsOn(board, task);
  if (isOpen(task) && waiting.length > 0) out.set("waitsOn", Json.ofInts(waiting));
  return out;
}

function stateJson(): Json {
  const all = Json.newObj();
  const keys = boards.keys();
  for (let k = 0; k < keys.length; k++) {
    const board = boards.get(keys[k]);
    const tasks = Json.newArr();
    for (let i = 0; i < board.tasks.length; i++) {
      const task = board.tasks[i];
      tasks.push(
        Json.newObj()
          .setNum("id", task.id)
          .setStr("subject", task.subject)
          .setStr("description", task.description)
          .setStr("activeForm", task.activeForm)
          .setStr("status", task.status)
          .set("blockedBy", Json.ofInts(task.blockedBy))
          .setNum("created", task.created)
          .setNum("updated", task.updated),
      );
    }
    all.set(
      keys[k],
      Json.newObj().setNum("next", board.next).setNum("idle", board.idle).setNum("touched", board.touched).set("tasks", tasks),
    );
  }
  return Json.newObj().setNum("v", VERSION).set("boards", all);
}

function loadState(state: Json): void {
  boards = new Map<string, Board>();
  if (state.kind != OBJ || state.int("v") != VERSION) return;
  const all = state.get("boards");
  if (all == null || all.kind != OBJ) return;
  for (let k = 0; k < all.keys.length; k++) {
    const saved = all.items[k];
    if (saved.kind != OBJ) continue;
    const board = new Board();
    board.next = max(1, saved.int("next", 1));
    board.idle = saved.int("idle");
    board.touched = saved.num("touched");
    const tasks = saved.list("tasks");
    for (let i = 0; i < tasks.length; i++) {
      const t = tasks[i];
      const task = new Task();
      task.id = t.int("id");
      task.subject = t.str("subject");
      task.description = t.str("description");
      task.activeForm = t.str("activeForm");
      task.status = isStatus(t.str("status")) ? t.str("status") : PENDING;
      const blockedBy = t.list("blockedBy");
      for (let b = 0; b < blockedBy.length; b++) task.blockedBy.push(<i32>blockedBy[b].n);
      task.created = t.num("created");
      task.updated = t.num("updated");
      if (task.id > 0 && task.subject.length > 0) board.tasks.push(task);
      if (task.id >= board.next) board.next = task.id + 1;
    }
    boards.set(all.keys[k], board);
  }
}

// --- what the model calls ---------------------------------------------------

const DOCS = [
  "Task list (the tasks extension), in js; ids are numbers:",
  "tasks.create(task | [task, ...]) -> the new tasks; task: \"subject\" or {subject, activeForm?, description?, blockedBy?: [ids]}",
  "tasks.update(id, {status?, subject?, activeForm?, description?, addBlockedBy?, removeBlockedBy?}) -> the task; status: pending | in_progress | completed | deleted",
  "tasks.list({status?}) -> [{id, subject, status, waitsOn?}]   tasks.get(id) -> one task with blockedBy and blocks",
  "Use it for work of 3 or more steps, or when the user gives several things to do; skip it for one quick step or a question.",
  "Create the tasks up front (subject imperative: \"Run the tests\"; activeForm continuous: \"Running the tests\").",
  "Mark a task in_progress before you start it and completed the moment it is done, not in batches; only completed when fully done (tests pass, nothing partial).",
  "Add follow-ups you discover; delete ones that no longer apply. The user sees the list above the message box.",
].join("\n");

function create(board: Board, arg: Json, now: f64): i32 {
  const items = arg.kind == ARR ? arg.items : [arg];
  if (items.length == 0) return fail("tasks.create: give a task ({subject}) or a list of them");
  // Everything is checked before anything changes: one bad item, no change.
  for (let i = 0; i < items.length; i++) {
    const item = items[i];
    const at = items.length > 1 ? " (item " + i.toString() + ")" : "";
    if (item.kind == STR) {
      if (oneLine(item.s).length == 0) return fail("tasks.create: empty subject" + at);
      continue;
    }
    if (item.kind != OBJ) return fail("tasks.create: a task is a string or {subject, ...}" + at);
    if (oneLine(item.str("subject")).length == 0) return fail("tasks.create: subject is required" + at);
    const blockedBy = item.get("blockedBy");
    if (blockedBy != null) {
      if (blockedBy.kind != ARR) return fail("tasks.create: blockedBy is a list of ids" + at);
      for (let b = 0; b < blockedBy.items.length; b++) {
        const id = idOf(blockedBy.items[b]);
        const other = find(board, id);
        if (other == null) return fail("tasks.create: blockedBy #" + id.toString() + " does not exist" + at + "; create it first");
        if (other.status == DELETED) return fail("tasks.create: blockedBy #" + id.toString() + " was deleted" + at);
      }
    }
  }
  const made = Json.newArr();
  const names = new Array<string>();
  for (let i = 0; i < items.length; i++) {
    const item = items[i];
    const task = new Task();
    task.id = board.next++;
    task.created = now;
    task.updated = now;
    if (item.kind == STR) {
      task.subject = oneLine(item.s);
    } else {
      task.subject = oneLine(item.str("subject"));
      task.activeForm = oneLine(item.str("activeForm"));
      task.description = item.str("description").trim();
      const blockedBy = item.list("blockedBy");
      for (let b = 0; b < blockedBy.length; b++) {
        const id = idOf(blockedBy[b]);
        if (!task.blockedBy.includes(id)) task.blockedBy.push(id);
      }
    }
    board.tasks.push(task);
    made.push(taskJson(board, task, false));
    names.push("#" + task.id.toString());
  }
  return ok(made, "created " + names.join(", "));
}

function update(board: Board, idArg: Json | null, patch: Json | null, now: f64): i32 {
  const id = idOf(idArg);
  if (id < 0) return fail("tasks.update(id, {...}): id is a task number");
  const task = find(board, id);
  if (task == null) return fail("tasks.update: no task #" + id.toString() + " (tasks.list() shows them)");
  if (patch == null || patch.kind != OBJ) return fail("tasks.update(" + id.toString() + ", {status, ...}): the second argument says what changes");
  const known = ["status", "subject", "activeForm", "description", "addBlockedBy", "removeBlockedBy"];
  for (let i = 0; i < patch.keys.length; i++) {
    if (!known.includes(patch.keys[i])) {
      return fail("tasks.update: unknown field " + patch.keys[i] + " (known: " + known.join(", ") + ")");
    }
  }
  if (task.status == DELETED) return fail("tasks.update: #" + id.toString() + " was deleted; create a new task instead");

  // Check everything first.
  const status = patch.str("status", task.status);
  if (!isStatus(status)) return fail("tasks.update: status is pending, in_progress, completed or deleted");
  for (let i = 0; i < 3; i++) {
    const key = ["subject", "activeForm", "description"][i];
    const value = patch.get(key);
    if (value != null && value.kind != STR) return fail("tasks.update: " + key + " is a string");
  }
  if (patch.has("subject") && oneLine(patch.str("subject")).length == 0) return fail("tasks.update: subject cannot be empty");
  const removing = patch.get("removeBlockedBy");
  if (removing != null && removing.kind != ARR) return fail("tasks.update: removeBlockedBy is a list of ids");
  const adding = patch.get("addBlockedBy");
  if (adding != null && adding.kind != ARR) return fail("tasks.update: addBlockedBy is a list of ids");

  const before = task.blockedBy.slice(0);
  if (removing != null) {
    for (let i = 0; i < removing.items.length; i++) {
      const at = task.blockedBy.indexOf(idOf(removing.items[i]));
      if (at >= 0) task.blockedBy.splice(at, 1);
    }
  }
  if (adding != null) {
    for (let i = 0; i < adding.items.length; i++) {
      const other = idOf(adding.items[i]);
      let problem = "";
      const found = find(board, other);
      if (other == id) problem = "a task cannot wait on itself";
      else if (found == null) problem = "#" + other.toString() + " does not exist";
      else if (found.status == DELETED) problem = "#" + other.toString() + " was deleted";
      else if (reaches(board, other, id)) problem = "#" + other.toString() + " already waits on #" + id.toString() + " (that would be a cycle)";
      if (problem.length > 0) {
        task.blockedBy = before;
        return fail("tasks.update: " + problem);
      }
      if (!task.blockedBy.includes(other)) task.blockedBy.push(other);
    }
  }
  const waiting = waitsOn(board, task);
  if (status == ACTIVE && task.status != ACTIVE && waiting.length > 0) {
    task.blockedBy = before;
    return fail("tasks.update: #" + id.toString() + " waits on " + ids(waiting) + "; finish those first (or removeBlockedBy)");
  }

  // Then change it.
  const was = task.status;
  task.status = status;
  if (patch.has("subject")) task.subject = oneLine(patch.str("subject"));
  if (patch.has("activeForm")) task.activeForm = oneLine(patch.str("activeForm"));
  if (patch.has("description")) task.description = patch.str("description").trim();
  task.updated = now;

  const out = taskJson(board, task, true);
  let text = "#" + id.toString() + (was == status ? " updated" : " " + was + " \u2192 " + status);
  if (status == DONE && was != DONE) {
    // What finishing this one lets start.
    const freed = new Array<i32>();
    const waiters = blocks(board, id);
    for (let i = 0; i < waiters.length; i++) {
      const waiter = find(board, waiters[i]);
      if (waiter != null && isOpen(waiter) && waitsOn(board, waiter).length == 0) freed.push(waiter.id);
    }
    if (freed.length > 0) {
      out.set("unblocked", Json.ofInts(freed));
      text += " \u00b7 unblocked " + ids(freed);
    }
  }
  if (status == ACTIVE) {
    const others = new Array<i32>();
    for (let i = 0; i < board.tasks.length; i++) {
      const other = board.tasks[i];
      if (other.id != id && other.status == ACTIVE) others.push(other.id);
    }
    if (others.length > 0) out.set("alsoInProgress", Json.ofInts(others));
  }
  return ok(out, text);
}

function list(board: Board, opts: Json | null): i32 {
  let want = "";
  if (opts != null && opts.kind == OBJ) want = opts.str("status");
  if (opts != null && opts.kind == STR) want = opts.s;
  if (want.length > 0 && want != "all" && !isStatus(want)) return fail("tasks.list: status is pending, in_progress, completed, deleted or all");
  const out = Json.newArr();
  for (let i = 0; i < board.tasks.length; i++) {
    const task = board.tasks[i];
    if (want.length == 0 && task.status == DELETED) continue;
    if (want.length > 0 && want != "all" && task.status != want) continue;
    out.push(taskJson(board, task, false));
  }
  const c = counts(board);
  return ok(out, plural(out.length, "task") + " \u00b7 " + c[0].toString() + "/" + c[1].toString() + " done");
}

function get(board: Board, idArg: Json | null): i32 {
  const id = idOf(idArg);
  const task: Task | null = id < 0 ? null : find(board, id);
  if (task == null) return fail("tasks.get: no task #" + id.toString() + " (tasks.list() shows them)");
  return ok(taskJson(board, task!, true), "#" + id.toString() + " " + task!.status);
}

export function shroom_functions(): i32 {
  outputJson(
    Json.newObj()
      .setStr("docs", DOCS)
      .set("names", Json.ofStrs(["tasks.create", "tasks.update", "tasks.list", "tasks.get"])),
  );
  return 0;
}

export function shroom_call(): i32 {
  stateChanged();
  const call = inputJson();
  const name = call.str("name");
  const args = call.get("args");
  const ctx = call.get("ctx");
  const board = boardFor(ctx);
  const now = nowOf(ctx);
  board.idle = 0;
  board.touched = now;
  const first = args == null ? Json.nil() : args.at(0);
  const second = args == null ? Json.nil() : args.at(1);
  if (name == "tasks.create") return create(board, first, now);
  if (name == "tasks.update") return update(board, first, second, now);
  if (name == "tasks.list") return list(board, first);
  if (name == "tasks.get") return get(board, first);
  return fail(name + ": not a tasks function");
}

// --- what the user sees -----------------------------------------------------

function mark(task: Task): string {
  if (task.status == DONE) return "\u2713";
  if (task.status == ACTIVE) return "\u25b8";
  return "\u25fb";
}

function listing(board: Board | null): Array<string> {
  const lines = new Array<string>();
  if (board == null || counts(board)[1] == 0) {
    lines.push("No tasks in this session yet.");
    lines.push("");
    lines.push("The model keeps this list as it works on bigger jobs.");
    lines.push("/tasks add <subject> adds one yourself.");
    return lines;
  }
  for (let i = 0; i < board.tasks.length; i++) {
    const task = board.tasks[i];
    if (task.status == DELETED) continue;
    let line = mark(task) + " #" + task.id.toString() + "  " + task.subject;
    const waiting = waitsOn(board, task);
    if (isOpen(task) && waiting.length > 0) line += "  \u00b7 waits on " + ids(waiting);
    if (task.status == ACTIVE && task.activeForm.length > 0) line += "  \u00b7 " + task.activeForm;
    lines.push(line);
  }
  const c = counts(board);
  lines.push("");
  lines.push(c[0].toString() + "/" + c[1].toString() + " done \u00b7 /tasks add <subject> \u00b7 done <id> \u00b7 drop <id> \u00b7 clear");
  return lines;
}

const COMMAND_ABOUT = "The session's task list (add <subject>, done <id>, drop <id>, clear)";

export function shroom_commands(): i32 {
  outputJson(Json.newArr().push(Json.newObj().setStr("name", "tasks").setStr("about", COMMAND_ABOUT)));
  return 0;
}

export function shroom_command(): i32 {
  stateChanged();
  const input = inputJson();
  const ctx = input.get("ctx");
  const args = input.str("args").trim();
  const verb = firstWord(args);
  const rest = afterFirstWord(args);
  const now = nowOf(ctx);
  if (args.length == 0) return card("tasks", listing(boardOf(ctx)));
  if (verb == "add" && rest.length > 0) {
    const board = boardFor(ctx);
    const task = new Task();
    task.id = board.next++;
    task.subject = oneLine(rest);
    task.created = now;
    task.updated = now;
    board.tasks.push(task);
    board.touched = now;
    return card("tasks", listing(board));
  }
  if ((verb == "done" || verb == "drop") && rest.length > 0) {
    const board = boardOf(ctx);
    const id = idOf(Json.ofStr(rest));
    const task: Task | null = board == null || id < 0 ? null : find(board!, id);
    if (board == null || task == null) return card("tasks", ["No task " + rest + "."]);
    task!.status = verb == "done" ? DONE : DELETED;
    task!.updated = now;
    board!.touched = now;
    return card("tasks", listing(board));
  }
  if (verb == "clear" && rest.length == 0) {
    const board = boardOf(ctx);
    const n = board == null ? 0 : counts(board)[1];
    boards.delete(sessionOf(ctx));
    return card("tasks", ["Cleared " + plural(n, "task") + "."]);
  }
  return card("tasks", [
    "/tasks                 show the list",
    "/tasks add <subject>   add a task",
    "/tasks done <id>       mark it completed",
    "/tasks drop <id>       delete it",
    "/tasks clear           empty the list",
  ]);
}

export function shroom_panel(): i32 {
  const board = boardOf(inputJson());
  if (board == null || openCount(board) == 0) return nothing();
  const c = counts(board);
  const tally = c[0].toString() + "/" + c[1].toString() + " done";
  const lines = new Array<string>();
  for (let i = 0; i < board.tasks.length && lines.length < 2; i++) {
    const task = board.tasks[i];
    if (task.status != ACTIVE) continue;
    const label = task.activeForm.length > 0 ? task.activeForm : task.subject;
    lines.push("\u25b8 " + clip(label, 80) + (lines.length == 0 ? " \u00b7 " + tally : ""));
  }
  if (lines.length == 0) {
    let next: Task | null = null;
    for (let i = 0; i < board.tasks.length; i++) {
      const task = board.tasks[i];
      if (task.status == PENDING && waitsOn(board, task).length == 0) {
        next = task;
        break;
      }
    }
    if (next != null) lines.push("\u25fb next: " + clip(next.subject, 80) + " \u00b7 " + tally);
    else lines.push("\u25fb " + plural(openCount(board), "task") + " waiting \u00b7 " + tally);
  }
  return panel(lines);
}

// --- keeping the model on it ------------------------------------------------

export function shroom_remind(): i32 {
  stateChanged();
  const board = boardOf(inputJson());
  if (board == null || openCount(board) == 0) return nothing();
  let active = false;
  for (let i = 0; i < board.tasks.length; i++) if (board.tasks[i].status == ACTIVE) active = true;
  const every = active ? REMIND_ACTIVE : REMIND_EVERY;
  if (board.idle < every) return nothing();
  const runs = board.idle;
  board.idle = 0;
  // In progress first, then pending, in order.
  const shown = new Array<string>();
  let hidden = 0;
  for (let pass = 0; pass < 2; pass++) {
    for (let i = 0; i < board.tasks.length; i++) {
      const task = board.tasks[i];
      if (task.status != (pass == 0 ? ACTIVE : PENDING)) continue;
      if (shown.length >= REMIND_MAX) {
        hidden++;
        continue;
      }
      const waiting = waitsOn(board, task);
      shown.push(
        "#" + task.id.toString() + " [" + task.status + "] " + neutral(task.subject) +
          (waiting.length > 0 ? " (waits on " + ids(waiting) + ")" : ""),
      );
    }
  }
  const lines = [
    "<system-reminder>",
    "The task list has not been touched in the last " + plural(runs, "run") + ". If this work is still on, keep it current: mark a task in_progress before you start it and completed as soon as it is done, and add follow-ups you find. If it is stale, update or delete those tasks. Do not mention this reminder to the user.",
    "Open tasks:",
  ];
  for (let i = 0; i < shown.length; i++) lines.push(shown[i]);
  if (hidden > 0) lines.push("\u2026 and " + hidden.toString() + " more (tasks.list() shows all)");
  lines.push("</system-reminder>");
  return remind(lines.join("\n"));
}

export function shroom_settled(): i32 {
  stateChanged();
  const ctx = inputJson();
  const board = boardOf(ctx);
  if (board != null && ctx.str("outcome") == "done") board.idle++;
  return nothing();
}

// --- state ------------------------------------------------------------------

export function shroom_init(): i32 {
  stateChanged();
  loadState(inputJson());
  return 0;
}

// The state is ~100 KB with a full board, and building + stringifying it in
// AssemblyScript took ~200 ms. The host asks for it periodically to checkpoint
// the plugins, so keep the text until something can have changed it: an
// unchanged ask then only hands the cached string out.
let stateCache: string = "";
let stateValid: bool = false;

function stateChanged(): void {
  stateValid = false;
}

export function shroom_state(): i32 {
  if (!stateValid) {
    stateCache = stringify(stateJson());
    stateValid = true;
  }
  output(stateCache);
  return 0;
}
