use std::{
    env,
    ffi::OsString,
    fs,
    io::{IsTerminal, Read, Write},
    net::SocketAddr,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{
    auth,
    config::{self, Profile, Server, Transport, config, read_private, save},
    net, server, tls, tty,
};

#[derive(Args)]
pub struct Install {
    /// Migrate using a pre-existing, verified login to this destination
    pub host: Option<String>,
    /// Private address to listen on, with port (default 127.0.0.1:4822 for local setup)
    #[arg(long)]
    pub listen: Option<SocketAddr>,
    /// Start in the foreground without installing a binary or systemd unit
    #[arg(long, conflicts_with = "host")]
    pub foreground: bool,
    /// Also permit this exact owner, via a direct Tailscale TCP connection only
    #[arg(long, conflicts_with = "host")]
    pub tailscale_user: Option<String>,
    /// Opt in to unrestricted Ed25519 keys from this file
    #[arg(long, conflicts_with = "host")]
    pub authorized_keys: Option<PathBuf>,
    #[arg(long, hide = true, conflicts_with = "host")]
    pub bootstrap: bool,
    /// Only replace the installed program, keeping its setup
    #[arg(long, hide = true, conflicts_with_all = ["host", "listen", "foreground", "tailscale_user", "authorized_keys", "bootstrap"])]
    pub upgrade: bool,
}

#[derive(Args)]
pub struct Pair {
    /// Public pairing address shown by doras invite
    pub address: String,
    /// Short local name for this machine
    #[arg(long)]
    pub name: Option<String>,
    /// Authenticate as the configured Tailscale owner, without enrolling a key
    #[arg(long, conflicts_with_all = ["identity", "code_stdin"])]
    pub tailscale: bool,
    /// Use an existing authorised Ed25519 file instead of enrolling a new device
    #[arg(short = 'i', long, conflicts_with = "code_stdin")]
    pub identity: Option<PathBuf>,
    /// Read one line from stdin instead of prompting on the controlling terminal
    #[arg(long)]
    pub code_stdin: bool,
    /// Replace a saved pin after verifying the new public pairing address
    #[arg(long)]
    pub replace: bool,
    #[arg(long, value_enum, default_value_t)]
    pub transport: Transport,
}

#[derive(Serialize, Deserialize)]
struct Invitation {
    address: String,
    code: String,
}

pub fn print_invite(s: &Server, pin: &str, machine: bool) -> Result<()> {
    let address = format!("{}@{}#{pin}", s.user, s.listen);
    let code = auth::new_invite()?;
    if machine {
        println!("{}", serde_json::to_string(&Invitation { address, code })?);
    } else {
        println!("doras pair {address}\nOne-time code {code} (valid for two minutes)");
    }
    std::io::stdout().flush()?;
    Ok(())
}

pub fn invite() -> Result<()> {
    let s = Server::load()?;
    let (_, pin) = tls::server(read_private(&config()?.join("host.pk8"))?)?;
    print_invite(&s, &pin, false)
}

pub async fn pair(opts: Pair) -> Result<()> {
    let code = if opts.tailscale || opts.identity.is_some() {
        None
    } else if opts.code_stdin {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::stdin().lock().take(32), &mut line)?;
        Some(line.trim_end().to_owned())
    } else {
        ensure!(
            std::io::stderr().is_terminal(),
            "a terminal is required, or pass --code-stdin"
        );
        Some(rpassword::prompt_password("One-time code: ")?)
    };
    pair_with(opts, code).await
}

