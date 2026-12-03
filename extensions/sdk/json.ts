// JSON for shroom extensions: a small tree, a parser and a writer. Strings
// are AssemblyScript strings (UTF-16), so any text round-trips; io.ts turns
// them into UTF-8 at the edge.

export const NULL: i32 = 0;
export const BOOL: i32 = 1;
export const NUM: i32 = 2;
export const STR: i32 = 3;
export const ARR: i32 = 4;
export const OBJ: i32 = 5;

export class Json {
  kind: i32 = NULL;
  b: bool = false;
  n: f64 = 0;
  s: string = "";
  /// Array items, or object values (keys alongside, in order).
  items: Array<Json> = new Array<Json>();
  keys: Array<string> = new Array<string>();

  static nil(): Json {
    return new Json();
  }
  static ofBool(v: bool): Json {
    const j = new Json();
    j.kind = BOOL;
    j.b = v;
    return j;
  }
  static ofNum(v: f64): Json {
    const j = new Json();
    j.kind = NUM;
    j.n = v;
    return j;
  }
  static ofStr(v: string): Json {
    const j = new Json();
    j.kind = STR;
    j.s = v;
    return j;
  }
  static newArr(): Json {
    const j = new Json();
    j.kind = ARR;
    return j;
  }
  static newObj(): Json {
    const j = new Json();
    j.kind = OBJ;
    return j;
  }
  static ofInts(values: Array<i32>): Json {
    const j = Json.newArr();
    for (let i = 0; i < values.length; i++) j.push(Json.ofNum(<f64>values[i]));
    return j;
  }
  static ofStrs(values: Array<string>): Json {
    const j = Json.newArr();
    for (let i = 0; i < values.length; i++) j.push(Json.ofStr(values[i]));
    return j;
  }

  get length(): i32 {
    return this.items.length;
  }

  at(i: i32): Json {
    if (i < 0 || i >= this.items.length) return Json.nil();
    return this.items[i];
  }

  /// The value under key (null when this is not an object or has no such key).
  get(key: string): Json | null {
    if (this.kind != OBJ) return null;
    for (let i = 0; i < this.keys.length; i++) {
      if (this.keys[i] == key) return this.items[i];
    }
    return null;
  }

  has(key: string): bool {
    return this.get(key) != null;
  }

  set(key: string, value: Json): Json {
    for (let i = 0; i < this.keys.length; i++) {
      if (this.keys[i] == key) {
        this.items[i] = value;
        return this;
      }
    }
    this.keys.push(key);
    this.items.push(value);
    return this;
  }

  setStr(key: string, value: string): Json {
    return this.set(key, Json.ofStr(value));
  }
  setNum(key: string, value: f64): Json {
    return this.set(key, Json.ofNum(value));
  }
  setBool(key: string, value: bool): Json {
    return this.set(key, Json.ofBool(value));
  }

  push(value: Json): Json {
    this.items.push(value);
    return this;
  }

  /// Typed reads with a default: a missing key or another kind gives `def`.
  str(key: string, def: string = ""): string {
    const v = this.get(key);
    if (v == null || v.kind != STR) return def;
    return v.s;
  }
  num(key: string, def: f64 = 0): f64 {
    const v = this.get(key);
    if (v == null || v.kind != NUM) return def;
    return v.n;
  }
  int(key: string, def: i32 = 0): i32 {
    const v = this.get(key);
    if (v == null || v.kind != NUM) return def;
    return <i32>v.n;
  }
  flag(key: string, def: bool = false): bool {
    const v = this.get(key);
    if (v == null || v.kind != BOOL) return def;
    return v.b;
  }
  /// The array under key (empty when missing or not an array).
  list(key: string): Array<Json> {
    const v = this.get(key);
    if (v == null || v.kind != ARR) return new Array<Json>();
    return v.items;
  }

  toString(): string {
    return stringify(this);
  }
}

/// Parses text; anything that is not JSON gives null (kind NULL).
export function parse(text: string): Json {
  const p = new Parser(text);
  const v = p.value(0);
  p.ws();
  if (!p.ok || p.i != text.length) return Json.nil();
  return v;
}

class Parser {
  s: string;
  i: i32 = 0;
  ok: bool = true;

  constructor(s: string) {
    this.s = s;
  }

  ws(): void {
    while (this.i < this.s.length) {
      const c = this.s.charCodeAt(this.i);
      if (c != 32 && c != 9 && c != 10 && c != 13) break;
      this.i++;
    }
  }

  value(depth: i32): Json {
    this.ws();
    if (depth > 64 || this.i >= this.s.length) {
      this.ok = false;
      return Json.nil();
    }
    const c = this.s.charCodeAt(this.i);
    if (c == 123) return this.object(depth);
    if (c == 91) return this.array(depth);
    if (c == 34) return Json.ofStr(this.string());
    if (c == 116) return this.word("true") ? Json.ofBool(true) : Json.nil();
    if (c == 102) return this.word("false") ? Json.ofBool(false) : Json.nil();
    if (c == 110) {
      this.word("null");
      return Json.nil();
    }
    return this.number();
  }

