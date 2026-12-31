use std::{collections::BTreeMap, fmt::Write, time::Duration};

use anyhow::{Context, Result, ensure};
use tokio::time::Instant;
use unicode_width::UnicodeWidthChar;

use crate::{
    grid::{Grid, Row, draw},
    predict::Prediction,
    terminal::{HISTORY_ROWS, MAX_FRAMES, MAX_PLAIN, Meta, Page, Size, Update},
    tty::{self, Tty},
};

pub struct Display {
    pub tty: Tty,
    pub size: Size,
    pub prediction: Prediction,
    pub sent: u64,
    // the last key that could end the line being typed
    ended: u64,
    pub lines: u64,
    // later lines that this side has seen, by their number
    seen: BTreeMap<u64, String>,
    pub filtered: u64,
    pub serial: u64,
    view: Option<(Grid, Meta)>,
    // state from the last ordered update, which the next one refers to
    ordered: Option<Meta>,
    catchup: Option<Catchup>,
    fresh: bool,
    note: Option<(String, Instant)>,
}

// keep the reliable base while displaying a more recent, self-contained view
struct Catchup {
    through: u64,
    sample: u64,
    base: Option<Grid>,
}

fn position(s: &mut String, row: u16, col: u16) {
    let _ = write!(s, "\x1b[{};{}H", row + 1, col + 1);
}

fn fit(s: &mut String, text: &str, width: u16) {
    let mut left = usize::from(width);
    for c in text.chars().filter(|c| !c.is_control()) {
        let Some(n) = left.checked_sub(c.width().unwrap_or(1)) else {
            break;
        };
        left = n;
        s.push(c);
    }
}

fn line(s: &mut String, i: u16, row: &Row, cols: u16, width: u16) {
    position(s, i, 0);
    s.push_str("\x1b[0m\x1b[2K");
    if cols <= width {
        s.push_str(&row.ansi());
    } else {
        fit(s, &row.plain(), width);
    }
}

fn mode(s: &mut String, id: u16, on: bool) {
    if id != 0 {
        let _ = write!(s, "\x1b[?{id}{}", if on { 'h' } else { 'l' });
    }
}

fn modes(s: &mut String, previous: Option<&Meta>, m: &Meta) {
    if let Some(old) = previous {
        if old.mouse != m.mouse {
            mode(s, old.mouse, false);
        }
        if old.encoding != m.encoding {
            mode(s, old.encoding, false);
        }
    }
    if previous.is_none_or(|old| old.mouse != m.mouse) {
        mode(s, m.mouse, true);
    }
    if previous.is_none_or(|old| old.encoding != m.encoding) {
        mode(s, m.encoding, true);
    }
    if previous.is_none_or(|old| old.cursor_keys != m.cursor_keys) {
        mode(s, 1, m.cursor_keys);
    }
    if previous.is_none_or(|old| old.paste != m.paste) {
        mode(s, 2004, m.paste);
    }
    if previous.is_none_or(|old| old.keypad != m.keypad) {
        s.push_str(if m.keypad { "\x1b=" } else { "\x1b>" });
    }
    if previous.is_none_or(|old| old.shape != m.shape) {
        let _ = write!(s, "\x1b[{} q", m.shape);
    }
}

const BEGIN: &str = "\x1b[?2026h\x1b[?25l\x1b[?7l";
const END: &str = "\x1b[0m\x1b[?7h\x1b[?2026l";

impl Display {
    pub fn new(tty: Tty, size: Size, enabled: bool) -> Self {
        Self {
            tty,
            size,
            prediction: Prediction::new(enabled),
            sent: 0,
            ended: 0,
            lines: 0,
            seen: BTreeMap::new(),
            filtered: 0,
            serial: 0,
            view: None,
            ordered: None,
            catchup: None,
            fresh: true,
            note: None,
        }
    }

