use std::collections::HashMap;
use std::fmt::Write as _;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

const MAX_ROWS: u16 = 200;
const MAX_COLS: u16 = 500;
const MAX_CELLS: usize = 40_000;
// vt100 stores at most 22 UTF-8 bytes in a cell, including combining marks
const CELL_BYTES: usize = 22;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grid {
    pub rows: Vec<Row>,
    pub cols: u16,
}

/// Missing trailing cells are default blanks. Fields stay private so only
/// captured or validated text can reach the local renderer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize)]
pub struct Row {
    runs: Vec<Run>,
}

impl<'de> Deserialize<'de> for Row {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct EncodedRow {
            runs: Vec<Run>,
        }

        let encoded = EncodedRow::deserialize(deserializer)?;
        let row = Self { runs: encoded.runs };
        row.validate(MAX_COLS).map_err(serde::de::Error::custom)?;
        Ok(row)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Run {
    style: Style,
    text: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Style {
    fg: Color,
    bg: Color,
    flags: u8,
}

const UNDERLINE: u8 = 8;
const INVERSE: u8 = 16;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cell {
    pub style: Style,
    pub text: String,
}

/// Unlike a row, blanks at the end are drawn.
pub fn draw(cells: &[Cell]) -> String {
    let mut output = String::new();
    let mut previous = None;
    for cell in cells {
        if previous != Some(cell.style) {
            cell.style.sgr(&mut output);
            previous = Some(cell.style);
        }
        output.push_str(&cell.text);
    }
    output.push_str("\x1b[0m");
    output
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Patch(Vec<Change>);

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
enum Change {
    // keep this many cells at each end and replace what was between them, in
    // the style of the text before it
    Write {
        row: u16,
        keep: u16,
        tail: u16,
        text: String,
    },
    // the same with styles of its own
    Splice {
        row: u16,
        keep: u16,
        tail: u16,
        middle: Vec<Run>,
    },
    // sources always refer to the immutable previous grid, never this patch
    Copy {
        row: u16,
        from: u16,
        count: u16,
    },
    Replace {
        row: u16,
        content: Row,
    },
    // only at the start: the rest draws on an empty screen
    Clear,
}

impl Patch {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

// an edit usually continues the text before it. at the start of a row, it
// replaces some
fn style_at(old: &[Cell], keep: usize) -> Style {
    old.get(keep.saturating_sub(1))
        .map_or_else(Style::default, |cell| cell.style)
}

impl Row {
    pub fn plain(&self) -> String {
        self.runs.iter().map(|run| run.text.as_str()).collect()
    }

    /// Only locally constructed SGR escapes are emitted. The caller positions
    /// the row and clears any old trailing cells separately.
    pub fn ansi(&self) -> String {
        if self.runs.is_empty() {
            return String::new();
        }
        let mut output = String::from("\x1b[0m");
        let mut previous = Style::default();
        for run in &self.runs {
            if run.style != previous {
                run.style.sgr(&mut output);
                previous = run.style;
            }
            output.push_str(&run.text);
        }
        if previous != Style::default() {
            output.push_str("\x1b[0m");
        }
        output
    }

    fn push(&mut self, style: Style, text: &str) {
        if let Some(last) = self.runs.last_mut()
            && last.style == style
        {
            last.text.push_str(text);
        } else {
            self.runs.push(Run {
                style,
                text: text.to_owned(),
            });
        }
    }

    fn trim(&mut self) {
        if let Some(last) = self.runs.last_mut()
            && last.style == Style::default()
        {
            last.text.truncate(last.text.trim_end_matches(' ').len());
            if last.text.is_empty() {
                self.runs.pop();
            }
        }
    }

    /// One entry per column. The right half of a wide character is empty.
    pub fn cells(&self) -> Vec<Cell> {
        let mut cells = Vec::new();
        for run in &self.runs {
            // validated text always splits cleanly
            let _ = each_cell(&run.text, |text, width| {
                for part in [text, ""].into_iter().take(width) {
                    cells.push(Cell {
                        style: run.style,
                        text: part.to_owned(),
                    });
                }
            });
        }
        cells
    }

    fn from_cells<'a>(cells: impl Iterator<Item = &'a Cell>) -> Self {
        let mut row = Self::default();
        for cell in cells.filter(|cell| !cell.text.is_empty()) {
            row.push(cell.style, &cell.text);
        }
        row
    }

    fn splice(&self, old: &Self, row: u16) -> Option<Change> {
        let (new, old) = (self.cells(), old.cells());
        let same = |(a, b): &(&Cell, &Cell)| a == b;
        let keep = new.iter().zip(&old).take_while(same).count();
        let tail = new[keep..]
            .iter()
            .rev()
            .zip(old[keep..].iter().rev())
            .take_while(same)
            .count();
        let style = style_at(&old, keep);
        let middle = Self::from_cells(new[keep..new.len() - tail].iter()).runs;
        let long = keep + tail >= 3;
        let (keep, tail) = (u16::try_from(keep).ok()?, u16::try_from(tail).ok()?);
        match &middle[..] {
            [] => Some(Change::Write {
                row,
                keep,
                tail,
                text: String::new(),
            }),
            [run] if run.style == style => Some(Change::Write {
                row,
                keep,
                tail,
                text: run.text.clone(),
            }),
            _ => long.then_some(Change::Splice {
                row,
                keep,
                tail,
                middle,
            }),
        }
    }

    fn edit(&self, change: Change, cols: u16) -> Result<Self> {
        let old = self.cells();
        let (keep, tail, runs) = match change {
            Change::Write {
                keep, tail, text, ..
            } => {
                let style = style_at(&old, keep.into());
                let run = (!text.is_empty()).then_some(Run { style, text });
                (keep, tail, run.into_iter().collect())
            }
            Change::Splice {
                keep, tail, middle, ..
            } => (keep, tail, middle),
            _ => anyhow::bail!("not an edit"),
        };
        let (keep, tail) = (usize::from(keep), usize::from(tail));
        ensure!(keep + tail <= old.len(), "edit exceeds the old row");
        let middle = Self { runs };
        middle.check(cols)?;
        let mut next = Self::from_cells(
            old[..keep]
                .iter()
                .chain(&middle.cells())
                .chain(&old[old.len() - tail..]),
        );
        next.trim();
        next.validate(cols)?;
        Ok(next)
    }

    fn validate(&self, cols: u16) -> Result<()> {
        self.check(cols)?;
        if let Some(last) = self.runs.last() {
            ensure!(
                last.style != Style::default() || !last.text.ends_with(' '),
                "untrimmed default blanks"
            );
        }
        Ok(())
    }

    fn check(&self, cols: u16) -> Result<()> {
        ensure!(self.runs.len() <= usize::from(cols), "too many style runs");
        let mut width = 0;
        let mut bytes = 0;
        let mut previous = None;
        for run in &self.runs {
            ensure!(!run.text.is_empty(), "empty style run");
            ensure!(run.style.flags & !31 == 0, "unknown text attributes");
            ensure!(previous != Some(run.style), "uncoalesced style runs");
            previous = Some(run.style);
            bytes += run.text.len();
            ensure!(bytes <= usize::from(cols) * CELL_BYTES, "row text too long");
            width += text_width(&run.text)?;
            ensure!(width <= usize::from(cols), "row exceeds screen width");
        }
        Ok(())
    }
}

impl Grid {
    pub fn capture(screen: &vt100::Screen) -> Self {
        let (height, cols) = screen.size();
        let (height, cols) = (height.get(), cols.get());
        let mut rows = Vec::with_capacity(usize::from(height));
        for row in 0..height {
            let mut captured = Row::default();
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let style = Style::capture(cell);
                let text = cell.contents();
                if text.is_empty() {
                    captured.push(style, " ");
                } else if text_width(text).ok() == Some(if cell.is_wide() { 2 } else { 1 }) {
                    captured.push(style, text);
                } else {
                    // a malformed engine cell must not reach the local terminal
                    captured.push(style, if cell.is_wide() { "  " } else { " " });
                }
            }
            captured.trim();
            rows.push(captured);
        }
        Self { rows, cols }
    }

    pub fn delta(&self, base: Option<&Self>) -> Patch {
        let base = base.filter(|base| base.cols == self.cols && base.rows.len() == self.rows.len());
        // hash each old row once, including fixed headers and footers
        let sources: HashMap<&Row, u16> = base
            .into_iter()
            .flat_map(|base| base.rows.iter().enumerate())
            .filter_map(|(index, row)| u16::try_from(index).ok().map(|index| (row, index)))
            .collect();
        let mut changes = Vec::new();
        if base.is_none() {
            changes.push(Change::Clear);
        }
        for (index, row) in self.rows.iter().enumerate() {
            // a blank row can come from anywhere. let it continue a longer run
            if let Some(Change::Copy {
                row: start,
                from,
                count,
            }) = changes.last_mut()
                && usize::from(*start + *count) == index
                && base.and_then(|base| base.rows.get(usize::from(*from + *count))) == Some(row)
            {
                *count += 1;
                continue;
            }
            if base.is_some_and(|base| base.rows[index] == *row)
                || (base.is_none() && row.runs.is_empty())
            {
                continue;
            }
            let Ok(index) = u16::try_from(index) else {
                break;
            };
            if let Some(&from) = sources.get(row) {
                changes.push(Change::Copy {
                    row: index,
                    from,
                    count: 1,
                });
            } else if let Some(splice) =
                base.and_then(|g| row.splice(&g.rows[usize::from(index)], index))
            {
                changes.push(splice);
            } else {
                changes.push(Change::Replace {
                    row: index,
                    content: row.clone(),
                });
            }
        }
        Patch(changes)
    }

    pub fn apply(base: Option<&Self>, patch: Patch, rows: u16, cols: u16) -> Result<Self> {
        ensure!((1..=MAX_ROWS).contains(&rows), "invalid screen height");
        ensure!((1..=MAX_COLS).contains(&cols), "invalid screen width");
        ensure!(
            usize::from(rows) * usize::from(cols) <= MAX_CELLS,
            "screen too large"
        );
        let mut changes = patch.0.into_iter().peekable();
        ensure!(changes.len() <= usize::from(rows) + 1, "too many changes");
        let base = if changes.next_if_eq(&Change::Clear).is_some() {
            None
        } else {
            let base = base.ok_or_else(|| anyhow::anyhow!("delta has no base screen"))?;
            ensure!(
                base.cols == cols && base.rows.len() == usize::from(rows),
                "delta size mismatch"
            );
            for row in &base.rows {
                row.validate(cols)?;
            }
            Some(base)
        };
        let mut output = match base {
            Some(base) => base.clone(),
            None => Self {
                rows: vec![Row::default(); usize::from(rows)],
                cols,
            },
        };
        let mut next_row = 0;
        for change in changes {
            match change {
                Change::Replace { row, content } => {
                    ensure!(row >= next_row && row < rows, "invalid row index or order");
                    content.validate(cols)?;
                    output.rows[usize::from(row)] = content;
                    next_row = row + 1;
                }
                Change::Write { row, .. } | Change::Splice { row, .. } => {
                    ensure!(
                        base.is_some() && row >= next_row && row < rows,
                        "invalid edited row"
                    );
                    let target = &mut output.rows[usize::from(row)];
                    *target = target.edit(change, cols)?;
                    next_row = row + 1;
                }
                Change::Clear => anyhow::bail!("late clear in update"),
                Change::Copy { row, from, count } => {
                    let base =
                        base.ok_or_else(|| anyhow::anyhow!("snapshot contains a row reference"))?;
                    ensure!(count > 0 && row >= next_row, "invalid row copy or order");
                    let end = row.checked_add(count).filter(|end| *end <= rows);
                    let source_end = from.checked_add(count).filter(|end| *end <= rows);
                    let (Some(end), Some(source_end)) = (end, source_end) else {
                        anyhow::bail!("row copy exceeds screen");
                    };
                    output.rows[usize::from(row)..usize::from(end)]
                        .clone_from_slice(&base.rows[usize::from(from)..usize::from(source_end)]);
                    next_row = end;
                }
            }
        }
        Ok(output)
    }
}

impl From<vt100::Color> for Color {
    fn from(color: vt100::Color) -> Self {
        match color {
            vt100::Color::Default => Self::Default,
            vt100::Color::Idx(index) => Self::Indexed(index),
            vt100::Color::Rgb(r, g, b) => Self::Rgb(r, g, b),
        }
    }
}

impl Style {
    pub fn inverse(self) -> bool {
        self.flags & INVERSE != 0
    }

    pub fn set_inverse(&mut self, on: bool) {
        self.flags = self.flags & !INVERSE | if on { INVERSE } else { 0 };
    }

    pub fn underlined(mut self) -> Self {
        self.flags |= UNDERLINE;
        self
    }

    pub fn background(self) -> Self {
        Self {
            bg: self.bg,
            ..Self::default()
        }
    }

    fn capture(cell: &vt100::Cell) -> Self {
        Self {
            fg: cell.fgcolor().into(),
            bg: cell.bgcolor().into(),
            flags: u8::from(cell.bold())
                | (u8::from(cell.dim()) << 1)
                | (u8::from(cell.italic()) << 2)
                | (u8::from(cell.underline()) << 3)
                | (u8::from(cell.inverse()) << 4),
        }
    }

    fn sgr(self, output: &mut String) {
        output.push_str("\x1b[0");
        for (flag, code) in [(1, 1), (2, 2), (4, 3), (8, 4), (16, 7)] {
            if self.flags & flag != 0 {
                let _ = write!(output, ";{code}");
            }
        }
        for (color, code) in [(self.fg, 38), (self.bg, 48)] {
            match color {
                Color::Default => {}
                Color::Indexed(index) => {
                    let _ = write!(output, ";{code};5;{index}");
                }
                Color::Rgb(r, g, b) => {
                    let _ = write!(output, ";{code};2;{r};{g};{b}");
                }
            }
        }
        output.push('m');
    }
}

// Follow vt100's cell boundaries instead of measuring an entire run as a
// grapheme string, which can join neighbouring cells (for example with ZWJ).
fn each_cell(text: &str, mut cell: impl FnMut(&str, usize)) -> Result<()> {
    let mut start = 0;
    let mut cell_width = 0;
    for (index, character) in text.char_indices() {
        ensure!(!character.is_control(), "control character in screen text");
        let width = character.width().unwrap_or(1);
        ensure!(width <= 2, "unsupported character width");
        if width > 0 {
            ensure!(index - start <= CELL_BYTES, "cell text too long");
            if cell_width > 0 {
                cell(&text[start..index], cell_width);
            }
            start = index;
            cell_width = width;
        } else {
            ensure!(cell_width > 0, "combining mark without a base cell");
            if character == '\u{fe0f}' {
                cell_width = usize::from(text[start..index + character.len_utf8()].width() > 1) + 1;
            }
        }
    }
    ensure!(text.len() - start <= CELL_BYTES, "cell text too long");
    if cell_width > 0 {
        cell(&text[start..], cell_width);
    }
    Ok(())
}

fn text_width(text: &str) -> Result<usize> {
    let mut total = 0;
    each_cell(text, |_, width| total += width)?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parser(rows: u16, cols: u16) -> vt100::Parser {
        vt100::Parser::new(rows.try_into().unwrap(), cols.try_into().unwrap(), 0)
    }

    fn roundtrip(base: Option<&Grid>, grid: &Grid) -> Grid {
        let bytes = postcard::to_stdvec(&grid.delta(base)).unwrap();
        let patch = postcard::from_bytes(&bytes).unwrap();
        Grid::apply(base, patch, grid.rows.len().try_into().unwrap(), grid.cols).unwrap()
    }

    #[test]
    fn snapshot_delta_clear_and_resize() {
        let mut terminal = parser(3, 20);
        terminal.process(b"hello\r\nworld");
        let first = Grid::capture(terminal.screen());
        assert_eq!(roundtrip(None, &first), first);
        assert_eq!(first.rows[0].plain(), "hello");
        assert_eq!(first.rows[0].runs.len(), 1);
        assert!(first.delta(Some(&first)).is_empty());
        terminal.process(b"\r\x1b[2K");
        let cleared = Grid::capture(terminal.screen());
        assert_eq!(roundtrip(Some(&first), &cleared), cleared);
        assert_eq!(cleared.rows[1].plain(), "");
        let resized = Grid::capture(parser(2, 10).screen());
        assert!(!resized.delta(Some(&first)).is_empty());
        assert_eq!(roundtrip(Some(&first), &resized), resized);
    }

    #[test]
    fn an_edit_inside_a_styled_line_sends_only_what_changed() {
        let mut screen = parser(2, 120);
        screen.process(
            "\x1b[34mwork\x1b[0m $ a long 語 line with a wide character 界\x1b[1;60H\x1b[2m|"
                .as_bytes(),
        );
        let first = Grid::capture(screen.screen());
        for edit in [
            "\x1b[0m\x1b[1;49Hy",
            "\x1b[1;3HK",
            "\x1b[1;15H界",
            "\x1b[1;60H\x1b[K",
        ] {
            screen.process(edit.as_bytes());
            let next = Grid::capture(screen.screen());
            assert_eq!(roundtrip(Some(&first), &next), next);
            assert_eq!(roundtrip(Some(&next), &first), first);
        }
        let mut screen = parser(2, 120);
        screen.process(b"a long command line       |");
        let first = Grid::capture(screen.screen());
        screen.process(b"\x1b[1;20Hs");
        let next = Grid::capture(screen.screen());
        let bytes = postcard::to_stdvec(&next.delta(Some(&first))).unwrap();
        assert!(bytes.len() < 8, "{}", bytes.len());
        for (keep, tail, text) in [
            (0, 0, "\x1b[2J"),
            (u16::MAX, 0, "y"),
            (20, 20, "y"),
            (27, 0, &"y".repeat(94)),
        ] {
            let edits = [
                Change::Write {
                    row: 0,
                    keep,
                    tail,
                    text: text.into(),
                },
                Change::Splice {
                    row: 0,
                    keep,
                    tail,
                    middle: vec![Run {
                        style: Style::default(),
                        text: text.into(),
                    }],
                },
            ];
            for edit in edits {
                assert!(Grid::apply(Some(&first), Patch(vec![edit]), 2, 120).is_err());
            }
        }
    }

    #[test]
    fn scroll_body_with_fixed_header_and_footer() {
        let mut terminal = parser(40, 80);
        terminal.process(b"header\x1b[40;1Hfooter");
        for row in 2..40 {
            terminal.process(format!("\x1b[{row};1Hbody line {row:02}").as_bytes());
        }
        let first = Grid::capture(terminal.screen());
        terminal.process(b"\x1b[2;39r\x1b[39;1H\nnew body");
        let second = Grid::capture(terminal.screen());
        let patch = second.delta(Some(&first));
        assert!(matches!(
            patch.0.first(),
            Some(Change::Copy {
                row: 1,
                from: 2,
                count: 37
            })
        ));
        assert!(postcard::to_stdvec(&patch).unwrap().len() < 80);
        assert_eq!(roundtrip(Some(&first), &second), second);
        assert_eq!(second.rows[0], first.rows[0]);
        assert_eq!(second.rows[39], first.rows[39]);
    }

    #[test]
    fn styles_wide_and_combining_survive_local_rendering() {
        let mut terminal = parser(2, 40);
        terminal.process(
            "\x1b[1;3;4;7;38;2;1;2;3;48;5;123m界e\u{301} ❤️\x1b[0m plain\x1b[2m dim\x1b[0m"
                .as_bytes(),
        );
        let first = Grid::capture(terminal.screen());
        assert_eq!(roundtrip(None, &first), first);
        assert_eq!(first.rows[0].plain(), "界e\u{301} ❤️ plain dim");
        let mut rendered = parser(2, 40);
        rendered.process(b"\x1b[31m");
        rendered.process(first.rows[0].ansi().as_bytes());
        assert_eq!(Grid::capture(rendered.screen()).rows[0], first.rows[0]);
        assert_eq!(rendered.screen().fgcolor(), vt100::Color::Default);
        assert!(!rendered.screen().dim());
    }

    #[test]
    fn rejects_controls_bad_widths_and_expansion() {
        let replacement = |text: &str| {
            let content = Row {
                runs: vec![Run {
                    style: Style::default(),
                    text: text.to_owned(),
                }],
            };
            Patch(vec![Change::Clear, Change::Replace { row: 0, content }])
        };
        for text in [
            "\x1b[2J",
            "a\n",
            "\u{7f}",
            "\u{85}",
            "\u{9b}2J",
            "\u{301}",
            "界界界",
        ] {
            let bad_row = match replacement(text).0.pop().unwrap() {
                Change::Replace { content, .. } => content,
                _ => unreachable!(),
            };
            if text != "界界界" {
                let bytes = postcard::to_stdvec(&bad_row).unwrap();
                assert!(postcard::from_bytes::<Row>(&bytes).is_err());
            }
            assert!(
                Grid::apply(None, replacement(text), 2, 4).is_err(),
                "{text:?}"
            );
        }
        assert!(
            Grid::apply(
                None,
                replacement(&format!("a{}", "\u{301}".repeat(20))),
                2,
                40
            )
            .is_err()
        );
        let base = Grid::capture(parser(2, 4).screen());
        for (row, from, count) in [
            (0, 0, 0),
            (0, 1, 2),
            (1, 0, 2),
            (u16::MAX, 0, 2),
            (0, u16::MAX, 2),
        ] {
            let patch = Patch(vec![Change::Copy { row, from, count }]);
            assert!(Grid::apply(Some(&base), patch, 2, 4).is_err());
        }
        let copy = Change::Copy {
            row: 0,
            from: 0,
            count: 1,
        };
        let patch = Patch(vec![Change::Clear, copy]);
        assert!(Grid::apply(Some(&base), patch, 2, 4).is_err());
    }
}
