use std::{
    future::poll_fn,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::{
    FutureExt, StreamExt,
    future::{BoxFuture, Shared},
    stream::FuturesUnordered,
};
use quinn::{
    AckFrequencyConfig, Endpoint, EndpointConfig, TokioRuntime, TransportConfig,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use quinn_proto::RandomConnectionIdGenerator;
use tokio::{
    io::{self, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::{mpsc, oneshot},
};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use tokio_util::{
    compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt},
    task::AbortOnDropHandle,
};

use crate::{
    auth,
    config::{Profile, Server, Transport},
    tls,
    wire::{self, ALPN, MAX_LOGIN, MAX_PARALLEL, Release, Stream, Welcome},
};

const SERVER_NAME: &str = "doras";
const LINK_TIMEOUT: Duration = Duration::from_secs(30);
// a standby is only needed where UDP is lost or blocked. most hosts have
// answered over QUIC by then
const HEAD_START: Duration = Duration::from_millis(200);

enum Channel {
    Quic(quinn::Connection),
    Tcp {
        incoming: mpsc::Receiver<Stream>,
        open: mpsc::Sender<oneshot::Sender<Stream>>,
        driver: AbortOnDropHandle<()>,
    },
}

// how long this machine has slept since it started. other clocks stop meanwhile
fn slept() -> Duration {
    let read = |clock| nix::time::clock_gettime(clock).map_or(Duration::ZERO, Duration::from);
    let running = read(nix::time::ClockId::CLOCK_MONOTONIC);
    read(nix::time::ClockId::CLOCK_BOOTTIME).saturating_sub(running)
}

pub struct Link {
    slept: Duration,
    channel: Channel,
    pub binding: [u8; 32],
    pub peer: SocketAddr,
}

impl Drop for Link {
    fn drop(&mut self) {
        // other handles would keep it open until the peer gives up
        if let Channel::Quic(c) = &self.channel {
            c.close(0u32.into(), b"");
        }
    }
}

impl Link {
    pub fn quic(conn: quinn::Connection) -> Result<Self> {
        let mut binding = [0; 32];
        conn.export_keying_material(&mut binding, tls::EXPORTER, b"")
            .map_err(|_| anyhow::anyhow!("could not bind login to QUIC"))?;
        Ok(Self {
            slept: slept(),
            peer: conn.remote_address(),
            binding,
            channel: Channel::Quic(conn),
        })
    }

    fn tcp(tls: TlsStream<TcpStream>, mode: yamux::Mode) -> Result<Self> {
        let (socket, state) = tls.get_ref();
        ensure!(state.alpn_protocol() == Some(ALPN), "wrong doras protocol");
        let peer = socket.peer_addr()?;
        let binding = match &tls {
            TlsStream::Server(s) => {
                s.get_ref()
                    .1
                    .export_keying_material([0; 32], tls::EXPORTER, Some(b""))?
            }
            TlsStream::Client(c) => {
                c.get_ref()
                    .1
                    .export_keying_material([0; 32], tls::EXPORTER, Some(b""))?
            }
        };
        let mut conf = yamux::Config::default();
        conf.set_max_num_streams(MAX_PARALLEL + 1)
            .set_max_connection_receive_window(Some(16 * 1024 * 1024));
        // yamux writes a header and its data one after the other. they would leave
        // as two packets
        let whole = io::BufWriter::with_capacity(16 * 1024, tls);
        let mut mux = yamux::Connection::new(whole.compat(), conf, mode);
        let (accept, incoming) = mpsc::channel(MAX_PARALLEL);
        let (open, mut requests) = mpsc::channel::<oneshot::Sender<Stream>>(MAX_PARALLEL);
        let driver = tokio::spawn(async move {
            let mut opening = None;
            // drive reads even while an outbound stream is waiting for capacity
            poll_fn(move |cx| {
                loop {
                    match mux.poll_next_inbound(cx) {
                        Poll::Ready(Some(Ok(stream))) => {
                            if mode != yamux::Mode::Server
                                || accept
                                    .try_send(Box::new(stream.compat()) as Stream)
                                    .is_err()
                            {
                                return Poll::Ready(());
                            }
                            continue;
                        }
                        Poll::Ready(_) => return Poll::Ready(()),
                        Poll::Pending => {}
                    }
                    if opening.is_none() {
                        match requests.poll_recv(cx) {
                            Poll::Ready(Some(reply)) => opening = Some(reply),
                            Poll::Ready(None) => return Poll::Ready(()),
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                    match mux.poll_new_outbound(cx) {
                        Poll::Ready(Ok(stream)) => {
                            if let Some(reply) = opening.take() {
                                let _ = reply.send(Box::new(stream.compat()));
                            }
                        }
                        Poll::Ready(Err(_)) => return Poll::Ready(()),
                        Poll::Pending => return Poll::Pending,
                    }
                }
            })
            .await
        });
        Ok(Self {
            slept: slept(),
            peer,
            binding,
            channel: Channel::Tcp {
                incoming,
                open,
                driver: AbortOnDropHandle::new(driver),
            },
        })
    }

    pub fn is_tcp(&self) -> bool {
        matches!(self.channel, Channel::Tcp { .. })
    }

    pub fn name(&self) -> &'static str {
        if self.is_tcp() { "tcp" } else { "quic" }
    }

    pub fn datagrams(&self) -> Option<quinn::Connection> {
        match &self.channel {
            Channel::Quic(c) if c.max_datagram_size().is_some() => Some(c.clone()),
            _ => None,
        }
    }

    /// The network's round trip, where the transport measures it.
    pub fn rtt(&self) -> Option<Duration> {
        match &self.channel {
            Channel::Quic(c) => Some(c.rtt()),
            Channel::Tcp { .. } => None,
        }
    }

    /// Counts packets from the peer, when the transport confirms ours by itself.
    pub fn heard(&self) -> u64 {
        match &self.channel {
            Channel::Quic(c) => c.stats().udp_rx.datagrams,
            Channel::Tcp { .. } => 0,
        }
    }

    /// Also when this machine slept for so long that the peer has given up.
    pub fn closed(&self) -> bool {
        if slept() > self.slept + LINK_TIMEOUT {
            return true;
        }
        match &self.channel {
            Channel::Quic(c) => c.close_reason().is_some(),
            Channel::Tcp { driver, .. } => driver.is_finished(),
        }
    }

    pub async fn disconnected(&self) {
        match &self.channel {
            Channel::Quic(c) => {
                c.closed().await;
            }
            Channel::Tcp { open, .. } => open.closed().await,
        }
    }

    pub async fn open(&self) -> Result<Stream> {
        match &self.channel {
            Channel::Quic(c) => {
                let (send, recv) = c.open_bi().await?;
                Ok(Box::new(io::join(recv, send)))
            }
            Channel::Tcp { open, .. } => {
                let (reply, stream) = oneshot::channel();
                open.send(reply)
                    .await
                    .map_err(|_| anyhow::anyhow!("TCP connection closed"))?;
                stream.await.context("TCP connection closed")
            }
        }
    }

    pub async fn accept(&mut self) -> Result<Stream> {
        match &mut self.channel {
            Channel::Quic(c) => {
                let (send, recv) = c.accept_bi().await?;
                Ok(Box::new(io::join(recv, send)))
            }
            Channel::Tcp { incoming, .. } => incoming.recv().await.context("TCP connection closed"),
        }
    }
}

// a UDP connect asks the kernel which local address it would choose. It
// doesn't send anything and works for a TCP-only destination too.
fn source_address(peer: SocketAddr) -> std::io::Result<IpAddr> {
    let local = if peer.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    };
    let socket = std::net::UdpSocket::bind((local, 0))?;
    socket.connect(peer)?;
    Ok(socket.local_addr()?.ip())
}

pub async fn source_changed(peer: SocketAddr) {
    // a restricted process may not be able to subscribe. the terminal
    // heartbeat still detects a failed path in that case
    if wait_for_address(peer).await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn wait_for_address(peer: SocketAddr) -> Result<()> {
    use nix::sys::socket::{
        self, AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType,
    };
    use std::os::fd::AsRawFd;

    let fd = socket::socket(
        AddressFamily::Netlink,
        SockType::Datagram,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        SockProtocol::NetlinkRoute,
    )?;
    let group = if peer.is_ipv4() {
        nix::libc::RTMGRP_IPV4_IFADDR | nix::libc::RTMGRP_IPV4_ROUTE
    } else {
        nix::libc::RTMGRP_IPV6_IFADDR | nix::libc::RTMGRP_IPV6_ROUTE
    };
    socket::bind(fd.as_raw_fd(), &NetlinkAddr::new(0, group.try_into()?))?;
    // the registration owns this descriptor until the view closes
    #[allow(deprecated)]
    let notifications = tokio::io::unix::AsyncFd::new(fd)?;
    let original = source_address(peer).ok();
    loop {
        let mut ready = notifications.readable().await?;
        if let Ok(result) = ready.try_io(|fd| {
            socket::recv(fd.as_raw_fd(), &mut [0u8], MsgFlags::MSG_TRUNC)
                .map_err(std::io::Error::from)
        }) {
            result?;
            if source_address(peer).ok() != original {
                return Ok(());
            }
        }
    }
}

fn quic_options(keep_alive: Option<Duration>) -> Result<Arc<TransportConfig>> {
    // let a receipt wait for data going the same way. just longer than the
    // terminal holds back an update or its own receipt
    let mut receipts = AckFrequencyConfig::default();
    receipts
        .ack_eliciting_threshold(4u32.into())
        .max_ack_delay(Some(Duration::from_millis(160)));
    let mut transport = TransportConfig::default();
    transport
        .ack_frequency_config(Some(receipts))
        .max_concurrent_uni_streams(0u32.into())
        .max_concurrent_bidi_streams(u32::try_from(MAX_PARALLEL + 1)?.into())
        .max_idle_timeout(Some(LINK_TIMEOUT.try_into()?))
        .keep_alive_interval(keep_alive)
        // short commands should not trigger a train of path MTU probes
        .mtu_discovery_config(None)
        .datagram_receive_buffer_size(Some(8192))
        .datagram_send_buffer_size(2048)
        .stream_receive_window((1024 * 1024u32).into())
        .receive_window((8 * 1024 * 1024u32).into())
        .send_window(8 * 1024 * 1024);
    Ok(Arc::new(transport))
}

fn endpoint(addr: SocketAddr, server: Option<quinn::ServerConfig>) -> Result<Endpoint> {
    let mut config = EndpointConfig::default();
    // every packet would carry the receiver's ID. addresses are enough to tell
    // connections apart, because one that moves logs in again
    config.cid_generator(|| Box::new(RandomConnectionIdGenerator::new(0)));
    let socket = std::net::UdpSocket::bind(addr)?;
    let options = socket.try_clone()?;
    let endpoint = Endpoint::new(config, server, socket, Arc::new(TokioRuntime))?;
    // quinn asks for congestion marks, and then every receipt has to count them.
    // lost packets already tell it to slow down
    let options = socket2::SockRef::from(&options);
    options.set_recv_tos_v4(false)?;
    if addr.is_ipv6() {
        options.set_recv_tclass_v6(false)?;
    }
    Ok(endpoint)
}

pub struct Listeners {
    pub quic: Endpoint,
    pub tcp: TcpListener,
    pub acceptor: TlsAcceptor,
}

pub fn listen(server: &Server, tls: rustls::ServerConfig) -> Result<Listeners> {
    let addr = server.listen;
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    if server.tailscale_user.is_some() {
        socket
            .bind_device(Some(b"tailscale0"))
            .context("bind Tailscale listener to tailscale0")?;
    }
    socket.bind(addr)?;
    let tcp = socket.listen(128)?;
    let mut cfg =
        quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls.clone())?));
    // a client keeps its own connection open
    cfg.transport_config(quic_options(None)?);
    cfg.migration(false);
    let quic = endpoint(addr, Some(cfg))?;
    Ok(Listeners {
        quic,
        tcp,
        acceptor: TlsAcceptor::from(Arc::new(tls)),
    })
}

