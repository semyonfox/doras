# doras

Open a Linux shell that survives a lost connection, or run a command with its arguments intact.

```sh
doras box
doras alice@box
doras tty box -- vim notes.md
doras ls box
doras attach box
doras run box -- printf '%s\n' 'literal $HOME' '*.rs'
doras run --cwd src box -- cargo test
doras box 'printf "%s\n" "$HOME"'
doras status alice@box
doras update box
doras fallback box
```

**Experimental and unaudited.** Use disposable accounts on an isolated network. The native service accepts loopback, private and tailnet addresses only. An address alone does not authenticate a peer. Do not expose this build to the internet or use it as your only route into a machine.

Install doras on both ends for a native terminal. No OpenSSH client, daemon or keys are required for native pairing or use. An optional [migration](#bring-over-a-trusted-login) can use an existing trusted login once. For a legacy host, `doras --compat box` uses the installed OpenSSH client.

See the [terminal measurements](docs/research.md#linux-terminal-results) and the [design](docs/spec.md).

## Build on Linux

Use a current stable Rust toolchain, a C compiler and the Linux PAM development headers. On Ubuntu the headers are in `libpam0g-dev`. Build from the project directory.

```sh
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"
doras --help
```

The first build takes a few minutes. It leaves out one optional step of the crypto library, [extra randomness from CPU timing](.cargo/config.toml), which cost each new process 50 ms or more. Keys and connections use the kernel's randomness, as OpenSSH does.

The client and service use the same binary. A native host needs a normal non-root account, a working login shell, a private `XDG_RUNTIME_DIR` and a PAM policy that allows account and session checks. The installer uses a systemd user manager. Foreground mode works without one.

## Pair from scratch

On the target, as the account you want to use, start a foreground service. The default listener is `127.0.0.1:4822`, which is suitable for a local trial. For a second machine, set `--listen` to a reachable private address and port. The service uses the same port for UDP and TCP.

```sh
doras install --foreground
```

Copy the **public pairing address** from the target over a trusted channel. On the client, replace the quoted placeholder below with the entire address, including the account and fingerprint.

```sh
doras pair --name box 'PUBLIC_PAIRING_ADDRESS'
doras run box -- id -un
```

Enter the separate ten-digit code at the hidden prompt. Keep it out of command lines and logs. A code lasts two minutes and the first attempt consumes it, even if the code is wrong. Run `doras invite` on the target to issue another. A new code replaces the old one. For automation, `--code-stdin` reads one line.

For a persistent installation, stop the foreground service and run `doras install` as the same user with the same listener settings. It installs `~/.local/bin/doras`, writes a user unit and enables it. Run it again with a newer build to replace the program and keep the pairings and settings. It refuses to change the settings of an existing setup. Whether the service survives the last logout depends on [the host's user manager and lingering policy](https://man7.org/linux/man-pages/man1/loginctl.1.html). The installer warns if it cannot confirm lingering and never enables it.

## Bring over a trusted login

On the client, use a destination already trusted by the existing OpenSSH client.

```sh
doras install alice@box
doras run alice@box -- id -un
doras alice@box
```

The first command uses the existing client for one verified, [compressed transfer](https://man.openbsd.org/ssh). It refuses unknown or changed host keys, disables forwarding and uploads this binary to a temporary directory. Both machines need a compatible Linux build and architecture. The installer uses the private address reached on the target unless you supply `--listen`.

The [tested build](docs/research.md#linux-command-results) targets x86-64 Linux, links to PAM and uses glibc symbols up to `GLIBC_2.39`. For an older system or a different architecture, build on the target, run `doras install --listen ADDRESS:PORT` there and pair from the client. The target needs the PAM runtime even in foreground mode.

The client saves the native pairing only after a successful native login. If the service starts but the route is blocked, fix the route and run `doras invite` on the target. An installed service can remain after a failed pairing.

This creates a **separate login policy**. The old server, key files, config and running shells stay in place. It cannot move a live shell or infer the original server's restrictions, MFA or access rules. Only install it where a separate device-key login is allowed.

## Update a host

```sh
doras update box
doras update box nas laptop
```

This installs your build on hosts you have already paired, through the same login. The host has to run the new program successfully before it replaces the old one. The service switches to it by itself, without a restart, once no terminal is open and no command is running. Shells that are open keep working. A host that runs a newer version than yours is left alone.

When you open a terminal on an older host, a note at the bottom offers the update. Press Ctrl-] and then `u` to install it from there. If the two versions can't open a terminal together, doras asks before it connects:

```
doras: box runs doras 0.2.0, and its terminals don't work with 0.3.0 here
Update it now? [Y/n]
```

Hosts with version 0.1.0 can't be reached by this build. Update those once over SSH with `doras install user@host`.

## Several accounts

Each native listener serves its own account. A service cannot change uid. Native root login is disabled. `doras --compat root@box` uses the existing server's policy.

To add a second account on the same machine, use a different port. For example, if you have already installed `alice@box` on port 4822 and the target's private address is `192.168.1.20`, run the following from the client.

```sh
doras install --listen 192.168.1.20:4823 bob@box
doras run alice@box -- id -un
doras run bob@box -- id -un
```

For manual pairing, use `--name box` for both accounts. Once you have two pairings, a bare `box` asks you to specify the account.

## Use it in place of ssh

`doras` takes the arguments that `ssh` takes. A host you haven't paired goes to the installed OpenSSH client with everything unchanged, so one command reaches every machine. Scripts see exactly what `ssh` prints. In a terminal a short line says that the call went to ssh.

Tools that call `ssh` themselves, such as Git, rsync and scp, can use doras through a link that comes first in your PATH. The link never treats a host as a doras subcommand, and it still finds the real client.

```sh
ln -s "$(command -v doras)" ~/.local/bin/ssh
```

On a paired host, doras refuses the options it has no version of, such as port forwards, `-A`, `-i` and `-tt` without a local terminal, and names the one in the way. Use `doras --compat` for a single call, or let the host use ssh from then on:

```sh
doras fallback box
doras -L 8080:localhost:80 box
doras fallback --off box
```

That also covers the times when no doras answers on the host, for example after its service has stopped. The first line on stderr then says why, and the command goes to the OpenSSH server. `doras fallback` first logs in both ways and checks that they reach the same account on the same machine, so `ssh box` has to work too.

The fallback never repeats a command that may have been sent. It isn't used when the host refuses your login or shows a different identity. ssh checks its own host key strictly on these calls, even with `-o StrictHostKeyChecking=no`. `doras run` always needs a pairing and never falls back.

## Use a terminal

A paired destination with no command opens a new login shell. `doras box < script.sh` runs the script over a pipe instead. The usual `-t`, `-T`, `-n`, `-l`, `-v`, `-q`, `-a`, `-x` and `-C` flags work without OpenSSH, and so do `-o BatchMode`, `ConnectTimeout`, `ConnectionAttempts`, `StrictHostKeyChecking`, `UserKnownHostsFile`, `ServerAliveInterval`, `ServerAliveCountMax`, `LogLevel` and `ControlPath=none`. The pinned host is always checked, whatever the host key options say. With `ConnectionAttempts=30`, doras waits for a machine that is still starting. Port forwards, jump hosts and `-i` need [ssh](#use-it-in-place-of-ssh). Use `tty` to choose a program, connection settings or prediction policy. Use [run](#run-a-command) when you need the exact output bytes.

```sh
doras box
doras tty --predict never box
doras tty --transport tcp --idle-timeout 7200 box
doras tty box -- vim 'two words.txt'
doras ls --json box
doras attach box SESSION_ID
doras close box SESSION_ID
```

Press Ctrl-] and release it, then press the second key.

| Key | Action |
| --- | --- |
| `d` or `.` | Detach and leave the program running |
| `t` | Take control of a shared terminal |
| `p` | Toggle local prediction |
| `u` | Update an older host to your version |
| `r` | Repaint the current screen |
| `?` | Show the shortcuts |
| Ctrl-] | Send a literal Ctrl-] |

**Typing.** Letters, backspace and the left and right arrows appear as you press them, before the host answers. That works at a Bash or Zsh prompt from the first key. In any other program that draws its own input, including Vim, tmux and agent interfaces, it starts once the program has shown one of your letters. On a slow link a letter stays underlined until the host confirms it. Enter, a paste or a mismatch stops the guessing until the program shows a letter again.

Password prompts that turn echo off are never guessed. What you type there stays on your machine until you press Enter, and then goes out as one padded message, so neither the rhythm nor the length shows. A program that takes over the keyboard and hides its own input is different. If it showed one letter normally and hides the next, that letter can appear on your screen for a moment. Use `--predict never` for a sensitive session. Add `-v` for the transport and counts of tentative, matched, withdrawn and filtered events.

**Returning.** During a brief QUIC stall, a small complete screen can bring the display up to date while earlier updates catch up. A lost connection or a switch to a new local address triggers a fresh login to the same terminal. Input pauses during reconnect. The client never resends unconfirmed keystrokes or reruns a command. Check the screen before repeating anything. Use `--no-reconnect` to leave the shell detached on a drop. `doras attach box` works without an ID when there is only one terminal. Closing the service or rebooting the host ends its sessions.

**Sharing.** Every authorised device for the same account can list, view, take over or close that account’s live terminals. The ID only selects a terminal. The latest viewer controls input and size. Other viewers see the screen and can take control back. Do not share an account across people who should have separate sessions. A service accepts up to 16 live terminals and eight viewers per terminal.

**Limits.** A detached shell sitting at its prompt expires after one hour by default. Choose 1 to 604800 seconds at launch. A shell with a running, stopped or background job stays. So does a program launched directly. Closing a terminal sends the shell a hangup and allows it one second to exit. Use `close` to end a terminal deliberately. A session is held in memory while its user service runs. There is no durable job queue.

The host interprets the terminal stream. The client draws validated text, styles and supported modes. Normal scrollback is plain text, capped on the host at 4,096 rows or 2 MiB. A marker identifies expired rows. The client allows up to eight seconds to fetch outstanding history after exit. Alternate-screen lines stay out of scrollback. Clipboard requests, title changes and unknown terminal commands are filtered. Graphics protocols, arbitrary terminal extensions and perfect Unicode layout are outside this build. The current bounds are 200 rows, 500 columns and 40,000 cells in total. A larger window uses its top left part. Making the window narrower cuts long lines and does not wrap them again.

## Run a command

```sh
doras run box -- printf '%s\n' 'two words'
doras run --stdin box -- cat < data.bin
doras run box --script build.sh
doras run --timeout 20 --json box -- make check
doras run --transport tcp --no-share -v box -- uptime
doras -- run 'pwd'
doras connections
doras connections --close
```

- `run` preserves each argument and leaves stdin alone unless given `--stdin` or `--script`. Scripts go to `/bin/sh -s`. Use `--script -` to read one from stdin.
- Plain `doras box 'command'` runs shell syntax and forwards stdin. `doras -- run 'pwd'` selects a host called `run`.
- Commands start in the account's home directory with the host's own settings, from `/etc/environment` and its locale file. The first command on a connection reads PATH from your login shell. `doras run` starts no shell, so your shell functions and aliases do not exist there. `doras box command` uses your shell, which reads the same startup files as under ssh.
- QUIC is preferred. If UDP fails, the client can use the same native protocol over TLS and TCP. Force either with `--transport quic` or `--transport tcp`. Login and the wait for the first command reply each have a five-second deadline by default. Change it with `--connect-timeout`.
- Clients with a private runtime directory share a connection for three minutes idle and up to an hour of new calls. `--no-share` makes a fresh one. Closing a helper prevents new calls and lets active commands finish.
- `run` waits for EOF or 200 ms of quiet on inherited pipes after the main process exits. It reports a detached pipe. Later output from a background child is discarded. Plain shell commands wait for EOF.
- Cancellation uses a user scope when the user bus is present and [systemd-run can disable variable expansion](https://man7.org/linux/man-pages/man1/systemd-run.1.html) (systemd 254+). Otherwise it uses a process group, which cannot catch descendants that start a new session. A lost network can take tens of seconds to detect. There is no automatic command replay.

### Scripts and agents

`--json` emits one JSON object per line. The connection event includes a request ID, transport and reuse status. Output events carry base64 data. A result includes the remote exit code and signal. A remote exit of 255 is a result, while a connection failure is an error. Cancellation has its own event. The CLI returns 124 for its own timeout, 130 for an interrupt and 255 for a request error.

If the connection drops, look up the original ID before deciding whether to repeat an operation.

```sh
doras result --json box REQUEST_ID
```

The service remembers running requests and up to 32,768 records in memory. Completed results expire after ten minutes. Lookup requires the original identity. After a restart or an inconclusive disconnect the outcome can be `unknown` (lookup exit 254). This does not mean the command had no effect.

## Trust and rollback

- The default is a dedicated device key. The host checks a login signature bound to the TLS connection, the pinned host and the requested account. Account and session checks run via the host's PAM service `doras` on each login. If there is no dedicated PAM file and the system fallback denies everything, `install` stops and says what to add.
- Run `doras devices` and `doras devices --remove FINGERPRINT` on the target. Revocation applies to new requests, including on an existing connection. Terminal views also recheck the device every five seconds. Revocation leaves detached shells, running commands and other permitted login methods in place.
- Someone recording the network can't read your keys, but can see when you type. Letters that are already on your screen travel in groups, which blurs the rhythm. That saves traffic and is not a protection to rely on. OpenSSH hides the rhythm by default, and doras and Mosh don't. Password prompts are the exception, because doras sends the whole line at once. A password typed into another ssh inside the session is not covered.
- `doras address box ADDRESS:PORT` adds a route to the same pinned host. A changed identity needs a newly verified pairing address and `doras pair --replace`. Never replace a pin just to clear a warning.
- Optional existing keys require `install --authorized-keys FILE` and `pair -i FILE`. Only unrestricted Ed25519 entries and unlocked identity files are accepted. Restricted or ambiguous copies are refused. No password, agent or hardware-key login is implemented natively.
- Optional tailnet login requires `install --listen ADDRESS:PORT --tailscale-user LOGIN` and `pair --tailscale`. It needs the Linux `tailscale0` interface and local daemon. Only a direct TCP peer with the configured, untagged owner qualifies. The identity API was simulated in the lab. Live tailnet login is unverified.
- Configuration and keys live in `$XDG_CONFIG_HOME/doras` (normally `~/.config/doras`). Sockets and the pending invitation live in `$XDG_RUNTIME_DIR/doras`. Never publish either directory.
- To stop a user installation, run `systemctl --user disable --now doras.service` on the target. This leaves the unit in `~/.config/systemd/user` by default, the binary and the keys in place. Use Ctrl-C for foreground mode. The previous login service stays available under its original policy.

## Verify

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

The Linux lab requires root for temporary namespaces, Python 3.12+, util-linux, iproute2, ethtool and the PAM modules `pam_exec`, `pam_permit` and `pam_deny`. Use a disposable Linux host with network namespaces and netem. The comparison also needs the OpenSSH client and server. The first run below masks the OpenSSH programs inside its private mount namespace before starting native setup.

```sh
sudo unshare --mount --pid --fork --mount-proc --net --kill-child \
  python3 -u bench/commands.py --check
sudo unshare --mount --pid --fork --mount-proc --net --kill-child \
  python3 -u bench/commands.py --samples 9
sudo unshare --mount --pid --fork --mount-proc --net --kill-child \
  python3 -u bench/commands.py --round-trips --samples 9
sudo unshare --mount --pid --fork --mount-proc --net --kill-child \
  python3 -u bench/commands.py --pressure --samples 5
```

The lab mounts temporary homes, account files and PAM rules inside the namespace. It uses generated identities, an isolated virtual link and a foreground service. Its permissive test PAM policy is only for the lab.

The terminal checks also need libvterm (`libvterm0` on Ubuntu), Vim and Bash. Name any of `login`, `typing`, `quiet`, `update`, `life` and `network` after the script to run those groups alone. The `update` group needs `--earlier` with a build that has a lower version number and is skipped without it. Each group can have its own namespace, so they can run at the same time. The comparison needs Mosh and OpenSSH. It runs the real clients in pseudo-terminals and feeds the local output to libvterm. A complete screen has matching counters at the top and bottom, and every row is checked at the end.

```sh
sudo unshare --mount --pid --fork --mount-proc --net --kill-child \
  python3 -Bu bench/terminal.py
sudo unshare --mount --pid --fork --mount-proc --net --kill-child \
  python3 -Bu bench/compare.py --links cellular --tools doras mosh ssh
sudo unshare --mount --pid --fork --mount-proc --net --kill-child \
  python3 -Bu bench/compare.py --links loss --tools doras mosh-off ssh --workloads raw
```

`cargo test` replays recorded sessions of Bash, Vim, Claude Code, Codex and OpenCode through the real prediction code and fails if a password shows at any delay.

`bench/compare.py` writes JSON Lines on stdout and progress on stderr. Use `--help` for the link profiles, workloads and sample counts. The [terminal results](docs/research.md#linux-terminal-results) give the method and the limits of the comparison.

To test migration, run the following from the project directory on a disposable Linux host with cgroup v2, a systemd user manager, D-Bus, the OpenSSH client and server, `pam_unix` and `unix_chkpwd`.

```sh
systemd-run --user --scope -p Delegate=yes -p MemoryMax=1G -p MemorySwapMax=0 \
  sudo unshare --mount --pid --fork --mount-proc --net --cgroup --kill-child \
  python3 -u bench/commands.py --migration
```

The scope gives a private user manager its own cgroup. The test checks host trust, root refusal, installation, the original login and a service restart. It stops the temporary legacy server, runs native commands and opens real terminals over both transports, then expires the test account to check that PAM rejects a fresh login. It uses a separate synthetic account database and a private user bus.

The comparison times a fresh process running `true`, including client startup and connection sharing. To run one profile, add `--links cellular`, `--links wan` or `--links local`. The round-trip test changes only the delay, rotating the order of the links each time. The pressure test interrupts a running command after 24 KiB of output on the constrained link. It measures the remote process exit, the time until both processes finish and the next command's latency.

See the [command results and raw samples](docs/research.md#linux-command-results).

[Apache-2.0](LICENSE)
