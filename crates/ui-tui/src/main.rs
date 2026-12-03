//! Terminal client: translates crossterm keys into `shroom_ui::chat::Key` and
//! prints the rows `Chat::frame` lays out. All behaviour lives in shroom-ui,
//! shared with the gpui client.

mod fx;
mod kitty;

use std::io::Write;
use std::time::Duration;

use clap::Parser;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::supports_keyboard_enhancement;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use shroom_ui::NIGHT;
use shroom_ui::chat::{Chat, Key, Mods, Outcome};
use shroom_ui::layout::{Paint, Row};
use shroom_ui::popup::Popup;
use shroom_ui::update;

const fn rgb(color: u32) -> Color {
    Color::Rgb((color >> 16) as u8, (color >> 8) as u8, color as u8)
}

fn style(paint: Paint) -> Style {
    let mut style = Style::new().fg(rgb(paint.fg));
    if let Some(bg) = paint.bg {
        style = style.bg(rgb(bg));
    }
    for (on, modifier) in [
        (paint.bold, Modifier::BOLD),
        (paint.italic, Modifier::ITALIC),
        (paint.underline, Modifier::UNDERLINED),
        (paint.strike, Modifier::CROSSED_OUT),
    ] {
        if on {
            style = style.add_modifier(modifier);
        }
    }
    style
}

fn line(row: Row) -> Line<'static> {
    Line::from(
        row.into_iter()
            .map(|run| Span::styled(run.text, style(run.paint)))
            .collect::<Vec<_>>(),
    )
}

fn key(code: KeyCode) -> Option<Key> {
    Some(match code {
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Tab | KeyCode::BackTab => Key::Tab,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Esc => Key::Esc,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::F(n) => Key::F(n),
        _ => return None,
    })
}

/// The characters of a burst of keys, when it is nothing but plain presses.
fn burst_text(events: &[Event]) -> Option<String> {
    let mut text = String::new();
    for (at, event) in events.iter().enumerate() {
        let Event::Key(press) = event else {
            return None;
        };
        if press.kind != KeyEventKind::Press {
            return None;
        }
        match press.code {
            // A split left the escape on its own: it is the reply's prefix.
            KeyCode::Esc if at == 0 => {}
            KeyCode::Char(c) => text.push(c),
            _ => return None,
        }
    }
    Some(text)
}

/// A terminal's answer to a device-attributes query, as crossterm hands it
/// on: it cannot parse `ESC [ > … c`, so the prefix is dropped and the rest
/// arrives as key presses (`1;10;0c`). A reply is one burst and carries no
/// spaces, which no run of typing does.
fn stray_reply(events: &[Event]) -> bool {
    let Some(text) = burst_text(events) else {
        return false;
    };
    // `[>1;10;0c`, `?62;22c`: markers, numbers, and the `c` that ends it.
    // Several answers can share a burst.
    let body = text.trim_start_matches(['[', '?', '>']);
    body.len() >= 4
        && body.ends_with('c')
        && body.contains(';')
        && body.bytes().any(|b| b.is_ascii_digit())
        && body
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b';' || b == b':' || b == b'c')
}

/// A reply cut short: markers and numbers so far, no final byte yet. Held
/// briefly, so a reply that arrives in pieces is dropped whole.
fn reply_prefix(events: &[Event]) -> bool {
    let Some(text) = burst_text(events) else {
        return false;
    };
    let body = text.trim_start_matches(['[', '?', '>']);
    !body.is_empty()
        && body.len() <= 32
        && body.bytes().any(|b| b.is_ascii_digit())
        && body
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b';' || b == b':')
}

fn mods(modifiers: KeyModifiers) -> Mods {
    Mods {
        ctrl: modifiers.contains(KeyModifiers::CONTROL),
        shift: modifiers.contains(KeyModifiers::SHIFT),
        alt: modifiers.contains(KeyModifiers::ALT),
    }
}

enum Clip {
    Image(Vec<u8>),
    Text(String),
}

