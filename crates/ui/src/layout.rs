//! Row layout shared by every frontend.
//!
//! A [`Row`] is exactly one line of the screen, already wrapped. Widths are
//! counted in monospace cells. The terminal prints rows as-is. The window
//! draws prose runs ([`Face::Sans`]) in a proportional font: it sets a
//! [`Style`] whose `measure` gives their width in cells, so they wrap
//! where they really end; tool rows, code and tables stay monospace.

use std::ops::Range;
use std::sync::Arc;

use crate::editor::Editor;
use crate::highlight::Token;
use crate::markdown::{self, Block, Ink};
use crate::{Line, NIGHT, Role, transcript};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Which font a run is drawn in. The terminal draws every face in its one
/// font; the window uses a proportional font for prose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Face {
    /// Tool rows, code, tables, markers: everything that aligns on cells.
    #[default]
    Mono,
    /// Prose: answers, prompts, reasoning.
    Sans,
    /// A heading, level 1..=3: prose, larger.
    Title(u8),
    /// What is typed in the prompt: prose, in the window's text field's
    /// input type (Material 3 BodyLarge).
    Input,
}

/// Colour and weight of one run. Colours are `0xRRGGBB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Paint {
    pub fg: u32,
    pub bg: Option<u32>,
    /// A hover band, not panel fill: the terminal paints the bg, the window
    /// its own state layer over the pane (fill there is the card behind it).
    pub hover: bool,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub face: Face,
}

impl Paint {
    pub const fn fg(fg: u32) -> Self {
        Self {
            fg,
            bg: None,
            hover: false,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            face: Face::Mono,
        }
    }
    pub const fn sans(mut self) -> Self {
        self.face = Face::Sans;
        self
    }
    pub const fn input(mut self) -> Self {
        self.face = Face::Input;
        self
    }
    pub const fn on(mut self, bg: u32) -> Self {
        self.bg = Some(bg);
        self
    }
    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }
    pub const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }
}

pub const TEXT: Paint = Paint::fg(NIGHT.text);
pub const DIM: Paint = Paint::fg(NIGHT.dim);
pub const ACCENT: Paint = Paint::fg(NIGHT.accent);
pub const BAND: Paint = TEXT.on(NIGHT.surface);

/// Width in cells of `text` drawn in a proportional face (`bold` or not).
/// Width of a run of text in cells, by its paint (face, weight, slant).
pub type Measure = std::rc::Rc<dyn Fn(&str, Paint) -> f32>;

/// How a client draws prose, set once per frame ([`set_style`]).
#[derive(Clone)]
pub struct Style {
    /// Width of proportional text in cells; None: every face is one cell
    /// per column (the terminal).
    pub measure: Option<Measure>,
    /// Prose wraps at most this many cells wide (the reading measure);
    /// code, tables and tool rows use the whole width.
    pub prose: usize,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            measure: None,
            prose: usize::MAX,
        }
    }
}

thread_local! {
    static STYLE: std::cell::RefCell<Style> = std::cell::RefCell::new(Style::default());
}

/// The style the next layouts on this thread use.
pub fn set_style(style: Style) {
    STYLE.with(|current| *current.borrow_mut() = style);
}

fn prose_width() -> usize {
    STYLE.with(|style| style.borrow().prose)
}

/// A client that draws prose itself (the window): no terminal markers.
fn pixels() -> bool {
    STYLE.with(|style| style.borrow().measure.is_some())
}

/// Width of `text` drawn with `paint`, in cells (fractional for prose in
/// a proportional font).
pub fn text_width(text: &str, paint: Paint) -> f32 {
    STYLE.with(|style| match (&style.borrow().measure, paint.face) {
        (Some(measure), face) if face != Face::Mono => measure(text, paint),
        _ => text.width() as f32,
    })
}

/// `text` in `room` cells drawn with `paint`: whole when it fits, else its
/// longest prefix that does with an ellipsis.
fn fit_ellipsis(text: &str, paint: Paint, room: f32) -> String {
    if text_width(text, paint) <= room {
        return text.to_string();
    }
    let dots = text_width("…", paint);
    format!(
        "{}…",
        fit_prefix(text, paint, (room - dots).max(0.0)).trim_end()
    )
}

/// Longest prefix of `text` that fits in `room` cells drawn with `paint`.
fn fit_prefix(text: &str, paint: Paint, room: f32) -> String {
    let room = room.max(0.0);
    let mut piece =
        if paint.face == Face::Mono || STYLE.with(|style| style.borrow().measure.is_none()) {
            clip(text, room as usize)
        } else {
            let mut used = 0.0;
            let mut end = 0;
            for (at, ch) in text.char_indices() {
                let w = text_width(ch.encode_utf8(&mut [0; 4]), paint);
                if used + w > room {
                    break;
                }
                used += w;
                end = at + ch.len_utf8();
            }
            text[..end].to_string()
        };
    // Widths counted per character can still disagree with the whole
    // string's (control chars, emoji sequences): the piece must fit by
    // the same measure the row is laid out with.
    while !piece.is_empty() && text_width(&piece, paint) > room {
        piece.pop();
    }
    piece
}

/// A rounded backdrop behind a block of rows: a prompt or a code panel.
/// The terminal paints their cells' background; the window draws a card
/// behind the rows instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    Prompt,
    Code,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub paint: Paint,
    /// Target URL when this run is part of a hyperlink. Wrapped fragments
    /// share the same `Arc` so terminals group them under one OSC 8 id.
    pub link: Option<Arc<str>>,
}

pub fn run(text: impl Into<String>, paint: Paint) -> Run {
    Run {
        text: text.into(),
        paint,
        link: None,
    }
}

pub fn link_run(text: impl Into<String>, paint: Paint, link: Arc<str>) -> Run {
    Run {
        text: text.into(),
        paint,
        link: Some(link),
    }
}

/// Visual style of a linked run: underlined, and using the link colour for
/// non-dim/non-code foregrounds so inline code and secondary `(url)` stay calm.
fn link_paint(mut paint: Paint) -> Paint {
    paint.underline = true;
    if paint.fg != NIGHT.dim && paint.fg != NIGHT.code && paint.fg != NIGHT.muted {
        paint.fg = NIGHT.link;
    }
    paint
}

/// Split plain text into runs, linking any bare `http://`, `https://`, or
/// `file://` URLs. Shares the same `Arc<str>` across each URL so wrapping
/// keeps all pieces bound together.
pub fn linkify(text: &str, paint: Paint) -> Row {
    let urls = markdown::find_urls(text);
    if urls.is_empty() {
        return vec![run(text, paint)];
    }
    let mut out = Vec::with_capacity(urls.len() * 2 + 1);
    let mut at = 0;
    let url_paint = link_paint(paint);
    for range in urls {
        if range.start > at {
            out.push(run(&text[at..range.start], paint));
        }
        let url = &text[range.start..range.end];
        out.push(link_run(url, url_paint, Arc::from(url)));
        at = range.end;
    }
    if at < text.len() {
        out.push(run(&text[at..], paint));
    }
    out
}

/// One screen line. Never wider than the width it was laid out for.
pub type Row = Vec<Run>;

pub fn width(row: &[Run]) -> usize {
    row.iter().map(|run| run.text.width()).sum()
}

/// The row's width without trailing blank cells: where its content ends,
/// for rows padded out to the column.
pub fn trimmed_width(row: &[Run]) -> usize {
    let mut width = width(row);
    for run in row.iter().rev() {
        let trimmed = run.text.trim_end().width();
        width -= run.text.width() - trimmed;
        if trimmed > 0 {
            break;
        }
    }
    width
}

/// Inline code's plate in the window (a warm wash of the code colour).
pub const CODE_WASH: u32 = 0x26231c;

/// The pointer is over a folded run's row: a band, the mark in the accent.
pub fn hover_row(row: &mut Row) {
    let mut mark = true;
    for run in row.iter_mut() {
        run.paint.bg = Some(NIGHT.surface);
        run.paint.hover = true;
        // The mark ("▸ ", "▾ ") leads the row.
        if mark && !run.text.trim().is_empty() {
            run.paint.fg = NIGHT.accent;
            run.paint.bold = true;
            mark = false;
        }
    }
}

/// The pointer is over a tool call (or its output's first row): the row on
/// the hover surface, its text as it was.
pub fn hover_call(row: &mut Row) {
    for run in row.iter_mut() {
        run.paint.bg = Some(NIGHT.surface);
        run.paint.hover = true;
    }
}

/// The pointer is over a code panel's head: its copy button lit, like a
/// pressed chip.
pub fn hover_copy(row: &mut Row, cols: Range<usize>) {
    paint_cols(row, cols, Paint::fg(NIGHT.bg).on(NIGHT.accent).bold());
}

/// Recolour cells `cols` of `row`, splitting the runs it cuts through.
pub fn paint_cols(row: &mut Row, cols: Range<usize>, paint: Paint) {
    let mut at = 0;
    let mut out = Vec::with_capacity(row.len() + 2);
    for part in row.drain(..) {
        let span = part.text.width();
        let (start, end) = (at, at + span);
        at = end;
        if end <= cols.start || start >= cols.end || cols.start >= cols.end {
            out.push(part);
            continue;
        }
        let from = cols.start.saturating_sub(start).min(span);
        let to = cols.end.saturating_sub(start).min(span);
        let (head, rest) = split_cells(&part.text, from);
        let (inside, tail) = split_cells(rest, to - from);
        if !head.is_empty() {
            out.push(Run {
                text: head.to_string(),
                paint: part.paint,
                link: part.link.clone(),
            });
        }
        if !inside.is_empty() {
            out.push(Run {
                text: inside.to_string(),
                paint,
                link: part.link.clone(),
            });
        }
        if !tail.is_empty() {
            out.push(Run {
                text: tail.to_string(),
                paint: part.paint,
                link: part.link.clone(),
            });
        }
    }
    *row = out;
}

/// `text` cut at `cells` columns: the prefix that fits, and the rest.
fn split_cells(text: &str, cells: usize) -> (&str, &str) {
    let mut used = 0;
    for (at, ch) in text.char_indices() {
        let wide = ch.width().unwrap_or(0);
        if used + wide > cells {
            return text.split_at(at);
        }
        used += wide;
    }
    text.split_at(text.len())
}

pub fn ink(ink: Ink) -> Paint {
    match ink {
        Ink::Plain => TEXT.sans(),
        Ink::Bold => TEXT.bold().sans(),
        Ink::Italic => TEXT.italic().sans(),
        Ink::Strike => Paint {
            strike: true,
            ..DIM.sans()
        },
        // Colour alone marks inline code: a background on every file name
        // made answers look striped.
        // The window can afford a faint plate behind it, as zeron does.
        Ink::Code if pixels() => Paint {
            bg: Some(CODE_WASH),
            ..Paint::fg(NIGHT.code)
        },
        Ink::Code => Paint::fg(NIGHT.code),
        Ink::Syntax(token) => Paint::fg(syntax(token)),
        // Four visible tiers: underlined accent, accent, bright, dim; the
        // window also draws the first three larger.
        // The window sizes headings, so they stay monochrome and bold there.
        Ink::Heading(level @ 1..=3) if pixels() => Paint {
            face: Face::Title(level),
            ..TEXT.bold()
        },
        Ink::Heading(1) => Paint {
            underline: true,
            face: Face::Title(1),
            ..ACCENT.bold()
        },
        Ink::Heading(2) => Paint {
            face: Face::Title(2),
            ..ACCENT.bold()
        },
        Ink::Heading(3) => Paint {
            face: Face::Title(3),
            ..TEXT.bold()
        },
        Ink::Heading(_) => DIM.bold().sans(),
        Ink::Dim => DIM,
    }
}

fn syntax(token: Token) -> u32 {
    token.color()
}

/// Ends a row that a soft wrap continues (not a newline): an empty run,
/// never drawn, so copying can join the rows again. At a space, or inside
/// a word (a hard split).
const SOFT_SPACE: Paint = Paint::fg(0x0100_0001);
const SOFT_SPLIT: Paint = Paint::fg(0x0100_0002);

/// How `row` continues into the next one: `Some(" ")` at a wrapped space,
/// `Some("")` inside a split word, None at a real line end.
pub fn soft_break(row: &[Run]) -> Option<&'static str> {
    match row.last() {
        Some(last) if last.text.is_empty() && last.paint == SOFT_SPACE => Some(" "),
        Some(last) if last.text.is_empty() && last.paint == SOFT_SPLIT => Some(""),
        _ => None,
    }
}

/// Adds a piece to a row if there is room, clipped to it.
fn add(row: &mut Row, used: &mut usize, width: usize, text: &str, paint: Paint) {
    let room = width.saturating_sub(*used);
    if room == 0 {
        return;
    }
    let piece = clip(text, room);
    *used += piece.width();
    if !piece.is_empty() {
        row.push(run(piece, paint));
    }
}

/// Running jobs the dock shows at most; the rest are counted.
pub const DOCK_JOBS: usize = 3;

/// The cells a dock row keeps free at its end, for the × that cancels the job.
pub const CROSS: usize = 3;

/// How long a job has been going: "12.3s", then "1m05s".
pub fn age(secs: f64) -> String {
    if secs < 60.0 {
        return format!("{secs:.1}s");
    }
    let total = secs as u64;
    format!("{}m{:02}s", total / 60, total % 60)
}

