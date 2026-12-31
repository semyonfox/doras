//! Puts this build on a paired host, through the login it already trusts.
//! The running service notices the new file and switches to it by itself.

use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use tokio::{
    io::{self, AsyncReadExt},
    sync::Semaphore,
    time::sleep,
};

use crate::{
    auth,
    config::{self, Profile},
    net::{self, Client},
    terminal,
    wire::{self, CHUNK, Command, Event, INPUT_WINDOW, Input, Outcome, Release, Request, Run},
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Args)]
pub struct Update {
    /// Paired names, optionally qualified as user@host
    #[arg(required = true)]
    hosts: Vec<String>,
    /// Login deadline in seconds
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=300))]
    connect_timeout: u64,
}

fn number(version: &str) -> Option<[u64; 3]> {
    let parts: Option<Vec<_>> = version.split('.').map(|n| n.parse().ok()).collect();
    parts?.try_into().ok()
}

impl Release {
    pub fn current() -> Result<Self> {
        static BUILD: OnceLock<String> = OnceLock::new();
        let build = match BUILD.get() {
            Some(build) => build,
            None => {
                let bytes = std::fs::read(config::SELF).context("read this program")?;
                // it only has to tell builds apart
                BUILD.get_or_init(|| config::fingerprint(&bytes)[..12].into())
            }
        };
        Ok(Self {
            version: VERSION.into(),
            terminal: terminal::VERSION,
            build: build.clone(),
        })
    }

    pub fn older(&self) -> bool {
        number(&self.version) < number(VERSION)
    }

    pub fn newer(&self) -> bool {
        number(&self.version) > number(VERSION)
    }

    // it comes from the host and goes straight to a terminal
    pub fn check(&self) -> Result<()> {
        ensure!(number(&self.version).is_some(), "invalid host version");
        Ok(())
    }
}

/// The host opens terminals in a way that this build doesn't know.
#[derive(Debug)]
pub struct Mismatch {
    pub host: String,
    pub release: Release,
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { host, release } = self;
        if release.newer() {
            write!(
                f,
                "{host} runs a newer doras, {}. Update this machine from {VERSION} to use its terminals",
                release.version
            )
        } else {
            write!(
                f,
                "{host} runs doras {}, and its terminals don't work with {VERSION} here",
                release.version
            )
        }
    }
}

impl std::error::Error for Mismatch {}

/// Returns the version that is now installed, or nothing if it already was.
pub async fn push(client: &Client) -> Result<Option<&'static str>> {
    let host = client.confirm().await?;
    ensure!(
        !host.newer(),
        "it runs a newer doras, {}. Update this machine instead",
        host.version
    );
    if host.build == Release::current()?.build {
        return Ok(None);
    }
    // the new build has to start there and accept the existing setup before it
    // replaces anything
    let script = format!(
        r#"set -eu
test "$(uname -sm)" = "Linux {}" || {{ echo 'it needs a build for a different platform' >&2; exit 1; }}
umask 077
mkdir -p "$HOME/.local/bin"
new=$(mktemp "$HOME/.local/bin/.doras.XXXXXXXX")
trap 'rm -f "$new"' EXIT
cat > "$new"
chmod 700 "$new"
"$new" install --upgrade"#,
        std::env::consts::ARCH
    );
    let mut file = tokio::fs::File::open(config::SELF).await?;
    let stream = client
        .request(&Request::Run(Run {
            id: auth::random()?,
            command: Command::Exec(vec![
                b"/bin/sh".to_vec(),
                b"-c".to_vec(),
                script.into_bytes(),
            ]),
            cwd: None,
            stdin: true,
        }))
        .await?;
    // typing in an open terminal goes first
    stream.background();
    let (mut reader, mut writer) = io::split(stream);
    let credit = Semaphore::new(INPUT_WINDOW);
    let upload = async {
        let mut chunk = vec![0; CHUNK];
        loop {
            let n = file.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            credit.acquire().await?.forget();
            if wire::send(&mut writer, &Input::Data(chunk[..n].to_vec()))
                .await
                .is_err()
            {
                break;
            }
        }
        // the host may have refused already. its answer says why
        let _ = wire::send(&mut writer, &Input::End).await;
        std::future::pending::<Result<()>>().await
    };
    let answer = async {
        let mut errors = Vec::new();
        loop {
            match wire::receive(&mut reader, CHUNK + 4096).await? {
                Event::InputCredit => credit.add_permits(INPUT_WINDOW / 2),
                Event::Stderr(text) if errors.len() < 4096 => errors.extend(text),
                Event::Finished(Outcome::Exited { code: 0, .. }) => return Ok(()),
                Event::Finished(_) => {
                    let text = String::from_utf8_lossy(&errors);
                    let reason = text.trim().trim_start_matches("doras: ");
                    bail!("{}", reason.escape_debug());
                }
                Event::Failed(reason) => bail!("{}", reason.escape_debug()),
                Event::Started { .. } | Event::Stdout(_) | Event::Stderr(_) | Event::Notice(_) => {}
            }
        }
    };
    tokio::select! {
        result = upload => result?,
        result = answer => result.context("the update was not installed")?,
    }
    Ok(Some(VERSION))
}

/// Waits for the service to switch. It can't while a terminal is open.
pub async fn settled(profile: &Profile, limit: Duration) -> Result<bool> {
    let build = Release::current()?.build;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        sleep(Duration::from_millis(250)).await;
        if let Ok(client) = net::connect(profile, net::Purpose::Request, limit).await
            && let Ok(release) = client.confirm().await
            && release.build == build
        {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Update {
    pub async fn run(self) -> Result<()> {
        let mut failed = 0;
        for host in &self.hosts {
            // one unreachable machine must not stop the others
            match self.update(host).await {
                Ok(text) => println!("{text}"),
                Err(e) => {
                    failed += 1;
                    eprintln!("doras: {host}: {e:#}");
                }
            }
        }
        ensure!(failed == 0, "{failed} of {} not updated", self.hosts.len());
        Ok(())
    }

    async fn update(&self, host: &str) -> Result<String> {
        let limit = Duration::from_secs(self.connect_timeout);
        let profile = Profile::require(host)?;
        let client = net::connect(&profile, net::Purpose::Request, limit).await?;
        let old = client.confirm().await?.version;
        let installed = push(&client).await?;
        drop(client);
        Ok(match installed {
            None => format!("{host} already runs this build of {VERSION}"),
            Some(new) if settled(&profile, limit).await? => {
                format!("{host} updated from {old} to {new}")
            }
            Some(new) => format!(
                "{host} has {new} installed. It keeps running {old} until its open terminals end, see doras ls {host}"
            ),
        })
    }
}
