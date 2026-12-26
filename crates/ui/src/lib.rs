//! Everything the gpui and terminal clients share: the chat controller
//! ([`chat::Chat`]), the character-grid layout ([`layout`]), markdown, syntax
//! highlighting, theme, hints. A client only translates keys in and paints
//! rows out, so a behaviour change happens once here instead of twice.

pub mod chat;
pub mod cli;
mod command;
pub mod editor;
pub mod highlight;
pub mod layout;
pub mod markdown;
pub mod motion;
pub mod popup;
pub mod thumbs;
pub mod update;

use std::time::{Duration, Instant};

// ------------------------------------------------------------------ theme

/// One palette for every frontend. `0xRRGGBB`, so gpui's `rgb()` takes it
/// directly and the terminal splits it into bytes.
#[derive(Clone, Copy)]
pub struct Theme {
    pub bg: u32,
    /// Slightly lifted background: the input bar and popups.
    pub surface: u32,
    pub text: u32,
    pub dim: u32,
    pub accent: u32,
    /// Inline code.
    pub code: u32,
    /// Rules, borders, scrollbar thumbs: never text (2.99:1 on bg).
    pub faint: u32,
    /// Secondary text that must stay readable on bg and surface (WCAG AA,
    /// 4.5:1 on both): metadata, shortcut columns, line numbers.
    pub muted: u32,
    /// Selected text background.
    pub select: u32,
    /// Failures: red glyphs, error lines.
    pub error: u32,
    /// Subagents: their rail, badge and marker, so delegated work never
    /// reads like the main answer.
    pub agent: u32,
    /// Hyperlinks (underlined; readable on bg and surface).
    pub link: u32,
}

pub const NIGHT: Theme = Theme {
    // Neutral greys (no blue cast), as in zeron: content sits on near-black,
    // surfaces are a lighter wash of the same grey.
    bg: 0x0e0e0e,
    surface: 0x1e1e1e,
    text: 0xe5e5e5,
    dim: 0xa3a3a3,
    accent: 0x7ec48c,
    code: 0xd6ba82,
    faint: 0x525252,
    muted: 0x8e8e8e,
    agent: 0xb48ef0,
    link: 0x7ab4f5,
    // The accent at ~35% over the background, as zeron's selection.
    select: 0x2f4a36,
    error: 0xf07882,
};

// ------------------------------------------------------------------ hints

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Chat,
    Picker,
}

/// The bottom line: only the keys that do something *right now*.
pub fn hints(mode: Mode, typing: bool, generating: bool) -> &'static str {
    match mode {
        Mode::Picker => "enter open · ↑/↓ move · esc close · ctrl+u clear",
        Mode::Chat if generating && typing => "enter steer · shift+enter newline · esc stop",
        Mode::Chat if generating => "type to steer · esc stop · ctrl+o details",
        Mode::Chat if typing => "enter send · shift+enter newline · ctrl+c clear",
        Mode::Chat => "ctrl+p commands · ctrl+s sessions · ctrl+l model · f1 help",
    }
}

// ----------------------------------------------------------------- spinner

/// Rotating status words while the model works; changes every ~2s so the line
/// is visibly alive without being noisy.
pub const SPINNER: [&str; 6] = [
    "Thinking",
    "Pondering",
    "Considering",
    "Percolating",
    "Reticulating",
    "Mulling",
];

pub fn spinner_word(elapsed_secs: f64) -> &'static str {
    SPINNER[(elapsed_secs / 2.0) as usize % SPINNER.len()]
}

// ------------------------------------------------------------------ clock

/// Concrete numbers instead of a feeling: how long this turn has been running
/// and how long the last one actually took.
#[derive(Default)]
pub struct Clock {
    start: Option<Instant>,
    last: Option<Duration>,
}

impl Clock {
    pub fn start(&mut self) {
        self.start = Some(Instant::now());
    }

    pub fn finish(&mut self) -> Option<Duration> {
        let took = self.start.take()?.elapsed();
        self.last = Some(took);
        Some(took)
    }

    pub fn generating(&self) -> bool {
        self.start.is_some()
    }

    pub fn running_secs(&self) -> Option<f64> {
        self.start.map(|start| start.elapsed().as_secs_f64())
    }

    pub fn last_secs(&self) -> Option<f64> {
        self.last.map(|last| last.as_secs_f64())
    }

    /// `running 3s · last 1.3s`, `last 1.3s`, or empty.
    pub fn label(&self) -> String {
        match (self.running_secs(), self.last_secs()) {
            (Some(running), Some(last)) => format!("{running:.0}s · last {last:.1}s"),
            (Some(running), None) => format!("{running:.0}s"),
            (None, Some(last)) => format!("last {last:.1}s"),
            (None, None) => String::new(),
        }
    }
}

