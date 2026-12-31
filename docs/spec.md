# doras spec

Draft 10, 30 December 2026. The [README](../README.md) lists the available commands and the [research notes](research.md) give the evidence.

doras is a remote shell. The name is Irish for door. The aim is to make a terminal usable on a poor mobile connection and keep its session through a network change.

## Linux terminal contract

The command protocol and terminal protocol share authenticated transports. A paired destination without a command opens a new terminal. `doras tty box -- program arg` requests a real controlling terminal for a particular program. `doras box 'command'` and `doras run box -- program` keep byte-exact pipes. Leave unpaired destinations and explicit compatibility requests with the existing adapter.

The terminal lives in the account's PAM worker. A dropped connection detaches a view. It must not close the shell or run a command twice. Scope the directory of live terminals to one non-root service account. List with `doras ls box`, return with `doras attach box ID`, end explicitly with `doras close box ID`. A session ID is a selector. Every attach, including an automatic reconnect, needs a fresh authenticated login, a valid account and current device permission. Never issue or store a bearer token. A new viewer takes control. A previous viewer can ask to take control back. Reconnect must use an existing ID and must never recreate a missing shell or resubmit unconfirmed input.

Use the same vt100 engine as the replay for the first Linux terminal. Only validated text, styles, geometry and enumerated modes cross the display boundary. A viewer starts with a snapshot. Later updates may refer to completed rows from an earlier screen. Limit queued work, drop intermediate pending paints and send the newest state. Carry input, resize and interrupt independently of a slow renderer. Keep a bounded history of normal-screen lines on the host. When rows scroll off the top of a picture that the viewer already has, say so and let the viewer move them into its own scrollback. Pull only the rest over a separate low-priority stream, a full page at a time or once output slows down. When output outruns what the host keeps, wait for a pause instead of collecting fragments. Report gaps explicitly.

Send the original input and screen updates in order on a reliable stream. On a delayed QUIC path with observed loss, a small key or its screen response may also travel in a second encrypted packet. Permit the same protection for keys during display recovery. Only the next expected edit or frame of the same authenticated view can arrive early. Match each copy against the ordered stream, bound the lead and never dispatch a copy twice. A copy can take effect before the matching stream frame arrives. If the connection breaks, the final key may have taken effect. Nothing carries over to another login. Management, login, clipboard, history and command requests never travel in datagrams.

If the ordered screen stream stalls, send a complete current screen when it fits in one QUIC datagram. This is display only. Keep the ordered base separately and never draw an older screen while catching up. A sample carries the same input count and terminal mode as an ordered frame. Put both through the same comparison, so typing during a stall keeps its prediction and a wrong guess still goes away.

Predict letters, backspace and the left and right arrows in any program that reads single keys and draws its own echo. That covers shells, editors and agent interfaces. Underline a guess when the host takes more than 80 ms to answer. Trust has to be earned: a program must first echo a visible key that a masked field would not draw. A fresh prompt of a known shell (Bash or Zsh) is trusted from its first key, because the host can see that the shell itself is reading and that nothing sent earlier could reach another program first. Enter, Escape, other control keys, a paste, a changed terminal mode and a mismatch all take trust away. Never predict while the kernel handles the line, because that is how password prompts work. Never infer that a command ran from a successful prediction. Invalidate immediately on disagreement. A disagreement must not stop later letters from earning trust again while the user keeps typing. Provide a local switch and a launch option to disable predictions. Measure time to first visible text separately from time to confirmation, and run the live privacy and type-ahead cases as well as the replay.

One case remains. A raw program can echo a letter and then hide the next one without changing the terminal mode or moving the cursor. The first hidden letters show until the host reports the mismatch or the silence, as they do in Mosh. `--predict never` avoids it.

Don't time the network to decide that a guess was wrong. The host says when a key has been with the program for 400 ms and nothing was drawn. If the program drew something else, allow another 500 ms from that screen. A lost packet must never remove text that is right.

A hidden line, read by the kernel with echo off, stays on this machine until Enter or a control key. Send it as one message padded to a multiple of 64 bytes. Neither the typing rhythm nor the length is visible on the network, and the link check does not react to these keys either. A program can turn echo off without drawing anything afterwards, so look at the terminal mode again 3, 30 and 300 ms after output stops, and with each key. If the program stops asking first, drop the line, so half a password never reaches the next reader.

### Current Linux limits

