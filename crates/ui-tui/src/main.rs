//! Terminal client: translates crossterm keys into `shroom_ui::chat::Key` and
//! prints the rows `Chat::frame` lays out. All behaviour lives in shroom-ui,
//! shared with the gpui client.

mod fx;
mod kitty;
mod terminal_status;

use std::io::Write;
use std::time::Duration;

use clap::Parser;
use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, SetTitle, supports_keyboard_enhancement,
};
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
        KeyCode::Insert => Key::Insert,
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

/// ctrl+v, ctrl+shift+v (where the terminal passes it on) and shift+insert
/// paste from the system clipboard.
fn pastes(key: Key, flags: Mods) -> bool {
    match key {
        Key::Char('v' | 'V') => flags.ctrl && !flags.alt,
        Key::Insert => flags.shift && !flags.ctrl,
        _ => false,
    }
}

/// Tells kitty shroom has the window (`var:shroom`), so a kitty.conf line
/// can hand its ctrl+shift keys (copy, tab and scroll moves) to shroom
/// while it runs; `on: false` takes it back. Other terminals ignore it.
fn mark_focus(on: bool) -> String {
    // "MQ==" is base64 for "1"; no value removes the variable.
    osc(if on {
        "\x1b]1337;SetUserVar=shroom=MQ==\x07"
    } else {
        "\x1b]1337;SetUserVar=shroom\x07"
    })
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
    let tries: [(&str, &[&str]); 4] = [
        ("wl-paste", &["--no-newline"]),
        ("xclip", &["-selection", "clipboard", "-o"]),
        ("xsel", &["-bo"]),
        ("pbpaste", &[]),
    ];
    tries.iter().find_map(|(program, args)| {
        let out = output_within(program, args, CLIPBOARD_WAIT)?;
        Some(Clip::Text(String::from_utf8_lossy(&out).into_owned()))
    })
}

/// The primary selection (what middle click pastes on Linux), if any.
fn primary() -> Option<String> {
    let tries: [(&str, &[&str]); 3] = [
        ("wl-paste", &["--primary", "--no-newline"]),
        ("xclip", &["-selection", "primary", "-o"]),
        ("xsel", &["-po"]),
    ];
    tries.iter().find_map(|(program, args)| {
        let out = output_within(program, args, CLIPBOARD_WAIT)?;
        Some(String::from_utf8_lossy(&out).into_owned())
    })
}

/// How long a clipboard tool may take: one that hangs (an X server gone
/// away, a selection owner that never answers) must not freeze the screen.
const CLIPBOARD_WAIT: Duration = Duration::from_millis(800);

