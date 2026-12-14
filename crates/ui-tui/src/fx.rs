//! Terminal-only effects, drawn with tachyonfx over the finished buffer:
//! popups unfold and dissolve, a scrim dims what is under a popup, the
//! "working" line shimmers, and a restart into a new build dissolves out and
//! coalesces back in.
//!
//! These are flourishes only. Everything that carries meaning moves in
//! shroom-ui's motion system, the same in both clients (AGENTS.md), and the
//! screen reads the same without any of this: `SHROOM_REDUCED_MOTION` (or
//! `NO_MOTION`) leaves just the scrim, at rest.

use std::time::{Duration, Instant};

use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Rect};
use ratatui::style::Color;
use tachyonfx::{Effect, EffectTimer, Interpolation, Motion, RefRect, fx};

use shroom_ui::NIGHT;

/// How dark the scrim gets: the window's Material scrim (black at 32 %).
const SCRIM: f32 = 0.32;
/// Opening and closing, ms: the motion system's dialog-in, and a little
/// quicker on the way out.
const OPEN_MS: u32 = 180;
const CLOSE_MS: u32 = 150;
/// One pass of the shimmer across the working line, ms.
const SHIMMER_MS: u32 = 1600;
/// The restart handoff, ms: out, then in.
const LEAVE_MS: u32 = 260;
const ARRIVE_MS: u32 = 320;
/// The longest step a frame may take: after a quiet spell the next effect
/// starts at its beginning, not halfway through.
const MAX_STEP: Duration = Duration::from_millis(34);

/// A popup as drawn last frame: where, and its cells (what a closing popup
/// dissolves from).
#[derive(Clone)]
struct Drawn {
    rect: Rect,
    cells: Vec<Cell>,
}

/// The running effects and what they need from frame to frame.
pub struct Effects {
    reduced: bool,
    last: Option<Instant>,
    /// The popup's rect, kept current so an opening follows a list that
    /// grows or shrinks under it.
    popup_rect: RefRect,
    drawn: Option<Drawn>,
    opening: Option<Effect>,
    closing: Option<Effect>,
    /// Scrim strength now, 0..1, heading for 1 while a popup is open.
    scrim: f32,
    busy_rect: RefRect,
    shimmer: Option<Effect>,
    handoff: Option<Effect>,
}

impl Effects {
    pub fn new(reduced: bool) -> Self {
        Self {
            reduced,
            last: None,
            popup_rect: RefRect::new(Rect::default()),
            drawn: None,
            opening: None,
            closing: None,
            scrim: 0.0,
            busy_rect: RefRect::new(Rect::default()),
            shimmer: None,
            handoff: None,
        }
    }

    /// Something is still moving: keep the frames coming.
    pub fn running(&self) -> bool {
        self.opening.is_some()
            // The shimmer moves on its own: it needs the quick frames too.
            || self.shimmer.is_some()
            || self.closing.is_some()
            || self.handoff.is_some()
            || (self.scrim > 0.0 && self.drawn.is_none())
            || (self.scrim < 1.0 && self.drawn.is_some())
    }

    /// A popup is still unfolding: its field's cursor waits until it has.
    pub fn opening(&self) -> bool {
        self.opening.is_some()
    }

    /// Something covers the transcript (a popup, or one on its way out):
    /// pictures, drawn outside the grid, would show through it.
    pub fn covering(&self) -> bool {
        self.drawn.is_some() || self.closing.is_some()
    }

    /// The screen coalesces in: the first frames after a restart.
    pub fn arrive(&mut self) {
        if !self.reduced {
            let timer = EffectTimer::from_ms(ARRIVE_MS, Interpolation::QuadOut);
            self.handoff = Some(fx::coalesce(timer));
        }
    }

    /// The screen dissolves out: the last frames before a restart.
    pub fn leave(&mut self) {
        if !self.reduced {
            let timer = EffectTimer::from_ms(LEAVE_MS, Interpolation::QuadIn);
            let fade = color(NIGHT.bg);
            self.handoff = Some(fx::parallel(&[
                fx::dissolve(timer),
                fx::fade_to(fade, fade, timer),
            ]));
        }
    }

    /// Run after the frame is drawn, popup and all: `popup` is the open
    /// one's box, `busy` the screen row of the working line.
    pub fn after(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        popup: Option<Rect>,
        busy: Option<u16>,
        now: Instant,
    ) {
        let step = self
            .last
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
            .min(MAX_STEP);
        self.last = Some(now);
        self.popups(buf, popup);
        self.dim(buf, popup, step);
        self.working(buf, area, busy);

        let step = tachyonfx::Duration::from(step);
        // The working line first: a popup's own effects go over it.
        run(&mut self.shimmer, step, buf, area);
        run(&mut self.closing, step, buf, area);
        run(&mut self.opening, step, buf, area);
        run(&mut self.handoff, step, buf, area);
    }

