//! Popups as data. A [`Popup`] is a titled stack of grid rows; each client
//! owns only the machinery (overlay, border, focus, hover) and paints the rows
//! with its normal row painter. Every popup's look and behaviour lives here.

use unicode_width::UnicodeWidthStr;

use crate::NIGHT;
use crate::layout::{ACCENT, Bar, DIM, Paint, Row, TEXT, clip, run};

#[derive(Clone, Debug)]
pub struct Popup {
    /// How open it is, 0..1 (more while it overshoots): clients mix the
    /// border and title in by it.
    pub open: f64,
    pub title: String,
    /// Inner width in cells; every row is exactly this wide.
    pub width: usize,
    pub rows: Vec<Row>,
    /// Per row: the item a click on it picks (`Chat::pick`), if any.
    pub items: Vec<Option<usize>>,
    /// Text caret (row, col), e.g. in a filter field.
    pub caret: Option<(usize, usize)>,
    /// Scrollbar beside the item rows when not all items fit, in the popup's
    /// own row/column coordinates. Its column is just past the rows: the
    /// box's edge (the border in a terminal, the padding in the window), so
    /// it takes no room from the content.
    pub bar: Option<Bar>,
    /// Item rows in view (the rows after the first, which is the filter).
    /// A pixel client clips them to this many and draws them `shift` rows
    /// higher, mid-scroll; then there is one row more than `window`.
    pub window: usize,
    pub shift: f32,
    /// For pixel clients, the same content as data: the text field (text,
    /// placeholder), and per row the item's (name, hint), so a window can
    /// draw a real field and proportional names with flush-right hints.
    pub field: Option<(String, String)>,
    pub labels: Vec<Option<(String, String)>>,
    /// Row of the highlighted item.
    pub selected: Option<usize>,
    /// Column names over the hints (the model list), aligned like them.
    pub header: Option<String>,
}

/// Blank columns after every item row, mirroring the two-cell lead on the
/// left; they also keep a wide last glyph (▣) off the very edge.
const GUTTER: usize = 2;

/// `text` as one row: the characters a terminal would act on (a newline a
/// plugin's text left in, a tab) become spaces. Without this the width the
/// clipping counted and the width the row measures disagree, and the box
/// comes out a cell per break too wide.
fn one_row(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(char::is_control) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(
        text.chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect(),
    )
}

/// `text` clipped (with `…`) and padded to exactly `width` cells in one paint.
fn cell(text: &str, width: usize, paint: Paint) -> Row {
    let text = one_row(text);
    let text = if text.width() > width && width > 1 {
        format!("{}…", clip(&text, width - 1))
    } else {
        clip(&text, width)
    };
    let pad = width.saturating_sub(text.width());
    vec![run(text, paint), run(" ".repeat(pad), paint)]
}

/// One text field (renaming): `placeholder` dim while it is empty.
pub fn field(title: String, text: &str, placeholder: &str, width: usize) -> Popup {
    let width = width.max(12);
    let mut row = vec![run("❯ ", ACCENT)];
    if text.is_empty() {
        row.extend(cell(placeholder, width - 2, DIM));
    } else {
        row.extend(cell(text, width - 2, TEXT));
    }
    Popup {
        open: 1.0,
        title,
        width,
        rows: vec![row],
        items: vec![None],
        caret: Some((0, (2 + text.width()).min(width - 1))),
        bar: None,
        window: 0,
        shift: 0.0,
        field: Some((text.to_string(), placeholder.to_string())),
        labels: vec![None],
        selected: None,
        header: None,
    }
}

