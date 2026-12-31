use std::{
    env, fs,
    io::{ErrorKind, Read, Write},
    net::{IpAddr, SocketAddr},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::digest;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use nix::unistd::{Uid, User};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

pub const PORT: u16 = 4822;
// still this build after an update has replaced the installed file
pub const SELF: &str = "/proc/self/exe";

pub fn account() -> Result<User> {
    let uid = Uid::current();
    ensure!(uid == Uid::effective(), "doras cannot be installed setuid");
    User::from_uid(uid)?.context("no local account for this uid")
}

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 255
            && !name.starts_with(['-', '.'])
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-:".contains(&c)),
        "invalid account or host name"
    );
    Ok(())
}

pub fn destination(s: &str) -> Result<(Option<&str>, &str)> {
    let (user, name) = match s.split_once('@') {
        Some((user, name)) => {
            validate_name(user)?;
            (Some(user), name)
        }
        None => (None, s),
    };
    validate_name(name)?;
    Ok((user, name))
}

pub fn is_tailnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => matches!(ip.octets(), [100, 64..=127, ..]),
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

pub fn private(ip: IpAddr) -> bool {
    ip.is_loopback()
        || is_tailnet(ip)
        || match ip {
            IpAddr::V4(ip) => ip.is_private(),
            IpAddr::V6(ip) => ip.is_unique_local(),
        }
}

pub fn fingerprint(data: &[u8]) -> String {
    B64.encode(digest::digest(&digest::SHA256, data))
}

pub fn encode(data: &[u8]) -> String {
    B64.encode(data)
}

pub fn decode<const N: usize>(text: &str) -> Result<[u8; N]> {
    let bytes = B64.decode(text).context("invalid base64url")?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected {N} bytes"))
}

fn owned_dir(dir: &Path) -> Result<()> {
    let meta = dir.symlink_metadata()?;
    ensure!(
        dir.is_absolute()
            && meta.is_dir()
            && meta.uid() == Uid::current().as_raw()
            && meta.mode() & 0o077 == 0,
        "{} must be a private directory owned by you (mode 0700)",
        dir.display()
    );
    Ok(())
}

pub fn private_dir(dir: PathBuf) -> Result<PathBuf> {
    ensure!(dir.is_absolute(), "expected an absolute directory path");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    owned_dir(&dir)?;
    Ok(dir)
}

pub fn home() -> Result<PathBuf> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is unset")?;
    ensure!(home.is_absolute(), "HOME must be absolute");
    Ok(home)
}

pub fn config_root() -> Result<PathBuf> {
    Ok(
        match env::var_os("XDG_CONFIG_HOME").filter(|p| !p.is_empty()) {
            Some(p) => PathBuf::from(p),
            None => home()?.join(".config"),
        },
    )
}

pub fn config() -> Result<PathBuf> {
    private_dir(config_root()?.join("doras"))
}

pub fn runtime() -> Result<PathBuf> {
    let base = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .context("a private XDG_RUNTIME_DIR is required for sharing")?;
    owned_dir(&base)?;
    private_dir(base.join("doras"))
}

pub fn read_private(path: &Path) -> Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == Uid::current().as_raw() && meta.mode() & 0o077 == 0,
        "{} must be a private file owned by you (mode 0600)",
        path.display()
    );
    let mut buf = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut buf)?;
    ensure!(buf.len() <= 1024 * 1024, "configuration file is too large");
    Ok(buf)
}

pub fn save(path: &Path, data: &[u8], replace: bool) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(path.parent().context("missing parent directory")?)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    if replace {
        tmp.persist(path)?;
    } else {
        tmp.persist_noclobber(path).map_err(|e| e.error)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize, Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Auto,
    Quic,
    Tcp,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub listen: SocketAddr,
    pub user: String,
    pub tailscale_user: Option<String>,
    pub authorized_keys: Option<PathBuf>,
}

impl Server {
    pub fn validate(&self) -> Result<()> {
        let local = account()?;
        ensure!(
            !local.uid.is_root(),
            "start doras as the account it should serve, never as root"
        );
        ensure!(
            local.name == self.user,
            "service belongs to another account"
        );
        validate_name(&self.user)?;
        ensure!(
            private(self.listen.ip()) && self.listen.port() > 0,
            "choose a loopback, private or Tailscale address with a non-zero port"
        );
        if let Some(owner) = &self.tailscale_user {
            ensure!(
                is_tailnet(self.listen.ip()) && !owner.trim().is_empty(),
                "Tailscale login requires a named owner and a Tailscale listener"
            );
        }
        if let Some(path) = &self.authorized_keys {
            ensure!(path.is_absolute(), "authorised keys path must be absolute");
        }
        Ok(())
    }

    pub fn load() -> Result<Self> {
        let s: Self = serde_json::from_slice(&read_private(&config()?.join("server.json"))?)?;
        s.validate()?;
        Ok(s)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub name: String,
    pub user: String,
    pub addresses: Vec<SocketAddr>,
    pub pin: String,
    pub first_seen: u64,
    pub tailscale: bool,
    pub identity: Option<PathBuf>,
    pub transport: Transport,
    /// The installed ssh client may take the calls that doras can't
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
}

impl Profile {
    pub fn validate(&self) -> Result<()> {
        validate_name(&self.name)?;
        validate_name(&self.user)?;
        decode::<32>(&self.pin)?;
        ensure!(
            !self.addresses.is_empty()
                && self.addresses.len() <= 8
                && self
                    .addresses
                    .iter()
                    .all(|a| private(a.ip()) && a.port() > 0),
            "expected one to eight private addresses"
        );
        if self.tailscale {
            ensure!(
                self.addresses.iter().all(|a| is_tailnet(a.ip()))
                    && self.identity.is_none()
                    && self.transport != Transport::Quic,
                "Tailscale login needs TCP on the tailnet"
            );
        }
        Ok(())
    }

    pub fn label(&self) -> String {
        format!("{}@{}", self.user, self.name)
    }

    pub fn path(&self) -> Result<PathBuf> {
        Ok(private_dir(config()?.join("hosts"))?.join(fingerprint(self.label().as_bytes())))
    }

    pub fn save(&self, replace: bool) -> Result<()> {
        self.validate()?;
        save(&self.path()?, &serde_json::to_vec_pretty(self)?, replace)
    }

    pub fn find(target: &str) -> Result<Option<Self>> {
        let (user, name) = destination(target)?;
        let dir = config_root()?.join("doras/hosts");
        let files = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        owned_dir(dir.parent().unwrap())?;
        owned_dir(&dir)?;
        let mut matched = None;
        for entry in files {
            let path = entry?.path();
            if path
                .file_name()
                .is_none_or(|n| n.as_encoded_bytes().starts_with(b"."))
            {
                continue;
            }
            let p: Self = serde_json::from_slice(&read_private(&path)?)?;
            p.validate()?;
            ensure!(p.path()? == path, "invalid saved host entry");
            if p.name == name && user.is_none_or(|u| u == p.user) {
                ensure!(
                    matched.is_none(),
                    "multiple accounts for {name}, use user@{name}"
                );
                matched = Some(p);
            }
        }
        Ok(matched)
    }

    pub fn require(target: &str) -> Result<Self> {
        Self::find(target)?
            .with_context(|| format!("{target} is not paired, use doras pair or doras install"))
    }
}
