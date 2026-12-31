use std::{
    ffi::OsString,
    io::{Read, Write},
    os::{fd::AsFd, unix::ffi::OsStringExt},
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::Args;
use nix::sys::stat::fstat;
use serde_json::json;
use tokio::{
    io::{self, AsyncWriteExt},
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{
    auth,
    config::{self, Profile, Transport},
    install::Native,
    net::DispatchError,
    share,
    wire::{self, CHUNK, Command, Event, Input, Outcome, Request, Run},
};

#[derive(Debug)]
pub enum Failure {
    Connect(String),
    Login(String),
    Remote(String),
    Unknown { id: String, host: String },
}

impl Failure {
    fn unknown(id: &str, host: &str) -> Self {
        Self::Unknown {
            id: id.into(),
            host: host.into(),
        }
    }

    pub fn fields(&self) -> (&'static str, &str) {
        match self {
            Self::Connect(id) => ("connection", id),
            Self::Login(id) => ("login", id),
            Self::Remote(id) => ("remote", id),
            Self::Unknown { id, .. } => ("unknown", id),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(_) => f.write_str("connection failed before sending a request"),
            Self::Login(_) => f.write_str("login failed, command did not run"),
            Self::Remote(id) => write!(f, "remote request {id} failed"),
            Self::Unknown { id, host } => {
                write!(f, "outcome unknown. Check with doras result {host} {id}")
            }
        }
    }
}

#[derive(Args, Default)]
pub struct Options {
    /// Paired name, optionally qualified as user@host
    pub host: String,
    /// Force a transport instead of racing verified connections
    #[arg(long, value_enum)]
    pub transport: Option<Transport>,
    /// Use a fresh connection for this call
    #[arg(long)]
    pub no_share: bool,
    /// Login deadline in seconds
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=300))]
    pub connect_timeout: u64,
    /// Output one JSON object per event, with binary data encoded as base64
    #[arg(long)]
    pub json: bool,
    /// Report transport, request id and cancellation method on stderr
    #[arg(short, long)]
    pub verbose: bool,
}

#[derive(Args)]
pub struct Execute {
    #[command(flatten)]
    pub options: Options,
    /// Working directory, relative to the login home or absolute
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Forward local stdin until EOF
    #[arg(long, conflicts_with = "script")]
    pub stdin: bool,
    /// Send a file to /bin/sh, or use - to read the script from stdin
    #[arg(long, conflicts_with = "args")]
    pub script: Option<PathBuf>,
    /// Stop the job after this many seconds, measured after login
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=604800))]
    pub timeout: Option<u64>,
    /// Program and its literal arguments, after --
    #[arg(last = true, required_unless_present = "script", num_args = 1..)]
    pub args: Vec<OsString>,
}

impl Execute {
    pub async fn run(self) -> Result<i32> {
        let (command, input) = if let Some(script) = self.script {
            let input: Box<dyn Read + Send> = if script == std::path::Path::new("-") {
                Box::new(std::io::stdin())
            } else {
                Box::new(std::fs::File::open(script).context("open script")?)
            };
            (
                Command::Exec(vec![b"/bin/sh".to_vec(), b"-s".to_vec()]),
                Some(input),
            )
        } else {
            let input = self
                .stdin
                .then(|| Box::new(std::io::stdin()) as Box<dyn Read + Send>);
            (
                Command::Exec(self.args.into_iter().map(OsString::into_vec).collect()),
                input,
            )
        };
        let request = Request::Run(Run {
            id: auth::random()?,
            command,
            cwd: self.cwd.map(|p| p.into_os_string().into_vec()),
            stdin: input.is_some(),
        });
        self.options.call(request, input, self.timeout).await
    }
}

impl Options {
    pub async fn status(self) -> Result<i32> {
        self.call(
            Request::Run(Run {
                id: auth::random()?,
                command: Command::Status,
                cwd: None,
                stdin: false,
            }),
            None,
            None,
        )
        .await
    }

    pub async fn result(self, id: &str) -> Result<i32> {
        self.call(Request::Lookup(config::decode(id)?), None, None)
            .await
    }