/// A job's log: a line saying how it is doing, then its output, the newest
/// at the bottom, the view `scroll` rows up from there (0 follows it as the
/// job prints). Past `window` lines a bar appears in the box's edge.
pub fn log(
    title: String,
    status: String,
    lines: &[(String, Paint)],
    width: usize,
    window: usize,
    scroll: usize,
) -> Popup {
    let width = width.max(20);
    let total = lines.len();
    let window = window.clamp(1, total.max(1));
    let scroll = scroll.min(total.saturating_sub(window));
    let top = total.saturating_sub(window + scroll);
    let mut rows = vec![cell(&status, width, DIM)];
    // Window clients draw the labels (a name and a hint), not the rows.
    let mut labels = vec![None];
    for (line, paint) in &lines[top..(top + window).min(total)] {
        rows.push(cell(line, width, *paint));
        labels.push(Some((line.clone(), String::new())));
    }
    let bar = crate::layout::bar(width, 1, window, total, top)
        .map(|bar| bar.with(crate::layout::LIST_BAR));
    Popup {
        open: 1.0,
        title,
        width,
        items: vec![None; rows.len()],
        caret: None,
        bar,
        window,
        shift: 0.0,
        field: None,
        labels,
        selected: None,
        header: None,
        rows,
    }
}

/// A terminal job's screen: the status line, then the grid exactly as
/// the program painted it. No window or bar: the screen is the window.
pub fn term(title: String, status: String, screen: &[Row], width: usize) -> Popup {
    let width = width.max(20);
    let mut rows = vec![cell(&status, width, DIM)];
    let mut labels = vec![None];
    for row in screen {
        labels.push(Some((
            row.iter().map(|run| run.text.as_str()).collect::<String>(),
            String::new(),
        )));
        rows.push(row.clone());
    }
    let window = screen.len();
    Popup {
        open: 1.0,
        title,
        width,
        items: vec![None; rows.len()],
        caret: None,
        bar: None,
        window,
        shift: 0.0,
        field: None,
        labels,
        selected: None,
        header: None,
        rows,
    }
}

