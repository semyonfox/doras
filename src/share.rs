use std::{
    env, fs,
    io::{ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::signature::KeyPair;
use nix::unistd::Uid;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::Command,
    task::JoinSet,
    time::{Instant, sleep_until, timeout, timeout_at},
};

use crate::{
    auth,
    config::{self, Profile},
    net::{self, DispatchError, Link},
    wire::{self, MAX_LOGIN, MAX_PARALLEL, Stream},
};

const IDLE: Duration = Duration::from_secs(180);
const LIFETIME: Duration = Duration::from_secs(3600);

#[derive(Serialize, Deserialize)]
enum Action {
    Open(wire::Request),
    Info,
    Close,
}

#[derive(Serialize, Deserialize)]
pub struct Info {
    pub label: String,
    pub transport: String,
    pub peer: String,
    pub pid: u32,
}

impl Info {
    fn new(profile: &Profile, link: &Link) -> Self {
        Self {
            label: profile.label(),
            transport: link.name().into(),
            peer: link.peer.to_string(),
            pid: std::process::id(),
        }
    }
}

pub struct Channel {
    pub stream: Stream,
    pub info: Info,
    pub reused: bool,
    pub direct: Option<net::Client>,
}

fn location(profile: &Profile) -> Result<PathBuf> {
    let identity = if profile.tailscale {
        "tailscale".into()
    } else {
        config::fingerprint(
            auth::device(profile.identity.as_deref())?
                .public_key()
                .as_ref(),
        )
    };
    let id = config::fingerprint(&postcard::to_stdvec(&(
        wire::ALPN,
        env!("CARGO_PKG_VERSION"),
        profile,
        identity,
    ))?);
    Ok(config::runtime()?.join(format!("{id}.sock")))
}

fn same_user(stream: &UnixStream) -> Result<()> {
    ensure!(
        stream.peer_cred()?.uid() == Uid::current().as_raw(),
        "different local socket owner"
    );
    Ok(())
}

async fn socket(path: &Path) -> Result<Option<UnixStream>> {
    match UnixStream::connect(path).await {
        Ok(stream) => {
            same_user(&stream)?;
            Ok(Some(stream))
        }
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

async fn start(profile: &Profile, limit: Duration, path: &Path) -> Result<(UnixStream, bool)> {
    // serialize cold starts only. normal commands go straight to the socket
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .write(true)
        .open(path.with_extension("lock"))?;
    // a caller that times out must not wait for a blocked lock at runtime shutdown
    let (send, locked) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = send.send(lock.lock().map(|()| lock));
    })?;
    let _guard = locked.await??;
    if let Some(stream) = socket(path).await? {
        return Ok((stream, true));
    }
    if path.try_exists()? {
        fs::remove_file(path)?;
    }
    let mut child = Command::new(config::SELF)
        .arg("__share")
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .context("missing connection setup pipe")?;
    input
        .write_all(&serde_json::to_vec(&(profile, limit))?)
        .await?;
    drop(input);
    let mut line = String::new();
    let reader = child
        .stdout
        .take()
        .context("missing connection result pipe")?;
    let bytes = BufReader::new(reader).read_line(&mut line).await?;
    ensure!(bytes != 0, "connection helper stopped unexpectedly");
    let started: Result<(), String> = serde_json::from_str(&line)?;
    started.map_err(anyhow::Error::msg)?;
    Ok((
        socket(path)
            .await?
            .context("connection closed before use")?,
        false,
    ))
}

pub async fn channel(
    profile: &Profile,
    limit: Duration,
    share: bool,
    request: wire::Request,
) -> Result<Channel> {
    let deadline = Instant::now() + limit + Duration::from_secs(1);
    if !share || env::var_os("XDG_RUNTIME_DIR").is_none() {
        let link = net::connect(profile, net::Purpose::Request, limit).await?;
        let info = Info::new(profile, &link.link);
        let stream = timeout_at(deadline, link.request(&request))
            .await
            .map_err(DispatchError::unconfirmed)??;
        return Ok(Channel {
            stream,
            info,
            reused: false,
            direct: Some(link),
        });
    }
    let path = location(profile)?;
    let (mut stream, reused) = timeout_at(deadline, async {
        match socket(&path).await? {
            Some(stream) => Ok((stream, true)),
            None => start(profile, limit, &path).await,
        }
    })
    .await
    .context("timed out opening connection")??;
    let info = timeout_at(deadline, async {
        wire::send(&mut stream, &Action::Open(request))
            .await
            .map_err(DispatchError::unconfirmed)?;
        wire::receive::<Result<Info, DispatchError>>(&mut stream, MAX_LOGIN)
            .await
            .map_err(DispatchError::unconfirmed)?
    })
    .await
    .map_err(DispatchError::unconfirmed)??;
    Ok(Channel {
        stream: Box::new(stream) as Stream,
        info,
        reused,
        direct: None,
    })
}

pub async fn retire(profile: &Profile, pid: u32) -> Result<()> {
    let Some(mut control) = socket(&location(profile)?).await? else {
        return Ok(());
    };
    // a concurrent caller may already have replaced this helper
    if control.peer_cred()?.pid() == Some(i32::try_from(pid)?) {
        wire::send(&mut control, &Action::Close).await?;
        wire::receive::<Info>(&mut control, MAX_LOGIN).await?;
    }
    Ok(())
}

pub async fn connections(close: bool) -> Result<()> {
    if env::var_os("XDG_RUNTIME_DIR").is_none() {
        return Ok(());
    }
    for entry in fs::read_dir(config::runtime()?)? {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "sock") {
            continue;
        }
        let Some(mut stream) = socket(&path).await? else {
            continue;
        };
        wire::send(
            &mut stream,
            &if close { Action::Close } else { Action::Info },
        )
        .await?;
        let info: Info = timeout(
            Duration::from_secs(2),
            wire::receive(&mut stream, MAX_LOGIN),
        )
        .await??;
        println!(
            "{} {} {} pid={}{}",
            info.label,
            info.transport,
            info.peer,
            info.pid,
            if close { " closing" } else { "" }
        );
    }
    Ok(())
}

