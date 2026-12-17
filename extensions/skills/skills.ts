// The skills extension: folders of instructions (a SKILL.md and any files
// it points at) that the model loads when they fit the task, or the user
// loads by name. The host finds the skills (a guest has no filesystem)
// and hands each hook the catalog in its ctx under "skills"; bodies and
// resources come back through the host's gated shroom.read_file function,
// which only reads inside a skill directory.

import { inputJson, output, outputJson } from "../sdk/io";
import { Json, STR, OBJ, stringify } from "../sdk/json";
import { ok, fail, card, send, panel, remind, nothing } from "../sdk/reply";
import { clip, neutral, plural, firstWord, afterFirstWord } from "../sdk/text";

// --- reading a skill's files through the host -------------------------------

@external("extism:host/env", "alloc")
declare function hostAlloc(size: u64): u64;
@external("extism:host/env", "store_u8")
declare function hostStoreU8(at: u64, value: u32): void;
@external("extism:host/env", "store_u64")
declare function hostStoreU64(at: u64, value: u64): void;
@external("extism:host/env", "load_u8")
declare function hostLoadU8(at: u64): u32;
@external("extism:host/env", "load_u64")
declare function hostLoadU64(at: u64): u64;
@external("extism:host/env", "length")
declare function hostLength(at: u64): u64;
@external("shroom", "read_file")
declare function hostReadFile(at: u64): u64;

/// A skill file's text, or "" when the host refuses (outside the skill
/// dirs, missing, not text). The path crosses as UTF-8, eight bytes at
/// a time, like io.ts's output.
function readHostFile(path: string): string {
  if (path.length == 0) return "";
  const buf = String.UTF8.encode(path);
  const n = buf.byteLength;
  const at = hostAlloc(<u64>n);
  const p = changetype<usize>(buf);
  let i = 0;
  for (; i + 8 <= n; i += 8) hostStoreU64(at + <u64>i, load<u64>(p + <usize>i));
  for (; i < n; i++) hostStoreU8(at + <u64>i, <u32>load<u8>(p + <usize>i));
  const off = hostReadFile(at);
  const len = <i32>hostLength(off);
  if (len <= 0) return "";
  const out = new ArrayBuffer(len);
  const op = changetype<usize>(out);
  let j = 0;
  for (; j + 8 <= len; j += 8) store<u64>(op + <usize>j, hostLoadU64(off + <u64>j));
  for (; j < len; j++) store<u8>(op + <usize>j, <u8>hostLoadU8(off + <u64>j));
  return String.UTF8.decode(out);
}

// --- per-session state -------------------------------------------------------

class Slot {
  active: Array<string> = [];
  catalogShown: bool = false;
  touched: f64 = 0;
}

const slots = new Map<string, Slot>();
const KEEP_SLOTS = 200;

function sessionOf(ctx: Json | null): string {
  if (ctx == null) return "default";
  const key = ctx.str("session");
  return key.length > 0 ? key : "default";
}

function nowOf(ctx: Json | null): f64 {
  return ctx == null ? 0 : ctx.num("now");
}

function slotOf(ctx: Json | null): Slot | null {
  const key = sessionOf(ctx);
  return slots.has(key) ? slots.get(key) : null;
}

function slotFor(ctx: Json | null): Slot {
  const key = sessionOf(ctx);
  if (slots.has(key)) return slots.get(key);
  const slot = new Slot();
  slot.touched = nowOf(ctx);
  slots.set(key, slot);
  prune();
  return slot;
}

/// Drops the least recently touched sessions past KEEP_SLOTS.
function prune(): void {
  while (slots.size > KEEP_SLOTS) {
    const keys = slots.keys();
    let oldest = keys[0];
    for (let i = 1; i < keys.length; i++) {
      const touched = slots.get(keys[i]).touched;
      const oldestTouched = slots.get(oldest).touched;
      if (touched < oldestTouched) oldest = keys[i];
    }
    slots.delete(oldest);
  }
}

function activate(slot: Slot, name: string): void {
  for (let i = 0; i < slot.active.length; i++) {
    if (slot.active[i] == name) return;
  }
  slot.active.push(name);
}

/// True when the name was active and now is not.
function deactivate(slot: Slot, name: string): bool {
  for (let i = 0; i < slot.active.length; i++) {
    if (slot.active[i] == name) {
      slot.active.splice(i, 1);
      return true;
    }
  }
  return false;
}

