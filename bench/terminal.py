"""Native terminal checks and a Mosh comparison inside commands.py's isolated lab."""

import argparse
import ctypes as C
import errno
import json
import os
from pathlib import Path
import pty
import re
import select
import shlex
import signal
import subprocess as sp
import termios
import time
import tty

import commands as lab

now = time.perf_counter
DORAS = lab.DORAS
ROWS, COLS = 40, 120
EARLIER = None


class Rect(C.Structure):
    _fields_ = [(k, C.c_int) for k in ("top", "bottom", "left", "right")]


class Pos(C.Structure):
    _fields_ = [("row", C.c_int), ("col", C.c_int)]


# A second emulator measures what the client actually displays, independently
# of the terminal implementation in either project.
vterm = C.CDLL("libvterm.so.0")


def bind(name, result, *args):
    method = getattr(vterm, "vterm_" + name)
    method.restype = result
    method.argtypes = args
    return method


ptr, integer, length = C.c_void_p, C.c_int, C.c_size_t
new = bind("new", ptr, integer, integer)
utf8 = bind("set_utf8", None, ptr, integer)
screen = bind("obtain_screen", ptr, ptr)
alternate = bind("screen_enable_altscreen", None, ptr, integer)
reset = bind("screen_reset", None, ptr, integer)
feed = bind("input_write", length, ptr, C.c_char_p, length)
flush = bind("screen_flush_damage", None, ptr)
text = bind("screen_get_text", length, ptr, ptr, length, Rect)
extent = bind("screen_get_attrs_extent", integer, ptr, C.POINTER(Rect), Pos, integer)
resize = bind("set_size", None, ptr, integer, integer)
free = bind("free", None, ptr)
callbacks = bind("screen_set_callbacks", None, ptr, ptr, ptr)
push_line = C.CFUNCTYPE(integer, integer, ptr, ptr)


class Term:
    def __init__(self, argv, rows=ROWS, cols=COLS, raw=False):
        self.vt = new(rows, cols)
        utf8(self.vt, 1)
        self.screen = screen(self.vt)
        alternate(self.screen, 1)
        reset(self.screen, 1)
        self.buf = C.create_string_buffer(8192)
        self.last = b""
        self.total = 0
        self.rows, self.cols = rows, cols
        self.started = now()
        self.status = None
        self.eof = False
        with lab.client_network():
            self.pid, self.fd = pty.fork()
            if not self.pid:
                try:
                    opts = lab.user("client")
                    os.fchown(0, opts["user"], opts["group"])
                    termios.tcsetwinsize(0, (rows, cols))
                    if raw:
                        tty.setraw(0)
                    os.setgroups([])
                    os.setgid(opts["group"])
                    os.setuid(opts["user"])
                    os.chdir(opts["cwd"])
                    os.execve(argv[0], argv, opts["env"] | {"TERM": "xterm-256color"})
                finally:
                    os._exit(127)

    def capture_history(self):
        history = []

        def push(cols, cells, user):
            # libvterm calls this immediately before scrolling away the top row
            history.append(self.row(1))
            return 1

        self.push = push_line(push)
        self.callbacks = (ptr * 9)()
        self.callbacks[6] = C.cast(self.push, ptr)
        callbacks(self.screen, self.callbacks, None)
        return history

    def resize(self, rows, cols):
        self.rows, self.cols = rows, cols
        resize(self.vt, rows, cols)
        termios.tcsetwinsize(self.fd, (rows, cols))

    def row(self, n):
        size = text(self.screen, self.buf, len(self.buf), Rect(n-1, n, 0, self.cols))
        return self.buf.raw[:size]

    def plain_prefix(self, n):
        # the test prompt starts in column zero without underlining. libvterm
        # returns the inclusive end of the run with the same underline setting
        region = Rect(n-1, n, 0, self.cols)
        assert extent(self.screen, C.byref(region), Pos(n-1, 0), 1 << 1)
        return region.right + 1

    def contains(self, value):
        return any(value in self.row(n) for n in range(1, self.rows+1))

    def send(self, data):
        before = now()
        data = memoryview(data)
        while data:
            if len(data) > 1024:
                readers, writers, _ = select.select([self.fd], [self.fd], [], max(0, before+15-now()))
                if readers and not self.read(0):
                    raise RuntimeError("client closed during paste", self.wait(), len(data))
                if not writers:
                    if now() >= before+15:
                        raise TimeoutError("paste stalled", len(data))
                    continue
            data = data[os.write(self.fd, data[:1024]):]
        return before

    def read(self, duration):
        if self.eof or not select.select([self.fd], [], [], max(0, duration))[0]:
            return False
        try:
            buf = os.read(self.fd, 65536)
        except OSError as exc:
            if exc.errno != errno.EIO:
                raise
            buf = b""
        if not buf:
            self.eof = True
            return False
        self.total += len(buf)
        self.last = (self.last + buf)[-65536:]
        assert feed(self.vt, buf, len(buf)) == len(buf)
        flush(self.screen)
        return True

    def until(self, condition, seconds=7):
        deadline = now() + seconds
        while not condition():
            if now() >= deadline or not self.read(deadline-now()):
                labels = (b"not found", b"locale", b"Permission denied", b"timed out", b"mosh did not",
                          b"READY>", b"READY.T", b"refused", b"reconnecting", b"prediction off",
                          b"No such", b"unsupported", b"terminal access withdrawn", b"SSH connection",
                          b"usage", b"command failed", b"match", b"authentication", b"Bad ", b"Failed")
                seen = [s.decode() for s in labels if s.lower() in self.last.lower()]
                raise TimeoutError("terminal ended" if self.eof else "terminal deadline", self.total,
                                   seen, [i for i in range(1, self.rows+1) if self.row(i)])
        return now()

    def drain(self, duration):
        deadline = now() + duration
        while now() < deadline and self.read(deadline-now()):
            pass

    def wait(self, seconds=5):
        if self.status is None:
            self.drain(seconds)
            if not self.eof:
                raise TimeoutError("client did not exit")
            self.status = os.waitstatus_to_exitcode(os.waitpid(self.pid, 0)[1])
        return self.status

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if self.status is None:
            try:
                os.kill(self.pid, signal.SIGTERM)
                self.wait(2)
            except TimeoutError:
                os.kill(self.pid, signal.SIGKILL)
                os.waitpid(self.pid, 0)
            except ProcessLookupError:
                pass
        os.close(self.fd)
        free(self.vt)


