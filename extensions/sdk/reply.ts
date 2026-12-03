// The replies hooks give, built the way shroom reads them.

import { Json } from "./json";
import { outputJson } from "./io";

/// A function call worked: `value` goes back to the model, `text` is the
/// line the call shows in the log.
export function ok(value: Json, text: string): i32 {
  outputJson(Json.newObj().set("ok", value).setStr("text", text));
  return 0;
}

/// A function call failed: the model sees `message` as the error.
export function fail(message: string): i32 {
  outputJson(Json.newObj().setStr("error", message));
  return 0;
}

/// A card on screen.
export function card(title: string, lines: Array<string>): i32 {
  outputJson(Json.newObj().setStr("title", title).set("lines", Json.ofStrs(lines)));
  return 0;
}

/// Start a run with `prompt` (the transcript shows `note`), and open a card
/// too when there are lines.
export function send(prompt: string, note: string, title: string = "", lines: Array<string> = []): i32 {
  const next = Json.newObj().setStr("prompt", prompt).setStr("note", note);
  outputJson(
    Json.newObj().setStr("title", title).set("lines", Json.ofStrs(lines)).set("send", next),
  );
  return 0;
}

/// Lines for the panel above the message box.
export function panel(lines: Array<string>): i32 {
  outputJson(Json.newObj().set("lines", Json.ofStrs(lines)));
  return 0;
}

/// Text for the model, with the user's message.
export function remind(text: string): i32 {
  outputJson(Json.newObj().setStr("text", text));
  return 0;
}

/// Another run, after one settled.
export function carryOn(prompt: string, note: string): i32 {
  outputJson(Json.newObj().setStr("prompt", prompt).setStr("note", note));
  return 0;
}

/// No reply: the host goes on as if the hook were not there.
export function nothing(): i32 {
  return 0;
}