- A session is an in-memory PTY, a screen model and bounded history. The directory is local to the account service. Each login gets a PAM worker. It keeps the environment and file mode mask that PAM and the account set. A terminal keeps its original worker alive until it ends, even if the viewer changes network. The user manager must remain running. Neither a service restart nor a reboot preserves sessions.
- Sessions use fresh connections. There is no shared command helper in the input path. New work has a one-hour connection limit. An existing terminal can continue to fetch history while its connection and account permission are valid.
- A new terminal starts the account's login shell. On close, the shell gets a hangup and up to one second to exit before it is killed.
- Up to 16 sessions per account service, eight viewers per session, 200 rows, 500 columns and 40,000 cells per view. A larger window uses its top left part. A connected viewer controls the PTY if it was the last to attach or reclaim input. A viewer can have eight normal frames in flight with a threshold of 8 KiB. Allow up to ten and a threshold of 16 KiB for input and exit. A large snapshot can exceed the threshold once. Wait for receipts before sending more. Drop a viewer whose window stays full for 15 seconds.
- Send nothing that the other side can work out. Keys, receipts and updates carry no numbers. The stream keeps them in order, so both sides count. Only a datagram copy has to name its view, which takes one byte. A field that has not changed since the last update is not sent. The last picture travels with the exit code, and the reply to an open request with the first picture.
- Pace busy screens at five updates per two round trips, clamped to 19 through 120 ms apart. The lower limit gives about fifty pictures a second. Start from the round trip that the QUIC handshake measured. Later, only a receipt that came by itself measures the link, because one that waited for a key says when the user typed. The interval can grow by a quarter for each receipt, so that one lost packet does not slow down the next five pictures. Over TCP there is no handshake time, so the first receipt sets it outright. An idle screen can send at once. So can the answer to a key the viewer could not draw, once the program has drawn something after that key. What was already waiting to be sent does not count as an answer. A change in how the program reads keys goes at once too, so that letters stop being drawn at a password prompt. So can a new shell prompt, because the bare new line after Enter would otherwise use up the turn and make the prompt wait for the next one. Hold that bare new line for half a turn, up to 20 ms, so that a quick command's prompt can share its update. Don't hold it when the new line leads to a hidden line. Echoes of letters that are already on the viewer's screen wait a quarter longer, and the echoes of letters that arrived together share an update. A new program gets up to 50 ms to draw something before the viewer gets a blank picture. While a program marks its picture as unfinished (synchronised output, mode 2026), wait up to 100 ms for the rest.
- Count receipts cumulatively. A key says how many frames were drawn since the last receipt, which usually makes a separate one unnecessary. Send one by itself after four frames or more than 2 KiB, which is before the window can fill. Do the same once after a display sample, and for the first frame over TCP, where there is no handshake time to start from. The transport confirms its own packets after four of them or 160 ms, so that the confirmation can travel with a key or a picture.
- Hold letters that are already drawn and letters that can't appear before the shell's next prompt. Everything else goes at once and takes the held letters with it, so Enter never waits. Unseen letters go twice per round trip. Drawn letters wait one round trip, up to 250 ms. When the last three echoes in a row added those letters to the screen and nothing else, the program is only echoing and has nothing to say about them yet. Drawn letters can then wait 500 ms. A completion menu, a hint or a search box goes back to one round trip at once.
- The host writes each letter separately and leaves 10 ms between letters the viewer has drawn, because some programs treat a burst as a paste. A shell at a known prompt does not, so there the gap is left out. Letters that arrive right behind Enter wait for the next prompt, for up to 50 ms. Otherwise the kernel echoes them between two prompts and the shell draws them again.
- Screen patches replace rows, copy a run of rows from the last ordered screen or replace the middle of a row. An edit in the same style as the text before it carries no style. The state around the picture travels as a list of the parts that changed, and a counter as how much it grew. Updates are counted and not numbered, because the stream keeps them in order. Compress anything over 40 bytes when that makes it smaller. Snapshots and patches have independent compression dictionaries. Using the last picture as a dictionary would save more, but the size of an update could then show whether it repeats something already on the screen, such as a password.
- Each update says how many lines have scrolled off since the last one and how many of them were not at the top of that picture. The viewer adds the ones it knows to scrollback itself. The rest uses another stream at a lower priority on QUIC, up to 256 plain text rows or 24 KiB per page. A request stops at the next 128 known lines in a row, or where the known lines reach the end. Fetch across shorter runs, because each request costs a round trip. Retain up to 4,096 rows or 2 MiB. On exit, allow eight seconds for outstanding history and tell the user about missing rows.
- On a QUIC path with at least 25 ms estimated round trip, three lost packets and at least 2% cumulative loss reported by the sender, allow [QUIC DATAGRAM](https://www.rfc-editor.org/rfc/rfc9221.html) copies of small input that is not on screen yet and of its screen responses. Cap a copy at 512 bytes, input at 16 bytes, lead at eight records and rate at one per 24 ms per direction. Delay the copy 12 ms to separate it from the original packet. Both copies use the authenticated connection. Losing the optional datagram has no effect on correctness.
- When there are pending changes and the window is full or the change is urgent, check the oldest unacknowledged frame. Urgent changes only count when a key came without the receipt for an update that is more than four pacing intervals old. After the greater of 400 ms and eight pacing intervals, allow a complete display sample of up to 1,100 bytes at most once per 180 ms. Number each sample and include the last ordered frame number for that view. Apply earlier ordered updates to the saved base and acknowledge them without repainting. Send a further ordered update even for an empty patch. Until that update overtakes the sample, allow the same small key copies without waiting for a loss estimate. TCP uses the reliable path throughout.
- The host samples the terminal state when it reads output. The input count says how much input was already written to the PTY. It does not prove that the program processed it. A fresh shell prompt needs Bash or Zsh in the foreground, a visible cursor on the primary screen, bracketed paste and an `ECHOK` flag that is still set. Bash clears that flag for `read -es`, which otherwise looks the same as a prompt. The prompt only counts once its text is drawn. A shell turns its line editor on first, and a letter shown in between would land at the start of the line. Fish reads hidden input with its own editor, so there a letter has to echo first. The host can echo any prefix of the letters it was sent. Accept each prefix. Enter, other control input and paste stop prediction but leave the text already on screen until the host draws the result, so a typed command never blinks out. Nothing typed after that key is shown until a later letter echoes. A new context or a mismatch discards the overlay. The client never commits a prediction to the host screen.
- Check a quiet link only when someone could be waiting for it. Any packet from the host counts as an answer, including the transport's own confirmations, and looking for those sends nothing. After a key or new output, ask after three seconds of silence, then after six, twelve and every 20. At a shell prompt nothing is due, so go straight to 20 seconds, which is still inside the half minute after which a router can forget a UDP connection. Over TCP the kernel's keepalive does that job at a prompt, every 20 seconds and then every two. If nothing answers for four seconds, start reconnecting. A dead link is then noticed after seven seconds in use, and after about 25 at a prompt. A machine that slept for more than 30 seconds reconnects at once, because the host has given up by then. On Linux, monitor address and route changes. Reconnect early only when the kernel would use a different local source address or it loses the route. Discard local input while reconnecting except for the detach shortcut. Reset local input modes before applying the new snapshot, including mouse capture that may have ended while offline. Repaint row by row. Clearing the whole screen pushes it into scrollback in some terminal emulators. A clean detach waits up to one second for earlier input to reach the PTY. A timeout is reported as unconfirmed. When the program has ended there is nothing left to wait for.

### Known gaps

- A raw program that echoes a letter and then hides the next one, with no other sign, shows the first hidden letters until the host reports back. Mosh does the same. A masked field that draws a mark for each key is safe.
- OpenCode moves a long word to the next row in a way that can leave up to ten letters in the wrong place for one round trip, the first time a line wraps.
- An update waits for every open terminal on that host to end. A live shell can't move to the new version.
- During a paste of more than 1 MiB into a program that is not reading, the local Ctrl-] shortcuts can stop responding.
- An automatic reconnect takes control and window size back from a device that attached in the meantime. Ctrl-] then `t` returns them.
- A narrower window cuts long lines and does not wrap them again. Line drawing through `ESC ( 0` is unsupported, so the host asks ncurses for Unicode borders.
- The listener address of an installed service cannot be changed later.
- Domain names, completion, `doras name`, `doras config`, `run --keep` and messages about a slow login step are in the spec and not in the build.
- Over TCP all streams share one connection, so a lost packet delays keys behind history.