// ------------------------------------------------------------- transcript

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    /// Answer text (markdown).
    Assistant,
    /// One line of the model's reasoning.
    Thinking,
    /// A `js` program: `title\tsummary`.
    Program,
    /// One tool call inside the program above: `✓|✗\tverb\ttarget\tinfo`.
    Call,
    /// A run that failed: what happened and what to do.
    Fail,
    /// A subagent: `id\ttask\tstatus`, its calls (`Call` lines) under it.
    Agent,
    /// An image sent with a prompt: `label\tpath` (`[Image #1] shot.png · 640×480`).
    Image,
    /// Files the turn changed: `summary\tpath, path, …`.
    Changes,
}

/// Stored-body prefixes of the non-text parts of an answer. Answer text has
/// no prefix; a model writing a line that starts with one of these is rare
/// and only changes how that line is drawn.
pub const THINK: &str = "✻ ";
pub const PROGRAM: &str = "⏵ ";
pub const CALL: &str = "⎿ ";
pub const FAIL: &str = "⚠ ";
pub const AGENT: &str = "◆ ";
pub const IMAGE: &str = "▣ ";
pub const CHANGES: &str = "✎ ";

/// A call's output as the fifth field of its `⎿ ` line: one line, its
/// line breaks, tabs and backslashes escaped.
pub fn escape_output(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => {}
            ch => out.push(ch),
        }
    }
    out
}

/// The output [`escape_output`] stored.
pub fn unescape_output(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

fn classify(line: &str) -> Line {
    for (prefix, role) in [
        (THINK, Role::Thinking),
        (PROGRAM, Role::Program),
        (CALL, Role::Call),
        (FAIL, Role::Fail),
        (AGENT, Role::Agent),
        (IMAGE, Role::Image),
        (CHANGES, Role::Changes),
    ] {
        if let Some(text) = line.strip_prefix(prefix) {
            return Line {
                role,
                text: text.to_string(),
                at: None,
            };
        }
    }
    Line {
        role: Role::Assistant,
        text: line.to_string(),
        at: None,
    }
}

/// Lines of one answer (no prompts), e.g. a run still streaming.
pub fn answer_lines(text: &str) -> Vec<Line> {
    let body: Vec<String> = text.lines().map(String::from).collect();
    tidy(body.iter().map(|line| classify(line)).collect())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub role: Role,
    pub text: String,
    /// Its message's clock, as the body stores it (`2026-02-14 14:32`); on
    /// the message's first line ([crate::clock_text] is what shows).
    pub at: Option<String>,
}

/// Turns the stored body into renderable lines: `> ` marks a user message,
/// runs of blank lines collapse to one, and the trailing blank is dropped.
/// Prefix of every user-prompt line in a document body. Not `> `: that is a
/// markdown blockquote, which answers use too.
pub const USER: &str = "❯ ";

/// Body text for one user prompt: every line marked, so multi-line prompts
/// stay one turn.
/// The user's prompts in `body`, oldest first, each whole (its lines
/// joined): what alt+↑ steps back through.
pub fn prompts(body: &[String]) -> Vec<String> {
    let mut prompts: Vec<String> = Vec::new();
    let mut open = false;
    for line in transcript(body) {
        if line.role != Role::User {
            open = false;
            continue;
        }
        match prompts.last_mut() {
            Some(last) if open => {
                last.push('\n');
                last.push_str(&line.text);
            }
            _ => prompts.push(line.text),
        }
        open = true;
    }
    prompts.retain(|prompt| !prompt.trim().is_empty());
    prompts
}

pub fn user_turn(prompt: &str) -> String {
    prompt
        .lines()
        .map(|line| format!("{USER}{line}\n"))
        .collect()
}

/// Input text with the terminal's own codes cut out: whatever a terminal,
/// a clipboard or an ssh session wrapped around the text (`ESC[31m` colours,
/// `ESC]0;title` titles, cursor reports, bracketed-paste markers) is not
/// part of what was written. Newlines and tabs stay; CRLF and a lone CR
/// become newlines, and other control characters go.
pub fn clean(text: &str) -> String {
    let text = if text.contains('\r') {
        text.replace("\r\n", "\n")
    } else {
        text.to_string()
    };
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => out.push('\n'),
            '\n' | '\t' => out.push(c),
            '\u{1b}' => skip_escape(&mut chars),
            // Other C0 and C1 controls (BEL, BS, DEL…), and the byte-order mark.
            c if c.is_control() || c == '\u{feff}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Drops the rest of the escape sequence that follows an ESC.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars>) {
    let Some(next) = chars.next() else {
        return;
    };
    match next {
        // CSI: parameters and intermediates, ended by a final byte.
        '[' => {
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) || !('\u{20}'..='\u{3f}').contains(&c) {
                    break;
                }
            }
        }
        // OSC, DCS, SOS, PM, APC: a string, ended by BEL or ST (ESC \).
        ']' | 'P' | 'X' | '^' | '_' => {
            while let Some(c) = chars.next() {
                if c == '\u{07}' {
                    break;
                }
                if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        }
        // A two-character sequence; a charset designation takes one more.
        '\u{20}'..='\u{2f}' => {
            chars.next();
        }
        _ => {}
    }
}