/// One row per running job, with its id: what it is, how long it has been at
/// it, and its newest line, clipped to `width` less the cells the cancel
/// button takes (see [`cross`]). The row counting the rest has no id.
pub fn job_rows(
    running: &[shroom_harness::js::Running],
    width: usize,
) -> Vec<(Row, Option<String>)> {
    let width = width.saturating_sub(CROSS);
    let mut rows = Vec::new();
    for job in running.iter().take(DOCK_JOBS) {
        let mut row = Row::new();
        let mut used = 0;
        // The call gets a third of the row: a long command must leave room for
        // how long it has been going and what it last said.
        let call = clip(&job.call, (width / 3).max(16));
        add(&mut row, &mut used, width, "⏵ ", Paint::fg(NIGHT.accent));
        add(&mut row, &mut used, width, &job.id, DIM);
        add(&mut row, &mut used, width, " ", DIM);
        add(&mut row, &mut used, width, &call, TEXT);
        add(
            &mut row,
            &mut used,
            width,
            &format!(" · {}", age(job.secs)),
            DIM,
        );
        if let Some(line) = &job.line {
            add(&mut row, &mut used, width, &format!(" · {line}"), DIM);
        }
        rows.push((row, Some(job.id.clone())));
    }
    if running.len() > DOCK_JOBS {
        let more = running.len() - DOCK_JOBS;
        rows.push((vec![run(format!("… {more} more running"), DIM)], None));
    }
    rows
}

/// Paints the × that cancels a dock row, in the cells [`job_rows`] left
/// free at its end, while the pointer is on the row. On the × itself it turns
/// red.
pub fn cross(row: &mut Row, width: usize, on: bool, over: bool) {
    if !on {
        return;
    }
    let used: usize = row.iter().map(|run| run.text.width()).sum();
    let fill = width.saturating_sub(used + CROSS);
    if fill > 0 {
        row.push(run(" ".repeat(fill), DIM));
    }
    let paint = if over {
        Paint::fg(NIGHT.error)
    } else {
        Paint::fg(NIGHT.muted)
    };
    row.push(run(" × ", paint));
}

/// Adds a piece to a row, joining it to the run before it when they share a
/// paint. The wrap below walks the text a word at a time, and one run per word
/// costs several times what the words do: a 77-column line of prose is fifteen
/// runs where it needs one.
fn push(row: &mut Row, text: &str, paint: Paint) {
    push_link(row, text, paint, None);
}

fn push_link(row: &mut Row, text: &str, paint: Paint, link: Option<&Arc<str>>) {
    let same_link = |a: Option<&Arc<str>>, b: Option<&Arc<str>>| match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
        _ => false,
    };
    if !text.is_empty()
        && let Some(last) = row.last_mut()
        && last.paint == paint
        && same_link(last.link.as_ref(), link)
    {
        last.text.push_str(text);
        return;
    }
    row.push(Run {
        text: text.to_string(),
        paint,
        link: link.cloned(),
    });
}

/// Word-wrap `body` to `width` cells. Row one starts with `first`, later rows
/// with `hang` so wrapped text keeps its column. `fill` pads every row to the
/// full width (bands behind prompts and code).
pub fn wrap(first: Row, hang: Row, body: Row, width: usize, fill: Option<Paint>) -> Vec<Row> {
    fn finish(row: &mut Row, col: f32, width: usize, fill: Option<Paint>, rows: &mut Vec<Row>) {
        // Padding is always whole cells (a proportional row's padding is
        // background only, which the window draws as a card anyway).
        let pad = (width as f32 - col).floor();
        if let Some(paint) = fill
            && pad >= 1.0
        {
            let paint = Paint {
                face: Face::Mono,
                ..paint
            };
            let spaces = " ".repeat(pad as usize);
            push(row, &spaces, paint);
        }
        rows.push(std::mem::take(row));
    }
    let row_width = |row: &Row| {
        row.iter()
            .map(|run| text_width(&run.text, run.paint))
            .sum::<f32>()
    };
    let width = width.max(8);
    let limit = width as f32 + 0.001;
    let mut rows = Vec::new();
    let mut col = row_width(&first);
    let mut row = first;
    let mut empty = true;
    // Whether the text so far ends at a space (where a wrap breaks softly).
    let mut at_space = false;
    for span in body {
        let paint = span.paint;
        let link = span.link.as_ref();
        for word in span.text.split_inclusive(' ') {
            let mut rest = word;
            while !rest.is_empty() {
                if col + text_width(rest.trim_end(), paint) <= limit {
                    // Trailing spaces may hang past the edge; clip them.
                    let fits = fit_prefix(rest, paint, width as f32 - col);
                    col += text_width(&fits, paint);
                    push_link(&mut row, &fits, paint, link);
                    empty = false;
                    at_space = rest.ends_with(' ');
                    break;
                }
                if !empty {
                    finish(&mut row, col, width, fill, &mut rows);
                    if let Some(last) = rows.last_mut() {
                        last.push(run("", if at_space { SOFT_SPACE } else { SOFT_SPLIT }));
                    }
                    row = hang.clone();
                    col = row_width(&row);
                    empty = true;
                    rest = rest.trim_start();
                    continue;
                }
                // One word wider than the row: hard split it.
                let room = (width as f32 - col).max(1.0);
                let piece = fit_prefix(rest, paint, room);
                let piece = if piece.is_empty() {
                    rest.chars().next().map(String::from).unwrap_or_default()
                } else {
                    piece
                };
                col += text_width(&piece, paint);
                rest = &rest[piece.len()..];
                push_link(&mut row, &piece, paint, link);
                empty = false;
                at_space = false;
            }
        }
    }
    finish(&mut row, col, width, fill, &mut rows);
    rows
}

/// Longest prefix of `text` that fits in `cells`.
pub(crate) fn clip(text: &str, cells: usize) -> String {
    let mut used = 0;
    let mut end = 0;
    for (at, ch) in text.char_indices() {
        // Control chars are widthless per char but count 1 in a string's
        // width; count them here too, or a clipped row runs wide.
        let w = ch.width().unwrap_or(1);
        if used + w > cells {
            break;
        }
        used += w;
        end = at + ch.len_utf8();
    }
    text[..end].to_string()
}

/// A code panel's head: where its copy button sits, and the code it copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Copy {
    /// Screen row of the panel's header.
    pub row: usize,
    /// Cells of the button on that row, at its right end.
    pub cols: Range<usize>,
    /// The code as written in the panel.
    pub code: String,
}

/// Laid-out rows plus where the code blocks are, for click-to-copy.
#[derive(Clone, Default)]
pub struct Laid {
    pub rows: Vec<Row>,
    /// Every code panel's copy button, in screen rows.
    pub copies: Vec<Copy>,
    /// Every image preview: where its cells are, for clients that draw the
    /// real picture over them.
    pub images: Vec<Picture>,
    /// (row, key) of every step's summary row (▸ folded, ▾ open): a click
    /// folds or opens that step.
    pub folds: Vec<(usize, usize)>,
    /// (rows of an opened step's body, row of its ▾ header): the pointer
    /// lights the header from anywhere in the step.
    pub spans: Vec<(Range<usize>, usize)>,
    /// (row, key) of every call row and its output's first row: a click
    /// opens or folds that call's whole output.
    pub outputs: Vec<(usize, usize)>,
    /// Blocks drawn on a card: (rows, columns, kind).
    pub panels: Vec<(Range<usize>, Range<usize>, Panel)>,
    /// (row of each message's first row, its clock as the body stores it).
    pub times: Vec<(usize, String)>,
    /// (key, row): where each prompt, block of text and step of work starts,
    /// by a key that survives folding (its first line's index). What stays
    /// put on screen when steps fold and open.
    pub anchors: Vec<(usize, usize)>,
}

/// How finished work (reasoning, programs, subagents) is drawn. By default
/// each step of it is one short summary row, so a turn reads as prompt →
/// steps → answer; a run opens whole, on a click or ctrl+o.
#[derive(Clone, Copy, Default)]
pub struct Fold<'a> {
    /// Everything expanded (ctrl+o).
    pub all: bool,
    /// Steps opened or closed one by one (a click), keyed by their first
    /// line's index; what is not there follows `all`.
    pub open: Option<&'a std::collections::HashMap<usize, bool>>,
    /// Index of the first line given, in the whole transcript (for keys).
    pub base: usize,
    /// Calls whose whole output is open (a click), by their line's index;
    /// every other call shows one line of it.
    pub outputs: Option<&'a std::collections::HashSet<usize>>,
}

impl Fold<'_> {
    pub fn all() -> Self {
        Self {
            all: true,
            ..Self::default()
        }
    }

    fn output_open(&self, key: usize) -> bool {
        self.outputs.is_some_and(|open| open.contains(&key))
    }

    fn opened(&self, key: usize) -> bool {
        match self.open.and_then(|open| open.get(&key)) {
            Some(open) => *open,
            None => self.all,
        }
    }
}

/// An image drawn over a block of cells.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    /// First row and column of the block.
    pub row: usize,
    pub col: usize,
    pub cols: usize,
    pub rows: usize,
    /// A PNG of the image, in memory.
    pub png: std::sync::Arc<Vec<u8>>,
    /// Where the image lives (its content-addressed `shroom://image/` path).
    pub path: std::path::PathBuf,
}

impl Laid {
    pub fn extend(&mut self, other: Laid) {
        let offset = self.rows.len();
        self.copies.extend(other.copies.into_iter().map(|mut copy| {
            copy.row += offset;
            copy
        }));
        self.images
            .extend(other.images.into_iter().map(|mut picture| {
                picture.row += offset;
                picture
            }));
        self.folds.extend(
            other
                .folds
                .into_iter()
                .map(|(row, key)| (row + offset, key)),
        );
        self.outputs.extend(
            other
                .outputs
                .into_iter()
                .map(|(row, key)| (row + offset, key)),
        );
        self.spans.extend(
            other
                .spans
                .into_iter()
                .map(|(rows, head)| (rows.start + offset..rows.end + offset, head + offset)),
        );
        self.panels.extend(
            other
                .panels
                .into_iter()
                .map(|(rows, cols, kind)| (rows.start + offset..rows.end + offset, cols, kind)),
        );
        self.times
            .extend(other.times.into_iter().map(|(row, at)| (row + offset, at)));
        self.anchors.extend(
            other
                .anchors
                .into_iter()
                .map(|(key, row)| (key, row + offset)),
        );
        self.rows.extend(other.rows);
    }

    /// Replace rows `at..at + remove` with `rows`: everything below moves
    /// with them, and what was in the removed rows goes (a copy button, a
    /// picture, a fold) or is cut short (a panel, a step's body).
    pub fn splice(&mut self, at: usize, remove: usize, rows: Vec<Row>) {
        let end = (at + remove).min(self.rows.len());
        let at = at.min(end);
        let add = rows.len();
        let row = |r: usize| {
            if r < at {
                Some(r)
            } else if r >= end {
                Some(r - (end - at) + add)
            } else {
                None
            }
        };
        let span = |rows: &Range<usize>| {
            let start = row(rows.start).unwrap_or(at + add);
            let stop = if rows.end <= at {
                rows.end
            } else if rows.end > end {
                rows.end - (end - at) + add
            } else {
                at
            };
            (start < stop).then_some(start..stop)
        };
        self.copies
            .retain_mut(|copy| row(copy.row).map(|r| copy.row = r).is_some());
        // A picture partly gone would draw over the rows that took its place.
        self.images.retain_mut(|picture| {
            let clear = picture.row + picture.rows <= at || picture.row >= end;
            clear && row(picture.row).map(|r| picture.row = r).is_some()
        });
        self.folds
            .retain_mut(|(at, _)| row(*at).map(|r| *at = r).is_some());
        self.outputs
            .retain_mut(|(at, _)| row(*at).map(|r| *at = r).is_some());
        self.spans
            .retain_mut(|(rows, head)| match (span(rows), row(*head)) {
                (Some(new), Some(h)) => {
                    *rows = new;
                    *head = h;
                    true
                }
                _ => false,
            });
        self.panels
            .retain_mut(|(rows, ..)| span(rows).map(|new| *rows = new).is_some());
        self.times
            .retain_mut(|(at, _)| row(*at).map(|r| *at = r).is_some());
        self.anchors
            .retain_mut(|(_, at)| row(*at).map(|r| *at = r).is_some());
        self.rows.splice(at..end, rows);
    }
}

/// Whole stored transcript: banded prompts, then each answer turn
/// (thinking, tool programs, markdown text), one blank row between turns.
/// `copy` labels code headers when the client has a mouse.
pub fn transcript_rows(body: &[String], width: usize, copy: Option<&str>, fold: Fold) -> Laid {
    transcript_rows_parsed(&transcript(body), width, copy, fold)
}

/// transcript_rows over lines already parsed: the chat keeps its parse
/// between frames and only re-parses a grown tail, so it hands over
/// the lines it has instead of the raw body.
pub fn transcript_rows_parsed(
    parsed: &[Line],
    width: usize,
    copy: Option<&str>,
    fold: Fold,
) -> Laid {
    // A long session lays out in parallel: blocks are independent given
    // their line bases, and the merge is offset arithmetic. Small ones
    // stay on the one thread (spawning would cost more than it saves).
    if parsed.len() >= 2000 {
        parallel_rows(parsed, width, copy, fold)
    } else {
        lines_rows(parsed, width, copy, fold, false)
    }
}

