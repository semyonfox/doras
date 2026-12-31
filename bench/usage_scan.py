"""how ssh really gets used and how it fails, from agent transcripts and shell history
prints counts only: no hosts, users, paths, remote commands or output leave the machine
runs over stdin: ssh host 'nice python3 -I -' < usage_scan.py"""
import glob, hashlib, json, os, random, re, statistics as st, sys, time
from collections import Counter, defaultdict
from datetime import datetime

H = os.path.expanduser("~")
TOOLS = "ssh|scp|sftp|rsync|mosh|autossh|ssh-copy-id|ssh-keyscan|ssh-keygen|ssh-add"
# a tool only counts at a command position, so prose and grep patterns are mostly skipped
CMD = re.compile(r"(?:^|[;&|(`\n]|\$\(|\b(?:do|then|else|time|nohup|exec|sudo|nice)\s)\s*"
                 r"(?:\w+=\S*\s+)*(?:timeout\s+(?:-\S+\s+)*\S+\s+)?(?:sshpass\s+\S+(?:\s+\S+)?\s+)?"
                 rf"(tailscale\s+ssh|{TOOLS})\s+(?=[-\w'\"$~./<{{])")
TAKES_ARG = set("BbcDEeFIiJLlmOopPQRSWw")
KNOWN = set("bash sh zsh python3 python node docker systemctl journalctl sudo cat ls cd echo git tmux curl grep find df free "
            "uptime hostname uname ps ss ip tail head sed awk jq psql sqlite3 rm mkdir cp mv tar rsync test true export set "
            "for if nvidia-smi npm pnpm tailscale tee date which command du stat pgrep kill nix crontab env timeout".split())
FAIL = [(k, re.compile(p, re.I)) for k, p in [
    ("tailscale browser check", r"Tailscale SSH requires an additional check"),
    ("host key changed", r"REMOTE HOST IDENTIFICATION HAS CHANGED"),
    ("host key unknown", r"Host key verification failed|No \S+ host key is known"),
    ("too many auth failures", r"Too many authentication failures"),
    ("permission denied", r"Permission denied \((?:publickey|password|keyboard)|Permission denied, please try again"),
    ("name not found", r"Could not resolve hostname"),
    ("connect timed out", r"ssh: connect to host .*timed out|Connection timed out during banner|Operation timed out"),
    ("connection refused", r"ssh: connect to host .*refused"),
    ("no route", r"ssh: connect to host .*(?:No route|unreachable)"),
    ("dropped mid-session", r"client_loop: send disconnect|Broken pipe|Connection (?:reset|closed) by|kex_exchange_identification|Timeout, server .* not responding"),
    ("proxy or tunnel failed", r"websocket: bad handshake|stdio forwarding failed|Could not request local forwarding|remote port forwarding failed"),
    ("sudo wanted a terminal or password", r"sudo: (?:a terminal is required|a password is required|no tty)"),
    ("quoting or shell syntax", r"unexpected EOF while looking|syntax error near|unmatched [\"']|parse error near|unterminated quoted"),
    ("remote command not found", r"command not found|: not found$"),
    ("tool or timeout killed it", r"Command timed out after|Exit code (?:124|143|137)\b|exited with code 124"),
]]
CONNECT = {"tailscale browser check", "host key changed", "host key unknown", "too many auth failures", "permission denied",
           "name not found", "connect timed out", "connection refused", "no route", "dropped mid-session", "proxy or tunnel failed"}

def words(s):
    """tokens up to the end of this simple command, quotes kept as one token"""
    out, cur, q, i = [], "", "", 0
    while i < len(s):
        c = s[i]
        if q:
            cur += c
            if c == "\\" and q == '"' and i + 1 < len(s): i += 1; cur += s[i]
            elif c == q: q = ""
        elif c in "'\"": q = c; cur += c
        elif c == "\\" and i + 1 < len(s): i += 1; cur += "" if s[i] == "\n" else s[i]
        elif c in ";|&\n)" and not (c == "&" and cur.endswith(">")): break
        elif c.isspace():
            if cur: out.append(cur); cur = ""
        else: cur += c
        i += 1
    if cur: out.append(cur)
    return out, s[i:i + 1]