    /// Start opening and closing as popups come and go, and keep the open
    /// one's cells for when it goes.
    fn popups(&mut self, buf: &mut Buffer, popup: Option<Rect>) {
        let before = self.drawn.take();
        if let Some(rect) = popup {
            self.popup_rect.set(rect);
            // A list growing or shrinking as it filters is the same popup; a
            // card of another width taking its place is a new one.
            let fresh = before
                .as_ref()
                .is_none_or(|drawn| drawn.rect.width != rect.width);
            if fresh && !self.reduced {
                // A new popup unfolds top-down from a blank card, the way the
                // window's dialog-in does. One that replaces another (a card
                // over the picker) dissolves nothing: it just unfolds.
                let timer = EffectTimer::from_ms(OPEN_MS, Interpolation::QuadOut);
                let unfold = fx::sweep_in(
                    Motion::UpToDown,
                    rect.height.max(1),
                    0,
                    color(NIGHT.surface),
                    timer,
                );
                self.opening = Some(fx::dynamic_area(self.popup_rect.clone(), unfold));
                self.closing = None;
            }
            self.drawn = Some(Drawn {
                rect,
                cells: cells(buf, rect),
            });
        } else if let Some(drawn) = before {
            self.opening = None;
            if !self.reduced {
                self.closing = Some(dissolve_from(drawn));
            }
        }
    }

    /// Dim everything outside the popup, fading with it.
    fn dim(&mut self, buf: &mut Buffer, popup: Option<Rect>, step: Duration) {
        let target = if popup.is_some() { 1.0 } else { 0.0 };
        self.scrim = if self.reduced {
            target
        } else {
            let ms = if target > self.scrim {
                OPEN_MS
            } else {
                CLOSE_MS
            };
            let by = step.as_secs_f32() * 1000.0 / ms as f32;
            if target > self.scrim {
                (self.scrim + by).min(target)
            } else {
                (self.scrim - by).max(target)
            }
        };
        if self.scrim <= 0.0 {
            return;
        }
        // Eased, so it settles in rather than stopping dead.
        let t = SCRIM * Interpolation::QuadOut.alpha(self.scrim);
        let black = Color::Rgb(0, 0, 0);
        for pos in buf.area.positions() {
            if popup.is_some_and(|rect| rect.contains(pos)) {
                continue;
            }
            let cell = &mut buf[pos];
            cell.fg = mix(solid(cell.fg, NIGHT.text), black, t);
            cell.bg = mix(solid(cell.bg, NIGHT.bg), black, t);
        }
    }

    /// Keep the shimmer on the working word ("✻ thinking…") while it shows.
    fn working(&mut self, buf: &Buffer, area: Rect, busy: Option<u16>) {
        let word = busy.and_then(|row| working_word(buf, area, row));
        match word {
            Some(rect) if !self.reduced => {
                self.busy_rect.set(rect);
                if self.shimmer.is_none() {
                    self.shimmer = Some(fx::dynamic_area(self.busy_rect.clone(), shimmer()));
                }
            }
            _ => self.shimmer = None,
        }
    }
}

/// One step of an effect; gone once it is done.
fn run(slot: &mut Option<Effect>, step: tachyonfx::Duration, buf: &mut Buffer, area: Rect) {
    if let Some(effect) = slot.as_mut() {
        effect.process(step, buf, area);
        if effect.done() {
            *slot = None;
        }
    }
}

/// The working word on screen row `row`: from its first mark to the
/// parenthesis where the numbers start.
fn working_word(buf: &Buffer, area: Rect, row: u16) -> Option<Rect> {
    if row >= area.height {
        return None;
    }
    let y = area.y + row;
    let symbol = |x: u16| buf.cell(Position::new(x, y)).map_or(" ", Cell::symbol);
    let start = (area.x..area.right()).find(|&x| symbol(x) != " ")?;
    let end = (start..area.right())
        .find(|&x| symbol(x) == "(")
        .or_else(|| {
            (start..area.right())
                .rev()
                .find(|&x| symbol(x) != " ")
                .map(|x| x + 1)
        })
        .unwrap_or(area.right());
    (end > start).then(|| Rect::new(start, y, end - start, 1))
}

