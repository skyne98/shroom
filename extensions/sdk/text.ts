// Small text helpers.

/// At most `max` characters, the cut marked with an ellipsis.
export function clip(s: string, max: i32): string {
  if (s.length <= max) return s;
  return s.substring(0, max - 1).trimEnd() + "\u2026";
}

/// One line: runs of whitespace (newlines too) become one space.
export function oneLine(s: string): string {
  const parts = new Array<string>();
  let start = -1;
  for (let i = 0; i <= s.length; i++) {
    const c = i < s.length ? s.charCodeAt(i) : 32;
    const space = c == 32 || c == 9 || c == 10 || c == 13;
    if (space && start >= 0) {
      parts.push(s.substring(start, i));
      start = -1;
    } else if (!space && start < 0) start = i;
  }
  return parts.join(" ");
}

/// Text from the user or the model, safe to put inside tags for the model:
/// one line, and no angle brackets to close (or open) a tag with.
export function neutral(s: string): string {
  return oneLine(s).replaceAll("<", "\u2039").replaceAll(">", "\u203a");
}

/// "1 task", "3 tasks".
export function plural(n: i32, word: string): string {
  return n.toString() + " " + word + (n == 1 ? "" : "s");
}

/// A token count the way people read it: 950, 12k, 1.4M.
export function tokens(n: f64): string {
  if (n < 1000) return (<i64>n).toString();
  if (n < 100000) {
    const k = Math.round(n / 100) / 10;
    return (k == Math.floor(k) ? (<i64>k).toString() : k.toString()) + "k";
  }
  if (n < 1000000) return (<i64>Math.round(n / 1000)).toString() + "k";
  const m = Math.round(n / 100000) / 10;
  return (m == Math.floor(m) ? (<i64>m).toString() : m.toString()) + "M";
}

/// "200k", "1.5M", "40000" as a number of tokens; -1 when it is none.
export function parseTokens(s: string): f64 {
  let t = s.trim().toLowerCase();
  let scale: f64 = 1;
  if (t.endsWith("k")) {
    scale = 1000;
    t = t.substring(0, t.length - 1);
  } else if (t.endsWith("m")) {
    scale = 1000000;
    t = t.substring(0, t.length - 1);
  }
  if (t.length == 0) return -1;
  for (let i = 0; i < t.length; i++) {
    const c = t.charCodeAt(i);
    if ((c < 48 || c > 57) && c != 46) return -1;
  }
  const n = parseFloat(t);
  if (isNaN(n) || n < 0) return -1;
  return Math.round(n * scale);
}

/// The first word of s, and the rest (trimmed).
export function firstWord(s: string): string {
  const t = s.trim();
  for (let i = 0; i < t.length; i++) {
    const c = t.charCodeAt(i);
    if (c == 32 || c == 9 || c == 10) return t.substring(0, i);
  }
  return t;
}

export function afterFirstWord(s: string): string {
  const t = s.trim();
  return t.substring(firstWord(t).length).trim();
}