async fn setup() -> Result<(Profile, Duration, net::Client, UnixListener, PathBuf)> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .take(16384)
        .read_to_end(&mut bytes)?;
    let (profile, limit): (Profile, Duration) = serde_json::from_slice(&bytes)?;
    let path = location(&profile)?;
    let link = net::connect(&profile, net::Purpose::Request, limit).await?;
    let listener = UnixListener::bind(&path)?;
    Ok((profile, limit, link, listener, path))
}

pub async fn serve() -> Result<()> {
    let setup = setup().await;
    let message = setup.as_ref().map(|_| ()).map_err(|e| format!("{e:#}"));
    writeln!(std::io::stdout(), "{}", serde_json::to_string(&message)?)?;
    let (profile, limit, link, listener, path) = setup?;
    let mut info = Arc::new(Info::new(&profile, &link.link));
    let mut link = Arc::new(link);
    let mut active = JoinSet::new();
    let mut idle = Instant::now() + IDLE;
    let expires = Instant::now() + LIFETIME;
    let mut closing = None;
    loop {
        tokio::select! {
            _ = link.link.disconnected() => break,
            _ = sleep_until(expires) => break,
            _ = sleep_until(idle), if active.is_empty() => break,
            Some(result) = active.join_next(), if !active.is_empty() => {
                if let Ok(Ok(Some(socket))) = result { closing = Some(socket); break; }
                idle = Instant::now() + IDLE;
            }
            result = listener.accept(), if active.len() < MAX_PARALLEL => {
                let (mut local, _) = result?;
                if same_user(&local).is_err() {
                    continue;
                }
                if link.link.closed() {
                    // the machine has slept, and this command hasn't been sent
                    match net::connect(&profile, net::Purpose::Request, limit).await {
                        Ok(new) => {
                            info = Arc::new(Info::new(&profile, &new.link));
                            link = Arc::new(new);
                        }
                        Err(e) => {
                            let e = DispatchError::Unreachable(format!("{e:#}"));
                            let _ = wire::send(&mut local, &Err::<Info, _>(e)).await;
                            break;
                        }
                    }
                }
                active.spawn(relay(local, Arc::clone(&link), Arc::clone(&info)));
            }
        }
    }
    // unlink first so the next caller cannot find a dead listener
    fs::remove_file(path)?;
    drop(listener);
    if let Some(mut stream) = closing {
        let _ = wire::send(&mut stream, info.as_ref()).await;
    }
    while active.join_next().await.is_some() {}
    Ok(())
}

async fn relay(
    mut local: UnixStream,
    link: Arc<net::Client>,
    info: Arc<Info>,
) -> Result<Option<UnixStream>> {
    let action: Action = timeout(
        Duration::from_secs(5),
        wire::receive(&mut local, wire::MAX_REQUEST),
    )
    .await??;
    let request = match action {
        Action::Close => return Ok(Some(local)),
        Action::Info => {
            wire::send(&mut local, info.as_ref()).await?;
            return Ok(None);
        }
        Action::Open(request) => request,
    };
    let stream = link.request(&request).await;
    let response = stream.as_ref().map(|_| info.as_ref());
    wire::send(&mut local, &response).await?;
    let network = stream?;
    let (mut local_in, mut local_out) = local.split();
    let (mut net_in, mut net_out) = io::split(network);
    // a local EOF cancels the command. a peer that stops accepting stdin
    // might still have output in flight, so keep reading on a write error
    let input = async {
        let copied = io::copy(&mut local_in, &mut net_out).await;
        let _ = net_out.shutdown().await;
        copied
    };
    tokio::select! {
        Ok(_) = input => return Ok(None),
        result = io::copy(&mut net_in, &mut local_out) => { result?; local_out.shutdown().await?; }
    }
    link.finish(net_in.unsplit(net_out));
    Ok(None)
}
