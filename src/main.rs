#![forbid(unsafe_code)]

mod auth;
mod client;
mod config;
mod display;
mod fast;
mod grid;
mod install;
mod interactive;
mod net;
mod predict;
mod pty;
mod rooms;
mod screen;
mod server;
mod session;
mod share;
mod terminal;
mod terminal_host;
mod tls;
mod tty;
mod update;
mod wire;

use std::{
    env,
    ffi::OsString,
    io::Write,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    process::ExitCode,
};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use serde_json::json;

#[derive(Parser)]
#[command(
    version,
    about = "Interactive terminals and remote commands over QUIC or TLS",
    after_help = "doras [-v] [user@]host              Start an interactive terminal\ndoras [-tTnv] [user@]host command   Run a shell command, with -t for a terminal\ndoras --compat [options] host   Use the existing login client"
)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Set up a service for the current account, or migrate an existing host
    Install(install::Install),
    /// Run a configured account service in the foreground
    Serve,
    /// Issue a one-use pairing code, valid for two minutes
    Invite,
    /// Pin a host and register this device
    Pair(install::Pair),
    /// List or remove enrolled device fingerprints on this host
    Devices {
        #[arg(long, allow_hyphen_values = true)]
        remove: Option<String>,
    },
    /// Add another private address to a paired host
    Address { host: String, address: SocketAddr },
    /// Install this build on paired hosts that have an older one
    Update(update::Update),
    /// Execute a program with literal arguments
    Run(client::Execute),
    /// Open an interactive terminal, optionally for a specific program
    Tty(interactive::Open),
    /// List this account's live terminals
    Ls(interactive::List),
    /// Return to a terminal by ID, or the only terminal on the account
    Attach(interactive::Attach),
    /// End a terminal and hang up its shell
    Close(interactive::Close),
    /// Get remote load, memory and disk usage
    Status(client::Options),
    /// Check a previous request without repeating it
    Result {
        #[command(flatten)]
        options: client::Options,
        #[arg(allow_hyphen_values = true)]
        id: String,
    },
    /// Show local shared connections, optionally stop accepting new requests
    Connections {
        #[arg(long)]
        close: bool,
    },
    #[command(name = "__share", hide = true)]
    Share,
    #[command(name = "__tty", hide = true)]
    TerminalChild {
        #[arg(last = true)]
        args: Vec<OsString>,
    },
    #[command(name = "__restore", hide = true)]
    Restore,
    #[command(name = "__session", hide = true)]
    Session {
        peer: IpAddr,
        dir: PathBuf,
        parent: i32,
        umask: u32,
    },
    #[command(external_subcommand)]
    Host(Vec<OsString>),
}

async fn run(mut args: Vec<OsString>) -> Result<i32> {
    let first = args.get(1).and_then(|s| s.to_str()).unwrap_or_default();
    if first == "--compat" {
        install::compatible(&args[2..])?;
        return Ok(0);
    }
    if first == "--verbose" {
        args[1] = "-v".into();
    }
    let first = args.get(1).and_then(|s| s.to_str()).unwrap_or_default();
    if first.starts_with('-') && !first.starts_with("--") && !matches!(first, "-h" | "-V") {
        if let Some(native) = install::native(&args[1..])? {
            return client::Options::shell(native).await;
        }
        install::check_options(&args[1..])?;
        install::compatible(&args[1..])?;
        return Ok(0);
    }
    let cli = Cli::parse_from(args);
    match cli.action {
        Action::Install(opts) => install::install(opts).await?,
        Action::Serve => server::serve(config::Server::load()?, false).await?,
        Action::Invite => install::invite()?,
        Action::Pair(opts) => install::pair(opts).await?,
        Action::Devices { remove } => auth::devices(remove.as_deref())?,
        Action::Address { host, address } => {
            let mut profile = config::Profile::require(&host)?;
            ensure!(
                !profile.addresses.contains(&address),
                "address already known"
            );
            profile.addresses.push(address);
            profile.save(true)?;
        }
        Action::Update(opts) => opts.run().await?,
        Action::Run(opts) => return opts.run().await,
        Action::Tty(opts) => return opts.run().await,
        Action::Ls(opts) => opts.run().await?,
        Action::Attach(opts) => return opts.run().await,
        Action::Close(opts) => opts.run().await?,
        Action::Status(opts) => return opts.status().await,
        Action::Result { options, id } => return options.result(&id).await,
        Action::Connections { close } => share::connections(close).await?,
        Action::Share => share::serve().await?,
        Action::TerminalChild { args } => pty::enter(args)?,
        Action::Restore => tty::restore_on_crash()?,
        Action::Session {
            peer,
            dir,
            parent,
            umask,
        } => session::serve(peer, dir, parent, umask).await?,
        Action::Host(mut args) => {
            let host = args
                .first()
                .and_then(|s| s.to_str())
                .context("expected a host")?
                .to_owned();
            if config::Profile::find(&host)?.is_none() {
                install::compatible(&args)?;
            }
            args.remove(0);
            return client::Options::shell(install::Native {
                host,
                command: args,
                tty: None,
                stdin: true,
                verbose: false,
            })
            .await;
        }
    }
    Ok(0)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().collect();
    let json = matches!(
        args.get(1).and_then(|s| s.to_str()),
        Some("run" | "result" | "status")
    ) && args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json");
    let result = run(args).await;
    // closing a QUIC link queues a frame. give its driver a turn to send it
    // before this one-shot runtime disappears
    tokio::task::yield_now().await;
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(255)),
        Err(error) => {
            if json {
                let (kind, id) = error
                    .downcast_ref::<client::Failure>()
                    .map(|failure| {
                        let (kind, id) = failure.fields();
                        (kind, Some(id))
                    })
                    .unwrap_or(("local", None));
                let _ = writeln!(
                    std::io::stdout(),
                    "{}",
                    json!({
                        "type":"error", "kind":kind, "id":id, "message":format!("{error:#}")
                    })
                );
            } else {
                eprintln!("doras: {error:#}");
            }
            ExitCode::from(255)
        }
    }
}