async fn pair_with(opts: Pair, code: Option<String>) -> Result<()> {
    let (destination, pin) = opts
        .address
        .split_once('#')
        .context("use the public address printed by doras invite")?;
    let (user, addr) = destination.split_once('@').context("missing account")?;
    let addr: SocketAddr = addr.parse()?;
    if let Some(ref code) = code {
        ensure!(
            code.len() == 10 && code.bytes().all(|c| c.is_ascii_digit()),
            "expected the ten digit code"
        );
    }
    let mut profile = Profile {
        name: opts.name.unwrap_or_else(|| addr.ip().to_string()),
        user: user.to_owned(),
        addresses: vec![addr],
        pin: pin.into(),
        first_seen: auth::now()?,
        tailscale: opts.tailscale,
        identity: opts.identity.map(std::path::absolute).transpose()?,
        transport: opts.transport,
        fallback: false,
    };
    profile.validate()?;
    let old = Profile::find(&profile.label())?;
    if let Some(old) = &old {
        if old.pin == profile.pin {
            profile.first_seen = old.first_seen;
            profile.fallback = old.fallback;
        } else {
            ensure!(
                opts.replace,
                "host identity changed (trusted {} since {}, new {}). Verify it on the machine, then pair --replace",
                old.pin,
                old.first_seen,
                profile.pin
            );
        }
    }
    if code.is_some() {
        auth::init_key("device.pk8")?;
    }
    let link = net::connect(&profile, net::Purpose::Pair(code), Duration::from_secs(10)).await?;
    link.confirm().await?;
    profile.save(old.is_some())?;
    eprintln!("paired {} over {}", profile.label(), link.link.name());
    Ok(())
}

// pam_unix needs its setgid helper to check account expiry from a user service
const UNIT: &str = "[Unit]
Description=doras remote commands
After=network-online.target

[Service]
Type=notify
ExecStart=%h/.local/bin/doras serve
Restart=on-failure
LimitCORE=0:infinity
KillMode=mixed
TimeoutStopSec=8s

[Install]
WantedBy=default.target
";

// some distributions deny every service without its own PAM file
fn check_pam() -> Result<()> {
    let file = |name: &str| {
        ["/etc/pam.d", "/usr/lib/pam.d"]
            .iter()
            .find_map(|dir| fs::read_to_string(PathBuf::from(dir).join(name)).ok())
    };
    ensure!(
        file("doras").is_some()
            || !file("other").is_some_and(|text| {
                text.lines().any(|line| {
                    let mut fields = line.split_ascii_whitespace();
                    fields.next() == Some("account") && fields.any(|f| f.contains("pam_deny"))
                })
            }),
        "this system's PAM policy refuses unknown services, so every login would fail. \
         Ask an administrator to create /etc/pam.d/doras, for example from the sshd or login file there"
    );
    Ok(())
}

fn program() -> Result<PathBuf> {
    Ok(config::home()?.join(".local/bin/doras"))
}

// always a rename, so a service or a new login never sees half a program
fn replace(bin: &Path) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(bin.parent().context("missing directory")?)?;
    std::io::copy(&mut fs::File::open(config::SELF)?, &mut tmp)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o700))?;
    tmp.as_file().sync_all()?;
    tmp.persist(bin)?;
    Ok(())
}

fn upgrade() -> Result<()> {
    let bin = program()?;
    ensure!(
        bin.symlink_metadata().is_ok_and(|meta| meta.is_file()),
        "doras is not installed at {} there, so it has to be updated the way it was installed",
        bin.display()
    );
    // the running service may be the only way in. check that this build can
    // take over from it first
    Server::load()?;
    tls::server(read_private(&config()?.join("host.pk8"))?)?;
    check_pam()?;
    replace(&bin)
}