def sessions():
    with lab.client_network():
        return json.loads(lab.client(DORAS, "ls", "--json", "box").stdout)


def checks():
    with Term([DORAS, "box"]) as t:
        t.until(lambda: t.contains(b"READY>"))
        assert len(sessions()) == 1
        t.send(b"echo $((6*7))\r")
        t.until(lambda: t.contains(b"42"))
        t.send(b"stty size\r")
        t.until(lambda: t.contains(b"40 120"))
        t.resize(32, 90)
        t.send(b"stty size\r")
        t.until(lambda: t.contains(b"32 90"))
        t.send(b"exit 23\r")
        assert t.wait() == 23
        print("shell, PTY dimensions, resize and exit code passed")


def prompt(t):
    return t.until(lambda: t.contains(b"READY>"))


def login_checks(transport):
    args = [DORAS, "tty", "--transport", transport, "-v", "box"]
    with Term(args) as t:
        prompt(t)
        t.send(b"echo -e '\\033[32m\\u754c\\033[0m\\u00e9'\r")
        t.until(lambda: t.contains("界é".encode()))
        t.send(b"cat\r")
        t.drain(0.2)
        t.send(b"\x1a")
        t.until(lambda: t.contains(b"Stopped"))
        t.send(b"fg\r")
        t.drain(0.15)
        t.last = b""
        t.send(b"\x03")
        t.until(lambda: b"\x1b[?2004h" in t.last)
        t.send(b"export ALIVE=$((37+5)); echo $ALIVE\r")
        t.until(lambda: t.contains(b"42"))
        t.send(b"printf '\\033[?1049h\\033[H%s' ALT$ALIVE; read -r line; printf '\\033[?1049l'\r")
        t.until(lambda: t.row(1).startswith(b"ALT42"))
        t.send(b"\r")
        t.until(lambda: t.contains(b"Stopped") and not t.row(1).startswith(b"ALT42"))
        t.send(b"printf '\\033]52;c;dGVzdA==\\007\\033]2;hidden-title\\007'; echo $((23+45))\r")
        t.until(lambda: t.contains(b"68"))
        assert b"\x1b]52" not in t.last and b"\x1b]2;" not in t.last
        (active,) = sessions()
        assert active["viewers"] == 1
        t.send(b"export BEFORE=$((800+13))\r\x1dd")
        assert t.wait() == 0
        assert termios.tcgetattr(t.fd)[3] & termios.ICANON
    (detached,) = sessions()
    assert detached["viewers"] == 0 and detached["id"] == active["id"]
    session_id = detached["id"]
    with Term([DORAS, "attach", "--transport", transport, "box", session_id]) as t:
        t.until(lambda: t.contains(b"Stopped"))
        t.send(b"echo RESULT$BEFORE\r")
        t.until(lambda: t.contains(b"RESULT813"))
        t.send(b"echo $((ALIVE*2))\r")
        t.until(lambda: t.contains(b"84"))
        with Term([DORAS, "attach", "box"], 30, 80) as other:
            other.until(lambda: other.contains(b"84"))
            t.until(lambda: t.contains(b"viewing only"))
            other.send(b"stty size\r")
            other.until(lambda: other.contains(b"30 80"))
            t.send(b"\x1dt")
            other.until(lambda: other.contains(b"viewing only"))
            t.until(lambda: not t.contains(b"viewing only"))
            t.send(b"stty size\r")
            t.until(lambda: t.contains(b"40 120"))
            other.send(b"\x1d.")
            assert other.wait() == 0
        os.kill(t.pid, signal.SIGKILL)
        assert t.wait() == -signal.SIGKILL
        assert termios.tcgetattr(t.fd)[3] & termios.ICANON, "terminal left raw after SIGKILL"
    with Term([DORAS, "attach", "box", session_id]) as t:
        t.until(lambda: t.contains(b"84"))
        t.send(b"exit 9\r")
        assert t.wait() == 9
    remaining = sessions()
    assert not remaining, [(s["age_seconds"], s["viewers"]) for s in remaining]
    print(transport, "job control, Unicode, alternate screen, filtering, detach, two viewers, crash restore and reattach passed")
    with Term([*args, "--", "/usr/bin/printf", "%s", "literal $USER"]) as t:
        assert t.wait() == 0
        assert b"literal $USER" in t.last
    print(transport, "short-lived program and literal argv passed")