    pub async fn reconnected(&mut self) -> Result<()> {
        // the program may have left mouse tracking or a keypad mode while
        // offline. the new snapshot has no previous modes to turn off
        self.tty.draw(tty::RESET).await?;
        self.tty.discard_offline_input()?;
        self.size = tty::size()?;
        self.prediction.clear(0);
        self.view = None;
        self.ordered = None;
        self.catchup = None;
        self.sent = 0;
        self.ended = 0;
        self.serial = 0;
        self.note = None;
        Ok(())
    }

    pub fn controls(&self) -> bool {
        self.view.as_ref().is_none_or(|(_, m)| m.control)
    }

    // the program reads a line that must not be shown, such as a password, and
    // nothing typed here can have finished that line
    pub fn concealed(&self) -> bool {
        self.view
            .as_ref()
            .is_some_and(|(_, m)| m.control && m.secret && m.input >= self.ended)
    }

    /// A shell waits at its prompt and has seen every key, so nothing is due.
    pub fn resting(&self) -> bool {
        let view = self.view.as_ref();
        view.is_some_and(|(_, m)| m.editor && m.input == self.sent)
    }

    pub fn catching_up(&self) -> bool {
        self.catchup.is_some()
    }

    pub fn ahead(&self) -> bool {
        let view = self.view.as_ref();
        view.is_some_and(|(_, m)| self.prediction.ahead(m))
    }

    pub fn unread(&self) -> u64 {
        self.view
            .as_ref()
            .filter(|(_, m)| !m.alt)
            .map_or(0, |(_, m)| m.lines.saturating_sub(self.lines))
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.prediction
            .deadline()
            .into_iter()
            .chain(self.note.as_ref().map(|n| n.1))
            .min()
    }

    pub async fn expire(&mut self) -> Result<()> {
        let now = Instant::now();
        if self.prediction.deadline().is_some_and(|t| t <= now) {
            self.prediction.clear(self.sent);
        }
        if self.note.as_ref().is_some_and(|n| n.1 <= now) {
            self.note = None;
        }
        self.redraw().await
    }

    pub async fn silent(&mut self, seq: u64) -> Result<()> {
        ensure!(seq <= self.sent, "unexpected terminal input position");
        let shown = self.prediction.visible();
        self.prediction.silent(seq, self.sent);
        if shown && !self.prediction.visible() {
            self.redraw().await?;
        }
        Ok(())
    }

    pub async fn note(&mut self, text: impl Into<String>) -> Result<()> {
        self.note = Some((text.into(), Instant::now() + Duration::from_secs(4)));
        if self.covered() {
            self.prediction.clear(self.sent);
        }
        self.redraw().await
    }

    // a note is hiding the row with the cursor
    fn covered(&self) -> bool {
        self.note.is_some()
            && self
                .view
                .as_ref()
                .is_some_and(|(_, m)| m.row + 1 >= self.size.rows)
    }

    pub async fn resize(&mut self) -> Result<Size> {
        self.size = tty::size()?;
        self.prediction.clear(self.sent);
        self.redraw().await?;
        Ok(self.size)
    }

    /// Returns whether all of it is already on the screen.
    pub async fn key(&mut self, bytes: &[u8], paste: bool) -> Result<bool> {
        self.sent += 1;
        if !tty::edits_line(bytes) {
            self.ended = self.sent;
        }
        let prior = self.prediction.visible();
        let mut shown = false;
        let Some((g, m)) = &self.view else {
            self.prediction.clear(self.sent);
            return Ok(false);
        };
        if m.size != self.size || self.covered() {
            self.prediction.clear(self.sent);
        } else if paste {
            self.prediction.paste(self.sent, m);
        } else {
            shown = self.prediction.key(self.sent, bytes, g, m);
        }
        if self.prediction.visible() || prior {
            let mut out = String::from(BEGIN);
            line(
                &mut out,
                m.row,
                &g.rows[usize::from(m.row)],
                g.cols,
                self.size.cols,
            );
            self.finish(&mut out, g, m);
            self.tty.draw(&out).await?;
        }
        Ok(shown)
    }

