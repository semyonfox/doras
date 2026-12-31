//! The local tty is owned only while a native view is active.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsFd,
        unix::{fs::OpenOptionsExt, process::CommandExt},
    },
    process::{Child, Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use nix::{
    sys::{
        signal::{SigSet, Signal},
        stat::fstat,
        termios::{FlushArg, SetArg, Termios, cfmakeraw, tcflush, tcgetattr, tcsetattr},
    },
    unistd::{isatty, read, write},
};
use tokio::io::unix::AsyncFd;

use crate::{config::SELF, terminal::Size};

pub const RESET: &str = "\x1b[?2026l\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1l\x1b>\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?2004l\x1b[0 q";

pub struct Tty {
    input: AsyncFd<File>,
    output: AsyncFd<File>,
    original: Termios,
    guard: Child,
    pub alt: bool,
}

// the kernel edits a hidden line itself. any other control key acts at once
pub fn edits_line(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| *b >= b' ' || matches!(b, 8 | 21 | 23))
}

pub fn size() -> Result<Size> {
    let win = rustix::termios::tcgetwinsize(io::stdout()).context("read terminal size")?;
    Size {
        rows: if win.ws_row == 0 { 24 } else { win.ws_row },
        cols: if win.ws_col == 0 { 80 } else { win.ws_col },
    }
    .fit()
    .check()
}

pub fn check() -> Result<Size> {
    ensure!(
        isatty(io::stdin())? && isatty(io::stdout())?,
        "interactive use needs a terminal on stdin and stdout. Use doras run for pipes"
    );
    let a = fstat(io::stdin())?;
    let b = fstat(io::stdout())?;
    ensure!(
        (a.st_dev, a.st_ino, a.st_rdev) == (b.st_dev, b.st_ino, b.st_rdev),
        "use one terminal for both stdin and stdout"
    );
    size()
}

impl Tty {
    pub fn enter() -> Result<Self> {
        check()?;
        // reopen the tty to avoid changing the calling shell's file status flags
        let device = |name, input| -> Result<_> {
            let tty = OpenOptions::new()
                .read(input)
                .write(!input)
                .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY)
                .open(name)?;
            // AsyncFd owns this file for the whole registration
            #[allow(deprecated)]
            let fd = AsyncFd::new(tty)?;
            Ok(fd)
        };
        let input = device("/proc/self/fd/0", true)?;
        let output = device("/proc/self/fd/1", false)?;
        let original = tcgetattr(input.get_ref())?;
        let mut guard = Command::new(SELF)
            .arg("__restore")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(io::stdout().as_fd().try_clone_to_owned()?))
            .process_group(0)
            .spawn()
            .context("start terminal guard")?;
        let mut ready = [0];
        guard
            .stdout
            .take()
            .context("no terminal guard")?
            .read_exact(&mut ready)?;
        ensure!(ready == [1], "terminal guard failed");
        let tty = Self {
            input,
            output,
            original,
            guard,
            alt: false,
        };
        let mut raw = tty.original.clone();
        cfmakeraw(&mut raw);
        tcsetattr(tty.input.get_ref(), SetArg::TCSANOW, &raw)?;
        Ok(tty)
    }

    pub fn discard_offline_input(&self) -> Result<()> {
        tcflush(self.input.get_ref(), FlushArg::TCIFLUSH)?;
        Ok(())
    }

    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut fd = self.input.readable().await?;
            match fd.try_io(|f| read(f.get_ref(), buf).map_err(io::Error::from)) {
                Err(_) => continue,
                Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => continue,
                Ok(result) => return result,
            }
        }
    }

    pub async fn draw(&self, text: &str) -> io::Result<()> {
        let mut bytes = text.as_bytes();
        while !bytes.is_empty() {
            let mut fd = self.output.writable().await?;
            match fd.try_io(|f| write(f.get_ref(), bytes).map_err(io::Error::from)) {
                Err(_) => continue,
                Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(result) => bytes = &bytes[result?..],
            }
        }
        Ok(())
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        let _ = tcsetattr(self.input.get_ref(), SetArg::TCSANOW, &self.original);
        let mut out = io::stdout().lock();
        if self.alt {
            let _ = out.write_all(b"\x1b[?1049l");
        }
        let _ = write!(out, "{RESET}\r\n");
        let _ = out.flush();
        if let Some(mut pipe) = self.guard.stdin.take() {
            let _ = pipe.write_all(&[1]);
        }
        let _ = self.guard.wait();
    }
}