/// What `program` prints, when it succeeds with something within `limit`;
/// past it the program is killed.
fn output_within(program: &str, args: &[&str], limit: Duration) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = send.send(bytes);
    });
    match receive.recv_timeout(limit) {
        Ok(bytes) => {
            let ok = child.wait().is_ok_and(|status| status.success());
            (ok && !bytes.is_empty()).then_some(bytes)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// Hand `text` to `program` on its stdin, in the background (clipboard
/// owners like xclip stay running until something else is copied). Whether
/// it could be started.
fn pipe_to(program: &str, args: &[&str], text: &str) -> bool {
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let text = text.to_string();
    std::thread::spawn(move || {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    });
    true
}

/// A display on this machine (not a session over ssh): local clipboard tools
/// reach the user's clipboard.
fn local_display() -> Option<&'static str> {
    let env = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if env("SSH_CONNECTION") || env("SSH_TTY") {
        None
    } else if env("WAYLAND_DISPLAY") {
        Some("wayland")
    } else if env("DISPLAY") {
        Some("x11")
    } else if cfg!(target_os = "macos") {
        Some("macos")
    } else {
        None
    }
}

/// A selection made with the mouse goes to the primary selection too, as
/// in every X and Wayland program: middle click pastes it elsewhere.
fn set_primary(text: &str) {
    match local_display() {
        Some("wayland") => pipe_to("wl-copy", &["--primary"], text),
        Some("x11") => pipe_to("xclip", &["-selection", "primary"], text),
        _ => false,
    };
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

/// OSC 52: the terminal puts it on the system clipboard (works over SSH;
/// inside tmux it is passed through to the terminal outside). On a local
/// display the system's own tool gets it as well, for terminals that
/// ignore OSC 52.
fn copy(text: &str) -> std::io::Result<()> {
    use base64::Engine;
    let payload = base64::engine::general_purpose::STANDARD.encode(text);
    match local_display() {
        Some("wayland") => pipe_to("wl-copy", &[], text),
        Some("x11") => pipe_to("xclip", &["-selection", "clipboard"], text),
        Some("macos") => pipe_to("pbcopy", &[], text),
        _ => false,
    };
    let mut out = std::io::stdout();
    out.write_all(osc(&format!("\x1b]52;c;{payload}\x07")).as_bytes())?;
    out.flush()
}

/// An escape sequence for the terminal itself: inside tmux it is wrapped so
/// tmux hands it on instead of eating it.
fn osc(sequence: &str) -> String {
    tmux_wrap(sequence, std::env::var_os("TMUX").is_some())
}

fn tmux_wrap(sequence: &str, tmux: bool) -> String {
    if tmux {
        format!("\x1bPtmux;{}\x1b\\", sequence.replace('\x1b', "\x1b\x1b"))
    } else {
        sequence.to_string()
    }
}

/// Write one OSC sequence to the terminal, wrapped for tmux when needed.
fn send_osc(sequence: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(osc(sequence).as_bytes());
    let _ = out.flush();
}

/// One contiguous linked segment on a screen row, ready for OSC 8.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LinkSpan {
    row: u16,
    col: u16,
    width: u16,
    url: String,
    id: u64,
}

/// Strip control characters so a URL can safely sit inside an OSC 8 sequence.
fn clean_osc_url(url: &str) -> String {
    url.chars().filter(|ch| !ch.is_control()).collect()
}

/// Extract linked spans from the finished frame rows before `line()` consumes
/// them. Wrapped fragments sharing an `Arc` get the same OSC 8 `id` so modern
/// terminals highlight, open, and copy the whole multi-line link as one unit.
fn collect_links(rows: &[Row]) -> Vec<LinkSpan> {
    use std::collections::HashMap;
    use std::sync::Arc;
    use unicode_width::UnicodeWidthChar;

    let mut ids: HashMap<usize, u64> = HashMap::new();
    let mut next_id = 1u64;
    let mut spans = Vec::new();
    for (row_idx, row) in rows.iter().enumerate() {
        let mut col = 0usize;
        for run in row {
            let width: usize = run.text.chars().map(|c| c.width().unwrap_or(0)).sum();
            if let Some(arc) = &run.link
                && width > 0
            {
                let url = clean_osc_url(arc);
                if !url.is_empty() {
                    let key = Arc::as_ptr(arc) as *const () as usize;
                    let id = *ids.entry(key).or_insert_with(|| {
                        let assigned = next_id;
                        next_id += 1;
                        assigned
                    });
                    spans.push(LinkSpan {
                        row: row_idx as u16,
                        col: col as u16,
                        width: width as u16,
                        url,
                        id,
                    });
                }
            }
            col += width;
        }
    }
    spans
}

fn push_sgr_color(out: &mut String, base: u8, color: Color) {
    use std::fmt::Write;
    match color {
        Color::Reset => {
            let _ = write!(out, ";{}", base + 9);
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, ";{};2;{r};{g};{b}", base + 8);
        }
        Color::Indexed(index) => {
            let _ = write!(out, ";{};5;{index}", base + 8);
        }
        Color::Black => {
            let _ = write!(out, ";{base}");
        }
        Color::Red => {
            let _ = write!(out, ";{}", base + 1);
        }
        Color::Green => {
            let _ = write!(out, ";{}", base + 2);
        }
        Color::Yellow => {
            let _ = write!(out, ";{}", base + 3);
        }
        Color::Blue => {
            let _ = write!(out, ";{}", base + 4);
        }
        Color::Magenta => {
            let _ = write!(out, ";{}", base + 5);
        }
        Color::Cyan => {
            let _ = write!(out, ";{}", base + 6);
        }
        Color::Gray => {
            let _ = write!(out, ";{}", base + 7);
        }
        Color::DarkGray => {
            let _ = write!(out, ";{}", base + 60);
        }
        Color::LightRed => {
            let _ = write!(out, ";{}", base + 61);
        }
        Color::LightGreen => {
            let _ = write!(out, ";{}", base + 62);
        }
        Color::LightYellow => {
            let _ = write!(out, ";{}", base + 63);
        }
        Color::LightBlue => {
            let _ = write!(out, ";{}", base + 64);
        }
        Color::LightMagenta => {
            let _ = write!(out, ";{}", base + 65);
        }
        Color::LightCyan => {
            let _ = write!(out, ";{}", base + 66);
        }
        Color::White => {
            let _ = write!(out, ";{}", base + 67);
        }
    }
}

fn cell_sgr(cell: &ratatui::buffer::Cell) -> String {
    let mut s = String::from("\x1b[0");
    push_sgr_color(&mut s, 30, cell.fg);
    push_sgr_color(&mut s, 40, cell.bg);
    if cell.modifier.contains(Modifier::BOLD) {
        s.push_str(";1");
    }
    if cell.modifier.contains(Modifier::DIM) {
        s.push_str(";2");
    }
    if cell.modifier.contains(Modifier::ITALIC) {
        s.push_str(";3");
    }
    if cell.modifier.contains(Modifier::UNDERLINED) {
        s.push_str(";4");
    }
    if cell.modifier.contains(Modifier::CROSSED_OUT) {
        s.push_str(";9");
    }
    s.push('m');
    s
}