    fn finish(&self, out: &mut String, g: &Grid, m: &Meta) {
        let mut col = m.col;
        if let Some(overlay) = self.prediction.overlay(g, m) {
            position(out, overlay.row, overlay.start as u16);
            out.push_str(&draw(&overlay.cells));
            col = overlay.caret as u16;
        }
        let hint =
            self.note.as_ref().map(|n| n.0.as_str()).or_else(|| {
                (!m.control).then_some("doras  viewing only   Ctrl-] t to take control")
            });
        if let Some(text) = hint {
            position(out, self.size.rows - 1, 0);
            out.push_str("\x1b[0;7m\x1b[2K");
            fit(out, text, self.size.cols);
        }
        if m.row < self.size.rows && col < self.size.cols {
            position(out, m.row, col);
            if !m.hidden && m.control {
                mode(out, 25, true);
            }
        }
        out.push_str(END);
    }

    fn paint(
        &self,
        out: &mut String,
        grid: &Grid,
        m: &Meta,
        old: Option<&(Grid, Meta)>,
        undo: bool,
    ) {
        let reset =
            old.is_none_or(|(_, p)| p.alt != m.alt || p.size != m.size || p.control != m.control);
        if reset {
            // erase by line. several terminals save the screen to scrollback
            // on a full clear, which would duplicate history on each repaint
            out.push_str("\x1b[0m");
            for i in m.size.rows..self.size.rows {
                position(out, i, 0);
                out.push_str("\x1b[2K");
            }
        }
        modes(out, old.map(|(_, m)| m), m);
        for i in 0..m.size.rows.min(self.size.rows) {
            let at = usize::from(i);
            let changed = reset
                || old.is_none_or(|(g, p)| g.rows[at] != grid.rows[at] || (undo && i == p.row));
            if changed {
                line(out, i, &grid.rows[at], grid.cols, self.size.cols);
            }
        }
        if old.is_some_and(|(_, p)| p.bells < m.bells) {
            out.push('\x07');
        }
        self.finish(out, grid, m);
    }

    pub async fn redraw(&self) -> Result<()> {
        let mut out = String::from(BEGIN);
        if let Some((g, m)) = &self.view {
            self.paint(&mut out, g, m, None, false);
        } else {
            if let Some((text, _)) = &self.note {
                position(&mut out, self.size.rows - 1, 0);
                out.push_str("\x1b[0;7m\x1b[2K");
                fit(&mut out, text, self.size.cols);
            }
            out.push_str(END);
        }
        self.tty.draw(&out).await?;
        Ok(())
    }

    pub async fn refresh(&mut self, through: u64, sample: u64, screen: Update) -> Result<()> {
        if through < self.serial
            || through - self.serial > MAX_FRAMES as u64
            || self
                .catchup
                .as_ref()
                .is_some_and(|c| through < c.through || sample <= c.sample)
        {
            return Ok(());
        }
        let (m, _) = screen.head.unpack(None)?;
        ensure!(m.input <= self.sent, "unexpected terminal input position");
        let patch = screen.changes.unpack(MAX_PLAIN)?;
        let grid = Grid::apply(None, patch, m.size.rows, m.size.cols)?;
        let base = match self.catchup.take() {
            Some(c) => c.base,
            None => self.view.as_ref().map(|(g, _)| g.clone()),
        };
        self.catchup = Some(Catchup {
            through,
            sample,
            base,
        });
        self.advance(grid, m).await
    }