pub async fn accept_tcp(socket: TcpStream, acceptor: TlsAcceptor) -> Result<Link> {
    tcp_options(&socket)?;
    Link::tcp(acceptor.accept(socket).await?.into(), yamux::Mode::Server)
}

fn tcp_options(socket: &TcpStream) -> Result<()> {
    socket.set_nodelay(true)?;
    let sock = socket2::SockRef::from(socket);
    sock.set_tcp_keepalive(
        &socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(20))
            .with_interval(Duration::from_secs(2))
            .with_retries(4),
    )?;
    sock.set_tcp_user_timeout(Some(LINK_TIMEOUT))?;
    Ok(())
}

async fn dial_quic(addr: SocketAddr, tls: &rustls::ClientConfig, terminal: bool) -> Result<Link> {
    let local = if addr.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    };
    let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls.clone())?));
    // a terminal checks its connection by itself
    let keep_alive = (!terminal).then_some(Duration::from_secs(20));
    cfg.transport_config(quic_options(keep_alive)?);
    let ep = endpoint((local, 0).into(), None)?;
    Link::quic(ep.connect_with(cfg, addr, SERVER_NAME)?.await?)
}

async fn dial_tcp(
    addr: SocketAddr,
    tls: &rustls::ClientConfig,
    standby: bool,
    terminal: bool,
) -> Result<Link> {
    if standby {
        tokio::time::sleep(HEAD_START).await;
    }
    let began = tokio::time::Instant::now();
    let socket = TcpStream::connect(addr).await?;
    // a reset costs one packet when QUIC wins, and a close costs three
    socket2::SockRef::from(&socket).set_linger(Some(Duration::ZERO))?;
    let grace = began
        .elapsed()
        .clamp(Duration::from_millis(12), Duration::from_millis(300));
    let handshake = async {
        tcp_options(&socket)?;
        let tls = TlsConnector::from(Arc::new(tls.clone()))
            .connect(SERVER_NAME.try_into()?, socket)
            .await?;
        socket2::SockRef::from(tls.get_ref().0).set_linger(None)?;
        Link::tcp(tls.into(), yamux::Mode::Client)
    };
    if !standby {
        return handshake.await;
    }
    // race the SYN immediately, but avoid two large TLS handshakes
    tokio::time::sleep(grace).await;
    if !terminal {
        return handshake.await;
    }
    // a lost first flight would otherwise put the whole terminal on TCP.
    // give one fresh QUIC handshake a short lead. neither has a login yet
    tokio::select! {
        biased;
        Ok(link) = dial_quic(addr, tls, terminal) => Ok(link),
        result = async {
            tokio::time::sleep(grace / 4).await;
            handshake.await
        } => result,
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum DispatchError {
    // the request was never sent, because no doras answered there
    Unreachable(String),
    // it was never sent for another reason
    Unsent(String),
    Refused(String),
    Unconfirmed(String),
}

impl DispatchError {
    pub fn unconfirmed(e: impl std::fmt::Display) -> Self {
        Self::Unconfirmed(e.to_string())
    }

    pub fn unsent(e: &anyhow::Error) -> Self {
        e.downcast_ref()
            .cloned()
            .unwrap_or_else(|| Self::Unsent(format!("{e:#}")))
    }
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(message)
            | Self::Unsent(message)
            | Self::Refused(message)
            | Self::Unconfirmed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for DispatchError {}

pub struct Client {
    pub link: Link,
    // the host is done with these. closing them can wait for the next request
    // and share its packet
    finished: Mutex<Vec<Stream>>,
    ready: Shared<BoxFuture<'static, Result<Release, DispatchError>>>,
}

impl Client {
    pub async fn confirm(&self) -> Result<Release, DispatchError> {
        self.ready.clone().await
    }

    pub async fn request(&self, request: &wire::Request) -> Result<Stream, DispatchError> {
        // the pinned TLS handshake has finished. the host won't accept a
        // command until the login proof and account checks both succeed
        let send = async {
            if let Ok(mut finished) = self.finished.lock() {
                finished.clear();
            }
            let mut stream = self.link.open().await.map_err(DispatchError::unconfirmed)?;
            wire::send(&mut stream, request)
                .await
                .map_err(DispatchError::unconfirmed)?;
            Ok(stream)
        };
        let (_, stream) = tokio::try_join!(self.confirm(), send)?;
        Ok(stream)
    }

    pub fn finish(&self, stream: Stream) {
        if let Ok(mut finished) = self.finished.lock()
            && finished.len() < 4
        {
            finished.push(stream);
        }
    }
}

pub enum Purpose {
    Request,
    Terminal,
    Pair(Option<String>),
}

pub async fn connect(profile: &Profile, purpose: Purpose, limit: Duration) -> Result<Client> {
    profile.validate()?;
    let tls = tls::client(&profile.pin)?;
    let terminal = matches!(purpose, Purpose::Terminal);
    let standby = profile.transport == Transport::Auto && !profile.tailscale;
    let mut attempts = FuturesUnordered::new();
    for &addr in &profile.addresses {
        for tcp in [false, true] {
            if (tcp && profile.transport == Transport::Quic)
                || (!tcp && (profile.transport == Transport::Tcp || profile.tailscale))
            {
                continue;
            }
            let tls = &tls;
            attempts.push(async move {
                if tcp {
                    dial_tcp(addr, tls, standby, terminal).await
                } else {
                    dial_quic(addr, tls, terminal).await
                }
                .with_context(|| format!("{} {addr}", if tcp { "tcp" } else { "quic" }))
            });
        }
    }
    let deadline = tokio::time::Instant::now() + limit;
    let mut errors = Vec::new();
    let link = loop {
        match tokio::time::timeout_at(deadline, attempts.next()).await {
            Ok(Some(Ok(link))) => break link,
            Ok(Some(Err(e))) => errors.push(format!("{e:#}")),
            end => {
                if end.is_err() {
                    errors.push("connection timed out".into());
                }
                let errors = errors.join(", ");
                let label = profile.label();
                // TLS alert 120, as each library words it
                if errors.contains("error 120") || errors.contains("NoApplicationProtocol") {
                    return Err(DispatchError::Unreachable(format!(
                        "{label} runs a doras this one can't talk to. Update the older one, through SSH with doras install {label}"
                    ))
                    .into());
                }
                let message = format!(
                    "cannot reach {label} (trusted since {}): {errors}",
                    profile.first_seen
                );
                // something else answered in its place. that is no reason to
                // try another way in
                ensure!(!errors.contains(tls::CHANGED), message);
                return Err(DispatchError::Unreachable(message).into());
            }
        }
    };
    drop(attempts);
    // only the winning, pinned connection sees an identity or enrolment code
    let invite = match purpose {
        Purpose::Pair(code) => code,
        Purpose::Request | Purpose::Terminal => None,
    };
    let login = auth::login(profile, &link.binding, invite)?;
    let mut stream = tokio::time::timeout_at(deadline, async {
        let mut stream = link.open().await?;
        wire::send(&mut stream, &login).await?;
        stream.shutdown().await?;
        Ok::<_, anyhow::Error>(stream)
    })
    .await
    .context("timed out sending login")??;
    let label = profile.label();
    let ready = async move {
        let welcome: Welcome =
            tokio::time::timeout_at(deadline, wire::receive(&mut stream, MAX_LOGIN))
                .await
                .map_err(|_| DispatchError::unconfirmed("timed out during login"))?
                .map_err(|e| DispatchError::unconfirmed(format!("login channel closed: {e}")))?;
        wire::ended(&mut stream);
        match welcome {
            Welcome::Ready(release) => {
                release.check().map_err(DispatchError::unconfirmed)?;
                Ok(release)
            }
            Welcome::AccountUnavailable => Err(DispatchError::Refused(
                "host account or PAM session unavailable".into(),
            )),
            Welcome::Denied => Err(DispatchError::Refused(format!(
                "login refused for {label}, check the device, account or invitation"
            ))),
            Welcome::Busy => Err(DispatchError::Refused(
                "host is busy, no command was run".into(),
            )),
        }
    }
    .boxed()
    .shared();
    Ok(Client {
        link,
        finished: Mutex::default(),
        ready,
    })
}
