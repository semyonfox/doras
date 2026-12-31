use std::{
    collections::HashMap,
    env, fs,
    net::SocketAddr,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            fs::MetadataExt,
            net::{SocketAddr as LocalAddr, UnixDatagram},
            process::CommandExt,
        },
    },
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::watch,
    task::JoinSet,
    time::{sleep_until, timeout},
};

use crate::{
    auth::{self, Principal},
    config::{self, Server},
    net::{self, Link},
    rooms::Directory,
    session::{Lease, Task, Worker},
    terminal::{self, Operation, Reply},
    tls,
    wire::{
        self, CHUNK, Event, Id, MAX_LOGIN, MAX_PARALLEL, MAX_REQUEST, Outcome, Release, Request,
        Stream, Welcome,
    },
};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
const RECORD_TTL: Duration = Duration::from_secs(600);
const MAX_RECORDS: usize = 32768;

type History = HashMap<(String, Id), (Instant, Outcome)>;

struct Record<'a> {
    history: &'a Mutex<History>,
    key: (String, Id),
}

impl Record<'_> {
    fn finish(&self, outcome: Outcome) {
        if let Ok(mut history) = self.history.lock()
            && let Some(entry) = history.get_mut(&self.key)
            && entry.1 == Outcome::Running
        {
            *entry = (Instant::now(), outcome);
        }
    }
}

impl Drop for Record<'_> {
    fn drop(&mut self) {
        // the connection task can be aborted while waiting on either socket
        self.finish(Outcome::Unknown);
    }
}

/// The file this service was started from.
struct Installed {
    path: PathBuf,
    file: (u64, u64),
}

impl Installed {
    fn new() -> Result<Self> {
        let running = fs::metadata(config::SELF)?;
        Ok(Self {
            path: env::current_exe()?,
            file: (running.dev(), running.ino()),
        })
    }

    // an update renames a complete, checked program over the old one
    fn replacement(&self) -> Option<(u64, u64)> {
        let new = fs::metadata(&self.path).ok()?;
        let file = (new.dev(), new.ino());
        (new.is_file() && file != self.file).then_some(file)
    }
}

struct Host {
    config: Server,
    release: Release,
    pin: String,
    history: Mutex<History>,
    terminals: Directory,
    umask: u32,
}

impl Host {
    fn reserve(&self, user: &Principal, id: Id) -> Result<Record<'_>> {
        let mut history = self
            .history
            .lock()
            .map_err(|_| anyhow::anyhow!("history unavailable"))?;
        let key = (user.id(), id);
        if history.len() >= MAX_RECORDS {
            history.retain(|_, (t, o)| *o == Outcome::Running || t.elapsed() < RECORD_TTL);
        }
        ensure!(
            !history.contains_key(&key),
            "duplicate request, check its result instead"
        );
        ensure!(
            history.len() < MAX_RECORDS,
            "recent request history is full"
        );
        history.insert(key.clone(), (Instant::now(), Outcome::Running));
        Ok(Record {
            history: &self.history,
            key,
        })
    }

    fn lookup(&self, user: &Principal, id: Id) -> Outcome {
        self.history
            .lock()
            .ok()
            .and_then(|history| history.get(&(user.id(), id)).copied())
            .filter(|(at, outcome)| *outcome == Outcome::Running || at.elapsed() < RECORD_TTL)
            .map_or(Outcome::Unknown, |(_, outcome)| outcome)
    }
}

fn notify_started() -> Result<()> {
    if let Some(path) = env::var_os("NOTIFY_SOCKET") {
        let addr = match path.as_encoded_bytes().strip_prefix(b"@") {
            Some(name) => LocalAddr::from_abstract_name(name)?,
            None => LocalAddr::from_pathname(path)?,
        };
        UnixDatagram::unbound()?.send_to_addr(b"READY=1", &addr)?;
    }
    Ok(())
}

