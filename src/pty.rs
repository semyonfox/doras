use std::{
    ffi::OsString,
    fs::OpenOptions,
    io,
    os::{fd::OwnedFd, unix::process::CommandExt},
    path::Path,
    process::Stdio,
};

use anyhow::{Context, Result, ensure};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, FdFlag, OFlag, fcntl},
    pty::{Winsize, openpty},
    sys::{
        stat::fstat,
        termios::{LocalFlags, tcgetattr},
    },
    unistd::{geteuid, getpgrp, getpid, getuid, isatty, read, setsid, tcgetpgrp, ttyname, write},
};
use tokio::{
    io::unix::AsyncFd,
    process::{Child, Command},
};

pub struct Pty {
    master: AsyncFd<OwnedFd>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub canonical: bool,
    pub echo: bool,
    // bash turns this off along with echo before `read -es` starts its editor
    pub echo_kill: bool,
}

impl Pty {
    pub fn spawn(mut cmd: Command, rows: u16, cols: u16) -> Result<(Self, Child)> {
        ensure!(rows > 0 && cols > 0, "terminal dimensions must be nonzero");
        let pair = openpty(
            Some(&Winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )
        .context("open terminal")?;
        for fd in [&pair.master, &pair.slave] {
            fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))
                .context("set terminal close-on-exec")?;
        }
        let flags = OFlag::from_bits_truncate(fcntl(&pair.master, FcntlArg::F_GETFL)?);
        fcntl(&pair.master, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))
            .context("set terminal master nonblocking")?;

        // the slave stays blocking, including the shell's standard descriptors
        cmd.stdin(Stdio::from(pair.slave.try_clone()?))
            .stdout(Stdio::from(pair.slave.try_clone()?))
            .stderr(Stdio::from(pair.slave))
            .kill_on_drop(true);
        // OwnedFd keeps the descriptor valid and fixed for the registration's lifetime
        #[allow(deprecated)]
        let master = AsyncFd::new(pair.master).context("register terminal readiness")?;
        let pty = Self { master };
        let child = cmd.spawn().context("spawn terminal child")?;
        Ok((pty, child))
    }

    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut ready = self.master.readable().await?;
            match ready.try_io(|fd| read(fd.get_ref(), buf).map_err(io::Error::from)) {
                Ok(Ok(len)) => return Ok(len),
                // Linux reports the last slave closing as EIO on the master
                Ok(Err(err)) if err.raw_os_error() == Some(Errno::EIO as i32) => return Ok(0),
                Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(err)) => return Err(err),
                Err(_) => continue,
            }
        }
    }

    pub async fn write_all(&self, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let mut ready = self.master.writable().await?;
            match ready.try_io(|fd| write(fd.get_ref(), buf).map_err(io::Error::from)) {
                Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(Ok(len)) => buf = &buf[len..],
                Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(err)) => return Err(err),
                Err(_) => continue,
            }
        }
        Ok(())
    }

    pub fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        ensure!(rows > 0 && cols > 0, "terminal dimensions must be nonzero");
        // TIOCSWINSZ also sends SIGWINCH to the terminal's foreground group
        rustix::termios::tcsetwinsize(
            self.master.get_ref(),
            rustix::termios::Winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .context("resize terminal")
    }

    pub fn mode(&self) -> Result<Mode> {
        let termios = tcgetattr(self.master.get_ref()).context("read terminal mode")?;
        Ok(Mode {
            canonical: termios.local_flags.contains(LocalFlags::ICANON),
            echo: termios.local_flags.contains(LocalFlags::ECHO),
            echo_kill: termios.local_flags.contains(LocalFlags::ECHOK),
        })
    }

    pub fn foreground(&self) -> Option<i32> {
        tcgetpgrp(self.master.get_ref())
            .ok()
            .map(|pid| pid.as_raw())
            .filter(|pid| *pid > 0)
    }
}

// only call in the dedicated __tty child, never in the listener or session worker
pub fn enter(args: Vec<OsString>) -> Result<()> {
    let uid = getuid();
    ensure!(
        !uid.is_root() && geteuid() == uid,
        "terminal child must run as an unprivileged user"
    );
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    ensure!(
        isatty(&stdin)? && isatty(&stdout)? && isatty(&stderr)?,
        "terminal child needs terminal standard descriptors"
    );
    let input = fstat(&stdin)?;
    for output in [fstat(&stdout)?, fstat(&stderr)?] {
        ensure!(
            (input.st_dev, input.st_ino, input.st_rdev)
                == (output.st_dev, output.st_ino, output.st_rdev),
            "terminal child standard descriptors must share one terminal"
        );
    }

    setsid().context("create terminal session")?;
    // opening the slave without O_NOCTTY makes it this new session's terminal
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/proc/self/fd/0")
        .context("acquire controlling terminal")?;
    let group = getpgrp();
    ensure!(
        group == getpid()
            && tcgetpgrp(&terminal)? == group
            && tcgetpgrp(&stdin)? == group
            && tcgetpgrp(&stdout)? == group
            && tcgetpgrp(&stderr)? == group,
        "terminal child is not the foreground session leader"
    );
    drop(terminal);

    let mut command = if let Some((program, args)) = args.split_first() {
        let mut command = std::process::Command::new(program);
        command.args(args);
        command
    } else {
        let shell = std::env::var_os("SHELL")
            .filter(|shell| !shell.is_empty())
            .context("terminal child needs a configured SHELL")?;
        // a leading dash asks for a login shell, as sshd and login do
        let mut name = OsString::from("-");
        name.push(Path::new(&shell).file_name().unwrap_or(&shell));
        let mut command = std::process::Command::new(&shell);
        command.arg0(name);
        command
    };
    command.env("SSH_TTY", ttyname(&stdin)?);
    Err(command.exec()).context("execute terminal program")
}