/// `lines_rows` over prompt-group chunks on every core, merged in order.
/// A chunk starts at a prompt line (or the very first line), so no block
/// straddles a boundary; the blank row between blocks becomes one row
/// pushed before each chunk after the first, exactly as the serial loop
/// pushes it before every block of a non-empty layout.
fn parallel_rows(parsed: &[Line], width: usize, copy: Option<&str>, fold: Fold) -> Laid {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(8);
    if workers <= 1 {
        return lines_rows(parsed, width, copy, fold, false);
    }
    let mut starts: Vec<usize> = vec![0];
    for (i, line) in parsed.iter().enumerate() {
        if i > 0 && line.role == Role::User && parsed[i - 1].role != Role::User {
            starts.push(i);
        }
    }
    let chunks = workers.min(starts.len());
    if chunks <= 1 {
        return lines_rows(parsed, width, copy, fold, false);
    }
    let per = starts.len().div_ceil(chunks);
    let bounds: Vec<(usize, usize)> = starts
        .chunks(per)
        .map(|group| {
            (
                group[0],
                group.last().copied().map_or(parsed.len(), |s| {
                    starts
                        .iter()
                        .filter(|&&at| at > s)
                        .min()
                        .copied()
                        .unwrap_or(parsed.len())
                }),
            )
        })
        .collect();
    let parts: Vec<Laid> = std::thread::scope(|scope| {
        let handles: Vec<_> = bounds
            .iter()
            .map(|&(lo, hi)| {
                let base = fold.base + lo;
                scope.spawn(move || {
                    lines_rows(&parsed[lo..hi], width, copy, Fold { base, ..fold }, false)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });
    let mut laid = Laid::default();
    for (i, part) in parts.into_iter().enumerate() {
        if i > 0 && !laid.rows.is_empty() {
            laid.rows.push(Row::new());
        }
        laid.extend(part);
    }
    laid
}

/// The last blocks of a transcript (from a prompt group start), laid out
/// on their own: with `fold.base` set to the parsed slice's first line
/// index the keys match the whole-transcript layout, so the result can
/// be spliced onto a cached prefix instead of re-laying every turn on
/// each append. The caller parses: the slice must start at a parsed
/// prompt-group boundary, which raw lines cannot say (clock and
/// separator lines parse away).
pub fn tail_rows(parsed: &[Line], width: usize, copy: Option<&str>, fold: Fold) -> Laid {
    lines_rows(parsed, width, copy, fold, false)
}

/// The run in flight (`text` as `serialize` writes it): laid out exactly
/// as it will be once stored, prompts typed while it worked included, with
/// the step happening now shown as it goes. `fold.base` keys its steps
/// after the stored transcript's.
pub fn live_rows(text: &str, width: usize, copy: Option<&str>, fold: Fold) -> Laid {
    lines_rows(&crate::live_lines(text), width, copy, fold, true)
}

/// Prompts as bands (bubbles in the window), each answer as its turn;
/// `live`: the last answer is still being written.
fn lines_rows(parsed: &[Line], width: usize, copy: Option<&str>, fold: Fold, live: bool) -> Laid {
    let base = fold.base;
    let mut laid = Laid::default();
    let mut index = 0;
    while index < parsed.len() {
        if !laid.rows.is_empty() {
            laid.rows.push(Row::new());
        }
        if parsed[index].role == Role::User && pixels() {
            // The window: the prompt is a bubble on the right, as wide as
            // its text (at most three quarters of the column).
            let top = laid.rows.len();
            let most = (width * 3 / 4).max(12);
            let mut rows = Vec::new();
            for text in parsed[index].text.split('\n') {
                rows.extend(wrap(
                    Row::new(),
                    Row::new(),
                    linkify(text, BAND.sans()),
                    most,
                    None,
                ));
            }
            let ink = |row: &Row| {
                row.iter()
                    .map(|run| text_width(&run.text, run.paint))
                    .sum::<f32>()
            };
            let wide = (rows.iter().map(ink).fold(0.0, f32::max).ceil() as usize).clamp(1, most);
            let pad = width.saturating_sub(wide + 1);
            for mut row in rows {
                row.insert(0, run(" ".repeat(pad), BAND));
                laid.rows.push(row);
            }
            laid.panels
                .push((top..laid.rows.len(), pad..pad + wide, Panel::Prompt));
            laid.anchors.push((base + index, top));
            clock(&mut laid, top, parsed[index].at.as_deref());
            index += 1;
            continue;
        }
        if parsed[index].role == Role::User {
            let top = laid.rows.len();
            for (line, text) in parsed[index].text.split('\n').enumerate() {
                let marker = if line == 0 && !pixels() { "> " } else { "  " };
                let first = run(marker, DIM.on(NIGHT.surface));
                laid.rows.extend(wrap(
                    vec![first],
                    vec![run("  ", BAND)],
                    linkify(text, BAND.sans()),
                    width,
                    Some(BAND),
                ));
            }
            laid.panels
                .push((top..laid.rows.len(), 0..width, Panel::Prompt));
            laid.anchors.push((base + index, top));
            clock(&mut laid, top, parsed[index].at.as_deref());
            index += 1;
            continue;
        }
        let end = parsed[index..]
            .iter()
            .position(|line| line.role == Role::User)
            .map_or(parsed.len(), |offset| index + offset);
        let fold = Fold {
            base: base + index,
            ..fold
        };
        let top = laid.rows.len();
        // The answer's clock sits on its first line, under any work lines
        // ahead of the text.
        let at = parsed[index..end]
            .iter()
            .find_map(|line| line.at.as_deref());
        let now = live && end == parsed.len();
        laid.extend(turn_rows(&parsed[index..end], width, copy, fold, now));
        let first = first_row(&laid, top);
        clock(&mut laid, first, at);
        index = end;
    }
    laid
}

/// Notes a message's clock on its first row, under the blank rows a turn
/// may open with.
fn clock(laid: &mut Laid, top: usize, at: Option<&str>) {
    if let Some(at) = at {
        laid.times.push((first_row(laid, top), at.to_string()));
    }
}

/// Notes where the block that began at row `top` starts: its first row
/// with something on it.
fn anchor(laid: &mut Laid, key: usize, top: usize) {
    if top < laid.rows.len() {
        laid.anchors.push((key, first_row(laid, top)));
    }
}

/// The first row from `top` on that has something on it.
fn first_row(laid: &Laid, top: usize) -> usize {
    laid.rows[top..]
        .iter()
        .position(|row| row.iter().any(|run| !run.text.trim().is_empty()))
        .map_or(top, |offset| top + offset)
}

/// One answer. Consecutive lines of a kind form a block (a program owns
/// its call lines). Each work block (reasoning, a program, a subagent) is
/// one summary row unless the run is opened; in the turn in flight (`live`)
/// the last block, the one happening now, is always shown.
pub fn turn_rows(lines: &[Line], width: usize, copy: Option<&str>, fold: Fold, live: bool) -> Laid {
    let blocks = blocks(lines);
    let mut laid = Laid::default();
    let mut previous: Option<Role> = None;
    let mut at = 0;
    while at < blocks.len() {
        let (_, _, role) = blocks[at];
        if !is_work(role) {
            let top = laid.rows.len();
            block_rows(
                &mut laid,
                &mut previous,
                lines,
                blocks[at],
                width,
                copy,
                true,
                false,
                None,
                fold.all,
            );
            anchor(&mut laid, fold.base + blocks[at].0, top);
            at += 1;
            continue;
        }
        // Images a program read belong to its run: they stay visible under
        // the one summary row instead of splitting the run in two.
        let end = blocks[at..]
            .iter()
            .position(|block| !is_work(block.2) && block.2 != Role::Image)
            .map_or(blocks.len(), |offset| at + offset);
        let run = &blocks[at..end];
        let now = live && end == blocks.len();
        let (done, current) = if now {
            (&run[..run.len() - 1], run.last().copied())
        } else {
            (run, None)
        };
        // Every finished step folds on its own: a short row that says what it
        // was and what it cost, opening just that step. A call with no
        // program above it belongs to no step (the same call is hidden today).
        let steps = done
            .iter()
            .copied()
            .filter(|block| is_work(block.2) && block.2 != Role::Call);
        let mut summary = false;
        for step in steps {
            let key = fold.base + step.0;
            if fold.opened(key) && !fold.all {
                // Opened by a click: its ▾ header (which folds it again),
                // then its body right under it on a │ gutter. No blank rows
                // inside: the gutter is the step's edge, and the steps keep
                // stacking tight around it.
                if !summary && previous.is_some() {
                    laid.rows.push(Row::new());
                }
                laid.anchors.push((key, laid.rows.len()));
                laid.folds.push((laid.rows.len(), key));
                laid.rows.push(summary_row(lines, &[step], width, "▾ "));
                let head = laid.rows.len() - 1;
                laid.extend(step_body(lines, step, width, fold));
                laid.spans.push((head + 1..laid.rows.len(), head));
                previous = Some(step.2);
                summary = true;
            } else if fold.opened(key) {
                // ctrl+o shows everything, with no header to fold step by step.
                let body = laid.rows.len();
                block_rows(
                    &mut laid,
                    &mut previous,
                    lines,
                    step,
                    width,
                    copy,
                    true,
                    false,
                    Some(fold),
                    fold.all,
                );
                anchor(&mut laid, key, body);
                summary = false;
            } else {
                if !summary && previous.is_some() {
                    laid.rows.push(Row::new());
                }
                laid.anchors.push((key, laid.rows.len()));
                laid.folds.push((laid.rows.len(), key));
                laid.rows.push(summary_row(lines, &[step], width, "▸ "));
                previous = Some(step.2);
                summary = true;
            }
        }
        for &block in done.iter().filter(|block| block.2 == Role::Image) {
            block_rows(
                &mut laid,
                &mut previous,
                lines,
                block,
                width,
                copy,
                true,
                false,
                None,
                fold.all,
            );
        }
        if let Some(block) = current {
            block_rows(
                &mut laid,
                &mut previous,
                lines,
                block,
                width,
                copy,
                false,
                true,
                Some(fold),
                fold.all,
            );
        }
        at = end;
    }
    laid
}

/// An opened step's body, under its ▾ header: each row on a faint │
/// gutter. The header already says what the step was and what it cost,
/// so a program's or subagent's own title row is left out.
fn step_body(lines: &[Line], step: (usize, usize, Role), width: usize, fold: Fold) -> Laid {
    let (start, end, role) = step;
    let group = &lines[start..end];
    if pixels() {
        // The window draws reasoning on its own bar: only the air goes.
        let (mut laid, mut previous) = (Laid::default(), None);
        block_rows(
            &mut laid,
            &mut previous,
            lines,
            step,
            width,
            None,
            true,
            false,
            Some(fold),
            fold.all,
        );
        return laid;
    }
    let gutter = || run("│ ", Paint::fg(NIGHT.faint));
    let indent = || run(STEP_INDENT, TEXT);
    let inner = width.saturating_sub(STEP_INDENT.len());
    let rows = match role {
        Role::Thinking => {
            let mut rows = Vec::new();
            for line in group {
                rows.extend(wrap(
                    vec![indent(), gutter()],
                    vec![indent(), gutter()],
                    linkify(&line.text, thought()),
                    width,
                    None,
                ));
            }
            return Laid {
                rows,
                ..Laid::default()
            };
        }
        Role::Program | Role::Call => {
            program_laid(group, inner, false, Some((fold.base + start, fold)))
        }
        Role::Agent => Laid {
            rows: agent_rows(group, inner),
            ..Laid::default()
        },
        _ => return Laid::default(),
    };
    let titled = matches!(role, Role::Program | Role::Agent) && group[0].role == role;
    let skip = usize::from(titled);
    let outputs = rows
        .outputs
        .iter()
        .filter_map(|&(row, key)| Some((row.checked_sub(skip)?, key)))
        .collect();
    let anchors = rows
        .anchors
        .iter()
        .filter_map(|&(key, row)| Some((key, row.checked_sub(skip)?)))
        .collect();
    let rows = rows
        .rows
        .into_iter()
        .skip(skip)
        .map(|mut row| {
            // The rows' own two-column indent (or a subagent's rail) becomes
            // the gutter, so nothing shifts right.
            match row.first_mut() {
                // A subagent keeps its violet rail: violet means delegated.
                Some(first) if first.text == "│ " => {}
                Some(first) if first.text.starts_with("  ") => {
                    first.text.drain(..2);
                    if first.text.is_empty() {
                        row.remove(0);
                    }
                    row.insert(0, gutter());
                }
                _ => row.insert(0, gutter()),
            }
            row.insert(0, indent());
            row
        })
        .collect();
    Laid {
        rows,
        outputs,
        anchors,
        ..Laid::default()
    }
}

/// Reasoning, programs and subagents: the work behind an answer.
fn is_work(role: Role) -> bool {
    matches!(
        role,
        Role::Thinking | Role::Program | Role::Call | Role::Agent
    )
}

/// (first line, end, role) of each block.
fn blocks(lines: &[Line]) -> Vec<(usize, usize, Role)> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let role = lines[index].role;
        let same = |line: &Line| match role {
            Role::Program | Role::Call | Role::Agent => line.role == Role::Call,
            other => line.role == other,
        };
        let end = lines[index + 1..]
            .iter()
            .position(|line| !same(line))
            .map_or(lines.len(), |offset| index + 1 + offset);
        out.push((index, end, role));
        index = end;
    }
    out
}

/// One block, after the blank row (or not) that separates it from the one
/// before. `show` = reasoning in full; `now` = it is happening right now.
#[allow(clippy::too_many_arguments)]
fn block_rows(
    laid: &mut Laid,
    previous: &mut Option<Role>,
    lines: &[Line],
    (start, end, role): (usize, usize, Role),
    width: usize,
    copy: Option<&str>,
    show: bool,
    now: bool,
    outputs: Option<Fold>,
    show_urls: bool,
) {
    let group = &lines[start..end];
    // Programs stack tight, and so do agents; an agent after a program
    // (or the reverse) gets air, so it never reads as one more call.
    let dense = match role {
        Role::Program => matches!(previous, Some(Role::Program | Role::Call)),
        Role::Agent => *previous == Some(Role::Agent),
        // Images sit right under what brought them: a prompt or a program.
        Role::Image => matches!(
            previous,
            Some(Role::User | Role::Image | Role::Program | Role::Call)
        ),
        _ => false,
    };
    if previous.is_some() && !dense {
        laid.rows.push(Row::new());
    }
    match role {
        Role::Thinking => laid.rows.extend(thinking_rows(group, width, show, now)),
        Role::Program | Role::Call => laid.extend(program_laid(
            group,
            width,
            now,
            outputs.map(|fold| (fold.base + start, fold)),
        )),
        Role::Agent => laid.rows.extend(agent_rows(group, width)),
        Role::Image => {
            for line in group {
                laid.extend(image_rows(&line.text, width));
            }
        }
        Role::Changes => {
            for line in group {
                let (summary, paths) = line.text.split_once('\t').unwrap_or((&line.text, ""));
                let mut body = vec![run(summary, DIM)];
                if !paths.is_empty() {
                    body.push(run(format!(" · {paths}"), Paint::fg(NIGHT.muted)));
                }
                laid.rows.extend(wrap(
                    vec![run("✎ ", DIM)],
                    vec![run("  ", DIM)],
                    body,
                    width,
                    None,
                ));
            }
        }
        Role::Fail => {
            let error = Paint::fg(NIGHT.error);
            for line in group {
                laid.rows.extend(wrap(
                    vec![run("⚠ ", error)],
                    vec![run("  ", error)],
                    vec![run(line.text.clone(), error.sans())],
                    width,
                    None,
                ));
            }
        }
        _ => {
            let text: Vec<&str> = group.iter().map(|line| line.text.as_str()).collect();
            laid.extend(answer_rows_with_urls(
                &text.join("\n"),
                width,
                copy,
                show_urls,
            ));
        }
    }
    *previous = Some(role);
}

/// A step as one row: `▸ Find the config   2 calls · 2.1s`, a reasoning
/// step as its first line and length, failures in red. A click (or ctrl+o)
/// opens the run it belongs to.
fn summary_row(lines: &[Line], work: &[(usize, usize, Role)], width: usize, mark: &str) -> Row {
    let (mut titles, mut calls, mut failed, mut secs, mut words, mut agents) =
        (Vec::new(), 0, 0, 0.0f64, 0, 0);
    for &(start, end, role) in work {
        let body = &lines[start..end];
        match role {
            Role::Thinking => {
                words += body
                    .iter()
                    .map(|line| line.text.split_whitespace().count())
                    .sum::<usize>();
                // A reasoning step on its own has no title: its first line
                // says what it was about, its length sits with the stats. In
                // a run's header the steps keep to their own titles.
                if work.len() == 1 {
                    if let Some(line) = body.first() {
                        let title = clip(line.text.trim(), 64);
                        if !title.is_empty() {
                            titles.push(title);
                        }
                    }
                }
            }
            Role::Program | Role::Agent => {
                let mut fields = lines[start].text.split('\t');
                let first = fields.next().unwrap_or_default();
                let title = if role == Role::Agent {
                    agents += 1;
                    fields.next().unwrap_or(first)
                } else {
                    let summary = fields.next().unwrap_or_default();
                    secs += summary
                        .split(" · ")
                        .find_map(|part| part.strip_suffix('s')?.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    // A program that failed with no failed call to show for it
                    // (a thrown error) still counts once.
                    let failed_calls = body[1..]
                        .iter()
                        .filter(|call| call.text.starts_with('✗'))
                        .count();
                    if summary.contains("error:") && failed_calls == 0 {
                        failed += 1;
                    }
                    first
                };
                if !title.trim().is_empty() {
                    titles.push(title.to_string());
                }
                for call in &body[1..] {
                    calls += 1;
                    if call.text.starts_with('✗') {
                        failed += 1;
                    }
                }
            }
            _ => {}
        }
    }
    let plural =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut meta = Vec::new();
    if calls > 0 {
        meta.push(plural(calls, "call", "calls"));
    }
    if secs >= 0.05 {
        meta.push(format!("{secs:.1}s"));
    }
    if agents > 0 {
        meta.push(plural(agents, "agent", "agents"));
    }
    if words > 0 {
        if titles.is_empty() || work.len() == 1 {
            meta.push(plural(words, "word", "words"));
        } else {
            meta.push("thought".to_string());
        }
    }
    let left = if titles.is_empty() {
        if pixels() {
            "Thought".to_string()
        } else {
            "thought".to_string()
        }
    } else {
        titles.join(", ")
    };
    // The window (as Claude desktop): one quiet line, the stats after the
    // titles and a chevron after both; no columns.
    // One row: many titles end in an ellipsis before the stats.
    if pixels() {
        let muted = Paint::fg(NIGHT.muted).sans();
        let mut tail = Vec::new();
        if !meta.is_empty() {
            tail.push(run(
                format!(" · {}", meta.join(" · ")),
                Paint::fg(NIGHT.faint).sans(),
            ));
        }
        if failed > 0 {
            tail.push(run(
                format!(" · {failed} failed"),
                Paint::fg(NIGHT.error).sans(),
            ));
        }
        tail.push(run(
            if mark.starts_with('▾') {
                " ⌄"
            } else {
                " ›"
            },
            muted,
        ));
        let room = width as f32 - text_width("  ", TEXT);
        let tail_w: f32 = tail
            .iter()
            .map(|run| text_width(&run.text, run.paint))
            .sum();
        let left = fit_ellipsis(&left, muted, room - tail_w);
        let mut row = vec![run("  ", TEXT), run(left, muted)];
        row.extend(tail);
        return row;
    }
    let sans = |paint: Paint| paint;
    let mut right = vec![run(meta.join(" · "), sans(Paint::fg(NIGHT.muted)))];
    if failed > 0 {
        right.push(run(
            format!(" · {failed} failed"),
            sans(Paint::fg(NIGHT.error)),
        ));
    }
    // Indented under the text around it, so a run of steps reads as the
    // work behind the answer rather than more of it.
    spread(
        vec![run(STEP_INDENT, TEXT), run(mark, DIM), run(left, sans(DIM))],
        right,
        width,
    )
}

/// How far a folded step (and an opened one's gutter) sits in.
const STEP_INDENT: &str = "  ";

const THOUGHT: Paint = Paint {
    italic: true,
    face: Face::Sans,
    ..DIM
};

/// Reasoning text: italic in the terminal (it needs the cue); in the window
/// upright and muted, which reads far easier in long passages.
fn thought() -> Paint {
    if pixels() {
        Paint {
            face: Face::Sans,
            ..Paint::fg(NIGHT.muted)
        }
    } else {
        THOUGHT
    }
}

/// Reasoning: dim italic under a `✻` gutter, or one summary row when hidden.
fn thinking_rows(lines: &[Line], width: usize, show: bool, live: bool) -> Vec<Row> {
    let words: usize = lines
        .iter()
        .map(|line| line.text.split_whitespace().count())
        .sum();
    // The window (as DeepSeek): reasoning hangs off a faint bar on its left.
    let bar = || vec![run("  ", TEXT), run("│ ", Paint::fg(NIGHT.faint))];
    if pixels() {
        let muted = Paint::fg(NIGHT.muted).sans();
        let mut rows = Vec::new();
        if !show {
            let label = if live { "Thinking…" } else { "Thought" };
            // The header is not wrapped: clip it to the width like any row.
            let label = fit_prefix(label, muted, width.saturating_sub(2) as f32);
            rows.push(vec![run("  ", TEXT), run(label, muted)]);
        }
        let mut body = Vec::new();
        for line in lines {
            body.extend(wrap(
                bar(),
                bar(),
                vec![run(line.text.clone(), thought())],
                width,
                None,
            ));
        }
        if !show {
            if !live {
                return rows;
            }
            let skip = body.len().saturating_sub(LIVE_THOUGHT);
            body.drain(..skip);
        }
        rows.extend(body);
        return rows;
    }
    if !show {
        let label = if live { "thinking…" } else { "thought" };
        // The header is not wrapped: clip it to the width like any row.
        let head = fit_prefix(
            &format!("{label} · {words} words"),
            thought(),
            width.saturating_sub(2) as f32,
        );
        let mut rows = vec![vec![run("✻ ", DIM), run(head, thought())]];
        // Thinking now: its last few lines, so it is visibly moving.
        if live {
            let mut tail = Vec::new();
            for line in lines {
                tail.extend(wrap(
                    vec![run("  ", DIM)],
                    vec![run("  ", DIM)],
                    linkify(&line.text, thought()),
                    width,
                    None,
                ));
            }
            let skip = tail.len().saturating_sub(LIVE_THOUGHT);
            rows.extend(tail.into_iter().skip(skip));
        }
        return rows;
    }
    let mut rows = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let gutter = run(if index == 0 { "✻ " } else { "  " }, DIM);
        rows.extend(wrap(
            vec![gutter],
            vec![run("  ", DIM)],
            vec![run(line.text.clone(), thought())],
            width,
            None,
        ));
    }
    rows
}

/// Lines of the current reasoning shown while it streams, folded.
const LIVE_THOUGHT: usize = 3;

/// Width of the verb column in call rows (`spawn`, `write`).
const VERB: usize = 5;
/// Anything still running: one colour everywhere.
const RUNNING: Paint = Paint::fg(NIGHT.code);

/// Calls shown per program before the middle collapses to one `⋯` row.
const CALLS_SHOWN: usize = 8;

/// A tool program as a dense log: header row, one row per call.
fn program_rows(lines: &[Line], width: usize, live: bool) -> Vec<Row> {
    program_laid(lines, width, live, None).rows
}

/// A program's rows, and with `outputs` (the key of its first line, and
/// which outputs are open) each finished call's output under it: one line
/// of it, or all of it once opened.
fn program_laid(lines: &[Line], width: usize, live: bool, outputs: Option<(usize, Fold)>) -> Laid {
    let error = Paint::fg(NIGHT.error);
    let mut rows = Vec::new();
    let (mut marks, mut anchors) = (Vec::new(), Vec::new());
    let (head, calls) = match lines.first() {
        Some(line) if line.role == Role::Program => (Some(line), &lines[1..]),
        _ => (None, lines),
    };
    if let Some(head) = head {
        let (title, summary) = head
            .text
            .split_once('\t')
            .unwrap_or((head.text.as_str(), ""));
        let (summary, failure) = match summary.split_once(" · error: ") {
            Some((summary, failure)) => (summary.to_string(), Some(failure)),
            None => (summary.to_string(), None),
        };
        let (right, paint) = match (summary.is_empty(), failure) {
            (true, _) if live => ("running…".to_string(), RUNNING),
            (_, Some(_)) => (format!("{summary} · failed"), error),
            _ => (summary, DIM),
        };
        if pixels() {
            // The window (as Claude desktop's steps): the title in the prose
            // face, its stats right after it, quiet. One row: a long title
            // (many calls) ends in an ellipsis before the stats.
            let stats_paint = Paint {
                face: Face::Sans,
                ..if paint == DIM {
                    Paint::fg(NIGHT.muted)
                } else {
                    paint
                }
            };
            let stats = if right.is_empty() {
                String::new()
            } else {
                format!(" · {right}")
            };
            let room = width as f32 - text_width("  ", TEXT);
            let stats_w = text_width(&stats, stats_paint);
            // The stats stay unless they would leave the title almost no room.
            let (title, stats) = if stats_w + text_width("…", TEXT.sans()) * 8. <= room {
                (fit_ellipsis(title, TEXT.sans(), room - stats_w), stats)
            } else {
                (fit_ellipsis(title, TEXT.sans(), room), String::new())
            };
            let mut row = vec![run("  ", TEXT), run(title, TEXT.sans())];
            if !stats.is_empty() {
                row.push(run(stats, stats_paint));
            }
            rows.push(row);
        } else {
            rows.push(spread(
                vec![run("⏵ ", ACCENT), run(title, TEXT.bold())],
                vec![run(right, paint)],
                width,
            ));
        }
        if let Some(failure) = failure {
            rows.push(vec![
                run("  └ ", error),
                run(clip(failure, width.saturating_sub(4)), error),
            ]);
        }
    }
    let shown: Vec<Option<usize>> = if calls.len() > CALLS_SHOWN {
        let tail = CALLS_SHOWN / 2 - 1;
        let mut shown: Vec<Option<usize>> = (0..CALLS_SHOWN / 2).map(Some).collect();
        shown.push(None);
        shown.extend((calls.len() - tail..calls.len()).map(Some));
        shown
    } else {
        (0..calls.len()).map(Some).collect()
    };
    let first_call = usize::from(head.is_some());
    for at in shown {
        let Some(call) = at.map(|at| &calls[at]) else {
            let hidden = &calls[CALLS_SHOWN / 2..calls.len() - (CALLS_SHOWN / 2 - 1)];
            let failed = hidden
                .iter()
                .filter(|line| line.text.starts_with('✗'))
                .count();
            let note = if failed > 0 {
                format!(" · {failed} failed")
            } else {
                String::new()
            };
            rows.push(vec![run(
                format!("  ⋯ {} more calls{note}", hidden.len()),
                DIM,
            )]);
            continue;
        };
        let mut fields = call.text.splitn(5, '\t');
        let mark = fields.next().unwrap_or_default();
        let (ok, running) = (mark != "✗", mark == "…");
        let verb = fields.next().unwrap_or_default();
        let target = fields.next().unwrap_or_default();
        let info = fields.next().unwrap_or_default();
        let output = crate::unescape_output(fields.next().unwrap_or_default());
        if verb == "msg" {
            let marker = vec![run("  MSG: ", ACCENT)];
            let hang = vec![run("       ", TEXT)];
            let text_paint = if pixels() { TEXT.sans() } else { TEXT };
            let body = if output.is_empty() {
                target
            } else {
                output.as_str()
            };
            for (index, line) in body.split('\n').enumerate() {
                let first = if index == 0 {
                    marker.clone()
                } else {
                    hang.clone()
                };
                rows.extend(wrap(
                    first,
                    hang.clone(),
                    vec![run(line, text_paint)],
                    width,
                    None,
                ));
            }
            continue;
        }
        let key = match (outputs, at) {
            (Some((first, _)), Some(at)) if !running && !output.is_empty() => {
                Some(first + first_call + at)
            }
            _ => None,
        };
        // One fixed verb column. Subagent calls drop their `agents.` and
        // take the agent colour: violet always means delegated work.
        let (verb, verb_paint) = match verb.strip_prefix("agents.") {
            Some(short) => (short, Paint::fg(NIGHT.agent)),
            None => (
                verb,
                Paint::fg(match verb {
                    "read" | "ls" => 0x82aaff,
                    "write" | "edit" => 0xe8c77d,
                    "sh" => 0x7fcfc4,
                    _ => NIGHT.dim,
                }),
            ),
        };
        let left = vec![
            run("  ", TEXT),
            match (running, ok) {
                (true, _) => run("◌ ", RUNNING),
                (false, true) => run("✓ ", ACCENT),
                (false, false) => run("✗ ", error),
            },
            run(format!("{verb:<VERB$} "), verb_paint),
            run(target, TEXT),
        ];
        let info = clip(info, (width / 3).max(12));
        let info_paint = match (running, ok) {
            (true, _) => RUNNING,
            (false, true) => DIM,
            (false, false) => error,
        };
        if pixels() {
            // A step: its mark and verb, the command muted, the result after.
            let mut row = left;
            if let Some(target) = row.last_mut() {
                target.paint = Paint::fg(NIGHT.muted);
                target.text = clip(
                    &target.text,
                    width.saturating_sub(VERB + 6 + info.width() + 3),
                );
            }
            if !info.is_empty() {
                let paint = if info_paint == DIM {
                    Paint::fg(NIGHT.faint)
                } else {
                    info_paint
                };
                row.push(run(format!("  {info}"), paint.sans()));
            }
            rows.push(row);
        } else {
            rows.push(spread(
                left,
                vec![run(
                    info,
                    match (running, ok) {
                        (true, _) => RUNNING,
                        (false, true) => DIM,
                        (false, false) => error,
                    },
                )],
                width,
            ));
        }
        if let (Some(key), Some((_, fold))) = (key, outputs) {
            let row = rows.len() - 1;
            let open = fold.output_open(key);
            let more = output_rows(&output, ok, open, width);
            // The call row and its output's first row open and fold it; the
            // rest of an opened output is text to select.
            marks.push((row, key));
            marks.push((row + 1, key));
            anchors.push((key, row));
            rows.extend(more);
        }
    }
    Laid {
        rows,
        outputs: marks,
        anchors,
        ..Laid::default()
    }
}

/// A call's output under its row: `⎿ ` and its first line, with how many
/// more there are; opened, every line it kept. Errors in red.
fn output_rows(output: &str, ok: bool, open: bool, width: usize) -> Vec<Row> {
    let paint = if ok {
        Paint::fg(NIGHT.muted)
    } else {
        Paint::fg(NIGHT.error)
    };
    let lead = || run("    ⎿ ", Paint::fg(NIGHT.faint));
    let hang = || run("      ", TEXT);
    let lines: Vec<&str> = output.lines().collect();
    let room = width.saturating_sub(6);
    if !open {
        let first = lines
            .iter()
            .position(|line| !line.trim().is_empty())
            .unwrap_or(0);
        let rest = lines.len().saturating_sub(first + 1);
        let gist = lines.get(first).copied().unwrap_or_default().trim_end();
        let left = vec![lead()];
        if rest == 0 && gist.width() <= room {
            let mut row = left;
            row.extend(linkify(gist, paint));
            return vec![row];
        }
        let note = if rest == 0 {
            "…".to_string()
        } else {
            format!("+{rest} line{}", if rest == 1 { "" } else { "s" })
        };
        let gist = clip(gist, room.saturating_sub(note.width() + 2));
        let mut row = left;
        row.push(run(gist, paint));
        return vec![spread(row, vec![run(note, DIM)], width)];
    }
    let mut rows = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let first = if index == 0 {
            vec![lead()]
        } else {
            vec![hang()]
        };
        let paint = if line.starts_with("⋯ ") && line.ends_with(" ⋯") {
            DIM
        } else {
            paint
        };
        rows.extend(wrap(first, vec![hang()], linkify(line, paint), width, None));
    }
    rows
}

/// A subagent, in the program log's grammar so the two read alike:
/// `◆ Title            a3 · 12s`, then its activity on a violet rail
/// (`│ ◌ sh  cargo test   2s` or `│ thinking`). The rail and marker are
/// the only violet: enough to tell delegated work apart at a glance.
/// Line format: `id\ttitle\tstatus\tactivity`, call lines under it.
fn agent_rows(lines: &[Line], width: usize) -> Vec<Row> {
    let violet = Paint::fg(NIGHT.agent);
    let mut fields = lines[0].text.splitn(4, '\t');
    let id = fields.next().unwrap_or_default();
    let title = fields.next().unwrap_or_default();
    let status = fields.next().unwrap_or_default();
    let activity = fields.next().unwrap_or_default();
    let status_paint = if status.contains("failed") {
        Paint::fg(NIGHT.error)
    } else {
        DIM
    };
    let meta = if status.is_empty() {
        id.to_string()
    } else {
        format!("{id} · {status}")
    };
    let mut rows = vec![spread(
        vec![run("◆ ", violet), run(title, TEXT.bold())],
        vec![run(meta, status_paint)],
        width,
    )];
    let rail = || run("│ ", violet);
    if lines.len() > 1 {
        // Its calls are the program log's call rows, the rail in the indent.
        let calls: Vec<Line> = std::iter::once(Line {
            role: Role::Program,
            text: String::new(),
            at: None,
        })
        .chain(lines[1..].iter().cloned())
        .collect();
        for mut row in program_rows(&calls, width, false).into_iter().skip(1) {
            if let Some(first) = row.first_mut() {
                *first = rail();
            }
            rows.push(row);
        }
    } else if !activity.is_empty() {
        rows.push(vec![
            rail(),
            run(clip(activity, width.saturating_sub(2)), thought()),
        ]);
    }
    rows
}

/// The cyan of images: their marker and size, everywhere.
pub const IMAGE_INK: Paint = Paint::fg(0x7fcfe8);

/// An image line laid out: its preview (half blocks, or reserved cells
/// while it is made) under a caption, indented like the rest of the turn.
pub fn image_rows(text: &str, width: usize) -> Laid {
    let mut laid = Laid {
        rows: vec![image_row(text, width)],
        ..Laid::default()
    };
    let fields: Vec<&str> = text.split('\t').collect();
    let (Some(size), Some(path)) = (fields.get(1), fields.get(3)) else {
        return laid;
    };
    let Some((w, h)) = size
        .split_once('×')
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
    else {
        return laid;
    };
    let path = std::path::Path::new(path);
    if !shroom_harness::ai::image::exists(path) {
        return laid;
    }
    // Under the caption's name, past its "  ▣ " marker.
    let indent = 4;
    let (cols, rows) = crate::thumbs::size(w, h, width.saturating_sub(indent + 1));
    let cells = match crate::thumbs::get(path, cols, rows) {
        Some(thumb) => {
            laid.images.push(Picture {
                row: 1,
                col: indent,
                cols,
                rows,
                png: thumb.png.clone(),
                path: path.to_path_buf(),
            });
            thumb.rows.clone()
        }
        None => crate::thumbs::pending(cols, rows),
    };
    for cells in cells {
        let mut row = vec![run(" ".repeat(indent), TEXT)];
        row.extend(cells);
        laid.rows.push(row);
    }
    laid
}

/// `▣ shot.png  1280×720 · ~1.2k tokens` from an image line
/// (`name\tWxH\tmime\tpath`).
pub fn image_row(text: &str, width: usize) -> Row {
    let mut fields = text.split('\t');
    let name = fields.next().unwrap_or_default();
    let size = fields.next().unwrap_or_default();
    let name = std::path::Path::new(name)
        .file_name()
        .map_or_else(|| name.to_string(), |n| n.to_string_lossy().into_owned());
    let tokens = size
        .split_once('×')
        .and_then(|(w, h)| Some(w.parse::<u64>().ok()? * h.parse::<u64>().ok()? / 750))
        .map(|t| {
            if t >= 1000 {
                format!(" · ~{:.1}k tokens", t as f64 / 1000.0)
            } else {
                format!(" · ~{t} tokens")
            }
        })
        .unwrap_or_default();
    spread(
        vec![run("  ▣ ", IMAGE_INK), run(name, TEXT)],
        vec![run(format!("{size}{tokens}"), DIM)],
        width,
    )
}

/// `left` then `right` flush right on one row of `width`; the last run of
/// `left` is clipped with `…` to make room.
fn spread(mut left: Row, right: Row, width: usize) -> Row {
    // Drawn widths (prose is proportional in the window), padded in cells.
    let drawn = |row: &[Run]| {
        row.iter()
            .map(|run| text_width(&run.text, run.paint))
            .sum::<f32>()
    };
    let right_width = drawn(&right).ceil() as usize;
    let room = width.saturating_sub(right_width + 2) as f32;
    let fixed = drawn(&left[..left.len().saturating_sub(1)]);
    if let Some(last) = left.last_mut()
        && fixed + text_width(&last.text, last.paint) > room
    {
        let keep = (room - fixed - 1.0).max(0.0);
        last.text = format!("{}…", fit_prefix(&last.text, last.paint, keep));
    }
    let used = drawn(&left).ceil() as usize;
    left.push(run(
        " ".repeat(width.saturating_sub(used + right_width)),
        TEXT,
    ));
    left.extend(right);
    left
}

fn is_bar(span: &markdown::Span) -> bool {
    span.ink == Ink::Dim && span.text == "│ "
}

/// One markdown span as a run: monospace in aligned blocks, list markers in
/// the accent, and frameless tables in the window.
fn styled_span(block: &markdown::Block, span: &markdown::Span, at: usize, bullet: usize) -> Run {
    let mut paint = ink(span.ink);
    if block.mono {
        paint.face = Face::Mono;
    }
    // List numbers and bullets in the accent, like zeron.
    if at == 0 && bullet > 0 {
        paint = ACCENT;
    }
    // The window's tables are frameless: no column bars, the header rule a
    // faint hairline.
    if pixels() && block.mono && span.ink == Ink::Dim {
        if span.text == " │ " {
            return run("   ", paint);
        }
        if span.text.chars().all(|c| matches!(c, '─' | '┼')) {
            return run(span.text.replace('┼', "─"), Paint::fg(NIGHT.faint));
        }
    }
    let link = span.url.as_deref().map(Arc::from);
    if link.is_some() {
        paint.underline = true;
        if span.ink != Ink::Dim && span.ink != Ink::Code {
            paint.fg = NIGHT.link;
        }
    }
    Run {
        text: span.text.clone(),
        paint,
        link,
    }
}

/// Byte length of a leading `1. ` in a top-level bold paragraph.
fn numbered_lead(block: &markdown::Block) -> Option<usize> {
    let first = block.spans.first()?;
    if block.indent != 0 || block.mono || first.ink != Ink::Bold {
        return None;
    }
    let digits = first.text.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0 && first.text[digits..].starts_with(". ")).then_some(digits + 2)
}