pub async fn serve(config: Server, invite: bool) -> Result<()> {
    config.validate()?;
    let mut installed = Installed::new()?;
    // keep the service's own files private and give sessions the account's mask
    let umask = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
    let (tls, pin) = tls::server(config::read_private(&config::config()?.join("host.pk8"))?)?;
    let listeners =
        net::listen(&config, tls).with_context(|| format!("listen on {}", config.listen))?;
    let host = Arc::new(Host {
        config,
        release: Release::current()?,
        pin,
        history: Mutex::new(HashMap::new()),
        umask: umask.bits(),
        terminals: Directory::default(),
    });
    notify_started()?;
    if invite {
        crate::install::print_invite(&host.config, &host.pin, false)?;
    }
    let mut connections = JoinSet::new();
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let (stop, _) = watch::channel(false);
    let (retire, _) = watch::channel(false);
    let mut look = tokio::time::interval(Duration::from_secs(5));
    loop {
        if let Some(file) = installed.replacement() {
            if connections.is_empty() {
                // same process and unit, so nothing outside notices. sockets
                // close on exec, and stay open if it fails
                nix::sys::stat::umask(umask);
                let error = std::process::Command::new(&installed.path)
                    .arg("serve")
                    .exec();
                nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
                eprintln!("doras: could not switch to the installed update: {error}");
                installed.file = file;
            }
            // an open terminal lives in this process, so wait for the last one
            retire.send_replace(host.terminals.is_empty() && installed.file != file);
        }
        tokio::select! {
            _ = look.tick() => {}
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(e) = result { eprintln!("doras: login worker ended: {e}"); }
            }
            Some(incoming) = listeners.quic.accept() => {
                if connections.len() >= 64 || !config::private(incoming.remote_address().ip()) {
                    incoming.refuse();
                    continue;
                }
                let host = Arc::clone(&host);
                let mut signals = (stop.subscribe(), retire.subscribe());
                connections.spawn(async move {
                    if let Ok(Ok(q)) = timeout(LOGIN_TIMEOUT, incoming).await
                        && let Ok(link) = Link::quic(q) {
                        let _ = connection(host, link, &mut signals).await;
                    }
                });
            }
            accepted = listeners.tcp.accept() => {
                let (socket, peer) = match accepted {
                    Ok(accepted) => accepted,
                    // a full descriptor table or a reset peer must not end live terminals
                    Err(e) => {
                        eprintln!("doras: could not accept a TCP connection: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                if connections.len() >= 64 || !config::private(peer.ip()) { continue; }
                let acceptor = listeners.acceptor.clone();
                let host = Arc::clone(&host);
                let mut signals = (stop.subscribe(), retire.subscribe());
                connections.spawn(async move {
                    if let Ok(Ok(link)) = timeout(LOGIN_TIMEOUT, net::accept_tcp(socket, acceptor)).await {
                        let _ = connection(host, link, &mut signals).await;
                    }
                });
            }
        }
    }
    stop.send_replace(true);
    host.terminals.shutdown();
    listeners.quic.close(0u32.into(), b"shutdown");
    let _ = timeout(Duration::from_secs(5), async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

async fn authenticate(host: &Host, link: &mut Link) -> Result<(Worker, Principal)> {
    let mut stream = link.accept().await?;
    let login = wire::receive(&mut stream, MAX_LOGIN).await?;
    wire::ended(&mut stream);
    let verified = auth::verify(
        &host.config,
        &host.pin,
        link.peer,
        link.is_tcp(),
        &link.binding,
        login,
    )
    .await;
    let (user, enrol) = match verified {
        Ok(identity) => identity,
        Err(e) => {
            eprintln!("doras: login refused: {e}");
            wire::send(&mut stream, &Welcome::Denied).await?;
            stream.shutdown().await?;
            bail!("login refused");
        }
    };
    let worker = match Worker::start(link.peer, host.config.listen, host.umask).await {
        Ok(worker) => worker,
        Err(e) => {
            eprintln!("doras: could not open account session: {e}");
            wire::send(&mut stream, &Welcome::AccountUnavailable).await?;
            stream.shutdown().await?;
            bail!("account unavailable");
        }
    };
    if enrol {
        user.enrol()?;
    }
    wire::send(&mut stream, &Welcome::Ready(host.release.clone())).await?;
    stream.shutdown().await?;
    Ok((worker, user))
}

async fn connection(
    host: Arc<Host>,
    mut link: Link,
    (stopped, retired): &mut (watch::Receiver<bool>, watch::Receiver<bool>),
) -> Result<()> {
    let (worker, user) = tokio::select! {
        _ = stopped.changed() => return Ok(()),
        result = timeout(LOGIN_TIMEOUT, authenticate(&host, &mut link)) => match result? {
            Ok(session) => session,
            Err(e) => {
                // let the peer read the refusal before closing the transport
                let _ = timeout(Duration::from_secs(2), link.disconnected()).await;
                return Err(e);
            }
        }
    };
    let mut jobs = JoinSet::new();
    let mut number = 0;
    let expires = tokio::time::Instant::now() + Duration::from_secs(3600);
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
            _ = sleep_until(expires), if jobs.is_empty() => break,
            // a client that stays logged in just to be quick can log in again
            _ = async {
                let _ = retired.wait_for(|retired| *retired).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }, if jobs.is_empty() => break,
            incoming = link.accept(), if jobs.len() < MAX_PARALLEL => {
                let Ok(mut network) = incoming else { break };
                let expired = tokio::time::Instant::now() >= expires;
                let (host, user, peer, lease) = (Arc::clone(&host), user.clone(), link.peer, worker.lease());
                let datagrams = link.datagrams();
                number += 1;
                jobs.spawn(async move {
                    if let Err(e) = request(&host, &user, peer, lease, &mut network, (datagrams, number), expired).await {
                        let _ = wire::send(&mut network, &Event::Failed(format!("{e}"))).await;
                    }
                    let _ = network.shutdown().await;
                    // the client closes its side along with its next request.
                    // dropping this earlier would ask for that in a packet
                    tokio::spawn(async move { network.read_u8().await });
                });
            }
        }
    }
    if *stopped.borrow() || link.closed() {
        jobs.abort_all();
    }
    while jobs.join_next().await.is_some() {}
    drop(link);
    worker.close().await;
    Ok(())
}

async fn request(
    host: &Host,
    user: &Principal,
    peer: SocketAddr,
    lease: Lease,
    network: &mut Stream,
    (datagrams, number): (Option<quinn::Connection>, u64),
    expired: bool,
) -> Result<()> {
    let req: Request = timeout(LOGIN_TIMEOUT, wire::receive(network, MAX_REQUEST)).await??;
    // a live view may still need scrollback after the new-command deadline
    if expired && !matches!(req, Request::Terminal(_, Operation::History { .. })) {
        if matches!(req, Request::Terminal(..)) {
            return wire::send(network, &Reply::Failed("login expired".into())).await;
        }
        bail!("login expired");
    }
    let allowed = async || {
        ensure!(user.allowed(&host.config)?, "device no longer authorised");
        if let Principal::Tailscale(owner) = user {
            timeout(Duration::from_secs(2), auth::whois(peer, owner)).await??;
        }
        Ok::<_, anyhow::Error>(())
    };
    if let Request::Terminal(version, operation) = req {
        if version != terminal::VERSION {
            let refusal = Reply::Failed("different terminal version".into());
            return wire::send(network, &refusal).await;
        }
        if let Err(e) = allowed().await {
            return wire::send(network, &Reply::Failed(e.to_string())).await;
        }
        let check = async {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if allowed().await.is_err() {
                    return;
                }
            }
        };
        let result = tokio::select! {
            () = check => Err(anyhow::anyhow!("terminal access withdrawn")),
            result = host.terminals.request(operation, lease, network, datagrams, number) => result,
        };
        if let Err(e) = result {
            let _ = wire::send(network, &Reply::Failed(e.to_string())).await;
        }
        return Ok(());
    }
    allowed().await?;
    let job = match req {
        Request::Lookup(id) => {
            return wire::send(network, &Event::Finished(host.lookup(user, id))).await;
        }
        Request::Run(job) => job,
        Request::Terminal(..) => unreachable!(),
    };
    let id = job.id;
    let mut local = UnixStream::connect(&lease.path)
        .await
        .context("session worker unavailable")?;
    let record = host.reserve(user, id)?;
    wire::send(&mut local, &Task::Run(job)).await?;
    let (mut client_in, mut client_out) = io::split(network);
    let (worker_out, mut worker_in) = local.split();
    let mut worker_out = io::BufReader::new(worker_out);
    let input = async {
        let _ = io::copy(&mut client_in, &mut worker_in).await;
        let _ = worker_in.shutdown().await;
    };
    let output = async {
        let mut held = Vec::new();
        loop {
            let event = wire::receive::<Event>(&mut worker_out, CHUNK + 4096).await?;
            let outcome = match event {
                Event::Finished(status) => Some(status),
                Event::Failed(_) => Some(Outcome::Failed),
                _ => None,
            };
            // a short command soon has more to say, and one packet can carry it all
            let wait = match &event {
                Event::Started { .. } => 20,
                Event::Stdout(bytes) | Event::Stderr(bytes) if bytes.len() < 1024 => 2,
                _ => 0,
            };
            held.push(event);
            if wait > 0
                && held.len() < 4
                && let Ok(more) = timeout(Duration::from_millis(wait), worker_out.fill_buf()).await
            {
                more?;
                continue;
            }
            if let Some(outcome) = outcome {
                record.finish(outcome);
            }
            for event in held.drain(..) {
                wire::send(&mut client_out, &event).await?;
            }
            if outcome.is_some() {
                return Ok(());
            }
        }
    };
    // only the worker knows whether it cancelled a job or it had already exited
    tokio::pin!(output);
    tokio::select! { () = input => output.await, result = &mut output => result }
}