/// Build the ANSI/OSC 8 overlay that attaches hyperlinks to linked cells using
/// the finished ratatui buffer (so colours, selection, and `fx.rs` stay exact)
/// and erases hyperlinks from cells that dropped theirs since the last frame.
fn osc8_overlay(
    buf: &ratatui::buffer::Buffer,
    area: Rect,
    spans: &[LinkSpan],
    masked: &[Rect],
    prev: &std::collections::BTreeMap<(u16, u16), (u64, String)>,
    caret: Option<(u16, u16)>,
    tmux: bool,
) -> (
    String,
    std::collections::BTreeMap<(u16, u16), (u64, String)>,
) {
    use std::collections::BTreeMap;
    use std::fmt::Write;

    let mut curr: BTreeMap<(u16, u16), (u64, String)> = BTreeMap::new();
    for span in spans {
        let y = area.y.saturating_add(span.row);
        if y >= area.bottom() {
            continue;
        }
        for offset in 0..span.width {
            let x = area.x.saturating_add(span.col.saturating_add(offset));
            if x >= area.right() {
                break;
            }
            let pos = ratatui::layout::Position { x, y };
            if masked.iter().any(|rect| rect.contains(pos)) {
                continue;
            }
            let Some(cell) = buf.cell(pos) else {
                continue;
            };
            if cell.symbol().is_empty() {
                continue;
            }
            curr.insert((y, x), (span.id, span.url.clone()));
        }
    }
    let stale: Vec<(u16, u16)> = prev
        .iter()
        .filter(|(pos, old)| curr.get(*pos) != Some(*old))
        .map(|(pos, _)| *pos)
        .filter(|(y, x)| *y < area.bottom() && *x < area.right() && !curr.contains_key(&(*y, *x)))
        .collect();
    if curr.is_empty() && stale.is_empty() {
        return (String::new(), curr);
    }

    let mut out = String::new();
    let close = tmux_wrap("\x1b]8;;\x1b\\", tmux);
    // Erase hyperlinks on cells that no longer carry one (ratatui skips
    // cells whose text and style are unchanged across frames).
    let mut last_pos: Option<(u16, u16)> = None;
    if !stale.is_empty() {
        out.push_str(&close);
        for (y, x) in stale {
            let Some(cell) = buf.cell(ratatui::layout::Position { x, y }) else {
                continue;
            };
            if cell.symbol().is_empty() {
                continue;
            }
            if last_pos != Some((y, x)) {
                let _ = write!(out, "\x1b[{};{}H", y + 1, x + 1);
            }
            out.push_str(&cell_sgr(cell));
            out.push_str(cell.symbol());
            last_pos = Some((y, x.saturating_add(1)));
        }
    }

    // Paint linked cells grouped into contiguous same-link runs.
    let mut active: Option<(u64, String)> = None;
    last_pos = None;
    for (&(y, x), (id, url)) in &curr {
        let Some(cell) = buf.cell(ratatui::layout::Position { x, y }) else {
            continue;
        };
        if cell.symbol().is_empty() {
            continue;
        }
        let need_move = last_pos != Some((y, x));
        let same_link = active
            .as_ref()
            .is_some_and(|(aid, aurl)| *aid == *id && aurl == url);
        if need_move || !same_link {
            if !same_link && active.is_some() {
                out.push_str(&close);
            }
            if need_move {
                let _ = write!(out, "\x1b[{};{}H", y + 1, x + 1);
            }
            if !same_link || need_move {
                out.push_str(&tmux_wrap(&format!("\x1b]8;id={id};{url}\x1b\\"), tmux));
            }
            active = Some((*id, url.clone()));
        }
        out.push_str(&cell_sgr(cell));
        out.push_str(cell.symbol());
        last_pos = Some((y, x.saturating_add(1)));
    }
    if active.is_some() {
        out.push_str(&close);
    }
    out.push_str("\x1b[0m");
    if let Some((x, y)) = caret {
        let _ = write!(out, "\x1b[{};{}H", y + 1, x + 1);
    }
    (out, curr)
}

/// A desktop notification through the terminal (OSC 777, or OSC 9 where
/// that is the one understood), with a bell for terminals that only mark
/// the tab.
fn notify(body: &str) {
    let body: String = body
        .chars()
        .filter(|c| !c.is_control() && *c != ';')
        .collect();
    let nine = std::env::var("TERM_PROGRAM").is_ok_and(|term| term == "iTerm.app")
        || std::env::var_os("KITTY_WINDOW_ID").is_some();
    let sequence = if nine {
        format!("\x1b]9;{body}\x07")
    } else {
        format!("\x1b]777;notify;shroom;{body}\x07")
    };
    let mut out = std::io::stdout();
    let _ = out.write_all(format!("\x07{}", osc(&sequence)).as_bytes());
    let _ = out.flush();
}