/// The system clipboard: its image when it has one, else its text.
fn clipboard() -> Option<Clip> {
    if let Some(bytes) = clipboard_image() {
        return Some(Clip::Image(bytes));
    }
    let tries: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--no-newline"]),
        ("xclip", &["-selection", "clipboard", "-o"]),
    ];
    tries.iter().find_map(|(program, args)| {
        let out = std::process::Command::new(program)
            .args(*args)
            .output()
            .ok()?;
        (out.status.success() && !out.stdout.is_empty())
            .then(|| Clip::Text(String::from_utf8_lossy(&out.stdout).into_owned()))
    })
}

/// An image on the system clipboard (Wayland, else X11), if there is one.
fn clipboard_image() -> Option<Vec<u8>> {
    let tries: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--no-newline", "--type", "image/png"]),
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-o"],
        ),
    ];
    for (program, args) in tries {
        // Only ask when the clipboard says it has an image.
        let types = match program {
            "wl-paste" => std::process::Command::new("wl-paste")
                .arg("--list-types")
                .output(),
            _ => std::process::Command::new("xclip")
                .args(["-selection", "clipboard", "-t", "TARGETS", "-o"])
                .output(),
        };
        let Ok(types) = types else { continue };
        if !String::from_utf8_lossy(&types.stdout).contains("image/png") {
            continue;
        }
        if let Ok(out) = std::process::Command::new(program).args(args).output()
            && out.status.success()
            && !out.stdout.is_empty()
        {
            return Some(out.stdout);
        }
    }
    None
}

/// OSC 52: the terminal puts it on the system clipboard (works over SSH; tmux
/// needs `set -g set-clipboard on`).
fn copy(text: &str) -> std::io::Result<()> {
    use base64::Engine;
    let payload = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    write!(out, "\x1b]52;c;{payload}\x07")?;
    out.flush()
}

fn main() -> std::io::Result<()> {
    // --help and --version are clap's, and exit before anything else runs.
    let args = shroom_ui::cli::Args::parse();
    let mut chat = Chat::open();
    if let Some(resume) = args.resume() {
        chat = match resume {
            shroom_ui::cli::Resume::Last => chat.resumed(),
            shroom_ui::cli::Resume::Session(id) => chat.session(id),
        };
    }
    // A terminal redraws cells, not pixels: scrolling is a step, not a glide.
    let mut chat = chat
        .with_mouse()
        .with_snap_scroll()
        .with_popup_fx()
        .with_startup_prompt();
    let mut terminal = ratatui::init();
    let mut out = std::io::stdout();
    // Mouse reporting: hover and clicks on rows that do something, the wheel
    // on what is under it. Selecting text is the chat's own (drag, ctrl+c
    // copies); shift+drag is the terminal's.
    let _ = execute!(out, EnableMouseCapture);
    // Pastes arrive as one event instead of a burst of keys (and Enter in a
    // pasted text no longer sends the prompt).
    let _ = execute!(out, EnableBracketedPaste);
    // kitty protocol: shift+enter, ctrl+backspace, ctrl+shift+z become distinct.
    let enhanced = supports_keyboard_enhancement().unwrap_or(false)
        && execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok();
    let quiet = run(&mut terminal, &mut chat);
    if enhanced {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, DisableBracketedPaste, DisableMouseCapture);
    ratatui::restore();
    match quiet? {
        Exit::Quit => Ok(()),
        // The new binary takes the terminal over, on the same session.
        Exit::Restart(binary) => {
            let session = chat.session_id();
            chat.flush();
            restart(&binary, session);
            Ok(())
        }
    }
}

/// Set for a binary that replaces this one, so it fades its screen in.
const ARRIVED: &str = "SHROOM_RESTARTED";

/// Why the loop ended.
enum Exit {
    /// The user quit.
    Quit,
    /// A new binary replaced this one on disk: start it.
    Restart(std::path::PathBuf),
}

