use std::{
    fs,
    io::{ErrorKind, Read},
    net::{IpAddr, SocketAddr},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::{
    rand::SystemRandom,
    signature::{self, Ed25519KeyPair, KeyPair},
};
use nix::unistd::Uid;
use serde::Deserialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};
use zeroize::Zeroizing;

use crate::{
    config::{
        self, Profile, Server, config, decode, encode, fingerprint, private_dir, read_private,
        runtime, save,
    },
    wire::{Login, Proof},
};

pub fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut buffer = [0; N];
    getrandom::fill(&mut buffer).map_err(|_| anyhow::anyhow!("system randomness unavailable"))?;
    Ok(buffer)
}

pub fn init_key(name: &str) -> Result<()> {
    let path = config()?.join(name);
    if !path.try_exists()? {
        let der = Ed25519KeyPair::generate_pkcs8v1(&SystemRandom::new())
            .map_err(|_| anyhow::anyhow!("could not generate Ed25519 key"))?;
        if let Err(e) = save(&path, der.as_ref(), false)
            && !e
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::AlreadyExists)
        {
            return Err(e);
        }
    }
    Ok(())
}

pub fn device(identity: Option<&Path>) -> Result<Ed25519KeyPair> {
    if let Some(path) = identity {
        let bytes = Zeroizing::new(read_private(path)?);
        let key = ssh_key::PrivateKey::from_openssh(&*bytes)
            .map_err(|_| anyhow::anyhow!("could not parse identity file"))?;
        ensure!(
            !key.is_encrypted(),
            "identity is locked, use a paired device or the compatibility client"
        );
        let ed = key
            .key_data()
            .ed25519()
            .context("only Ed25519 identity files are supported")?;
        return Ed25519KeyPair::from_seed_and_public_key(ed.private.as_ref(), &ed.public.0)
            .map_err(|_| anyhow::anyhow!("invalid Ed25519 identity"));
    }
    let bytes = Zeroizing::new(read_private(&config()?.join("device.pk8"))?);
    Ed25519KeyPair::from_pkcs8(&bytes).map_err(|_| anyhow::anyhow!("invalid device identity"))
}

fn challenge(user: &str, pin: &str, binding: &[u8; 32], pairing: bool) -> Result<Vec<u8>> {
    Ok(postcard::to_stdvec(&(
        "doras/1 device login",
        user,
        pin,
        binding,
        pairing,
    ))?)
}

pub fn login(profile: &Profile, binding: &[u8; 32], invite: Option<String>) -> Result<Login> {
    let proof = if profile.tailscale {
        ensure!(invite.is_none(), "Tailscale login does not pair a key");
        Proof::Tailscale
    } else {
        let key = device(profile.identity.as_deref())?;
        let data = challenge(&profile.user, &profile.pin, binding, invite.is_some())?;
        Proof::Key {
            public: key.public_key().as_ref().try_into()?,
            signature: key.sign(&data).as_ref().to_vec(),
            invite,
        }
    };
    Ok(Login {
        user: profile.user.clone(),
        proof,
    })
}

pub fn new_invite() -> Result<String> {
    let code = format!("{:010}", u64::from_be_bytes(random()?) % 10_000_000_000);
    let expiry = now()? + 120;
    let data = postcard::to_stdvec(&(expiry, fingerprint(code.as_bytes())))?;
    save(&runtime()?.join("invite"), &data, true)?;
    Ok(code)
}

fn consume_invite(code: &str) -> Result<()> {
    // only one login can rename this invitation, even on a wrong attempt
    let dir = runtime()?;
    let used = tempfile::NamedTempFile::new_in(&dir)?;
    fs::rename(dir.join("invite"), used.path()).context("no open invitation")?;
    let (until, expected): (u64, String) = postcard::from_bytes(&read_private(used.path())?)?;
    ensure!(
        now()? < until && expected == fingerprint(code.as_bytes()),
        "invalid or expired invite"
    );
    Ok(())
}

fn devices_dir() -> Result<std::path::PathBuf> {
    private_dir(config()?.join("devices"))
}

pub fn devices(remove: Option<&str>) -> Result<()> {
    let dir = devices_dir()?;
    if let Some(id) = remove {
        decode::<32>(id)?;
        fs::remove_file(dir.join(id)).context("unknown device")?;
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(id) = name.to_str()
            && decode::<32>(id).is_ok()
        {
            println!("{id}");
        }
    }
    Ok(())
}

fn authorized_file(path: &Path, public: &[u8; 32]) -> Result<bool> {
    let uid = Uid::current().as_raw();
    for dir in path.ancestors().skip(1) {
        let meta = dir.symlink_metadata()?;
        ensure!(
            meta.is_dir() && (meta.uid() == uid || meta.uid() == 0) && meta.mode() & 0o022 == 0,
            "unsafe authorised keys directory"
        );
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && (meta.uid() == uid || meta.uid() == 0) && meta.mode() & 0o022 == 0,
        "unsafe authorised keys file"
    );
    let mut keys = String::new();
    file.take(1024 * 1024 + 1).read_to_string(&mut keys)?;
    ensure!(keys.len() <= 1024 * 1024, "authorised keys file too large");
    let target = ssh_key::PublicKey::from(ssh_key::public::Ed25519PublicKey(*public));
    let encoded = target.to_openssh()?;
    let blob = encoded
        .split_ascii_whitespace()
        .nth(1)
        .context("invalid public key")?;
    let mut matched = false;
    for line in keys
        .lines()
        .map(|line| line.trim_start_matches([' ', '\t']))
    {
        if line.starts_with('#') || !line.split_ascii_whitespace().any(|field| field == blob) {
            continue;
        }
        // a second, bare copy must never override a restriction on the same key
        if line.split_ascii_whitespace().next() != Some("ssh-ed25519")
            || !ssh_key::PublicKey::from_openssh(line)
                .is_ok_and(|parsed| parsed.key_data() == target.key_data())
        {
            return Ok(false);
        }
        matched = true;
    }
    Ok(matched)
}