/// One assistant answer: `● ` marker on the first row, markdown blocks below.
pub fn answer_rows(text: &str, width: usize, copy: Option<&str>) -> Laid {
    answer_rows_with_urls(text, width, copy, false)
}

fn answer_rows_with_urls(text: &str, width: usize, copy: Option<&str>, show_urls: bool) -> Laid {
    // Prose keeps a reading measure; code, tables and rules use the width.
    let prose = width.min(prose_width().max(24));
    let blocks = markdown::render_with_urls(text, width.saturating_sub(4).max(8), show_urls);
    let mut laid = Laid::default();
    let rows = &mut laid.rows;
    let mut index = 0;
    // Rows the previous top-level list item took: long items get air.
    let mut last_item: Option<usize> = None;
    while index < blocks.len() {
        let block = &blocks[index];
        if block.code {
            let end = blocks[index..]
                .iter()
                .position(|block| !block.code)
                .map_or(blocks.len(), |offset| index + offset);
            let (panel, code, button) = code_panel(&blocks[index..end], width, index == 0, copy);
            let outside = 2
                + blocks[index].indent
                + 2 * blocks[index]
                    .spans
                    .iter()
                    .take_while(|span| is_bar(span))
                    .count();
            if let Some(cols) = button {
                laid.copies.push(Copy {
                    row: rows.len(),
                    cols,
                    code,
                });
            }
            laid.panels.push((
                rows.len()..rows.len() + panel.len(),
                outside..width,
                Panel::Code,
            ));
            rows.extend(panel);
            index = end;
            last_item = None;
            continue;
        }
        index += 1;
        if block.spans.is_empty() {
            rows.push(Row::new());
            last_item = None;
            continue;
        }
        let item = block.indent == 2
            && block.spans.first().is_some_and(|span| {
                span.ink == Ink::Dim
                    && span.text.ends_with(' ')
                    && span.text.len() <= 5
                    && !is_bar(span)
            });
        // The window: H1's underline rule is the heading's size instead.
        if pixels()
            && block.mono
            && block
                .spans
                .iter()
                .all(|span| span.text.chars().all(|c| c == '━'))
        {
            continue;
        }
        // Long items get a blank row of air in the terminal; the window keeps
        // a list tight, as zeron does.
        if item && last_item.is_some_and(|rows| rows > 1) && !pixels() {
            rows.push(Row::new());
        }
        let marker = if index == 1 && !pixels() {
            run("● ", ACCENT)
        } else {
            run("  ", TEXT)
        };
        // Wrapped list items hang under their text, not under the bullet.
        let bullet = match block.spans.first() {
            Some(span)
                if span.ink == Ink::Dim && span.text.ends_with(' ') && span.text.len() <= 5 =>
            {
                span.text.width()
            }
            _ => 0,
        };
        // Quote bars repeat on wrapped rows; bullets and numbers do not.
        let quote: Row = block
            .spans
            .iter()
            .take_while(|span| is_bar(span))
            .map(|span| run(span.text.clone(), ink(span.ink)))
            .collect();
        // The window starts a top-level list's markers at the text's edge.
        let indent = if pixels() {
            block.indent.saturating_sub(2)
        } else {
            block.indent
        };
        let hang = if quote.is_empty() {
            vec![run(" ".repeat(2 + indent + bullet), TEXT)]
        } else {
            let mut hang = vec![run(" ".repeat(2 + indent), TEXT)];
            hang.extend(quote);
            hang
        };
        // `**1. Title** text`: a numbered heading written as bold text gets
        // its number in the accent too, like a real list's.
        let numbered = numbered_lead(block);
        let body = block
            .spans
            .iter()
            .enumerate()
            .flat_map(|(at, span)| {
                if at == 0
                    && let Some(cut) = numbered
                {
                    let mut number = ACCENT;
                    number.face = Face::Sans;
                    let rest_link = span.url.as_deref().map(Arc::from);
                    let mut rest_paint = ink(span.ink);
                    if rest_link.is_some() {
                        rest_paint.underline = true;
                        if span.ink != Ink::Dim && span.ink != Ink::Code {
                            rest_paint.fg = NIGHT.link;
                        }
                    }
                    return vec![
                        run(span.text[..cut].to_string(), number),
                        Run {
                            text: span.text[cut..].to_string(),
                            paint: rest_paint,
                            link: rest_link,
                        },
                    ];
                }
                vec![styled_span(block, span, at, bullet)]
            })
            .collect();
        let first = vec![marker, run(" ".repeat(indent), TEXT)];
        let measure = if block.mono { width } else { prose };
        let before = rows.len();
        rows.extend(wrap(first, hang, body, measure, None));
        last_item = if item {
            Some(rows.len() - before)
        } else if block.indent > 2 {
            // A nested item belongs to the item above it.
            last_item.map(|rows_so_far| rows_so_far + 1)
        } else {
            None
        };
    }
    laid
}

