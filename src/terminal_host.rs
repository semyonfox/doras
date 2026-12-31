//! PTY and screen lifetime belong to a PAM session, independent of any viewer.

use anyhow::{Context, Result, bail, ensure};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::{
    collections::{HashMap, VecDeque},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
    process::{Child, Command},
    sync::{mpsc, watch},
    time::{Instant, sleep, sleep_until, timeout, timeout_at},
};

use crate::{
    auth,
    grid::Grid,
    predict::letter,
    pty::Pty,
    screen::Model,
    terminal::{
        Head, Input, Launch, MAX_FRAMES, MAX_INPUT, MAX_REFRESH, Meta, Packed, Reply, Size, Text,
        Update,
    },
    wire::{self, Id},
};

#[derive(Default)]
pub struct Terminals(Mutex<HashMap<Id, Arc<Room>>>);

#[derive(Clone, Copy)]
struct Viewer {
    token: Id,
    size: Size,
}

struct State {
    model: Model,
    viewers: Vec<Viewer>,
    attached: bool,
    written: u64,
    // the first key since the program last drew anything
    asked: Option<(u64, Instant)>,
    waiting: Waiting,
    activity: Instant,
    exit: Option<i32>,
}

/// The newest key whose effect the viewer has not drawn by itself.
#[derive(Clone, Copy, Default)]
struct Waiting {
    key: u64,
    // the newest enter at a prompt. the next prompt is probably close
    enter: u64,
    // the newest letter among them, and the last screen seen before typing it
    letter: u64,
    screen: u64,
    // the last of the letters that arrived together
    together: u64,
    // this viewer draws its own letters when it can
    draws: bool,
}

impl State {
    fn controls(&self, token: &Id) -> bool {
        self.viewers.last().is_some_and(|v| v.token == *token)
    }
}

enum Write {
    Key {
        token: Id,
        seq: u64,
        screen: u64,
        data: Vec<u8>,
        shown: bool,
    },
    Answer(Vec<u8>),
    Detach(mpsc::Sender<Receipt>),
}

struct Shell {
    pid: i32,
    executable: PathBuf,
}

impl Shell {
    fn foreground(&self, pty: &Pty) -> bool {
        // exec preserves the shell PID and process group even when the new
        // program changes how it echoes input
        pty.foreground() == Some(self.pid)
            && std::fs::read_link(format!("/proc/{}/exe", self.pid))
                .is_ok_and(|path| path == self.executable)
    }

    // a stopped or background job is unfinished work, even at a prompt
    fn has_jobs(&self) -> bool {
        std::fs::read_to_string(format!("/proc/{0}/task/{0}/children", self.pid))
            .is_ok_and(|children| !children.trim().is_empty())
    }

    // fish also uses its line editor to read hidden input
    fn known_editor(&self) -> bool {
        matches!(
            self.executable.file_name().and_then(|s| s.to_str()),
            Some("bash" | "zsh")
        )
    }
}

struct Room {
    pty: Pty,
    shell: Option<Shell>,
    state: watch::Sender<State>,
    input: mpsc::Sender<Write>,
}

impl Terminals {
    fn get(&self, id: &Id) -> Result<Arc<Room>> {
        self.0
            .lock()
            .ok()
            .and_then(|r| r.get(id).cloned())
            .context("terminal ended")
    }