/// A soft band of light that runs across its area, over and over.
fn shimmer() -> Effect {
    let pass = EffectTimer::from_ms(SHIMMER_MS, Interpolation::Linear);
    let glow = color(NIGHT.text);
    fx::repeating(fx::effect_fn_buf((), pass, move |_, ctx, buf| {
        let area = ctx.area;
        let band = 4.0_f32;
        let width = f32::from(area.width);
        // From fully left of the word to fully right of it.
        let center = -band + ctx.alpha() * (width + 2.0 * band);
        for pos in area.positions() {
            let x = f32::from(pos.x - area.x);
            let lit = (1.0 - (x - center).abs() / band).max(0.0);
            if lit > 0.0
                && let Some(cell) = buf.cell_mut(pos)
            {
                cell.fg = mix(solid(cell.fg, NIGHT.text), glow, 0.7 * lit * lit);
            }
        }
    }))
}

/// A closed popup going away: its last cells, scattering into what is
/// under them while they fade toward it.
fn dissolve_from(drawn: Drawn) -> Effect {
    let timer = EffectTimer::from_ms(CLOSE_MS, Interpolation::QuadIn);
    fx::effect_fn_buf(drawn, timer, |drawn, ctx, buf| {
        let gone = ctx.alpha();
        let rect = drawn.rect.intersection(buf.area);
        for pos in rect.positions() {
            let at = usize::from(pos.y - drawn.rect.y) * usize::from(drawn.rect.width)
                + usize::from(pos.x - drawn.rect.x);
            let Some(was) = drawn.cells.get(at) else {
                continue;
            };
            if scatter(pos) < gone {
                continue; // this cell has gone: the screen under it shows
            }
            let under = solid(buf[pos].bg, NIGHT.bg);
            let mut cell = was.clone();
            cell.fg = mix(solid(cell.fg, NIGHT.text), under, gone);
            cell.bg = mix(solid(cell.bg, NIGHT.surface), under, gone);
            buf[pos] = cell;
        }
    })
}

/// A fixed pseudo-random 0..1 per cell: the order cells scatter in.
fn scatter(pos: Position) -> f32 {
    let mut h =
        u32::from(pos.x).wrapping_mul(0x9E37_79B1) ^ u32::from(pos.y).wrapping_mul(0x85EB_CA77);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    (h & 0xFFFF) as f32 / 65535.0
}

fn cells(buf: &Buffer, rect: Rect) -> Vec<Cell> {
    let rect = rect.intersection(buf.area);
    rect.positions().map(|pos| buf[pos].clone()).collect()
}