def privacy():
    lab.shape(50, 0, 0)
    with Term([DORAS, "tty", "-v", "box"]) as t:
        prompt(t)
        t.send(b"a")
        t.until(lambda: t.contains(b"READY> a"))
        before = t.send(b"b")
        first = t.until(lambda: t.contains(b"READY> ab"))
        assert first - before < 0.075, (first - before, "no tentative edit")
        assert b"\x1b[0;4m" in t.last
        t.drain(0.2)
        t.send(b"\x7f")
        t.until(lambda: t.contains(b"READY> a") and not t.contains(b"READY> ab"))
        t.drain(0.2)
        t.send(b"\x15")
        t.until(lambda: not t.contains(b"READY> a"))
        t.send(b"IFS= read -rs -p $'\\120RIVATE' value; unset value; echo OK$((9+2))\r")
        t.until(lambda: t.contains(b"PRIVATE"))
        t.last = b""
        for c in b"Z~!":
            t.send(bytes([c]))
            t.drain(0.14)
        assert b"Z" not in t.last and b"~" not in t.last and b"!" not in t.last
        t.send(b"\r")
        t.until(lambda: t.contains(b"OK11"))
        # echo goes off here without any output. the line still has to stay on
        # this machine until enter, apart from a link check
        t.send(b"stty -echo; read value; stty echo; echo OK$((9+3))\r")
        t.drain(0.6)
        before = lab.counters()[0]
        for c in b"Z~!Z~!Z~!":
            t.send(bytes([c]))
            t.drain(0.05)
        t.drain(0.2)
        assert lab.counters()[0] - before < 200, "hidden keys left one at a time"
        t.send(b"\r")
        t.until(lambda: t.contains(b"OK12"))
        t.send(b"\x1b[200~echo pasted\x1b[201~")
        t.until(lambda: t.contains(b"READY> echo pasted"))
        assert b"\x1b[0;4m" not in t.last
        t.send(b"\x15exit\r")
        assert t.wait() == 0
        assert re.search(rb"\b[1-9]\d* matched, 0 withdrawn", t.last)
    with Term([DORAS, "tty", "--predict", "never", "box"]) as t:
        prompt(t)
        t.send(b"a")
        t.until(lambda: t.contains(b"READY> a"))
        start = t.send(b"b")
        assert t.until(lambda: t.contains(b"READY> ab")) - start >= 0.09
        assert b"\x1b[0;4m" not in t.last
        t.send(b"\x15exit\r")
        assert t.wait() == 0
    lab.shape(0, 0, 0)
    print("live prediction, confirmation, backspace, hidden prompt, paste and prediction off passed")


def continued_line():
    lab.shape(60, 0, 0)
    with Term([DORAS, "tty", "box"]) as t:
        prompt(t)
        t.send(b"e")
        t.until(lambda: t.contains(b"READY> e"))
        t.send(b"cho 'first")
        t.until(lambda: t.contains(b"READY> echo 'first"))
        t.send(b"\r")
        t.until(lambda: t.contains(b"MORE>"))
        t.last = b""
        t.drain(0.1)
        start = t.send(b"x")
        assert t.until(lambda: t.contains(b"MORE> x")) - start < 0.05, "a fresh prompt takes typing at once"
        t.send(b"y")
        t.until(lambda: t.contains(b"MORE> xy"))
        t.send(b"'\r")
        t.until(lambda: any(t.row(i).rstrip() == b"xy" for i in range(1, ROWS)))
        t.send(b"\x1dp")
        t.until(lambda: t.contains(b"prediction off"))
        t.until(lambda: not t.contains(b"prediction off"))
        t.send(b"x")
        t.until(lambda: t.contains(b"READY> x"))
        t.last = b""
        start = t.send(b"y")
        assert t.until(lambda: t.contains(b"READY> xy")) - start >= 0.1
        assert b"\x1b[0;4m" not in t.last
        t.send(b"\x15exit\r")
        assert t.wait() == 0
    lab.shape(0, 0, 0)
    print("continuation prompt and local prediction switch passed")