    pub async fn start(
        &self,
        id: Id,
        cmd: Command,
        launch: Launch,
        shell: &Path,
        mut control: UnixStream,
    ) -> Result<()> {
        let (room, mut child, input) = match Room::start(cmd, &launch, shell) {
            Ok(room) => room,
            Err(e) => {
                return wire::send(
                    &mut control,
                    &Reply::Failed(format!("terminal startup: {e}")),
                )
                .await;
            }
        };
        let room = Arc::new(room);
        self.0
            .lock()
            .map_err(|_| anyhow::anyhow!("terminal worker unavailable"))?
            .insert(id, room.clone());
        let run = async {
            wire::send(&mut control, &Reply::Ready(id)).await?;
            let idle = Duration::from_secs(u64::from(launch.idle));
            tokio::select! {
                _ = control.read_u8() => Ok(()),
                result = room.drive(&mut child, input, idle) => result,
            }
        }
        .await;
        if let Ok(mut rooms) = self.0.lock() {
            rooms.remove(&id);
        }
        room.state.send_modify(|s| {
            s.exit.get_or_insert(255);
        });
        if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
            // a hangup lets the shell save its history and warn its jobs
            let _ = kill(Pid::from_raw(pid), Signal::SIGHUP);
            let _ = kill(Pid::from_raw(pid), Signal::SIGCONT);
            if timeout(Duration::from_secs(1), child.wait()).await.is_err() {
                // closing the master also sends a hangup to its foreground job
                let _ = child.kill().await;
            }
        }
        let _ = control.shutdown().await;
        run
    }

    pub async fn history(&self, id: Id, from: u64, to: u64, mut socket: UnixStream) -> Result<()> {
        let reply = match self.get(&id) {
            Ok(room) => {
                let page = room.state.borrow().model.page(from, to);
                Reply::Page(Packed::encode(page)?)
            }
            Err(_) => Reply::Failed("terminal ended".into()),
        };
        wire::send(&mut socket, &reply).await
    }

    pub async fn view(
        &self,
        id: Id,
        size: Size,
        rtt: Option<Duration>,
        mut socket: UnixStream,
    ) -> Result<()> {
        let room = match self.get(&id) {
            Ok(room) => room,
            Err(_) => {
                return wire::send(&mut socket, &Reply::Failed("terminal ended".into())).await;
            }
        };
        let token = auth::random()?;
        let view = Viewer {
            token,
            size: size.check()?,
        };
        room.take(view)?;
        let result = async {
            let (mut reader, mut writer) = socket.split();
            let (tx, rx) = mpsc::channel(16);
            tokio::select! {
                result = room.keys(token, size, &mut reader, tx) => result,
                result = updates(token, room.state.subscribe(), rx, &mut writer, rtt) => result,
            }
        }
        .await;
        room.leave(&token);
        let _ = socket.shutdown().await;
        result
    }
}