/// One fenced block as a panel: language label row, then the code lines,
/// numbered when there are 3+. Wrapped lines hang under the code. The third
/// value is the copy button's cells on the header row, for a mouse client.
fn code_panel(
    blocks: &[Block],
    width: usize,
    first: bool,
    copy: Option<&str>,
) -> (Vec<Row>, String, Option<Range<usize>>) {
    let surface = Paint::fg(NIGHT.text).on(NIGHT.surface);
    let bars = blocks[0]
        .spans
        .iter()
        .take_while(|span| is_bar(span))
        .count();
    // Everything left of the panel: answer marker, list indent, quote bars.
    let mut outside = vec![
        run(if first { "● " } else { "  " }, ACCENT),
        run(" ".repeat(blocks[0].indent), TEXT),
    ];
    outside.extend((0..bars).map(|_| run("│ ", DIM)));
    let mut blank = outside.clone();
    blank[0] = run("  ", TEXT);

    let label: String = blocks[0].spans[bars..]
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    let code = &blocks[1..];
    let numbered = code.len() >= 3;
    let digits = if numbered {
        code.len().to_string().len()
    } else {
        0
    };
    let number = Paint::fg(NIGHT.muted).on(NIGHT.surface);

    let mut rows = Vec::with_capacity(code.len() + 1);
    let mut head = outside;
    head.push(run(format!(" {label}"), DIM.on(NIGHT.surface).italic()));
    rows.extend(wrap(head, blank.clone(), Row::new(), width, Some(surface)));
    // Right-aligned click target in the header, carved out of the fill.
    let mut button = None;
    if let Some(label) = copy
        && let Some(fill) = rows[0].pop()
    {
        let room = fill.text.len();
        let need = label.width() + 1;
        if room > need {
            rows[0].push(run(" ".repeat(room - need), surface));
            rows[0].push(run(label, Paint::fg(NIGHT.dim).on(NIGHT.surface)));
            rows[0].push(run(" ", surface));
            // A chip of the word between two spaces, at the row's end.
            let end = crate::layout::width(&rows[0]);
            button = Some(end.saturating_sub(label.width() + 2)..end);
        } else {
            rows[0].push(fill);
        }
    }
    let source = code
        .iter()
        .map(|block| {
            block.spans[bars.min(block.spans.len())..]
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    for (line, block) in code.iter().enumerate() {
        let mut first = blank.clone();
        let mut hang = blank.clone();
        if numbered {
            first.push(run(format!(" {:>digits$}  ", line + 1), number));
            hang.push(run(format!(" {}  ", " ".repeat(digits)), number));
        } else {
            first.push(run("  ", surface));
            hang.push(run("  ", surface));
        }
        let body = block.spans[bars.min(block.spans.len())..]
            .iter()
            .map(|span| {
                let mut paint = ink(span.ink);
                paint.bg = Some(NIGHT.surface);
                run(span.text.clone(), paint)
            })
            .collect();
        rows.extend(wrap(first, hang, body, width, Some(surface)));
    }
    (rows, source, button)
}

/// One visual row of the prompt and how its cells map back to the text.
pub struct InputRow {
    pub row: Row,
    /// Byte range of the text on this row.
    pub start: usize,
    pub end: usize,
    /// Byte offset under each text column (after the 2-cell `> ` prefix).
    pub cols: Vec<usize>,
}

/// The prompt's caret, selected text and text (the window draws the caret
/// as a bar and the selection in its own colours; it finds them by paint).
pub const CARET: Paint = Paint::fg(NIGHT.bg).on(NIGHT.accent).input();
pub const SELECT: Paint = TEXT.on(NIGHT.select).input();
pub const INPUT: Paint = TEXT.input();

/// Cells a char takes in the prompt; tabs and controls show as one space.
fn cells(c: char) -> usize {
    if c == '\t' || c.is_control() {
        1
    } else {
        c.width().unwrap_or(0)
    }
}

/// The caret's text: a block cell in the terminal, nothing in the window
/// (it draws a bar there).
fn caret_cell() -> &'static str {
    if pixels() { "" } else { " " }
}

/// The prompt: word-wrapped rows with block caret and selection, plus the
/// index of the row holding the caret (so the client can keep it visible).
pub fn input(
    editor: &Editor,
    placeholder: &str,
    width: usize,
    focused: bool,
) -> (Vec<InputRow>, usize) {
    let text = editor.text();
    // Unfocused (a popup is open): no caret, no selection highlight.
    let caret_paint = if focused { CARET } else { DIM };
    // The window's composer is a card of its own: no prompt marker there.
    let marker = if pixels() { "" } else { "> " };
    if text.is_empty() {
        // The caret sits before the placeholder, never on its first letter.
        // The window's text field draws its own placeholder (and label).
        let mut row = vec![run(marker, ACCENT), run(caret_cell(), caret_paint)];
        if !pixels() {
            row.push(run(placeholder, DIM));
        }
        let empty = InputRow {
            row,
            start: 0,
            end: 0,
            cols: Vec::new(),
        };
        return (vec![empty], 0);
    }
    // Room for the prefix and a caret cell after a full row.
    let avail = width.saturating_sub(3).max(4) as f32;
    // Typed text is prose: proportional in the window (it hit-tests clicks
    // itself, see `Chat::click_text`), cells in the terminal.
    let shown = |c: char| {
        if c == '\t' || c.is_control() {
            text_width(" ", INPUT)
        } else {
            text_width(c.encode_utf8(&mut [0; 4]), INPUT)
        }
    };
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut base = 0;
    for line in text.split('\n') {
        let (mut start, mut col, mut space) = (base, 0.0f32, None);
        for (i, c) in line.char_indices() {
            let at = base + i;
            let w = shown(c);
            if col + w > avail && at > start {
                // Break after the last space on the row, else mid-word.
                let cut = space.filter(|&sp| sp > start && sp <= at).unwrap_or(at);
                ranges.push((start, cut));
                start = cut;
                space = None;
                col = text[cut..at].chars().map(shown).sum();
            }
            col += w;
            if c == ' ' {
                space = Some(at + 1);
            }
        }
        ranges.push((start, base + line.len()));
        base += line.len() + 1;
    }

    // At a soft wrap the caret belongs to the next row; at a newline, this one.
    let cursor = editor.cursor();
    let caret = ranges
        .iter()
        .enumerate()
        .position(|(r, &(s, e))| {
            s <= cursor
                && (cursor < e
                    || (cursor == e && ranges.get(r + 1).is_none_or(|&(next, _)| next != e)))
        })
        .unwrap_or(ranges.len() - 1);
    let selection = editor.selection().filter(|_| focused);
    let selected = |at: usize| selection.as_ref().is_some_and(|range| range.contains(&at));

    let rows = ranges
        .iter()
        .enumerate()
        .map(|(r, &(start, end))| {
            let lead = match (r, marker.is_empty()) {
                (_, true) => "",
                (0, false) => "> ",
                _ => "  ",
            };
            let mut row = vec![run(lead, ACCENT)];
            let mut cols = Vec::new();
            for (i, c) in text[start..end].char_indices() {
                let at = start + i;
                let shown = if c == '\t' || c.is_control() { ' ' } else { c };
                let on_caret = focused && r == caret && at == cursor;
                if on_caret && pixels() {
                    // The window's caret is a bar between glyphs: a run of
                    // its own, the glyph after it keeps its paint.
                    row.push(run("", CARET));
                }
                let paint = if on_caret && !pixels() {
                    CARET
                } else if selected(at) {
                    SELECT
                } else {
                    INPUT
                };
                match row.last_mut() {
                    Some(last) if last.paint == paint && last.text != "> " => last.text.push(shown),
                    _ => row.push(run(shown.to_string(), paint)),
                }
                cols.extend(std::iter::repeat_n(at, cells(c)));
            }
            if focused && r == caret && cursor == end {
                row.push(run(caret_cell(), CARET));
            } else if text[end..].starts_with('\n') && selected(end) {
                // A selected newline shows as one highlighted cell.
                row.push(run(" ", SELECT));
            }
            InputRow {
                row,
                start,
                end,
                cols,
            }
        })
        .collect();
    (rows, caret)
}

/// `left` and `right` on one row of `width`; `left` is cut at ` · `
/// boundaries so a hint is shown whole or not at all. Also returns the column
/// range of every shown left item and of `right`, for click zones.
pub fn status_row(
    left: &str,
    left_paint: Paint,
    right: &str,
    width: usize,
) -> (Row, Vec<(Range<usize>, String)>, Range<usize>) {
    let right = clip(right, width);
    let room = width.saturating_sub(right.width() + 2);
    let mut shown = String::new();
    let mut items = Vec::new();
    for item in left.split(" · ") {
        let start = if shown.is_empty() {
            0
        } else {
            shown.width() + 3
        };
        let next = if shown.is_empty() {
            item.to_string()
        } else {
            format!("{shown} · {item}")
        };
        if next.width() > room {
            break;
        }
        items.push((start..start + item.width(), item.to_string()));
        shown = next;
    }
    let gap = width.saturating_sub(shown.width() + right.width());
    let right_at = shown.width() + gap;
    let span = right_at..right_at + right.width();
    let row = vec![
        run(shown, left_paint),
        run(" ".repeat(gap), DIM),
        run(right, DIM),
    ];
    (row, items, span)
}

/// Thumb length and first thumb row for `rows` visible of `total`, top at `top`.
fn thumb(total: usize, rows: usize, top: usize) -> (usize, usize) {
    // At least 2 rows: a 1-cell thumb is too easy to lose and to grab.
    let len = (rows * rows).div_ceil(total).clamp(2.min(rows), rows);
    let room = rows - len;
    let max_top = total - rows;
    (len, (top.min(max_top) * room + max_top / 2) / max_top)
}

/// A vertical scrollbar as geometry, in screen cells. Each client draws it
/// its own way (terminal glyphs, gpui rounded thumb); size and position are
/// decided here once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bar {
    pub col: usize,
    /// Screen rows the track covers.
    pub rows: Range<usize>,
    /// Screen rows the thumb covers, inside `rows`.
    pub thumb: Range<usize>,
    /// Which bar it is ([`TRANSCRIPT_BAR`], [`PROMPT_BAR`], [`LIST_BAR`]), so a
    /// client can say which one the pointer is over.
    pub id: usize,
    /// 0 collapsed (a thin thumb, no track) … 1 expanded (hovered or
    /// dragged), animated in between. Stored ×1000 to keep `Eq`.
    pub open: u16,
}

