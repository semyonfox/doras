"""record a terminal app while keys are typed into it at human speed, never sending a prompt
usage: record.py NAME [--ready SECONDS] [--script NAME] -- command...   writes tests/recordings/NAME.jsonl
outputs include the tty mode sampled at the same time as the bytes"""
import argparse, base64, fcntl, json, os, pty, random, select, signal, struct, sys, termios, time
ap = argparse.ArgumentParser(); ap.add_argument("name"); ap.add_argument("--ready", type=float, default=6); ap.add_argument("--script", default="prose"); ap.add_argument("--pre", default="")
ap.add_argument("--cols", type=int, default=100); ap.add_argument("--rows", type=int, default=32)
at = sys.argv.index("--"); a = ap.parse_args(sys.argv[1:at]); cmd = sys.argv[at + 1:]
LEFT, RIGHT, BS, CU = "\x1b[D", "\x1b[C", "\x7f", "\x15"
prose = list("fix the login bug in the settings page, then run the tests and tell me what broke. ") + list("teh") + [BS] * 3 + list("the second line should be long enough to wrap around the edge of the input box so we can see it move") + [LEFT] * 6 + list("really ") + [RIGHT] * 6 + list(" ok") + [BS] * 4
other = list("can you look at why sign up fails on mobile? ") + list("i thnk") + [BS] * 3 + list("ink it's the email check, (see src/auth.ts:42) but i'm not sure") + [LEFT] * 9 + [BS] * 4 + list("really ") + [RIGHT] * 4 + [LEFT] * 2 + [BS] + [RIGHT] * 7 + list(". add a test, then open a pr with \"fix: email check\" as the title and keep the diff small") + [BS] * 12 + list("tiny please")
scripts = {"prose": prose, "other": other, "slash": list("/mo") + [BS] * 3 + list("@src") + [BS] * 4 + list("hello there"), "shell": list("ls -la /usr/share | grep doc") + [BS] * 3 + list("man") + [LEFT] * 5 + list("xy") + [BS] * 2,
           "vim": ["i"] + list("the quick brown fox jumps over the lazy dog") + ["\r"] + list("second line of text") + [BS] * 4 + ["\x1b"] + list("0wdwA") + list(" end") + ["\x1b"],
           "secret": list("echo hi; read -s -p 'Password: ' x") + ["\r"] + list("hunter2 not real") + [BS] * 3 + ["\r"] + list("echo done")}
random.seed(a.name)
gate, release = os.pipe()
os.set_inheritable(gate, True)
scripts["typeahead"] = (
    list(f"read -u {gate} go; read -s -p 'Password: ' x") + ["\r"] +
    list("git st") + [None] + list("hunter2 not real") + ["\r"] + list("echo done")
)
keys = scripts[a.script]
header = {"cols": a.cols, "rows": a.rows, "cmd": os.path.basename(cmd[0])}
if a.script in ("secret", "typeahead"):
    start = keys.index(None) if None in keys else keys.index("\r") + 1
    header["private"] = [start, keys.index("\r", start) - keys.count(None)]
pid, fd = pty.fork()
if pid == 0:
    for k in list(os.environ):
        if k.startswith(("CLAUDE", "T3", "ANTHROPIC")): del os.environ[k]
    if a.script != "typeahead":
        os.close(gate)
    os.environ.update(TERM="xterm-256color", COLORTERM="truecolor", LANG="C.UTF-8"); os.execvp(cmd[0], cmd)
os.close(gate)
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", a.rows, a.cols, 0, 0))
t0 = time.time(); ev = []
def pump(sec):
    end = time.time() + sec
    while (left := end - time.time()) > 0:
        if select.select([fd], [], [], left)[0]:
            try: b = os.read(fd, 65536)
            except OSError: return False
            if not b: return False
            flags = termios.tcgetattr(fd)[3]
            mode = "raw" if not flags & termios.ICANON else "line" if flags & termios.ECHO else "silent"
            ev.append([round(time.time() - t0, 4), "o", base64.b64encode(b).decode(), mode])
            # answer the questions a real terminal would, or some apps wait
            for q, r in ((b"\x1b[6n", b"\x1b[1;1R"), (b"\x1b[c", b"\x1b[?62;22c"), (b"\x1b[>c", b"\x1b[>1;10;0c"), (b"\x1b[>0q", b"\x1bP>|proto\x1b\\"), (b"\x1b]11;?", b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\"), (b"\x1b]10;?", b"\x1b]10;rgb:dddd/dddd/dddd\x1b\\"), (b"\x1b[?u", b"\x1b[?0u")):
                if q in b: os.write(fd, r)
    return True
alive = pump(a.ready)
for k in a.pre.encode().decode("unicode_escape"):
    if alive: os.write(fd, k.encode()); alive = pump(1.5)
for k in keys:
    if not alive: break
    if k is None:
        # hold the shell in line mode until the type-ahead has echoed
        os.write(release, b"go\n")
        alive = pump(0.45)
        if not base64.b64decode(ev[-1][2]).endswith(b"Password: "):
            raise RuntimeError("no password prompt")
        continue
    ev.append([round(time.time() - t0, 4), "i", base64.b64encode(k.encode()).decode()]); os.write(fd, k.encode())
    alive = pump(max(0.05, random.gauss(0.11, 0.05)))
if alive: pump(1)
os.close(release)
os.kill(pid, signal.SIGHUP)
try: os.kill(pid, signal.SIGKILL)
except ProcessLookupError: pass
os.waitpid(pid, 0)
out = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "tests", "recordings", a.name + ".jsonl")
with open(out, "w") as f:
    f.write(json.dumps(header) + "\n"); f.writelines(json.dumps(e) + "\n" for e in ev)
print(a.name, "keys", sum(e[1] == "i" for e in ev), "output bytes", sum(len(base64.b64decode(e[2])) for e in ev if e[1] == "o"), "alive", alive)
