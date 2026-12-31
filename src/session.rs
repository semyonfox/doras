use std::{
    env,
    ffi::{OsStr, OsString},
    io::ErrorKind,
    net::SocketAddr,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            net::UnixStream as StdSocket,
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::FutureExt;
use nix::{
    sys::{
        signal::{Signal, killpg},
        wait::{Id as WaitId, WaitPidFlag, WaitStatus, waitid},
    },
    unistd::{Pid, Uid, User},
};
use pam_client2::{Context as Pam, Flag, conv_null};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use tokio::{
    io::{self, AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::{Child, ChildStdin, Command},
    sync::{OnceCell, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

use crate::{
    config,
    terminal::{Launch, Reply, Size},
    terminal_host,
    wire::{self, CHUNK, Event, Id, Input, MAX_PARALLEL, MAX_REQUEST, Outcome, Run},
};

#[derive(Deserialize, Serialize)]
pub enum Task {
    Run(Run),
    Start(Id, Launch),
    // with the network's round trip, where the transport measures it
    View(Id, Size, Option<Duration>),
    History(Id, u64, u64),
}

// the original PAM worker stays alive until its last terminal closes
#[derive(Clone)]
pub struct Lease {
    pub path: PathBuf,
    _hold: watch::Receiver<()>,
}

pub struct Worker {
    dir: TempDir,
    control: UnixStream,
    child: Child,
    holds: watch::Sender<()>,
}

impl Worker {
    pub async fn start(peer: SocketAddr, listen: SocketAddr, umask: u32) -> Result<Self> {
        let dir = TempDir::new_in(config::runtime()?)?;
        let (control, child) = StdSocket::pair()?;
        control.set_nonblocking(true)?;
        let mut control = UnixStream::from_std(control)?;
        let mut child = Command::new(config::SELF)
            .arg("__session")
            .arg(peer.to_string())
            .arg(listen.to_string())
            .arg(dir.path())
            .arg(std::process::id().to_string())
            .arg(umask.to_string())
            .stdin(Stdio::from(OwnedFd::from(child)))
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        ensure!(control.read_u8().await? == 1, "account session unavailable");
        // the worker closes PAM when the control socket reaches EOF
        ensure!(child.try_wait()?.is_none(), "session closed during login");
        Ok(Self {
            dir,
            control,
            child,
            holds: watch::channel(()).0,
        })
    }

    pub fn lease(&self) -> Lease {
        Lease {
            path: self.dir.path().join("jobs"),
            _hold: self.holds.subscribe(),
        }
    }

    pub async fn close(mut self) {
        self.holds.closed().await;
        let _ = self.control.shutdown().await;
        let _ = timeout(Duration::from_secs(3), self.child.wait()).await;
    }
}

struct Environment {
    user: User,
    // set by the host's files and then by its PAM session, such as the system locale
    host: Vec<(OsString, OsString)>,
    peer: SocketAddr,
    listen: SocketAddr,
    // a login shell finds these out by itself, so only commands wait for them
    login: OnceCell<Login>,
}

struct Login {
    path: OsString,
    scope: bool,
}

// an ssh login gets these files from sshd's own PAM service. the fallback service
// that covers doras seldom reads them, and then PATH, dates and sorting differ
fn host_settings() -> Vec<(OsString, OsString)> {
    let setting = |line: &str| {
        let line = line.trim();
        let (name, value) = line
            .strip_prefix("export ")
            .unwrap_or(line)
            .split_once('=')?;
        let value = ['"', '\'']
            .iter()
            .find_map(|&quote| value.strip_prefix(quote)?.strip_suffix(quote))
            .unwrap_or(value);
        let valid = !name.is_empty()
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            && !value.contains('\0');
        valid.then(|| (name.into(), value.into()))
    };
    [
        "/etc/environment",
        "/etc/default/locale",
        "/etc/locale.conf",
    ]
    .iter()
    .filter_map(|file| std::fs::read_to_string(file).ok())
    .flat_map(|text| text.lines().filter_map(setting).collect::<Vec<_>>())
    .collect()
}

// older systemd-run versions can expand variables in literal argv
async fn has_scopes() -> bool {
    env::var_os("XDG_RUNTIME_DIR").is_some_and(|p| Path::new(&p).join("bus").exists())
        && Command::new("/usr/bin/systemd-run")
            .arg("--help")
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .await
            .is_ok_and(|out| {
                out.status.success()
                    && String::from_utf8_lossy(&out.stdout).contains("--expand-environment=")
            })
}

impl Environment {
    async fn login(&self) -> Result<&Login> {
        self.login
            .get_or_try_init(async || {
                let limit = Duration::from_secs(10);
                let (path, scope) = tokio::join!(timeout(limit, self.path()), has_scopes());
                let path = path.context("login shell took too long")??;
                Ok(Login { path, scope })
            })
            .await
    }

    async fn path(&self) -> Result<OsString> {
        // capture only PATH. shell startup chatter must never enter a command's stdout
        let mut cmd = Command::new(&self.user.shell);
        self.prepare(&mut cmd);
        let mut child = cmd
            .args(["-lc", "exec /usr/bin/printenv -0 HOME PATH"])
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut buf = Vec::new();
        child
            .stdout
            .take()
            .context("missing PATH pipe")?
            .take(65536)
            .read_to_end(&mut buf)
            .await?;
        ensure!(
            buf.len() < 65536 && child.wait().await?.success(),
            "login shell failed"
        );
        let mut fields = buf
            .strip_suffix(&[0])
            .context("no login PATH")?
            .rsplitn(2, |b| *b == 0);
        let path = fields.next().context("missing PATH")?;
        ensure!(fields.next().is_some(), "missing login environment");
        ensure!(!path.is_empty(), "empty login PATH");
        Ok(OsString::from_vec(path.to_vec()))
    }

    fn prepare(&self, cmd: &mut Command) {
        cmd.env_clear()
            .env("LANG", "C.UTF-8")
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .envs(self.host.iter().map(|(name, value)| (name, value)))
            .env("USER", &self.user.name)
            .env("LOGNAME", &self.user.name)
            .env("HOME", &self.user.dir)
            .env("SHELL", &self.user.shell)
            // how prompts, editors and login tools notice that they run on
            // another machine
            .env(
                "SSH_CONNECTION",
                format!(
                    "{} {} {} {}",
                    self.peer.ip(),
                    self.peer.port(),
                    self.listen.ip(),
                    self.listen.port()
                ),
            )
            .current_dir(&self.user.dir);
        if let Some(dir) = env::var_os("XDG_RUNTIME_DIR") {
            cmd.env("XDG_RUNTIME_DIR", dir);
        }
    }

    // bash reads ~/.bashrc for a command when it sees this. that belongs to the
    // ssh form, and exact commands go without it
    fn as_ssh(&self, cmd: &mut Command) {
        let client = format!(
            "{} {} {}",
            self.peer.ip(),
            self.peer.port(),
            self.listen.port()
        );
        cmd.env("SSH_CLIENT", client);
    }

    async fn command(&self, job: &Run) -> Result<(Command, Option<String>)> {
        let login = self.login().await?;
        let (program, args): (&OsStr, Vec<&OsStr>) = match &job.command {
            wire::Command::Exec(argv) => {
                let (program, args) = argv.split_first().context("a command is required")?;
                ensure!(
                    !program.is_empty() && args.len() < 16384,
                    "invalid argument list"
                );
                (
                    OsStr::from_bytes(program),
                    args.iter().map(|arg| OsStr::from_bytes(arg)).collect(),
                )
            }
            wire::Command::Shell(text) => {
                let mut args = vec![OsStr::new("-c"), OsStr::from_bytes(text)];
                // $0 is the bare name under ssh, and bash starts its errors with
                // it. fish would take this as an argument of the command
                args.extend(self.user.shell.file_name().filter(|name| {
                    ["bash", "dash", "ksh", "sh", "zsh"]
                        .map(OsStr::new)
                        .contains(name)
                }));
                (self.user.shell.as_os_str(), args)
            }
            wire::Command::Status => (
                OsStr::new("/bin/sh"),
                vec![
                    OsStr::new("-c"),
                    OsStr::new(
                        "cat /proc/loadavg && grep -E '^(MemTotal|MemAvailable|SwapFree):' /proc/meminfo && df -Pk -- \"$HOME\"",
                    ),
                ],
            ),
        };
        let unit = login
            .scope
            .then(|| format!("doras-{}.scope", config::encode(&job.id)));
        let mut cmd = if let Some(unit) = &unit {
            let mut scope = Command::new("/usr/bin/systemd-run");
            scope
                .args([
                    "--user",
                    "--scope",
                    "--quiet",
                    "--collect",
                    "--expand-environment=no",
                    "--unit",
                    unit,
                    "--",
                ])
                .arg(program);
            scope
        } else {
            Command::new(program)
        };
        self.prepare(&mut cmd);
        if matches!(job.command, wire::Command::Shell(_)) {
            self.as_ssh(&mut cmd);
        }
        cmd.env("PATH", &login.path);
        if let Some(cwd) = &job.cwd {
            let path = Path::new(OsStr::from_bytes(cwd));
            ensure!(!path.as_os_str().is_empty(), "empty working directory");
            cmd.current_dir(self.user.dir.join(path));
        }
        cmd.args(args)
            .process_group(0)
            .kill_on_drop(true)
            .stdin(if job.stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok((cmd, unit))
    }
}

pub async fn serve(
    peer: SocketAddr,
    listen: SocketAddr,
    dir: PathBuf,
    parent: i32,
    umask: u32,
) -> Result<()> {
    // PAM can still choose a different mask when it opens the session
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(umask));
    let control = StdSocket::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    control.set_nonblocking(true)?;
    let mut control = UnixStream::from_std(control)?;
    let user = config::account()?;
    ensure!(
        !user.uid.is_root()
            && control.peer_cred()?.uid() == user.uid.as_raw()
            && control.peer_cred()?.pid() == Some(parent),
        "invalid session owner"
    );
    let mut pam = Pam::new("doras", Some(&user.name), conv_null::Conversation::new())?;
    pam.set_rhost(Some(&peer.ip().to_string()))?;
    pam.acct_mgmt(Flag::SILENT)?;
    ensure!(pam.user()? == user.name, "PAM changed the account");
    let session = pam.open_session(Flag::SILENT)?;
    ensure!(
        !user.uid.is_root() && !user.shell.as_os_str().is_empty(),
        "a non-root login account is required"
    );
    let environment = Arc::new(Environment {
        user,
        host: [host_settings(), session.envlist().into()].concat(),
        peer,
        listen,
        login: OnceCell::new(),
    });
    let listener = UnixListener::bind(dir.join("jobs"))?;
    let terminals = Arc::new(terminal_host::Terminals::default());
    control.write_u8(1).await?;
    let mut jobs = JoinSet::new();
    loop {
        tokio::select! {
            _ = control.read_u8() => break,
            Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
            incoming = listener.accept(), if jobs.len() < MAX_PARALLEL => {
                let (socket, _) = incoming?;
                let creds = socket.peer_cred()?;
                if creds.uid() == Uid::current().as_raw() && creds.pid() == Some(parent) {
                    let environment = Arc::clone(&environment);
                    let terminals = Arc::clone(&terminals);
                    jobs.spawn(async move {
                        let _ = handle(socket, &environment, &terminals).await;
                    });
                }
            }
        }
    }
    while jobs.join_next().await.is_some() {}
    drop(session);
    Ok(())
}

enum Flow {
    InputCredit,
    OutputCredit(u32),
    Closed { stderr: bool },
}

async fn feed(
    mut reader: io::ReadHalf<UnixStream>,
    mut stdin: Option<ChildStdin>,
    flow: tokio::sync::mpsc::Sender<Flow>,
) -> Result<()> {
    // always keep reading the control stream, even if the child never reads stdin
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(wire::INPUT_WINDOW);
    let mut tx = stdin.as_ref().map(|_| tx);
    let output = flow.clone();
    let receive = async {
        loop {
            match wire::receive::<Input>(&mut reader, CHUNK + 16).await? {
                Input::Data(bytes) => {
                    tx.as_ref()
                        .context("unexpected stdin")?
                        .try_send(bytes)
                        .map_err(|_| anyhow::anyhow!("stdin window exceeded"))?;
                }
                Input::End => tx = None,
                Input::Cancel => return Ok(()),
                Input::OutputCredit(bytes) => output.send(Flow::OutputCredit(bytes)).await?,
                Input::Closed { stderr } => output.send(Flow::Closed { stderr }).await?,
            }
        }
    };
    let write = async move {
        let mut count = 0;
        while let Some(bytes) = rx.recv().await {
            if let Some(pipe) = &mut stdin
                && let Err(e) = pipe.write_all(&bytes).await
            {
                if e.kind() != ErrorKind::BrokenPipe {
                    return Err(e.into());
                }
                stdin = None;
            }
            count += 1;
            if count == wire::INPUT_WINDOW / 2 {
                flow.send(Flow::InputCredit).await?;
                count = 0;
            }
        }
        drop(stdin);
        std::future::pending::<Result<()>>().await
    };
    tokio::select! { result = receive => result, result = write => result }
}

async fn stop(child: &mut Child, unit: Option<&str>) {
    if let Some(id) = child.id().and_then(|id| i32::try_from(id).ok()) {
        let _ = killpg(Pid::from_raw(id), Signal::SIGKILL);
    }
    if let Some(unit) = unit {
        let _ = timeout(
            Duration::from_secs(1),
            Command::new("/usr/bin/systemctl")
                .args(["--user", "kill", "--signal=KILL", "--kill-whom=all", unit])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await;
    }
    let _ = child.wait().await;
}

async fn handle(
    mut socket: UnixStream,
    env: &Environment,
    terminals: &terminal_host::Terminals,
) -> Result<()> {
    let job = match wire::receive(&mut socket, MAX_REQUEST).await? {
        Task::Run(run) => run,
        Task::Start(id, launch) => {
            let mut cmd = Command::new(config::SELF);
            env.prepare(&mut cmd);
            env.as_ssh(&mut cmd);
            if !launch.args.is_empty() {
                match env.login().await {
                    Ok(login) => cmd.env("PATH", &login.path),
                    Err(e) => {
                        let failed = Reply::Failed(format!("terminal startup: {e}"));
                        return wire::send(&mut socket, &failed).await;
                    }
                };
            }
            cmd.env("TERM", "xterm-256color")
                .env("COLORTERM", "truecolor")
                // the screen model reads UTF-8 only, so ncurses must not switch
                // to the old line drawing character set for borders
                .env("NCURSES_NO_UTF8_ACS", "1")
                .arg("__tty")
                .arg("--")
                .args(launch.args.iter().cloned().map(OsString::from_vec));
            return terminals
                .start(id, cmd, launch, &env.user.shell, socket)
                .await;
        }
        Task::View(id, size, rtt) => return terminals.view(id, size, rtt, socket).await,
        Task::History(id, from, to) => {
            return terminals.history(id, from, to, socket).await;
        }
    };
    let shell = matches!(job.command, wire::Command::Shell(_));
    let (mut child, unit) = match env
        .command(&job)
        .await
        .and_then(|(mut cmd, unit)| Ok((cmd.spawn()?, unit)))
    {
        Ok(spawned) => spawned,
        Err(e) => {
            wire::send(
                &mut socket,
                &Event::Failed(format!("could not start command: {e}")),
            )
            .await?;
            return Ok(());
        }
    };
    let (reader, mut writer) = io::split(socket);
    let stdin = child.stdin.take();
    let (flow, flows) = tokio::sync::mpsc::channel(8);
    let result = tokio::select! {
        _ = feed(reader, stdin, flow) => Err(anyhow::anyhow!("cancelled")),
        result = output(&mut child, &mut writer, unit.is_some(), shell, flows) => result,
    };
    match result {
        Ok(value) => wire::send(&mut writer, &Event::Finished(value)).await?,
        Err(_) => {
            stop(&mut child, unit.as_deref()).await;
            wire::send(&mut writer, &Event::Finished(Outcome::Cancelled)).await?;
        }
    }
    writer.shutdown().await?;
    Ok(())
}

// leave the leader waitable until both pipes drain. this keeps its group
// number reserved if cancellation arrives after the shell itself exits
async fn exited(pid: Pid) -> Result<()> {
    let mut changes = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG;
    while waitid(WaitId::Pid(pid), flags)? == WaitStatus::StillAlive {
        changes.recv().await.context("lost child notification")?;
    }
    Ok(())
}

async fn read(pipe: &mut Option<impl io::AsyncRead + Unpin>, buf: &mut [u8]) -> io::Result<usize> {
    match pipe {
        Some(pipe) => pipe.read(buf).await,
        None => Ok(0),
    }
}

async fn discard(pipe: Option<impl io::AsyncRead + Unpin>) {
    if let Some(mut pipe) = pipe {
        let _ = io::copy(&mut pipe, &mut io::sink()).await;
    }
}

async fn output(
    child: &mut Child,
    writer: &mut io::WriteHalf<UnixStream>,
    scope: bool,
    shell: bool,
    mut flows: tokio::sync::mpsc::Receiver<Flow>,
) -> Result<Outcome> {
    // none after the end of a stream
    let (mut stdout, mut stderr) = (child.stdout.take(), child.stderr.take());
    wire::send(writer, &Event::Started { scope }).await?;
    let mut a = vec![0; CHUNK];
    let mut b = vec![0; CHUNK];
    let pid = i32::try_from(child.id().context("missing child pid")?)?;
    let exit = exited(Pid::from_raw(pid));
    tokio::pin!(exit);
    let mut finished = false;
    let mut budget = wire::INITIAL_OUTPUT;
    let mut quiet = Instant::now();
    loop {
        if finished && stdout.is_none() && stderr.is_none() {
            break;
        }
        // keep several frames in flight during startup so a single large pipe
        // read can't turn the initial window into a stop-and-wait protocol
        let chunk = budget.min((budget / 3).clamp(wire::INITIAL_OUTPUT / 3, CHUNK));
        let event = tokio::select! {
            biased;
            Some(flow) = flows.recv() => match flow {
                Flow::InputCredit => Event::InputCredit,
                Flow::Closed { stderr: false } => { stdout = None; continue; }
                Flow::Closed { stderr: true } => { stderr = None; continue; }
                Flow::OutputCredit(bytes) => {
                    if budget == 0 {
                        quiet = Instant::now() + Duration::from_millis(200);
                    }
                    let bytes = usize::try_from(bytes)?;
                    ensure!(bytes != 0 && bytes <= wire::MAX_OUTPUT - budget, "invalid output credit");
                    budget += bytes;
                    continue;
                }
            },
            result = &mut exit, if !finished => {
                result?;
                finished = true;
                quiet = Instant::now() + Duration::from_millis(200);
                continue;
            }
            n = read(&mut stdout, &mut a[..chunk]), if stdout.is_some() && chunk > 0 => {
                let n = n?;
                if n == 0 { stdout = None; continue; }
                budget -= n;
                // when both have something, output goes first as it does in sshd,
                // and the error right behind it
                let chunk = chunk.min(budget);
                let output = Event::Stdout(a[..n].to_vec());
                if stderr.is_some() && chunk > 0
                    && let Some(m) = read(&mut stderr, &mut b[..chunk]).now_or_never().transpose()?
                    && m > 0
                {
                    budget -= m;
                    wire::send(writer, &output).await?;
                    Event::Stderr(b[..m].to_vec())
                } else {
                    output
                }
            }
            n = read(&mut stderr, &mut b[..chunk]), if stderr.is_some() && chunk > 0 => {
                let n = n?;
                if n == 0 { stderr = None; continue; }
                budget -= n;
                Event::Stderr(b[..n].to_vec())
            }
            _ = sleep_until(quiet), if finished && !shell && chunk > 0 => {
                wire::send(writer, &Event::Notice("a child kept an output pipe open after exit, detached after 200 ms of quiet".into())).await?;
                tokio::spawn(async move { tokio::join!(discard(stdout), discard(stderr)) });
                break;
            }
        };
        wire::send(writer, &event).await?;
        quiet = Instant::now() + Duration::from_millis(200);
    }
    let status = child.wait().await?;
    Ok(Outcome::Exited {
        code: status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
        signal: status.signal(),
    })
}