/// The clock line that stamps a message written now:
/// `[2026-02-14 14:32:07]`, on the line before it. Not a line of the
/// transcript itself.
pub fn clock_line(now: std::time::SystemTime) -> String {
    let at: chrono::DateTime<chrono::Local> = now.into();
    format!("[{}]\n", at.format(STAMP_SECONDS))
}

/// The clock a body line carries, if it is one: the text between the
/// brackets of a [`clock_line`].
fn line_clock(line: &str) -> Option<&str> {
    stored_clock(line.trim().strip_prefix('[')?.strip_suffix(']')?)
}

/// How a body stores a clock, and how one written before seconds were.
const STAMP_SECONDS: &str = "%Y-%m-%d %H:%M:%S";
const STAMP_MINUTES: &str = "%Y-%m-%d %H:%M";

/// A clock's text, if it is one (`2026-02-14 14:32:07`, or a stamp from
/// before seconds). A line that only looks like one (a model writing
/// `[5 minutes] to run`) stays an answer line.
fn stored_clock(text: &str) -> Option<&str> {
    let text = text.trim();
    let bytes = text.as_bytes();
    let clock = bytes.len() == 16 && minutes(bytes);
    let seconds = bytes.len() == 19
        && minutes(bytes)
        && bytes[16] == b':'
        && bytes[17..].iter().all(u8::is_ascii_digit);
    (clock || seconds).then_some(text)
}

/// The `2026-02-14 14:32` part of a stamp.
fn minutes(bytes: &[u8]) -> bool {
    let digits = |range: std::ops::Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|part| part.iter().all(u8::is_ascii_digit))
    };
    digits(0..4)
        && bytes.get(4) == Some(&b'-')
        && digits(5..7)
        && bytes.get(7) == Some(&b'-')
        && digits(8..10)
        && bytes.get(10) == Some(&b' ')
        && digits(11..13)
        && bytes.get(13) == Some(&b':')
        && digits(14..16)
}

/// What the gutter shows for a stored clock: the time of day to the second
/// (`14:32:07`). None when it is not a clock.
pub fn clock_text(stored: &str) -> Option<String> {
    let stored = stored_clock(stored)?;
    let at = chrono::NaiveDateTime::parse_from_str(stored, STAMP_SECONDS)
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(stored, STAMP_MINUTES))
        .ok()?;
    Some(at.format("%H:%M:%S").to_string())
}

/// Sessions written before USER marked prompts with `> `, same as a markdown
/// quote. A prompt was always one line, after a blank (answers end in `\n\n`),
/// and the answer followed directly; a quote line rarely fits all three.
fn legacy_prompt(body: &[String], index: usize) -> Option<&str> {
    let text = body[index].strip_prefix("> ")?;
    let after_blank = index == 0 || body[index - 1].trim().is_empty();
    let answer_next = body
        .get(index + 1)
        .is_none_or(|next| !next.trim().is_empty() && !next.starts_with('>'));
    (after_blank && answer_next).then_some(text)
}

pub fn transcript(body: &[String]) -> Vec<Line> {
    let legacy = !body.iter().any(|line| line.starts_with(USER));
    transcript_lines(body, legacy)
}

/// Lines of a run in flight: answers, and the prompts typed while it
/// worked (`❯ ` lines, each under its clock), as the stored transcript
/// reads them.
pub fn live_lines(text: &str) -> Vec<Line> {
    let body: Vec<String> = text.lines().map(String::from).collect();
    transcript_lines(&body, false)
}

/// Where a transcript parse stopped, to resume it: the pending clock
/// for the next line, the last text line's role, and the blank line
/// waiting on its judgment (see TranscriptParser).
pub(crate) type ParseState = (Option<String>, Option<Role>, Option<Line>);

/// Incremental transcript parser. Feeding the body line by line (with
/// each line's index, which legacy prompts look around) produces
/// exactly the lines transcript_lines produces over the whole body,
/// so a grown transcript only parses its new tail. The state between
/// lines is the pending clock and the tidying of blank lines: a blank
/// survives only between two assistant lines, which is known only
/// when the next text line lands, so blanks wait.
pub(crate) struct TranscriptParser {
    legacy: bool,
    at: Option<String>,
    prev_nonblank: Option<Role>,
    pending_blank: Option<Line>,
    out: Vec<Line>,
}

impl TranscriptParser {
    pub(crate) fn new(legacy: bool) -> Self {
        TranscriptParser {
            legacy,
            at: None,
            prev_nonblank: None,
            pending_blank: None,
            out: Vec::new(),
        }
    }

