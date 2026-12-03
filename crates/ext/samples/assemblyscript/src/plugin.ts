// A test extension for shroom. Every frame it appends one line to the
// transcript, counts frames and actions, and carries those counters across
// rebuilds -- migrating the v1 state (a bare number of frames) into the v2
// object.
//
// The plugin's own memory is not the host's: everything crosses through the
// extism kernel, a byte (or a u64) at a time, which is how PDK plugins work.

@external("extism:host/env", "input_length")
declare function input_length(): u64;
@external("extism:host/env", "input_load_u8")
declare function input_load_u8(at: u64): u32;
@external("extism:host/env", "input_load_u64")
declare function input_load_u64(at: u64): u64;
@external("extism:host/env", "alloc")
declare function kernelAlloc(size: u64): u64;
@external("extism:host/env", "store_u8")
declare function store_u8(at: u64, value: u32): void;
@external("extism:host/env", "store_u64")
declare function store_u64(at: u64, value: u64): void;
@external("extism:host/env", "output_set")
declare function output_set(at: u64, size: u64): void;

/// AssemblyScript calls this on a failed assert or an out-of-bounds access.
export function abort(message: string | null, fileName: string | null, line: u32, column: u32): void {}

let views: u64 = 0;
let actions: u64 = 0;

// The reply being built, in the host's memory.
let out: u64 = 0;
let capacity: u64 = 0;
let written: u64 = 0;

function reserve(size: u64): bool {
  out = kernelAlloc(size);
  capacity = size;
  written = 0;
  return out != 0;
}

/// The i-th byte the host passed in.
function byte(i: u64): u8 {
  return u8(input_load_u8(i));
}

function has(i: u64, other: string): bool {
  for (let n = 0; n < other.length; n++) {
    if (i + u64(n) >= input_length()) return false;
    if (byte(i + u64(n)) != u8(other.charCodeAt(n))) return false;
  }
  return true;
}

/// The decimal number starting at i (0 when there is none).
function digits(i: u64): u64 {
  let value: u64 = 0;
  while (i < input_length()) {
    const c = byte(i);
    if (c < 0x30 || c > 0x39) break;
    value = value * 10 + u64(c - 0x30);
    i++;
  }
  return value;
}

/// The number after "key": in the input (0 when the key is not there).
function numberAfter(key: string): u64 {
  let i: u64 = 0;
  while (i + u64(key.length) <= input_length()) {
    if (has(i, key)) {
      i += u64(key.length);
      while (i < input_length() && byte(i) != 0x3a) i++; // to the colon
      i++;
      while (i < input_length() && byte(i) == 0x20) i++; // past a space
      return digits(i);
    }
    i++;
  }
  return 0;
}

function put(c: u8): void {
  if (written < capacity) {
    store_u8(out + written, u32(c));
    written++;
  }
}

function putText(t: string): void {
  for (let n = 0; n < t.length; n++) put(u8(t.charCodeAt(n)));
}

function putNumber(n: u64): void {
  if (n == 0) {
    put(0x30);
    return;
  }
  let count: u64 = 0;
  let probe = n;
  while (probe > 0) {
    count++;
    probe /= 10;
  }
  while (count > 0) {
    count--;
    let div: u64 = 1;
    for (let d: u64 = 0; d < count; d++) div *= 10;
    put(u8(0x30 + u32((n / div) % 10)));
  }
}

/// Copies count bytes of the input, starting at from, into the reply.
function copy(from: u64, count: u64): void {
  let i: u64 = 0;
  while (i + 8 <= count) {
    store_u64(out + written, input_load_u64(from + i));
    written += 8;
    i += 8;
  }
  while (i < count) {
    put(byte(from + i));
    i++;
  }
}

/// Hands the reply to the host (an empty one when nothing was reserved).
function finish(): i32 {
  if (out != 0) output_set(out, written);
  out = 0;
  written = 0;
  capacity = 0;
  return 0;
}

// --- the hooks -------------------------------------------------------------

/// Starts from what the previous instance handed on, or from null. v1 was a
/// bare number of frames: that is the migration.
export function shroom_init(): i32 {
  views = 0;
  actions = 0;
  let i: u64 = 0;
  const n = input_length();
  while (i < n && byte(i) == 0x20) i++;
  if (i < n && !has(i, "null")) {
    if (byte(i) == 0x7b) {
      // { "views": .., "actions": .. }
      views = numberAfter("\"views\"");
      actions = numberAfter("\"actions\"");
    } else {
      // v1: the number was the whole state.
      views = digits(i);
    }
  }
  return 0;
}

/// What the next build, or the next start, begins from.
export function shroom_state(): i32 {
  if (!reserve(64)) return 0;
  putText("{\"views\":");
  putNumber(views);
  putText(",\"actions\":");
  putNumber(actions);
  putText("}");
  return finish();
}

/// One line at the bottom of the transcript, and a frame counted.
export function shroom_view(): i32 {
  views++;
  const n = input_length();
  if (n < 3) return finish(); // not a view: leave it alone
  if (byte(n - 1) != 0x7d || byte(n - 2) != 0x5d) return finish(); // "]}"
  const empty = byte(n - 3) == 0x5b; // "[": the transcript has nothing yet
  if (!reserve(n + 64)) return 0;
  copy(0, n - 2); // everything up to the closing "]}"
  if (!empty) put(0x2c); // ,
  putText("\"[asm-ext] ");
  putNumber(views);
  putText(" views, ");
  putNumber(actions);
  putText(" actions\"");
  put(0x5d); // ]
  put(0x7d); // }
  return finish();
}

/// The commands this plugin adds to the one menu, asked once when it starts.
export function shroom_commands(): i32 {
  if (!reserve(128)) return 0;
  putText("[{\"name\":\"asm-demo\",");
  putText("\"about\":\"Open a card from the asm extension\"}]");
  return finish();
}

/// /asm-demo: the card it puts on screen, closed with esc.
export function shroom_command(): i32 {
  if (!reserve(256)) return 0;
  putText("{\"title\":\"asm-ext\",\"lines\":[\"views ");
  putNumber(views);
  putText(", actions ");
  putNumber(actions);
  putText("\",\"this card came from AssemblyScript\",");
  putText("\"esc closes it\"]}");
  return finish();
}

/// Every action counted, and passed on unchanged.
export function shroom_action(): i32 {
  actions++;
  const n = input_length();
  if (!reserve(n + 8)) return 0;
  copy(0, n);
  return finish();
}