    pub async fn shell(native: Native) -> Result<i32> {
        let Native {
            host,
            command,
            tty,
            no_stdin,
            verbose,
            connect_timeout,
            no_share,
            ..
        } = native;
        let connect_timeout = connect_timeout.unwrap_or(5);
        let stdin = !no_stdin;
        let mut shell = command.join(std::ffi::OsStr::new(" ")).into_vec();
        if tty {
            return crate::interactive::Open::shell(host, shell, verbose, connect_timeout)
                .run()
                .await;
        }
        if shell.is_empty() {
            // a shell without a terminal reads its script from stdin
            shell = b"exec \"$SHELL\" -l".to_vec();
        }
        let opts = Self {
            host,
            connect_timeout,
            no_share,
            verbose,
            ..Self::default()
        };
        opts.call(
            Request::Run(Run {
                id: auth::random()?,
                command: Command::Shell(shell),
                cwd: None,
                stdin,
            }),
            stdin.then(|| Box::new(std::io::stdin()) as Box<dyn Read + Send>),
            None,
        )
        .await
    }

    async fn call(
        self,
        request: Request,
        input: Option<Box<dyn Read + Send>>,
        seconds: Option<u64>,
    ) -> Result<i32> {
        let id = config::encode(match &request {
            Request::Run(job) => &job.id,
            Request::Lookup(id) => id,
            Request::Terminal(..) => bail!("expected a non-interactive request"),
        });
        let mut profile = Profile::require(&self.host)?;
        if let Some(transport) = self.transport {
            profile.transport = transport;
        }
        profile.validate()?;
        let limit = Duration::from_secs(self.connect_timeout);
        let query = matches!(request, Request::Lookup(_));
        let channel = share::channel(&profile, limit, !self.no_share, request)
            .await
            .map_err(|error| {
                let context = match error.downcast_ref::<DispatchError>() {
                    Some(DispatchError::Refused(_)) => Failure::Login(id.clone()),
                    Some(DispatchError::Unconfirmed(_)) => Failure::unknown(&id, &self.host),
                    Some(DispatchError::Unreachable(_) | DispatchError::Unsent(_)) | None => {
                        Failure::Connect(id.clone())
                    }
                };
                error.context(context)
            })?;
        let (mut output, control) = Output::new()?;
        let info = &channel.info;
        if self.json {
            output.json(json!({"type":"connection", "id":id, "peer":info.peer,
                "transport":info.transport, "reused":channel.reused, "shared": channel.direct.is_none()})).await?;
        } else if self.verbose {
            output
                .note(format!(
                    "{} {} via {} ({}), request {id}",
                    info.label,
                    info.peer,
                    info.transport,
                    if channel.reused { "reused" } else { "new" }
                ))
                .await?;
        }
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let (reader, mut writer) = io::split(channel.stream);
        let mut reader = io::BufReader::with_capacity(2 * CHUNK, reader);
        let credit = tokio::sync::Semaphore::new(wire::INPUT_WINDOW);
        let deadline = async {
            if let Some(s) = seconds {
                tokio::time::sleep(Duration::from_secs(s)).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let interrupted = tokio::select! {
            result = self.output(&mut reader, &id, query, &credit, &mut output) => {
                if channel.reused && matches!(result.as_ref().err().and_then(|e| e.downcast_ref::<Failure>()),
                    Some(Failure::Unknown { .. })) {
                    let _ = timeout(Duration::from_millis(250), share::retire(&profile, info.pid)).await;
                }
                return result;
            },
            Err(error) = upload(&mut writer, input, &credit, control) => {
                return Err(error).context("could not forward stdin")
            }
            _ = deadline => (124, "command timed out"),
            _ = tokio::signal::ctrl_c() => (130, "interrupted"),
            _ = term.recv() => (143, "terminated"),
        };
        let _ = timeout(Duration::from_secs(1), async {
            wire::send(&mut writer, &Input::Cancel).await?;
            writer.shutdown().await?;
            io::copy(&mut reader, &mut io::sink()).await?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        // a stopped pipe reader must not prevent a timed exit
        let _ = timeout(Duration::from_millis(100), async {
            if self.json {
                output
                    .json(json!({"type":"cancel", "id":id, "reason":interrupted.1}))
                    .await
            } else {
                output
                    .note(format!("{} (request {id})", interrupted.1))
                    .await
            }
        })
        .await;
        Ok(interrupted.0)
    }

    async fn output(
        &self,
        reader: &mut io::BufReader<impl io::AsyncRead + Unpin>,
        id: &str,
        query: bool,
        credit: &tokio::sync::Semaphore,
        output: &mut Output,
    ) -> Result<i32> {
        // the first event confirms that a reused route still reaches the host.
        // after that a command is allowed to be silent for as long as it needs
        let mut first = true;
        let mut next = None;
        loop {
            let event: Event = match next.take() {
                Some(event) => Ok(event),
                None if first => {
                    first = false;
                    let limit = Duration::from_secs(self.connect_timeout);
                    timeout(limit, wire::receive(reader, CHUNK + 4096))
                        .await
                        .context("timed out waiting for the host to acknowledge the request")
                        .and_then(|result| result)
                }
                None => wire::receive(reader, CHUNK + 4096).await,
            }
            .with_context(|| Failure::unknown(id, &self.host))?;
            match event {
                Event::InputCredit => {
                    ensure!(
                        credit.available_permits() <= wire::INPUT_WINDOW / 2,
                        "unexpected stdin credit"
                    );
                    credit.add_permits(wire::INPUT_WINDOW / 2);
                }
                Event::Started { scope } => {
                    output.last = Instant::now();
                    let method = if scope {
                        "systemd scope"
                    } else {
                        "process group"
                    };
                    if self.json {
                        output
                            .json(json!({"type":"started", "id":id, "cancellation":method}))
                            .await?;
                    } else if self.verbose {
                        output.note(format!("cancellation uses a {method}")).await?;
                    }
                }
                Event::Stdout(data) => {
                    // rsync stops its transport as soon as this output says that
                    // something failed, and then it would never print the reason
                    if !self.json && output.apart && wire::complete(reader.buffer()) {
                        match wire::receive(reader, CHUNK + 4096).await? {
                            Event::Stderr(error) => {
                                output.bytes(false, id, "stderr", error).await?;
                            }
                            event => next = Some(event),
                        }
                    }
                    output.bytes(self.json, id, "stdout", data).await?;
                }
                Event::Stderr(data) => output.bytes(self.json, id, "stderr", data).await?,
                Event::Notice(message) => {
                    if self.json {
                        output
                            .json(json!({"type":"notice", "id":id, "message":message}))
                            .await?;
                    } else {
                        output.note(message.escape_default().to_string()).await?;
                    }
                }
                Event::Failed(message) => {
                    return Err(anyhow::Error::msg(message.escape_default().to_string()))
                        .context(Failure::Remote(id.into()));
                }
                Event::Finished(outcome) => {
                    if self.json {
                        output
                            .json(json!({"type":"result", "id":id, "outcome":outcome}))
                            .await?;
                    } else if query {
                        output
                            .write(false, format!("{id} {outcome:?}\n").into_bytes())
                            .await?;
                    }
                    return match outcome {
                        Outcome::Exited { code, .. } => Ok(code),
                        Outcome::Running if query => Ok(0),
                        Outcome::Cancelled => Ok(130),
                        Outcome::Failed => Ok(255),
                        Outcome::Unknown if query => Ok(254),
                        _ => bail!("unknown outcome for {id}"),
                    };
                }
            }
        }
    }
}

// one write at a time gives pipe consumers backpressure. keep blocking writes
// off the transport thread so it can still handle keepalives and cancellation
struct Output {
    tx: mpsc::Sender<WriteRequest>,
    control: mpsc::Sender<Input>,
    // stdout and stderr go to different places, so nobody sees their order
    apart: bool,
    // stdout and stderr, once their local reader has gone
    closed: [bool; 2],
    window: usize,
    delivered: usize,
    sample: usize,
    last: Instant,
}

struct WriteRequest {
    stderr: bool,
    bytes: Vec<u8>,
    done: oneshot::Sender<io::Result<()>>,
}

impl Output {
    fn new() -> Result<(Self, mpsc::Receiver<Input>)> {
        let (tx, mut rx) = mpsc::channel::<WriteRequest>(1);
        let mut stdout = std::fs::File::from(std::io::stdout().as_fd().try_clone_to_owned()?);
        let mut stderr = std::fs::File::from(std::io::stderr().as_fd().try_clone_to_owned()?);
        std::thread::Builder::new().spawn(move || {
            while let Some(request) = rx.blocking_recv() {
                let file = if request.stderr {
                    &mut stderr
                } else {
                    &mut stdout
                };
                let _ = request.done.send(file.write_all(&request.bytes));
            }
        })?;
        let [a, b] = [fstat(std::io::stdout())?, fstat(std::io::stderr())?];
        let (control, receiver) = mpsc::channel(8);
        Ok((
            Self {
                tx,
                control,
                apart: (a.st_dev, a.st_ino) != (b.st_dev, b.st_ino),
                closed: [false; 2],
                window: wire::INITIAL_OUTPUT,
                delivered: 0,
                sample: 0,
                last: Instant::now(),
            },
            receiver,
        ))
    }

    async fn write(&mut self, stderr: bool, bytes: Vec<u8>) -> Result<()> {
        if self.closed[usize::from(stderr)] {
            return Ok(());
        }
        let (done, result) = oneshot::channel();
        self.tx
            .send(WriteRequest {
                stderr,
                bytes,
                done,
            })
            .await
            .map_err(|_| anyhow::anyhow!("output channel closed"))?;
        match result.await? {
            // the command gets the broken pipe and the rest of it still runs
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                self.closed[usize::from(stderr)] = true;
                let _ = self.control.send(Input::Closed { stderr }).await;
                Ok(())
            }
            result => Ok(result?),
        }
    }

    async fn json(&mut self, value: serde_json::Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.write(false, bytes).await
    }

    async fn note(&mut self, text: String) -> Result<()> {
        self.write(true, format!("doras: {text}\n").into_bytes())
            .await
    }

    async fn bytes(&mut self, json: bool, id: &str, name: &str, bytes: Vec<u8>) -> Result<()> {
        let len = bytes.len();
        if json {
            self.json(json!({"type":name, "id":id, "data":STANDARD.encode(&bytes)}))
                .await?;
        } else {
            self.write(name == "stderr", bytes).await?;
        }

        // keep the queue short on a slow link. fast consumers can ask for more
        // in flight, without sending a receipt for each frame
        self.delivered += len;
        if self.delivered >= self.window / 3 {
            let previous = self.window;
            // a retransmission can release several frames at once. measure a
            // full window before allowing 400 ms of output at the new rate
            self.sample += self.delivered;
            if self.sample >= self.window {
                let millis = usize::try_from(self.last.elapsed().as_millis())
                    .unwrap_or(usize::MAX)
                    .max(1);
                self.window = (self.sample * 400 / millis)
                    .clamp(previous, wire::MAX_OUTPUT)
                    .next_multiple_of(wire::INITIAL_OUTPUT / 3);
                self.sample = 0;
                self.last = Instant::now();
            }
            let bytes = u32::try_from(self.delivered + self.window - previous)?;
            let _ = self.control.send(Input::OutputCredit(bytes)).await;
            self.delivered = 0;
        }
        Ok(())
    }
}

async fn upload(
    writer: &mut (impl io::AsyncWrite + Unpin),
    input: Option<Box<dyn Read + Send>>,
    credit: &tokio::sync::Semaphore,
    mut control: mpsc::Receiver<Input>,
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel(2);
    let mut sending = input.is_some();
    if let Some(mut input) = input {
        // a read from a still-open pipe must never keep the CLI alive after exit
        std::thread::spawn(move || {
            loop {
                let mut buf = vec![0; CHUNK];
                let chunk = match input.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        Ok(buf)
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => Err(e),
                };
                if tx.blocking_send(chunk).is_err() {
                    break;
                }
            }
        });
    }
    loop {
        let frame = tokio::select! {
            biased;
            Some(frame) = control.recv() => frame,
            chunk = async {
                let permit = credit.acquire().await?;
                Ok::<_, anyhow::Error>((permit, rx.recv().await))
            }, if sending => match chunk? {
                (permit, Some(data)) => {
                    permit.forget();
                    Input::Data(data?)
                }
                (_, None) => {
                    sending = false;
                    Input::End
                }
            },
        };
        // a peer that has stopped reading may already have queued the result
        if wire::send(writer, &frame).await.is_err() {
            return Ok(());
        }
    }
}