def host_kind(h):
    h = h.strip("'\"").split("@")[-1]
    if h.startswith("$") or not h: return "variable"
    if re.fullmatch(r"100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d+\.\d+", h): return "tailnet ip"
    if re.fullmatch(r"[\d.]+|\[?[0-9a-f:]+:[0-9a-f:]+\]?", h): return "other ip"
    return "domain" if "." in h else "short name or alias"

def shape(cmd):
    for m in CMD.finditer(cmd):
        tool = re.sub(r"\s+", " ", m.group(1)); w, end = words(cmd[m.end():])
        d = {"tool": tool, "opts": set(), "host": None}
        if tool in ("ssh", "tailscale ssh", "mosh", "autossh"):
            i = 0
            while i < len(w):
                t = w[i]
                if t.startswith("-") and len(t) > 1 and not t.startswith("--"):
                    j = 1
                    while j < len(t):
                        f = t[j]
                        if f in TAKES_ARG:
                            a = t[j + 1:]
                            if not a: i += 1; a = w[i] if i < len(w) else ""
                            k = re.match(r"['\"]?(\w+)", a)
                            d["opts"].add("-o " + k.group(1) if f == "o" and k else "-" + f)
                            break
                        d["opts"].add("-" + f); j += 1
                elif t.startswith("--"): d["opts"].add("--long")
                else: break
                i += 1
            if i >= len(w): continue
            d["host"] = w[i]; rest = [x for x in w[i + 1:] if not re.match(r"\d?[<>]", x)]
            heredoc = any("<<" in x for x in w[i + 1:]); r = " ".join(rest).strip()
            body = r.strip("'\"").strip()
            first = re.match(r"(?:\w+=\S*\s+)*([\w./-]+)", body)
            name = os.path.basename(first.group(1)) if first else ""
            d["remote"] = "interactive or forward only" if not r and not heredoc else name if name in KNOWN else "stdin script" if heredoc and not name else "other"
            d["stdin"] = heredoc or any(re.match(r"<(?!<)", x) for x in w[i + 1:])
            d["steps"] = len(re.findall(r"&&|\|\||;|\n|\|", body)) + 1 if r else 0
            d["nested"] = bool(re.search(r"\\[\"'$]|'\"'\"'|'\\''", r)) or (r[:1] == '"' and "'" in body) or (r[:1] == "'" and '"' in body)
        elif tool in ("scp", "rsync", "sftp"):
            h = [x for x in w if re.match(r"^['\"]?[\w.@$-]+:", x) and not x.startswith("-")]
            if not h and tool != "sftp": continue
            d["host"] = h[0].split(":")[0] if h else ""
            d["direction"] = "push" if h and w and w[-1] == h[0] else "pull"
        yield d

def text(c):
    if isinstance(c, str): return c
    if isinstance(c, list): return "\n".join(x.get("text") or "" for x in c if isinstance(x, dict))
    return json.dumps(c) if c else ""

def ts(o):
    try: return datetime.fromisoformat(o["timestamp"].replace("Z", "+00:00")).timestamp()
    except Exception: return None

def opencode(path):
    """the same tuples as calls(), from opencode's database, opened read-only"""
    import sqlite3
    c = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    q = """select data from part where json_extract(data,'$.type')='tool' and json_extract(data,'$.tool')='bash'
           and (data like '%ssh%' or data like '%scp %' or data like '%rsync%')"""
    for (raw,) in c.execute(q):
        s = json.loads(raw).get("state") or {}
        cmd = (s.get("input") or {}).get("command") or ""
        if not CMD.search(cmd): continue
        t = s.get("time") or {}; code = (s.get("metadata") or {}).get("exit")
        yield (t.get("start") or 0) / 1000 or None, cmd, s.get("status") == "error" or code not in (0, None), str(s.get("output") or s.get("error") or ""), ((t.get("end") or 0) - (t.get("start") or 0)) / 1000