function isActive(slot: Slot | null, name: string): bool {
  if (slot == null) return false;
  for (let i = 0; i < slot.active.length; i++) {
    if (slot.active[i] == name) return true;
  }
  return false;
}

// --- the catalog the host handed over ---------------------------------------

class SkillInfo {
  name: string = "";
  description: string = "";
  dir: string = "";
  scope: string = "";
  userOnly: bool = false;
  resources: Array<string> = [];
}

function skillInfos(ctx: Json | null): Array<SkillInfo> {
  const out = new Array<SkillInfo>();
  if (ctx == null) return out;
  const arr = ctx.list("skills");
  for (let i = 0; i < arr.length; i++) {
    const j = arr[i];
    const skill = new SkillInfo();
    skill.name = j.str("name");
    skill.description = j.str("description");
    skill.dir = j.str("dir");
    skill.scope = j.str("scope");
    skill.userOnly = j.flag("userOnly");
    const res = j.list("resources");
    for (let k = 0; k < res.length; k++) {
      if (res[k].kind == STR) skill.resources.push(res[k].s);
    }
    out.push(skill);
  }
  return out;
}

function findSkill(skills: Array<SkillInfo>, name: string): SkillInfo | null {
  for (let i = 0; i < skills.length; i++) {
    if (skills[i].name == name) return skills[i];
  }
  return null;
}

/// A SKILL.md with its frontmatter taken off: the instructions only.
function bodyOf(text: string): string {
  const lines = text.split("\n");
  if (lines.length > 1 && lines[0].trim() == "---") {
    for (let i = 1; i < lines.length; i++) {
      const fence = lines[i].trim();
      if (fence == "---" || fence == "...") {
        return lines.slice(i + 1).join("\n").trim();
      }
    }
  }
  return text.trim();
}

function loadBody(skill: SkillInfo): string {
  return bodyOf(readHostFile(skill.dir + "/SKILL.md"));
}

/// A $ARGUMENTS placeholder in the body takes the user's words; without
/// one they are appended, so nothing the user typed is dropped.
function withArgs(body: string, args: string): string {
  if (args.length == 0) return body;
  if (body.indexOf("$ARGUMENTS") >= 0) return body.split("$ARGUMENTS").join(args);
  return body + "\n\nArguments: " + args;
}

// --- what the model calls ----------------------------------------------------

const DOCS = [
  "Skills (the skills extension), in js: folders of instructions the host found on disk (project .shroom/skills and .agents/skills, user XDG shroom/skills and ~/.agents/skills). The catalog (name, description, files) is in every call's ctx under \"skills\" and in the first remind of a session.",
  "skills.list() -> [{name, description, scope, userOnly, resources, active}]: every skill available here. Check it before assuming a skill does not exist.",
  "skills.load({name}) -> {name, description, dir, scope, resources, body}: reads the skill's SKILL.md (frontmatter stripped) and marks it active for this session. Load a skill when its description fits the task, then follow the body. A user-only skill (disable-model-invocation) refuses: only the user loads those, with /skills <name>.",
  "skills.read({name, path}) -> {name, path, text}: one of the skill's resource files (see its resources list), read when the body points at it. Paths are relative to the skill folder; no \"..\" segments.",
  "skills.unload({name}) -> {name, active}: put a loaded skill away for this session.",
  "The user can also load one by typing /skills <name> [args]. The user sees active skills above the message box.",
].join("\n");

function nameArg(arg: Json): string {
  if (arg.kind == STR) return arg.s;
  return arg.str("name");
}

function userOnlyOf(skills: Array<SkillInfo>, name: string): bool {
  const skill = findSkill(skills, name);
  return skill != null && skill.userOnly;
}

export function shroom_functions(): i32 {
  outputJson(
    Json.newObj()
      .setStr("docs", DOCS)
      .set("names", Json.ofStrs(["skills.list", "skills.load", "skills.read", "skills.unload"])),
  );
  return 0;
}

