// The edge between a plugin and shroom: the input and the reply cross
// through the extism kernel (a plugin cannot share the host's memory), as
// UTF-8 bytes, eight at a time.

import { Json, parse, stringify } from "./json";

@external("extism:host/env", "input_length")
declare function input_length(): u64;
@external("extism:host/env", "input_load_u8")
declare function input_load_u8(at: u64): u32;
@external("extism:host/env", "input_load_u64")
declare function input_load_u64(at: u64): u64;
@external("extism:host/env", "alloc")
declare function kernel_alloc(size: u64): u64;
@external("extism:host/env", "store_u8")
declare function store_u8(at: u64, value: u32): void;
@external("extism:host/env", "store_u64")
declare function store_u64(at: u64, value: u64): void;
@external("extism:host/env", "output_set")
declare function output_set(at: u64, size: u64): void;

/// A failed assertion or an out-of-bounds access: trap, so the host sees the
/// call fail instead of the plugin going on from a broken state. Every
/// extension builds with `--use abort=sdk/io/abort` (build.sh).
export function abort(message: string | null, fileName: string | null, line: u32, column: u32): void {
  unreachable();
}

/// What the host passed in, as text.
export function input(): string {
  const n = <i32>input_length();
  if (n == 0) return "";
  const buf = new ArrayBuffer(n);
  const p = changetype<usize>(buf);
  let i = 0;
  for (; i + 8 <= n; i += 8) store<u64>(p + <usize>i, input_load_u64(<u64>i));
  for (; i < n; i++) store<u8>(p + <usize>i, <u8>input_load_u8(<u64>i));
  return String.UTF8.decode(buf);
}

export function inputJson(): Json {
  return parse(input());
}

/// Hands text back to the host.
export function output(text: string): void {
  const buf = String.UTF8.encode(text);
  const n = buf.byteLength;
  const at = kernel_alloc(<u64>n);
  const p = changetype<usize>(buf);
  let i = 0;
  for (; i + 8 <= n; i += 8) store_u64(at + <u64>i, load<u64>(p + <usize>i));
  for (; i < n; i++) store_u8(at + <u64>i, <u32>load<u8>(p + <usize>i));
  output_set(at, <u64>n);
}

export function outputJson(value: Json): void {
  output(stringify(value));
}