def calls(path):
    """(start, command, failed, output, seconds) for every shell call that mentions ssh"""
    codex, pend = "/.codex/" in path, {}
    try: f = open(path, "rb")
    except OSError: return
    with f:
        for line in f:
            if not (any(t in line for t in (b"ssh", b"scp", b"rsync", b"sftp", b"mosh")) or (pend and any(k.encode() in line for k in pend))): continue
            try: o = json.loads(line)
            except ValueError: continue
            if codex:
                p = o.get("payload") or {}
                if not isinstance(p, dict): continue
                if p.get("type") in ("function_call", "custom_tool_call", "local_shell_call"):
                    raw = p.get("arguments") or p.get("input") or p.get("action") or ""
                    try: a = json.loads(raw) if isinstance(raw, str) else raw
                    except ValueError: a = None
                    if isinstance(a, dict): c = a.get("cmd") or a.get("command") or ""; cs = [" ".join(c[2:] if len(c) > 2 and c[1] in ("-c", "-lc") else c) if isinstance(c, list) else c]
                    else:
                        cs = []
                        for m in re.finditer(r"\bcmd[\"']?\s*:\s*(\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`)", str(raw)):
                            s = m.group(1)
                            try: cs.append(json.loads(s) if s[0] == '"' else s[1:-1].replace("\\n", "\n"))
                            except ValueError: pass
                    c = "\n".join(x for x in cs if isinstance(x, str))
                    if CMD.search(c): pend[p.get("call_id") or p.get("id") or "?"] = (ts(o), c)
                elif p.get("type") in ("function_call_output", "custom_tool_call_output") and p.get("call_id") in pend:
                    t0, c = pend.pop(p["call_id"]); out = text(p.get("output"))
                    m = re.search(r"exit(?:ed with)? code:? (\d+)|\"exit_code\":\s*(\d+)", out)
                    yield t0, c, bool(m and (m.group(1) or m.group(2)) != "0"), out, (ts(o) or 0) - (t0 or 0)
            else:
                cont = (o.get("message") or {}).get("content") if isinstance(o.get("message"), dict) else None
                for b in cont if isinstance(cont, list) else []:
                    if not isinstance(b, dict): continue
                    if b.get("type") == "tool_use" and b.get("name") == "Bash":
                        c = (b.get("input") or {}).get("command") or ""
                        if CMD.search(c): pend[b["id"]] = (ts(o), c)
                    elif b.get("type") == "tool_result" and b.get("tool_use_id") in pend:
                        t0, c = pend.pop(b["tool_use_id"])
                        yield t0, c, bool(b.get("is_error")), text(b.get("content")), (ts(o) or 0) - (t0 or 0)