def editor():
    with Term([DORAS, "tty", "box", "--", "/usr/bin/vim", "-Nu", "NONE", "-i", "NONE",
               "-n", "--noplugin", "sample.txt"]) as t:
        t.until(lambda: t.contains(b"sample.txt"))
        t.send(b"iinteractive \xe7\x95\x8c\rsecond line\x1b")
        t.until(lambda: t.row(2).startswith(b"second line"))
        t.resize(24, 76)
        t.send(b"gg0w")
        t.until(lambda: t.row(1).startswith("interactive 界".encode()))
        t.send(b":wq\r")
        assert t.wait(8) == 0
    assert Path("/home/alice/sample.txt").read_bytes() == "interactive 界\nsecond line\n".encode()
    print("Vim editing, resize, navigation, save and exit passed")


def scrollback():
    for inline in (True, False):
        count = 680
        script = "printf 'H%04d\\n' {1.." + str(count) + "}"
        with Term([DORAS, "tty", "box", "--", "/bin/bash", "-c",
                   script + ("" if inline else "; read -r line")]) as t:
            history = t.capture_history()
            existing = b"existing local work"
            feed(t.vt, existing, len(existing))
            flush(t.screen)
            if not inline:
                t.until(lambda: len(history) >= count - ROWS + 1 and t.contains(b"H0680"))
                t.send(b"\r")
            assert t.wait() == 0
            assert history.count(existing) == 1, "overwrote the prior local screen"
            rows = history + [t.row(i) for i in range(1, ROWS+1)]
            seen = [int(x[1:]) for x in rows if re.fullmatch(rb"H[0-9]{4}", x)]
            assert seen == list(range(1, count+1)), (inline, len(seen), seen[:4], seen[-4:])
    # rows that were on the screen are not sent again. uneven bursts leave gaps
    # between them, which have to be fetched without falling behind
    script = """import os, random, time
r = random.Random(1)
n = 0
for _ in range(80):
    rows = r.choice([1, 2, 8, 45, 90])
    os.write(1, b"".join(b"H%04d\\n" % (n+i+1) for i in range(rows)))
    n += rows
    time.sleep(r.choice([0, 0.02, 0.12]))
os.write(1, b"END %04d" % n)
input()
"""
    lab.shape(50, 0, 0)
    with Term([DORAS, "tty", "box", "--", "/usr/bin/python3", "-c", script]) as t:
        history = t.capture_history()
        t.until(lambda: t.contains(b"END"), 20)
        t.drain(1.5)
        rows = history + [t.row(i) for i in range(1, ROWS+1)]
        count = next(int(x[4:8]) for x in rows if x.startswith(b"END"))
        seen = [int(x[1:]) for x in rows if re.fullmatch(rb"H[0-9]{4}", x)]
        assert seen == list(range(1, count+1)), (count, len(seen), seen[-ROWS:][:4])
        t.send(b"\r")
        assert t.wait() == 0
    lab.shape(0, 0, 0)
    print("local scrollback in order, including a fast exit and uneven bursts, passed")


def large_paste():
    payload = b"\x1b[200~" + b"ab\x1d.d63\x1dtxyz"*50000 + b"\x1b[201~"
    script = (
        "import os,tty,sys;tty.setraw(0);"
        "print('PASTE.OK', flush=True);"
        "data=sys.stdin.buffer.read(int(sys.argv[1]));"
        "assert data==b'\\x1b[200~'+b'ab\\x1d.d63\\x1dtxyz'*50000+b'\\x1b[201~';"
        "print('RECEIVED', flush=True)"
    )
    lab.shape(30, 0, 0)
    for transport in ("tcp", "quic"):
        with Term([DORAS, "tty", "--transport", transport, "box", "--", "/usr/bin/python3",
                   "-c", script, str(len(payload))]) as t:
            t.until(lambda: t.contains(b"PASTE.OK"))
            t.send(payload)
            assert t.wait(10) == 0 and b"RECEIVED" in t.last
    lab.shape(0, 0, 0)
    print("large paste, split escape chords and exact remote bytes passed")


