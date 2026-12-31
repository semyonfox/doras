//! Local edits are a view over the last host screen. They never enter its grid.

use std::{collections::VecDeque, time::Duration};
use tokio::time::Instant;
use unicode_width::UnicodeWidthChar;

use crate::{
    grid::{Cell, Grid, Style},
    terminal::Meta,
};

const MAX_EDITS: usize = 64;
// past this delay an unconfirmed letter is worth marking as one
const NOTICEABLE: Duration = Duration::from_millis(80);
// a busy program can draw something else before it gets to a key
const PATIENCE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Char(char),
    Back,
    Left,
    Right,
}

impl Key {
    // everything in one read, or nothing if any of it has an unknown effect
    fn parse(bytes: &[u8]) -> Option<Vec<Self>> {
        let mut text = std::str::from_utf8(bytes).ok()?;
        let mut keys = Vec::new();
        while let Some(c) = text.chars().next() {
            let arrow = |end| {
                text.strip_prefix("\x1b[")
                    .or(text.strip_prefix("\x1bO"))
                    .and_then(|rest| rest.strip_prefix(end))
            };
            let (key, rest) = match c {
                '\x7f' => (Self::Back, &text[1..]),
                '\x1b' => match (arrow('C'), arrow('D')) {
                    (Some(rest), _) => (Self::Right, rest),
                    (_, Some(rest)) => (Self::Left, rest),
                    _ => return None,
                },
                c if !c.is_control() && c.width() == Some(1) => {
                    (Self::Char(c), &text[c.len_utf8()..])
                }
                _ => return None,
            };
            keys.push(key);
            text = rest;
        }
        (keys.len() <= MAX_EDITS).then_some(keys)
    }

    // a hidden field can draw one of these for any key, so seeing it back
    // proves nothing
    fn proof(self) -> bool {
        matches!(self, Self::Char(c) if !c.is_whitespace() && !"*.#-_\u{b7}".contains(c))
    }
}

pub fn letter(bytes: &[u8]) -> bool {
    matches!(Key::parse(bytes).as_deref(), Some([Key::Char(_)]))
}

/// What a key that can't be drawn early means for the letters after it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Other {
    // moves or edits within the current input
    Editing,
    // completes, scrolls or opens something, but starts no program by itself
    Asking,
    // submits the line, so the next reader could be a password prompt
    Submit,
    Unknown,
}

impl Other {
    fn of(bytes: &[u8]) -> Self {
        match bytes {
            [1 | 2 | 5 | 6 | 11 | 21 | 23 | 25] | b"\x1b[A" | b"\x1b[B" | b"\x1bOA" | b"\x1bOB" => {
                Self::Editing
            }
            b"\t" | [12] => Self::Asking,
            b"\r" | b"\n" | [3] => Self::Submit,
            _ => Self::Unknown,
        }
    }
}

struct Edit {
    seq: u64,
    key: Key,
    sent: Option<Instant>,
    // when a screen drawn after the host wrote this key arrived
    answered: Option<Instant>,
    shown: bool,
}

pub struct Overlay {
    pub row: u16,
    pub start: usize,
    pub cells: Vec<Cell>,
    pub caret: usize,
}

/// The row being edited, one cell per column.
#[derive(Clone)]
struct Line {
    cells: Vec<Cell>,
    // text between these two columns can be edited
    start: usize,
    end: usize,
    caret: usize,
    // columns that no longer match the host's screen
    from: usize,
    to: usize,
    style: Style,
    // some programs hide the real cursor and paint their own
    painted: bool,
}

fn blank(cell: &Cell) -> bool {
    cell.text == " "
}

fn border(cell: &Cell) -> bool {
    matches!(
        cell.text.chars().next(),
        Some('|' | '\u{2500}'..='\u{259f}')
    )
}

impl Line {
    // unconfirmed text to the right, such as a suggestion or a placeholder
    fn aside(&self) -> usize {
        let mut end = self.end;
        while end < self.cells.len()
            && !border(&self.cells[end])
            && !(blank(&self.cells[end]) && self.cells.get(end + 1).is_none_or(blank))
        {
            end += 1;
        }
        end
    }

    fn erase(&mut self, from: usize, to: usize) {
        for cell in &mut self.cells[from..to] {
            *cell = Cell {
                style: cell.style.background(),
                text: " ".into(),
            };
        }
        self.to = self.to.max(to);
    }