These are the implementation requirements for the interactive part of step 3. The goals below also cover future work.

## Decided

- Called `doras`. Public, experimental and unaudited.
- An independent terminal and command protocol.
- Keep the familiar destination and shell syntax. Give agents a separate literal argument mode.
- Native install, pairing and use work without OpenSSH. The user only needs to type `doras` even for a legacy host.
- Build for both people and agents in their existing terminals.
- Login by password, key, either, both, or neither, chosen per machine.
- Any address works: IP, domain, Tailscale name or device name.
- Linux first. macOS and Windows should build, and stay marked untested until someone runs them.

## Product and protocol

### Compatibility

- `doras [options] [user@]host [command]` selects an account. `doras -- host` disambiguates a host named like a subcommand. Command words here form one shell string. Use `doras run` for direct argv.
- Existing machines can use the installed OpenSSH client as an optional compatibility adapter. It reads the original config, keys, agent and host policy. Native setup and connections work on machines with no OpenSSH programs, keys or config. Never silently ignore a flag, a jump, a restriction or a host check. Either implement it, pass the whole compatibility call unchanged or fail.
- Machines on your tailnet or already in your ssh config work by name, with completion. More than half of the hosts typed by hand today are raw IP addresses.
- One name can have several addresses. On first contact use one explicitly chosen address and a trusted pin. After pairing, `doras address box ADDRESS:PORT` adds a route to the same identity. A mismatched address loses the race. Warn if none presents the trusted key. Only the winner receives a login proof.
- `doras name add box 203.0.113.7` names a temporary machine, so its address is typed once.
- Use the adapter for an unpaired destination, an explicit `--compat` call or a legacy tool protocol such as an SFTP subsystem request. Say so on stderr when that is a terminal, and otherwise print only what ssh prints. `run` never falls back. Never retry a command after sending it.
- A pinned host never goes to ssh by itself. `doras fallback box` allows it for one pairing, for options without a native form and for a host where no doras answers. Before saving that, log in both ways and compare the machine ID, the boot ID and the uid. Always print the reason when nothing answered. A refused login, an unconfirmed request or a different identity at the address is an error and not a reason to fall back. Pass the call unchanged behind two options of ours, because ssh keeps the first value: the paired account and `StrictHostKeyChecking=yes`. Somebody who blocks the port can force the fallback, so it must not accept an unknown host. With a `ConnectTimeout`, the native attempt gets half of it.
- A link to the program named `ssh` takes only what ssh takes. Look past such links when starting the real client.
- The compatibility path needs `-G` for git's probe, `--`, `-o SendEnv=GIT_PROTOCOL`, `-p`, `-F`, `-i` and `-s sftp`. Use the host's configured SFTP subsystem. Verify clone, fetch and push on a non-default port, `rsync -e doras`, `scp -S doras` with and without `-O`, and `sftp -S doras`. Plain scp still uses its own default client. Native file transfer comes in step 4.
- On a paired host, `-t`, `-T`, `-n`, `-l`, `-v`, `-q`, `-a`, `-x` and `-C` work natively, before or after the host. So do the `-o` options that agents put on most calls. `BatchMode`, `StrictHostKeyChecking`, `ServerAliveInterval` and `ServerAliveCountMax` ask for what a native login does anyway: it never prompts for a command, checks the pin every time and watches the link. A looser value doesn't loosen it. `LogLevel` up to `INFO`, `NumberOfPasswordPrompts`, `ClearAllForwardings=yes` and `no` for `ControlMaster`, `ForwardAgent`, `ForwardX11`, `PasswordAuthentication` and `KbdInteractiveAuthentication` are what it does already. `UserKnownHostsFile`, `HostKeyAlias` and `UpdateHostKeys` say how ssh looks up its own host key, which a pinned host never uses. `ConnectTimeout` sets the deadline. `ConnectionAttempts` tries again a second after nothing answered, each time with that deadline, and never after a refusal or once the request is sent. With the fallback on, one native attempt is enough and ssh does the waiting. `ControlPath=none` asks for a fresh connection. `-C` and `Compression` ask for speed and don't change what a command sees, so they are accepted and commands stay uncompressed. Redirected stdin with no command runs the login shell on a pipe, as ssh does. A `-t` without a terminal on stdin gives the same notice as ssh and uses pipes. `-tt` without one, or with the output redirected, needs a raw remote terminal and has no native form yet. Refuse other legacy options by name, with a pointer to `--compat` and `doras fallback`.
- A command gets the environment an ssh login on that machine would have. Read `/etc/environment`, `/etc/default/locale` and `/etc/locale.conf`, then what the PAM session sets, then PATH from the login shell. sshd's own PAM service usually reads those files and the fallback one doesn't. Without them dates and sorting change and programs in `/usr/sbin` go missing. Set `SSH_CONNECTION` for every session and `SSH_TTY` in a terminal, because prompts, editors and login tools use them to notice that they run on another machine. Terminals and the ssh form of a command also get `SSH_CLIENT`, which makes Bash read `~/.bashrc` for that command as it does under sshd. `run` goes without it to stay exact. A reattached terminal keeps the values it started with, as under tmux.
- Pass the shell's bare name as `$0`, because bash starts its error lines with it. When the local reader of a command's output goes away, as `head` does, close that pipe on the host and nothing else. The program that writes to it gets a broken pipe, the rest of the command still runs and its exit code comes back. Never cancel the command for it. When both streams have something to send, output goes first and the error right behind it, as with sshd, so that `2>&1` keeps a sensible order. If the two go to different places on this side, write the error first, because rsync stops its transport as soon as the output says it failed.
- Full-screen programs work on a new host with no setup. The host side draws the screen itself, so programs there always see a terminal type they know.
- Output from a command without a terminal is passed through byte for byte, with the real exit code. A command killed by a signal returns 128 plus its number, where ssh returns 255 for that and for its own failures alike. Screen sync never touches it.