pub const TRANSCRIPT_BAR: usize = 0;
pub const PROMPT_BAR: usize = 1;
pub const LIST_BAR: usize = 2;

impl Bar {
    /// How open it is, 0..1.
    pub fn openness(&self) -> f32 {
        f32::from(self.open) / 1000.0
    }

    pub fn with(mut self, id: usize) -> Self {
        self.id = id;
        self
    }
}

/// Scrollbar for `rows` visible of `total` with `top` the first visible,
/// drawn at screen row `first`. None when everything fits.
pub fn bar(col: usize, first: usize, rows: usize, total: usize, top: usize) -> Option<Bar> {
    if rows == 0 || total <= rows {
        return None;
    }
    let (len, at) = thumb(total, rows, top);
    Some(Bar {
        col,
        rows: first..first + rows,
        thumb: first + at..first + at + len,
        id: TRANSCRIPT_BAR,
        open: 0,
    })
}

/// The `top` that puts the thumb's middle on `row` (scrollbar click/drag).
pub fn scroll_top_at(total: usize, rows: usize, row: usize) -> usize {
    if rows == 0 || total <= rows {
        return 0;
    }
    let (len, _) = thumb(total, rows, 0);
    let room = rows - len;
    if room == 0 {
        return 0;
    }
    let at = row.saturating_sub(len / 2).min(room);
    (at * (total - rows) + room / 2) / room
}