impl Room {
    fn start(
        cmd: Command,
        launch: &Launch,
        shell: &Path,
    ) -> Result<(Self, Child, mpsc::Receiver<Write>)> {
        launch.check()?;
        let size = launch.size;
        let model = Model::new(size)?;
        let (pty, child) = Pty::spawn(cmd, size.rows, size.cols)?;
        let shell = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|_| launch.args.is_empty())
            .and_then(|pid| {
                Some(Shell {
                    pid,
                    executable: shell.canonicalize().ok()?,
                })
            });
        let (input, rx) = mpsc::channel(32);
        let (state, _) = watch::channel(State {
            model,
            viewers: vec![],
            attached: false,
            written: 0,
            asked: None,
            waiting: Waiting::default(),
            activity: Instant::now(),
            exit: None,
        });
        Ok((
            Self {
                pty,
                shell,
                state,
                input,
            },
            child,
            rx,
        ))
    }

    fn take(&self, view: Viewer) -> Result<()> {
        let size = view.size.check()?;
        if self.state.borrow().exit.is_none() {
            self.pty.resize(size.rows, size.cols)?;
        }
        self.state.send_modify(|s| {
            s.viewers.retain(|v| v.token != view.token);
            s.viewers.push(view);
            s.attached = true;
            s.model.reset_input();
            (s.written, s.asked, s.waiting) = (0, None, Waiting::default());
            let _ = s.model.resize(size);
            s.activity = Instant::now();
        });
        Ok(())
    }

    fn leave(&self, token: &Id) {
        self.state.send_modify(|s| {
            let active = s.controls(token);
            s.viewers.retain(|v| v.token != *token);
            s.activity = Instant::now();
            if active {
                s.model.reset_input();
                (s.written, s.asked, s.waiting) = (0, None, Waiting::default());
                if let Some(view) = s.viewers.last() {
                    let sz = view.size;
                    if self.pty.resize(sz.rows, sz.cols).is_ok() {
                        let _ = s.model.resize(sz);
                    }
                }
            }
        });
    }

    async fn keys(
        &self,
        token: Id,
        mut size: Size,
        socket: &mut (impl tokio::io::AsyncRead + Unpin),
        acks: mpsc::Sender<Receipt>,
    ) -> Result<()> {
        let mut last = 0;
        let mut screen: u64 = 0;
        loop {
            let event: Input = wire::receive(socket, MAX_INPUT + 32).await?;
            let (seen, alone) = match &event {
                Input::Key(text)
                | Input::Drawn(text)
                | Input::Letters(text)
                | Input::DrawnLetters(text)
                | Input::Hidden { text, .. } => (text.seen, false),
                Input::Ack(seen) => (*seen, true),
                Input::Ping(seen) => (*seen, false),
                _ => (0, false),
            };
            screen = screen
                .checked_add(seen)
                .context("invalid terminal receipt")?;
            if !matches!(event, Input::Resize(_) | Input::Take | Input::Detach) {
                acks.send(Receipt::Frame { screen, alone }).await?;
            }
            if let Input::DrawnLetters(text) = &event {
                let count = str::from_utf8(&text.data)?.chars().count() as u64;
                self.state.send_if_modified(|s| {
                    if s.controls(&token) {
                        s.waiting.together = last + count;
                    }
                    false
                });
            }
            let mut key = async |data: Vec<u8>, shown: bool| {
                ensure!(
                    !data.is_empty() && data.len() <= MAX_INPUT,
                    "invalid terminal input"
                );
                last += 1;
                if self.state.borrow().controls(&token) && self.state.borrow().exit.is_none() {
                    let key = Write::Key {
                        token,
                        seq: last,
                        screen,
                        data,
                        shown,
                    };
                    self.input.send(key).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            let mut letters = async |text: Text, shown: bool| {
                for letter in str::from_utf8(&text.data)?.chars() {
                    key(letter.to_string().into_bytes(), shown).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            match event {
                Input::Letters(text) => letters(text, false).await?,
                Input::DrawnLetters(text) => letters(text, true).await?,
                Input::Key(text) | Input::Hidden { text, .. } => key(text.data, false).await?,
                Input::Drawn(text) => key(text.data, true).await?,
                Input::Resize(dimensions) => {
                    size = dimensions.check()?;
                    if self.state.borrow().controls(&token) {
                        self.take(Viewer { token, size })?;
                    } else {
                        self.state.send_modify(|s| {
                            if let Some(view) = s.viewers.iter_mut().find(|v| v.token == token) {
                                view.size = size;
                            }
                        });
                    }
                }
                Input::Take => self.take(Viewer { token, size })?,
                Input::Ack(_) => {}
                Input::Ping(_) => acks.send(Receipt::Ping).await?,
                Input::Detach if self.state.borrow().exit.is_some() => return Ok(()),
                Input::Detach => {
                    // place the acknowledgement behind any preceding PTY writes
                    self.input.send(Write::Detach(acks)).await?;
                    let _ = socket.read_u8().await;
                    return Ok(());
                }
            }
        }
    }

    async fn write(&self, mut input: mpsc::Receiver<Write>) -> Result<()> {
        let mut next = Instant::now();
        let mut submitted = None;
        while let Some(item) = input.recv().await {
            match item {
                Write::Key {
                    token,
                    seq,
                    screen,
                    data,
                    shown,
                } if self.state.borrow().controls(&token) => {
                    let prompt = self.state.borrow().model.prompt();
                    if shown && prompt.is_none() {
                        // the network can deliver several letters at once. some
                        // programs would take that for a paste
                        if next > Instant::now() {
                            sleep_until(next).await;
                        }
                        next = Instant::now() + LETTER_GAP;
                    }
                    if let Some((at, prompt)) = submitted.take()
                        && letter(&data)
                    {
                        // between two prompts the kernel would echo this, and
                        // then the shell would draw it again
                        let ready = |s: &State| s.model.prompt().is_some_and(|p| p > prompt);
                        let mut state = self.state.subscribe();
                        let _ = timeout_at(at + BETWEEN_PROMPTS, state.wait_for(ready)).await;
                    }
                    if data.ends_with(b"\r") {
                        submitted = prompt.map(|prompt| (Instant::now(), prompt));
                    }
                    let entered = submitted.is_some();
                    let mode = self.pty.mode().ok();
                    self.pty.write_all(&data).await?;
                    self.state.send_if_modified(|s| {
                        // wakes the viewer's loop, which times the silence
                        let first = s.asked.is_none();
                        if s.controls(&token) {
                            s.written = seq;
                            if shown {
                                s.waiting.draws = true;
                            } else if letter(&data) {
                                (s.waiting.letter, s.waiting.screen) = (seq, screen);
                            } else {
                                s.waiting.key = seq;
                                if entered {
                                    s.waiting.enter = seq;
                                }
                            }
                            s.activity = Instant::now();
                            s.asked.get_or_insert((seq, s.activity));
                        }
                        s.model.sample(mode) | (first && s.asked.is_some())
                    });
                }
                Write::Answer(bytes) => self.pty.write_all(&bytes).await?,
                Write::Detach(receipts) => {
                    let _ = receipts.send(Receipt::Detach).await;
                }
                _ => {}
            }
        }
        Ok(())
    }

    // a program can hide the next line without drawing anything after that
    async fn output(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        for pause in [3, 30, 300] {
            if let Ok(count) = timeout(Duration::from_millis(pause), self.pty.read(buf)).await {
                return count;
            }
            let mode = self.pty.mode().ok();
            if mode.is_some_and(|m| m.canonical && !m.echo) {
                self.state.send_if_modified(|s| s.model.sample(mode));
            }
        }
        self.pty.read(buf).await
    }

    async fn read(&self) -> Result<()> {
        let mut buf = vec![0; 32 * 1024];
        let mut burst = 0;
        loop {
            let count = self.output(&mut buf).await?;
            if count == 0 {
                return Ok(());
            }
            let mode = self.pty.mode().ok();
            let foreground = mode.is_some_and(|m| !m.canonical && !m.echo)
                && self
                    .shell
                    .as_ref()
                    .is_some_and(|s| s.known_editor() && s.foreground(&self.pty));
            self.state.send_modify(|s| {
                let answers = s.model.process(&buf[..count], mode, foreground, s.written);
                s.asked = None;
                if !answers.is_empty() {
                    let _ = self.input.try_send(Write::Answer(answers));
                }
                s.activity = Instant::now();
            });
            burst += count;
            if burst >= 32 * 1024 {
                // a permanently readable PTY must still yield to input and resize
                tokio::task::yield_now().await;
                burst = 0;
            }
        }
    }

    async fn idle(&self, limit: Duration) {
        loop {
            let until = self.state.borrow().activity + limit;
            sleep_until(until).await;
            let expired = {
                let s = self.state.borrow();
                s.viewers.is_empty() && s.activity.elapsed() >= limit
            };
            // an interactive shell with another foreground group is still busy
            if expired
                && self
                    .shell
                    .as_ref()
                    .is_some_and(|s| s.foreground(&self.pty) && !s.has_jobs())
            {
                return;
            }
            sleep(limit.min(Duration::from_secs(30))).await;
        }
    }

    async fn drive(
        &self,
        child: &mut Child,
        input: mpsc::Receiver<Write>,
        limit: Duration,
    ) -> Result<()> {
        let read = self.read();
        tokio::pin!(read);
        let status = tokio::select! {
            result = child.wait() => {
                let _ = timeout(Duration::from_millis(100), &mut read).await;
                result?
            }
            result = &mut read => {
                result?;
                child.wait().await?
            }
            result = self.write(input) => {
                if let Err(e) = result && child.try_wait()?.is_none() { return Err(e); }
                child.wait().await?
            }
            _ = self.idle(limit) => return Ok(()),
        };
        let code = status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
        self.state.send_modify(|s| s.exit = Some(code));
        // a program can finish between creating its PTY and attaching its first view
        let mut state = self.state.subscribe();
        let _ = timeout(Duration::from_secs(10), async {
            if !state.borrow().attached {
                let _ = state.wait_for(|s| s.attached).await;
            }
            let _ = state.wait_for(|s| s.viewers.is_empty()).await;
        })
        .await;
        Ok(())
    }
}

const LETTER_GAP: Duration = Duration::from_millis(10);

// long enough for a quick command to finish
const BETWEEN_PROMPTS: Duration = Duration::from_millis(50);

// a program this quiet after a key is probably not going to draw it
const SILENCE: Duration = Duration::from_millis(400);

// about fifty pictures a second, as timers round up. answers to keys don't wait
const FASTEST: Duration = Duration::from_millis(19);

// a program that never finishes its picture is shown as it is
const MAX_DRAW: Duration = Duration::from_millis(100);

// a quick command ends sooner than this. its prompt can share an update with
// the bare new line before it
const QUICK: Duration = Duration::from_millis(20);

// a new program usually draws something by then
const FIRST: Duration = Duration::from_millis(50);

enum Receipt {
    Detach,
    // it measures a round trip when it came by itself, right after that picture
    Frame { screen: u64, alone: bool },
    Ping,
}

// five updates in two round trips
fn pace(rtt: Duration) -> Duration {
    (rtt * 2 / 5).clamp(FASTEST, Duration::from_millis(120))
}

struct InFlight {
    serial: u64,
    at: Instant,
    bytes: usize,
}

async fn updates(
    token: Id,
    mut state: watch::Receiver<State>,
    mut receipts: mpsc::Receiver<Receipt>,
    writer: &mut (impl AsyncWrite + Unpin),
    rtt: Option<Duration>,
) -> Result<()> {
    let refresh = rtt.is_some();
    let mut previous: Option<(Grid, Meta)> = None;
    let mut serial = 0;
    let mut window = VecDeque::<InFlight>::new();
    let mut outstanding = 0;
    let mut dirty = true;
    let mut changed = Instant::now();
    let mut next = changed;
    let mut spacing = rtt.map_or(Duration::from_millis(3), pace);
    let mut measured = refresh;
    // the update that brought the newest shell prompt
    let mut prompt = 0;
    let mut next_probe = next;
    // a key arrived without the receipt for an update that should have come first
    let mut behind = false;
    let mut sample = 0;
    let mut sampled = false;
    let mut told = 0;
    loop {
        // hold only one pending paint. read the model when there is room to send it
        let (priority, typing, hold) = match &previous {
            Some((_, m)) if dirty => {
                let s = state.borrow();
                let control = s.controls(&token);
                let wait = s.waiting;
                // letters typed before that prompt appeared are drawn with it
                let drawn = wait.draws && wait.screen < prompt;
                // the bare new line after enter must not make the prompt wait
                let ready = s.model.prompt().is_some_and(|p| p > m.prompts);
                let asked = wait.key > m.input || (wait.letter > m.input && !drawn);
                // what was on the screen before the key can take its turn
                let answered = asked && s.model.input() > m.input;
                // a password prompt has to stop letters from being drawn
                let (raw, secret) = s.model.reading();
                let turned = (raw, secret) != (m.raw, m.secret);
                let priority = s.exit.is_some() || (control && (ready || answered || turned));
                let hold = if s.exit.is_some() {
                    Duration::ZERO
                } else if s.model.drawing() {
                    MAX_DRAW
                } else if control && wait.enter > m.input && !ready && !secret {
                    QUICK.min(spacing / 2)
                } else if control && !priority && wait.together > s.model.input() {
                    // the rest of these letters is about to be drawn as well
                    MAX_DRAW
                } else {
                    Duration::ZERO
                };
                (priority, control && s.written > m.input, hold)
            }
            None if {
                let s = state.borrow();
                s.exit.is_none() && s.model.blank()
            } =>
            {
                (false, false, FIRST)
            }
            _ => (false, false, Duration::ZERO),
        };
        let writable = (window.len() < 8 && outstanding < 8192)
            || (priority && window.len() < MAX_FRAMES && outstanding < 16384);
        // on a slow link, wait a moment for the rest of the program's answer.
        // the viewer already sees its own letters, so those can share an update
        let settle = if spacing > FASTEST {
            hold.max(Duration::from_millis(spacing.as_millis() as u64 / 16))
        } else {
            hold
        };
        let due = if priority {
            changed
        } else if typing {
            next + spacing / 4
        } else {
            next
        }
        .max(changed + settle);
        let silent = {
            let s = state.borrow();
            s.asked
                .filter(|(seq, _)| *seq > told && !dirty && s.waiting.draws && s.controls(&token))
                .map(|(seq, at)| (seq, at + SILENCE))
        };
        // a viewer with a full window sends a receipt at once, and otherwise
        // with its next key
        let deadline = window
            .back()
            .filter(|_| !writable)
            .map(|f| f.at + Duration::from_secs(15));
        let probe = window
            .front()
            .filter(|_| refresh && dirty && (!writable || (priority && behind)))
            .map(|frame| next_probe.max(frame.at + (spacing * 8).max(Duration::from_millis(400))));
        tokio::select! {
            biased;
            receipt = receipts.recv() => match receipt.context("viewer closed")? {
                Receipt::Frame { screen, alone } => {
                    ensure!(screen <= serial, "unexpected terminal acknowledgement");
                    while window.front().is_some_and(|frame| frame.serial <= screen) {
                        let frame = window.pop_front().expect("pending frame");
                        outstanding -= frame.bytes;
                        if alone && frame.serial == screen {
                            // a lost packet makes one receipt late, and says
                            // little about the link
                            let most = if measured { spacing * 5 / 4 } else { Duration::MAX };
                            spacing = pace(frame.at.elapsed()).min(most);
                            measured = true;
                        }
                    }
                    behind = window.front().is_some_and(|f| f.at.elapsed() > spacing * 4);
                }
                // over QUIC the transport's own receipt is enough
                Receipt::Ping if refresh => {}
                Receipt::Ping => wire::send(writer, &Reply::Pong).await?,
                Receipt::Detach => {
                    let filtered = state.borrow().model.filtered();
                    return wire::send(writer, &Reply::Detached(filtered)).await;
                }
            },
            _ = sleep_until(deadline.unwrap_or(next)), if deadline.is_some() => bail!("viewer stalled"),
            _ = sleep_until(silent.map_or(next, |s| s.1)), if silent.is_some() => {
                told = silent.map_or(told, |s| s.0);
                wire::send(writer, &Reply::Silent(told)).await?;
            }
            _ = async {
                if let Some(at) = probe && at > Instant::now() {
                    sleep_until(at).await;
                }
            }, if probe.is_some() => {
                // keep the stream's base intact while the client waits for a gap
                let (grid, meta) = {
                    let s = state.borrow();
                    s.model.capture(s.controls(&token))
                };
                let screen = Update {
                    head: Head::pack(&meta, None, 0),
                    changes: Packed::encode(grid.delta(None))?,
                };
                let reply = if screen.size()? <= MAX_REFRESH {
                    sample += 1;
                    sampled = true;
                    Reply::Refresh { through: serial, sample, screen }
                } else {
                    Reply::Pong
                };
                wire::send(writer, &reply).await?;
                next_probe = Instant::now() + Duration::from_millis(180);
            }
            _ = async {
                if due > Instant::now() {
                    sleep_until(due).await;
                }
            }, if dirty && writable => {
                let (grid, meta, exit, asked, kept) = {
                    let s = state.borrow_and_update();
                    let (grid, meta) = s.model.capture(s.controls(&token));
                    let kept = previous.as_ref().map_or(0, |(g, m)| s.model.kept(g, m));
                    (grid, meta, s.exit, s.asked.is_some(), kept)
                };
                dirty = false;
                let sent = serial;
                let old = previous.as_ref().map(|(_, m)| m);
                let patch = grid.delta(previous.as_ref().map(|(g, _)| g));
                // even if the screen returned to its original state, a client
                // may have seen a different intermediate picture
                let update = if sampled || !patch.is_empty() || old != Some(&meta) {
                    Some(Update {
                        head: Head::pack(&meta, old, kept),
                        changes: Packed::encode(patch)?,
                    })
                } else {
                    None
                };
                if let Some(code) = exit {
                    let filtered = state.borrow().model.filtered();
                    wire::send(writer, &Reply::Exit { code, filtered, last: update }).await?;
                    // the client closes the connection once it has drained history
                    let _ = timeout(Duration::from_secs(10), async {
                        while receipts.recv().await.is_some() {}
                    }).await;
                    return Ok(());
                }
                if let Some(update) = update {
                    sampled = false;
                    let bytes = update.size()? + 40;
                    serial += 1;
                    if meta.editor && old.is_some_and(|m| m.prompts < meta.prompts) {
                        prompt = serial;
                    }
                    let reply = if priority {
                        Reply::Answer(update)
                    } else {
                        Reply::Screen(update)
                    };
                    window.push_back(InFlight { serial, at: Instant::now(), bytes });
                    outstanding += bytes;
                    timeout(Duration::from_secs(10), wire::send(writer, &reply)).await??;
                    previous = Some((grid, meta));
                }
                // a key by itself must not hold back its own answer
                if serial > sent || !asked {
                    next = Instant::now() + spacing;
                }
            }
            result = state.changed(), if !dirty || !priority || hold > Duration::ZERO => {
                result?;
                if !dirty {
                    changed = Instant::now();
                }
                dirty = true;
            }
        }
    }
}
