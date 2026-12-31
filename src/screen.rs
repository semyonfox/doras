//! Host terminal model. The real terminal never sees the application's byte stream.

use anyhow::Result;
use std::{collections::VecDeque, fmt::Write};
use vt100::{Callbacks, MouseProtocolEncoding, MouseProtocolMode, Parser, Screen, capture};

use crate::{
    grid::Grid,
    pty::Mode,
    terminal::{HISTORY_PAGE, HISTORY_ROWS, MAX_LINES, Meta, Page, Size},
};

const MAX_HISTORY: usize = 2 * 1024 * 1024;

#[derive(Default)]
struct Hooks {
    lines: VecDeque<String>,
    total: u64,
    bytes: usize,
    bells: u64,
    filtered: u64,
    answers: String,
    drawing: bool,
}

impl Hooks {
    fn answer(&mut self, text: &str) {
        if self.answers.len() + text.len() <= 2048 {
            self.answers.push_str(text);
        }
    }

    fn first(&self) -> u64 {
        self.total - self.lines.len() as u64
    }

    fn page(&self, from: u64, to: u64) -> Page {
        let first = self.first();
        let to = to.min(self.total);
        let start = from.max(first).min(to);
        let mut budget = HISTORY_PAGE;
        let lines = self
            .lines
            .iter()
            .skip(start.saturating_sub(first) as usize)
            .take(((to - start) as usize).min(HISTORY_ROWS))
            .take_while(|line| {
                if line.len() + 4 > budget {
                    return false;
                }
                budget -= line.len() + 4;
                true
            })
            .cloned()
            .collect();
        Page { start, lines }
    }
}

impl Callbacks for Hooks {
    fn on_scroll(&mut self, row: capture::RowContents<'_>, alt: bool) {
        if alt {
            return;
        }
        let mut formatted = String::new();
        if row
            .write_formatted_basic(&mut formatted, &mut Default::default())
            .is_err()
        {
            return;
        }
        let mut text: String = capture::basic_formatted_to_plain(&formatted).collect();
        text.retain(|c| !c.is_control());
        self.total += 1;
        self.bytes += text.len();
        self.lines.push_back(text);
        while self.lines.len() > MAX_LINES || self.bytes > MAX_HISTORY {
            if let Some(line) = self.lines.pop_front() {
                self.bytes -= line.len();
            }
        }
    }

    fn audible_bell(&mut self, _: &mut Screen) {
        self.bells += 1;
    }
    fn visual_bell(&mut self, _: &mut Screen) {
        self.bells += 1;
    }
    fn unhandled_csi(
        &mut self,
        screen: &mut Screen,
        first: Option<u8>,
        second: Option<u8>,
        params: &[&[u16]],
        code: char,
    ) {
        // answer a small set of terminal discovery queries on the host
        let param = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (first, second, param, code) {
            (None, None, 6, 'n') => {
                let (r, c) = screen.cursor_position();
                if self.answers.len() < 2000 {
                    let _ = write!(
                        self.answers,
                        "\x1b[{};{}R",
                        r + 1,
                        (c + 1).min(screen.size().1.get())
                    );
                }
            }
            (None, None, 5, 'n') => self.answer("\x1b[0n"),
            (None, None, 0, 'c') => self.answer("\x1b[?1;2c"),
            (Some(b'>'), None, 0, 'c') => self.answer("\x1b[>0;1;0c"),
            (Some(b'?'), None, 0, 'u') => self.answer("\x1b[?0u"),
            (Some(b'?'), None, 2026, 'h') => self.drawing = true,
            (Some(b'?'), None, 2026, 'l') => self.drawing = false,
            _ => self.filtered += 1,
        }
    }

    fn unhandled_osc(&mut self, _: &mut Screen, params: &[&[u8]]) {
        match params {
            [b"10", b"?"] => self.answer("\x1b]10;rgb:dddd/dddd/dddd\x1b\\"),
            [b"11", b"?"] => self.answer("\x1b]11;rgb:1111/1111/1111\x1b\\"),
            _ => self.filtered += 1,
        }
    }

