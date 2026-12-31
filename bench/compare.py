"""Time native Doras terminals, Mosh and OpenSSH on the same virtual link.

Run inside the disposable lab described in README.md. Only aggregate observations
and synthetic frame counters leave the namespace. Never records terminal text.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import sys

import commands as lab
from terminal import DORAS, Term, now, setup

LINKS = {
    # one-way delay in ms, uplink and downlink in kbit/s, loss per direction in %
    "local": (0, 0, 0, 0),
    "wan": (50, 0, 0, 0),
    "loss": (50, 0, 0, 5),
    "flood": (50, 5000, 5000, 0),
    "cellular": (150, 128, 384, 1),
}
TOOLS = ("doras", "mosh", "doras-off", "mosh-off", "quic", "tcp", "ssh", "pipe")
PROBE = ["/usr/bin/python3", "-u", "/run/lab/redraw.py"]


def shape(name, seed):
    delay, up, down, loss = LINKS[name]
    for i, (prefix, interface, rate) in enumerate([([], "s0", down), (["-n", "client"], "c0", up)]):
        cmd = ["tc", *prefix, "qdisc", "replace", "dev", interface, "root", "netem", "limit", "200"]
        if delay:
            cmd += ["delay", f"{delay}ms"]
        if loss:
            cmd += ["loss", f"{loss}%", "seed", str(seed+i)]
        if rate:
            cmd += ["rate", f"{rate}kbit"]
        lab.system(*cmd)


def invocation(name, command):
    target = "alice@" + lab.SERVER
    if name == "pipe":
        return [DORAS, "run", "--transport", "quic", "--no-share", "--stdin", "box", "--", *command]
    if name.startswith("doras") or name in ("tcp", "quic"):
        return [
            DORAS, "tty", "-v", "--transport", name if name in ("tcp", "quic") else "auto", "--predict",
            "never" if name.endswith("-off") else "auto", "box", *(["--", *command] if command else []),
        ]
    ssh = [
        "/usr/bin/ssh", "-F", "/dev/null", "-p", "2222", "-i", "/home/client/id",
        "-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes", "-o", "StrictHostKeyChecking=yes",
        "-o", "UserKnownHostsFile=/home/client/known",
    ]
    if name == "ssh":
        return [*ssh, "-tt", target, *command]
    mode = "never" if name == "mosh-off" else "adaptive"
    return [
        "/usr/bin/mosh", "-4", "--experimental-remote-ip=local", "--bind-server=ssh",
        "--predict=" + mode, "--ssh=" + " ".join(ssh), "--", target, *command,
    ]


def ms(sec):
    return round(sec*1000, 3)


def latency(t, row, prefix, keys):
    samples = []
    expect = prefix
    for i in range(keys):
        char = bytes([ord("a")+i%26])
        expect += char
        start = t.send(char)
        ready = t.until(lambda: t.row(row).startswith(expect))
        samples.append(ms(ready-start))
        t.drain(max(0, 0.075-(now()-start)))
    # measure the settled text too, so a tentative edit cannot mask a dropped key
    t.drain(0.9)
    assert t.row(row).rstrip() == expect, "final text did not match"
    return samples


def typing(t, row, keys, confirm=False):
    # no wait for an echo between keys, even for the first letter
    expected = b"READY> "
    sent, visible, settled = [], [], []
    start = now()
    while len(visible) < keys or (confirm and len(settled) < keys):
        due = start + len(sent)*0.075 if len(sent) < keys else start + keys*0.075 + 10
        if now() >= due:
            if len(sent) == keys:
                raise TimeoutError("typing did not settle", len(visible), len(settled))
            char = bytes([ord("a")+len(sent)%26])
            expected += char
            sent.append(t.send(char))
            continue
        if not t.read(due-now()):
            if t.eof:
                raise RuntimeError("typing channel closed")
            continue
        current = t.row(row)
        at = now()
        while len(visible) < len(sent) and current.startswith(expected[:8+len(visible)]):
            visible.append(ms(at-sent[len(visible)]))
        if confirm:
            plain = current[:t.plain_prefix(row)]
            while len(settled) < len(visible) and plain.startswith(expected[:8+len(settled)]):
                settled.append(ms(at-sent[len(settled)]))
    t.drain(0.9)
    assert t.row(row).rstrip() == expected, "typed line did not settle"
    result = dict(keys=visible, elapsed=ms(sent[-1]-start))
    if confirm:
        result["confirmed"] = settled
    return result



def commands(t, row):
    # three commands typed without waiting for anything, including a corrected
    # typo. the colon is a shell command that ignores its arguments
    text = b": build the parser\r: run tets\x7f\x7fsts again\r: check notes\r"
    states, line, typed = [], row, b""
    for char in text:
        if char == 13:
            line, typed = line+1, b""
        else:
            typed = typed[:-1] if char == 127 else typed + bytes([char])
        states.append((line, (b"READY> " + typed).rstrip()))
    sent, seen = [], []
    missing, since = 0, None
    start = now()
    while len(seen) < len(text):
        due = start + len(sent)*0.075 if len(sent) < len(text) else start + len(text)*0.075 + 10
        if now() >= due:
            if len(sent) == len(text):
                raise TimeoutError("commands did not settle", len(seen))
            sent.append(t.send(text[len(sent):len(sent)+1]))
            continue
        if not t.read(due-now()):
            if t.eof:
                raise RuntimeError("command channel closed")
            continue
        at = now()
        # states can repeat around the typo, so credit the earliest possible one.
        # finished lines stay visible, so the line below has to be empty too
        match = next((i for i in range(max(len(seen)-1, 0), len(sent))
                      if t.row(states[i][0]).rstrip() == states[i][1] and not t.row(states[i][0]+1).strip()), None)
        if match is None:
            # text that had already been shown is no longer there
            since = since or (at if seen else None)
            continue
        if since:
            missing, since = missing + at - since, None
        while len(seen) <= match:
            seen.append(ms(at-sent[len(seen)]))
    t.drain(0.9)
    # the last state on each line is what should remain there
    wrong = [t.row(line) for line, expected in dict(states).items() if t.row(line).rstrip() != expected]
    if wrong:
        print("wrong text left on screen", wrong, file=sys.stderr, flush=True)
    # a space looks the same as no key, and nothing can show a new prompt early
    return dict(keys=[v for char, v in zip(text, seen) if char not in b" \r"],
                enter=[v for char, v in zip(text, seen) if char == 13], missing_ms=ms(missing),
                wrong_lines=len(wrong))


def counters():
    stats = json.loads(lab.system("ip", "-s", "-j", "link", "show", "s0"))[0]["stats64"]
    return {name+suffix: stats[direction][metric] for direction, name in (("rx", "up"), ("tx", "down"))
            for metric, suffix in (("bytes", ""), ("packets", "_packets"))}


def delta(before):
    return {k: v-before[k] for k, v in counters().items()}


def started(t, ready, before, case):
    if case.startswith("mosh"):
        transport = "mosh"
    elif case == "ssh":
        transport = "ssh"
    elif case == "pipe":
        transport = "quic"
    else:
        match = re.search(rb" via (quic|tcp)", t.last)
        assert match, "missing Doras transport"
        transport = match[1].decode()
    return dict(ms=ms(ready-t.started), transport=transport, **delta(before))


def measure(t, run, settle=0.42):
    t.drain(settle)
    before = counters()
    result = run()
    t.drain(settle)
    return result | delta(before)


def redraw(t, mode, frames):
    start = t.send(mode)
    deadline = start+90
    due = start+0.18
    wait = None
    samples, keys = [], []
    last = sent = 0
    elapsed = None
    while now() < deadline:
        if wait is None and now() >= due and 0 < last < frames-9:
            key = str(sent%10).encode()
            wait = t.send(key)
            sent += 1
            due = wait+0.16
        until = min(deadline, due) if not wait and 0 < last < frames-9 else deadline
        if not t.read(until-now()):
            if t.eof:
                raise RuntimeError("redraw channel closed")
            continue
        row = t.row(39)
        if row[:1] == mode and row[1:4].isdigit() and t.row(2)[:4] == row[:4]:
            current = int(row[1:4])
            if current > last:
                samples.append((current, ms(now()-start)))
                last = current
        if wait and t.row(40).startswith(b"K"+key):
            keys.append(ms(now()-wait))
            wait = None
        done = re.match(rb"DONE"+mode+rb" (\d+) (\d+) (\d+)", t.row(1))
        if done and last == frames:
            if elapsed is None:
                elapsed = ms(now()-start)
            if wait is not None:
                continue
            host, source, late = map(int, done.groups())
            # check the entire 36-row body, not just its markers
            for i in range(36):
                index = frames+i if mode == b"C" else i
                expected = (f" build target {index:03d}   src/module_{index%95:02d}.rs   checked    " * 3)[:116]
                assert t.row(i+3).rstrip() == expected.rstrip().encode(), f"row {i+3} differs"
            return dict(finish_ms=elapsed, ticks=samples, sent=sent, keys=keys, host_ms=host,
                        source=source, late=late)
    raise TimeoutError("redraw missing final image", last)


def history(t, frames, case):
    saved = t.capture_history()
    start = t.send(b"D")
    end = t.until(lambda: t.contains(b"DONED "), 25)
    t.drain(0.9)
    rows = saved + [t.row(i) for i in range(1, t.rows+1)]
    visible = [int(x[1:5]) for x in rows if re.match(rb"L\d{4} ", x)]
    count = min(frames, t.rows-1)
    assert visible[-count:] == list(range(frames-count+1, frames+1)), "final log window differs"
    if not case.startswith("mosh"):
        assert visible == list(range(1, frames+1)), "local scrollback differs"
    return dict(finish_ms=ms(end-start), lines=len(set(visible)), generated=frames)



def recover(t, method, link, seed):
    def marker():
        m = re.match(rb"R(\d+) P(\d+)!", t.row(2))
        return (int(m[1]), int(m[2])) if m else None

    def fresh():
        nonlocal last
        stamp = marker()
        if not stamp:
            return False
        elapsed, pid = stamp
        assert pid == process, "program was restarted"
        assert elapsed >= last, "a late update rolled back the screen"
        last = elapsed
        return elapsed >= previous + 1400

    t.send(b"R")
    t.until(marker)
    # both programs retry on a clock. start each trial at another point in it
    t.drain(0.7 + seed * 43 % 180 / 1000)
    previous, process = marker()
    last = previous
    dropped = now()
    if method == "move":
        lab.system("ip", "-n", "client", "addr", "del", lab.CLIENT + "/24", "dev", "c0")
    else:
        # the IP and interface remain up, so there is no address-change notification
        lab.shape(0, 0, 100)
    t.drain(1.5)
    rebind = now()
    if method == "move":
        lab.system("ip", "-n", "client", "addr", "add", "10.98.12.3/24", "dev", "c0")
    else:
        shape(link, seed)
    try:
        shown = t.until(fresh, 22)
        # keep observing while older reliable data catches up. a fresh clock
        # alone does not demonstrate that either direction is usable again
        shown_stamp = last
        sent = t.send(b"7")
        # the two network namespaces share one monotonic clock
        echoed = t.until(lambda: fresh() and re.match(rb"K7 \d+!", t.row(40)), 12)
        consumed = int(t.row(40).split(b"!")[0][3:]) / 1e9
        assert sent <= consumed <= echoed
        t.until(lambda: fresh() and last >= shown_stamp + 1800, 12)
        t.send(b"Q")
        assert t.wait(10) == 0
        return dict(ms=ms(shown-rebind), offline_ms=ms(rebind-dropped), echo_ms=ms(echoed-sent),
                    input_ms=ms(consumed-sent), output_ms=ms(echoed-consumed))
    finally:
        if method == "move":
            lab.system("ip", "-n", "client", "addr", "del", "10.98.12.3/24", "dev", "c0")
            lab.system("ip", "-n", "client", "addr", "add", lab.CLIENT + "/24", "dev", "c0")



def interrupt(t):
    t.send(b"yes 'some build output flooding the terminal, line after line'\r")
    t.until(lambda: t.row(t.rows-2).startswith(b"some build output"), 10)
    t.drain(2)
    assert not t.contains(b"READY>"), "output never filled terminal"
    start = t.send(b"\x03")
    return dict(stop_ms=ms(t.until(lambda: t.contains(b"READY>"), 15)-start))


def run(case, frames, keys, workloads, link, seed):
    for method in ("move", "blackout"):
        if method not in workloads:
            continue
        before = counters()
        with Term(invocation(case, [*PROBE, str(frames)])) as t:
            ready = t.until(lambda: t.row(2).startswith(b"READY.T"), 25)
            transport = started(t, ready, before, case)["transport"]
            yield method, dict(transport=transport, **recover(t, method, link, seed), **delta(before))
    if any(w in workloads for w in ("shell", "typing", "commands", "confirm", "interrupt", "idle")):
        before = counters()
        with Term(invocation(case, [])) as t:
            ready = t.until(lambda: t.contains(b"READY>"), 25)
            row = next(i for i in range(1, t.rows+1) if b"READY>" in t.row(i))
            assert t.row(row).startswith(b"READY>"), "unexpected prompt prefix"
            yield "shell_start", started(t, ready, before, case)
            if "idle" in workloads:
                t.drain(1)
                before = counters()
                t.drain(6)
                yield "idle", delta(before)
            if "typing" in workloads or "confirm" in workloads:
                check = "confirm" in workloads
                result = measure(t, lambda: typing(t, row, keys, check))
                if not check:
                    yield "typing", result
                t.send(b"\x15")
                t.until(lambda: t.row(row).rstrip() == b"READY>")
            if "shell" in workloads:
                yield "shell", measure(t, lambda: dict(keys=latency(t, row, b"READY> ", keys)))
                t.send(b"\x15")
                t.until(lambda: t.row(row).rstrip() == b"READY>")
            if "commands" in workloads:
                yield "commands", measure(t, lambda: commands(t, row))
                t.send(b"clear\r")
                t.until(lambda: t.row(1).rstrip() == b"READY>" and not t.contains(b": build"))
            if "interrupt" in workloads:
                yield "interrupt", measure(t, lambda: interrupt(t))
            t.send(b"exit 0\r")
            assert t.wait(10) == 0
            if "confirm" in workloads:
                counts = re.search(rb"(\d+) tentative, (\d+) matched, (\d+) withdrawn", t.last)
                assert counts, "missing local prediction totals"
                shown, matched, withdrawn = map(int, counts.groups())
                assert shown == matched + withdrawn
                yield "confirm", dict(**result, shown=shown, matched=matched, withdrawn=withdrawn)
    if any(w in workloads for w in ("raw", "draw", "history")):
        before = counters()
        with Term(invocation(case, [*PROBE, str(frames)]), raw=case == "pipe") as t:
            ready = t.until(lambda: t.row(2).startswith(b"READY.T"), 25)
            yield "app_start", started(t, ready, before, case)
            if "raw" in workloads:
                yield "raw", measure(t, lambda: dict(keys=latency(t, 4, b"", keys)))
            if "draw" in workloads:
                for mode, label in [(b"A", "sparse"), (b"B", "full"), (b"C", "scroll")]:
                    yield label, measure(t, lambda: redraw(t, mode, frames))
            if "history" in workloads:
                yield "history", measure(t, lambda: history(t, frames, case))
            t.send(b"Q")
            assert t.wait(10) == 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="target/release/doras", type=Path)
    parser.add_argument("--samples", default=3, type=int)
    parser.add_argument("--frames", type=int, default=120)
    parser.add_argument("--keys", type=int, default=32)
    parser.add_argument("--seed", type=int, default=73)
    parser.add_argument("--links", choices=LINKS, nargs="+", default=["cellular"])
    parser.add_argument("--tools", choices=TOOLS, nargs="+", default=["doras", "mosh"])
    parser.add_argument("--workloads", choices=["shell", "typing", "commands", "confirm", "raw", "draw", "interrupt", "idle",
                                                "history", "move", "blackout"], nargs="+",
                        default=["shell", "typing", "raw", "draw"])
    args = parser.parse_args()
    if "confirm" in args.workloads and (
        args.workloads != ["confirm"] or set(args.tools) - {"doras", "doras-off"}
    ):
        parser.error("run confirm alone with doras and/or doras-off to measure underlined edits")
    if "pipe" in args.tools and set(args.workloads) - {"raw", "draw", "history"}:
        parser.error("the command pipe supports raw, draw and history only")
    if "move" in args.workloads and "ssh" in args.tools:
        parser.error("move requires a client with session roaming")
    assert 0 < args.keys <= 100 and 10 <= args.frames <= 360 and args.samples > 0
    binary = args.binary.resolve(strict=True)
    release = hashlib.sha256(binary.read_bytes()).hexdigest()
    app = Path(__file__).with_name("redraw.py").read_bytes()
    setup(binary)
    Path(PROBE[-1]).write_bytes(app)
    old = lab.sshd() if any(t.startswith("mosh") or t == "ssh" for t in args.tools) else None
    try:
        with lab.paired_service("alice", 4822):
            for link in args.links:
                for trial in range(args.samples):
                    offset = trial%len(args.tools)
                    for name in args.tools[offset:]+args.tools[:offset]:
                        seed = args.seed+trial*10
                        shape(link, seed)
                        print(link, trial+1, name, file=sys.stderr, flush=True)
                        record = dict(host_load=round(os.getloadavg()[0], 2), link=link, trial=trial+1, tool=name,
                                      seed=seed, profile=LINKS[link], sha256=release)
                        for phase, values in run(name, args.frames, args.keys, args.workloads, link, seed):
                            if phase.endswith("_start"):
                                record["transport"] = values["transport"]
                            print(json.dumps(record | {"phase": phase, **values}, separators=(",", ":")), flush=True)
    finally:
        if old is not None:
            old.terminate()
            old.wait(timeout=8)


if __name__ == "__main__":
    main()