#[derive(Clone)]
pub enum Principal {
    Device([u8; 32]),
    Tailscale(String),
}

impl Principal {
    pub fn id(&self) -> String {
        match self {
            Self::Device(public) => fingerprint(public),
            Self::Tailscale(login) => format!("tailnet:{}", fingerprint(login.as_bytes())),
        }
    }

    pub fn enrol(&self) -> Result<()> {
        let Self::Device(public) = self else {
            bail!("cannot enrol a tailnet login")
        };
        save(
            &devices_dir()?.join(self.id()),
            encode(public).as_bytes(),
            true,
        )
    }

    pub fn allowed(&self, server: &Server) -> Result<bool> {
        match self {
            Self::Device(public) => {
                let path = devices_dir()?.join(self.id());
                if path.try_exists()? && read_private(&path)? == encode(public).as_bytes() {
                    return Ok(true);
                }
                match &server.authorized_keys {
                    Some(file) => authorized_file(file, public),
                    None => Ok(false),
                }
            }
            Self::Tailscale(owner) => Ok(server.tailscale_user.as_ref() == Some(owner)),
        }
    }
}

pub async fn verify(
    server: &Server,
    pin: &str,
    peer: SocketAddr,
    tcp: bool,
    binding: &[u8; 32],
    login: Login,
) -> Result<(Principal, bool)> {
    ensure!(login.user == server.user, "wrong account");
    match login.proof {
        Proof::Key {
            public,
            signature: sig,
            invite,
        } => {
            let data = challenge(&login.user, pin, binding, invite.is_some())?;
            signature::UnparsedPublicKey::new(&signature::ED25519, public)
                .verify(&data, &sig)
                .map_err(|_| anyhow::anyhow!("invalid device signature"))?;
            let principal = Principal::Device(public);
            if let Some(code) = invite {
                consume_invite(&code)?;
                Ok((principal, true))
            } else {
                ensure!(principal.allowed(server)?, "unrecognised or restricted key");
                Ok((principal, false))
            }
        }
        Proof::Tailscale => {
            let owner = server
                .tailscale_user
                .as_ref()
                .context("Tailscale login is disabled")?;
            ensure!(
                tcp && config::is_tailnet(peer.ip()),
                "not a Tailscale TCP peer"
            );
            whois(peer, owner).await?;
            Ok((Principal::Tailscale(owner.clone()), false))
        }
    }
}

#[derive(Deserialize)]
struct Identity {
    #[serde(rename = "UserProfile")]
    profile: Owner,
    #[serde(rename = "Node")]
    node: Node,
}

#[derive(Deserialize)]
struct Owner {
    #[serde(rename = "ID")]
    id: u64,
    #[serde(rename = "LoginName")]
    name: String,
}

#[derive(Deserialize)]
struct Node {
    #[serde(rename = "User")]
    user: u64,
    #[serde(rename = "Tags", default)]
    tags: Option<Vec<String>>,
    #[serde(rename = "Addresses")]
    addresses: Vec<String>,
}

fn check_owner(body: &[u8], peer: IpAddr, owner: &str) -> Result<()> {
    let Identity { profile, node } = serde_json::from_slice(body)?;
    ensure!(
        profile.id != 0
            && profile.id == node.user
            && profile.name == owner
            && node.tags.is_none_or(|tags| tags.is_empty())
            && node
                .addresses
                .iter()
                .any(|a| a == &format!("{peer}/{}", if peer.is_ipv4() { 32 } else { 128 })),
        "tailnet owner does not match"
    );
    Ok(())
}

pub async fn whois(peer: SocketAddr, owner: &str) -> Result<()> {
    let mut socket = UnixStream::connect("/run/tailscale/tailscaled.sock").await?;
    ensure!(
        socket.peer_cred()?.uid() == 0,
        "unexpected tailscaled socket owner"
    );
    let request = format!(
        "GET /localapi/v0/whois?addr={peer}&proto=tcp HTTP/1.0\r\nHost: local-tailscaled.sock\r\nConnection: close\r\n\r\n"
    );
    socket.write_all(request.as_bytes()).await?;
    let mut reply = Vec::new();
    socket.take(256 * 1024 + 1).read_to_end(&mut reply).await?;
    ensure!(
        reply.len() <= 256 * 1024
            && (reply.starts_with(b"HTTP/1.0 200 ") || reply.starts_with(b"HTTP/1.1 200 ")),
        "Tailscale identity unavailable"
    );
    let offset = reply
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("invalid WhoIs response")?;
    check_owner(&reply[offset + 4..], peer.ip(), owner)
}