    fn copy_to_clipboard(&mut self, _: &mut Screen, _: &[u8], _: &[u8]) {
        self.filtered += 1;
    }
    fn paste_from_clipboard(&mut self, _: &mut Screen, _: &[u8]) {
        self.filtered += 1;
    }
    fn set_window_icon_name(&mut self, _: &mut Screen, _: &[u8]) {
        self.filtered += 1;
    }
    fn set_window_title(&mut self, _: &mut Screen, _: &[u8]) {
        self.filtered += 1;
    }
    fn resize(&mut self, _: &mut Screen, _: (u16, u16)) {
        self.filtered += 1;
    }
    fn unhandled_control(&mut self, _: &mut Screen, _: u8) {
        self.filtered += 1;
    }
    fn unhandled_escape(&mut self, _: &mut Screen, _: Option<u8>, _: Option<u8>, _: u8) {
        self.filtered += 1;
    }
}

pub struct Model {
    parser: Parser<Hooks>,
    epoch: u64,
    mode: Option<Mode>,
    foreground: bool,
    prompts: u64,
    // the current prompt has drawn its text
    open: bool,
    input: u64,
}

impl Model {
    pub fn new(size: Size) -> Result<Self> {
        size.check()?;
        Ok(Self {
            parser: Parser::new_with_callbacks(
                size.rows.try_into()?,
                size.cols.try_into()?,
                0,
                Hooks::default(),
            ),
            mode: None,
            foreground: false,
            prompts: 0,
            open: false,
            input: 0,
            epoch: 0,
        })
    }

    pub fn page(&self, from: u64, to: u64) -> Page {
        self.parser.callbacks().page(from, to)
    }

    /// How many of the lines that scrolled off since this earlier picture were
    /// at the top of it. A viewer that has the picture already has their text.
    pub fn kept(&self, grid: &Grid, meta: &Meta) -> u64 {
        let hooks = self.parser.callbacks();
        let Some(gone) = meta.lines.checked_sub(hooks.first()).filter(|_| !meta.alt) else {
            return 0;
        };
        let lines = hooks.lines.iter().skip(gone as usize);
        let same = lines
            .zip(&grid.rows)
            .take_while(|(line, row)| line.trim_end() == row.plain().trim_end());
        same.count() as u64
    }

    pub fn filtered(&self) -> u64 {
        self.parser.callbacks().filtered
    }

    /// The last key written before the program's newest output.
    pub fn input(&self) -> u64 {
        self.input
    }

    /// Whether the program reads single keys, and whether it hides a line.
    pub fn reading(&self) -> (bool, bool) {
        let silent = self.mode.filter(|m| !m.echo);
        (
            silent.is_some_and(|m| !m.canonical),
            silent.is_some_and(|m| m.canonical),
        )
    }

    pub fn resize(&mut self, size: Size) -> Result<()> {
        size.check()?;
        if self.parser.screen().size() != (size.rows.try_into()?, size.cols.try_into()?) {
            self.parser
                .set_size(size.rows.try_into()?, size.cols.try_into()?);
        }
        self.epoch += 1;
        Ok(())
    }

    /// Nothing has been drawn yet.
    pub fn blank(&self) -> bool {
        let s = self.parser.screen();
        s.cursor_position() == (0, 0) && s.contents().trim().is_empty()
    }

    /// The program has said that its current picture is unfinished.
    pub fn drawing(&self) -> bool {
        self.parser.callbacks().drawing
    }

    pub fn reset_input(&mut self) {
        self.epoch += 1;
        self.input = 0;
    }

    /// The number of the prompt that a known shell is reading from now.
    pub fn prompt(&self) -> Option<u64> {
        (self.open && self.editor()).then_some(self.prompts)
    }

    fn editor(&self) -> bool {
        let s = self.parser.screen();
        self.foreground
            && self.mode
                == Some(Mode {
                    canonical: false,
                    echo: false,
                    echo_kill: true,
                })
            && !s.alternate_screen()
            && !s.hide_cursor()
            && s.bracketed_paste()
            && matches!(s.mouse_protocol_mode(), MouseProtocolMode::None)
    }

    pub fn process(
        &mut self,
        bytes: &[u8],
        mode: Option<Mode>,
        foreground: bool,
        input: u64,
    ) -> Vec<u8> {
        // a shell can leave one prompt and draw the next within a single read
        let left = bytes.windows(8).any(|b| b == b"\x1b[?2004l");
        let was_editor = self.editor() && !left;
        self.parser.process(bytes);
        self.settle(was_editor, mode, foreground);
        // this is the latest write preceding output, never proof of a displayed edit
        self.input = input;
        std::mem::take(&mut self.parser.callbacks_mut().answers).into_bytes()
    }

