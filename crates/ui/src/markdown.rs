//! Markdown to styled lines.
//!
//! Structure is resolved here once (indent, list markers, quotes, tables) and
//! each frontend maps [`Ink`] to its own style, so gpui and the terminal paint
//! the same document. Parsing a 100 KB answer costs well under a millisecond;
//! frontends still cache the result and re-render only when the text changes.

use std::ops::Range;

use crate::highlight::{Token, highlight};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ink {
    Plain,
    Bold,
    Italic,
    Strike,
    /// Inline `code`.
    Code,
    /// A highlighted token inside a fenced code block.
    Syntax(Token),
    /// Heading level 1..=6; frontends make each level visibly different.
    Heading(u8),
    Dim,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub ink: Ink,
    pub text: String,
    /// Target URL when this span is part of a link.
    pub url: Option<String>,
}

impl Span {
    fn plain(ink: Ink, text: impl Into<String>) -> Self {
        Self {
            ink,
            text: text.into(),
            url: None,
        }
    }
}

/// Remove outer whitespace and stray line breaks from a link destination.
fn normalize_url(url: &str) -> String {
    url.trim()
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n'))
        .collect()
}

/// Find bare `http://`, `https://`, and `file://` URLs in plain text.
/// Preserves balanced brackets inside URLs (e.g. Wikipedia links) and trims
/// trailing sentence punctuation.
pub fn find_urls(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let next = ["https://", "http://", "file://"]
            .into_iter()
            .filter_map(|scheme| rest.find(scheme).map(|at| (at, scheme)))
            .min_by_key(|(at, _)| *at);
        let Some((rel, scheme)) = next else {
            break;
        };
        let start = cursor + rel;
        let prev = text[..start].chars().next_back();
        if prev.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
            cursor = start + scheme.len();
            continue;
        }
        let body_start = start + scheme.len();
        let mut end = body_start;
        for (off, ch) in text[body_start..].char_indices() {
            if ch.is_whitespace()
                || ch.is_control()
                || matches!(ch, '<' | '>' | '"' | '\'' | '`' | '\\')
            {
                break;
            }
            end = body_start + off + ch.len_utf8();
        }
        // Trim trailing sentence punctuation and unmatched closing brackets.
        while end > body_start {
            let slice = &text[start..end];
            let last = slice.chars().next_back().unwrap_or('\0');
            let trim = match last {
                '.' | ',' | ';' | ':' | '!' | '?' => true,
                ')' => slice.matches(')').count() > slice.matches('(').count(),
                ']' => slice.matches(']').count() > slice.matches('[').count(),
                '}' => slice.matches('}').count() > slice.matches('{').count(),
                _ => false,
            };
            if trim {
                end -= last.len_utf8();
            } else {
                break;
            }
        }
        let body = &text[body_start..end];
        let valid = if scheme == "file://" {
            !body.is_empty()
        } else {
            let host = body.split(['/', '?', '#']).next().unwrap_or("");
            host.chars().any(|ch| ch.is_ascii_alphanumeric())
        };
        if valid {
            found.push(start..end);
        }
        cursor = end.max(body_start);
    }
    found
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub indent: usize,
    pub spans: Vec<Span>,
    /// True for code-block rows. A block's rows are: a label row (one Dim
    /// span: the language), then the code lines.
    pub code: bool,
    /// Aligned on cells (table rows, rules): drawn monospace everywhere.
    pub mono: bool,
}

impl Block {
    /// Empty, or only blockquote bars.
    pub fn is_blank(&self) -> bool {
        !self.code
            && self
                .spans
                .iter()
                .all(|span| span.ink == Ink::Dim && span.text == "│ ")
    }
}

pub fn markdown(source: &str) -> Vec<Block> {
    render(source, 48)
}

/// `width` sizes horizontal rules. Inline `(url)` suffixes are hidden by
/// default; pass `show_urls: true` to render them alongside link text.
pub fn render(source: &str, width: usize) -> Vec<Block> {
    render_with_urls(source, width, false)
}