/// The cells of `row` in columns `cols`, styles kept.
/// `row` with the cells in `cols` on background `bg` (selected text).
/// `row` with `text` written over the cells from `col` on (`col` inside the
/// row), the rest of it as it was: the free space left of a column takes a
/// message's clock.
pub fn place(row: &[Run], col: usize, text: &str, paint: Paint) -> Row {
    let piece = run(text, paint);
    let end = col + width(std::slice::from_ref(&piece));
    let mut out = slice(row, 0..col);
    out.push(piece);
    out.extend(slice(row, end..usize::MAX));
    out
}

pub fn highlight(row: &[Run], cols: Range<usize>, bg: u32) -> Row {
    let mut out = slice(row, 0..cols.start);
    out.extend(slice(row, cols.clone()).into_iter().map(|mut part| {
        part.paint.bg = Some(bg);
        part
    }));
    out.extend(slice(row, cols.end..usize::MAX));
    out
}

pub fn slice(row: &[Run], cols: Range<usize>) -> Row {
    let mut out = Row::new();
    let mut col = 0;
    for part in row {
        let mut text = String::new();
        for c in part.text.chars() {
            let w = c.width().unwrap_or(0);
            if col >= cols.start && col + w <= cols.end {
                text.push(c);
            }
            col += w;
        }
        // The window's caret is an empty run between glyphs: it stays when
        // its column is inside the slice.
        let mark = part.text.is_empty()
            && part.paint == CARET
            && col >= cols.start
            && col < cols.end.max(cols.start + 1);
        if !text.is_empty() || mark {
            out.push(Run {
                text,
                paint: part.paint,
                link: part.link.clone(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parallel layout is the serial one, chunk boundaries and all:
    /// same rows, same index bookkeeping, whatever the fold state.
    #[test]
    fn parallel_layout_matches_serial_layout() {
        let mut text = String::new();
        for i in 0..800 {
            text.push_str(&crate::user_turn(&format!("prompt {i}")));
            text.push_str(&format!("{}work {i}\t1 call · 0.1s\n", crate::PROGRAM));
            text.push_str(&format!("{}✓\tsh\techo {i}\texit 0", crate::CALL));
            text.push_str(&format!(
                "answer {i} with **bold** and a fence:\n\n```rust\nfn f{i}() {{}}\n```\n"
            ));
        }
        let body: Vec<String> = text.lines().map(str::to_string).collect();
        let parsed = crate::transcript(&body);
        assert!(parsed.len() >= 2000, "big enough to really chunk");
        let serial = lines_rows(&parsed, 80, Some("copy"), Fold::default(), false);
        let parallel = parallel_rows(&parsed, 80, Some("copy"), Fold::default());
        assert_eq!(parallel.rows, serial.rows);
        assert_eq!(parallel.copies, serial.copies);
        assert_eq!(parallel.images, serial.images);
        assert_eq!(parallel.folds, serial.folds);
        assert_eq!(parallel.spans, serial.spans);
        assert_eq!(parallel.outputs, serial.outputs);
        assert_eq!(parallel.panels, serial.panels);
        assert_eq!(parallel.times, serial.times);
        assert_eq!(parallel.anchors, serial.anchors);
    }

    fn texts(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|row| row.iter().map(|run| run.text.as_str()).collect())
            .collect()
    }

    /// Thinking rows stay inside the width they were laid out for: a row
    /// wider than the column paints past the scrollbar (seen in the wild
    /// as word fragments escaping the chat's right edge).
    #[test]
    fn thinking_rows_never_exceed_their_width() {
        let ascii = "Assessing feasibility of ASM bytecode injection to             auto-spawn external servers from the mod initializer.Evaluating             auto-start options for Ollama and STT servers via Nix profile             or Docker from the mod.Designing an idempotent background             launcher with port checks, logging, and shutdown hooks so the             association has been present since launch and launching your             servers stays optional.";
        let cases: &[(&str, f32)] = &[
            (ascii, 0.),
            (
                "a-very-long-unbroken-word-that-cannot-fit-on-any-row-and-must-be-split mid tail",
                0.,
            ),
            ("tabs\tbetween\twords and trailing spaces   ", 0.),
            (
                "wide \u{4e2d}\u{6587} chars and an emoji \u{1f600} in ordinary words",
                2.,
            ),
        ];
        for &(text, slack) in cases {
            let lines = vec![Line {
                role: Role::Thinking,
                text: text.to_string(),
                at: None,
            }];
            for width in [8usize, 20, 40, 82] {
                for show in [true, false] {
                    for live in [true, false] {
                        for row in thinking_rows(&lines, width, show, live) {
                            let w: f32 =
                                row.iter().map(|run| text_width(&run.text, run.paint)).sum();
                            assert!(
                                w <= width as f32 + slack,
                                "{w} > {width} for {text:?} (show={show}, live={live}): {:?}",
                                texts(&[row]),
                            );
                        }
                    }
                }
            }
        }
    }

    /// A call shows its output's first line under it; a click opens all of
    /// it, and both rows of a call are its target.
    #[test]
    fn a_call_shows_a_line_of_its_output_and_opens_to_all_of_it() {
        let output = crate::escape_output("test a ... ok\ntest b ... FAILED\n\tat src/b.rs:3");
        let body: Vec<String> = [
            format!("{}run it", crate::USER),
            format!("{}Run the tests\t2 calls · 3.0s", crate::PROGRAM),
            format!("{}✓\tsh\tcargo test\texit 101\t{output}", crate::CALL),
            format!("{}✓\tls\tsrc\t2 entries", crate::CALL),
            "Done.".to_string(),
        ]
        .to_vec();
        let lines = crate::transcript(&body);
        let program = lines
            .iter()
            .position(|line| line.role == Role::Program)
            .unwrap();
        let call = program + 1;
        let open = std::collections::HashMap::from([(program, true)]);
        let fold = Fold {
            open: Some(&open),
            ..Fold::default()
        };
        let laid = transcript_rows(&body, 60, None, fold);
        let rows = texts(&laid.rows);
        let at = rows
            .iter()
            .position(|row| row.contains("cargo test"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert!(
            rows[at + 1].starts_with("  │   ⎿ test a ... ok") && rows[at + 1].contains("+2 lines"),
            "one line of output, and how much more: {rows:#?}"
        );
        assert!(rows[at + 2].contains("ls "), "no output, no row: {rows:#?}");
        assert_eq!(laid.outputs, vec![(at, call), (at + 1, call)]);
        // Opened: every line, hanging under the first.
        let outputs = std::collections::HashSet::from([call]);
        let fold = Fold {
            outputs: Some(&outputs),
            ..fold
        };
        let rows = texts(&transcript_rows(&body, 60, None, fold).rows);
        assert!(
            rows[at + 1].starts_with("  │   ⎿ test a ... ok"),
            "{rows:#?}"
        );
        assert!(!rows[at + 1].contains("+2 lines"), "{rows:#?}");
        assert!(
            rows[at + 2].starts_with("  │     test b ... FAILED"),
            "{rows:#?}"
        );
        assert!(rows[at + 3].contains("at src/b.rs:3"), "{rows:#?}");
        assert!(rows[at + 4].contains("ls "), "{rows:#?}");
        // A body from before outputs were kept: the call alone.
        let old: Vec<String> = body
            .iter()
            .map(|line| line.replace(&format!("\t{output}"), ""))
            .collect();
        let rows = texts(&transcript_rows(&old, 60, None, fold).rows);
        assert!(rows[at + 1].contains("ls "), "{rows:#?}");
    }

    /// Steps of work with the reasoning between them opened by a click.
    #[test]
    fn an_opened_step_sits_on_a_gutter_without_stray_blank_rows() {
        let body: Vec<String> = [
            format!("{}fix it", crate::USER),
            format!("{}Reload kitty config\t1 call · 1.0s", crate::PROGRAM),
            format!("{}✓\tsh\tpgrep kitty\t", crate::CALL),
            format!("{}I wonder whether there is a process", crate::THINK),
            format!("{}Find kitty processes\t1 call · 2.0s", crate::PROGRAM),
            format!("{}✓\tsh\tpgrep -af kitty\t", crate::CALL),
            format!(
                "{}Kitty is running as pid 4677, and its config watcher may already reload it on its own.",
                crate::THINK
            ),
            format!("{}I'll send it USR1 anyway.", crate::THINK),
            format!("{}Reload the kitty server\t1 call", crate::PROGRAM),
            format!("{}✓\tsh\tkill -USR1 4677\t", crate::CALL),
            "Done.".to_string(),
        ]
        .to_vec();
        let lines = crate::transcript(&body);
        let thinking = lines
            .iter()
            .position(|line| line.text.starts_with("Kitty is running"))
            .unwrap();
        let open = std::collections::HashMap::from([(thinking, true)]);
        let fold = Fold {
            open: Some(&open),
            ..Fold::default()
        };
        let rows = texts(&transcript_rows(&body, 60, None, fold).rows);
        let head = rows
            .iter()
            .position(|row| row.starts_with("  ▾ Kitty is running"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert!(
            rows[head - 1].starts_with("  ▸ Find kitty"),
            "no blank row above the header: {rows:#?}"
        );
        assert!(
            rows[head + 1].starts_with("  │ Kitty is running"),
            "the body on a gutter, right under: {rows:#?}"
        );
        let end = head
            + 1
            + rows[head + 1..]
                .iter()
                .position(|row| !row.starts_with("  │ "))
                .unwrap();
        assert!(
            rows[end].starts_with("  ▸ Reload the kitty server"),
            "no blank row under the body: {rows:#?}"
        );
        assert!(rows[head + 1..end].iter().any(|row| row.contains("USR1")));
        // Opening a program: its calls on the gutter, no second title.
        let program = lines
            .iter()
            .position(|line| line.text.starts_with("Find kitty"))
            .unwrap();
        let open = std::collections::HashMap::from([(program, true)]);
        let fold = Fold {
            open: Some(&open),
            ..Fold::default()
        };
        let rows = texts(&transcript_rows(&body, 60, None, fold).rows);
        let head = rows
            .iter()
            .position(|row| row.starts_with("  ▾ Find kitty"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert!(
            rows[head + 1].starts_with("  │ ✓ sh    pgrep -af kitty"),
            "{rows:#?}"
        );
        assert!(
            rows[head + 2].starts_with("  ▸ Kitty is running"),
            "{rows:#?}"
        );
        println!("{}", rows.join("\n"));
    }

    #[test]
    fn a_message_is_laid_out_with_its_clock_row() {
        let body: Vec<String> = [
            "[2026-02-14 09:05:11]".to_string(),
            format!("{}what is the time", crate::USER),
            String::new(),
            "[2026-02-14 09:07:42]".to_string(),
            "the answer".to_string(),
        ]
        .to_vec();
        let laid = transcript_rows(&body, 40, None, Fold::all());
        assert_eq!(
            laid.times,
            vec![
                (0, "2026-02-14 09:05:11".to_string()),
                (2, "2026-02-14 09:07:42".to_string())
            ],
            "each message's first row: {:#?}",
            laid.rows
        );
    }

    #[test]
    fn the_window_draws_a_prompt_as_a_right_aligned_bubble() {
        set_style(Style {
            measure: Some(std::rc::Rc::new(|text: &str, _| {
                text.chars().count() as f32
            })),
            prose: 40,
        });
        let body = vec![format!("{}short", crate::USER)];
        let laid = transcript_rows(&body, 40, None, Fold::all());
        set_style(Style::default());
        let (rows, cols, kind) = laid.panels[0].clone();
        assert_eq!(kind, Panel::Prompt);
        assert_eq!(rows, 0..1);
        assert_eq!(cols, 34..39, "as wide as its text, one cell from the edge");
        let text: String = laid.rows[0].iter().map(|run| run.text.as_str()).collect();
        assert_eq!(text.trim(), "short");
    }

    #[test]
    fn the_windows_step_rows_fit_the_column() {
        set_style(Style {
            measure: Some(std::rc::Rc::new(|text: &str, _| {
                text.chars().count() as f32
            })),
            prose: 40,
        });
        let title = "Read a file, Run the tests, Fix the bug, Check the screenshot, Relaunch";
        let lines = vec![
            Line {
                role: Role::Program,
                text: format!("{title}\t3 calls · 1.2s"),
                at: None,
            },
            Line {
                role: Role::Call,
                text: "✓\tread\tsrc/main.rs\t".to_string(),
                at: None,
            },
        ];
        let header = program_rows(&lines, 40, false).remove(0);
        let summary = summary_row(&lines, &[(0, lines.len(), Role::Program)], 40, "▸ ");
        set_style(Style::default());
        for row in [&header, &summary] {
            let text: String = row.iter().map(|run| run.text.as_str()).collect();
            assert!(text.chars().count() <= 40, "{text:?}");
            assert!(text.contains('…'), "{text:?}");
            assert!(text.contains("1.2s"), "the stats stay: {text:?}");
        }
    }

    #[test]
    fn soft_wraps_are_marked_and_line_ends_are_not() {
        let rows = wrap(
            Row::new(),
            Row::new(),
            vec![run("alpha beta gamma delta", TEXT)],
            12,
            None,
        );
        assert!(rows.len() > 1);
        assert_eq!(soft_break(&rows[0]), Some(" "));
        assert_eq!(soft_break(rows.last().unwrap()), None);
        let split = wrap(
            Row::new(),
            Row::new(),
            vec![run("abcdefghijklmnop", TEXT)],
            8,
            None,
        );
        assert_eq!(soft_break(&split[0]), Some(""));
        // The marks draw nothing and take no width.
        assert!(rows.iter().all(|row| super::width(row) <= 12));
    }

    #[test]
    fn rows_never_exceed_width() {
        let text = "# Title\n\nA paragraph that is long enough to wrap several times at forty columns.\n\n- item with `code`\n\n```rust\nfn main() { println!(\"a very long line that has to wrap inside the panel\"); }\n```\n";
        for width in [20, 40, 80] {
            for row in answer_rows(text, width, Some("copy")).rows {
                assert!(super::width(&row) <= width, "{width}: {row:?}");
            }
        }
        let body: Vec<String> = vec![format!(
            "{}hello there, a long prompt that wraps",
            crate::USER
        )];
        for row in transcript_rows(&body, 20, None, Fold::all()).rows {
            assert_eq!(super::width(&row), 20, "prompt band fills the row");
        }
    }

    #[test]
    fn code_header_is_a_copy_target() {
        let laid = answer_rows("hi\n\n```py\na = 1\nb = 2\n```\n", 40, Some("copy"));
        assert_eq!(laid.copies.len(), 1);
        let copy = &laid.copies[0];
        let (row, code) = (copy.row, copy.code.clone());
        assert_eq!(code, "a = 1\nb = 2");
        // The button is the two spaces around the word, at the row's end.
        assert_eq!(copy.cols, 34..40);
        let header: String = laid.rows[row].iter().map(|run| run.text.as_str()).collect();
        assert!(
            header.contains("py") && header.trim_end().ends_with("copy"),
            "{header:?}"
        );
        assert_eq!(super::width(&laid.rows[row]), 40);
    }

    #[test]
    fn input_wraps_and_maps_clicks() {
        let mut editor = Editor::default();
        editor.insert("hello world again\nx");
        editor.move_to(0, false);
        let (rows, caret) = input(&editor, "", 12, true);
        assert_eq!(caret, 0);
        let texts: Vec<String> = rows
            .iter()
            .map(|row| row.row.iter().map(|run| run.text.as_str()).collect())
            .collect();
        assert_eq!(texts, ["> hello ", "  world ", "  again", "  x"]);
        assert_eq!(rows[1].cols[0], 6, "column 0 of row 2 is the 'w'");
        for row in &rows {
            assert!(super::width(&row.row) <= 12);
        }
        editor.move_to(6, false);
        assert_eq!(
            input(&editor, "", 12, true).1,
            1,
            "caret at a soft wrap sits on the next row"
        );
    }

    #[test]
    fn status_drops_whole_hints() {
        let (row, items, right) = status_row("ctrl+p sessions · ctrl+n new", DIM, "s1", 22);
        let text: String = row.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(text, "ctrl+p sessions     s1");
        assert_eq!(items, [(0..15, "ctrl+p sessions".to_string())]);
        assert_eq!(right, 20..22);
        let (_, items, _) = status_row("a · bb · c", DIM, "x", 40);
        assert_eq!(
            items.iter().map(|(r, _)| r.clone()).collect::<Vec<_>>(),
            [0..1, 4..6, 9..10]
        );
    }

    #[test]
    fn scrollbar_tracks_position() {
        assert_eq!(bar(9, 0, 10, 5, 0), None, "fits: no bar");
        let thumb = |top| bar(9, 3, 10, 100, top).map(|bar| bar.thumb);
        assert_eq!(thumb(0), Some(3..5), "offset by the first screen row");
        assert_eq!(thumb(90), Some(11..13));
        assert_eq!(thumb(45), Some(7..9));
        assert_eq!(scroll_top_at(100, 10, 0), 0);
        assert_eq!(scroll_top_at(100, 10, 9), 90);
    }

    #[test]
    fn slice_keeps_styles() {
        let row = vec![run("ab", TEXT), run("cd", DIM)];
        assert_eq!(slice(&row, 1..3), [run("b", TEXT), run("c", DIM)]);
    }

    #[test]
    fn running_jobs_get_a_dock_row_each() {
        let text = |row: &Row| -> String { row.iter().map(|run| run.text.as_str()).collect() };
        let jobs = vec![
            shroom_harness::js::Running {
                id: "j1".into(),
                call: "sh cargo build".into(),
                secs: 12.34,
                line: Some("compiling shroom-ui".into()),
            },
            shroom_harness::js::Running {
                id: "j2".into(),
                call: "sh npm start".into(),
                secs: 0.4,
                line: None,
            },
        ];
        let rows = job_rows(&jobs, 60);
        let texts: Vec<String> = rows.iter().map(|(row, _)| text(row)).collect();
        assert_eq!(
            texts[0],
            "⏵ j1 sh cargo build · 12.3s · compiling shroom-ui"
        );
        assert_eq!(texts[1], "⏵ j2 sh npm start · 0.4s");
        let ids: Vec<Option<&str>> = rows.iter().map(|(_, id)| id.as_deref()).collect();
        assert_eq!(ids, [Some("j1"), Some("j2")], "each row names its job");
        let paint = |run: &str| {
            rows[0]
                .0
                .iter()
                .find(|piece| piece.text == run)
                .unwrap_or_else(|| panic!("{run:?} on the row: {texts:?}"))
                .paint
        };
        assert_eq!(rows[0].0[0].paint.fg, crate::NIGHT.accent, "the mark leads");
        assert_eq!(paint("j1"), DIM, "the id, for jobs.wait");
        assert_eq!(paint("sh cargo build"), TEXT, "the call reads");
        assert_eq!(
            paint(" · compiling shroom-ui"),
            DIM,
            "its last line is secondary"
        );

        // Narrow: pieces are clipped, never wrapped, and the last three
        // cells stay free for the ×.
        let narrow = job_rows(&jobs, 20);
        for (row, _) in &narrow {
            assert!(row.iter().map(|run| run.text.width()).sum::<usize>() <= 20 - CROSS);
        }
        assert!(
            text(&narrow[0].0).starts_with("⏵ j1 sh cargo"),
            "{:?}",
            text(&narrow[0].0)
        );

        // The × sits at the row's end, red while the pointer is on it.
        let mut row = rows[0].0.clone();
        cross(&mut row, 60, false, false);
        assert_eq!(text(&row), texts[0], "no pointer, no button");
        cross(&mut row, 60, true, false);
        assert_eq!(width(&row), 60, "the button closes the row");
        assert!(text(&row).ends_with(" × "), "{:?}", text(&row));
        assert_eq!(
            row.last().unwrap().paint.fg,
            crate::NIGHT.muted,
            "the × shows dim under the pointer"
        );
        let mut row = rows[0].0.clone();
        cross(&mut row, 60, true, true);
        assert_eq!(
            row.last().unwrap().paint.fg,
            crate::NIGHT.error,
            "red on the × itself"
        );

        assert_eq!(age(12.34), "12.3s");
        assert_eq!(age(65.4), "1m05s");
        assert_eq!(age(600.0), "10m00s");

        // A long command keeps its time and its line on the row.
        let long = vec![shroom_harness::js::Running {
            id: "j9".into(),
            call: "sh for i in $(seq 1 60); do echo tick; sleep 5; done".into(),
            secs: 3.0,
            line: Some("tick".into()),
        }];
        let row = text(&job_rows(&long, 60)[0].0);
        assert!(
            row.contains(" · 3.0s · tick"),
            "the time and the line survive a long call: {row:?}"
        );

        // More than the dock shows: the rest are counted.
        let many: Vec<_> = (0..5)
            .map(|i| shroom_harness::js::Running {
                id: format!("j{i}"),
                call: format!("sh job {i}"),
                secs: 1.0,
                line: None,
            })
            .collect();
        let rows = job_rows(&many, 60);
        assert_eq!(rows.len(), DOCK_JOBS + 1);
        let (row, id) = rows.last().unwrap();
        assert_eq!(text(row), "… 2 more running");
        assert_eq!(*id, None, "the count is no job");
    }

    #[test]
    fn wrapped_words_join_the_run_they_share_a_paint_with() {
        let body = vec![run(
            "the quick brown fox jumps over the lazy dog and keeps on going past the edge",
            TEXT,
        )];
        let rows = wrap(Vec::new(), Vec::new(), body, 40, None);
        assert!(rows.len() > 1, "it wraps: {rows:?}");
        for row in &rows {
            let mut pieces = row.iter().filter(|run| !run.text.is_empty());
            assert!(pieces.next().is_some(), "text: {row:?}");
            assert!(
                pieces.next().is_none(),
                "one run per row of prose, words and all: {row:?}"
            );
        }
        assert_eq!(rows[0][0].paint, TEXT);
        // A new paint starts a run of its own.
        let mixed = vec![
            run("plain ", TEXT),
            run("loud", TEXT.bold()),
            run(" again", TEXT),
        ];
        let rows = wrap(Vec::new(), Vec::new(), mixed, 80, None);
        let texts: Vec<&str> = rows[0].iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts, ["plain ", "loud", " again"]);
    }

    #[test]
    fn msg_row_renders_as_visible_message() {
        let multi = crate::escape_output("first line\nsecond line");
        let body = vec![
            format!("{}Run it\t1 call · 0.2s", crate::PROGRAM),
            format!("{}✓\tmsg\tBuilding now\t", crate::CALL),
            format!("{}✓\tmsg\tfirst line second line\t\t{multi}", crate::CALL),
        ];
        let lines = crate::transcript(&body);
        let program = lines
            .iter()
            .position(|line| line.role == Role::Program)
            .unwrap();
        let open = std::collections::HashMap::from([(program, true)]);
        let fold = Fold {
            open: Some(&open),
            ..Fold::default()
        };
        let laid = transcript_rows(&body, 60, None, fold);
        let rows = texts(&laid.rows);
        assert!(
            rows.iter().any(|r| r == "  │ MSG: Building now"),
            "got: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r == "  │ MSG: first line"),
            "got: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r == "  │      second line"),
            "got: {rows:?}"
        );
        assert!(
            rows.iter().all(|r| !r.contains("✓ msg")),
            "no checkmark/verb column: {rows:?}"
        );
    }

    #[test]
    fn wrapped_url_keeps_same_arc_and_soft_split() {
        let url = "https://example.com/one/two/three/four/five/six/seven";
        let laid = answer_rows(&format!("See {url} here"), 24, None);
        let linked: Vec<&Run> = laid
            .rows
            .iter()
            .flat_map(|row| row.iter())
            .filter(|run| run.link.as_deref() == Some(url))
            .collect();
        assert!(linked.len() >= 2, "expected wrapped URL: {:?}", laid.rows);
        let first_arc = linked[0].link.as_ref().unwrap();
        for run in &linked {
            assert!(Arc::ptr_eq(run.link.as_ref().unwrap(), first_arc));
            assert!(run.paint.underline);
            assert_eq!(run.paint.fg, NIGHT.link);
        }
        assert_eq!(
            linked.iter().map(|r| r.text.as_str()).collect::<String>(),
            url
        );
        // Every row splitting the URL ends with SOFT_SPLIT so copying joins it seamlessly.
        let url_rows: Vec<usize> = laid
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.iter().any(|r| r.link.as_deref() == Some(url)))
            .map(|(i, _)| i)
            .collect();
        for &row_idx in &url_rows[..url_rows.len() - 1] {
            assert_eq!(soft_break(&laid.rows[row_idx]), Some(""));
        }
    }

    #[test]
    fn truncated_output_gist_does_not_linkify_clipped_url() {
        let url = "https://example.com/very/long/url/that/gets/clipped/off";
        let collapsed = output_rows(url, true, false, 24);
        assert!(
            collapsed
                .iter()
                .flat_map(|r| r.iter())
                .all(|run| run.link.is_none()),
            "clipped URL must not become a broken link"
        );
        let expanded = output_rows(url, true, true, 24);
        let joined: String = expanded
            .iter()
            .flat_map(|r| r.iter())
            .filter(|run| run.link.as_deref() == Some(url))
            .map(|run| run.text.as_str())
            .collect();
        assert_eq!(joined, url);
    }

    #[test]
    fn transcript_rows_show_link_urls_only_when_fold_all() {
        let url = "file:///home/fox/Project/shroom/crates/ui/src/lib.rs";
        let body = vec![
            format!("{}files", crate::USER),
            format!("Edited [lib.rs]({url})."),
        ];

        let folded = transcript_rows(&body, 80, None, Fold::default());
        let folded_text = texts(&folded.rows).join("\n");
        assert!(folded_text.contains("lib.rs"), "{folded_text}");
        assert!(!folded_text.contains(url), "{folded_text}");
        assert!(
            folded
                .rows
                .iter()
                .flat_map(|r| r.iter())
                .any(|run| run.text == "lib.rs" && run.link.as_deref() == Some(url))
        );

        let expanded = transcript_rows(&body, 80, None, Fold::all());
        let expanded_text = texts(&expanded.rows).join("\n");
        assert!(expanded_text.contains(url), "{expanded_text}");
    }
}