    fn settle(&mut self, was_editor: bool, mode: Option<Mode>, foreground: bool) {
        let changed = self.mode != mode || self.foreground != foreground;
        self.mode = mode;
        self.foreground = foreground;
        let editor = self.editor();
        // a shell starts to read before it draws its prompt. a letter shown in
        // between would land at the start of the line
        let was_open = self.open && was_editor;
        self.open = editor && (was_open || self.parser.screen().cursor_position().1 > 0);
        self.prompts += u64::from(self.open && !was_open);
        if changed || editor != was_editor || self.open != was_open {
            self.epoch += 1;
        }
    }

    /// A program can change how it reads keys without drawing anything.
    pub fn sample(&mut self, mode: Option<Mode>) -> bool {
        let changed = self.mode != mode;
        if changed {
            // it is no longer known to be the shell until it draws again
            self.settle(self.editor(), mode, false);
        }
        changed
    }

    pub fn capture(&self, control: bool) -> (Grid, Meta) {
        let s = self.parser.screen();
        let hooks = self.parser.callbacks();
        let (rows, cols) = s.size();
        let (row, col) = s.cursor_position();
        let (raw, secret) = self.reading();
        let meta = Meta {
            size: Size {
                rows: rows.get(),
                cols: cols.get(),
            },
            row,
            col: col.min(cols.get() - 1),
            alt: s.alternate_screen(),
            hidden: s.hide_cursor(),
            cursor_keys: s.application_cursor(),
            keypad: s.application_keypad(),
            paste: s.bracketed_paste(),
            mouse: match s.mouse_protocol_mode() {
                MouseProtocolMode::None => 0,
                MouseProtocolMode::Press => 9,
                MouseProtocolMode::PressRelease => 1000,
                MouseProtocolMode::ButtonMotion => 1002,
                MouseProtocolMode::AnyMotion => 1003,
            },
            encoding: match s.mouse_protocol_encoding() {
                MouseProtocolEncoding::Default => 0,
                MouseProtocolEncoding::Utf8 => 1005,
                MouseProtocolEncoding::Sgr => 1006,
            },
            shape: s.cursor_style() as u8,
            control,
            raw,
            secret,
            editor: self.prompt().is_some(),
            prompts: self.prompts,
            epoch: self.epoch,
            input: if control { self.input } else { 0 },
            lines: hooks.total,
            bells: hooks.bells,
        };
        (Grid::capture(s), meta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_answers_position_and_strips_clipboard_and_titles() {
        let mut s = Model::new(Size { rows: 4, cols: 24 }).unwrap();
        let response = s.process(
            b"ok\x1b]52;c;?\x07\x1b]2;ignored\x07\x1b[6n",
            None,
            false,
            0,
        );
        assert_eq!(response, b"\x1b[1;3R");
        let (g, m) = s.capture(true);
        assert_eq!(g.rows[0].plain(), "ok");
        assert_eq!(s.filtered(), 2);
        assert!(!m.editor);
    }

    #[test]
    fn a_prompt_opens_once_its_text_is_drawn() {
        let mut s = Model::new(Size { rows: 4, cols: 24 }).unwrap();
        let mode = Some(Mode {
            canonical: false,
            echo: false,
            echo_kill: true,
        });
        s.process(b"\x1b[?2004h", mode, true, 0);
        assert_eq!(s.prompt(), None);
        s.process(b"$ ", mode, true, 0);
        assert_eq!(s.prompt(), Some(1));
        s.process(b"\r\n\x1b[?2004l\r\x1b[?2004h", mode, true, 1);
        assert_eq!(s.prompt(), None);
        s.process(b"$ ", mode, true, 1);
        assert_eq!(s.prompt(), Some(2));
    }

    #[test]
    fn history_excludes_alternate_screen_and_marks_gaps() {
        let mut s = Model::new(Size { rows: 2, cols: 10 }).unwrap();
        s.process(
            b"a\r\nb\r\nc\x1b[?1049hX\r\nY\r\nZ\x1b[?1049l",
            None,
            false,
            0,
        );
        assert_eq!(s.page(0, u64::MAX).lines, ["a"]);
        for _ in 0..MAX_LINES + 1 {
            s.process(b"\r\n\x1b[34mtest", None, false, 0);
        }
        let p = s.page(0, u64::MAX);
        assert!(p.start > 0);
        assert_eq!(p.lines.len(), 256);
        assert!(p.lines.iter().all(|l| !l.contains('\x1b')));
    }
}