// the read end survives a crash or SIGKILL. the parent writes only after a normal restore
pub fn restore_on_crash() -> Result<()> {
    let tty = io::stderr();
    ensure!(
        !isatty(io::stdin())? && !isatty(io::stdout())? && isatty(&tty)?,
        "expected a local terminal guard pipe"
    );
    let mut mask = SigSet::empty();
    mask.add(Signal::SIGTTOU);
    mask.thread_block()?;
    let original = tcgetattr(&tty)?;
    io::stdout().write_all(&[1])?;
    io::stdout().flush()?;
    let mut done = [0];
    if io::stdin().read_exact(&mut done).is_err() || done != [1] {
        let _ = tcsetattr(&tty, SetArg::TCSANOW, &original);
        let _ = write!(tty.lock(), "\x1b[?1049l{RESET}\r\n");
    }
    Ok(())
}

pub enum Action {
    Data(Vec<u8>),
    Detach,
    Toggle,
    Take,
    Refresh,
    Update,
    Help,
}

#[derive(Default)]
pub struct Keyboard {
    prefix: bool,
    paste: bool,
    marker: usize,
}

impl Keyboard {
    pub fn pasting(&self) -> bool {
        self.paste || self.marker != 0
    }

    pub fn parse(&mut self, bytes: &[u8]) -> Vec<Action> {
        let mut actions = Vec::new();
        let mut data = Vec::new();
        for &b in bytes {
            let marker = if self.paste {
                b"\x1b[201~"
            } else {
                b"\x1b[200~"
            };
            self.marker = if b == marker[self.marker] {
                self.marker + 1
            } else {
                usize::from(b == 27)
            };
            if self.marker == marker.len() {
                self.paste = !self.paste;
                self.marker = 0;
            }
            if self.prefix {
                self.prefix = false;
                match b {
                    b'd' | b'.' => {
                        actions.push(Action::Detach);
                        break;
                    }
                    b'p' => actions.push(Action::Toggle),
                    b't' => actions.push(Action::Take),
                    b'r' => actions.push(Action::Refresh),
                    b'u' => actions.push(Action::Update),
                    b'?' => actions.push(Action::Help),
                    0x1d => data.push(b),
                    _ => data.extend_from_slice(&[0x1d, b]),
                }
            } else if b == 0x1d && !self.paste {
                if !data.is_empty() {
                    actions.push(Action::Data(std::mem::take(&mut data)));
                }
                self.prefix = true;
            } else {
                data.push(b);
            }
        }
        if !data.is_empty() {
            actions.push(Action::Data(data));
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paste_keeps_the_escape_chord_literal_even_across_reads() {
        let bytes = b"\x1b[200~a\x1d.db\x1b[201~";
        for split in 0..=bytes.len() {
            let mut k = Keyboard::default();
            let out: Vec<_> = k
                .parse(&bytes[..split])
                .into_iter()
                .chain(k.parse(&bytes[split..]))
                .flat_map(|a| {
                    let Action::Data(bytes) = a else {
                        panic!("unexpected local action")
                    };
                    bytes
                })
                .collect();
            assert_eq!(out, bytes);
            assert!(!k.pasting());
            assert!(k.parse(&[0x1d]).is_empty());
            assert!(matches!(k.parse(b"d").as_slice(), [Action::Detach]));
        }
    }
}