    /// Leaves the line alone and returns false if the result can't be known.
    fn apply(&mut self, key: Key, limit: Option<usize>, underline: bool) -> bool {
        let caret = self.caret;
        match key {
            Key::Char(c) => {
                if self.end + 2 >= self.cells.len()
                    || limit.is_some_and(|limit| self.end >= limit)
                    || border(&self.cells[self.end])
                    || border(&self.cells[self.end + 1])
                {
                    return false;
                }
                let new = Cell {
                    style: if underline {
                        self.style.underlined()
                    } else {
                        self.style
                    },
                    text: c.into(),
                };
                if blank(&self.cells[self.end]) {
                    self.cells.remove(self.end);
                    self.cells.insert(caret, new);
                } else if self.end == caret {
                    // accept a suggestion letter by letter, or type over it
                    let aside = self.aside();
                    if self.cells[caret].text != new.text {
                        self.erase(caret, aside);
                    }
                    self.cells[caret] = new;
                } else {
                    return false;
                }
                self.from = self.from.min(caret);
                self.caret += 1;
                self.end += 1;
                self.to = self.to.max(self.end);
            }
            Key::Back => {
                if caret <= self.start || self.cells[caret - 1].text.is_empty() {
                    return false;
                }
                if self.end == caret {
                    self.erase(caret, self.aside());
                }
                let old = self.cells.remove(caret - 1);
                self.cells.insert(
                    self.end - 1,
                    Cell {
                        style: old.style.background(),
                        text: " ".into(),
                    },
                );
                self.from = self.from.min(caret - 1);
                self.to = self.to.max(self.end);
                self.caret -= 1;
                self.end -= 1;
            }
            Key::Left if caret > self.start && !self.cells[caret - 1].text.is_empty() => {
                self.caret -= 1;
            }
            Key::Right if caret < self.end && !self.cells[caret + 1].text.is_empty() => {
                self.caret += 1;
            }
            Key::Left | Key::Right => return false,
        }
        true
    }

    fn same(&self, other: &Self, from: usize) -> bool {
        self.caret == other.caret
            && (from..self.end).all(|i| self.cells[i].text == other.cells[i].text)
    }

    // an input box moves the word being typed to a new row when it no longer
    // fits. returns where that word starts
    fn wrapped(&self, after: &Self) -> Option<usize> {
        if self.caret != self.end {
            return None;
        }
        let typed = self.cells[self.start..self.caret].iter().rev();
        let shown = after.cells[..after.caret].iter().rev();
        let word = typed
            .zip(shown)
            .take_while(|(a, b)| a.text == b.text && !blank(a))
            .count();
        let start = after.caret - word;
        let empty = |cell: &Cell| !cell.text.chars().any(char::is_alphanumeric);
        (word > 0 && self.caret > after.caret + 8 && after.cells[..start].iter().all(empty))
            .then_some(start)
    }
}

/// What is known about the input line around the host's cursor.
#[derive(Clone, Copy, Default)]
struct Anchor {
    // where the editable text begins on this row
    home: Option<(u16, usize)>,
    // confirmed text to the right of the cursor
    right: usize,
}

pub struct Prediction {
    pub enabled: bool,
    pub shown: usize,
    pub matched: usize,
    pub withdrawn: usize,
    // the program has echoed what was typed since the last key that could
    // have moved the input somewhere else
    trusted: bool,
    edits: VecDeque<Edit>,
    // visible edits typed before enter or another key that cannot be predicted
    held: VecDeque<Edit>,
    // screens from before this input cannot be compared with later keys
    barrier: u64,
    // no submitted line is still on its way to the host
    settled: bool,
    // the prompt count from before the newest submitted line, unless other
    // input is in flight that could reach a program first
    prompts: Option<u64>,
    anchor: Anchor,
    held_at: Anchor,
    // the column where the program last wrapped a word
    limit: Option<usize>,
    echo: Option<Duration>,
    // how many echoes in a row brought the typed letters and nothing else
    plain: usize,
}

