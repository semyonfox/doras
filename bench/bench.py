"""baseline of stock ssh vs mosh on a simulated link, run as root
usage: bench.py ssh|sshc|mosh  (sshc is ssh -C)
  each side gets its own pair of network namespaces"""
import json, os, pty, re, select, shutil, statistics as st, subprocess as sp, sys, tempfile, time, fcntl, termios, struct

kind = sys.argv[1]
USER = os.environ["SUDO_USER"]
n = {"ssh": 1, "mosh": 2, "sshc": 3}[kind]
C, S = f"bc{n}", f"bs{n}"
IP = f"10.99.{n}.2"
COLS, ROWS = 120, 40
out = {"kind": kind}

def run(*a, **k): return sp.run(a, check=True, capture_output=True, text=True, **k).stdout
def ns(name, *a): return ["ip", "netns", "exec", name, "sudo", "-u", USER, *a]

def link(delay, loss=0, rate=None):
    for name, dev in ((C, "c0"), (S, "s0")):
        a = ["tc", "-n", name, "qdisc", "replace", "dev", dev, "root", "netem", "limit", "1000"]
        if delay: a += ["delay", f"{delay}ms"]
        if loss: a += ["loss", f"{loss}%"]
        if rate: a += ["rate", rate]
        run(*a)

def stats():
    s = json.loads(run("ip", "-n", C, "-s", "-j", "link", "show", "c0"))[0]["stats64"]
    return s["rx"]["packets"] + s["tx"]["packets"], s["rx"]["bytes"], s["tx"]["bytes"]

class Term:
    def __init__(self, argv, env=None):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.environ.update({"TERM": "xterm-256color", "LANG": "C.UTF-8", **(env or {})})
            os.execvp(argv[0], argv)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    def send(self, b): os.write(self.fd, b)
    def read(self, t):
        r, _, _ = select.select([self.fd], [], [], t)
        try: return os.read(self.fd, 65536) if r else b""
        except OSError: return b""
    def drain(self, t):
        end, buf = time.time() + t, b""
        while (left := end - time.time()) > 0: buf += self.read(left)
        return buf
    def until(self, pat, t):
        start, buf = time.time(), b""
        while time.time() - start < t:
            buf += self.read(0.05)
            if re.search(pat, buf): return time.time() - start
        return None