/// Like [`render`], optionally appending ` (url)` after link labels whose text
/// differs from the destination.
pub fn render_with_urls(source: &str, width: usize, show_urls: bool) -> Vec<Block> {
    let mut state = State {
        show_urls,
        ..State::default()
    };
    let parser = Parser::new_ext(
        source,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
    );

    for event in parser {
        state.event(event, width);
    }
    state.flush();
    while state
        .blocks
        .last()
        .is_some_and(|block| block.spans.is_empty())
    {
        state.blocks.pop();
    }
    state.blocks
}

#[derive(Default)]
struct State {
    blocks: Vec<Block>,
    spans: Vec<Span>,
    indent: usize,
    lists: Vec<List>,
    quote: usize,
    bold: usize,
    italic: usize,
    strike: usize,
    code: bool,
    /// Whether to append ` (url)` after markdown links whose label differs from the URL.
    show_urls: bool,
    /// Active markdown link: (normalized destination URL, accumulated label text).
    link: Option<(String, String)>,
    cells: Vec<CellText>,
    /// Whole table, buffered: columns can only be aligned once every row is known.
    rows: Vec<Vec<CellText>>,
    aligns: Vec<Alignment>,
    in_table: bool,
    /// Level of the heading being parsed, 0 outside headings.
    heading: u8,
    /// Fenced code is buffered whole: highlighting needs the full block.
    lang: String,
    code_text: String,
}

#[derive(Default)]
struct CellText {
    text: String,
    /// Byte ranges in `text` that belong to a link.
    links: Vec<(Range<usize>, String)>,
}

enum List {
    Bullet,
    Ordered(u64),
}