### Login

Each machine chooses which methods it accepts. They can be used alone or together:

| Method | What you need | Notes |
| --- | --- | --- |
| Key | A paired device key or an explicitly enabled existing key | A new installation trusts no existing keys implicitly |
| Password | The machine's normal user password | Checked by the system, PAM on Linux |
| Neither | To be on your tailnet as yourself | The host asks its own Tailscale service who is connecting. Off until you turn it on and list who may log in as which user |

Default to paired keys only. Tailscale and password are separate opt-ins. Require explicit permission before widening a login policy. Later settings cover any one method or key and password together. Password support requires per-source limits.

- The first native installation serves the account that owns it. A machine can have several accounts, each with its own listener, key and policy. Pairings are indexed by account and name, so `doras alice@box` and `doras bob@box` can use different endpoints. A client cannot select a different uid on an existing connection. Keep privileged login under the machine's existing policy until there is a separate, reviewed privileged service. Never run the shared network parser as root.
- Apply the [PAM account and session checks](https://www.man7.org/linux/man-pages/man3/pam.3.html) to every native login, including Tailscale. If the account check, session setup, user lookup or policy check fails, refuse the login. A future system service must hand each login to a separate process running as the selected user, with only explicit accounts allowed and root disabled by default.
- For existing keys, enforce every [authorised key option](https://man.openbsd.org/sshd.8#AUTHORIZED_KEYS_FILE_FORMAT) or refuse that entry. This includes forced commands, source restrictions, expiry, certificates and `restrict`. Never flatten permissions during migration. Do not copy or replace the old server's key files or assume its login rules.
- Accept keyless Tailscale only on a Tailscale TCP listener. Match the kernel peer to the host's [WhoIs response](https://tailscale.com/docs/concepts/tailscale-identity) and a configured user. Reject tagged devices, proxies, unknown owners and failures. No address or identity sent by a client is evidence.

After a password login, doras offers once to remember the device by making a key for it. This is optional and can be turned off. `doras devices` lists and removes remembered devices.

Things ssh gets wrong here that doras should not:

- It offers the key that worked last time first, so a full agent does not cause "too many authentication failures".
- A locked key is reported as a locked key, not as "permission denied".
- A changed host key shows the old and new fingerprints and when the old one was first trusted. Require a newly verified address and `doras pair --replace` to replace it.
- Agent forwarding is off by default and never inherited. When enabled, identify the requester, destination and user locally. Refuse unparseable requests, detached clients and batch prompts. Confirmation needs a local-only chord.
- If login takes more than two seconds, it says which step is slow.
- If a browser check is needed, the link gets its own line and the connection stays up while you do it. By default only ask when stderr is a terminal and /dev/tty opens. Batch mode fails at once with a clear error. Explicit batch settings and the compatibility client's own prompt rules take precedence.

TLS authenticates the host. The device signs a domain-separated login containing the [TLS exporter](https://www.rfc-editor.org/rfc/rfc9266.html), pinned host identity and user. This is application authentication. Never use an agent as a generic signing oracle. Unsupported agent, destination-limited and hardware keys stay on the compatibility path.

### Setting up a machine

- On the machine, `doras install` starts a user service. It defaults to loopback. `--foreground` skips the systemd installation. The public pairing address carries the account, socket address and host pin. The client verifies that pin before sending the code. A new code invalidates the last one. Expire it after 120 seconds or the first attempt and keep it out of argv, history and service logs.
- `doras update host` puts the client's build on a paired host over the login it already has. It never replaces a newer version or a build for another platform. The new program must start there and accept the existing setup before it takes the old one's place. The running service notices the new file, waits until no terminal is open and no request is running, and then switches to it in place with the same process ID. Open terminals keep the old version until they end.
- A terminal on an older host shows a note, and Ctrl-] `u` updates the host from there. If the two versions can't open a terminal together, `doras host` offers the update before it opens one.
- The first reply after login carries the host's version, its terminal version and the first 12 characters of its program's fingerprint, which are only there to tell builds apart. Commands and `doras update` must keep working between terminal versions. A change that breaks them needs a new ALPN name and a clear message on both sides.
- From another device, `doras install user@host` may use an existing trusted login once. Preserve host checks, refuse unknown keys and require a deliberate enrolment. Existing logins, shell processes, access files and server settings stay as they are. Switch future commands only after a native login succeeds.
- `doras config` changes login methods and addresses, locally or with `doras config host`.
- A machine that will never have doras, such as GitHub or a college lab, is still reached by typing `doras`. It speaks plain ssh there and says so in one line.

The host gets a dedicated signing key. Pairing pins its public identity out of band or through the trusted migration channel. A changed pin requires explicit replacement. No password or enrolment code goes to an unverified host.

### Transport

- QUIC over UDP and TLS over TCP share a port. QUIC gets a head start of 200 ms. Then connect over TCP and hold its TLS handshake for one measured connect time, bounded to 12 to 300 ms. A working QUIC route usually needs neither. Close an unused TCP attempt with a reset, which is one packet and not three. Disable path MTU probes for short commands.
- For automatic terminal open and attach, if no handshake has won after that wait, start one further QUIC handshake on the same address. Give it a quarter of the wait (3 to 75 ms) before starting TCP TLS. Stop all competing attempts once one pinned handshake succeeds. Only the winner receives a login proof. This limits the effect of losing the first QUIC flight without waiting for the [initial probe timeout](https://www.rfc-editor.org/rfc/rfc9002.html#section-6.2.2). Forced transports, pairing, command connections and TCP-only identity policies do not use this retry.
- Both transports require TLS 1.3, a pinned [raw public key](https://www.rfc-editor.org/rfc/rfc7250.html), and [X25519MLKEM768](https://docs.rs/rustls/latest/rustls/crypto/aws_lc_rs/kx_group/static.X25519MLKEM768.html) as the only group. Use quinn without its default features and rustls with aws-lc-rs. Refuse a classical-only peer. Host and device signatures are Ed25519.
- Disable early data, resumption, server session storage and tickets. No home-made encryption. TCP fallback keeps authentication and command semantics, but shares loss and congestion across its streams.
- After TLS verifies the host, send the login proof on the first stream. The next stream can carry a request while the host checks the proof. Only accept that stream once identity, PAM and the session worker are ready. Each additional command uses its own bidirectional stream. TCP uses yamux. It writes a header and its data separately, so collect them until it flushes. Otherwise each message takes two packets.
- Leave out what these connections don't use. Connection IDs have no bytes, because the client reconnects with a fresh login when its address changes and never migrates. Congestion marks (ECN) are not counted, because each confirmation would carry three more numbers. Without connection IDs a peer that has forgotten the connection can't say so, which is why the client looks at the sleep clock itself.
- What stays is required. TLS and QUIC add at least 16 bytes of authentication and about ten of headers to each packet, and UDP and IP another 28. The handshake is about 6 kB, mostly from the post-quantum key exchange and the full-size first packets that [QUIC demands](https://www.rfc-editor.org/rfc/rfc9000.html#section-8.1) so that a server can't be used to flood somebody else.
- On a normal disconnect, let the transport send its close packet before the client exits. Close the account's PAM session on the host. A lost close packet or an abrupt client exit still relies on the idle timeout.
- Typing, screen, scrollback, forwards and files travel separately, so a download cannot hold up a key press.
- Someone who can record the traffic sees when keys are sent, though not which ones. Passwords are the case where that matters, and hidden lines are already sent whole. Don't hide the rhythm of ordinary typing. OpenSSH does it with a fixed 20 ms clock and fake packets, which costs delay and several times the traffic. A random delay is weaker, because it averages out over enough keys. Mosh hides neither. Say so plainly in the README.

### Screen

- The host keeps the real screen in a terminal engine.
- Track a common base for each view. An ordered stream can use an earlier in-flight base within a bounded window. A lossy path must use a confirmed base, with a snapshot available to recover.
- There is no fixed frame timer. A quiet terminal sends at once, a busy one sends as fast as the link drains.
- Lines that scroll off go into your terminal's own scrollback, at low priority.
- Pass only known-safe escape sequences to the local terminal. Count and report the rest. Never forward clipboard reads or terminal queries that send replies.

### Typing

- Draw eligible keys locally, then correct them against the host. No fixed 16 ms screen delay. Keep a way to turn prediction off immediately.
- The replay in `src/predict.rs` runs the real screen model and prediction over the recordings in `tests/recordings`. It must show at least the stated share of keys at once and no more than the stated number of wrong guesses for each program.
- Carry the input count and terminal mode with the same update as the screen. Canonical mode with ECHO off means hidden input. Even with ECHO on, a kernel echo does not authorise prediction of the next prompt. Clear trust on mode changes, Enter, Escape, controls and unpredicted output on the cursor row. Only a fresh application echo or a fresh shell prompt can restore it.
- Any visible private input or wrong guess in either `secret` or `typeahead` blocks a release. The replay cannot establish the safety of arbitrary raw-mode fields. A masked field that draws the same mark for every key must never earn trust.

### Sessions

- The session lives on the host and survives sleep, a new network and a client crash.
- On Linux, react to a change in the source address selected for this connection. Leave unrelated interface changes alone. Fall back to an application heartbeat when address notifications are unavailable. Reconnecting is automatic. `doras ls` lists sessions and `doras attach` returns to one.
- A reconnect always uses a fresh authenticated handshake. Only the public session ID and the last confirmed history offset are needed from the previous connection.
- A user scope alone does not ensure survival after logout. Check the user manager and lingering, explain any limitation and never change logout policy silently. Test after the last login ends.
- When agent forwarding is implemented, its socket should keep a fixed path so `git` still works after you return.
- Attaching from a second device takes over the window size. The first one stays connected and can take it back.
- A stalled terminal viewer is dropped. Non-terminal streams apply backpressure without losing bytes.
- The client always restores your terminal, even after a crash or a drop.
- When the link goes quiet, a status line says how long for. The keys to leave always work, even on a dead link.
- A shell left detached and idle is closed after a limit you can change, so dropped connections do not pile up. One that is still running something, or has stopped or background jobs, is kept.

### For agents

Agents almost never open a terminal. About 99% of their ssh calls run one command and leave, so screen sync does nothing for them. They need commands to start fast and fail clearly. Figures are in `research.md`.

| What they do now | What doras does |
| --- | --- |
| Log in from scratch each time | Share one connection per login for 3 minutes idle and at most 1 hour of new commands |
| Add `BatchMode` and `ConnectTimeout` by hand | Native commands never prompt. Allow 5 seconds to connect by default |
| Fight quotes inside quotes | `doras run host -- cmd args` delivers each argument exactly as given. Plain `doras host "..."` keeps ssh's behaviour |
| Hit "command not found" | Use a clean login environment. Load PATH from the login shell for the first command, without mixing profile output into command output. A new terminal is a login shell already and does not wait for this. Interactive-only tools may still need an explicit path |
| Start with `cd` | `doras run --cwd /path host -- cmd` |
| Pipe in a script | `doras run host --script file.sh`, or `--script -` for stdin |
| Run `uptime` before a heavy job | `doras status host` gives load, memory and disk in one call |
| Miss a failed connection because the command ended in a pipe | Prints the failure on its own clearly marked line, even when the exit code is lost |
| Guess whether ssh or the command failed | Says which one failed, why, and what to try. `--json` for tools. ssh's exit codes stay the default |
| Leave commands running after a timeout | Stop on disconnect or cancellation. Aim for under 2 s on an intact link, and detect a lost peer within 60 s. Use a systemd scope where available. A process group alone misses children that start a new session |
| Hang after the command finished | `run` drains to EOF or 200 ms of quiet after exit. Explain any inherited pipe and drain late writes separately. Plain shell commands wait for EOF |
| Lose the rest of a loop's input | `doras run` reads input only with `--stdin` or `--script` |
| Lose long jobs when the connection drops | In step 3, `--keep` and `attach` retain up to 64 MiB per job, then block the writer. Retain the exit status for 24 hours |

Use the resolved host, pin, port, account, identity, login method, transport, jump path and trust policy for connection sharing. Keep the socket in a 0700 runtime directory and check peer uid on both sides. A touch, confirmation or second factor disables sharing by default. Never inherit stdin, cwd, environment overrides, tty or forwarding from the first caller. List and close shared connections locally.

Give each request a random 128-bit id. Reserve it on the host before execution. Never replay a command after a disconnect. Allow `doras result host ID` by the same identity. Keep at most 32,768 records in memory. Running entries stay until completion. Completed results expire after ten minutes. If the service restarted or the outcome cannot be confirmed, return unknown. A failed connection and a remote exit of 255 have distinct machine-readable results.

The first reply doubles as a check of a shared route. If it misses the start deadline, retire the helper for new calls and return the original id. Do not apply a startup deadline to a command already running. A separate command timeout is optional. A command connection sends a keepalive after 20 seconds of silence and gives up on a missing peer after 30. Only the client sends them.

Put a short command's whole story in one packet. Hold the started event for up to 20 ms and a small piece of output for up to 2 ms, and send what is there together. Closing a finished stream can wait for the next request.

Use data frames up to 32 KiB and a 16-frame input window. Return input credit after eight writes. Keep reading cancellation even when stdin is blocked. Backpressure from a local pipe must never prevent timeouts. On Linux, [waitid with WNOWAIT](https://man7.org/linux/man-pages/man2/wait.2.html) keeps the process group identifiable while output drains.

Start each command with room for 24 KiB of output. Return credit after consuming a third of the window. No extra receipt is needed for a small result. Measure a full window before growing the allowance, up to 1 MiB. A sender waiting for credit is backpressured. Do not count this time as quiet output after exit.

### Markdown and HTML

- `doras show notes.md` draws Markdown in the terminal.
- For HTML it shows a readable text version and offers to open the real page in your local browser through the same connection.
- Comes after everything above.

## Targets

Same script and link as `research.md`: 100 ms round trip, 120x40.

| | ssh | mosh | doras target |
| --- | --- | --- | --- |
| New connection, run a command | 11 round trips | not measured | 4 or fewer |
| Full redraw, scrolling | 327 KB/s | 10.6 KB/s | 15 KB/s or less, scrollback included |
| Typed key visible, predicted | 116 ms | not measured | under 20 ms |
| Host echo p95, 5% loss | 374 ms | 266 ms | 266 ms or less |
| Ctrl-C in a flood, 5 Mbit/s | 1754 ms | 125 ms | 200 ms or less |
| Second command to the same login | 212 ms with ControlMaster | not measured | 1 round trip plus the command |

The [Linux terminal results](research.md#linux-terminal-results) meet the interactive rows, at a shell prompt and inside programs that draw their own input.

Also measure commands over a constrained mobile link with stated delay, loss and rate. Report cold, shared and failed calls. Signal bars do not define a reproducible link.

The [Linux command results](research.md#linux-command-results) include separate delay-only trials. With no added loss, a fresh command took about two round trips over QUIC and three over TCP. A second command took one on either transport. These figures exclude local processing time.

## Order of work

Two separate things need proving: the terminal for people and the command path for agents.

1. Record real agent sessions and prototype full-screen typing against them. Keep the password fixtures as release checks.
2. The doras service, transport, host identity, key and Tailscale login, install and pairing. Then shared `doras run`, shell commands and the optional migration adapter. Measure the 4 round trip target.
3. The full terminal: screen sync, typing, reconnecting, sessions, scrollback.
4. The rest of SSH: copying, forwards, jump hosts, git. Many small files go as one stream, not a round trip each.
5. Clipboard images, Markdown and HTML.
6. Password login, macOS and Windows checks, outside security review.

Until step 6 is finished, the service listens only on private and Tailscale addresses, and the README says it is unaudited.

## Constraints

- No telemetry.
- Apache-2.0. mosh and quic-ssh are GPL, so we can learn from them but not copy code.
- Rust for memory safety, mature QUIC and TLS libraries and predictable latency. Keep the network listener unprivileged. Most interactive delay is network time.
- "Full replacement" means the SSH features found in the usage scan plus those listed here, not every OpenSSH option.