def lifecycle():
    with Term([DORAS, "tty", "--idle-timeout", "1", "box"]) as t:
        prompt(t)
        t.send(b"\x1dd")
        assert t.wait() == 0
        assert len(sessions()) == 1
        # wait on the shell itself so this check does not poll the service
        pid = next(int(path.parent.name) for path in Path("/proc").glob("[0-9]*/comm")
                   if path.read_text().strip() == "bash")
        fd = os.pidfd_open(pid)
        try:
            assert select.select([fd], [], [], 4)[0]
        finally:
            os.close(fd)
    assert sessions() == []
    with Term([DORAS, "tty", "--idle-timeout", "1", "box"]) as t:
        prompt(t)
        t.send(b"cat\r")
        t.drain(0.2)
        t.send(b"\x1dd")
        assert t.wait() == 0
    with Term([DORAS, "tty", "box"]) as other:
        prompt(other)
        other.drain(2.2)
        busy, active = sorted(sessions(), key=lambda s: s["viewers"])
        assert busy["viewers"] == 0 and active["viewers"] == 1
        with lab.client_network():
            assert lab.client(DORAS, "close", "box", busy["id"]).returncode == 0
        assert [s["id"] for s in sessions()] == [active["id"]]
        other.send(b"exit\r")
        assert other.wait() == 0
    print("idle expiry, detached busy job retention and closing just one session passed")


def hidden_typeahead():
    lab.shape(60, 0, 0)
    with Term([DORAS, "tty", "-v", "box"]) as t:
        prompt(t)
        t.send(b"I")
        t.until(lambda: t.contains(b"READY> I"))
        t.send(b"FS= read -rs -p $'\\120RIVATE' value; unset value; echo OK$((9+2))")
        t.until(lambda: t.contains(b"OK$((9+2))"))
        t.send(b"\r")
        t.drain(0.035)
        t.last = b""
        for c in b"Z~!":
            t.send(bytes([c]))
            t.drain(0.05)
        t.until(lambda: t.contains(b"PRIVATE"))
        t.drain(0.25)
        assert not any(c in t.last for c in b"Z~!")
        t.send(b"\r")
        t.until(lambda: t.contains(b"OK11"))
        # bash reads this one with the same editor as its prompt
        t.send(b"read -es value")
        t.until(lambda: t.contains(b"read -es value"))
        t.send(b"\r")
        t.drain(0.3)
        t.last = b""
        for c in b"Z~!":
            t.send(bytes([c]))
            t.drain(0.05)
        t.drain(0.25)
        assert not any(c in t.last for c in b"Z~!")
        t.send(b"\r")
        t.drain(0.3)
        t.send(b"exit\r")
        assert t.wait() == 0
    # a hidden line that is never finished must not reach the next reader
    line = "stty -echo; echo ASK; read -t 1 value; stty echo; echo NEXT; read rest; echo \"<$rest>\""
    with Term([DORAS, "tty", "box", "--", "/bin/bash", "-c", line]) as t:
        t.until(lambda: t.contains(b"ASK"))
        t.drain(0.2)
        t.send(b"half")
        t.until(lambda: t.contains(b"NEXT"))
        t.drain(0.3)
        t.send(b"ok\r")
        assert t.wait() == 0
        assert b"<ok>" in t.last, t.last[-200:]
    # a program that draws its own input, first a name and then a masked secret
    script = (
        "import os,tty;tty.setraw(0);w=lambda b:os.write(1,b);w(b'\\x1b[2J\\x1b[Hname ')\n"
        "while (c:=os.read(0,1))!=b'\\r':w(c)\n"
        "w(b'\\r\\nsecret ')\n"
        "while (c:=os.read(0,1))!=b'\\r':w(b'*')\n"
    )
    for via_shell in (False, True):
        program = ["/usr/bin/python3", "-c", script]
        with Term([DORAS, "tty", "box", *([] if via_shell else ["--", *program])]) as t:
            if via_shell:
                prompt(t)
                t.send(b"exec " + shlex.join(program).replace("\n", "'$'\\n''").encode() + b"\r")
            t.until(lambda: t.row(1).startswith(b"name"))
            t.send(b"a")
            t.until(lambda: t.row(1).startswith(b"name a"))
            start = t.send(b"b")
            assert t.until(lambda: t.row(1).startswith(b"name ab")) - start < 0.05, "no guess after an echo"
            # the start of the secret is typed before its field appears
            t.last = b""
            t.send(b"\r")
            for c in b"Z~!*Z~!":
                t.send(bytes([c]))
                t.drain(0.05)
            t.until(lambda: t.row(2).startswith(b"secret *******"))
            assert not any(c in t.last for c in b"Z~!"), via_shell
            t.send(b"\r")
            assert t.wait() == 0
    # a guess that turns out wrong has to go
    script = "import os,tty;tty.setraw(0);os.write(1,b'\\x1b[2J\\x1b[Hfield ');os.write(1,os.read(0,1))\nwhile os.read(0,1)!=b'\\r':pass"
    with Term([DORAS, "tty", "box", "--", "/usr/bin/python3", "-c", script]) as t:
        t.until(lambda: t.row(1).startswith(b"field"))
        t.send(b"a")
        t.until(lambda: t.row(1).startswith(b"field a"))
        t.send(b"~")
        t.until(lambda: t.row(1).startswith(b"field a~"), 0.1)
        t.until(lambda: t.row(1).rstrip() == b"field a", 1.2)
        t.send(b"\r")
        assert t.wait() == 0
    lab.shape(0, 0, 0)
    print("hidden type-ahead, masked field and withdrawing a wrong guess passed")