    pub async fn frame(&mut self, update: Update) -> Result<()> {
        let (m, kept) = update.head.unpack(self.ordered.as_ref())?;
        ensure!(m.input <= self.sent, "unexpected terminal frame");
        let serial = self.serial + 1;
        let patch = update.changes.unpack(MAX_PLAIN)?;
        let base = match &self.catchup {
            Some(c) => c.base.as_ref(),
            None => self.view.as_ref().map(|v| &v.0),
        };
        let rows = base.map_or(&[][..], |grid| &grid.rows);
        let kept = rows
            .get(..usize::try_from(kept)?)
            .context("invalid number of kept rows")?;
        let first = self.ordered.map_or(0, |old| old.lines);
        let known = (first..).zip(kept).filter(|(at, _)| *at >= self.lines);
        self.seen.extend(known.map(|(at, row)| (at, row.plain())));
        self.ordered = Some(m);
        let grid = Grid::apply(base, patch, m.size.rows, m.size.cols)?;
        self.serial = serial;
        if let Some(c) = &mut self.catchup {
            if serial <= c.through {
                c.base = Some(grid);
                return Ok(());
            }
            self.catchup = None;
        }
        self.advance(grid, m).await
    }

    // a catch-up sample is newer than the last picture and carries the same
    // context as an ordered frame, so both must pass the same comparison
    async fn advance(&mut self, grid: Grid, m: Meta) -> Result<()> {
        let undo = self.prediction.visible();
        let old = self.view.as_ref().map(|(grid, meta)| (grid, meta));
        self.prediction.reconcile(self.sent, old, (&grid, &m));
        self.present(grid, m, undo).await
    }

    async fn present(&mut self, grid: Grid, m: Meta, undo: bool) -> Result<()> {
        let mut out = String::new();
        if self.tty.alt != m.alt {
            mode(&mut out, 1049, m.alt);
            self.tty.alt = m.alt;
        }
        out.push_str(BEGIN);
        if self.fresh && !m.alt {
            // move the visible local shell into normal scrollback before the
            // first snapshot takes over. reconnect replaces the old view in place
            position(&mut out, self.size.rows - 1, 0);
            out.extend(std::iter::repeat_n('\n', usize::from(self.size.rows)));
            self.fresh = false;
        }
        self.paint(&mut out, &grid, &m, self.view.as_ref(), undo);
        self.tty.draw(&out).await?;
        self.view = Some((grid, m));
        Ok(())
    }

    /// Whether the next line for scrollback was on this screen before.
    pub fn scrolled(&self) -> bool {
        self.seen.contains_key(&self.lines)
    }

    /// Where a page from the host can stop. Short runs of known lines are not
    /// worth another round trip, unless nothing comes after them.
    pub fn missing(&self) -> u64 {
        let end = self.ordered.map_or(0, |m| m.lines);
        let (mut start, mut next) = (0, 0);
        for &at in self.seen.keys() {
            if at != next {
                start = at;
            }
            next = at + 1;
            if next == end || next - start >= HISTORY_ROWS as u64 / 2 {
                return start;
            }
        }
        u64::MAX
    }

    /// Move lines into scrollback: a page from the host, if there is one, and
    /// the known lines that follow it.
    pub async fn history(&mut self, page: Option<Page>) -> Result<()> {
        let page = page.unwrap_or(Page {
            start: self.lines,
            lines: vec![],
        });
        ensure!(
            page.start >= self.lines && page.lines.len() <= HISTORY_ROWS,
            "invalid history offset"
        );
        let Some((g, m)) = &self.view else {
            return Ok(());
        };
        if m.alt {
            return Ok(());
        }
        let mut out = String::from(BEGIN);
        let mut push = |line: &str| {
            out.push_str("\x1b[H\x1b[0m\x1b[2K");
            fit(&mut out, line, self.size.cols);
            position(&mut out, self.size.rows - 1, 0);
            out.push('\n');
        };
        if page.start > self.lines {
            push(&format!(
                "[doras: {} earlier rows expired]",
                page.start - self.lines
            ));
        }
        for row in &page.lines {
            ensure!(!row.chars().any(char::is_control), "invalid history text");
            push(row);
        }
        self.lines = page
            .start
            .checked_add(page.lines.len() as u64)
            .context("history overflow")?;
        while let Some(row) = self.seen.remove(&self.lines) {
            push(&row);
            self.lines += 1;
        }
        self.seen = self.seen.split_off(&self.lines);
        self.paint(&mut out, g, m, None, false);
        self.tty.draw(&out).await?;
        Ok(())
    }
}
