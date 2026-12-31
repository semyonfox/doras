use anyhow::{Result, ensure};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const ALPN: &[u8] = b"doras/2";
pub const CHUNK: usize = 32 * 1024;
pub const INPUT_WINDOW: usize = 16;
pub const INITIAL_OUTPUT: usize = 24 * 1024;
pub const MAX_OUTPUT: usize = 1024 * 1024;
pub const MAX_PARALLEL: usize = 32;
pub const MAX_LOGIN: usize = 4096;
pub const MAX_REQUEST: usize = 1024 * 1024;
pub type Id = [u8; 16];

pub trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {
    // let other streams on this connection send first, where that is possible
    fn background(&self) {}
}

impl Duplex for tokio::io::Join<quinn::RecvStream, quinn::SendStream> {
    fn background(&self) {
        let _ = self.writer().set_priority(-1);
    }
}

impl Duplex for tokio_util::compat::Compat<yamux::Stream> {}
impl Duplex for tokio::net::UnixStream {}
pub type Stream = Box<dyn Duplex>;

#[derive(Serialize, Deserialize)]
pub struct Login {
    pub user: String,
    pub proof: Proof,
}

#[derive(Serialize, Deserialize)]
pub enum Proof {
    Key {
        public: [u8; 32],
        signature: Vec<u8>,
        invite: Option<String>,
    },
    Tailscale,
}

/// Which doras a host runs. Login and commands keep their format between
/// releases, so that a newer client can always bring an older host up to date.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Release {
    pub version: String,
    pub terminal: u16,
    // fingerprint of the program itself
    pub build: String,
}

#[derive(Serialize, Deserialize)]
pub enum Welcome {
    Ready(Release),
    Denied,
    AccountUnavailable,
    Busy,
}

#[derive(Serialize, Deserialize)]
pub struct Run {
    pub id: Id,
    pub command: Command,
    pub cwd: Option<Vec<u8>>,
    pub stdin: bool,
}

#[derive(Serialize, Deserialize)]
pub enum Command {
    Exec(Vec<Vec<u8>>),
    Shell(Vec<u8>),
    Status,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Run(Run),
    Lookup(Id),
    // the version comes first, so a host can refuse what it can't read
    Terminal(u16, crate::terminal::Operation),
}

#[derive(Serialize, Deserialize)]
pub enum Input {
    Data(Vec<u8>),
    End,
    Cancel,
    OutputCredit(u32),
    // whoever read this stream has gone, like `head` after its last line. a host
    // that doesn't know this one cancels the command
    Closed { stderr: bool },
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Running,
    Exited { code: i32, signal: Option<i32> },
    Cancelled,
    Failed,
    Unknown,
}

#[derive(Serialize, Deserialize)]
pub enum Event {
    InputCredit,
    Started { scope: bool },
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Notice(String),
    Failed(String),
    Finished(Outcome),
}

// every length is checked before allocation, including on local sockets
pub async fn receive<T: DeserializeOwned>(
    io: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<T> {
    // seven bits at a time, lowest first
    let mut len = 0;
    for shift in [0, 7, 14] {
        let byte = io.read_u8().await?;
        len |= usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        ensure!(shift < 14, "invalid doras frame length");
    }
    ensure!(len > 0 && len <= limit, "invalid doras frame length");
    let mut buf = vec![0; len];
    io.read_exact(&mut buf).await?;
    let (value, rest) = postcard::take_from_bytes(&buf)?;
    ensure!(rest.is_empty(), "unexpected bytes after doras frame");
    Ok(value)
}

/// Whether these bytes hold the whole next frame, so that receiving it can't wait.
pub fn complete(buf: &[u8]) -> bool {
    let mut len = 0;
    for (i, byte) in buf.iter().take(3).enumerate() {
        len |= usize::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return buf.len() > i + len;
        }
    }
    false
}

pub async fn send<T: Serialize>(io: &mut (impl AsyncWrite + Unpin), value: &T) -> Result<()> {
    let mut buf = postcard::to_extend(value, vec![0; 3])?;
    let len = buf.len() - 3;
    ensure!(
        len > 0 && len <= MAX_REQUEST,
        "request too large (maximum 1 MiB)"
    );
    let size = 1 + usize::from(len > 0x7f) + usize::from(len > 0x3fff);
    for (i, byte) in buf[3 - size..3].iter_mut().enumerate() {
        let more = if i + 1 < size { 0x80 } else { 0 };
        *byte = u8::try_from(len >> (7 * i) & 0x7f)? | more;
    }
    io.write_all(&buf[3 - size..]).await?;
    io.flush().await?;
    Ok(())
}

/// Notice the end of a stream that has said everything. QUIC would otherwise
/// ask the peer to stop sending when it is dropped.
pub fn ended(io: &mut (impl AsyncRead + Unpin)) {
    let _ = io.read_u8().now_or_never();
}