def revoke():
    with Term([DORAS, "tty", "box"]) as t:
        prompt(t)
        (device,) = sp.run([DORAS, "devices"], check=True, capture_output=True,
                           **lab.user("alice")).stdout.splitlines()
        sp.run([DORAS, "devices", "--remove", device], check=True, capture_output=True,
               **lab.user("alice"))
        assert t.wait(10) == 255
        assert b"access withdrawn" in t.last
        with lab.client_network():
            assert lab.client(DORAS, "ls", "box", check=False).returncode == 255
    print("revoking a synthetic device ended the active view and prevented re-entry")



def reconnect(transport="auto"):
    with Term([DORAS, "tty", "--transport", transport, "box"]) as t:
        prompt(t)
        # let the shell change the active mouse modes while the client is offline
        gate = Path("/home/alice", "mouse-" + transport)
        os.mkfifo(gate, 0o600)
        os.chown(gate, lab.USERS["alice"], lab.USERS["alice"])
        t.send(b"keep=$((61+2)); printf '\\033[?1002h\\033[?1006h'; echo READY$keep; "
               + b"read -r < " + os.fsencode(gate)
               + b"; printf '\\033[?1002l\\033[?1006l'; echo RETURN$keep\r")
        t.until(lambda: t.contains(b"READY63"))
        assert b"\x1b[?1002h" in t.last and b"\x1b[?1006h" in t.last
        (session,) = sessions()
        drop = now()
        lab.system("ip", "-n", "client", "addr", "del", lab.CLIENT + "/24", "dev", "c0")
        notice = t.until(lambda: t.contains(b"reconnecting"), 12)
        t.send(b"echo do-not-replay\r")
        t.last = b""
        with open(gate, "r+b", buffering=0) as writer:
            writer.write(b"\n")
            rebind = now()
            lab.system("ip", "-n", "client", "addr", "add", "10.98.12.3/24", "dev", "c0")
            resumed = t.until(lambda: not t.contains(b"reconnecting") and t.contains(b"RETURN63"), 16)
        assert b"\x1b[?1002l" in t.last and b"\x1b[?1006l" in t.last
        t.send(b"echo RESTORED$keep\r")
        t.until(lambda: t.contains(b"RESTORED63"))
        assert not t.contains(b"do-not-replay")
        assert [s["id"] for s in sessions()] == [session["id"]]
        t.send(b"exit\r")
        assert t.wait() == 0
    lab.system("ip", "-n", "client", "addr", "del", "10.98.12.3/24", "dev", "c0")
    lab.system("ip", "-n", "client", "addr", "add", lab.CLIENT + "/24", "dev", "c0")
    print(transport, "client address change, automatic login and no offline input replay passed",
          round((notice-drop)*1000), "ms to notice,", round((resumed-rebind)*1000), "ms to restore")


def route_change():
    # both addresses stay usable, only the kernel's preferred source changes
    address = "10.98.12.3/24"
    route = [lab.SERVER + "/32", "dev", "c0"]
    with Term([DORAS, "tty", "box"]) as t:
        prompt(t)
        t.send(b"saved=39; echo BEFORE.$saved\r")
        t.until(lambda: t.contains(b"BEFORE.39"))
        t.last = b""
        lab.system("ip", "-n", "client", "addr", "add", address, "dev", "c0")
        t.drain(0.35)
        assert b"reconnecting" not in t.last
        lab.system("ip", "-n", "client", "route", "add", *route, "src", address.split("/")[0])
        t.until(lambda: b"reconnecting" in t.last)
        t.until(lambda: not t.contains(b"reconnecting") and t.contains(b"BEFORE.39"))
        t.send(b"echo AFTER.$saved\r")
        t.until(lambda: t.contains(b"AFTER.39"))
        t.send(b"exit\r")
        assert t.wait() == 0
    lab.system("ip", "-n", "client", "route", "del", *route)
    lab.system("ip", "-n", "client", "addr", "del", address, "dev", "c0")
    print("kept the view on address addition and followed a new preferred source")


def blocked_udp():
    with lab.client_network():
        lab.system("tc", "qdisc", "add", "dev", "c0", "clsact")
        lab.system("tc", "filter", "add", "dev", "c0", "egress", "protocol", "ip", "flower",
                   "ip_proto", "udp", "dst_port", "4822", "action", "drop")
    try:
        with Term([DORAS, "tty", "-v", "box"]) as t:
            prompt(t)
            assert b" via tcp" in t.last and len(sessions()) == 1
            t.send(b"exit 9\r")
            assert t.wait(8) == 9
    finally:
        with lab.client_network():
            lab.system("tc", "qdisc", "del", "dev", "c0", "clsact")
    print("automatic terminal fallback with UDP blocked opened a single shell")