def scan(path, seen):
    r = defaultdict(Counter); secs = []; last = {}
    for t0, c, bad, out, dt in (opencode if path.endswith(".db") else calls)(path):
        shapes = list(shape(c))
        if not shapes: continue
        # resumed and forked threads copy earlier calls into a new file
        key = hashlib.sha1(f"{t0}{c}".encode()).digest()[:8]
        if key in seen: r["calls"]["duplicate, ignored"] += 1; continue
        seen.add(key)
        for d in shapes:
            r["tool"][d["tool"]] += 1
            for o in d["opts"]: r["option"][o] += 1
            if d["host"]:
                r["host"][host_kind(d["host"])] += 1; r["user given"]["yes" if "@" in d["host"] else "no"] += 1
                h = hash(d["host"].split("@")[-1])
                if t0 and h in last: r["gap since last connection to same host"]["under 1 min" if t0 - last[h] < 60 else "1 to 10 min" if t0 - last[h] < 600 else "longer"] += 1
                if t0: last[h] = t0
            if "remote" in d:
                r["remote command starts with"][d["remote"]] += 1
                r["remote form"]["script on stdin" if d["stdin"] else "none" if not d["steps"] else "one step" if d["steps"] == 1 else "2 to 5 steps" if d["steps"] < 6 else "6+ steps"] += 1
                if d["nested"]: r["remote form"]["nested quotes"] += 1
            if "direction" in d: r["copy"][d["tool"] + " " + d["direction"]] += 1
        # look for failures only when the call failed or ssh itself complained, output can quote old logs
        hit = [k for k, p in FAIL if p.search(out[-20000:])] if bad else []
        kind = "connect" if CONNECT & set(hit) else "remote side" if hit else "nonzero, no known ssh error" if bad else "ok"
        # a pipe or a trailing echo hides ssh's exit code, so also look for ssh's own words at the start of a line
        quiet = [] if hit else [k for k, p in FAIL if k in CONNECT and re.search(r"(?m)^(?:ssh: |Host key|Connection (?:closed|reset|timed)|\S+@\S+: Permission|kex_|client_loop)", out[-20000:]) and p.search(out[-20000:])]
        if kind == "ok" and quiet:
            kind = "connect, exit code hidden"
            for k in quiet: r["hidden failure"][k] += 1
        r["calls"][kind] += 1
        if any(d.get("nested") for d in shapes): r["calls with nested quotes"][kind] += 1
        for k in hit: r["failure"][k] += 1
        if kind == "ok" and len(shapes) == 1 and shapes[0].get("steps") == 1 and shapes[0]["remote"] in ("true", "hostname", "uptime", "echo") and 0 < dt < 120: secs.append(dt)
        if t0: r["month"][time.strftime("%Y-%m", time.gmtime(t0))] += 1
    return {k: dict(v) for k, v in r.items()}, secs

def history():
    r = defaultdict(Counter)
    for p in (".bash_history", ".zsh_history", ".local/share/zsh/history", ".histfile", ".local/share/fish/fish_history"):
        try: t = open(f"{H}/{p}", errors="ignore").read()
        except OSError: continue
        for l in t.splitlines():
            l = re.sub(r"^(: \d+:\d+;|- cmd: )", "", l)
            for d in shape(l):
                r["tool"][d["tool"]] += 1
                if d["host"]: r["host"][host_kind(d["host"])] += 1
                for o in d["opts"]: r["option"][o] += 1
                if "remote" in d: r["remote command starts with"][d["remote"]] += 1
    return {k: dict(v.most_common(15)) for k, v in r.items()}

if __name__ == "__main__":
    t = time.time(); roots = [f"{H}/.claude/projects", f"{H}/.codex/sessions", f"{H}/.codex/archived_sessions"]
    files = [p for root in roots for p in glob.glob(root + "/**/*.jsonl", recursive=True)]
    files += glob.glob(f"{H}/.local/share/opencode/opencode.db")
    total, secs = defaultdict(Counter), []
    # random order and one at a time, so a busy machine can stop early and still give a fair sample
    budget, done, read = float(os.environ.get("BUDGET", "480")), 0, 0
    sized = sorted(((os.stat(p).st_mtime, os.stat(p).st_size, p) for p in files if os.path.exists(p)))
    random.Random(1).shuffle(sized); seen = set()
    oldest = None
    for mtime, size, p in sized:
        if time.time() - t > budget: break
        r, s = scan(p, seen)
        done += 1; read += size; oldest = min(oldest or mtime, mtime); secs += s
        for k, v in r.items(): total[k].update(v)
    secs.sort()
    print(json.dumps({"files": len(files), "files_read": done, "mb_read": read >> 20, "mb_total": sum(x[1] for x in sized) >> 20,
        "oldest_file_read": time.strftime("%Y-%m-%d", time.gmtime(oldest)) if oldest else None, "scan_seconds": round(time.time() - t, 1),
        "transcripts": {k: dict(v.most_common(60)) for k, v in total.items()},
        "trivial_command_seconds": {"n": len(secs), "p50": round(st.median(secs), 2), "p90": round(secs[int(len(secs) * .9)], 2)} if secs else None,
        "shell_history": history()}, indent=1))