/// Hands the terminal to `binary` on `session`. Only a failure to start it
/// comes back: the session is on disk, so nothing is lost.
fn restart(binary: &std::path::Path, session: Option<u64>) {
    use std::os::unix::process::CommandExt;
    let ours: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let args = match session {
        Some(id) => update::restart_args(&ours, id),
        None => ours,
    };
    let _ = std::io::stdout().flush();
    let err = std::process::Command::new(binary)
        .args(&args)
        .env(ARRIVED, "1")
        .exec();
    eprintln!("shroom: cannot start {}: {err}", binary.display());
}

/// What a client does with an outcome: quit, copy, open, or nothing at all.
fn apply(outcome: Outcome, chat: &mut Chat) -> Option<Exit> {
    match outcome {
        Outcome::Quit => return Some(Exit::Quit),
        Outcome::Copy(text) => {
            if let Err(err) = copy(&text) {
                chat.notice(format!("copy failed: {err}"));
            }
        }
        Outcome::Open(path) => {
            let _ = std::process::Command::new("xdg-open")
                .arg(&path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        Outcome::Redraw => {}
    }
    None
}

/// Presses in a row, at the same cell: a terminal reports each press on its
/// own, so clicking twice is what makes a double click.
#[derive(Default)]
struct Clicks {
    last: Option<(std::time::Instant, (u16, u16), usize)>,
}

impl Clicks {
    fn pressed(&mut self, column: u16, row: u16) -> usize {
        let now = std::time::Instant::now();
        let count = match self.last {
            Some((then, at, count))
                if at == (column, row)
                    && count < 3
                    && now.duration_since(then) < Duration::from_millis(400) =>
            {
                count + 1
            }
            _ => 1,
        };
        self.last = Some((now, (column, row), count));
        count
    }
}

/// A pointer event: hover, press, drag, release or wheel. Returns whether the
/// screen has to be drawn again.
fn pointer(
    chat: &mut Chat,
    event: &MouseEvent,
    clicks: &mut Clicks,
    exit: &mut Option<Exit>,
) -> bool {
    let (row, col) = (event.row as usize, event.column as usize);
    match event.kind {
        MouseEventKind::Moved => chat.hover_row(row, col),
        MouseEventKind::Down(MouseButton::Left) => {
            let count = clicks.pressed(event.column, event.row);
            *exit = apply(chat.click(row, col, count, mods(event.modifiers)), chat);
            true
        }
        MouseEventKind::Drag(MouseButton::Left) => chat.drag(row, col),
        MouseEventKind::Up(MouseButton::Left) => {
            // The selection stays picked (ctrl+c copies it); the row the
            // pointer went down on may have moved, so let go of the hover.
            let _ = chat.release();
            chat.unhover();
            true
        }
        MouseEventKind::ScrollUp => {
            chat.wheel(3.0);
            true
        }
        MouseEventKind::ScrollDown => {
            chat.wheel(-3.0);
            true
        }
        _ => false,
    }
}

fn run(terminal: &mut ratatui::DefaultTerminal, chat: &mut Chat) -> std::io::Result<Exit> {
    let mut dirty = true;
    // The file we were started from, for a binary that replaces this one.
    let mut update = update::Watch::new();
    let mut told = false;
    let mut clicks = Clicks::default();
    let mut exit: Option<Exit> = None;
    // Keys that may be the start of a terminal reply, kept for a moment so the
    // rest of the reply can be dropped with them (see `stray_reply`).
    let mut held: Vec<Event> = Vec::new();
    // Real pictures over the half-block previews, where the terminal can.
    let mut pictures = kitty::supported().then(kitty::Kitty::default);
    let mut effects = fx::Effects::new(shroom_ui::motion::reduced_from_env());
    // Started by a binary that replaced its predecessor: come in the way it
    // went out.
    if std::env::var_os(ARRIVED).is_some() {
        // SAFETY: still single-threaded here; nothing else reads the
        // environment yet.
        unsafe { std::env::remove_var(ARRIVED) };
        effects.arrive();
    }
    // Restarting: the screen dissolves out first.
    let mut leaving: Option<(std::time::Instant, std::path::PathBuf)> = None;
    let result = (|| loop {
        // A new binary on disk: take it up as soon as nothing would be lost.
        if let Some((since, binary)) = &leaving
            && (!effects.running() || since.elapsed() > Duration::from_millis(600))
        {
            return Ok(Exit::Restart(binary.clone()));
        }
        if leaving.is_none()
            && let Some(binary) = update.as_mut().and_then(update::Watch::updated)
        {
            if chat.settled() {
                effects.leave();
                leaving = Some((std::time::Instant::now(), binary));
                continue;
            }
            if !told {
                told = true;
                chat.notice("update ready · restarts when idle");
            }
        }
        // Idle: no layout, no draw. Generating: animate every tick.
        if dirty || chat.animating() || effects.running() {
            let mut shown = Vec::new();
            terminal.draw(|frame| {
                let area = frame.area();
                let screen = chat.frame(area.width as usize, area.height as usize);
                shown = screen.pictures.clone();
                let busy = screen.busy.map(|row| row as u16);
                let lines: Vec<Line> = screen.rows.into_iter().map(line).collect();
                frame.render_widget(Paragraph::new(lines), area);
                for bar in &screen.bars {
                    draw_bar(frame.buffer_mut(), area, bar);
                }
                if let Some(widget) = screen.widget {
                    draw_widget(frame, area, widget);
                }
                let popup = screen.popup.map(|popup| draw_popup(frame, area, popup));
                let now = std::time::Instant::now();
                effects.after(frame.buffer_mut(), area, popup, busy, now);
            })?;
            if let Some(kitty) = pictures.as_mut() {
                // A popup covers the transcript: pictures would draw over it,
                // and so would a restart's dissolve.
                let hidden = effects.covering() || leaving.is_some();
                let visible: &[shroom_ui::chat::Shown] = if hidden { &[] } else { &shown };
                let cell = crossterm::terminal::window_size()
                    .ok()
                    .filter(|size| size.columns > 0 && size.rows > 0 && size.height > 0)
                    .map_or((8, 16), |size| {
                        (
                            u32::from(size.width / size.columns),
                            u32::from(size.height / size.rows),
                        )
                    });
                kitty.draw(visible, (0, 0), cell, &mut std::io::stdout())?;
            }
            dirty = false;
        }

        // One display frame while something moves, a slow tick otherwise; a
        // held reply waits only for the rest of itself.
        let mut batch = std::mem::take(&mut held);
        let wait = if !batch.is_empty() {
            Duration::from_millis(20)
        } else if leaving.is_some() || effects.running() {
            shroom_ui::motion::FAST
        } else if dirty || chat.animating() {
            chat.frame_interval()
        } else {
            Duration::from_millis(50)
        };
        let fresh = event::poll(wait)?;
        if fresh {
            // A terminal's answer to a query comes in one burst; typing never
            // does. Read the burst whole so a stray reply can be told apart.
            batch.push(event::read()?);
            while batch.len() < 256 && event::poll(Duration::ZERO)? {
                batch.push(event::read()?);
            }
            if stray_reply(&batch) {
                continue;
            }
            if reply_prefix(&batch) {
                held = batch;
                continue;
            }
        }
        // The pointer is not part of a terminal's reply: take mouse events
        // out before the burst is judged as one, and act on them first.
        let mut keys = Vec::with_capacity(batch.len());
        for ev in batch {
            match ev {
                Event::Mouse(mouse) => {
                    if pointer(chat, &mouse, &mut clicks, &mut exit) {
                        dirty = true;
                    }
                }
                other => keys.push(other),
            }
        }
        if let Some(exit) = exit.take() {
            return Ok(exit);
        }
        'events: for ev in keys {
            match ev {
                Event::Key(press) if press.kind == KeyEventKind::Press => {
                    let Some(key) = key(press.code) else {
                        continue 'events;
                    };
                    let mut flags = mods(press.modifiers);
                    // Terminals don't pass clipboard images on; ask the system
                    // clipboard. Text in it still arrives as a normal paste.
                    if flags.ctrl && key == Key::Char('v') {
                        match clipboard() {
                            Some(Clip::Image(bytes)) => chat.attach_image(bytes, "clipboard"),
                            Some(Clip::Text(text)) => chat.paste(&text),
                            None => chat.notice("the clipboard is empty"),
                        }
                        dirty = true;
                        continue 'events;
                    }
                    // Terminals report shift+tab as its own key, BackTab.
                    flags.shift |= press.code == KeyCode::BackTab;
                    if let Some(exit) = apply(chat.key(key, flags), chat) {
                        return Ok(exit);
                    }
                    dirty = true;
                }
                Event::Paste(text) => {
                    chat.paste(&text);
                    dirty = true;
                }
                Event::Resize(..) => dirty = true,
                _ => {}
            }
        }
        dirty |= chat.poll();
    })();
    // Pictures live outside the cell grid: take them down on the way out.
    if let Some(kitty) = pictures.as_mut() {
        let _ = kitty.clear(&mut std::io::stdout());
    }
    result
}

/// Scrollbar as glyphs. Terminals have no hover here (the mouse isn't
/// captured, so text selection keeps working), so it is always collapsed:
/// just the thumb, no track.
fn draw_bar(buf: &mut ratatui::buffer::Buffer, area: Rect, bar: &shroom_ui::layout::Bar) {
    for row in bar.thumb.clone() {
        let at = (area.x + bar.col as u16, area.y + row as u16);
        if let Some(cell) = buf.cell_mut(at) {
            cell.set_symbol("┃").set_fg(rgb(NIGHT.faint));
        }
    }
}

/// The corner card (usage): a bordered box pinned to the top right, over the
/// rows, so the transcript keeps its full width.
fn draw_widget(frame: &mut ratatui::Frame, area: Rect, widget: shroom_ui::chat::Widget) {
    let widest = widget
        .rows
        .iter()
        .map(|row| row.chars().count())
        .max()
        .unwrap_or(0)
        .max(widget.title.chars().count());
    let width = (widest as u16 + 4).clamp(12, area.width);
    let height = (widget.rows.len() as u16 + 2).clamp(3, area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(width + 2),
        y: area.y + 1,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" {} ", widget.title))
        .title_style(Style::new().fg(rgb(NIGHT.dim)))
        .border_style(Style::new().fg(rgb(NIGHT.dim)))
        .style(Style::new().bg(rgb(NIGHT.surface)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let rows: Vec<Line> = widget
        .rows
        .into_iter()
        .map(|row| Line::from(Span::styled(row, Style::new().fg(rgb(NIGHT.text)))))
        .collect();
    frame.render_widget(Paragraph::new(rows), inner);
}

/// Any popup: centered bordered box, rows painted like the main grid.
/// Returns the box it took.
fn draw_popup(frame: &mut ratatui::Frame, area: Rect, popup: Popup) -> Rect {
    let width = (popup.width as u16 + 2).min(area.width);
    let height = (popup.rows.len() as u16 + 2).min(area.height);
    let rect = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" {} ", popup.title))
        .title_alignment(Alignment::Center)
        .title_style(Style::new().fg(rgb(NIGHT.dim)))
        .border_style(Style::new().fg(rgb(NIGHT.dim)))
        .style(Style::new().bg(rgb(NIGHT.surface)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let lines: Vec<Line> = popup.rows.into_iter().map(line).collect();
    frame.render_widget(Paragraph::new(lines), inner);
    if let Some(bar) = &popup.bar {
        draw_bar(frame.buffer_mut(), inner, bar);
    }
    if let Some((row, col)) = popup.caret {
        frame.set_cursor_position((inner.x + col as u16, inner.y + row as u16));
    }
    rect
}

#[cfg(test)]
mod tests {
    use super::stray_reply;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    fn burst(text: &str) -> Vec<Event> {
        text.chars()
            .map(|c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
            .collect()
    }

    #[test]
    fn dialogs_have_rounded_corners() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let popup = shroom_ui::popup::field("rename session".into(), "", "a name", 20);
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        terminal
            .draw(|frame| {
                super::draw_popup(frame, frame.area(), popup);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..12)
            .map(|y| (0..40).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(
                rows.iter().any(|row| row.contains(corner)),
                "no {corner} in {rows:#?}"
            );
        }
        assert!(
            !rows
                .iter()
                .any(|row| row.contains('┌') || row.contains('└')),
            "square corners left: {rows:#?}"
        );
        let card = shroom_ui::chat::Widget {
            title: "usage".into(),
            rows: vec!["12% of the week".into()],
        };
        terminal
            .draw(|frame| super::draw_widget(frame, frame.area(), card))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..12)
            .map(|y| (0..40).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        assert!(
            rows.iter().any(|row| row.contains('╭')),
            "the card is round too: {rows:#?}"
        );
    }

    #[test]
    fn a_log_dialog_keeps_its_lines_inside_the_box() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use shroom_ui::layout::DIM;
        let lines: Vec<(String, shroom_ui::layout::Paint)> = (0..4)
            .map(|i| (format!("line {i} of output"), DIM))
            .collect();
        let popup = shroom_ui::popup::log(
            "j1 · sh make".into(),
            "running 2.0s".into(),
            &lines,
            24,
            8,
            0,
        );
        let mut terminal = Terminal::new(TestBackend::new(40, 14)).unwrap();
        terminal
            .draw(|frame| {
                super::draw_popup(frame, frame.area(), popup);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..14)
            .map(|y| (0..40).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        let all = rows.join("\n");
        for what in [
            "j1 · sh make",
            "running 2.0s",
            "line 0 of output",
            "line 3 of output",
        ] {
            assert!(all.contains(what), "{what:?} missing: {rows:#?}");
        }
        // The box is clamped to the rows it has: the last line sits inside it.
        let box_rows: Vec<&String> = rows.iter().filter(|row| row.contains('│')).collect();
        assert!(box_rows.len() >= 5, "{rows:#?}");
        assert!(
            !rows.iter().any(|row| row.contains("line 4")),
            "nothing past the lines it was given: {rows:#?}"
        );
    }

    #[test]
    fn presses_in_a_row_count_up_like_a_mouse() {
        let mut clicks = super::Clicks::default();
        assert_eq!(clicks.pressed(4, 7), 1);
        assert_eq!(clicks.pressed(4, 7), 2);
        assert_eq!(clicks.pressed(4, 7), 3);
        assert_eq!(clicks.pressed(4, 7), 1, "a fourth press starts over");
        assert_eq!(clicks.pressed(5, 7), 1, "another cell");
        assert_eq!(clicks.pressed(5, 7), 2);
    }

    #[test]
    fn a_reply_is_not_typing() {
        // The tail crossterm makes of `ESC [ > 1 ; 10 ; 0 c`.
        assert!(stray_reply(&burst("1;10;0c")));
        assert!(stray_reply(&burst("[>1;10;0c")));
        assert!(stray_reply(&burst("[?1;10;0c")));
        // Two answers read together.
        assert!(stray_reply(&burst("1;10;0c1;10;0c")));
        // A split left the escape as its own event.
        let mut events = vec![Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))];
        events.extend(burst("[>1;10;0c"));
        assert!(stray_reply(&events));
    }

    #[test]
    fn typing_and_pastes_are_kept() {
        assert!(!stray_reply(&burst("hello")));
        assert!(!stray_reply(&burst("1;10")));
        assert!(!stray_reply(&burst("12345")));
        assert!(!stray_reply(&burst("a;b")));
        assert!(!stray_reply(&burst("")));
        assert!(!stray_reply(&[Event::Paste("1;10;0c".into())]));
        assert!(!stray_reply(&[Event::Resize(80, 24)]));
        // A key that is not a character ends any reply.
        assert!(!stray_reply(&[
            Event::Key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ]));
        assert!(!stray_reply(&[Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('c'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ))]));
    }
}