fn main() -> std::io::Result<()> {
    // `shroom tools` and `shroom <tool> …` run before the app starts.
    if let Some(code) = shroom_ui::cli::dispatch(std::env::args_os().skip(1)) {
        std::process::exit(code);
    }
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
    // Blank slate: diffing against an empty buffer would leave whatever
    // the terminal already showed in cells the first frame leaves blank.
    let _ = terminal.clear();
    let mut out = std::io::stdout();
    // Mouse reporting: hover and clicks on rows that do something, the wheel
    // on what is under it. Selecting text is the chat's own (drag, ctrl+c
    // copies); shift+drag is the terminal's.
    let _ = execute!(out, EnableMouseCapture);
    // Pastes arrive as one event instead of a burst of keys (and Enter in a
    // pasted text no longer sends the prompt).
    let _ = execute!(out, EnableBracketedPaste);
    // Focus reports: a run that ends while the terminal is in the
    // background says so.
    let _ = execute!(out, EnableFocusChange);
    // Keep the terminal's own title to put back on the way out (XTWINOPS
    // push; terminals without it ignore it).
    let _ = write!(out, "\x1b[22;0t");
    let _ = write!(out, "{}", mark_focus(true));
    // A panic must not leave kitty's keys handed over to a shell.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        print!("{}", mark_focus(false));
        hook(info);
    }));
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
    let _ = execute!(
        out,
        DisableBracketedPaste,
        DisableMouseCapture,
        DisableFocusChange
    );
    let _ = write!(out, "\x1b[23;0t");
    let _ = write!(out, "{}", mark_focus(false));
    ratatui::restore();
    match quiet? {
        Exit::Quit => {
            update::before_exit();
            Ok(())
        }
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
    update::before_exit();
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

/// Where the last frame put the things a pointer can reach that the core
/// does not lay out itself: the popup box, the scrollbars, the card's ×.
#[derive(Default)]
struct Drawn {
    /// The popup's box, its inside, and the item each inner row picks.
    popup: Option<(Rect, Rect, Vec<Option<usize>>)>,
    /// Scrollbars on screen: id, column, rows.
    bars: Vec<(usize, u16, std::ops::Range<u16>)>,
    /// The corner card's close button.
    close: Option<Rect>,
}

impl Drawn {
    /// The popup item under the pointer, if it is over one: Some(None) on
    /// the popup but on no item (its field, its border).
    fn popup_item(&self, column: u16, row: u16) -> Option<Option<usize>> {
        let (rect, inner, items) = self.popup.as_ref()?;
        // Dialogs with nothing to pick close on any click, like Esc.
        if !items.iter().any(Option::is_some) {
            return None;
        }
        let at = ratatui::layout::Position::new(column, row);
        if !rect.contains(at) {
            return None;
        }
        Some(
            inner
                .contains(at)
                .then(|| items.get(usize::from(row - inner.y)).copied().flatten())
                .flatten(),
        )
    }
}

/// A pointer event: hover, press, drag, release or wheel. Returns whether the
/// screen has to be drawn again.
fn pointer(
    chat: &mut Chat,
    event: &MouseEvent,
    clicks: &mut Clicks,
    drawn: &Drawn,
    exit: &mut Option<Exit>,
) -> bool {
    let (row, col) = (event.row as usize, event.column as usize);
    let at = ratatui::layout::Position::new(event.column, event.row);
    match event.kind {
        MouseEventKind::Moved => {
            let mut changed = false;
            for (id, column, rows) in &drawn.bars {
                let on = *column == event.column && rows.contains(&event.row);
                changed |= chat.hover_bar(*id, on);
            }
            match drawn.popup_item(event.column, event.row) {
                Some(Some(index)) => chat.hover_item(index) | changed,
                Some(None) => changed,
                None => chat.hover_row(row, col) | changed,
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if drawn.close.is_some_and(|close| close.contains(at)) {
                chat.close_widget();
                return true;
            }
            match drawn.popup_item(event.column, event.row) {
                Some(Some(index)) => *exit = apply(chat.pick(index), chat),
                // On the popup but no item: the field, a border. Nothing.
                Some(None) => {}
                None => {
                    let count = clicks.pressed(event.column, event.row);
                    *exit = apply(chat.click(row, col, count, mods(event.modifiers)), chat);
                }
            }
            true
        }
        MouseEventKind::Down(MouseButton::Middle) => {
            if let Some(text) = primary() {
                chat.paste(&text);
            }
            true
        }
        MouseEventKind::Drag(MouseButton::Left) => chat.drag(row, col),
        MouseEventKind::Up(MouseButton::Left) => {
            // The selection stays picked (ctrl+c copies it), and goes to the
            // primary selection; the row the pointer went down on may have
            // moved, so let go of the hover.
            if let Some(text) = chat.release().filter(|text| !text.is_empty()) {
                set_primary(&text);
            }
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

/// Record one slow loop iteration in timing.log in the data directory:
/// segment times in ms (events, poll, frame, render, tail), so a freeze
/// that already happened still says where it went. Temporary diagnostic.
fn log_slow(chat: &Chat, parts: &[(&str, Duration)], answering: bool, keys: usize) {
    let path = chat.data_dir().join("timing.log");
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > 1 << 20
    {
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut line = format!(
        "{now} pid={} answering={answering} keys={keys}",
        std::process::id()
    );
    for (name, dur) in parts {
        line.push_str(&format!(" {name}={:.2}", dur.as_secs_f64() * 1000.0));
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{line}");
    }
}
fn run(terminal: &mut ratatui::DefaultTerminal, chat: &mut Chat) -> std::io::Result<Exit> {
    let mut dirty = true;
    // The file we were started from, for a binary that replaces this one.
    let mut update = update::Watch::new();
    let mut told = false;
    let mut clicks = Clicks::default();
    let mut exit: Option<Exit> = None;
    // What the last frame put where, for the pointer.
    let mut drawn = Drawn::default();
    // The terminal's title as last set, and whether it has focus (as far as
    // it says; one that never reports counts as focused).
    let mut title = String::new();
    let mut focused = true;
    let mut was_answering = chat.answering();
    // OSC 7501: let a terminal host (Herdr, over ssh too) follow our state.
    let mut agent_status = terminal_status::Reporter::default();
    // The theme's background painted under everything, unless the
    // terminal's own (a transparent one) should show through.
    let opaque = std::env::var_os("SHROOM_TRANSPARENT").is_none_or(|value| value == "0");
    // Keys that may be the start of a terminal reply, kept for a moment so the
    // rest of the reply can be dropped with them (see `stray_reply`).
    let mut held: Vec<Event> = Vec::new();
    // Real pictures over the half-block previews, where the terminal can.
    let mut pictures = kitty::supported().then(kitty::Kitty::default);
    // The terminal size the last frame was drawn at, to spot a resize
    // that arrived without its event reaching the loop.
    let mut drawn_size = (0u16, 0u16);
    // Cells that received OSC 8 hyperlinks on the previous frame, so stale
    // links are cleared even when ratatui leaves the cell's text untouched.
    let mut prev_links: std::collections::BTreeMap<(u16, u16), (u64, String)> = Default::default();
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
        // Segment times of this iteration, for timing.log when one runs long.
        let mut seg_events = Duration::ZERO;
        let mut seg_poll = Duration::ZERO;
        let mut seg_frame = Duration::ZERO;
        let mut seg_render = Duration::ZERO;
        let mut seg_tail = Duration::ZERO;
        let _ = (seg_events, seg_poll, seg_frame, seg_render, seg_tail);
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
        // The title names the session, marked while the model works.
        let answering = chat.answering();
        if let Some(sequence) = agent_status.update(answering) {
            send_osc(&sequence);
        }
        let name = chat.title().unwrap_or_else(|| "shroom".into());
        let wanted = if answering {
            format!("✻ {name} — shroom")
        } else {
            format!("{name} — shroom")
        };
        if wanted != title {
            let _ = execute!(std::io::stdout(), SetTitle(&wanted));
            title = wanted;
        }
        // A run ended while the terminal was in the background: say so.
        if was_answering && !answering && !focused {
            notify(&format!("shroom: {name} is done"));
        }
        was_answering = answering;
        if dirty || chat.animating() || effects.running() {
            let mut shown = Vec::new();
            // One update: the terminal shows the frame whole, not half drawn.
            let draw_t = std::time::Instant::now();
            // The size may have changed with no event reaching us (or
            // while a frame was drawing): blank the terminal then, for
            // the same remnant reason as on Resize, pictures included.
            if let Ok(size) = crossterm::terminal::size()
                && size != drawn_size
            {
                if drawn_size != (0, 0) {
                    let _ = terminal.clear();
                    prev_links.clear();
                    if let Some(kitty) = pictures.as_mut() {
                        let _ = kitty.clear(&mut std::io::stdout());
                    }
                }
                drawn_size = size;
            }
            let _ = execute!(std::io::stdout(), BeginSynchronizedUpdate);
            let mut osc8 = String::new();
            terminal.draw(|frame| {
                let area = frame.area();
                let frame_t = std::time::Instant::now();
                let screen = chat.frame(area.width as usize, area.height as usize);
                seg_frame = frame_t.elapsed();
                shown = screen.pictures.clone();
                let busy = screen.busy.map(|row| row as u16);
                let caret = caret_at(&screen.rows);
                let links = collect_links(&screen.rows);
                let lines: Vec<Line> = screen.rows.into_iter().map(line).collect();
                let mut grid = Paragraph::new(lines);
                if opaque {
                    grid = grid.style(Style::new().bg(rgb(NIGHT.bg)));
                }
                frame.render_widget(grid, area);
                drawn = Drawn::default();
                let mut masked: Vec<Rect> = Vec::new();
                for bar in &screen.bars {
                    draw_bar(frame.buffer_mut(), area, bar);
                    drawn.bars.push(bar_spot(area, bar));
                }
                if let Some(widget) = screen.widget {
                    let (rect, close) = draw_widget(frame, area, widget);
                    masked.push(rect);
                    drawn.close = Some(close);
                }
                let popup = screen.popup.map(|popup| {
                    let placed = draw_popup(frame, area, popup);
                    if let Some(bar) = &placed.bar {
                        drawn.bars.push(bar_spot(placed.inner, bar));
                    }
                    masked.push(placed.rect);
                    drawn.popup = Some((placed.rect, placed.inner, placed.items));
                    (placed.rect, placed.caret)
                });
                let now = std::time::Instant::now();
                effects.after(
                    frame.buffer_mut(),
                    area,
                    popup.map(|(rect, _)| rect),
                    busy,
                    now,
                );
                // The terminal's own cursor sits where typing goes, so an
                // input method opens there: the popup's field, once it has
                // unfolded, else the prompt's caret.
                let final_caret = match popup {
                    Some((_, Some(at))) if !effects.opening() => {
                        frame.set_cursor_position(at);
                        Some(at)
                    }
                    Some(_) => None,
                    None => {
                        if let Some((row, col)) = caret
                            && row < area.height
                            && col < area.width
                        {
                            let at = (area.x + col, area.y + row);
                            frame.set_cursor_position(at);
                            Some(at)
                        } else {
                            None
                        }
                    }
                };
                let visible_links = if effects.covering() || leaving.is_some() {
                    &[][..]
                } else {
                    &links
                };
                let (overlay, next_links) = osc8_overlay(
                    frame.buffer_mut(),
                    area,
                    visible_links,
                    &masked,
                    &prev_links,
                    final_caret,
                    std::env::var_os("TMUX").is_some(),
                );
                osc8 = overlay;
                prev_links = next_links;
            })?;
            if !osc8.is_empty() {
                let mut out = std::io::stdout();
                let _ = out.write_all(osc8.as_bytes());
                let _ = out.flush();
            }
            seg_render = draw_t.elapsed();
            let tail_t = std::time::Instant::now();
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
            let _ = execute!(std::io::stdout(), EndSynchronizedUpdate);
            seg_tail = tail_t.elapsed();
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
        let ev_t = std::time::Instant::now();
        // The pointer is not part of a terminal's reply: take mouse events
        // out before the burst is judged as one, and act on them first.
        let mut keys = Vec::with_capacity(batch.len());
        for ev in batch {
            match ev {
                Event::Mouse(mouse) => {
                    if pointer(chat, &mouse, &mut clicks, &drawn, &mut exit) {
                        dirty = true;
                    }
                }
                other => keys.push(other),
            }
        }
        if let Some(exit) = exit.take() {
            return Ok(exit);
        }
        let n_keys = keys.len();
        'events: for ev in keys {
            match ev {
                // A held key repeats (where the terminal reports repeats).
                Event::Key(press) if press.kind != KeyEventKind::Release => {
                    let Some(key) = key(press.code) else {
                        continue 'events;
                    };
                    let mut flags = mods(press.modifiers);
                    // Terminals don't pass clipboard images on; ask the system
                    // clipboard. Text in it still arrives as a normal paste.
                    if pastes(key, flags) {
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
                Event::Resize(..) => {
                    // A resize can leave cells the new frame thinks are
                    // blank holding reflowed remnants of the old layout,
                    // and buffer diffing would never overwrite those:
                    // blank the terminal (and any pictures) outright.
                    let _ = terminal.clear();
                    if let Some(kitty) = pictures.as_mut() {
                        let _ = kitty.clear(&mut std::io::stdout());
                    }
                    dirty = true;
                }
                Event::FocusGained => focused = true,
                Event::FocusLost => focused = false,
                _ => {}
            }
        }
        seg_events = ev_t.elapsed();
        let poll_t = std::time::Instant::now();
        dirty |= chat.poll();
        seg_poll = poll_t.elapsed();
        // A slow iteration names its phase in the data directory.
        let segs = [seg_events, seg_poll, seg_frame, seg_render, seg_tail];
        let total: Duration = segs.iter().sum();
        if segs.iter().any(|d| *d > Duration::from_millis(6)) || total > Duration::from_millis(12) {
            log_slow(
                chat,
                &[
                    ("events", seg_events),
                    ("poll", seg_poll),
                    ("frame", seg_frame),
                    ("render", seg_render),
                    ("tail", seg_tail),
                    ("total", total),
                ],
                answering,
                n_keys,
            );
        }
    })();
    if let Some(sequence) = agent_status.clear() {
        send_osc(&sequence);
    }
    send_osc("\x1b]8;;\x1b\\");
    // Pictures live outside the cell grid: take them down on the way out.
    if let Some(kitty) = pictures.as_mut() {
        let _ = kitty.clear(&mut std::io::stdout());
    }
    result
}

/// Scrollbar as glyphs: the thumb, and while the pointer is on it (or it
/// is dragged) a faint track along its rows, both brightening as it opens.
fn draw_bar(buf: &mut ratatui::buffer::Buffer, area: Rect, bar: &shroom_ui::layout::Bar) {
    let open = f64::from(bar.openness());
    if open > 0.0 {
        let track = shroom_ui::motion::mix(NIGHT.surface, NIGHT.faint, open);
        for row in bar.rows.clone() {
            let at = (area.x + bar.col as u16, area.y + row as u16);
            if let Some(cell) = buf.cell_mut(at) {
                cell.set_symbol("│").set_fg(rgb(track));
            }
        }
    }
    let thumb = shroom_ui::motion::mix(NIGHT.faint, NIGHT.dim, open);
    for row in bar.thumb.clone() {
        let at = (area.x + bar.col as u16, area.y + row as u16);
        if let Some(cell) = buf.cell_mut(at) {
            cell.set_symbol("┃").set_fg(rgb(thumb));
        }
    }
}

/// Where a bar drawn in `area` is on screen: its id, column and rows.
fn bar_spot(area: Rect, bar: &shroom_ui::layout::Bar) -> (usize, u16, std::ops::Range<u16>) {
    let rows = (area.y + bar.rows.start as u16)..(area.y + bar.rows.end as u16);
    (bar.id, area.x + bar.col as u16, rows)
}

/// The corner card (usage): a bordered box pinned to the top right, over the
/// rows, so the transcript keeps its full width. Returns where its close
/// button (× on the top border) is.
fn draw_widget(
    frame: &mut ratatui::Frame,
    area: Rect,
    widget: shroom_ui::chat::Widget,
) -> (Rect, Rect) {
    let widest = widget
        .rows
        .iter()
        .map(|row| row.chars().count())
        .max()
        .unwrap_or(0)
        // The title, and the × after it.
        .max(widget.title.chars().count() + 4);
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
        .title(Line::from(" × ").right_aligned())
        .title_style(Style::new().fg(rgb(NIGHT.dim)))
        .border_style(Style::new().fg(rgb(NIGHT.dim)))
        .style(Style::new().bg(rgb(NIGHT.surface)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let rows: Vec<Line> = widget
        .rows
        .into_iter()
        .map(|row| {
            let secondary = row.starts_with("  ") || row.starts_with("checked ");
            let fg = if secondary { NIGHT.dim } else { NIGHT.text };
            Line::from(Span::styled(format!(" {row}"), Style::new().fg(rgb(fg))))
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), inner);
    // " × " ends one cell before the corner; the × is its middle, and a
    // click on either space beside it counts.
    let close = Rect {
        x: rect.right().saturating_sub(4),
        y: rect.y,
        width: 3,
        height: 1,
    };
    (rect, close)
}

/// A popup as drawn: its box, the inside, the item each inner row picks,
/// its scrollbar and where its caret is.
struct Placed {
    rect: Rect,
    inner: Rect,
    items: Vec<Option<usize>>,
    bar: Option<shroom_ui::layout::Bar>,
    caret: Option<(u16, u16)>,
}

/// Any popup: centered bordered box, rows painted like the main grid. Its
/// header (the model list's column names) sits on the top border, right
/// aligned, the title centered.
fn draw_popup(frame: &mut ratatui::Frame, area: Rect, popup: Popup) -> Placed {
    let width = (popup.width as u16 + 2).min(area.width);
    let height = (popup.rows.len() as u16 + 2).min(area.height);
    let rect = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" {} ", popup.title))
        .title_alignment(Alignment::Center)
        .title_style(Style::new().fg(rgb(NIGHT.dim)))
        .border_style(Style::new().fg(rgb(NIGHT.dim)))
        .style(Style::new().bg(rgb(NIGHT.surface)));
    if let Some(header) = popup.header.as_deref().filter(|header| !header.is_empty()) {
        // Only when it fits beside the title, which matters more.
        use unicode_width::UnicodeWidthStr;
        let room = usize::from(width).saturating_sub(popup.title.width() + 8);
        if header.width() + 2 <= room / 2 {
            block = block.title(
                Line::from(Span::styled(
                    format!(" {header} "),
                    Style::new().fg(rgb(NIGHT.muted)),
                ))
                .right_aligned(),
            );
        }
    }
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let lines: Vec<Line> = popup.rows.into_iter().map(line).collect();
    frame.render_widget(Paragraph::new(lines), inner);
    if let Some(bar) = &popup.bar {
        draw_bar(frame.buffer_mut(), inner, bar);
    }
    let caret = popup
        .caret
        .map(|(row, col)| (inner.x + col as u16, inner.y + row as u16));
    Placed {
        rect,
        inner,
        items: popup.items,
        bar: popup.bar,
        caret,
    }
}

/// Where the prompt's caret is painted, (row, column) in cells: the
/// terminal's cursor goes there too, for input methods and screen readers.
fn caret_at(rows: &[shroom_ui::layout::Row]) -> Option<(u16, u16)> {
    use unicode_width::UnicodeWidthStr;
    rows.iter().enumerate().find_map(|(y, row)| {
        let mut x = 0;
        for part in row {
            if part.paint == shroom_ui::layout::CARET {
                return Some((y as u16, x as u16));
            }
            x += part.text.width();
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::{Key, key, mods, pastes, stray_reply};
    use shroom_ui::chat::Mods;

    #[test]
    fn editing_keys_map_with_their_modifiers() {
        assert_eq!(key(KeyCode::Insert), Some(Key::Insert));
        assert_eq!(key(KeyCode::Delete), Some(Key::Delete));
        let all = KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT;
        assert_eq!(
            mods(all),
            Mods {
                ctrl: true,
                shift: true,
                alt: true
            }
        );
    }

    #[test]
    fn paste_keys() {
        let ctrl = mods(KeyModifiers::CONTROL);
        let ctrl_shift = mods(KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        let shift = mods(KeyModifiers::SHIFT);
        assert!(pastes(Key::Char('v'), ctrl));
        assert!(pastes(Key::Char('V'), ctrl_shift));
        assert!(pastes(Key::Char('v'), ctrl_shift));
        assert!(pastes(Key::Insert, shift));
        assert!(!pastes(Key::Insert, ctrl), "ctrl+insert copies");
        assert!(!pastes(Key::Char('v'), shift));
    }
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
            .draw(|frame| {
                super::draw_widget(frame, frame.area(), card);
            })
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
    fn the_model_list_header_sits_on_the_top_border() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let items = vec![
            (0, "sonnet\t200k".to_string(), true),
            (1, "opus\t200k".to_string(), false),
        ];
        let mut popup = shroom_ui::popup::picker("models".into(), "", &items, 50, 2, 0);
        popup.header = Some("context".into());
        let mut terminal = Terminal::new(TestBackend::new(70, 16)).unwrap();
        let mut placed = None;
        terminal
            .draw(|frame| placed = Some(super::draw_popup(frame, frame.area(), popup)))
            .unwrap();
        let placed = placed.unwrap();
        let buffer = terminal.backend().buffer();
        let top: String = (0..70)
            .map(|x| buffer[(x, placed.rect.y)].symbol())
            .collect();
        assert!(top.contains("models") && top.contains("context"), "{top:?}");
        // Each inner row knows the item a click there picks.
        assert!(placed.items.contains(&Some(1)), "{:?}", placed.items);
    }

    #[test]
    fn an_open_scrollbar_shows_its_track() {
        let area = ratatui::layout::Rect::new(0, 0, 4, 10);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let bar = shroom_ui::layout::Bar {
            col: 2,
            rows: 0..10,
            thumb: 3..5,
            id: 0,
            open: 0,
        };
        super::draw_bar(&mut buf, area, &bar);
        assert_eq!(buf[(2, 0)].symbol(), " ", "closed: no track");
        assert_eq!(buf[(2, 3)].symbol(), "┃");
        let open = shroom_ui::layout::Bar { open: 1000, ..bar };
        super::draw_bar(&mut buf, area, &open);
        assert_eq!(buf[(2, 0)].symbol(), "│", "open: the track");
        assert_eq!(buf[(2, 4)].symbol(), "┃");
    }

    #[test]
    fn the_caret_cell_is_found() {
        use shroom_ui::layout::{CARET, INPUT, run};
        let rows = vec![vec![], vec![run("> héllo", INPUT), run(" ", CARET)]];
        assert_eq!(super::caret_at(&rows), Some((1, 7)));
        assert_eq!(super::caret_at(&rows[..1]), None);
    }

    #[test]
    fn tmux_gets_its_escapes_wrapped() {
        let sequence = "\x1b]52;c;eA==\x07";
        let wrapped = format!("\x1bPtmux;{}\x1b\\", sequence.replace('\x1b', "\x1b\x1b"));
        assert_eq!(super::tmux_wrap(sequence, true), wrapped);
        assert_eq!(super::tmux_wrap(sequence, false), sequence);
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

    #[test]
    fn osc8_groups_wrapped_fragments_masks_popups_and_clears_stale() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let url: Arc<str> = Arc::from("https://example.com/long");
        let paint = shroom_ui::layout::Paint::fg(0x7ab4f5);
        let rows = vec![
            vec![shroom_ui::layout::link_run(
                "https://exam",
                paint,
                url.clone(),
            )],
            vec![shroom_ui::layout::link_run("ple.com/long", paint, url)],
        ];
        let spans = super::collect_links(&rows);
        assert_eq!(spans.len(), 2);
        assert_eq!(
            spans[0].id, spans[1].id,
            "wrapped pieces share one OSC 8 id"
        );

        let area = Rect::new(0, 0, 16, 4);
        let mut buf = Buffer::empty(area);
        buf.set_string(0, 0, "https://exam", super::style(paint));
        buf.set_string(0, 1, "ple.com/long", super::style(paint));

        let mask = [Rect::new(6, 0, 10, 1)];
        let (out, state) = super::osc8_overlay(
            &buf,
            area,
            &spans,
            &mask,
            &BTreeMap::new(),
            Some((0, 3)),
            false,
        );
        assert!(out.contains("\x1b]8;id=1;https://example.com/long\x1b\\"));
        assert!(
            out.ends_with("\x1b[4;1H"),
            "restores cursor to caret: {out:?}"
        );
        assert!(!state.contains_key(&(0, 6)), "masked cell excluded");
        assert!(state.contains_key(&(0, 0)));
        assert!(state.contains_key(&(1, 0)));

        // Next frame without links clears every previously linked cell.
        let (cleared, next_state) = super::osc8_overlay(&buf, area, &[], &[], &state, None, false);
        assert!(next_state.is_empty());
        assert!(cleared.starts_with("\x1b]8;;\x1b\\"));
        assert!(!cleared.contains("id=1"));
    }
}