    /// Pick up mid-body: the lines parsed so far, and where that parse
    /// stopped.
    pub(crate) fn resume(legacy: bool, state: ParseState, out: Vec<Line>) -> Self {
        TranscriptParser {
            legacy,
            at: state.0,
            prev_nonblank: state.1,
            pending_blank: state.2,
            out,
        }
    }

    pub(crate) fn push(&mut self, body: &[String], index: usize) {
        let line = &body[index];
        // A clock line stamps the message under it; it is no line of its own.
        if let Some(clock) = line_clock(line) {
            self.at = Some(clock.to_string());
            return;
        }
        let prompt = if self.legacy {
            legacy_prompt(body, index)
        } else {
            line.strip_prefix(USER)
        };
        let mut parsed = match prompt {
            Some(text) => Line {
                role: Role::User,
                text: text.to_string(),
                at: None,
            },
            None => classify(line),
        };
        parsed.at = self.at.take();
        if parsed.text.trim().is_empty() {
            // Blanks wait for the next text line to judge them; only
            // the first of a run can survive (tidy drops the rest).
            if self.pending_blank.is_none() {
                self.pending_blank = Some(parsed);
            }
            return;
        }
        if let Some(blank) = self.pending_blank.take() {
            let keep =
                self.prev_nonblank == Some(Role::Assistant) && parsed.role == Role::Assistant;
            if keep {
                self.out.push(blank);
            }
        }
        self.prev_nonblank = Some(parsed.role);
        self.out.push(parsed);
    }

    /// Where the parse stopped, without giving it up.
    pub(crate) fn state(&self) -> ParseState {
        (
            self.at.clone(),
            self.prev_nonblank,
            self.pending_blank.clone(),
        )
    }

    pub(crate) fn out_len(&self) -> usize {
        self.out.len()
    }

    /// The lines so far, and where the parse stopped.
    pub(crate) fn finish_and_state(self) -> (Vec<Line>, ParseState) {
        (self.out, (self.at, self.prev_nonblank, self.pending_blank))
    }
}

fn transcript_lines(body: &[String], legacy: bool) -> Vec<Line> {
    let mut parser = TranscriptParser::new(legacy);
    for index in 0..body.len() {
        parser.push(body, index);
    }
    parser.finish_and_state().0
}

fn tidy(raw: Vec<Line>) -> Vec<Line> {
    // A blank line only survives between two assistant lines, where it is a
    // paragraph break inside one answer. Separator blanks between turns are
    // dropped: the `>` and `⏺` markers already separate them.
    let mut lines: Vec<Line> = Vec::with_capacity(raw.len());
    for (index, line) in raw.iter().enumerate() {
        if !line.text.trim().is_empty() {
            lines.push(line.clone());
            continue;
        }
        // Blank: keep it only when assistant text surrounds it on both sides.
        let previous = raw[..index]
            .iter()
            .rev()
            .find(|line| !line.text.trim().is_empty());
        let next = raw[index + 1..]
            .iter()
            .find(|line| !line.text.trim().is_empty());
        let keep = matches!(
            (previous, next),
            (Some(previous), Some(next))
                if previous.role == Role::Assistant && next.role == Role::Assistant
        );
        let already_blank = lines.last().is_some_and(|line| line.text.trim().is_empty());
        if keep && !already_blank {
            lines.push(line.clone());
        }
    }
    lines
}

// ----------------------------------------------------------------- picker

#[derive(Clone)]
pub struct Item {
    pub id: u64,
    pub label: String,
}

/// How well `query` matches `label`, higher is better; None when it does not.
/// Every space-separated word of the query must appear in order as a
/// subsequence (`nse` finds "New session"). A contiguous match beats a
/// scattered one, and characters at word starts weigh most, so `sm` ranks
/// "Switch model" above "shroom".
pub fn fuzzy(query: &str, label: &str) -> Option<i64> {
    let text: Vec<char> = label.to_lowercase().chars().collect();
    let joined: String = text.iter().collect();
    let mut total = 0;
    for word in query.to_lowercase().split_whitespace() {
        let word: Vec<char> = word.chars().collect();
        let mut score = run_score(&word, &text)?;
        let needle: String = word.iter().collect();
        if let Some(byte) = joined.find(&needle) {
            let at = joined[..byte].chars().count();
            // A whole substring helps only where it starts a word; inside a
            // word ("tl" in "settle") it is a coincidence, not intent.
            if word_start(&text, at) {
                score += 4 * word.len() as i64 + 12;
            }
        }
        total += score;
    }
    Some(total)
}

fn word_start(text: &[char], at: usize) -> bool {
    at == 0 || !text[at - 1].is_alphanumeric()
}