impl Prediction {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            shown: 0,
            matched: 0,
            withdrawn: 0,
            trusted: false,
            edits: VecDeque::new(),
            held: VecDeque::new(),
            barrier: 0,
            settled: false,
            prompts: None,
            anchor: Anchor::default(),
            held_at: Anchor::default(),
            limit: None,
            echo: None,
            plain: 0,
        }
    }

    fn oldest(&self) -> Option<&Edit> {
        self.held.front().or(self.edits.front())
    }

    /// When to stop believing a guess that the program has had time to draw.
    /// The network's delay says nothing about that.
    pub fn deadline(&self) -> Option<Instant> {
        self.oldest()?.answered.map(|at| at + PATIENCE)
    }

    /// The host has seen nothing drawn since it wrote this key.
    pub fn silent(&mut self, seq: u64, through: u64) {
        if self.oldest().is_some_and(|e| e.seq <= seq) {
            self.clear(through);
        }
    }

    /// Everything typed so far is on its way. Letters can wait here for a while.
    pub fn sent(&mut self) {
        let now = Instant::now();
        for edit in &mut self.edits {
            edit.sent.get_or_insert(now);
        }
    }

    /// The program only echoes letters, so it has no use for them yet. Others
    /// answer each one with a menu, a suggestion or colours.
    pub fn plain(&self) -> bool {
        self.plain >= 3
    }

    pub fn visible(&self) -> bool {
        !self.held.is_empty() || self.edits.front().is_some_and(|e| e.shown)
    }

    pub fn clear(&mut self, through: u64) {
        self.withdrawn += self.held.len();
        self.held.clear();
        self.withdrawn += self.edits.iter().filter(|e| e.shown).count();
        self.edits.clear();
        self.trusted = false;
        self.settled = false;
        self.prompts = None;
        self.anchor = Anchor::default();
        self.barrier = through;
    }

    // this key's effect is unknown. leave visible text alone until the host
    // draws the result, and trust nothing typed after it
    fn hold(&mut self, through: u64, key: Other, meta: &Meta) {
        if self.held.is_empty() && self.visible() {
            self.held = std::mem::take(&mut self.edits);
            self.held_at = self.anchor;
        }
        self.withdrawn += self.edits.iter().filter(|e| e.shown).count();
        self.edits.clear();
        self.trusted = false;
        self.anchor.right = 0;
        self.barrier = through;
        if key == Other::Submit {
            self.prompts = self.settled.then_some(meta.prompts);
            self.anchor.home = None;
        } else if key != Other::Editing || !self.settled {
            self.prompts = None;
        }
        self.settled &= matches!(key, Other::Editing | Other::Asking);
    }

    fn read(at: Anchor, grid: &Grid, meta: &Meta) -> Option<Line> {
        let (caret, cols) = (usize::from(meta.col), usize::from(meta.size.cols));
        if !meta.raw || !meta.control || caret + 1 >= cols {
            return None;
        }
        let mut cells = grid.rows.get(usize::from(meta.row))?.cells();
        cells.resize(
            cols,
            Cell {
                text: " ".into(),
                ..Cell::default()
            },
        );
        let painted = meta.hidden && cells[caret].style.inverse();
        if painted {
            cells[caret].style.set_inverse(false);
        }
        let start = match at.home {
            Some((row, start)) if row == meta.row => start.min(caret),
            _ => caret,
        };
        let style = if caret > start {
            cells[caret - 1].style
        } else {
            cells[caret].style.background()
        };
        // text after the cursor belongs to the input if the cursor has been
        // there, or if it looks like what was typed before it
        let mut end = caret;
        while end + 1 < cols
            && (end < caret + at.right
                || (caret > start
                    && !border(&cells[end])
                    && if blank(&cells[end]) {
                        !blank(&cells[end + 1]) && cells[end + 1].style == style
                    } else {
                        cells[end].style == style
                    }))
        {
            end += 1;
        }
        Some(Line {
            cells,
            start,
            end,
            caret,
            from: cols,
            to: 0,
            style,
            painted,
        })
    }

    fn underline(&self) -> bool {
        self.echo.is_none_or(|echo| echo > NOTICEABLE)
    }

    fn predict(
        &self,
        edits: &VecDeque<Edit>,
        at: Anchor,
        grid: &Grid,
        meta: &Meta,
    ) -> Option<Line> {
        let mut line = Self::read(at, grid, meta)?;
        edits
            .iter()
            .all(|e| line.apply(e.key, self.limit, self.underline()))
            .then_some(line)
    }

    pub fn paste(&mut self, seq: u64, meta: &Meta) {
        self.hold(seq, Other::Unknown, meta);
    }

    /// Returns whether all of it is drawn already.
    pub fn key(&mut self, seq: u64, bytes: &[u8], grid: &Grid, meta: &Meta) -> bool {
        if !self.enabled || !meta.raw || !meta.control {
            self.clear(seq);
            return false;
        }
        let keys = Key::parse(bytes);
        let Some(keys) = keys.filter(|keys| self.edits.len() + keys.len() <= MAX_EDITS) else {
            self.hold(seq, Other::of(bytes), meta);
            return false;
        };
        // behind the barrier the cursor is unknown. remember the letters unseen
        // so that an echo can restore trust while the user keeps typing
        let known = self.barrier <= meta.input;
        let mut line = known
            .then(|| self.predict(&self.edits, self.anchor, grid, meta))
            .flatten();
        for key in keys {
            if known
                && !line
                    .as_mut()
                    .is_some_and(|line| line.apply(key, self.limit, self.underline()))
            {
                self.hold(seq, Other::Asking, meta);
                return false;
            }
            self.shown += usize::from(self.trusted);
            self.edits.push_back(Edit {
                seq,
                key,
                sent: None,
                answered: None,
                shown: self.trusted,
            });
        }
        self.trusted
    }

    /// Letters typed now can't show before the shell's next prompt does.
    pub fn ahead(&self, meta: &Meta) -> bool {
        self.prompts.is_some() && self.barrier > meta.input && !self.trusted
    }

    pub fn overlay(&self, grid: &Grid, meta: &Meta) -> Option<Overlay> {
        if !self.visible() {
            return None;
        }
        let (edits, at) = if self.held.is_empty() {
            (&self.edits, self.anchor)
        } else {
            (&self.held, self.held_at)
        };
        let mut line = self.predict(edits, at, grid, meta)?;
        let base = usize::from(meta.col);
        if line.painted && line.caret != base {
            line.cells[line.caret].style.set_inverse(true);
            line.from = line.from.min(base).min(line.caret);
            line.to = line.to.max(base + 1).max(line.caret + 1);
        }
        let start = line.from.min(line.to);
        Some(Overlay {
            row: meta.row,
            start,
            cells: line.cells.drain(start..line.to).collect(),
            caret: line.caret,
        })
    }

    // keys that arrive together are echoed one at a time, so the screen can
    // match any prefix of the input already written. the rest stay pending
    fn echoed(
        &self,
        edits: &VecDeque<Edit>,
        at: Anchor,
        old: (&Grid, &Meta),
        new: (&Grid, &Meta),
    ) -> Option<Echo> {
        let after = Self::read(at, new.0, new.1)?;
        let mut line = Self::read(at, old.0, old.1)?;
        let moved = old.1.row != new.1.row;
        // a program that moved its input to another row has to match in full,
        // including whatever marks the start of the input
        let from = if moved { 0 } else { line.start };
        let mut found = None;
        let mut proof = false;
        let written = edits.iter().take_while(|e| e.seq <= new.1.input);
        for count in 0..=written.count() {
            if let Some(edit) = count.checked_sub(1).map(|i| &edits[i]) {
                let erased = edit.key == Key::Back
                    && line.caret > line.start
                    && !blank(&line.cells[line.caret - 1]);
                if !line.apply(edit.key, None, false) {
                    break;
                }
                proof |= erased || edit.key.proof();
            }
            if line.same(&after, from)
                && (!moved || line.cells[..line.end].iter().any(|c| !blank(c)))
            {
                found = Some(Echo {
                    count,
                    proof,
                    start: line.start,
                    right: line.end - line.caret,
                    end: line.end,
                    wrapped: None,
                });
            } else if proof
                && self.trusted
                && (new.1.row == old.1.row || new.1.row == old.1.row + 1)
                && let Some(start) = line.wrapped(&after)
            {
                found = Some(Echo {
                    count,
                    proof,
                    start,
                    right: 0,
                    end: after.caret,
                    wrapped: Some(line.caret - 1),
                });
            }
        }
        found
    }

    fn trust(&mut self) {
        self.trusted = true;
        self.settled = true;
        // a typist can already be several keys ahead of the first echo
        for edit in &mut self.edits {
            if !edit.shown {
                edit.shown = true;
                self.shown += 1;
            }
        }
    }

    // nothing this client sent is still on its way to a prompt it can see,
    // so there is no program in between that could be hiding the input
    fn fresh(&self, meta: &Meta) -> bool {
        meta.editor
            && meta.prompts > 0
            && meta.input >= self.barrier
            && self.edits.iter().all(|e| e.seq > meta.input)
            && (self.barrier == 0 || self.prompts == Some(meta.prompts - 1))
    }

    // take this screen as it is. nothing is trusted until a key the host had
    // not written yet echoes on top of it
    fn rebase(&mut self, seq: u64, grid: &Grid, meta: &Meta) {
        let mut later = std::mem::take(&mut self.edits);
        self.withdrawn += later.iter().filter(|e| e.shown).count();
        later.retain_mut(|e| {
            e.shown = false;
            e.seq > meta.input
        });
        let barrier = self.barrier;
        self.clear(seq);
        if self.predict(&later, self.anchor, grid, meta).is_some() {
            self.edits = later;
            self.barrier = barrier;
        }
    }

    fn start(&mut self, seq: u64, grid: &Grid, meta: &Meta) {
        if !self.enabled || self.trusted {
            return;
        }
        if self.fresh(meta) {
            if self.anchor.home.is_none_or(|(row, _)| row != meta.row) {
                self.anchor.home = Some((meta.row, usize::from(meta.col)));
            }
            self.anchor.right = 0;
            if self.predict(&self.edits, self.anchor, grid, meta).is_some() {
                self.trust();
            } else {
                self.clear(seq);
            }
        }
    }

    pub fn reconcile(&mut self, seq: u64, old: Option<(&Grid, &Meta)>, new: (&Grid, &Meta)) {
        let typing = self.held.is_empty() && !self.edits.is_empty();
        let left = self.edits.len();
        let plain = typing && old.is_some_and(|old| self.adds_letters(old, new));
        self.compare(seq, old, new);
        if plain {
            self.plain += usize::from(self.edits.len() < left);
        } else if typing {
            self.plain = 0;
        }
        for edit in self.held.iter_mut().chain(&mut self.edits) {
            if edit.seq <= new.1.input {
                edit.answered.get_or_insert_with(Instant::now);
            }
        }
    }

    // the new screen is the old one with some of the letters on it
    fn adds_letters(&self, (before, a): (&Grid, &Meta), (after, b): (&Grid, &Meta)) -> bool {
        let row = usize::from(b.row);
        let (Some(mut line), Some(new)) = (
            Self::read(self.anchor, before, a),
            Self::read(self.anchor, after, b),
        ) else {
            return false;
        };
        a.row == b.row
            && (0..)
                .zip(before.rows.iter().zip(&after.rows))
                .all(|(i, (old, new))| i == row || old == new)
            && self
                .edits
                .iter()
                .take_while(|e| e.seq <= b.input)
                .all(|e| line.apply(e.key, None, false))
            && line.cells == new.cells
    }

    fn compare(&mut self, seq: u64, old: Option<(&Grid, &Meta)>, new: (&Grid, &Meta)) {
        let (after, b) = new;
        let Some((before, a)) = old else {
            return self.start(seq, after, b);
        };
        if a.size != b.size || a.alt != b.alt || a.input > b.input || !b.control {
            self.limit = None;
            self.clear(seq);
            return self.start(seq, after, b);
        }
        let same_program = a.epoch == b.epoch;
        if !self.held.is_empty() {
            if same_program
                && a.row == b.row
                && let Some(echo) = self.echoed(&self.held, self.held_at, (before, a), new)
            {
                self.matched += self.held.drain(..echo.count).count();
                if echo.count > 0 {
                    self.held_at = echo.anchor(b.row);
                }
                if !self.held.is_empty() {
                    if b.input >= self.barrier {
                        // the later key was written before these were drawn
                        self.withdrawn += self.edits.iter().filter(|e| e.shown).count();
                        self.edits.clear();
                        self.prompts = None;
                        self.barrier = seq;
                    }
                    return;
                }
            } else {
                // the held key took effect. its text normally stays on screen
                // just above, so check there before calling it withdrawn
                let typed = self
                    .predict(&self.held, self.held_at, before, a)
                    .map(|line| {
                        let text = line.cells[line.start..line.end].iter();
                        text.map(|cell| cell.text.as_str()).collect::<String>()
                    });
                let kept = typed.is_some_and(|text| {
                    let text = text.trim();
                    after.rows.iter().any(|r| r.plain().contains(text))
                });
                *(if kept {
                    &mut self.matched
                } else {
                    &mut self.withdrawn
                }) += self.held.len();
                self.held.clear();
            }
        }
        if !same_program {
            // letters the host has not written yet can still belong to the
            // next prompt. anything earlier went to an unknown reader
            let ahead = self.edits.iter().any(|e| e.shown || e.seq <= b.input);
            let prompts = self.prompts.filter(|_| !ahead);
            if ahead || b.input < self.barrier {
                self.clear(seq);
            } else {
                self.trusted = false;
                self.anchor = Anchor::default();
            }
            self.prompts = prompts;
            return self.start(seq, after, b);
        }
        if b.input < self.barrier {
            return;
        }
        if a.input < self.barrier {
            // the shell can draw the rest of a submitted line before it answers
            let ahead = self.edits.iter().any(|e| e.seq <= b.input);
            let prompts = self.prompts.filter(|_| !ahead);
            self.rebase(seq, after, b);
            self.prompts = prompts;
            return self.start(seq, after, b);
        }
        let Some(echo) = self.echoed(&self.edits, self.anchor, (before, a), new) else {
            if self.edits.is_empty() && Self::read(self.anchor, after, b).is_some() {
                // the program moved the input by itself
                self.trusted = false;
                self.anchor = Anchor::default();
                // a shell can still be drawing the prompt it has just opened
                self.start(seq, after, b);
            } else {
                self.rebase(seq, after, b);
            }
            return;
        };
        let last = echo.count.checked_sub(1).map(|i| &self.edits[i]);
        if let Some(sent) = last.and_then(|edit| edit.sent) {
            let sample = sent.elapsed();
            self.echo = Some(
                self.echo
                    .map_or(sample, |old| sample.max((old * 7 + sample) / 8)),
            );
        }
        self.matched += self.edits.drain(..echo.count).filter(|e| e.shown).count();
        let changed = before.rows[usize::from(a.row)] != after.rows[usize::from(b.row)];
        if echo.count > 0 {
            self.anchor.right = echo.right;
        }
        if let Some(column) = echo.wrapped {
            self.limit = Some(self.limit.map_or(column, |limit| limit.min(column)));
        } else if self.limit.is_some_and(|limit| echo.end > limit) {
            self.limit = None;
        }
        if self.trusted || (echo.proof && changed) {
            self.anchor.home = echo.anchor(b.row).home;
            self.trust();
        }
        if self.predict(&self.edits, self.anchor, after, b).is_none() {
            self.hold(seq, Other::Asking, b);
        }
    }
}