tmp = tempfile.mkdtemp(prefix="sshbench"); shutil.chown(tmp, USER)
procs = []
try:
    run("ip", "netns", "add", C); run("ip", "netns", "add", S)
    run("ip", "link", "add", "c0", "netns", C, "type", "veth", "peer", "name", "s0", "netns", S)
    for name, dev, ip in ((C, "c0", f"10.99.{n}.1"), (S, "s0", IP)):
        run("ip", "-n", name, "addr", "add", ip + "/24", "dev", dev)
        run("ip", "-n", name, "link", "set", dev, "up"); run("ip", "-n", name, "link", "set", "lo", "up")
        run("ip", "netns", "exec", name, "ethtool", "-K", dev, "tso", "off", "gso", "off", "gro", "off")

    draw = f"{tmp}/draw.py"
    open(draw, "w").write(f"""import sys,time
mode=sys.argv[1];full=mode!='spinner'
end=time.time()+5;i=0
rows=['\\x1b[38;5;%dm'%(16+r)+('line %d some agent output here '%r*4)[:{COLS-2}] for r in range(400)]
sys.stdout.write('\\x1b[2J')
while time.time()<end:
    i+=1;o=i if mode=='scroll' else 0
    body='\\r\\n'.join(rows[(o+k)%400]+'\\x1b[K' for k in range({ROWS-2}))
    s='\\x1b[H'+(body if full or i==1 else '')+'\\x1b[{ROWS-1};1H\\x1b[0m'+'|/-\\\\\\\\'[i%4]+' frame'
    sys.stdout.write(s);sys.stdout.flush();time.sleep(1/60)
""")
    for k in ("host", "user"):
        run("sudo", "-u", USER, "ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", f"{tmp}/{k}")
    opts = ["-F", "/dev/null", "-p", "2222", "-i", f"{tmp}/user", "-o", "IdentitiesOnly=yes",
            "-o", f"UserKnownHostsFile={tmp}/kh", "-o", "StrictHostKeyChecking=yes"]
    open(f"{tmp}/kh", "w").write(f"[{IP}]:2222 " + open(f"{tmp}/host.pub").read())
    if kind != "mosh":
        if kind == "sshc": opts.append("-C")
        open(f"{tmp}/cfg", "w").write(f"Port 2222\nHostKey {tmp}/host\nAuthorizedKeysFile {tmp}/user.pub\n"
            f"UsePAM no\nStrictModes no\nPidFile none\nPasswordAuthentication no\n")
        procs.append(sp.Popen(ns(S, "/usr/sbin/sshd", "-D", "-f", f"{tmp}/cfg"), stderr=sp.DEVNULL)); time.sleep(0.5)
        def timed():
            r = []
            for _ in range(4):
                t = time.time(); run(*ns(C, "ssh", *opts, f"{USER}@{IP}", "true")); r.append(time.time() - t)
            return st.median(r) * 1000
        link(0); base = timed(); link(50); slow = timed()
        out["connect_and_run_ms"] = {"rtt0": round(base), "rtt100": round(slow), "round_trips": round((slow - base) / 100, 1)}
        def open_term(): return Term(ns(C, "ssh", *opts, "-tt", f"{USER}@{IP}", "env PS1='RDY ' bash --norc --noprofile"))
    else:
        port = [60000]
        def open_term():
            port[0] += 1
            o = sp.run(ns(S, "env", "LANG=C.UTF-8", "mosh-server", "new", "-i", IP, "-p", str(port[0]), "--",
                          "env", "PS1=RDY ", "bash", "--norc", "--noprofile"), capture_output=True, text=True)
            key = re.search(r"MOSH CONNECT \d+ (\S+)", o.stdout + o.stderr).group(1)
            return Term(ns(C, "env", f"MOSH_KEY={key}", "MOSH_PREDICTION_DISPLAY=never", "LANG=C.UTF-8",
                           "TERM=xterm-256color", "mosh-client", IP, str(port[0])))

    link(50); t = open_term(); assert t.until(rb"RDY", 8), "no prompt"; t.drain(4)
    a = stats(); t.send(b"x"); t.drain(4); b = stats()
    out["one_keystroke_4s"] = {"packets": b[0] - a[0], "bytes": b[1] + b[2] - a[1] - a[2]}
    t.send(b"\x15"); t.drain(1)
    for mode in ("full", "scroll", "spinner"):
        a = stats(); t.send(f"python3 {draw} {mode}\r".encode()); t.drain(6); b = stats()
        out[f"redraw_60fps_{mode}_KBps"] = round((b[1] - a[1]) / 5 / 1000, 1)
    t.send(b"clear; stty -icanon; cat\r"); t.drain(1.5)

    for loss in (0, 5):
        link(50, loss); lat = []; t.drain(0.5)
        for i in range(60):
            ch = b"aegijkovwxyz"[i % 12:i % 12 + 1]; s = time.time(); t.send(ch)
            d = t.until(re.escape(ch), 3); lat.append((d or 3) * 1000)
            t.drain(max(0, 0.12 - (time.time() - s)))
        lat.sort()
        out[f"echo_ms_loss{loss}"] = {"p50": round(lat[30]), "p95": round(lat[57]), "max": round(lat[-1])}
    link(50, 0, "5mbit"); t.send(b"\x03"); t.drain(2)
    t.send(b"yes 'some build output flooding the terminal, line after line'\r"); t.drain(5)
    s = time.time(); t.send(b"\x03"); d = t.until(rb"RDY $|RDY\s*(\x1b\[[0-9;?]*[a-zA-Z])*$", 12)
    out["ctrl_c_during_flood_5mbit_ms"] = round(d * 1000) if d else ">12000"
    os.kill(t.pid, 15)
finally:
    for p in procs: p.terminate()
    for name in (C, S):
        pids = sp.run(["ip", "netns", "pids", name], capture_output=True, text=True).stdout.split()
        for p in pids: sp.run(["kill", p])
        sp.run(["ip", "netns", "del", name], capture_output=True)
    shutil.rmtree(tmp, ignore_errors=True)
print(json.dumps(out, indent=1))