def setup(binary):
    if not __debug__:
        raise SystemExit("use Python with assertions enabled")
    lab.isolate(binary)
    lab.system("mount", "-t", "devpts", "-o", "newinstance,mode=620,ptmxmode=666", "devpts", "/dev/pts")
    lab.network()
    rc = Path("/home/alice/.bashrc")
    rc.write_text("PS1='READY> '\nPS2='MORE> '\nHISTFILE=/dev/null\n")
    # terminals open a login shell, which reads this file and not .bashrc
    profile = Path("/home/alice/.profile")
    profile.write_text(". ~/.bashrc\nexport FROM_PROFILE=$((40+4))\n")
    for path in (rc, profile):
        os.chown(path, lab.USERS["alice"], lab.USERS["alice"])


def held_line():
    lab.shape(150, 0, 0)
    typed = b"READY> : hello there"
    with Term([DORAS, "tty", "-v", "box"]) as t:
        prompt(t)
        # the correction is still on its way when enter is pressed
        for c in b": hello theer\x7f\x7fre":
            t.send(bytes([c]))
            t.drain(0.08)
        assert t.row(1).rstrip() == typed
        start = t.send(b"\r")
        while now() < start + 0.7:
            t.read(0.01)
            assert t.row(1).rstrip() == typed, (now()-start, "enter hid the typed line")
        assert t.row(2).startswith(b"READY>")
        t.send(b"exit\r")
        assert t.wait() == 0
        assert re.search(rb"\b[1-9]\d* matched, 0 withdrawn", t.last)
    lab.shape(0, 0, 0)
    print("typed line stays visible after enter until the host answers passed")


def quiet_after_typing():
    # more echoes than the host's normal window can be in flight when typing stops
    lab.shape(250, 0, 0)
    with Term([DORAS, "tty", "--no-reconnect", "box"]) as t:
        prompt(t)
        t.send(b"(sleep 2; while :; do sleep 1; date +%N; done) &\r")
        t.until(lambda: t.row(2).startswith(b"[1]"))
        t.drain(0.8)
        for c in b"abcdefghijkl":
            t.send(bytes([c]))
            t.drain(0.085)
        t.drain(16.5)
        assert not t.eof, "a quiet viewer was dropped as stalled"
        t.send(b"\x1dd")
        assert t.wait() == 0
    with lab.client_network():
        for session in json.loads(lab.client(DORAS, "ls", "--json", "box").stdout):
            lab.client(DORAS, "close", "box", session["id"])
    lab.shape(0, 0, 0)
    print("background output after a burst of typing on a slow link passed")


def familiar():
    def call(*args, data=b"", code=0):
        with lab.client_network():
            out = lab.client(DORAS, *args, data=data, check=False)
        assert out.returncode == code, (args, out.returncode, out.stderr)
        return out.stdout
    assert call("box", data=b"echo $((6*7)); shopt -q login_shell && echo login; exit 5\n", code=5) == b"42\nlogin\n"
    assert call("-T", "box", "test -t 1 || echo $((40+3))") == b"43\n"
    assert call("-n", "box", "cat; echo $((40+5))", data=b"unread") == b"45\n"
    assert call("-l", "alice", "box", "umask") == b"0022\n"
    assert call("-L", "1:localhost:1", "box", code=255) == b""
    with Term([DORAS, "-tv", "box", "test -t 1 && echo $((50+6)) \"$0\"; exit 7"]) as t:
        assert t.wait() == 7
        assert b"56" in t.last
    # 320 by 130 is over the cell limit. use the top left part of the window
    with Term([DORAS, "box"], 130, 320) as t:
        prompt(t)
        t.send(b"stty size; echo $FROM_PROFILE $NCURSES_NO_UTF8_ACS; umask\r")
        t.until(lambda: t.contains(b"125 320") and t.contains(b"44 1") and t.contains(b"0022"))
        t.resize(40, 120)
        t.send(b"stty size\r")
        t.until(lambda: t.contains(b"40 120"))
        t.send(b"exit\r")
        assert t.wait() == 0
        assert b"\x1b[2J" not in t.last
    print("familiar flags, piped shell, login environment, umask and an oversized window passed")


def hangup():
    marker = Path("/home/alice/hung")
    with Term([DORAS, "tty", "--idle-timeout", "1", "box"]) as t:
        prompt(t)
        t.send(b"trap 'echo saved > ~/hung' HUP; sleep 300\r")
        t.drain(0.2)
        t.send(b"\x1a")
        t.until(lambda: t.contains(b"Stopped"))
        t.send(b"\x1dd")
        assert t.wait() == 0
        t_end = now() + 2.5
        select.select([], [], [], t_end-now())
        (session,) = sessions()
        assert not marker.exists(), "an idle shell with a stopped job expired"
        with lab.client_network():
            lab.client(DORAS, "close", "box", session["id"])
        limit = now() + 3
        while not marker.exists() and now() < limit:
            select.select([], [], [], 0.05)
        assert marker.read_text() == "saved\n"
        assert not sessions()
    print("stopped job kept past the idle limit and shell hung up before it ends passed")