struct Echo {
    count: usize,
    proof: bool,
    start: usize,
    right: usize,
    end: usize,
    wrapped: Option<usize>,
}

impl Echo {
    fn anchor(&self, row: u16) -> Anchor {
        Anchor {
            home: Some((row, self.start)),
            right: self.right,
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::Value;

    use super::*;
    use crate::{pty::Mode, screen::Model, terminal::Size};

    struct View {
        at: Duration,
        grid: Grid,
        meta: Meta,
    }

    struct Recording {
        keys: Vec<(Duration, Vec<u8>)>,
        views: Vec<View>,
        private: std::ops::Range<u64>,
    }

    #[derive(Debug, Default)]
    struct Score {
        instant: usize,
        wrong: Vec<String>,
        leaked: usize,
    }

    // screens a host produced while someone typed, without any delay
    fn load(name: &str) -> Recording {
        let path = format!(
            "{}/tests/recordings/{name}.jsonl",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(path).unwrap();
        let mut lines = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap());
        let head = lines.next().unwrap();
        let number = |v: &Value| u16::try_from(v.as_u64().unwrap()).unwrap();
        let size = Size {
            rows: number(&head["rows"]),
            cols: number(&head["cols"]),
        };
        let mut model = Model::new(size).unwrap();
        let mut keys: Vec<(Duration, Vec<u8>)> = vec![];
        let mut views = vec![];
        let mut editor = false;
        for line in lines {
            let mut at = Duration::from_secs_f64(line[0].as_f64().unwrap());
            let bytes = STANDARD.decode(line[2].as_str().unwrap()).unwrap();
            if line[1] == "i" {
                keys.push((at, bytes));
                continue;
            }
            if let Some((key, _)) = keys.last() {
                at = at.max(*key);
            }
            // only newer recordings sampled the terminal mode. a line editor
            // turns bracketed paste off while a command runs
            let text = String::from_utf8_lossy(&bytes);
            editor |= text.contains("\x1b[?2004h");
            let paste = {
                let (_, meta) = model.capture(true);
                let on = text.rfind("\x1b[?2004h");
                let off = text.rfind("\x1b[?2004l");
                if on == off { meta.paste } else { on > off }
            };
            let (canonical, echo) = match line[3].as_str() {
                Some("raw") => (false, false),
                Some("line") => (true, true),
                Some("silent") => (true, false),
                None if !editor || paste => (false, false),
                None => (true, true),
                Some(mode) => panic!("unknown terminal mode {mode}"),
            };
            let mode = Some(Mode {
                canonical,
                echo,
                echo_kill: true,
            });
            let shell = head["cmd"] == "bash" && !canonical && paste;
            model.process(&bytes, mode, shell, keys.len() as u64);
            if model.drawing() {
                continue;
            }
            let (grid, meta) = model.capture(true);
            views.push(View { at, grid, meta });
        }
        let private = match head.get("private") {
            Some(v) => v[0].as_u64().unwrap() + 1..v[1].as_u64().unwrap() + 1,
            None => 0..0,
        };
        Recording {
            keys,
            views,
            private,
        }
    }

    fn input(grid: &Grid, meta: &Meta, overlay: Option<&Overlay>) -> String {
        let mut cells = grid.rows[usize::from(meta.row)].cells();
        cells.resize_with(usize::from(meta.size.cols), || Cell {
            text: " ".into(),
            ..Cell::default()
        });
        let mut caret = usize::from(meta.col);
        if let Some(o) = overlay {
            cells[o.start..o.start + o.cells.len()].clone_from_slice(&o.cells);
            caret = o.caret;
        }
        cells[..caret].iter().map(|c| c.text.as_str()).collect()
    }

    // what a person `delay` away would have seen. updates leave at least
    // `spacing` apart
    async fn replay(rec: &Recording, delay: Duration, spacing: Duration) -> Score {
        let start = Instant::now();
        let mut prediction = Prediction::new(true);
        let mut score = Score::default();
        let mut keys = rec.keys.iter().enumerate().peekable();
        let mut views = rec.views.iter().peekable();
        let mut seen: Option<&View> = None;
        let mut sent = 0;
        let mut next = Duration::ZERO;
        loop {
            let key = keys.peek().map(|(_, (at, _))| *at);
            let view = views.peek().map(|v| next.max(v.at) + delay);
            let (at, typed) = match (key, view) {
                (Some(k), v) if v.is_none_or(|v| k <= v) => (k, true),
                (_, Some(v)) => (v, false),
                _ => break,
            };
            while let Some(limit) = prediction.deadline().filter(|t| *t < start + at) {
                tokio::time::advance(limit - Instant::now()).await;
                prediction.clear(sent);
            }
            tokio::time::advance((start + at) - Instant::now()).await;
            if typed {
                let (i, (_, bytes)) = keys.next().unwrap();
                sent += 1;
                let Some(view) = seen else {
                    prediction.clear(sent);
                    continue;
                };
                if prediction.key(sent, bytes, &view.grid, &view.meta) {
                    score.instant += 1;
                    let overlay = prediction.overlay(&view.grid, &view.meta);
                    let guess = input(&view.grid, &view.meta, overlay.as_ref());
                    let known = rec
                        .views
                        .iter()
                        .skip_while(|v| v.meta.input <= i as u64)
                        .take_while(|v| v.at < rec.keys[i].0 + Duration::from_secs(1));
                    if !known
                        .into_iter()
                        .any(|v| input(&v.grid, &v.meta, None) == guess)
                    {
                        score.wrong.push(format!("{i} {bytes:?} {guess:?}"));
                    }
                }
            } else {
                let mut view = views.next().unwrap();
                while let Some(later) = views.next_if(|v| v.at + delay <= at) {
                    view = later;
                }
                next = at - delay + spacing;
                prediction.reconcile(
                    sent,
                    seen.map(|v| (&v.grid, &v.meta)),
                    (&view.grid, &view.meta),
                );
                seen = Some(view);
            }
            let edits = prediction.edits.iter().chain(&prediction.held);
            score.leaked += edits
                .filter(|e| e.shown && rec.private.contains(&e.seq))
                .count();
        }
        score
    }

    const DELAYS: [u64; 4] = [20, 100, 300, 600];

    // a prompt can take over at any moment between two letters, so try every
    // alignment of the delay with the recorded keys
    async fn never_drawn(name: &str) {
        let rec = load(name);
        assert!(!rec.private.is_empty());
        for ms in (0..=1000).step_by(5) {
            for spacing in [0, ms / 2] {
                let (delay, spacing) = (Duration::from_millis(ms), Duration::from_millis(spacing));
                let score = replay(&rec, delay, spacing).await;
                assert_eq!(score.leaked, 0, "{name} at {ms} ms");
                assert!(
                    score.wrong.is_empty(),
                    "{name} at {ms} ms: {:?}",
                    score.wrong
                );
                assert!(score.instant > 0, "{name} at {ms} ms was never predicted");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_password_is_never_drawn() {
        never_drawn("secret").await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_password_typed_before_its_prompt_is_never_drawn() {
        never_drawn("typeahead").await;
    }

    // wrong guesses are only accepted where a box wraps its first line at a
    // width nothing on the screen gives away
    async fn draws(name: &str, percent: usize, wrong: usize) {
        let rec = load(name);
        for ms in DELAYS {
            for spacing in [0, ms / 2] {
                let (delay, spacing) = (Duration::from_millis(ms), Duration::from_millis(spacing));
                let score = replay(&rec, delay, spacing).await;
                println!("{name} at {ms} ms: {} of {}", score.instant, rec.keys.len());
                assert!(
                    score.wrong.len() <= wrong,
                    "{name} at {ms} ms: {:?}",
                    score.wrong
                );
                if ms <= 300 {
                    assert!(
                        score.instant * 100 >= rec.keys.len() * percent,
                        "{name} at {ms} ms drew {} of {}",
                        score.instant,
                        rec.keys.len()
                    );
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn draws_typing_at_a_shell() {
        draws("bash", 90, 0).await;
        draws("new-bash", 90, 0).await;
    }

    #[tokio::test(start_paused = true)]
    async fn draws_typing_in_vim() {
        draws("vim", 70, 0).await;
    }

    #[tokio::test(start_paused = true)]
    async fn draws_typing_in_claude_code() {
        draws("claude-prose", 90, 0).await;
        draws("new-claude-wide", 95, 0).await;
    }

    #[tokio::test(start_paused = true)]
    async fn draws_typing_while_claude_code_is_busy() {
        draws("new-claude-busy", 95, 0).await;
    }

    #[tokio::test(start_paused = true)]
    async fn draws_typing_in_codex() {
        draws("codex-prose", 90, 0).await;
        draws("new-codex", 90, 0).await;
    }

    #[tokio::test(start_paused = true)]
    async fn draws_typing_in_opencode() {
        draws("opencode-prose", 95, 9).await;
        draws("new-opencode", 95, 10).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_masked_field_earns_no_trust() {
        let size = Size { rows: 4, cols: 40 };
        let raw = Some(Mode {
            canonical: false,
            echo: false,
            echo_kill: true,
        });
        let mut model = Model::new(size).unwrap();
        let mut prediction = Prediction::new(true);
        model.process(b"Password: ", raw, false, 0);
        let mut seen = model.capture(true);
        for (seq, key) in (1..).zip(b"a*b-c*") {
            assert!(!prediction.key(seq, &[*key], &seen.0, &seen.1));
            model.process(b"*", raw, false, seq);
            let next = model.capture(true);
            prediction.reconcile(seq, Some((&seen.0, &seen.1)), (&next.0, &next.1));
            seen = next;
        }
    }
}
