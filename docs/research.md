# Replacing SSH for interactive work: research

30 December 2026. The project is called doras.

## Short version

OpenSSH carries ordered channel data over TCP. An interactive program can redraw thousands of bytes to change one counter. When the link falls behind, the client can spend seconds rendering screens that are already out of date. With ordinary remote echo a letter also needs a round trip before it appears.

[Mosh](https://mosh.org/) showed how to synchronise the visible state and predict local edits. The [paper](https://mosh.org/mosh-paper.pdf) explains its design. Doras combines a host-side screen model with a separate bounded scrollback stream, a native login, a TCP option and byte-exact commands. The tests below measure where each approach works well.

## Earlier OpenSSH and Mosh baseline

Stock OpenSSH 10.2 and mosh 1.4.0 between two network namespaces on a small Linux box, 100 ms round trip, 120x40 terminal. mosh prediction was off, so echo times are the real transport. One run each with `bench/bench.py`.

| | ssh | ssh -C | mosh |
| --- | --- | --- | --- |
| Connect and run `true` | 1186 ms, about 11 round trips | 1187 ms | not measured, it logs in over ssh |
| Packets in the 4 s after one keystroke | 139 (239 in an earlier run) | 167 | 11 |
| 60 fps full redraw, only a spinner changes | 326 KB/s | 187 KB/s | 2.6 KB/s |
| 60 fps full redraw, content scrolling | 327 KB/s | 189 KB/s | 10.6 KB/s |
| Program that only redraws the spinner | 10 KB/s | 10.5 KB/s | 2.6 KB/s |
| Key echo p50 / p95, no loss | 116 / 127 ms | 114 / 128 ms | 110 / 158 ms |
| Key echo p50 / p95, 5% loss | 172 / 374 ms | 155 / 309 ms | 114 / 266 ms |
| Ctrl-C during a flood, 5 Mbit/s | 1754 ms | 881 ms | 125 ms |

The redraws are synthetic, not a recording of a real agent. The link had a deep buffer, which makes the Ctrl-C case worse for ssh.

## Linux command results

The x86-64 Linux release build (Rust 1.99.1) and OpenSSH 10.2p1 ran `true` across the same isolated virtual link. Each sample started a fresh client process. A new doras connection includes starting the local helper. Reuse compares that helper with a live OpenSSH ControlMaster. Each number is the median of nine calls, in milliseconds.

| Link | doras new | OpenSSH new | doras reused | OpenSSH reused |
| --- | ---: | ---: | ---: | ---: |
| Local virtual link | 33.1 | 86.3 | 5.3 | 9.3 |
| 100 ms round trip | 234.1 | 1,177.1 | 106.0 | 209.9 |
| Simulated mobile | 935.0 | 3,736.4 | 314.0 | 633.5 |

The mobile profile adds 150 ms in each direction, 128 kbit/s up, 384 kbit/s down and 1% packet loss each way. Signal bars do not define a network profile. These tests cover a tiny command after pairing. They say nothing about the time to upload the installer, key echo, a full-screen editor, a real phone or a network handover.

All 216 timed calls succeeded, including separate runs forcing each transport. Automatic selection used QUIC throughout. On the mobile profile, forcing TCP took 1,121.8 ms new and 320.6 ms reused. The [raw samples](../bench/commands.jsonl) include byte counts from the server interface. Those can include late packets from a previous call. For a reused mobile call the median counts were 100 bytes up and 77 down with doras and 440 up and 556 down with OpenSSH. A receipt that leaves after the call has ended is not in either figure.

The [lab](../bench/commands.py) uses throwaway accounts, a permissive PAM policy for doras and public-key login with PAM disabled for OpenSSH. The two programs launch the command differently. OpenSSH runs a shell command and doras invokes the program directly with JSON reporting enabled. The profiles ran one after another on a shared machine with four logical CPUs. An earlier build on a busier run took 422.6 ms to start a fresh command on the 100 ms link. A 400 ms wall-clock budget can still be missed.

### Cost of network delay

In [nine more trials](../bench/round-trips.jsonl), the lab rotated through 0, 100 and 300 ms of round-trip delay without adding loss or rate limits. Each trial measured a new and a reused connection over both automatic selection and forced TCP. Subtract the local time from the 300 ms time within each trial, then divide by 300 ms. The median gives the extra time expressed in round trips.

| Transport | New | Reused |
| --- | ---: | ---: |
| Automatic, QUIC in every trial | 2.00 | 1.00 |
| Forced TCP | 3.00 | 1.00 |

Both meet the four-round-trip target on this link. Local startup and retransmissions still count towards the time the user waits.

### Cancelling a large output stream

On the mobile profile, the client interrupted a continuous stream after reading 24 KiB. The lab timed the remote process exit using a Linux pidfd, waited for the client to exit, then ran `true` on the same connection. Five trials per case. The next-call median includes successful calls only.

| Build and transport | Remote stop | Next call | Next calls completed |
| --- | ---: | ---: | ---: |
| [Previous window](../bench/pressure-before.jsonl), QUIC | 164.4 ms | 1,172.1 ms | 4/5 |
| [Current window](../bench/pressure.jsonl), QUIC | 163.3 ms | 459.1 ms | 5/5 |
| Previous window, TCP | 172.6 ms | 4,863.9 ms | 5/5 |
| Current window, TCP | 167.5 ms | 514.8 ms | 5/5 |

The main gain was how soon the next command could finish. One earlier QUIC call timed out after five seconds. The current build limits the first burst to 24 KiB and grows the allowance as output drains. TCP took up to 547.4 ms to stop in an earlier run and 167.8 ms in this one. This measures a process interrupt. Interactive Ctrl-C and redraw under load still need their own tests.

The smaller initial window can slow down bulk output. In a separate spot check over a 100 ms, 100 Mbit/s link, two 2 MiB QUIC reads took 1,231 and 638 ms with the smaller window, compared with 1,031 and 391 ms before. With TCP they took 1,046 and 810 ms, compared with 864 and 547 ms. Two reads are too few to estimate sustained throughput. Measure file transfers separately before setting their window.

### Login and migration checks

In a disposable Linux environment, two accounts installed separate services through an existing trusted login. Both original logins continued to work. After stopping the old server, each account still ran commands on a new and a reused native connection. A bare alias was ambiguous. Revoking the second account's pairing left the first usable. An unknown host key stopped installation. A root login refused by the existing server stayed refused through the adapter.

The host's `pam_unix` account check refused a new login after account expiry. With systemd user scopes, cancelling a job also stopped a child that had started a new session. The compatibility tests covered Git clone and fetch on a non-standard port, both SCP modes, SFTP and rsync. Git push was not exercised. A separate native run masked the OpenSSH client, key generator and server before setup. Pairing and commands still passed.

The native check also observes PAM session lifetime. Before the fix, a direct QUIC call could exit before its close packet was sent. The old build left eleven workers after pairing, six direct calls and four shared connection closes. The new build left none after one second in the same local test. An abrupt exit or lost close packet can still leave the peer waiting for its timeout. See [Quinn's connection close behaviour](https://docs.rs/quinn/latest/quinn/struct.Connection.html#method.close).

Run the [verification commands](../README.md#verify) to reproduce the native checks, single-account systemd migration and timing experiments. The two-account migration used a separate private harness. No live fleet accounts were changed.

## Linux terminal results

Doras, Mosh 1.4.0 with its default adaptive prediction and OpenSSH 10.2p1 ran real interactive programs across the isolated virtual link on 30 December 2026. Each client drew into a 120x40 pseudo-terminal and a libvterm emulator read the result. Every time below runs from the local key or launch to the moment the right text was visible in that emulator. It is the median of five runs, or three with no added delay and for the mobile log. All three open the account's login shell. The [raw samples](../bench/terminal.jsonl) hold every measurement.

The mobile profile is the one used above: 300 ms round trip, 128 kbit/s up, 384 kbit/s down and 1% loss each way.

| Simulated mobile link | doras | Mosh | OpenSSH |
| --- | ---: | ---: | ---: |
| First shell prompt | **0.95 s** | 4.96 s | 3.99 s |
| Letters visible in under 20 ms, steady typing | **200 of 200** | 165 of 200 | 0 of 200 |
| The same in a raw program | 195 of 200 | 190 of 200 | 0 of 200 |
| The same, three commands with a typo and no pauses | **179 of 220** | 45 of 220 | 0 of 220 |
| Enter to the next prompt in those commands | **317 ms** | 442 ms | 349 ms |
| Key in the shell or a raw program, no prediction | 316 ms | 324 ms | 326 ms |
| 2 s full redraw finished | 2.41 s | 2.35 s | 13.48 s |
| Key during that redraw | **308 ms** | 468 ms | 6.82 s |
| Traffic for the full redraw | **3.0 kB** | 4.0 kB | 671.7 kB |
| Traffic for a redraw of a few rows | **4.0 kB** | 4.3 kB | 45.9 kB |
| Traffic for scrolling output | **5.9 kB** | 10.7 kB | 665.2 kB |
| Traffic for 40 letters | **2.1 kB** | 5.4 kB | 44.5 kB |
| Traffic for the three commands | **3.9 kB** | 7.5 kB | 60.0 kB |
| Fresh screen after the address changed | **1.30 s** | 2.13 s | no reattach |
| Fresh screen after 1.5 s of silence | 289 ms | 254 ms | 1,146 ms |
| Lines of a 120-line log kept locally | **120** | 39 | **120** |
| Traffic for that log | **5.4 kB** | 6.3 kB | 49.0 kB |

| Other links | doras | Mosh | OpenSSH |
| --- | ---: | ---: | ---: |
| 100 ms, first shell prompt | **251 ms** | 1,583 ms | 1,211 ms |
| 100 ms, three commands, keys under 20 ms | **205 of 220** | 70 of 220 | 0 of 220 |
| 100 ms, Enter to the next prompt in those commands | **105 ms** | 143 ms | 113 ms |
| 100 ms, traffic for those commands | **3.2 kB** | 17.1 kB | 61.0 kB |
| 100 ms, traffic for 40 letters | **2.2 kB** | 12.3 kB | 43.8 kB |
| 100 ms, traffic for the full redraw | **7.3 kB** | 9.1 kB | 662.0 kB |
| 100 ms, traffic for a redraw of a few rows | **7.7 kB** | 9.3 kB | 51.4 kB |
| 100 ms, traffic for scrolling output | **11.9 kB** | 28.1 kB | 663.8 kB |
| 100 ms, fresh screen after the address changed | **311 ms** | 1,588 ms | no reattach |
| 100 ms and 5% loss, keys under 20 ms in a raw program | 445 of 450 | 440 of 450 | 0 of 450 |
| 100 ms and 5% loss, traffic for 90 letters | **4.8 kB** | 25.7 kB | 77.2 kB |
| 5 Mbit/s flood, Ctrl-C to prompt | **108 ms** | 142 ms | 1,777 ms |
| 5 Mbit/s flood, traffic | **7.6 kB** | 8.8 kB | 2,347 kB |
| No added delay, first shell prompt | **49 ms** | 389 ms | 116 ms |
| No added delay, key in a raw program | **0.3 ms** | 10 ms | 9.7 ms |
| No added delay, traffic for the full redraw | **13.3 kB** | 16.7 kB | 666.3 kB |
| No added delay, traffic for a redraw of a few rows | **13.8 kB** | 16.8 kB | 52.8 kB |

Doras sends less than Mosh in every traffic row and draws more pictures in every redraw. On the mobile link it drew 21 of the 120 pictures in the full redraw where Mosh drew 13, and with no added delay 98 against 94. It keeps all 120 log lines and Mosh keeps 39. The first letters in a raw program take a round trip in both, because neither draws anything there until the program has echoed a letter.

Two mobile rows depend on where in its cycle each program happens to be. The last picture of a redraw can wait for the next turn, which is up to 120 ms away. Over 54 more redraws each, with other lengths and loss patterns, it was on the screen a median of 383 ms after the program drew it in Doras and 398 ms in Mosh. A fresh screen after silence waits for the next retry. Ten more runs each, spread over that cycle, gave 251 and 258 ms. Treat both rows as a tie. These extra runs are not in the raw samples.

A dropped packet can hold up a line in any of the three. With 5% loss, Enter to the next prompt was 105 ms in Doras and 142 ms in Mosh, over 15 lines each. That is too few to say how large the lead is.

The command test types three lines without waiting for a prompt. Until the next prompt arrives nobody can know where a letter will land, so on the mobile link a few keys per line wait in Doras. No text that had already been drawn disappeared in any of the runs. In the separate check of underlined text, all 200 letters were tentative at first and the host confirmed every one. That takes a median of 519 ms on the mobile link, because letters that are already on the screen travel together.

By default OpenSSH sends keys on a [20 ms clock with fake packets](https://man.openbsd.org/ssh_config#ObscureKeystrokeTiming) to hide typing rhythm. That accounts for some of its delay on the local link and much of its typing traffic. Mosh sends each key as it comes. Doras sends letters that are already drawn in groups, which blurs the rhythm and is not meant to hide it. It holds a line typed at a password prompt until Enter and pads it.

### Where the bytes go

Sizes in this section include Ethernet, IP and UDP headers. The first build is the one measured before the work on traffic began.

| On the 100 ms link | First build | Now | Mosh |
| --- | ---: | ---: | ---: |
| `true` at a prompt, one key and its answer | 543 bytes | 231 bytes | not traced |
| Three commands with a typo, 44 keys | 10.7 kB | 3.2 kB | 17.1 kB |
| 40 letters | 7.5 kB | 2.2 kB | 12.3 kB |
| Eight ordinary commands at 130 ms per key | 20.4 kB | 9.2 kB | not measured |
| Left open at a prompt, per day | 3.1 MB | 0.6 MB | 6.3 MB |

The idle row is worked out from 84 seconds. OpenSSH sends nothing while idle by default and does not notice a dead link either.

A packet costs 42 bytes of headers and about 23 for QUIC and its authentication before it carries anything. Most of the gain came from packets that need not exist:

- Letters that are already on the screen travel together. A program that only echoes gets them up to 500 ms late, and Enter takes them along at once.
- A receipt travels with the next key or picture. The host only needs one by itself when its window fills up.
- The new line after Enter and the next prompt share an update when the command is quick.
- The link is only checked when an answer is due, or every 20 seconds to keep a router from forgetting the connection.
- TCP starts 200 ms after QUIC, which has usually won by then.
- A short command's start, output and result share a packet.

Inside a packet, both sides count keys and pictures instead of numbering them, and only state that has changed is sent. Over the TCP fallback, a multiplexer's header and its data used to leave as two packets.

A connection costs about 6 kB before the first letter. That is the post-quantum key exchange and the full-size first packets that QUIC requires. In a session of three commands it is most of the traffic. One receipt for each answer also has to stay, because QUIC repeats what nobody confirms. A lossy link still gets second copies of small urgent messages, which cost bytes and save a round trip.

Some savings were left out on purpose. Compressing against the last picture would show whether an update repeats something on the screen, such as a password. Padding a hidden line costs up to 64 bytes and hides its length.

### What these results leave out

- The delay is fixed. There is no jitter, reordering, radio sleep or carrier handover.
- Typing covers letters, spaces, Enter and backspace at the end of a line. It does not cover editing in the middle of a line, completion or history search.
- The redraws are synthetic and mostly empty. A dense, changing screen would cost all three more.
- Processor and memory use were not measured.
- The clients ran on one shared four-core machine. Treat differences of a few milliseconds as noise.

## Theo's complaints and what fixes each

From ["Please stop using SSH"](https://www.youtube.com/watch?v=iG5mGnMM0zc), read from automatic captions.

| Complaint | Time | Fix | In scope for a protocol? |
| --- | --- | --- | --- |
| Full redraws send 5 to 20 KB per frame | 4:50 | Keep the screen on the host, send only changed cells | Yes |
| No differential compression | 4:50 | Send row changes and compress each update independently | Yes |
| Sticky keys: nothing shows, then everything does | 12:23 | Predict locally, separate input from output | Yes |
| One lost packet stalls everything after it | 12:52 | Coalesce pending screens and allow small complete screens through a QUIC stall | Yes |
| Sleep and Wi-Fi drops kill the session | 14:36 | Session lives on the host, connection can move | Yes |
| mosh has no native scrollback | 14:51 | Sync history as its own low-priority stream | Yes |
| Pasting an image does not work | 17:25 | Typed clipboard and file channel | Yes |
| No inline HTML or rich UI | 17:25 | Needs a richer client than a terminal | Only if we build a client |
| Bad on a phone | 14:21, 18:29 | Needs a mobile client | Only if we build a client |
| Codex remote dropped 8 times before one prompt | 11:20 | Not SSH, that is OpenAI's own protocol | No |

He describes SSH as useful for moving data and makes the case for a GUI. The Linux build addresses the first six items. Pasting an image still needs a file channel and a way to ask for consent. Rich views and touch input need client work.

## What people complain about online

Eight agents collected 118 problems and ideas from Stack Exchange, Hacker News, GitHub issues, forums and blogs. Two more opened the sources and checked each one: 37 held up, 76 were real but overstated or partly wrong, 3 were refuted and 2 pages would not open. Only corrected versions are listed. Reddit blocked the search, so it is missing.

### Drops and frozen sessions

| Problem | What doras takes from it |
| --- | --- |
| An idle session dies behind a router and the terminal just freezes. Keepalives that would notice are off by default ([SO](https://stackoverflow.com/questions/57264903/ssh-connection-keeps-hanging-up-in-terminal)) | Always notice, say so, reconnect |
| Leaving a dead session needs Enter, `~`, `.`, and that Enter can run a half-typed command on the host ([HN](https://news.ycombinator.com/item?id=35504402)) | A leave key handled only on your side |
| Keeping work alive means knowing about tmux beforehand ([Server Fault](https://serverfault.com/questions/19634/how-to-reconnect-to-a-disconnected-ssh-session), 418k views) | Every session can be returned to |
| mosh follows your address but not the host's, so home and away need different setups ([mosh 210](https://github.com/mobile-shell/mosh/issues/210)) | One name, several addresses |
| A shared connection left on a dead network makes every new session hang ([kitty 10691](https://github.com/kovidgoyal/kitty/issues/10691)) | Test the shared connection before using it |
| A client that stops reading can wedge the session for everyone after it ([shpool 335](https://github.com/shell-pool/shpool/issues/335)) | Drop the slow client, never block the session |
| After a drop, the local terminal is left printing mouse codes ([zellij 4371](https://github.com/zellij-org/zellij/issues/4371)) | The client always restores your terminal |

### Login and trust

| Problem | What doras takes from it |
| --- | --- |
| A reinstalled machine triggers a frightening warning, and the common advice is to delete the line and move on ([SO](https://stackoverflow.com/questions/20840012/ssh-remote-host-identification-has-changed)) | Show old and new fingerprints, one explicit command to accept |
| An agent holding many keys gets you locked out ([Server Fault](https://serverfault.com/questions/139870/stop-ssh-client-from-offering-all-the-public-keys-it-can-find)). OpenSSH 10.6 softens this. Offering every key also tells any server which keys you own ([whoami](https://github.com/FiloSottile/whoami.filippo.io)) | Offer the right key first, and only that one if it is named |
| A locked key inside an agent's shell is reported as "permission denied" ([claude-code 120473](https://github.com/anthropics/claude-code/issues/120473)) | Say the key is locked |
| Key prompts appear with no hint of what asked ([codex 17655](https://github.com/openai/codex/issues/17655)) | Name the program and the host |
| Tailscale's browser check stops unattended tools, and its link is hard to copy ([tailscale 6464](https://github.com/tailscale/tailscale/issues/6464), [headscale 3993](https://github.com/juanfont/headscale/issues/3993)) | Link on its own line, clear error for scripts |
| Slow logins give no reason. Causes include DNS, PAM modules and a huge failed-login file ([jrs-s](https://jrs-s.net/2017/07/01/slow-ssh-logins/), [PAM 270](https://github.com/linux-pam/linux-pam/issues/270)) | Name the slow step, timed on the host |

### Commands and agents

| Problem | What doras takes from it |
| --- | --- |
| Arguments are joined into one string and parsed again on the host ([Unix SE](https://unix.stackexchange.com/questions/397400/does-ssh-really-fail-correctly-escaping-remote-commands)) | Send a list of arguments |
| Exit code 255 can mean ssh failed or the command returned 255 ([openssh list](http://lists.mindrot.org/pipermail/openssh-unix-dev/2015-September/034375.html)) | Report the two separately |
| Stopping the local ssh does not stop the remote command ([Super User](https://superuser.com/questions/20679/why-does-my-remote-process-still-run-after-killing-an-ssh-session)) | Stopping `doras run` stops the command |
| ssh hangs after the command finished, because a background child holds the output open ([SO](https://stackoverflow.com/questions/29142/getting-ssh-to-execute-a-command-in-the-background-on-target-machine), 420k views) | Return when the command exits |
| ssh inside a `while read` loop swallows the rest of the list ([SO](https://stackoverflow.com/questions/9393038/ssh-breaks-out-of-while-loop-in-bash)) | `doras run` ignores input unless asked |
| Claude Desktop logs in 3 to 6 times per connect on Windows, which breaks one-time codes ([claude-code 100027](https://github.com/anthropics/claude-code/issues/100027)) | One login per machine |
| Pasting an image does not reach the remote program ([claude-code 5277](https://github.com/anthropics/claude-code/issues/5277)) | Clipboard channel, later step |
| Full redraws flicker in tmux and short windows ([HN](https://news.ycombinator.com/item?id=46699072)). A newer Claude Code renderer improved this | Whole frames only |
| New terminals are unknown to old hosts, so vim and less break ([ghostty 6906](https://github.com/ghostty-org/ghostty/discussions/6906)) | The host side is the terminal |

### Gaps in every tool, found by the checkers

- A new login service run as root is a new target. Even sshd had a remote root bug in 2024 ([regreSSHion](https://www.qualys.com/2024/07/01/cve-2024-6387/regresshion.txt)). mosh avoids this by logging in over ssh.
- "Just use tmux" can fail, because systemd may kill it at logout.
- The agent socket path goes stale in long sessions, so `git` stops working after you reattach.
- Eternal Terminal keeps its reattach secrets in plain text files.
- OpenSSH now warns when a connection lacks post-quantum key exchange ([openssh](https://www.openssh.com/pq.html)).

### Claims that turned out wrong

- "mosh cannot handle changing IP addresses." It can, for the client's own address.
- "mosh prediction fails on planes." The airline's firewall was cutting the connection.
- "scp logs in again for each file." It uses one login, but waits a round trip or more per file.
- "ssh port forwarding is TCP over TCP." It is not, but everything in one connection still stalls together.

## Other notes from the first pass

- 100 or more packets per keystroke. Since 2023 OpenSSH sends decoy packets every 20 ms to hide typing rhythm. It protects against a real attack on what you type. Doras covers password prompts by sending the whole line at once, padded, and leaves ordinary typing alone. ([eieio](https://eieio.games/blog/ssh-sends-100-packets-per-keystroke/), [HN](https://news.ycombinator.com/item?id=46723990))
- Fixed 2 MB channel window caps transfers on long links. Still 64 x 32 KB in OpenSSH 10.7 `channels.h`. ([FreeBSD paper](https://papers.FreeBSD.org/2017/bsdcan/jude-ssh_performance.files/Paper_-_SSH_Performance.pdf), [HN](https://news.ycombinator.com/item?id=45397014))
- Channels share one TCP stream, so a download delays your typing.
- Trust on first use, and reinstalled machines that trigger key warnings. Certificates solve it but are a chore to set up. ([HN](https://news.ycombinator.com/item?id=47624811))
- Agent forwarding lets root on the remote machine use your keys. ([Hop paper](https://www.usenix.org/system/files/usenixsecurity26-flammarion.pdf))
- mosh: garbled Unicode and wrong widths, no port forwarding, UDP only, prediction that breaks tmux panes. ([HN](https://news.ycombinator.com/item?id=28150287))

## What already exists

| Tool | Sends | Strong at | Missing |
| --- | --- | --- | --- |
| mosh, GPL-3.0 | Screen diffs | Low bandwidth, prediction, roaming | Scrollback, forwarding, TCP fallback |
| Eternal Terminal, Apache-2.0 | Bytes over TCP | Reconnects, native scrollback | Prediction, still stalls on loss |
| tsshd, MIT | Bytes over QUIC or KCP | OpenSSH compatible, roaming | Screen diffs ([issue](https://github.com/trzsz/trzsz-ssh/issues/207)) |
| ssh3, Apache-2.0 | SSH channels over HTTP/3 | Fast connect, web logins | Quiet since September 2024, no persistence |
| quic-ssh, GPL-3.0 | Bytes over QUIC, zstd | Broad ssh option support, TCP fallback | Screen diffs |
| qsh (n-WN), MIT | Bytes over QUIC | Clipboard, drag and drop | Screen diffs, no users yet |
| osewa, Apache-2.0 | Bytes, screen snapshots when behind | Closest to this idea. libghostty, forwarding, TCP fallback | Diffs while keeping up, prediction in full-screen apps |
| Hop, USENIX Security 2026 | Own UDP transport | Host identity, delegation, post-quantum | Aimed at security, not screen sync |

osewa matters most. It is Rust, about 58k lines, and does roughly 80% of the wish list by my estimate. Two choices leave room:

1. It sends raw bytes and says the bandwidth mosh saves "no longer matters". Theo's one bar of signal says otherwise.
2. It never predicts on the alternate screen, which is where full-screen agent interfaces run. That is the sticky keys case.

Its Hacker News thread was mostly about trust: a critical tool written by AI with no audit. Expect the same reaction. ([HN](https://news.ycombinator.com/item?id=50363193))

## Can typing be predicted in full-screen apps?

Yes. This was the riskiest idea in the spec, because osewa turns prediction off there. The recordings are in `tests/recordings`, and `cargo test` replays them through the code the client runs.

I recorded real sessions while a script typed into them at human speed, fixing typos, moving the cursor and wrapping lines. The replay shows each screen late, as if the host were far away, guesses what every key will do and compares the guess with what the program really drew. The table covers five recordings with 263 keys each: Bash, Codex, OpenCode, Claude Code, and Claude Code while it streams a reply.

| Shown at once and right | 20 ms | 100 ms | 300 ms | 600 ms |
| --- | ---: | ---: | ---: | ---: |
| Bash | 257 | 256 | 250 | 238 |
| Claude Code | 260 | 259 | 256 | 253 |
| Claude Code, busy | 258 | 258 | 254 | 246 |
| Codex | 254 | 251 | 248 | 234 |
| OpenCode | 259 | 258 | 254 | 250 |
| All 1,315 keys | 1,288 | 1,282 | 1,262 | 1,221 |

- Only OpenCode has wrong guesses, up to 10 in 263 at the longest delays. They happen where its box wraps the first line at a width that nothing on the screen gives away.
- The recordings shaped the rules, so this is not an independent test. The live checks below use other programs.
- An early version leaked part of a password in two ways. One was an echo that arrived after Enter. The other was the kernel echoing letters typed while a command ran. Both recordings are now tests. They pass with no private key drawn and no wrong guess at 201 delays from 0 to 1,000 ms.
- Screen sync saves little on ordinary typing. The large savings are in programs that redraw constantly.

A delayed screen can't prove that the next key is safe to show. The client predicts in any program that reads its own keys, but only after a letter there has echoed where it was expected. A prompt that turns echo off is never guessed. The live checks type hidden input into Bash, Zsh and fish with the common forms of `read` that hide it, and cover a raw program that stops echoing, paste, wide characters, Vim and two tmux panes. They found one leak, in Bash's `read -es`, which looked the same as a shell prompt. It is fixed. Custom editor widgets, selection in real terminal emulators, macOS and Windows remain unverified.

## Not checked

- osewa's published benchmarks were not reproduced.
- The bandwidth figures come from synthetic redraws. The recorded sessions were not run over a slow link.
- Theo's under 1% bandwidth claim for T3 Code was not tested.

## How SSH gets used here

Counted from Claude and Codex transcripts and shell history with `bench/usage_scan.py`. Only shapes and failure types were recorded.

- **Laptop, PC and NAS:** every transcript they hold, 1,880 ssh commands. Repeated calls are removed and failures hidden by a pipe are counted.
- **Server:** the newest 17% by size, 24 to 29 December 2026, about 6,100 ssh commands. Repeats are not removed and hidden failures are missed, so it is only a cross-check.

| Agent ssh commands | Laptop, PC, NAS | Server sample |
| --- | --- | --- |
| Open a terminal or only forward a port | 0.6% | 1.4% |
| Follow another connection to the same machine within a minute | 77.6% | 62.0% |
| Contain quotes inside quotes | 56.9% | 41.6% |
| Set `BatchMode` by hand | 49.4% | 43.2% |
| Chain six or more steps | 37.2% | 32.8% |
| Set `ConnectTimeout` by hand | 20.5% | 29.1% |
| Send a script on stdin | 14.5% | 8.0% |
| Failed to connect | 2.0% of 1,727 calls | 1.1%, visible only |
| Ended with an error that was not SSH's | 7.5% | 5.3% |

- Of 34 connection failures, 16 were hidden because the command ended in a pipe or a later step. Those calls still reported success.
- On the server, 16% of commands start with `cd` and 12% with `uptime`, usually a load check.
- Connection sharing was off for every machine checked, so every command pays for a full login.
- People use it the other way round. Of 135 ssh commands in shell history, 119 opened a terminal or a port forward, and 100 of 181 hosts typed there were raw IP addresses.
- The raw addresses had five causes: a Tailscale name triggers a browser check that a plain address avoids, local names did not always resolve, one laptop had no aliases for most machines, a machine's address differs at home and away, and rented or college machines never had a name. A machine picker function already existed and was used twice.
- Typing mistakes included a web address given to `ssh`, half-typed addresses and wrong digits.
- Shells covered: zsh, bash and fish. fish had no ssh commands. OpenCode's database was scanned along with Claude and Codex logs and changed the totals very little.

## Past ssh commands replayed

On 31 December 2026, past shell calls with an `ssh`, `scp`, `sftp` or `rsync` step were taken from the Claude, Codex and OpenCode transcripts of five machines and run again in a throwaway lab. Each ran twice with OpenSSH and once with doras in the place of `ssh`, always from the same starting files. The lab compared standard output, error output, exit code and the files left on both sides. A second pass sent each distinct `ssh` run inside those calls to a login shell that writes down the arguments, stdin, folder, umask, signals and environment it was given.

The first machine has 527 distinct calls and ran against a Bash host and a Zsh one. The laptop, desktop and NAS add 2,467. The server has about 41,000 more, so it is a sample of 2,866: all 866 calls with an unusual option and 2,000 random others. That sample holds far more refusals than its history does.

| | First machine, Bash host | First machine, Zsh host | Laptop, desktop, NAS | Server sample |
| --- | ---: | ---: | ---: | ---: |
| Same output, exit code and files | 460 | 466 | 2,253 | 2,016 |
| Refused by name | 1 | 1 | 20 | 436 |
| Stopped before reaching `ssh` | 31 | 31 | 103 | 255 |
| Differed in some other way | 35 | 29 | 91 | 159 |
| Distinct `ssh` runs | 689 | 689 | 2,568 | 2,973 |
| Of those, refused | 1 | 1 | 13 | 167 |
| Of those, arrived differently | 2 | 2 | 1 | 53 |

With the first public build, 247 of the 506 calls collected from the first machine by then came out the same and 185 were refused.

The calls that differed in some other way fall into a few groups. Most print a clock, load or memory figure that had moved on, list processes and so show the client's own name, or differ between the two OpenSSH runs as well. The other 85 were read one by one. They are `ssh -V`, debug text from `-v`, parallel jobs in another order, refusals that went to a log file, the differences listed below and faults of the lab. Fourteen are Windows calls with `--%`, which neither program accepts. The lab's OpenSSH login also lacked the `XDG_RUNTIME_DIR` that systemd gives a real one, which changed what tmux and D-Bus programs did. The runs that arrived differently are the same `-V`, `-v` and `--%` calls, port forwards that found their port still taken by the OpenSSH run before, and scripts piped into a login shell, which see `$0` as `/bin/bash` and not `-bash`.

The last two columns come from the builds just before the session variables listed below were added. After that, 600 random calls from those columns ran again, with 476 the same and no new kind of difference.

All 436 refused calls of the server sample ran again with `doras fallback` on. None was refused, 412 came out the same and the other 24 differ in the ways above.

The replay found these faults, all fixed:

- Most agent calls carry `-o BatchMode` or `-o ConnectTimeout`, and a paired host refused them. Later rounds added the harmless values of `LogLevel`, `Compression`, `ForwardAgent` and others, and `ConnectionAttempts`, which agents use to wait for a machine to start.
- `-t` without a terminal was refused. It now gives the notice that OpenSSH gives and uses pipes.
- The host's language and PATH files were ignored, so dates and sorting changed and programs in `/usr/sbin` were missing.
- `doras box 'work; finish' | head -1` cancelled the command before `finish`.
- A failing `rsync` lost the remote error line in 54 of 150 runs. OpenSSH lost it in 13 of 150 and doras now in none.
- The first fix for that put errors above earlier output under `2>&1`. Of 40 runs, 35 now keep the order they were written in, against 38 with OpenSSH.
- Bash started its error lines with `/bin/bash` in place of `bash`.
- `SSH_CONNECTION`, `SSH_CLIENT` and `SSH_TTY` were missing. One past script checks for them, and so do many shell prompts and editors. Without `SSH_CLIENT`, Bash also skipped `~/.bashrc` for commands. No replayed call showed that, so a separate check compares it with OpenSSH.
- Options after the host were sent as part of the command, and `ssh box ''` did not open a login shell.
- With a link named `ssh`, looking for the real client found the link again.

These differences stay:

- A command killed by a signal returns 128 plus its number instead of 255. The usual case is `pkill -f` matching its own shell.
- When a local program stops reading, as in `ssh box 'work' | head -1`, OpenSSH loses the rest of the error output and returns 255. doras still prints the errors and returns the real exit code.
- `-tt` without a terminal, `-A`, `-i`, `-p`, `HostName`, forwards and jump hosts need `doras fallback` or `--compat`.

The lab had stand-ins for host tools such as Docker and systemctl that print their arguments, and invented contents for files that no longer exist. It shows that commands arrive and return the same way, not that each one still does its job on the real machine. Calls that open a terminal are rare in agent histories and are covered by the terminal tests instead. The transcripts and the harness stay private.

## Hit while doing this research

Three real failures from one afternoon of an agent using SSH between one person's own machines:

- Four connections stopped on an unknown host key. Two were to the server, whose key Tailscale already published. Two were to the laptop and NAS, whose keys it did not.
- The Tailscale check waits for a person with no time limit shown, so one scripted call sat there until it was killed after 25 seconds.
- `ServerAliveInterval` ended that wait early. With 2 second keepalives the login was dropped after 6 seconds, and with 20 second ones after about a minute, both reported only as "timed out".

doras should keep the connection alive during a login check, print the link straight away, and tell scripts it is waiting for a person.
