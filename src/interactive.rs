use std::{
    collections::VecDeque, ffi::OsString, io::IsTerminal, os::unix::ffi::OsStringExt,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use serde_json::json;
use tokio::{
    io,
    sync::mpsc,
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_util::task::AbortOnDropHandle;

use crate::{
    config::{self, Profile, Transport},
    display::Display,
    fast,
    net::{self, Client, DispatchError},
    predict,
    terminal::{
        self, HISTORY_PAGE, HISTORY_ROWS, Input, Launch, MAX_IDLE, MAX_INPUT, MAX_LINES, Operation,
        Page, Reply, Text,
    },
    tty::{self, Action, Keyboard, Tty},
    update::{self, Mismatch},
    wire::{self, Id, MAX_REQUEST, Request, Stream},
};

const HELP: &str =
    "Ctrl-]  d detach  p prediction  t take control  r redraw  u update host  Ctrl-] literal";
// a hidden line travels in steps of this many bytes
const PADDING: usize = 64;

#[derive(Args)]
struct Target {
    /// Paired name, optionally qualified as user@host
    host: String,
    #[arg(long, value_enum)]
    transport: Option<Transport>,
    /// Connection deadline in seconds
    #[arg(long, default_value_t=5, value_parser=clap::value_parser!(u64).range(1..=300))]
    connect_timeout: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Predict {
    Auto,
    Never,
}

#[derive(Args)]
struct Options {
    #[command(flatten)]
    target: Target,
    /// Tentatively underline predictable edits after a matching shell echo
    #[arg(long, value_enum, default_value = "auto")]
    predict: Predict,
    /// Leave the shell detached if the link fails
    #[arg(long)]
    no_reconnect: bool,
    /// Show session ID, connection and prediction counts
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Args)]
#[command(after_help=HELP)]
pub struct Open {
    #[command(flatten)]
    options: Options,
    /// Idle seconds before a detached shell at its prompt expires
    #[arg(long, default_value_t=3600, value_parser=clap::value_parser!(u32).range(1..=i64::from(MAX_IDLE)))]
    idle_timeout: u32,
    /// Optional program and literal arguments after --
    #[arg(last = true)]
    args: Vec<OsString>,
}

#[derive(Args)]
#[command(after_help=HELP)]
pub struct Attach {
    #[command(flatten)]
    options: Options,
    #[arg(allow_hyphen_values = true)]
    id: Option<String>,
}

#[derive(Args)]
pub struct List {
    #[command(flatten)]
    target: Target,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct Close {
    #[command(flatten)]
    target: Target,
    #[arg(allow_hyphen_values = true)]
    id: String,
}

struct View {
    client: Client,
    stream: Stream,
    id: Id,
    number: u64,
}

fn refusal(reason: String) -> anyhow::Error {
    let message: String = reason
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect();
    DispatchError::Refused(message).into()
}

impl Target {
    async fn request(&self, op: Operation) -> Result<(Client, Stream, Reply)> {
        let mut profile = Profile::require(&self.host)?;
        if let Some(t) = self.transport {
            profile.transport = t;
        }
        let limit = Duration::from_secs(self.connect_timeout);
        let purpose = match op {
            Operation::Open(_) | Operation::Attach { .. } => net::Purpose::Terminal,
            _ => net::Purpose::Request,
        };
        let client = net::connect(&profile, purpose, limit).await?;
        timeout(limit, async {
            let mut stream = client
                .request(&Request::Terminal(terminal::VERSION, op))
                .await?;
            let release = client.confirm().await?;
            if release.terminal != terminal::VERSION {
                let host = self.host.clone();
                return Err(Mismatch { host, release }.into());
            }
            let reply: Reply = wire::receive(&mut stream, MAX_REQUEST)
                .await
                .context("no terminal reply, check that the host supports native terminals")?;
            if let Reply::Failed(reason) = reply {
                return Err(refusal(reason));
            }
            Ok((client, stream, reply))
        })
        .await
        .context("timed out starting the terminal request")?
    }

    async fn connect(&self, op: Operation) -> Result<View> {
        let (client, stream, reply) = self.request(op).await?;
        let Reply::View { id, number } = reply else {
            bail!("expected a terminal ID")
        };
        Ok(View {
            client,
            stream,
            id,
            number,
        })
    }
}

impl List {
    pub async fn run(self) -> Result<()> {
        let (_, _, reply) = self.target.request(Operation::List).await?;
        let Reply::Sessions(sessions) = reply else {
            bail!("unexpected terminal directory reply")
        };
        if self.json {
            let list: Vec<_> = sessions
                .iter()
                .map(|s| {
                    json!({
                        "id": config::encode(&s.id),
                        "age_seconds": s.age,
                        "viewers": s.viewers
                    })
                })
                .collect();
            println!("{}", json!(list));
        } else if sessions.is_empty() {
            println!("No live terminals");
        } else {
            println!("{:<22}  {:>10}  VIEWERS", "ID", "AGE");
            for s in sessions {
                println!("{}  {:>9}s  {}", config::encode(&s.id), s.age, s.viewers);
            }
        }
        Ok(())
    }
}

impl Close {
    pub async fn run(self) -> Result<()> {
        let id = config::decode(&self.id)?;
        let (_, _, reply) = self.target.request(Operation::Close(id)).await?;
        ensure!(matches!(reply, Reply::Closed), "unexpected close reply");
        Ok(())
    }
}

impl Open {
    pub fn shell(host: String, command: Vec<u8>, verbose: bool, connect_timeout: u64) -> Self {
        // the account's own shell interprets the command, as it does without -t
        let args = if command.is_empty() {
            vec![]
        } else {
            let run = ["/bin/sh", "-c", "exec \"$SHELL\" -c \"$1\"", "sh"];
            run.into_iter()
                .map(OsString::from)
                .chain([OsString::from_vec(command)])
                .collect()
        };
        Self {
            options: Options {
                target: Target {
                    host,
                    transport: None,
                    connect_timeout,
                },
                predict: Predict::Auto,
                no_reconnect: false,
                verbose,
            },
            idle_timeout: 3600,
            args,
        }
    }

    pub async fn run(self) -> Result<i32> {
        let launch = Launch {
            size: tty::check()?,
            idle: self.idle_timeout,
            args: self.args.into_iter().map(OsString::into_vec).collect(),
        };
        launch.check()?;
        self.options.run(Operation::Open(launch)).await
    }
}

impl Attach {
    pub async fn run(self) -> Result<i32> {
        let id = self.id.as_deref().map(config::decode).transpose()?;
        self.options
            .run(Operation::Attach {
                id,
                size: tty::check()?,
            })
            .await
    }
}

/// Letters that are not worth a packet each, see `Input::Letters`.
#[derive(Default)]
struct Letters {
    text: String,
    shown: bool,
    sent: Option<Instant>,
}

impl Letters {
    // nobody is waiting to see these. the program could still have an answer to
    // them, and unseen ones show as soon as the next prompt does
    fn due(&self, plain: bool, delay: Option<Duration>) -> Option<Instant> {
        let delay = delay.unwrap_or_default().min(Duration::from_millis(250));
        let wait = match (self.shown, plain) {
            (true, true) => Duration::from_millis(500),
            (true, false) => delay,
            (false, _) => delay / 2,
        };
        self.sent.map(|at| at + wait)
    }

    fn take(&mut self, receipts: &mut Receipts, d: &mut Display) -> Option<Input> {
        d.prediction.sent();
        if self.text.is_empty() {
            return None;
        }
        self.sent = Some(Instant::now());
        let text = Text {
            seen: receipts.take(),
            data: std::mem::take(&mut self.text).into_bytes(),
        };
        Some(if self.shown {
            Input::DrawnLetters(text)
        } else {
            Input::Letters(text)
        })
    }
}

/// When to fetch rows that have scrolled off the screen.
struct Backlog {
    unread: u64,
    scrolled: Instant,
    page: Instant,
}

impl Backlog {
    fn new(now: Instant) -> Self {
        Self {
            unread: 0,
            scrolled: now,
            page: now,
        }
    }

    fn due(&mut self, unread: u64) -> Instant {
        if unread > self.unread {
            self.scrolled = Instant::now();
        }
        self.unread = unread;
        if unread > MAX_LINES as u64 {
            // output is outrunning what the host keeps, so a page now would be
            // a fragment. wait for a pause, but not forever
            let pause = self.scrolled + Duration::from_millis(250);
            pause.min(self.page + Duration::from_secs(2))
        } else if unread >= HISTORY_ROWS as u64 {
            self.page + Duration::from_millis(100)
        } else {
            self.page + Duration::from_millis(400)
        }
    }
}

/// Pictures the host doesn't know about yet. The next key or check tells it.
#[derive(Default)]
struct Receipts {
    frames: u64,
    bytes: usize,
    // the host needs the next one, to measure the link or to stop guessing what
    // is missing
    urgent: bool,
}

impl Receipts {
    /// Returns whether this can't wait, because the host soon stops sending.
    fn frame(&mut self, bytes: usize) -> bool {
        self.frames += 1;
        self.bytes += bytes;
        self.urgent || self.frames > 3 || self.bytes > 2048
    }

    fn take(&mut self) -> u64 {
        self.urgent = false;
        self.bytes = 0;
        std::mem::take(&mut self.frames)
    }
}

/// When to ask whether the host is still there.
struct Contact {
    packets: u64,
    // the silence counts from here
    since: Instant,
    // a key was sent after the last packet
    waiting: bool,
    pause: Duration,
    rest: Duration,
    look: Instant,
    lost: Option<Instant>,
}

impl Contact {
    // how long the host may be silent when something should come back, and when
    // nothing is due. a router can forget a connection after half a minute
    const PAUSE: Duration = Duration::from_secs(3);
    const REST: Duration = Duration::from_secs(20);
    // the kernel looks after a quiet TCP connection for a quarter of the traffic
    const REST_TCP: Duration = Duration::from_secs(3600);
    // and how long it may then take to answer
    const PATIENCE: Duration = Duration::from_secs(4);

    fn new(packets: u64, tcp: bool) -> Self {
        let now = Instant::now();
        Self {
            packets,
            since: now,
            waiting: false,
            pause: Self::PAUSE,
            rest: if tcp { Self::REST_TCP } else { Self::REST },
            look: now + Self::PAUSE,
            lost: None,
        }
    }

    fn heard(&mut self, packets: u64) {
        self.packets = packets;
        self.since = Instant::now();
        self.waiting = false;
        self.lost = None;
    }

    fn message(&mut self, packets: u64) {
        self.heard(packets);
        self.pause = Self::PAUSE;
        self.look = self.since + self.pause;
    }

    fn key(&mut self, packets: u64) {
        if packets != self.packets || !self.waiting {
            self.message(packets);
            self.waiting = true;
        }
    }

    /// Returns whether to ask. The transport's own receipts are an answer too,
    /// and looking for them sends nothing.
    fn check(&mut self, packets: u64, resting: bool) -> bool {
        if packets != self.packets {
            self.heard(packets);
            self.pause = Self::REST.min(self.pause * 2);
        }
        let now = Instant::now();
        self.look = self.since + if resting { self.rest } else { self.pause };
        if self.look > now {
            return false;
        }
        self.lost.get_or_insert(now + Self::PATIENCE);
        self.look = now + Duration::from_secs(1);
        true
    }
}

enum End {
    Exit(i32),
    Detach,
    Unconfirmed,
    Lost,
}

impl Options {
    // a host too old for this terminal can be updated on the spot
    async fn open(&self, op: Operation) -> Result<View> {
        let target = &self.target;
        let host = &target.host;
        let context = || {
            format!(
                "opening terminal on {host}. If the reply was lost, check doras ls {host} before starting another"
            )
        };
        let mismatch = match target.connect(op.clone()).await {
            Err(e) => e.downcast::<Mismatch>().map_err(|e| e.context(context()))?,
            Ok(view) => return Ok(view),
        };
        if mismatch.release.newer() {
            return Err(mismatch.into());
        }
        let mut answer = String::new();
        if std::io::stderr().is_terminal() {
            eprint!("doras: {mismatch}\nUpdate it now? [Y/n] ");
            std::io::stdin().read_line(&mut answer)?;
            answer.make_ascii_lowercase();
        }
        ensure!(
            answer == "\n" || matches!(answer.trim(), "y" | "yes"),
            "{mismatch}. Update it with doras update {host}"
        );
        let limit = Duration::from_secs(target.connect_timeout);
        let profile = Profile::require(&target.host)?;
        let client = net::connect(&profile, net::Purpose::Request, limit).await?;
        update::push(&client).await?;
        drop(client);
        ensure!(
            update::settled(&profile, limit).await?,
            "updated, but the previous version is still running there for its open terminals"
        );
        target.connect(op).await.with_context(context)
    }

    async fn run(self, op: Operation) -> Result<i32> {
        let target = &self.target;
        let mut connection = self.open(op).await?;
        let id = connection.id;
        let label = config::encode(&id);
        if self.verbose {
            eprintln!(
                "doras: {} on {} via {}",
                label,
                target.host,
                connection.client.link.name()
            );
        }
        let mut quit = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
        let mut resize =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
        let mut d = Display::new(Tty::enter()?, tty::size()?, self.predict == Predict::Auto);
        let release = connection.client.confirm().await?;
        if release.older() {
            d.note(format!(
                "doras  {} runs {}, you have {}   Ctrl-] u to update it",
                target.host,
                release.version,
                update::VERSION
            ))
            .await?;
        }
        let session = async {
            loop {
                let peer = connection.client.link.peer;
                let end = active(&mut d, connection, &mut resize, &target.host).await?;
                match end {
                    End::Lost if !self.no_reconnect => {
                        let Some(next) = self.reconnect(&mut d, id, peer).await? else {
                            return Ok(End::Detach);
                        };
                        connection = next;
                    }
                    _ => return Ok(end),
                }
            }
        };
        let result: Result<End> = tokio::select! {
            result = session => result,
            _ = quit.recv() => Ok(End::Detach),
            _ = hangup.recv() => Ok(End::Detach),
            _ = tokio::signal::ctrl_c() => Ok(End::Detach),
        };
        let p = &d.prediction;
        let counts = (p.shown, p.matched, p.withdrawn, d.filtered);
        let unread = d.unread();
        drop(d);
        if matches!(result, Ok(End::Exit(_))) && unread > 0 {
            eprintln!("doras: {unread} scrollback rows unavailable before exit");
        }
        if self.verbose {
            eprintln!(
                "doras: {} tentative, {} matched, {} withdrawn, {} filtered terminal events",
                counts.0, counts.1, counts.2, counts.3
            );
        }
        match result? {
            End::Exit(code) => Ok(code),
            End::Detach => {
                eprintln!("Detached. Return with doras attach {} {label}", target.host);
                Ok(0)
            }
            End::Unconfirmed => bail!(
                "detached before the host confirmed your final input. Check doras attach {} {label} before repeating it",
                target.host
            ),
            End::Lost => bail!(
                "connection lost. Return with doras attach {} {label}",
                target.host
            ),
        }
    }

    async fn reconnect(
        &self,
        d: &mut Display,
        id: Id,
        peer: std::net::SocketAddr,
    ) -> Result<Option<View>> {
        let start = Instant::now();
        let mut delay = Duration::from_millis(250);
        let mut buffer = [0; MAX_INPUT];
        let mut keyboard = Keyboard::default();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        'retry: loop {
            let route = net::source_changed(peer);
            tokio::pin!(route);
            let attempt = async move {
                let r = self
                    .target
                    .connect(Operation::Attach {
                        id: Some(id),
                        size: tty::size()?,
                    })
                    .await;
                if r.is_err() {
                    sleep(delay).await;
                }
                r
            };
            tokio::pin!(attempt);
            loop {
                tokio::select! {
                    biased;
                    _ = &mut route => {
                        delay = Duration::from_millis(250);
                        continue 'retry;
                    }
                    _ = tick.tick() => {
                        d.note(format!("doras  reconnecting   {}s offline   input paused   Ctrl-] d to leave",
                            start.elapsed().as_secs())).await?;
                    }
                    r = &mut attempt => match r {
                        Ok(c) => {
                            ensure!(c.id == id, "unexpected reattached terminal");
                            d.reconnected().await?;
                            return Ok(Some(c));
                        }
                        Err(e) if matches!(e.downcast_ref::<DispatchError>(), Some(DispatchError::Refused(_)))
                            || e.is::<Mismatch>() => return Err(e),
                        Err(_) => break,
                    },
                    n = d.tty.read(&mut buffer) => {
                        let n = n?;
                        if n == 0 || keyboard.parse(&buffer[..n]).iter().any(|a| matches!(a, Action::Detach)) {
                            return Ok(None);
                        }
                    }
                }
            }
            delay = (delay * 2).min(Duration::from_secs(4));
        }
    }
}

async fn get_history(client: &Client, id: Id, from: u64, to: u64) -> Result<Option<Page>> {
    let mut stream = client
        .request(&Request::Terminal(
            terminal::VERSION,
            Operation::History { id, from, to },
        ))
        .await?;
    let reply = wire::receive(&mut stream, MAX_REQUEST).await?;
    client.finish(stream);
    match reply {
        Reply::Page(page) => {
            let page = page.unpack(HISTORY_PAGE + 32)?;
            ensure!(page.start > from || !page.lines.is_empty(), "empty page");
            Ok(Some(page))
        }
        _ => bail!("terminal ended"),
    }
}

async fn active(
    d: &mut Display,
    view: View,
    resize: &mut tokio::signal::unix::Signal,
    host: &str,
) -> Result<End> {
    let View {
        client,
        stream,
        id,
        number,
    } = view;
    let (mut reader, mut writer) = io::split(stream);
    let route = net::source_changed(client.link.peer);
    tokio::pin!(route);
    // read and write whole frames independently. cancelling a partially read
    // length prefix in the select loop would desynchronise the stream.
    let (send, mut messages) = mpsc::channel(8);
    let datagrams = client.link.datagrams();
    let mut copies = fast::Copies::new(datagrams.clone(), number);
    let _read = AbortOnDropHandle::new(tokio::spawn(async move {
        fast::receive(&mut reader, datagrams, number, MAX_REQUEST, send).await
    }));
    let (out, mut input) = mpsc::channel::<(Input, fast::Policy)>(8);
    let mut write = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Some((event, policy)) = input.recv().await {
            if wire::send(&mut writer, &event).await.is_err() {
                return;
            }
            copies.sent(&event, policy);
        }
    }));
    let started = Instant::now();
    let mut contact = Contact::new(client.link.heard(), client.link.is_tcp());
    let mut updating = None;
    let mut history = None;
    let mut backlog = Backlog::new(started);
    // a prefix split between two reads can expand the next batch by one byte
    let mut bytes = [0; MAX_INPUT - 1];
    let mut keyboard = Keyboard::default();
    let mut queue = VecDeque::new();
    let mut receipts = Receipts {
        urgent: client.link.rtt().is_none(),
        ..Receipts::default()
    };
    let mut letters = Letters::default();
    let mut hidden = Vec::new();
    let code = loop {
        if !d.concealed() {
            // the program gave up on its hidden line. half a password must not
            // reach whatever reads next
            hidden.clear();
        }
        if client.link.closed() {
            return Ok(End::Lost);
        }
        let deadline = d.deadline();
        let policy = if d.catching_up() {
            fast::Policy::Recovering
        } else {
            fast::Policy::OnLoss
        };
        let batch = letters
            .due(d.prediction.plain(), client.link.rtt())
            .unwrap_or(started);
        let history_at = backlog.due(d.unread());
        let need_history = d.unread() > 0 && history.is_none();
        tokio::select! {
            _ = &mut route => return Ok(End::Lost),
            _ = &mut write => return Ok(End::Lost),
            _ = sleep_until(contact.lost.unwrap_or(started)), if contact.lost.is_some() => return Ok(End::Lost),
            ready = out.reserve(), if !queue.is_empty() => {
                let Ok(permit) = ready else { return Ok(End::Lost) };
                permit.send((queue.pop_front().expect("pending input"), policy));
            }
            _ = sleep_until(batch), if !letters.text.is_empty() => {
                queue.extend(letters.take(&mut receipts, d));
            }
            _ = sleep_until(contact.look) => {
                if contact.check(client.link.heard(), d.resting()) {
                    queue.push_back(Input::Ping(receipts.take()));
                }
            }
            _ = resize.recv() => {
                let size = d.resize().await?;
                queue.extend(letters.take(&mut receipts, d));
                if let Some(Input::Resize(last)) = queue.back_mut() {
                    *last = size;
                } else {
                    queue.push_back(Input::Resize(size));
                }
            }
            _ = sleep_until(deadline.unwrap_or(started)), if deadline.is_some() => d.expire().await?,
            reply = messages.recv() => {
                contact.message(client.link.heard());
                match reply {
                    Some(Reply::Screen(update) | Reply::Answer(update)) => {
                        let bytes = update.size()?;
                        d.frame(update).await?;
                        if receipts.frame(bytes) {
                            queue.push_back(Input::Ack(receipts.take()));
                        }
                    }
                    Some(Reply::Refresh { through, sample, screen }) => {
                        d.refresh(through, sample, screen).await?;
                        receipts.urgent = true;
                    }
                    Some(Reply::Silent(seq)) => d.silent(seq).await?,
                    Some(Reply::Pong) => {}
                    Some(Reply::Exit { code, filtered, last }) => {
                        d.filtered = filtered;
                        if let Some(update) = last {
                            d.frame(update).await?;
                        }
                        // no new input now. drain outstanding scrollback while
                        // the host still owns it, retaining the remote exit code
                        let flush = async {
                            while d.unread() > 0 {
                                let page = match history.take() {
                                    Some(page) => page.await,
                                    None if d.scrolled() => Ok(None),
                                    None => get_history(&client, id, d.lines, d.missing()).await,
                                };
                                let Ok(page) = page else { break };
                                d.history(page).await?;
                            }
                            Ok::<_, anyhow::Error>(())
                        };
                        if let Ok(result) = timeout(Duration::from_secs(8), flush).await {
                            result?;
                        }
                        break code;
                    }
                    Some(Reply::Failed(reason)) => return Err(refusal(reason)),
                    Some(_) => bail!("unexpected terminal reply"),
                    None => return Ok(End::Lost),
                }
            }
            result = async { updating.as_mut().expect("active update").await }, if updating.is_some() => {
                updating = None;
                d.note(match result {
                    Ok(Some(new)) => format!("doras  {host} updated to {new}. This terminal stays on the old one until it closes"),
                    Ok(None) => format!("doras  {host} already runs this version"),
                    Err(e) => format!("doras  could not update {host}: {e:#}"),
                }).await?;
            }
            _ = sleep_until(history_at), if need_history => {
                if d.scrolled() {
                    backlog.page = Instant::now();
                    d.history(None).await?;
                } else {
                    history = Some(Box::pin(get_history(&client, id, d.lines, d.missing())));
                }
            }
            page = async { history.as_mut().expect("active history request").await }, if history.is_some() => {
                history = None;
                backlog.page = Instant::now();
                if let Ok(page) = page {
                    d.history(page).await?;
                }
            }
            // at most one unread batch waits for the writer. still process
            // screen updates and timeouts when the remote program reads slowly
            n = d.tty.read(&mut bytes), if queue.is_empty() => {
                let n = n?;
                if n == 0 { return Ok(End::Detach); }
                let paste = keyboard.pasting();
                let actions = keyboard.parse(&bytes[..n]);
                let paste = paste || keyboard.pasting() || actions.len() > 1;
                for action in actions {
                    if !matches!(action, Action::Data(_)) {
                        queue.extend(letters.take(&mut receipts, d));
                    }
                    match action {
                        Action::Data(data) if d.concealed() => {
                            let wait = tty::edits_line(&data) && hidden.len() + data.len() <= MAX_INPUT / 2;
                            hidden.extend(data);
                            if wait {
                                continue;
                            }
                            queue.extend(letters.take(&mut receipts, d));
                            for data in hidden.chunks(MAX_INPUT / 2) {
                                d.key(data, true).await?;
                                let size = data.len().next_multiple_of(PADDING);
                                queue.push_back(Input::Hidden {
                                    text: Text { seen: receipts.take(), data: data.to_vec() },
                                    padding: vec![0; size - data.len()],
                                });
                            }
                            hidden.clear();
                        }
                        Action::Data(data) if d.controls() => {
                            let shown = d.key(&data, paste).await?;
                            if (shown || d.ahead()) && predict::letter(&data) {
                                if letters.shown != shown {
                                    queue.extend(letters.take(&mut receipts, d));
                                    letters.shown = shown;
                                }
                                letters.text.push_str(str::from_utf8(&data)?);
                                continue;
                            }
                            queue.extend(letters.take(&mut receipts, d));
                            let text = Text { seen: receipts.take(), data };
                            queue.push_back(if shown { Input::Drawn(text) } else { Input::Key(text) });
                        }
                        Action::Data(_) => {}
                        Action::Detach => {
                            queue.push_back(Input::Detach);
                            let leave = async {
                                for event in queue {
                                    if out.send((event, fast::Policy::OnLoss)).await.is_err() { break; }
                                }
                                while let Some(reply) = messages.recv().await {
                                    match reply {
                                        Reply::Detached(filtered) => {
                                            d.filtered = filtered;
                                            return End::Detach;
                                        }
                                        Reply::Exit { code, filtered, .. } => {
                                            d.filtered = filtered;
                                            return End::Exit(code);
                                        }
                                        Reply::Failed(_) => break,
                                        _ => {}
                                    }
                                }
                                End::Unconfirmed
                            };
                            // a dead network must never trap the user in raw mode
                            return Ok(timeout(Duration::from_secs(1), leave).await.unwrap_or(End::Unconfirmed));
                        }
                        Action::Toggle => {
                            d.prediction.enabled = !d.prediction.enabled;
                            d.note(if d.prediction.enabled {
                                "doras  automatic prediction"
                            } else {
                                "doras  prediction off"
                            }).await?;
                        }
                        Action::Take => queue.push_back(Input::Take),
                        Action::Refresh => {
                            d.prediction.clear(d.sent);
                            d.redraw().await?;
                        }
                        Action::Update => {
                            if updating.is_none() {
                                updating = Some(Box::pin(update::push(&client)));
                                d.note(format!("doras  updating {host}")).await?;
                            }
                        }
                        Action::Help => d.note(HELP).await?,
                    }
                }
                // letters of a hidden line stay here. a check must not show that
                // somebody is typing one
                if !queue.is_empty() || !letters.text.is_empty() {
                    contact.key(client.link.heard());
                }
            }
        }
    };
    Ok(End::Exit(code))
}