impl State {
    fn event(&mut self, event: Event<'_>, width: usize) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag, width),
            Event::Text(text) if self.code => self.code_text.push_str(&text),
            Event::Text(text) => {
                let ink = if self.heading > 0 {
                    Ink::Heading(self.heading)
                } else if self.bold > 0 {
                    Ink::Bold
                } else if self.strike > 0 {
                    Ink::Strike
                } else if self.italic > 0 {
                    Ink::Italic
                } else {
                    Ink::Plain
                };
                for (index, line) in text.split('\n').enumerate() {
                    if index > 0 {
                        self.flush();
                    }
                    if !line.is_empty() {
                        self.push_text(ink, line);
                    }
                }
            }
            Event::Code(text) => {
                let raw = text.as_ref();
                if let Some((url, label)) = self.link.as_mut() {
                    let url = url.clone();
                    label.push_str(raw);
                    self.push_with_url(Ink::Code, raw, Some(&url));
                } else {
                    let urls = find_urls(raw);
                    if urls.len() == 1 && urls[0] == (0..raw.len()) {
                        self.push_with_url(Ink::Code, raw, Some(raw));
                    } else {
                        self.push(Ink::Code, raw);
                    }
                }
            }
            Event::SoftBreak => {
                if let Some((url, label)) = self.link.as_mut() {
                    let url = url.clone();
                    label.push(' ');
                    self.push_with_url(Ink::Plain, " ", Some(&url));
                } else {
                    self.push(Ink::Plain, " ");
                }
            }
            Event::HardBreak => {
                if let Some((_, label)) = self.link.as_mut() {
                    label.push(' ');
                }
                self.flush();
            }
            Event::TaskListMarker(done) => self.push(Ink::Dim, if done { "[x] " } else { "[ ] " }),
            Event::Rule => {
                self.flush();
                let indent = self.indent + self.quote * 2;
                self.blocks.push(Block {
                    indent,
                    spans: vec![Span::plain(Ink::Dim, "─".repeat(width.max(8)))],
                    code: false,
                    mono: true,
                });
            }
            // Raw HTML is dropped rather than shown as tag soup.
            Event::Html(_) | Event::InlineHtml(_) => {}
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            // Paragraphs are separated by one blank row (list items stay tight).
            Tag::Paragraph if self.lists.is_empty() => {
                self.flush();
                self.blank();
            }
            Tag::Strong => self.bold += 1,
            Tag::Emphasis => self.italic += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::CodeBlock(kind) => {
                self.flush();
                self.blank();
                self.code = true;
                // ```rust,ignore or ```py title=x: the first word names the language.
                self.lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split(|c: char| c == ',' || c.is_whitespace())
                        .next()
                        .unwrap_or("")
                        .to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
            }
            Tag::List(start) => {
                self.flush();
                // Only an outermost list gets air; nested lists hug their item.
                if self.lists.is_empty() {
                    self.blank();
                }
                self.lists.push(match start {
                    Some(index) => List::Ordered(index),
                    None => List::Bullet,
                });
                self.indent = self.lists.len() * 2;
            }
            Tag::Item => {
                self.flush();
                match self.lists.last_mut() {
                    Some(List::Ordered(index)) => {
                        let marker = format!("{index}. ");
                        *index += 1;
                        self.push(Ink::Dim, &marker);
                    }
                    _ => self.push(Ink::Dim, "• "),
                }
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.blank();
                self.quote += 1;
            }
            Tag::Heading { level, .. } => {
                self.flush();
                self.blank();
                self.heading = level as u8;
            }
            Tag::Link { dest_url, .. } => {
                self.link = Some((normalize_url(dest_url.as_ref()), String::new()));
            }
            Tag::Table(aligns) => {
                self.flush();
                self.blank();
                self.in_table = true;
                self.aligns = aligns;
                self.rows.clear();
            }
            Tag::TableRow => self.cells.clear(),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd, width: usize) {
        match tag {
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::CodeBlock => {
                let lang = std::mem::take(&mut self.lang);
                let code = std::mem::take(&mut self.code_text);
                self.push(Ink::Dim, if lang.is_empty() { "code" } else { &lang });
                self.flush();
                for line in highlight(&lang, &code) {
                    for (token, text) in line {
                        self.push(Ink::Syntax(token), &text);
                    }
                    self.flush();
                }
                self.code = false;
                self.blank();
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                self.indent = self.lists.len() * 2;
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            TagEnd::Item => self.flush(),
            TagEnd::BlockQuote(_) => {
                self.flush();
                // A quote never starts or ends on a bar-only row.
                while self
                    .blocks
                    .last()
                    .is_some_and(|block| !block.spans.is_empty() && block.is_blank())
                {
                    self.blocks.pop();
                }
                self.quote = self.quote.saturating_sub(1);
                self.blank();
            }
            TagEnd::Heading(level) => {
                let title: usize = self.spans.iter().map(|span| span.text.width()).sum();
                self.flush();
                self.heading = 0;
                if level as u8 == 1 {
                    let spans = self.quoted(vec![Span::plain(
                        Ink::Dim,
                        "━".repeat(title.clamp(3, width.max(3))),
                    )]);
                    self.blocks.push(Block {
                        indent: self.indent,
                        spans,
                        code: false,
                        mono: true,
                    });
                }
                // Big headings get air below; small ones hug their section.
                if (level as u8) <= 2 {
                    self.blank();
                }
            }
            TagEnd::Paragraph => self.flush(),
            TagEnd::Link => {
                if let Some((url, link_text)) = self.link.take()
                    && !url.is_empty()
                {
                    let trimmed = link_text.trim();
                    if trimmed.is_empty() {
                        self.push_with_url(Ink::Plain, &url, Some(&url));
                    } else if self.show_urls {
                        let same = trimmed == url
                            || trimmed.trim_end_matches('/') == url.trim_end_matches('/')
                            || trimmed.contains(&url);
                        if !url.starts_with('#') && !same {
                            self.push(Ink::Dim, " (");
                            self.push_with_url(Ink::Dim, &url, Some(&url));
                            self.push(Ink::Dim, ")");
                        }
                    }
                }
            }
            TagEnd::TableCell => {
                let mut raw = String::new();
                let mut links = Vec::new();
                for span in self.spans.drain(..) {
                    let start = raw.len();
                    raw.push_str(&span.text);
                    if let Some(url) = span.url {
                        links.push((start..raw.len(), url));
                    }
                }
                let trim_start = raw.len() - raw.trim_start().len();
                let text = raw.trim().to_string();
                let text_len = text.len();
                let links = links
                    .into_iter()
                    .filter_map(|(range, url)| {
                        let start = range.start.saturating_sub(trim_start).min(text_len);
                        let end = range.end.saturating_sub(trim_start).min(text_len);
                        (start < end).then_some((start..end, url))
                    })
                    .collect();
                self.cells.push(CellText { text, links });
            }
            TagEnd::TableRow | TagEnd::TableHead => {
                if !self.cells.is_empty() {
                    self.rows.push(std::mem::take(&mut self.cells));
                }
            }
            TagEnd::Table => {
                self.in_table = false;
                self.table_blocks(width);
                self.blank();
            }
            _ => {}
        }
    }

    /// Emit the buffered table: padded columns, bold header, one rule under it.
    /// Too wide for the pane: the widest column narrows (to its longest word
    /// first, past it only when nothing else gives) and cells wrap inside
    /// their column, so nothing is cut. Once a row wraps, faint rules part
    /// the rows so each one still reads as one.
    fn table_blocks(&mut self, width: usize) {
        let mut rows = std::mem::take(&mut self.rows);
        // A header with no text (`| | |`): drop it and its rule.
        let headless = rows
            .first()
            .is_some_and(|row| row.iter().all(|cell| cell.text.trim().is_empty()));
        if headless {
            rows.remove(0);
        }
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        let mut widths = vec![0; columns];
        for row in &rows {
            for (column, cell) in row.iter().enumerate() {
                widths[column] = widths[column].max(cell.text.width());
            }
        }
        let room = width.saturating_sub(self.indent + 2 * self.quote + 3 * (columns - 1));
        // A column's longest word: narrower than that, words break mid-way.
        let mut words = vec![1; columns];
        for row in &rows {
            for (column, cell) in row.iter().enumerate() {
                let longest = cell
                    .text
                    .split_whitespace()
                    .map(str::width)
                    .max()
                    .unwrap_or(0);
                words[column] = words[column].max(longest);
            }
        }
        // ponytail: shrinks one column at a time, fine for any table a chat holds.
        for floor in [Some(&words), None] {
            while widths.iter().sum::<usize>() > room {
                let widest = (0..columns)
                    .filter(|&column| {
                        let least = floor.map_or(3, |words| words[column].max(3));
                        widths[column] > least
                    })
                    .max_by_key(|&column| widths[column]);
                let Some(widest) = widest else { break };
                widths[widest] -= 1;
            }
        }
        let dim = |text: &str| Span::plain(Ink::Dim, text);
        // Each row's cells, wrapped to their column while keeping link URLs.
        let empty = CellText::default();
        let wrapped: Vec<Vec<Vec<Vec<Span>>>> = rows
            .iter()
            .enumerate()
            .map(|(row_index, row)| {
                let ink = if row_index == 0 && !headless {
                    Ink::Bold
                } else {
                    Ink::Plain
                };
                widths
                    .iter()
                    .enumerate()
                    .map(|(column, &cell_width)| {
                        wrap_cell(row.get(column).unwrap_or(&empty), cell_width, ink)
                    })
                    .collect()
            })
            .collect();
        let body = usize::from(!headless);
        let parted = wrapped
            .iter()
            .skip(body)
            .any(|cells| cells.iter().any(|lines| lines.len() > 1));
        let rule = |cross: &str| {
            widths
                .iter()
                .map(|&w| "─".repeat(w))
                .collect::<Vec<_>>()
                .join(cross)
        };
        for (index, cells) in wrapped.iter().enumerate() {
            let header = index == 0 && !headless;
            if parted && index > body {
                let spans = self.quoted(vec![dim(&rule("─┼─"))]);
                self.blocks.push(Block {
                    indent: self.indent,
                    spans,
                    code: false,
                    mono: true,
                });
            }
            let height = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
            for line in 0..height {
                let mut spans = Vec::with_capacity(columns * 2);
                for (column, &cell_width) in widths.iter().enumerate() {
                    if column > 0 {
                        spans.push(dim(" │ "));
                    }
                    let cell_spans = cells[column].get(line).map_or(&[][..], Vec::as_slice);
                    let used: usize = cell_spans.iter().map(|s| s.text.width()).sum();
                    let gap = " ".repeat(cell_width.saturating_sub(used));
                    let right = self.aligns.get(column) == Some(&Alignment::Right);
                    let ink = if header { Ink::Bold } else { Ink::Plain };
                    if right && !gap.is_empty() {
                        spans.push(Span::plain(ink, gap.clone()));
                    }
                    spans.extend(cell_spans.iter().cloned());
                    if !right && !gap.is_empty() {
                        spans.push(Span::plain(ink, gap));
                    }
                }
                let spans = self.quoted(spans);
                self.blocks.push(Block {
                    indent: self.indent,
                    spans,
                    code: false,
                    mono: true,
                });
            }
            if header {
                let spans = self.quoted(vec![dim(&rule("─┼─"))]);
                self.blocks.push(Block {
                    indent: self.indent,
                    spans,
                    code: false,
                    mono: true,
                });
            }
        }
    }

    /// Append prose text, attaching the active link URL or autolinking bare URLs.
    fn push_text(&mut self, ink: Ink, text: &str) {
        if let Some((url, label)) = self.link.as_mut() {
            let url = url.clone();
            label.push_str(text);
            self.push_with_url(ink, text, Some(&url));
            return;
        }
        let mut at = 0;
        for range in find_urls(text) {
            if range.start > at {
                self.push(ink, &text[at..range.start]);
            }
            let url = &text[range.start..range.end];
            self.push_with_url(ink, url, Some(url));
            at = range.end;
        }
        if at < text.len() {
            self.push(ink, &text[at..]);
        }
    }

    /// Append text to the current line, merging with a same-ink neighbour.
    fn push(&mut self, ink: Ink, text: &str) {
        self.push_with_url(ink, text, None);
    }

    fn push_with_url(&mut self, ink: Ink, text: &str, url: Option<&str>) {
        if text.is_empty() {
            return;
        }
        match self.spans.last_mut() {
            Some(last) if last.ink == ink && last.url.as_deref() == url => {
                last.text.push_str(text);
            }
            _ => self.spans.push(Span {
                ink,
                text: text.to_string(),
                url: url.map(String::from),
            }),
        }
    }

    /// One empty line between blocks: never leading, never two in a row.
    /// Inside a quote the blank row keeps its bars, so the quote reads as one.
    fn blank(&mut self) {
        if self.blocks.last().is_none_or(Block::is_blank) {
            return;
        }
        let spans = self.quoted(Vec::new());
        self.blocks.push(Block {
            indent: self.indent,
            spans,
            code: false,
            mono: false,
        });
    }

    fn flush(&mut self) {
        // Code rows survive empty: blank lines inside code are content.
        if self.spans.is_empty() && !self.code {
            return;
        }
        let code = self.code;
        let spans = std::mem::take(&mut self.spans);
        let spans = self.quoted(spans);
        self.blocks.push(Block {
            indent: self.indent,
            spans,
            code,
            mono: code,
        });
    }

    /// Prefix one `│ ` bar per open blockquote level.
    fn quoted(&self, spans: Vec<Span>) -> Vec<Span> {
        if self.quote == 0 {
            return spans;
        }
        let bar = Span::plain(Ink::Dim, "│ ");
        let mut out = vec![bar; self.quote];
        out.extend(spans);
        out
    }

    #[allow(dead_code)]
    fn table(&self) -> bool {
        self.in_table
    }
}

/// Source of the last fenced or indented code block in `markdown`.
pub fn last_code_block(markdown: &str) -> Option<String> {
    let mut last = None;
    let mut current: Option<String> = None;
    for event in Parser::new(markdown) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => current = Some(String::new()),
            Event::Text(text) => {
                if let Some(code) = current.as_mut() {
                    code.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => last = current.take(),
            _ => {}
        }
    }
    last.map(|code| code.trim_end_matches('\n').to_string())
}

/// Wrap a table cell to `width` cells while preserving link URLs on every piece
/// (even when a long URL wraps across multiple rows inside a narrow column).
fn wrap_cell(cell: &CellText, width: usize, ink: Ink) -> Vec<Vec<Span>> {
    fn push_span(line: &mut Vec<Span>, ink: Ink, ch_or_str: &str, url: Option<&str>) {
        match line.last_mut() {
            Some(last) if last.ink == ink && last.url.as_deref() == url => {
                last.text.push_str(ch_or_str);
            }
            _ => line.push(Span {
                ink,
                text: ch_or_str.to_string(),
                url: url.map(String::from),
            }),
        }
    }
    fn url_at(links: &[(Range<usize>, String)], byte: usize) -> Option<&str> {
        links
            .iter()
            .find(|(range, _)| range.contains(&byte))
            .map(|(_, url)| url.as_str())
    }
    fn push_range(line: &mut Vec<Span>, cell: &CellText, range: Range<usize>, ink: Ink) {
        let mut at = range.start;
        while at < range.end {
            let next = cell
                .links
                .iter()
                .filter_map(|(link_range, url)| {
                    if link_range.end <= at || link_range.start >= range.end {
                        None
                    } else {
                        Some((
                            link_range.start.max(at),
                            link_range.end.min(range.end),
                            url.as_str(),
                        ))
                    }
                })
                .min_by_key(|(s, _, _)| *s);
            let Some((s, e, url)) = next else {
                push_span(line, ink, &cell.text[at..range.end], None);
                break;
            };
            if s > at {
                push_span(line, ink, &cell.text[at..s], None);
            }
            push_span(line, ink, &cell.text[s..e], Some(url));
            at = e;
        }
    }
    let width = width.max(1);
    let mut lines: Vec<Vec<Span>> = Vec::new();
    let mut line: Vec<Span> = Vec::new();
    let mut used = 0usize;
    let mut pos = 0usize;
    let text = cell.text.as_str();
    while pos < text.len() {
        let rest = &text[pos..];
        let ws = rest
            .char_indices()
            .take_while(|(_, ch)| ch.is_whitespace())
            .last()
            .map_or(0, |(i, ch)| i + ch.len_utf8());
        pos += ws;
        if pos >= text.len() {
            break;
        }
        let word_start = pos;
        let word_len = text[word_start..]
            .char_indices()
            .take_while(|(_, ch)| !ch.is_whitespace())
            .last()
            .map_or(0, |(i, ch)| i + ch.len_utf8());
        let word_end = word_start + word_len;
        pos = word_end;
        let word = &text[word_start..word_end];
        let word_width = word.width();
        let gap = usize::from(!line.is_empty());
        if used + gap + word_width <= width {
            if gap > 0 {
                push_span(&mut line, ink, " ", None);
                used += 1;
            }
            push_range(&mut line, cell, word_start..word_end, ink);
            used += word_width;
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        // Too long for a line of its own: break inside the word while keeping links.
        for (off, ch) in word.char_indices() {
            let cw = ch.width().unwrap_or(0);
            if used + cw > width && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            let url = url_at(&cell.links, word_start + off);
            push_span(&mut line, ink, s, url);
            used += cw;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    #[test]
    fn paragraphs_get_a_blank_row_between_them() {
        let blocks = super::render("One.\n\n**Two** (x)\nmore.\n\nThree.", 40);
        let texts: Vec<String> = blocks
            .iter()
            .map(|b| b.spans.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(texts, ["One.", "", "Two (x) more.", "", "Three."]);
    }

    #[test]
    fn a_table_with_an_empty_header_drops_it_and_its_rule() {
        let blocks = super::render("| | |\n|---|---|\n| a | b |", 40);
        let texts: Vec<String> = blocks
            .iter()
            .map(|b| b.spans.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(texts, ["a │ b"]);
    }

    #[test]
    fn nested_lists_have_no_gaps() {
        let lines: Vec<String> =
            super::render("- one\n- two\n  - a\n    - deep\n- three\n\nafter\n", 80)
                .into_iter()
                .map(|block| block.spans.into_iter().map(|span| span.text).collect())
                .collect();
        assert_eq!(
            lines,
            ["• one", "• two", "• a", "• deep", "• three", "", "after"]
        );
    }

    #[test]
    fn code_block_rows() {
        let blocks = super::render("```rust\nfn a() {}\n\nlet b = 1;\n```\n", 80);
        let code: Vec<String> = blocks
            .iter()
            .filter(|block| block.code)
            .map(|block| block.spans.iter().map(|span| span.text.as_str()).collect())
            .collect();
        assert_eq!(
            code,
            ["rust", "fn a() {}", "", "let b = 1;"],
            "label, lines, no phantom row"
        );
        assert_eq!(
            super::last_code_block("x\n```\none\n```\n```py\ntwo\n```").as_deref(),
            Some("two")
        );
    }

    #[test]
    fn a_narrow_table_wraps_its_cells_and_keeps_every_word() {
        let source = "| Key | What it does |\n|---|---|\n| ctrl+o | shows or folds the reasoning and every tool call |\n| f1 | help |\n";
        let lines: Vec<String> = super::render(source, 30)
            .into_iter()
            .filter(|block| !block.spans.is_empty())
            .map(|block| block.spans.into_iter().map(|span| span.text).collect())
            .collect();
        for line in &lines {
            assert!(line.width() <= 30, "{line:?} in {lines:#?}");
            assert!(!line.contains('…'), "nothing cut: {lines:#?}");
        }
        let all = lines.join(" ");
        for word in ["reasoning", "every", "tool", "call", "help", "ctrl+o"] {
            assert!(all.contains(word), "{word} kept: {lines:#?}");
        }
        // Rows wrap, so a faint rule parts them: header rule plus one.
        let rules = lines.iter().filter(|line| line.contains('┼')).count();
        assert_eq!(rules, 2, "{lines:#?}");
        // Words stay whole: the key column never breaks "ctrl+o".
        assert!(
            lines.iter().any(|line| line.starts_with("ctrl+o")),
            "{lines:#?}"
        );
    }

    #[test]
    fn wrap_breaks_between_words_then_inside_long_ones() {
        let wrap = |text: &str, width: usize| -> Vec<String> {
            let cell = super::CellText {
                text: text.to_string(),
                links: Vec::new(),
            };
            super::wrap_cell(&cell, width, super::Ink::Plain)
                .into_iter()
                .map(|line| line.into_iter().map(|s| s.text).collect())
                .collect()
        };
        assert_eq!(wrap("a bc def", 4), ["a bc", "def"]);
        assert_eq!(wrap("abcdefgh", 3), ["abc", "def", "gh"]);
        assert_eq!(wrap("", 3), [""]);
    }

    #[test]
    fn table_columns_align() {
        let lines: Vec<String> = super::render(
            "| ID | Name |\n|---:|---|\n| 1 | Alice |\n| 10 | Bo |\n",
            80,
        )
        .into_iter()
        .filter(|block| !block.spans.is_empty())
        .map(|block| block.spans.into_iter().map(|span| span.text).collect())
        .collect();
        assert_eq!(
            lines,
            ["ID │ Name ", "───┼──────", " 1 │ Alice", "10 │ Bo   "]
        );
    }

    use super::*;

    fn text(blocks: &[Block]) -> Vec<String> {
        blocks
            .iter()
            .map(|block| {
                block
                    .spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn structure_survives_markdown() {
        let source = r#"# Title

Some **bold**, *italic*, ~~gone~~ and `code`.

1. first
2. second
   - nested

> quoted line

| a | b |
|---|---|
| 1 | 2 |

```rust
let x = 1;
```

[link](https://example.com)
"#;
        let blocks = markdown(source);
        let lines = text(&blocks);
        assert!(
            lines.iter().any(|line| line == "Title"),
            "heading text is clean"
        );
        assert!(
            blocks
                .iter()
                .any(|block| block.spans.iter().any(|span| span.ink == Ink::Heading(1)))
        );
        assert!(lines.iter().any(|line| line.contains("1. ")));
        assert!(
            lines.iter().any(|line| line == "• nested"),
            "nested bullet keeps its marker"
        );
        assert!(lines.iter().any(|line| line.contains("│ quoted line")));
        assert!(lines.iter().any(|line| line.contains("a │ b")));
        assert!(lines.iter().any(|line| line == "let x = 1;"));
        assert!(
            lines
                .iter()
                .all(|line| !line.contains("(https://example.com)"))
        );
        assert!(blocks.iter().flat_map(|b| &b.spans).any(|span| {
            span.text == "link" && span.url.as_deref() == Some("https://example.com")
        }));
        assert!(
            text(&super::render_with_urls(source, 48, true))
                .iter()
                .any(|line| line.contains("(https://example.com)"))
        );
        let nested = blocks
            .iter()
            .find(|block| {
                block
                    .spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
                    .contains("nested")
            })
            .expect("nested bullet");
        assert_eq!(nested.indent, 4);
    }

    #[test]
    fn autolinks_and_matching_markdown_links_do_not_duplicate() {
        for source in [
            "See [https://example.com/a](https://example.com/a) now",
            "See <https://example.com/a> now",
            "See https://example.com/a now",
        ] {
            let blocks = super::render(source, 80);
            let joined: String = blocks[0].spans.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(joined, "See https://example.com/a now", "source={source}");
            let linked: Vec<_> = blocks[0]
                .spans
                .iter()
                .filter(|s| s.url.as_deref() == Some("https://example.com/a"))
                .collect();
            assert_eq!(linked.len(), 1, "source={source}");
            assert_eq!(linked[0].text, "https://example.com/a");
        }
    }

    #[test]
    fn bare_urls_keep_balanced_parens_and_trim_punctuation() {
        let text = "Wiki https://en.wikipedia.org/wiki/Rust_(programming_language). Also (https://example.com/a?b=1&c=2), and file:///tmp/a.rs!";
        let urls: Vec<&str> = super::find_urls(text)
            .into_iter()
            .map(|r| &text[r])
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                "https://example.com/a?b=1&c=2",
                "file:///tmp/a.rs",
            ]
        );
    }

    #[test]
    fn markdown_link_hides_url_by_default_and_shows_when_requested() {
        let hidden = super::render("Read [docs](https://example.com/docs).", 80);
        let hidden_spans: Vec<(&str, Option<&str>)> = hidden[0]
            .spans
            .iter()
            .map(|s| (s.text.as_str(), s.url.as_deref()))
            .collect();
        assert_eq!(
            hidden_spans,
            vec![
                ("Read ", None),
                ("docs", Some("https://example.com/docs")),
                (".", None),
            ]
        );

        let shown = super::render_with_urls("Read [docs](https://example.com/docs).", 80, true);
        let shown_spans: Vec<(&str, Option<&str>)> = shown[0]
            .spans
            .iter()
            .map(|s| (s.text.as_str(), s.url.as_deref()))
            .collect();
        assert_eq!(
            shown_spans,
            vec![
                ("Read ", None),
                ("docs", Some("https://example.com/docs")),
                (" (", None),
                ("https://example.com/docs", Some("https://example.com/docs")),
                (")", None),
                (".", None),
            ]
        );
    }

    #[test]
    fn linebroken_markdown_link_keeps_url_across_break() {
        let blocks = super::render("[docs\npage](https://example.com/very/long/path)", 80);
        let joined: String = blocks[0].spans.iter().map(|s| s.text.as_str()).collect();
        assert!(joined.contains("docs page"), "got: {joined}");
        assert!(
            blocks[0]
                .spans
                .iter()
                .filter(|s| s.text.contains("docs") || s.text.contains("page"))
                .all(|s| s.url.as_deref() == Some("https://example.com/very/long/path")),
            "spans: {:?}",
            blocks[0].spans
        );
    }

    #[test]
    fn table_cell_wrapped_url_keeps_url_on_every_fragment() {
        let url = "https://example.com/a/very/long/path/that/wraps";
        let md = format!("| col | val |\n|---|---|\n| x | {url} |");
        let blocks = super::render(&md, 30);
        let pieces: Vec<&str> = blocks
            .iter()
            .flat_map(|b| &b.spans)
            .filter(|s| s.url.as_deref() == Some(url))
            .map(|s| s.text.as_str())
            .collect();
        assert!(pieces.len() >= 2, "expected wrapped pieces, got {pieces:?}");
        assert_eq!(pieces.concat(), url);
    }
}