export function shroom_call(): i32 {
  stateChanged();
  const call = inputJson();
  const name = call.str("name");
  const args = call.get("args");
  const ctx = call.get("ctx");
  const slot = slotFor(ctx);
  slot.touched = nowOf(ctx);
  const skills = skillInfos(ctx);
  const first = args == null ? Json.nil() : args.at(0);

  if (name == "skills.list") {
    const out = Json.newArr();
    for (let i = 0; i < skills.length; i++) {
      const s = skills[i];
      out.push(
        Json.newObj()
          .setStr("name", s.name)
          .setStr("description", s.description)
          .setStr("scope", s.scope)
          .setBool("userOnly", s.userOnly)
          .set("resources", Json.ofStrs(s.resources))
          .setBool("active", isActive(slot, s.name)),
      );
    }
    return ok(out, plural(skills.length, "skill") + " available");
  }

  if (name == "skills.load") {
    const skillName = nameArg(first);
    const skill = findSkill(skills, skillName);
    if (skill == null) {
      return fail("skills.load: no skill named \"" + skillName + "\" here; skills.list() shows what is available");
    }
    if (skill.userOnly) {
      return fail("skills.load: \"" + skillName + "\" is user-only (disable-model-invocation); the user loads it with /skills " + skillName);
    }
    const body = loadBody(skill);
    if (body.length == 0) {
      return fail("skills.load: could not read SKILL.md for \"" + skillName + "\" (the host only reads inside skill directories)");
    }
    activate(slot, skill.name);
    const value = Json.newObj()
      .setStr("name", skill.name)
      .setStr("description", skill.description)
      .setStr("dir", skill.dir)
      .setStr("scope", skill.scope)
      .set("resources", Json.ofStrs(skill.resources))
      .setStr("body", body);
    return ok(value, "skill loaded: " + skill.name);
  }

  if (name == "skills.read") {
    const skillName = nameArg(first);
    const path = first.str("path");
    const skill = findSkill(skills, skillName);
    if (skill == null) {
      return fail("skills.read: no skill named \"" + skillName + "\" here; skills.list() shows what is available");
    }
    if (path.length == 0) {
      return fail("skills.read: give a path (one of the skill's resources, relative to its folder)");
    }
    const segments = path.split("/");
    for (let i = 0; i < segments.length; i++) {
      if (segments[i] == ".." || segments[i] == "") {
        return fail("skills.read: path must stay inside the skill folder (no \"..\" segments)");
      }
    }
    if (userOnlyOf(skills, skillName)) {
      return fail("skills.read: \"" + skillName + "\" is user-only (disable-model-invocation); the user loads it with /skills " + skillName);
    }
    const text = readHostFile(skill.dir + "/" + path);
    if (text.length == 0) {
      return fail("skills.read: could not read " + path + " in \"" + skillName + "\" (the host only reads inside skill directories)");
    }
    const value = Json.newObj().setStr("name", skill.name).setStr("path", path).setStr("text", text);
    return ok(value, "read " + path + " (" + skill.name + ")");
  }

  if (name == "skills.unload") {
    const skillName = nameArg(first);
    if (findSkill(skills, skillName) == null) {
      return fail("skills.unload: no skill named \"" + skillName + "\" here; skills.list() shows what is available");
    }
    const was = deactivate(slot, skillName);
    const value = Json.newObj().setStr("name", skillName).setBool("active", false);
    return ok(value, was ? "skill unloaded: " + skillName : skillName + " was not active");
  }

  return fail(name + ": not a skills function");
}

// --- what the user sees ------------------------------------------------------

const COMMAND_ABOUT = "show or load a skill: /skills [name [args]]";

function listing(ctx: Json | null): Array<string> {
  const skills = skillInfos(ctx);
  const slot = slotOf(ctx);
  const lines = new Array<string>();
  if (skills.length == 0) {
    lines.push("No skills found for this folder.");
    lines.push("Looked in .shroom/skills and .agents/skills here, and in the user skill dirs (~/.local/share/shroom/skills, ~/.agents/skills).");
    return lines;
  }
  for (let i = 0; i < skills.length; i++) {
    const s = skills[i];
    const mark = isActive(slot, s.name) ? "> " : "  ";
    const tag = s.userOnly ? " (user-only)" : "";
    lines.push(mark + s.name + tag + " - " + clip(s.description, 110));
  }
  lines.push("");
  lines.push("/skills <name> [args]   load a skill now (args fill $ARGUMENTS)");
  lines.push("/skills off <name>|all   unload a loaded skill");
  return lines;
}

export function shroom_commands(): i32 {
  outputJson(Json.newArr().push(Json.newObj().setStr("name", "skills").setStr("about", COMMAND_ABOUT)));
  return 0;
}