/// Best placement of `word` in `text` as runs of adjacent letters, each run
/// after the first beginning at a word start (`swmo` in "Switch model"; a
/// single letter may sit anywhere). Letters strewn mid-word match nothing:
/// they are noise, not intent. Exact over all placements (small DP), so the
/// first `s` of "Switch session" can't block the run in "session".
fn run_score(word: &[char], text: &[char]) -> Option<i64> {
    let bonus = |at: usize, joined: bool| {
        1 + if word_start(text, at) { 8 } else { 0 } + if joined { 3 } else { 0 }
    };
    // best[j]: score with the current letter of `word` at text[j].
    let mut best: Vec<Option<i64>> = text
        .iter()
        .enumerate()
        .map(|(at, c)| (*c == word[0]).then(|| bonus(at, false)))
        .collect();
    for wanted in &word[1..] {
        let mut next = vec![None; text.len()];
        for at in 0..text.len() {
            if text[at] != *wanted {
                continue;
            }
            let joined = at > 0 && best[at - 1].is_some();
            let from_run = if joined {
                best[at - 1].map(|s| s + bonus(at, true))
            } else {
                None
            };
            let from_jump = if word_start(text, at) {
                best[..at]
                    .iter()
                    .flatten()
                    .max()
                    .map(|s| s + bonus(at, false))
            } else {
                None
            };
            next[at] = from_run.max(from_jump);
        }
        best = next;
    }
    // Earlier is slightly better: names, not their tails.
    best.iter()
        .enumerate()
        .filter_map(|(at, score)| Some(score.as_ref()? - (at as i64).min(20) / 4))
        .max()
}

/// Keyboard menu with type-to-filter. One instance per menu; the frontend only
/// paints [`Picker::visible`] and forwards keys to the methods below.
#[derive(Default)]
pub struct Picker {
    pub query: String,
    items: Vec<Item>,
    index: usize,
    /// First visible match. It moves only when the selection would leave
    /// the window, so moving up or down doesn't make the list jump.
    top: std::cell::Cell<usize>,
    /// The wheel moved the view: it stays where it was put, even with the
    /// selection out of sight, until the keyboard moves the selection.
    free: std::cell::Cell<bool>,
}

impl Picker {
    pub fn set_items(&mut self, items: Vec<Item>) {
        self.items = items;
        self.index = 0;
        self.follow();
    }

    /// The view follows the selection again (after keys, filtering).
    fn follow(&self) {
        self.free.set(false);
    }

    /// Scroll the view by `rows` (> 0 down), `window` rows tall, leaving the
    /// selection where it is: the desktop wheel.
    pub fn scroll_by(&self, rows: isize, window: usize) {
        let max = self.len().saturating_sub(window);
        let top = self.top.get().saturating_add_signed(rows).min(max);
        self.top.set(top);
        self.free.set(true);
    }

    /// Change one item's label in place (filter and selection unchanged).
    pub fn relabel(&mut self, id: u64, label: String) {
        if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
            item.label = label;
        }
    }

    pub fn query_typed(&self) -> bool {
        !self.query.is_empty()
    }

    pub fn push(&mut self, character: char) {
        self.query.push(character);
        self.index = 0;
        self.follow();
    }

    pub fn backspace(&mut self) {
        self.query.pop();
        self.index = 0;
        self.follow();
    }

    /// ctrl+backspace: the query's last word, and the spaces after it.
    pub fn backspace_word(&mut self) {
        let kept = self.query.trim_end().len();
        let cut = self.query[..kept]
            .rfind(char::is_whitespace)
            .map_or(0, |at| at + 1);
        self.query.truncate(cut);
        self.index = 0;
        self.follow();
    }

    pub fn clear(&mut self) {
        self.query.clear();
        self.index = 0;
        self.follow();
    }

    /// Items matching the query, best first (fuzzy; see [`fuzzy`]); all of
    /// them in their own order while the query is empty.
    pub fn matches(&self) -> Vec<&Item> {
        let query = self.query.trim();
        if query.is_empty() {
            return self.items.iter().collect();
        }
        let mut scored: Vec<(i64, &Item)> = self
            .items
            .iter()
            .filter_map(|item| Some((fuzzy(query, &item.label)?, item)))
            .collect();
        // Stable: equal scores keep the menu's own order.
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        scored.into_iter().map(|(_, item)| item).collect()
    }

    pub fn len(&self) -> usize {
        self.matches().len()
    }

    pub fn is_empty(&self) -> bool {
        self.matches().is_empty()
    }

    pub fn move_by(&mut self, delta: isize) {
        let len = self.matches().len();
        if len == 0 {
            self.index = 0;
            return;
        }
        self.index = (self.index as isize + delta).clamp(0, len as isize - 1) as usize;
        self.follow();
    }

    pub fn select(&mut self, index: usize) {
        self.index = index.min(self.len().saturating_sub(1));
        self.follow();
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn selected(&self) -> Option<u64> {
        self.matches().get(self.index).map(|item| item.id)
    }

    /// At most `rows` entries, scrolled so the selection stays visible.
    /// Returns absolute index + item so the frontend can highlight correctly.
    pub fn visible(&self, rows: usize) -> Vec<(usize, &Item)> {
        let matched = self.matches();
        if matched.is_empty() || rows == 0 {
            return Vec::new();
        }
        let mut top = self.top.get().min(matched.len().saturating_sub(rows));
        if !self.free.get() {
            if self.index < top {
                top = self.index;
            }
            if self.index >= top + rows {
                top = self.index + 1 - rows;
            }
        }
        self.top.set(top);
        matched
            .into_iter()
            .enumerate()
            .skip(top)
            .take(rows)
            .collect()
    }

    /// Matches `start..start + count` (for a view mid-scroll).
    pub fn window(&self, start: usize, count: usize) -> Vec<(usize, &Item)> {
        self.matches()
            .into_iter()
            .enumerate()
            .skip(start)
            .take(count)
            .collect()
    }

    /// The first visible match, as of the last [`Picker::visible`].
    pub fn top(&self) -> usize {
        self.top.get()
    }

    /// Widest label, in cells: the menu sizes to it, not to the filter.
    pub fn widest(&self) -> usize {
        use unicode_width::UnicodeWidthStr;
        self.items
            .iter()
            .map(|item| item.label.replace('\t', "  ").width())
            .max()
            .unwrap_or(0)
    }

    /// `3/12` for the menu title, or `0/0`.
    pub fn counter(&self) -> String {
        let total = self.matches().len();
        if total == 0 {
            "0/0".to_string()
        } else {
            format!("{}/{}", self.index + 1, total)
        }
    }
}