  word(w: string): bool {
    if (this.s.substring(this.i, this.i + w.length) == w) {
      this.i += w.length;
      return true;
    }
    this.ok = false;
    return false;
  }

  number(): Json {
    const start = this.i;
    while (this.i < this.s.length) {
      const c = this.s.charCodeAt(this.i);
      const digit = c >= 48 && c <= 57;
      if (!digit && c != 45 && c != 43 && c != 46 && c != 101 && c != 69) break;
      this.i++;
    }
    if (this.i == start) {
      this.ok = false;
      return Json.nil();
    }
    const n = parseFloat(this.s.substring(start, this.i));
    if (isNaN(n)) {
      this.ok = false;
      return Json.nil();
    }
    return Json.ofNum(n);
  }

  string(): string {
    this.i++; // the opening quote
    const parts = new Array<string>();
    let start = this.i;
    while (true) {
      if (this.i >= this.s.length) {
        this.ok = false;
        break;
      }
      const c = this.s.charCodeAt(this.i);
      if (c == 34) {
        parts.push(this.s.substring(start, this.i));
        this.i++;
        break;
      }
      if (c != 92) {
        this.i++;
        continue;
      }
      parts.push(this.s.substring(start, this.i));
      this.i++;
      if (this.i >= this.s.length) {
        this.ok = false;
        break;
      }
      const e = this.s.charCodeAt(this.i);
      this.i++;
      if (e == 110) parts.push("\n");
      else if (e == 116) parts.push("\t");
      else if (e == 114) parts.push("\r");
      else if (e == 98) parts.push("\b");
      else if (e == 102) parts.push("\f");
      else if (e == 117) {
        const code = <i32>parseInt(this.s.substring(this.i, this.i + 4), 16);
        this.i += 4;
        parts.push(String.fromCharCode(code));
      } else parts.push(String.fromCharCode(e)); // \" \\ \/
      start = this.i;
    }
    return parts.join("");
  }

  array(depth: i32): Json {
    this.i++;
    const arr = Json.newArr();
    this.ws();
    if (this.i < this.s.length && this.s.charCodeAt(this.i) == 93) {
      this.i++;
      return arr;
    }
    while (this.ok) {
      arr.push(this.value(depth + 1));
      this.ws();
      if (this.i >= this.s.length) {
        this.ok = false;
        break;
      }
      const c = this.s.charCodeAt(this.i);
      this.i++;
      if (c == 93) break;
      if (c != 44) this.ok = false;
    }
    return arr;
  }

  object(depth: i32): Json {
    this.i++;
    const obj = Json.newObj();
    this.ws();
    if (this.i < this.s.length && this.s.charCodeAt(this.i) == 125) {
      this.i++;
      return obj;
    }
    while (this.ok) {
      this.ws();
      if (this.i >= this.s.length || this.s.charCodeAt(this.i) != 34) {
        this.ok = false;
        break;
      }
      const key = this.string();
      this.ws();
      if (this.i >= this.s.length || this.s.charCodeAt(this.i) != 58) {
        this.ok = false;
        break;
      }
      this.i++;
      obj.set(key, this.value(depth + 1));
      this.ws();
      if (this.i >= this.s.length) {
        this.ok = false;
        break;
      }
      const c = this.s.charCodeAt(this.i);
      this.i++;
      if (c == 125) break;
      if (c != 44) this.ok = false;
    }
    return obj;
  }
}

export function stringify(v: Json): string {
  const out = new Array<string>();
  write(v, out);
  return out.join("");
}

function write(v: Json, out: Array<string>): void {
  if (v.kind == BOOL) out.push(v.b ? "true" : "false");
  else if (v.kind == NUM) out.push(numText(v.n));
  else if (v.kind == STR) out.push(quote(v.s));
  else if (v.kind == ARR) {
    out.push("[");
    for (let i = 0; i < v.items.length; i++) {
      if (i > 0) out.push(",");
      write(v.items[i], out);
    }
    out.push("]");
  } else if (v.kind == OBJ) {
    out.push("{");
    for (let i = 0; i < v.keys.length; i++) {
      if (i > 0) out.push(",");
      out.push(quote(v.keys[i]));
      out.push(":");
      write(v.items[i], out);
    }
    out.push("}");
  } else out.push("null");
}

/// Whole numbers without a fraction (ids, counts, times in ms).
export function numText(n: f64): string {
  if (!isFinite(n)) return "0";
  if (n == Math.floor(n) && Math.abs(n) < 9007199254740992.0) return (<i64>n).toString();
  return n.toString();
}

const HEX = "0123456789abcdef";

/// A JSON string literal for s.
export function quote(s: string): string {
  const parts = new Array<string>();
  parts.push('"');
  let start = 0;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c != 34 && c != 92 && c >= 32) continue;
    parts.push(s.substring(start, i));
    if (c == 34) parts.push('\\"');
    else if (c == 92) parts.push("\\\\");
    else if (c == 10) parts.push("\\n");
    else if (c == 13) parts.push("\\r");
    else if (c == 9) parts.push("\\t");
    else parts.push("\\u00" + HEX.charAt(c >> 4) + HEX.charAt(c & 15));
    start = i + 1;
  }
  parts.push(s.substring(start));
  parts.push('"');
  return parts.join("");
}