def update():
    if EARLIER is None:
        print("update check skipped, it needs --earlier with a build of a lower version")
        return
    owner = lab.USERS["bob"]
    path = Path("/home/bob/.local/bin/doras")
    path.parent.mkdir(parents=True)
    os.chown(path.parent.parent, owner, owner)
    os.chown(path.parent, owner, owner)
    current = Path(DORAS).read_bytes()

    def version(program):
        return sp.run([program, "--version"], check=True, capture_output=True, **lab.user("client")).stdout.split()[1]

    def place(program):
        # like an update, a new file under the old name
        new = path.with_name("new")
        new.write_bytes(program)
        os.chown(new, owner, owner)
        new.chmod(0o700)
        new.rename(path)

    def doras(*args, program=DORAS, data=None, code=0):
        with lab.client_network():
            out = lab.client(program, *args, data=data, check=False)
        assert out.returncode == code, (args, out.returncode, out.stderr)
        return out.stdout + out.stderr

    def switched():
        end = now() + 12
        while not os.path.samefile(f"/proc/{service.pid}/exe", path):
            assert now() < end, "the service kept its old program"
            select.select([], [], [], 0.1)

    older = str(lab.BASE / "earlier")
    Path(older).write_bytes(EARLIER)
    os.chmod(older, 0o755)
    old, new = version(older), version(DORAS)
    place(EARLIER)
    service = sp.Popen([path, "install", "--foreground", "--listen", lab.SERVER + ":4823"],
                       stdin=sp.DEVNULL, stdout=sp.PIPE, **lab.user("bob"))
    try:
        address = service.stdout.readline().decode().split()[2]
        doras("pair", address, "--name", "old", "--code-stdin", data=service.stdout.readline().split()[2] + b"\n")
        assert doras("run", "old", "--", "/bin/sh", "-c", "umask") == b"0022\n"
        with Term([DORAS, "tty", "old"]) as t:
            t.until(lambda: t.contains(b"old runs " + old + b", you have " + new))
            t.send(b"echo $((6*7))\r")
            t.until(lambda: t.contains(b"42"))
            t.send(b"\x1du")
            t.until(lambda: t.contains(b"old updated to " + new), 15)
            assert path.read_bytes() == current
            assert not os.path.samefile(f"/proc/{service.pid}/exe", path), "switched under an open terminal"
            t.send(b"echo $((60+7))\r")
            t.until(lambda: t.contains(b"67"))
            t.send(b"exit\r")
            assert t.wait() == 0
        switched()
        assert b"already runs" in doras("update", "old")
        assert doras("run", "old", "--", "/bin/sh", "-c", "umask") == b"0022\n"
        with Term([DORAS, "tty", "old"]) as t:
            t.until(lambda: t.contains(b"$"))
            assert not t.contains(b"you have")
            t.send(b"exit\r")
            assert t.wait() == 0
        assert b"runs a newer doras" in doras("update", "old", program=older, code=255)
        place(EARLIER)
        switched()
        started = now()
        assert b"old updated from " + old + b" to " + new in doras("update", "old")
        took = now() - started
        assert path.read_bytes() == current and os.path.samefile(f"/proc/{service.pid}/exe", path)
        assert [p.name for p in path.parent.iterdir()] == ["doras"], "left temporary files behind"
    finally:
        service.terminate()
        service.wait(timeout=8)
    print(f"update from an open terminal, and in {took:.1f} s from the command line, without a restart passed")


GROUPS = {
    "login": [checks, lambda: login_checks("quic"), lambda: login_checks("tcp"), familiar],
    "typing": [privacy, hidden_typeahead, continued_line, held_line, editor],
    "quiet": [quiet_after_typing],
    "update": [update],
    "life": [large_paste, lifecycle, hangup, scrollback],
    # revoke removes the only paired device, so it stays last
    "network": [reconnect, lambda: reconnect("tcp"), route_change, blocked_udp, revoke],
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="target/release/doras", type=Path)
    parser.add_argument("--earlier", type=Path, help="a build with a lower version, for the update check")
    parser.add_argument("groups", nargs="*", help="all by default, or any of " + ", ".join(GROUPS))
    args = parser.parse_args()
    chosen = args.groups or list(GROUPS)
    if unknown := set(chosen) - set(GROUPS):
        parser.error("unknown group " + ", ".join(sorted(unknown)))
    global EARLIER
    EARLIER = args.earlier and args.earlier.read_bytes()
    setup(args.binary.resolve(strict=True))
    with lab.paired_service("alice", 4822):
        for name in sorted(chosen, key=list(GROUPS).index):
            for check in GROUPS[name]:
                check()


if __name__ == "__main__":
    main()