/// WCAG contrast ratio of two `0xRRGGBB` colours (1..21).
pub fn contrast(a: u32, b: u32) -> f64 {
    let luminance = |rgb: u32| {
        let channel = |shift: u32| {
            let c = f64::from((rgb >> shift) & 0xff) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
    };
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::{Item, NIGHT, Picker, contrast, fuzzy};

    #[test]
    fn every_text_colour_is_readable_on_every_background() {
        let texts = [
            ("text", NIGHT.text),
            ("dim", NIGHT.dim),
            ("muted", NIGHT.muted),
            ("accent", NIGHT.accent),
            ("code", NIGHT.code),
            ("agent", NIGHT.agent),
            ("error", NIGHT.error),
        ];
        for (name, colour) in texts {
            for (on, bg) in [("bg", NIGHT.bg), ("surface", NIGHT.surface)] {
                let ratio = contrast(colour, bg);
                assert!(ratio >= 4.5, "{name} on {on}: {ratio:.2} < 4.5 (WCAG AA)");
            }
        }
        assert!(
            contrast(NIGHT.faint, NIGHT.bg) < 4.5,
            "faint is for rules only"
        );
    }

    #[test]
    fn fuzzy_finds_subsequences_and_ranks_sensibly() {
        assert!(
            fuzzy("nse", "New session").is_some(),
            "in-order subsequence"
        );
        assert!(fuzzy("xyz", "New session").is_none());
        assert!(
            fuzzy("thin", "Delete this session").is_none(),
            "strewn letters are noise"
        );
        assert!(fuzzy("thin", "Thinking: next level").is_some());
        assert!(
            fuzzy("swmo", "Switch model…").is_some(),
            "runs from word starts"
        );
        assert!(fuzzy("sn", "New session").is_none(), "order matters");
        assert!(
            fuzzy("sess new", "New session").is_some(),
            "every word, any order"
        );
        let rank = |query: &str, a: &str, b: &str| fuzzy(query, a) > fuzzy(query, b);
        assert!(fuzzy("tl", "Thinking level").is_some(), "initials match");
        assert!(
            fuzzy("tv", "Thinking level").is_none(),
            "a mid-word jump doesn't"
        );
        assert!(
            fuzzy("tl", "Thinking level") > fuzzy("tl", "settle"),
            "initials beat a run inside a word"
        );
        assert!(
            rank("model", "Switch model…", "Compaction models…"),
            "earlier wins a tie"
        );
        assert!(
            rank("del", "Delete this session", "Thinking level"),
            "contiguous beats scattered"
        );
        assert!(
            rank("SES", "Switch session…", "Show reasoning"),
            "case-insensitive"
        );
    }

    #[test]
    fn picker_sorts_by_score_and_keeps_order_when_empty() {
        let mut picker = Picker::default();
        let item = |id, label: &str| Item {
            id,
            label: label.into(),
        };
        picker.set_items(vec![
            item(1, "Show reasoning"),
            item(2, "Switch session…"),
            item(3, "Quit"),
        ]);
        let ids = |picker: &Picker| {
            picker
                .matches()
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&picker), [1, 2, 3]);
        for c in "ses".chars() {
            picker.push(c);
        }
        assert_eq!(ids(&picker), [2], "only real matches: no strewn letters");
        assert_eq!(picker.selected(), Some(2));
    }

    #[test]
    fn legacy_prompts_vs_quotes() {
        let body: Vec<String> = "> hi\nanswer\n\n> quote\n>\n> more\n\n> next\nok"
            .lines()
            .map(String::from)
            .collect();
        let users: Vec<_> = super::transcript(&body)
            .into_iter()
            .filter(|line| line.role == super::Role::User)
            .map(|line| line.text)
            .collect();
        assert_eq!(users, ["hi", "next"]);
    }

    /// The whole-body parse and its tidy, kept as the oracle the
    /// incremental parser is checked against.
    fn reference_lines(body: &[String], legacy: bool) -> Vec<super::Line> {
        let mut raw: Vec<super::Line> = Vec::new();
        let mut at: Option<String> = None;
        for (index, line) in body.iter().enumerate() {
            if let Some(clock) = super::line_clock(line) {
                at = Some(clock.to_string());
                continue;
            }
            let prompt = if legacy {
                super::legacy_prompt(body, index)
            } else {
                line.strip_prefix(super::USER)
            };
            let mut parsed = match prompt {
                Some(text) => super::Line {
                    role: super::Role::User,
                    text: text.to_string(),
                    at: None,
                },
                None => super::classify(line),
            };
            parsed.at = at.take();
            raw.push(parsed);
        }
        super::tidy(raw)
    }

    #[test]
    fn incremental_parse_matches_the_whole_body_parse() {
        fn keys(lines: &[super::Line]) -> Vec<(String, Option<String>, String)> {
            lines
                .iter()
                .map(|line| {
                    (
                        line.text.clone(),
                        line.at.clone(),
                        format!("{:?}", line.role),
                    )
                })
                .collect()
        }
        let bodies: Vec<Vec<String>> = [
            "",
            "\n",
            "\n\n\n",
            "hello",
            "hello\n\nworld\n\n",
            "\n\nhello\n\n\nworld",
            "❯ question\n\nanswer one\n\n\nanswer two\n❯ followup\n\nlast",
            "❯ question\n\n\n❯ followup\n\n",
            "[2026-01-01 10:00:00]\n❯ question\n\n[2026-01-01 10:01:00]\n\nanswer",
            "> hi\nanswer\n\n> quote\n>\n> more\n\n> next\nok",
            "one\n   \n\ntwo\n\n❯ three\n\n\nfour\n",
        ]
        .iter()
        .map(|body| body.lines().map(String::from).collect())
        .collect();
        for body in &bodies {
            for legacy in [false, true] {
                let want = keys(&reference_lines(body, legacy));
                assert_eq!(
                    keys(&super::transcript_lines(body, legacy)),
                    want,
                    "body: {body:?} legacy: {legacy}"
                );
                // Resuming mid-body lands on the same lines.
                for at in [0, 1, body.len() / 2, body.len()] {
                    let at = at.min(body.len());
                    let mut parser = super::TranscriptParser::new(legacy);
                    for index in 0..at {
                        parser.push(body, index);
                    }
                    let (out, state) = parser.finish_and_state();
                    let mut resumed = super::TranscriptParser::resume(legacy, state, out);
                    for index in at..body.len() {
                        resumed.push(body, index);
                    }
                    assert_eq!(
                        keys(&resumed.finish_and_state().0),
                        want,
                        "resume at {at}: {body:?} legacy: {legacy}"
                    );
                }
            }
        }
    }

    #[test]
    fn terminal_junk_is_cut_out_of_input() {
        let cases = [
            ("\u{1b}[31mred\u{1b}[0m", "red"),
            ("\u{1b}[200mhello\u{1b}[201~", "hello"),
            ("\u{1b}]0;a title\u{07}after", "after"),
            ("\u{1b}]8;;file:///x\u{1b}\\link", "link"),
            ("\u{1b}[1;2Hsaved\u{1b}7\u{1b}8", "saved"),
            ("\u{1b}(Bplain", "plain"),
            ("bell\u{07}\u{08}del\u{7f}c1\u{9b}", "belldelc1"),
            ("byte\u{feff}order", "byteorder"),
            ("dangling\u{1b}", "dangling"),
            ("a\r\nb\rc", "a\nb\nc"),
            ("tab\tkept", "tab\tkept"),
            ("café ✨ kept", "café ✨ kept"),
        ];
        for (input, want) in cases {
            assert_eq!(super::clean(input), want, "{input:?}");
        }
    }

    #[test]
    fn a_clock_line_stamps_the_message_below_it() {
        let body: Vec<String> = format!(
            "{}{}hi\nanswer\n\n{}a later note\n",
            super::clock_line(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_770_000_000)
            ),
            crate::USER,
            super::clock_line(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_770_000_600)
            ),
        )
        .lines()
        .map(String::from)
        .collect();
        let lines = super::transcript(&body);
        assert!(
            lines.iter().all(|line| !line.text.contains("2026")),
            "clock lines are not lines: {lines:?}"
        );
        assert_eq!(lines[0].role, Role::User);
        assert_eq!(lines[0].text, "hi");
        assert!(lines[0].at.is_some(), "the prompt carries its clock");
        assert_eq!(lines[1].at, None, "the answer has none of its own");
        let note = lines.last().unwrap();
        assert_eq!(note.text, "a later note");
        assert!(note.at.is_some(), "the note carries its own");
        assert_ne!(lines[0].at, note.at);
    }

    #[test]
    fn a_clock_reads_as_the_time_of_day() {
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_770_000_000);
        let line = super::clock_line(now);
        let stored = line.trim().strip_prefix('[').unwrap();
        assert!(stored.ends_with(']'), "{line:?}");
        let stored = stored.trim_end_matches(']');
        assert_eq!(super::clock_text(stored).unwrap(), &stored[11..19]);
        assert_eq!(super::clock_text(stored).unwrap().len(), 8, "eight cells");
        // A stamp written before seconds existed still reads.
        assert_eq!(super::clock_text("2026-02-14 09:05").unwrap(), "09:05:00");
        assert_eq!(super::clock_text("not a clock"), None);
        assert_eq!(super::clock_text("[5 minutes]"), None);
    }

    #[test]
    fn a_line_that_only_starts_like_a_clock_stays_an_answer() {
        let body: Vec<String> = format!("{}[5 minutes] to run", super::user_turn("time it"))
            .lines()
            .map(String::from)
            .collect();
        let lines = super::transcript(&body);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[1].role, Role::Assistant);
        assert_eq!(lines[1].text, "[5 minutes] to run", "kept as text");
        assert_eq!(lines[1].at, None, "and not taken for a clock");
    }

    #[test]
    fn quotes_in_answers_stay_with_the_answer() {
        let body: Vec<String> = format!("{}answer\n> a quote\n", super::user_turn("two\nlines"))
            .lines()
            .map(String::from)
            .collect();
        let roles: Vec<_> = super::transcript(&body)
            .into_iter()
            .map(|line| line.role)
            .collect();
        use super::Role::*;
        assert_eq!(roles, [User, User, Assistant, Assistant]);
    }

    use super::*;

    fn item(id: u64, label: &str) -> Item {
        Item {
            id,
            label: label.to_string(),
        }
    }

    #[test]
    fn type_to_filter_keeps_selection_in_range() {
        let mut picker = Picker::default();
        picker.set_items(vec![
            item(1, "fix login bug"),
            item(2, "add tests"),
            item(3, "login copy"),
        ]);

        assert_eq!(picker.len(), 3);
        picker.move_by(2);
        assert_eq!(picker.selected(), Some(3));

        for character in "log".chars() {
            picker.push(character);
        }
        assert_eq!(picker.len(), 2);
        assert_eq!(picker.selected(), Some(3), "index resets to the best match");

        picker.backspace();
        assert_eq!(picker.len(), 2);
        picker.clear();
        assert_eq!(picker.len(), 3);
    }

    #[test]
    fn window_keeps_the_selection_visible() {
        let mut picker = Picker::default();
        picker.set_items((0..12).map(|id| item(id, &format!("s{id}"))).collect());
        picker.move_by(9);
        let visible = picker.visible(5);
        assert_eq!(visible.len(), 5);
        assert!(visible.iter().any(|(index, _)| *index == 9));
        assert_eq!(picker.counter(), "10/12");
        // Moving back up inside the window doesn't move the window.
        let top = picker.top();
        picker.move_by(-2);
        picker.visible(5);
        assert_eq!(
            picker.top(),
            top,
            "stable while the selection stays in view"
        );
        picker.move_by(-9);
        picker.visible(5);
        assert_eq!(picker.top(), 0, "follows it past the edge");
        // The wheel scrolls the view, not the selection.
        picker.scroll_by(4, 5);
        picker.visible(5);
        assert_eq!(
            (picker.top(), picker.index()),
            (4, 0),
            "view moved, selection stayed"
        );
        picker.scroll_by(100, 5);
        assert_eq!(picker.top(), 7, "stops at the end");
        picker.move_by(1);
        picker.visible(5);
        assert_eq!(picker.top(), 1, "a key brings the selection back into view");
        assert_eq!(picker.widest(), 3);
    }

    #[test]
    fn transcript_marks_users_and_collapses_blank_runs() {
        let body: Vec<String> = ["", "> hi", "hello", "", "", "again", ""]
            .iter()
            .map(|line| line.to_string())
            .collect();
        let lines = transcript(&body);
        // Leading blanks and blank runs collapse; one separator blank stays.
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].role, Role::User);
        assert_eq!(lines[0].text, "hi");
        assert_eq!(lines[1].text, "hello");
        assert_eq!(lines[2].text, "");
        assert_eq!(lines[3].text, "again");
    }
}