/// Filter field on top, then the visible window of matches.
/// `items`: (match index, label, selected); `total` matches in all, the
/// first shown being match `top` (for the scrollbar).
pub fn picker(
    title: String,
    query: &str,
    items: &[(usize, String, bool)],
    width: usize,
    total: usize,
    top: usize,
) -> Popup {
    let width = width.max(12);
    let mut rows = Vec::with_capacity(items.len() + 2);
    let mut targets = Vec::with_capacity(items.len() + 2);
    let mut labels = Vec::with_capacity(items.len() + 2);
    let mut chosen = None;

    let mut field = vec![run("❯ ", ACCENT)];
    if query.is_empty() {
        field.extend(cell("type to search", width - 2, DIM));
    } else {
        field.extend(cell(query, width - 2, TEXT));
    }
    rows.push(field);
    targets.push(None);
    labels.push(None);
    let caret = Some((0, (2 + query.width()).min(width - 1)));

    if items.is_empty() {
        rows.push(cell("no match · esc closes", width, DIM));
        targets.push(None);
        labels.push(Some(("No match".to_string(), "esc closes".to_string())));
    }
    // More matches than rows: a scrollbar in the box's edge, past the rows.
    let bar = crate::layout::bar(width, 1, items.len(), total, top);
    let inner = width - GUTTER;
    for (index, label, selected) in items {
        // `name\thint`: the hint (a key, "current", a model's columns) sits
        // flush right and keeps its full width; the name gives way, with …
        let (name, full_hint) = label.split_once('\t').unwrap_or((label, ""));
        let hint = clip(full_hint, inner.saturating_sub(16).max(4));
        // Lead "▌ ", the name, then (only with a hint) two cells and the hint.
        let gap = if hint.is_empty() { 0 } else { 2 };
        let room = inner.saturating_sub(2 + gap + hint.width());
        let (lead, band, name_paint, hint_paint) = if *selected {
            // The card is the surface; the picked row is the accent's wash
            // over it, the same band a text selection gets.
            let band = TEXT.on(NIGHT.select);
            (
                run("▌ ", ACCENT.on(NIGHT.select)),
                band,
                band.bold(),
                // On the band, secondary text is full text colour: dim would
                // drop below 4.5:1 there.
                TEXT.on(NIGHT.select),
            )
        } else {
            (run("  ", DIM), TEXT, TEXT, Paint::fg(NIGHT.muted))
        };
        let mut row = vec![lead];
        row.extend(cell(name, room, name_paint));
        if gap > 0 {
            row.push(run("  ", band));
            row.push(run(hint, hint_paint));
        }
        row.push(run(" ".repeat(GUTTER), TEXT));
        if *selected {
            chosen = Some(rows.len());
        }
        rows.push(row);
        targets.push(Some(*index));
        labels.push(Some((name.to_string(), full_hint.to_string())));
    }
    let window = rows.len() - 1;
    Popup {
        open: 1.0,
        title,
        width,
        rows,
        items: targets,
        caret,
        bar,
        window,
        shift: 0.0,
        field: Some((query.to_string(), "Type to search".to_string())),
        labels,
        selected: chosen,
        header: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::width;

    #[test]
    fn picker_rows_are_exact_and_clickable() {
        let items = vec![
            (0, "short".into(), false),
            (1, "a very long session name indeed".into(), true),
        ];
        let popup = picker("sessions 2/2".into(), "se", &items, 20, 2, 0);
        assert!(popup.rows.iter().all(|row| width(row) == 20));
        let hinted = picker(
            "c".into(),
            "",
            &[(0, "New session\tctrl+n".into(), false)],
            30,
            1,
            0,
        );
        let text: String = hinted.rows[1].iter().map(|run| run.text.as_str()).collect();
        assert!(
            text.starts_with("  New session") && text.trim_end().ends_with("ctrl+n"),
            "{text:?}"
        );
        assert_eq!(width(&hinted.rows[1]), 30);
        assert_eq!(popup.items, [None, Some(0), Some(1)]);
        assert_eq!(popup.caret, Some((0, 4)));
        let empty = picker("sessions 0/2".into(), "zz", &[], 20, 0, 0);
        assert_eq!(empty.items, [None, None]);
        assert!(hinted.bar.is_none(), "everything fits: no scrollbar");
        assert_eq!(
            text.len() - text.trim_end().len(),
            2,
            "two cells of air, like the lead"
        );
    }

    #[test]
    fn long_names_give_way_hints_stay_whole_and_a_bar_appears_when_needed() {
        let label = "DeepSeek V4 Flash Vision Experimental Preview\tdeepseek  1M  $0.15/$0.60  ✻ ▣"
            .to_string();
        let items: Vec<_> = (0..3).map(|i| (i, label.clone(), i == 1)).collect();
        let popup = picker("models".into(), "", &items, 60, 9, 6);
        for row in &popup.rows {
            assert_eq!(width(row), 60, "exact width");
        }
        let text: String = popup.rows[1].iter().map(|run| run.text.as_str()).collect();
        assert!(
            text.contains('…'),
            "name clipped with an ellipsis: {text:?}"
        );
        assert!(
            text.trim_end().ends_with("✻ ▣"),
            "the marks survive: {text:?}"
        );
        let bar = popup.bar.expect("9 matches, 3 shown");
        assert_eq!(
            (bar.col, bar.rows.clone()),
            (60, 1..4),
            "in the edge, past the rows"
        );
        assert_eq!(
            bar.thumb.end, bar.rows.end,
            "last page: thumb at the bottom"
        );
    }

    /// A card's line can hold a newline (a goal written over several): the
    /// row is still one line, exactly as wide as the popup.
    #[test]
    fn a_row_with_a_break_in_it_is_still_one_row() {
        let long = "The game reaches the open world after the prologue and shows a\nrecognizable lit scene";
        let popup = log(
            "goal".into(),
            "esc closes".into(),
            &[(long.into(), Paint::fg(NIGHT.code))],
            20,
            4,
            0,
        );
        for row in &popup.rows {
            let text: String = row.iter().map(|run| run.text.as_str()).collect();
            assert!(!text.contains('\n'), "one row, no break: {text:?}");
            assert_eq!(width(row), 20, "exact width: {text:?}");
        }
    }
}