export function shroom_command(): i32 {
  stateChanged();
  const input = inputJson();
  const ctx = input.get("ctx");
  const args = input.str("args").trim();
  if (args.length == 0) return card("skills", listing(ctx));
  const verb = firstWord(args);
  const rest = afterFirstWord(args);
  const slot = slotFor(ctx);
  slot.touched = nowOf(ctx);

  if (verb == "off") {
    const target = rest.trim();
    if (target == "all") {
      slot.active = [];
      const lines = new Array<string>();
      lines.push("All skills unloaded.");
      return card("skills", lines);
    }
    if (target.length > 0) {
      const was = deactivate(slot, target);
      const lines = new Array<string>();
      lines.push(was ? "Unloaded " + target + "." : target + " was not active.");
      return card("skills", lines);
    }
    return card("skills", ["Usage: /skills off <name>|all"]);
  }

  const skills = skillInfos(ctx);
  const skill = findSkill(skills, verb);
  if (skill == null) {
    const lines = new Array<string>();
    lines.push("No skill named " + verb + ".");
    lines.push("");
    const rest2 = listing(ctx);
    for (let i = 0; i < rest2.length; i++) lines.push(rest2[i]);
    return card("skills", lines);
  }
  const body = loadBody(skill);
  if (body.length == 0) {
    return card("skills", ["Could not read SKILL.md for " + verb + " (the host only reads inside skill directories)."]);
  }
  activate(slot, skill.name);
  return send(withArgs(body, rest), "skill: " + skill.name);
}

export function shroom_panel(): i32 {
  const slot = slotOf(inputJson());
  if (slot == null || slot.active.length == 0) return nothing();
  const lines = new Array<string>();
  for (let i = 0; i < slot.active.length && lines.length < 2; i++) {
    lines.push("\u2726 " + clip(slot.active[i], 60) + (i == 0 ? " \u00b7 skill" : ""));
  }
  if (slot.active.length > 2) {
    lines.push("+" + (slot.active.length - 2).toString() + " more skills active");
  }
  return panel(lines);
}

// --- keeping the model on it -------------------------------------------------

export function shroom_remind(): i32 {
  stateChanged();
  const ctx = inputJson();
  const slot = slotFor(ctx);
  slot.touched = nowOf(ctx);
  const skills = skillInfos(ctx);
  const lines = new Array<string>();
  if (!slot.catalogShown && skills.length > 0) {
    slot.catalogShown = true;
    lines.push("<system-reminder>");
    lines.push("Skills available here (the skills extension): a skill is a folder of instructions with a SKILL.md. When a description fits the task, load it with skills.load({name}) and follow the returned body; read extra files with skills.read({name, path}) only when the body points at them. Do not mention this reminder to the user.");
    for (let i = 0; i < skills.length; i++) {
      const s = skills[i];
      const tag = s.userOnly ? " (user-only: only the user loads it, with /skills " + s.name + ")" : "";
      lines.push("- " + s.name + ": " + neutral(clip(s.description, 160)) + tag);
    }
  }
  if (slot.active.length > 0) {
    if (lines.length == 0) lines.push("<system-reminder>");
    lines.push("Active skills this session: " + slot.active.join(", ") + ". Their instructions are already in the transcript; skills.unload({name}) puts one away. Do not mention this reminder to the user.");
  }
  if (lines.length == 0) return nothing();
  lines.push("</system-reminder>");
  return remind(lines.join("\n"));
}

// --- state -------------------------------------------------------------------

function stateJson(): Json {
  const out = Json.newObj().setNum("v", 1);
  const arr = Json.newArr();
  const keys = slots.keys();
  for (let i = 0; i < keys.length; i++) {
    const slot = slots.get(keys[i]);
    arr.push(
      Json.newObj()
        .setStr("session", keys[i])
        .set("active", Json.ofStrs(slot.active))
        .setBool("catalog", slot.catalogShown)
        .setNum("touched", slot.touched),
    );
  }
  out.set("slots", arr);
  return out;
}

function loadState(input: Json): void {
  if (input.kind != OBJ) return;
  const arr = input.list("slots");
  for (let i = 0; i < arr.length; i++) {
    const item = arr[i];
    const key = item.str("session");
    if (key.length == 0) continue;
    const slot = new Slot();
    const active = item.list("active");
    for (let k = 0; k < active.length; k++) {
      if (active[k].kind == STR) slot.active.push(active[k].s);
    }
    slot.catalogShown = item.flag("catalog");
    slot.touched = item.num("touched");
    slots.set(key, slot);
  }
}

export function shroom_init(): i32 {
  stateChanged();
  loadState(inputJson());
  return 0;
}

// The state is small, but the host asks periodically to checkpoint, so
// keep the text until something can have changed it (as tasks.ts does).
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