// a service switches by itself once its last terminal has ended
fn explain_running(bin: &Path) {
    let shown = Command::new("/usr/bin/systemctl")
        .args([
            "--user",
            "show",
            "--property=MainPID",
            "--value",
            "doras.service",
        ])
        .output();
    let Some(pid) = shown
        .ok()
        .and_then(|out| {
            String::from_utf8(out.stdout)
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()
        })
        .filter(|pid| *pid != 0)
    else {
        return;
    };
    let file = |path: PathBuf| fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
    for _ in 0..14 {
        if file(format!("/proc/{pid}/exe").into()) == file(bin.into()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    eprintln!(
        "doras: the service keeps running the previous version until its open terminals end. \
         systemctl --user restart doras switches now and closes them."
    );
}

fn install_unit() -> Result<()> {
    let bin = program()?;
    let unit = config::config_root()?.join("systemd/user/doras.service");
    for path in [&bin, &unit] {
        let dir = path.parent().context("missing install directory")?;
        fs::create_dir_all(dir)?;
        if path.symlink_metadata().is_ok() {
            ensure!(
                path.symlink_metadata()?.is_file(),
                "refusing to overwrite {}",
                path.display()
            );
            ensure!(
                path == &bin || fs::read(path)? == UNIT.as_bytes(),
                "a different unit already exists"
            );
        }
    }
    let updating = bin.try_exists()?;
    let differs = !updating || fs::read(&bin)? != fs::read(config::SELF)?;
    if differs {
        replace(&bin)?;
    }
    if !unit.try_exists()? {
        save(&unit, UNIT.as_bytes(), false)?;
    }
    for args in [
        &["daemon-reload"][..],
        &["enable", "--now", "doras.service"],
    ] {
        let status = Command::new("/usr/bin/systemctl")
            .arg("--user")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()?;
        ensure!(
            status.success(),
            "could not start user service, use doras serve in the foreground"
        );
    }
    if updating && differs {
        explain_running(&bin);
    }
    Ok(())
}

pub async fn install(opts: Install) -> Result<()> {
    if let Some(host) = opts.host {
        return migrate(&host, opts.listen).await;
    }
    let user = config::account()?;
    ensure!(
        !user.uid.is_root(),
        "install as the target login account, not root"
    );
    if opts.upgrade {
        return upgrade();
    }
    let path = config()?.join("server.json");
    let server = if path.try_exists()?
        && opts.listen.is_none()
        && opts.tailscale_user.is_none()
        && opts.authorized_keys.is_none()
    {
        Server::load()?
    } else {
        policy(&opts, user.name)?
    };
    check_pam()?;
    let data = serde_json::to_vec_pretty(&server)?;
    if path.try_exists()? {
        ensure!(
            read_private(&path)? == data,
            "existing policy differs, refusing to replace {}",
            path.display()
        );
    } else {
        save(&path, &data, false)?;
    }
    auth::init_key("host.pk8")?;
    if opts.foreground {
        return server::serve(server, true).await;
    }
    install_unit()?;
    let (_, pin) = tls::server(read_private(&config()?.join("host.pk8"))?)?;
    let listen = server.listen;
    eprintln!(
        "doras is listening on {listen} for {}. It has its own policy. Existing services and access files are unchanged.",
        server.user
    );
    if !Command::new("/usr/bin/loginctl")
        .args(["show-user", &server.user, "--property=Linger", "--value"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"yes")
    {
        eprintln!(
            "doras: the user service may stop after the last logout. Check the host's lingering policy for {}.",
            server.user
        );
    }
    print_invite(&server, &pin, opts.bootstrap)
}

fn policy(opts: &Install, user: String) -> Result<Server> {
    let listen = match opts.listen {
        Some(addr) => addr,
        None if opts.bootstrap => {
            let client =
                env::var("SSH_CONNECTION").context("missing server address, pass --listen")?;
            let ip = client
                .split_ascii_whitespace()
                .nth(2)
                .context("missing server address")?
                .parse()?;
            SocketAddr::new(ip, config::PORT)
        }
        None => ([127, 0, 0, 1], config::PORT).into(),
    };
    let server = Server {
        listen,
        user,
        tailscale_user: opts.tailscale_user.clone(),
        authorized_keys: opts
            .authorized_keys
            .as_ref()
            .map(std::path::absolute)
            .transpose()?,
    };
    server.validate()?;
    Ok(server)
}
async fn migrate(target: &str, listen: Option<SocketAddr>) -> Result<()> {
    let (user, name) = config::destination(target)?;
    ensure!(user != Some("root"), "native root login is disabled");
    if let Some(addr) = listen {
        ensure!(
            config::private(addr.ip()) && addr.port() != 0,
            "choose a private address and port"
        );
    }
    let arch = match env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        _ => bail!("install a native build on that machine"),
    };
    let extra = listen.map(|s| format!(" --listen {s}")).unwrap_or_default();
    // only fixed text, an architecture from the list above and a parsed socket address reach sh
    let script = format!(
        r#"set -eu
test "$(uname -sm)" = "Linux {arch}" || {{ echo 'different platform, install on the target' >&2; exit 1; }}
test "$(id -u)" != 0 || {{ echo 'install as a non-root account' >&2; exit 1; }}
umask 077
dir=$(mktemp -d "$HOME/.doras-install.XXXXXXXX")
trap 'rm -f "$dir/doras"; rmdir "$dir"' EXIT
cat > "$dir/doras"
chmod 700 "$dir/doras"
"$dir/doras" install --bootstrap{extra}"#
    );
    eprintln!("using the existing trusted login once to install doras for {target}");
    let mut command = tokio::process::Command::new(ssh()?);
    command.args([
        "-T",
        "-C",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ControlPath=none",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ForwardAgent=no",
        "-o",
        "UpdateHostKeys=no",
        "-o",
        "ConnectTimeout=10",
    ]);
    if !std::io::stderr().is_terminal() {
        command.args(["-o", "BatchMode=yes"]);
    }
    let mut child = command
        .args(["--", target, &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("existing login client unavailable, install locally on the host")?;
    let mut input = child.stdin.take().context("missing installer pipe")?;
    let response = child.stdout.take().context("missing installer response")?;
    let mut binary = tokio::fs::File::open(config::SELF).await?;
    let upload = async move {
        tokio::io::copy(&mut binary, &mut input).await?;
        input.shutdown().await
    };
    let receive = async move {
        let mut bytes = Vec::new();
        response.take(16384).read_to_end(&mut bytes).await?;
        Ok::<_, std::io::Error>(bytes)
    };
    let (result, output, status) = tokio::join!(upload, receive, child.wait());
    ensure!(status?.success(), "migration failed, no pairing saved");
    result?;
    let Invitation { address, code } = serde_json::from_slice(&output?).map_err(|_| {
        anyhow::anyhow!("unexpected installation response, check the target before retrying")
    })?;
    if let Some(user) = user {
        ensure!(
            address.split_once('@').map(|s| s.0) == Some(user),
            "unexpected remote account"
        );
    }
    pair_with(
        Pair {
            address,
            name: Some(name.into()),
            tailscale: false,
            identity: None,
            code_stdin: false,
            replace: false,
            transport: Transport::Auto,
        },
        Some(code),
    )
    .await
    .context(
        "installed on the host, but native pairing failed. Run doras invite there to try again",
    )?;
    eprintln!(
        "doras fallback {target} also lets it use ssh for port forwards and the like, or when doras is down"
    );
    Ok(())
}

#[derive(Clone, Default)]
pub struct Native {
    pub host: String,
    pub command: Vec<OsString>,
    pub tty: bool,
    pub no_stdin: bool,
    pub verbose: bool,
    quiet: bool,
    pub connect_timeout: Option<u64>,
    pub attempts: Option<u32>,
    pub no_share: bool,
    /// The account to use over ssh if no doras answers
    pub fallback: Option<String>,
}

impl Native {
    // agents put these on most calls. a native login already does what they ask
    // for, or has a setting of its own for it
    fn accepts(&mut self, option: &str) -> bool {
        let Some((key, value)) = option.trim().split_once(['=', ' ']) else {
            return false;
        };
        let value = value.trim();
        let no = value == "no";
        match key.trim().to_ascii_lowercase().as_str() {
            // a command never asks anything
            "batchmode" => value == "yes" || no,
            "numberofpasswordprompts" => value.parse::<u32>().is_ok(),
            "passwordauthentication" | "kbdinteractiveauthentication" => no,
            // nothing is forwarded and no server is asked twice
            "forwardagent" | "forwardx11" | "controlmaster" => no,
            "clearallforwardings" => value == "yes",
            "connectionattempts" => match value.parse() {
                Ok(count @ 1..) => {
                    self.attempts.get_or_insert(count);
                    true
                }
                _ => false,
            },
            "loglevel" => match value.to_ascii_lowercase().as_str() {
                "quiet" | "fatal" | "error" => {
                    self.quiet = true;
                    true
                }
                level => level == "info",
            },
            // it asks for speed, and a command's output is sent as it is
            "compression" => value == "yes" || no,
            // the pin is checked every time, whatever the value
            "stricthostkeychecking" => {
                matches!(value, "yes" | "accept-new" | "ask" | "no" | "off")
            }
            // these say how ssh looks up its own host key, which plays no part here
            "userknownhostsfile" | "hostkeyalias" | "updatehostkeys" => true,
            // the link is always watched
            "serveraliveinterval" | "serveralivecountmax" => value.parse::<u32>().is_ok(),
            "connecttimeout" => match value.parse() {
                Ok(seconds @ 1..) => {
                    self.connect_timeout.get_or_insert(seconds);
                    true
                }
                _ => false,
            },
            "controlpath" if value == "none" => {
                self.no_share = true;
                true
            }
            _ => false,
        }
    }
}

pub enum Plan {
    Native(Native),
    /// Hand the call to the ssh client. The account is set where a pairing allowed that
    Ssh(Option<String>),
}

// options are only located, never translated. what a paired host can't do goes
// to the ssh client unchanged if the user allowed it once, or fails by name
pub fn plan(args: &[OsString]) -> Result<Plan> {
    let mut args = args.iter().peekable();
    let mut native = Native::default();
    let (mut login, mut name) = (None, "");
    let (mut obstacle, mut subsystem) = (None, false);
    // how often -t was given, as ssh counts it
    let mut tty: Option<u8> = None;
    // ssh takes options on either side of the host
    for after_host in [false, true] {
        while let Some(arg) =
            args.next_if(|arg| arg.len() > 1 && arg.as_encoded_bytes().starts_with(b"-"))
        {
            let arg = arg.to_str().context("unreadable option")?;
            if arg == "--" {
                break;
            }
            for (i, flag) in arg.char_indices().skip(1) {
                match flag {
                    // questions for the ssh client itself
                    'G' | 'Q' | 'V' => return Ok(Plan::Ssh(None)),
                    't' => tty = Some(tty.unwrap_or(0).saturating_add(1)),
                    'T' => tty = Some(0),
                    'n' => native.no_stdin = true,
                    'v' => native.verbose = true,
                    'q' => native.quiet = true,
                    // nothing is forwarded as it is, and -C only asks for speed
                    'a' | 'x' | 'C' => {}
                    f if "46AfgKkMNsXYy".contains(f) => {
                        subsystem |= f == 's';
                        obstacle.get_or_insert(format!("-{f}"));
                    }
                    f if "BbcDEeFIiJLlmOoPpRSWw".contains(f) => {
                        let value = match &arg[i + 1..] {
                            "" => args.next().and_then(|s| s.to_str()),
                            rest => Some(rest),
                        }
                        .with_context(|| format!("-{f} needs a value"))?;
                        if f == 'l' {
                            login.get_or_insert(value);
                        } else if f != 'o' || !native.accepts(value) {
                            obstacle.get_or_insert(format!("-{f} {value}"));
                        }
                        break;
                    }
                    f => bail!("unknown option -{f}"),
                }
            }
        }
        if !after_host {
            let target = args
                .next()
                .and_then(|s| s.to_str())
                .context("expected a host")?;
            name = match target.rsplit_once('@') {
                Some((user, name)) => {
                    login.get_or_insert(user);
                    name
                }
                None => target,
            };
        }
    }
    native.host = match login {
        Some(user) => format!("{user}@{name}"),
        None => name.to_owned(),
    };
    native.command = args.cloned().collect();
    // a pairing can't have a name like that, but ssh also takes ssh://box
    let paired = match config::destination(&native.host) {
        Ok(_) => Profile::find(&native.host)?,
        Err(_) => None,
    };
    let Some(profile) = paired else {
        return Ok(Plan::Ssh(None));
    };
    let account = profile.fallback.then_some(profile.user);
    // an empty command means a login shell, however it was spelled
    let login = native.command.iter().all(|word| word.is_empty()) && native.command.len() < 2;
    native.tty = tty.map_or(login, |count| count > 0);
    if native.tty && (native.no_stdin || !std::io::stdin().is_terminal()) {
        if tty.is_some_and(|count| count > 1) {
            obstacle.get_or_insert("-tt without a terminal here".into());
        }
        native.tty = false;
        if obstacle.is_none() && !native.quiet {
            // word for word, for scripts that look for it
            eprint!("Pseudo-terminal will not be allocated because stdin is not a terminal.\r\n");
        }
    } else if native.tty && tty::check().is_err() {
        obstacle.get_or_insert("a terminal with its output sent elsewhere".into());
    }
    let Some(obstacle) = obstacle else {
        native.fallback = account;
        return Ok(Plan::Native(native));
    };
    let program = native.command.first().and_then(|s| s.to_str());
    let legacy = match program.and_then(|s| s.split_ascii_whitespace().next()) {
        Some("git-upload-pack" | "git-receive-pack" | "git-upload-archive" | "scp") => true,
        Some("sftp") => subsystem,
        _ => false,
    };
    ensure!(
        legacy || account.is_some(),
        "{0} is paired, and {obstacle} has no native form. Leave it out, use doras --compat for this call, \
         or run doras fallback {0} once to let such calls use ssh",
        native.host
    );
    Ok(Plan::Ssh(account))
}

// a link named ssh may lead back to this program, so look past it
fn ssh() -> Result<PathBuf> {
    let own = fs::metadata(config::SELF)?;
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("ssh"))
        .find(|path| {
            fs::metadata(path).is_ok_and(|file| {
                file.is_file()
                    && file.mode() & 0o111 != 0
                    && (file.dev(), file.ino()) != (own.dev(), own.ino())
            })
        })
        .context("no ssh client is installed here")
}

/// Becomes the ssh client, with the arguments as they came.
pub fn compatible(args: &[OsString], account: Option<String>) -> Result<i32> {
    let mut command = Command::new(ssh()?);
    if let Some(user) = account {
        // ssh keeps the first value it sees. the pairing chose this account, and
        // a pinned host must not become one that anybody can answer for
        command.args(["-o", "StrictHostKeyChecking=yes", "-l", &user]);
    }
    Err(command.args(args).exec()).context("could not start ssh")
}

#[derive(Args)]
pub struct Fallback {
    /// Paired names, optionally qualified as user@host
    #[arg(required = true)]
    hosts: Vec<String>,
    /// Keep these hosts to doras alone again
    #[arg(long)]
    off: bool,
}

impl Fallback {
    pub fn run(self) -> Result<()> {
        for host in &self.hosts {
            let mut profile = Profile::require(host)?;
            let label = profile.label();
            if !self.off {
                same_place(&profile)?;
            }
            profile.fallback = !self.off;
            profile.save(true)?;
            println!(
                "{label} {}",
                if self.off {
                    "uses doras only"
                } else {
                    "uses ssh for what doras can't do, and when no doras answers there"
                }
            );
        }
        Ok(())
    }
}

// the ssh config decides where a name leads. it has to be the same account on
// the same running machine as the pairing
fn same_place(profile: &Profile) -> Result<()> {
    const PLACE: &str = "cat /etc/machine-id /proc/sys/kernel/random/boot_id; id -u";
    let (label, name) = (profile.label(), profile.name.as_str());
    let ask = |command: &mut Command| {
        let out = command
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()?;
        Ok::<_, std::io::Error>(out.status.success().then_some(out.stdout))
    };
    let native =
        ask(Command::new(config::SELF).args(["run", &label, "--", "/bin/sh", "-c", PLACE]))?
            .filter(|place| !place.is_empty())
            .with_context(|| {
                format!("{label} has to answer over doras first, to compare the two")
            })?;
    let old = ask(Command::new(ssh()?)
        .args([
            "-T",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ConnectTimeout=10",
        ])
        .args(["-o", "ClearAllForwardings=yes", "-o", "ForwardAgent=no"])
        .args(["-l", &profile.user, "--", name, PLACE]))?
    .with_context(|| format!("ssh {label} has to work here first"))?;
    // a login file there may print something of its own before this
    ensure!(
        old.ends_with(&native),
        "ssh {label} leads to a different machine or account than the pairing. Check {name} in your ssh config"
    );
    Ok(())
}