fn color(rgb: u32) -> Color {
    Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

/// A cell colour as RGB: the terminal's default stands for the theme's.
fn solid(c: Color, default: u32) -> Color {
    match c {
        Color::Rgb(..) => c,
        Color::Reset => color(default),
        other => {
            use tachyonfx::ToRgbComponents;
            let (r, g, b) = other.to_rgb();
            Color::Rgb(r, g, b)
        }
    }
}

fn mix(a: Color, b: Color, t: f32) -> Color {
    let (Color::Rgb(r0, g0, b0), Color::Rgb(r1, g1, b1)) = (a, b) else {
        return a;
    };
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color::Rgb(lerp(r0, r1), lerp(g0, g1), lerp(b0, b1))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect::new(0, 0, 30, 10);
    const BOX: Rect = Rect::new(5, 2, 20, 6);

    /// A screen of dots with a popup of 'P's (on the surface colour).
    fn screen(popup: bool) -> Buffer {
        let mut buf = Buffer::empty(AREA);
        for pos in AREA.positions() {
            let cell = &mut buf[pos];
            cell.set_symbol(".");
            cell.fg = color(NIGHT.text);
            cell.bg = color(NIGHT.bg);
        }
        if popup {
            for pos in BOX.positions() {
                let cell = &mut buf[pos];
                cell.set_symbol("P");
                cell.bg = color(NIGHT.surface);
            }
        }
        buf
    }

    fn text(buf: &Buffer, rect: Rect) -> String {
        rect.positions()
            .map(|pos| buf[pos].symbol().to_string())
            .collect()
    }

    /// Frames every 16 ms from `start`; returns the last buffer.
    fn frames(fx: &mut Effects, start: Instant, from: u32, to: u32, popup: bool) -> Buffer {
        let mut buf = screen(popup);
        for i in from..=to {
            buf = screen(popup);
            let at = start + Duration::from_millis(u64::from(i) * 16);
            fx.after(&mut buf, AREA, popup.then_some(BOX), None, at);
        }
        buf
    }

    #[test]
    fn a_popup_unfolds_from_a_blank_card_and_ends_exactly_drawn() {
        let mut fx = Effects::new(false);
        let start = Instant::now();
        frames(&mut fx, start, 0, 0, false);
        let first = frames(&mut fx, start, 1, 1, true);
        // Not drawn yet at the bottom: its cells still the blank card.
        let bottom = Position::new(BOX.x + 3, BOX.bottom() - 1);
        assert_eq!(first[bottom].fg, color(NIGHT.surface));
        assert!(fx.running());
        let last = frames(&mut fx, start, 2, 20, true);
        assert!(!fx.running(), "settles");
        assert_eq!(
            text(&last, BOX),
            "P".repeat(usize::from(BOX.width * BOX.height))
        );
        // The scrim stays while the popup is open, the popup itself clean.
        assert_ne!(last[(0, 0)].bg, color(NIGHT.bg));
        assert_eq!(last[(BOX.x, BOX.y)].bg, color(NIGHT.surface));
    }

    #[test]
    fn a_closed_popup_dissolves_into_the_screen_under_it() {
        let mut fx = Effects::new(false);
        let start = Instant::now();
        frames(&mut fx, start, 0, 20, true);
        let first = frames(&mut fx, start, 21, 21, false);
        assert!(
            text(&first, BOX).contains('P'),
            "still there as it starts to go"
        );
        assert!(fx.covering());
        let mut seen = usize::MAX;
        for i in 22..40 {
            let buf = frames(&mut fx, start, i, i, false);
            let left = text(&buf, BOX).matches('P').count();
            assert!(left <= seen, "cells only ever go: {left} after {seen}");
            seen = left;
        }
        assert_eq!(seen, 0);
        assert!(!fx.running() && !fx.covering());
        let last = frames(&mut fx, start, 40, 40, false);
        assert_eq!(last, screen(false), "exactly the screen, scrim gone too");
    }

    #[test]
    fn reduced_motion_keeps_only_a_still_scrim() {
        let mut fx = Effects::new(true);
        let start = Instant::now();
        let open = frames(&mut fx, start, 0, 0, true);
        assert_eq!(
            text(&open, BOX),
            "P".repeat(usize::from(BOX.width * BOX.height))
        );
        assert_ne!(open[(0, 0)].bg, color(NIGHT.bg), "dimmed at once");
        let closed = frames(&mut fx, start, 1, 1, false);
        assert_eq!(closed, screen(false));
        assert!(!fx.running());
    }

    #[test]
    fn the_shimmer_lights_the_working_word_only() {
        let mut fx = Effects::new(false);
        let mut buf = Buffer::empty(AREA);
        let line = "  ✻ thinking… (3s · esc to stop)";
        buf.set_string(
            0,
            4,
            line,
            ratatui::style::Style::new().fg(color(NIGHT.dim)),
        );
        let word = working_word(&buf, AREA, 4).expect("the word");
        assert_eq!((word.x, word.width), (2, 12));
        let start = Instant::now();
        let mut lit = std::collections::HashSet::new();
        for i in 0..120 {
            let mut frame = buf.clone();
            fx.after(
                &mut frame,
                AREA,
                None,
                Some(4),
                start + Duration::from_millis(i * 16),
            );
            for x in 0..AREA.width {
                if frame[(x, 4)].fg != buf[(x, 4)].fg {
                    lit.insert(x);
                }
            }
            assert_eq!(text(&frame, AREA), text(&buf, AREA), "text never changes");
        }
        assert!(
            lit.iter().all(|x| (2..14).contains(x)),
            "only the word: {lit:?}"
        );
        assert!(lit.len() > 6, "the band runs across it: {lit:?}");
        // Gone with the line.
        let mut frame = buf.clone();
        fx.after(&mut frame, AREA, None, None, start + Duration::from_secs(3));
        assert_eq!(frame, buf);
    }

    #[test]
    fn a_restart_dissolves_out_and_coalesces_in() {
        let mut fx = Effects::new(false);
        let start = Instant::now();
        fx.leave();
        // The app restarts as soon as it stops: its last frame is the one
        // the effect ended in.
        let mut buf = screen(false);
        for i in 0..30 {
            buf = screen(false);
            fx.after(
                &mut buf,
                AREA,
                None,
                None,
                start + Duration::from_millis(i * 16),
            );
            if !fx.running() {
                break;
            }
        }
        assert!(!fx.running());
        assert!(
            !text(&buf, AREA).contains('.'),
            "all gone: {}",
            text(&buf, AREA)
        );
        let mut fx = Effects::new(false);
        fx.arrive();
        let mut first = screen(false);
        fx.after(&mut first, AREA, None, None, start);
        assert!(
            text(&first, AREA).matches('.').count() < 30,
            "starts (nearly) empty"
        );
        for i in 1..40 {
            buf = screen(false);
            fx.after(
                &mut buf,
                AREA,
                None,
                None,
                start + Duration::from_millis(i * 16),
            );
        }
        assert_eq!(buf, screen(false), "ends exactly drawn");
    }
}
