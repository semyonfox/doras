"""Time native commands and OpenSSH with the same users, command and link.

Run via unshare as documented in the README. This lab has no route out, uses
throwaway account files and keys, and loses all its processes on exit.
"""

import argparse
import base64
import contextlib
import json
import os
from pathlib import Path
import selectors
import shutil
import signal
import statistics
import subprocess as sp
import time

SERVER = "10.98.12.2"
CLIENT = "10.98.12.1"
BASE = Path("/run/lab")
DORAS = str(BASE / "doras")
CONTROL = "/home/client/control"
ENV = {"PATH": "/usr/sbin:/usr/bin:/bin", "LANG": "C.UTF-8"}
USERS = {"alice": 30211, "bob": 30212, "client": 30213, "sshd": 30215, "nobody": 65534}
LINKS = {
    "local": (0, 0, 0),
    "wan": (50, 0, 0),
    "cellular": (150, 128, 1),
}


def system(*args):
    return sp.run(args, check=True, stdout=sp.PIPE, env=ENV, timeout=10).stdout


def user(name):
    uid = USERS[name]
    home = "/home/" + name
    return dict(
        user=uid,
        group=uid,
        extra_groups=[],
        cwd=home,
        env=ENV | dict(HOME=home, USER=name, LOGNAME=name, XDG_RUNTIME_DIR=f"/run/user/{uid}"),
    )


def client(*args, data=None, check=True):
    return sp.run(args, input=data, capture_output=True, timeout=25, check=check, **user("client"))


def isolate(binary):
    if os.getpid() != 1 or os.readlink("/proc/self") != "1" or os.geteuid() != 0:
        raise SystemExit("use the README's unshare command inside a new PID, mount and network namespace")
    if [link["ifname"] for link in json.loads(system("ip", "-j", "link", "show"))] != ["lo"]:
        raise SystemExit("refusing to run in a connected network")

    system("mount", "--make-rprivate", "/")
    system("mount", "-t", "tmpfs", "-o", "mode=755,size=160m,nosuid,nodev", "tmpfs", "/run")
    BASE.mkdir()
    shutil.copyfile(binary, DORAS)
    os.chmod(DORAS, 0o755)
    os.chdir(BASE)
    for path in ("/home", "/etc/pam.d", "/tmp"):
        mode = "1777" if path == "/tmp" else "755"
        system("mount", "-t", "tmpfs", "-o", f"mode={mode},size=32m,nosuid,nodev", "tmpfs", path)
    files = {
        "passwd": "root:x:0:0:root:/root:/bin/bash\n",
        "shadow": "root:!:19000:0:99999:7:::\n",
        "group": "root:x:0:\n",
    }
    for name, uid in USERS.items():
        files["passwd"] += f"{name}:x:{uid}:{uid}::/home/{name}:/bin/bash\n"
        files["shadow"] += f"{name}:*:19000:0:99999:7:::\n"
        files["group"] += f"{name}:x:{uid}:\n"
        for path in [Path("/home", name), Path("/run/user", str(uid))]:
            path.mkdir(mode=0o700, parents=True)
            os.chown(path, uid, uid)
    for name, text in files.items():
        (BASE / name).write_text(text)
        if name == "shadow":
            (BASE / name).chmod(0o600)
        system("mount", "--bind", BASE / name, "/etc/" + name)
    Path("/etc/pam.d/doras").write_text(
        "auth required pam_permit.so\naccount required pam_permit.so\nsession required pam_permit.so\n"
    )


def network():
    system("ip", "link", "set", "lo", "up")
    system("ip", "netns", "add", "client")
    system("ip", "link", "add", "s0", "type", "veth", "peer", "name", "c0", "netns", "client")
    for prefix, dev, ip in [([], "s0", SERVER), (["-n", "client"], "c0", CLIENT)]:
        system("ip", *prefix, "addr", "add", ip + "/24", "dev", dev)
        # Linux announces itself over IPv6 for the first seconds, and the checks
        # count bytes
        system("ip", *prefix, "link", "set", dev, "addrgenmode", "none")
        system("ip", *prefix, "link", "set", dev, "up")
    system("ip", "-n", "client", "link", "set", "lo", "up")
    for prefix, dev in [([], "s0"), (["ip", "netns", "exec", "client"], "c0")]:
        system(*prefix, "ethtool", "-K", dev, "tso", "off", "gso", "off", "gro", "off")


@contextlib.contextmanager
def client_network():
    with open("/proc/self/ns/net", "rb") as original, open("/run/netns/client", "rb") as remote:
        os.setns(remote.fileno(), os.CLONE_NEWNET)
        try:
            yield
        finally:
            os.setns(original.fileno(), os.CLONE_NEWNET)


def shape(delay, rate, loss):
    for i, (prefix, dev) in enumerate([([], "s0"), (["-n", "client"], "c0")]):
        args = ["tc", *prefix, "qdisc", "replace", "dev", dev, "root", "netem", "limit", "200"]
        if delay:
            args += ["delay", f"{delay}ms"]
        if loss:
            args += ["loss", f"{loss}%", "seed", str(45 + i)]
        if rate:
            args += ["rate", f"{rate if i else 3 * rate}kbit"]
        system(*args)


def sshd(migration=False):
    Path("/run/sshd").mkdir()
    host = BASE / "host"
    key = Path("/home/client/id")
    for name, path in [("root", host), ("client", key)]:
        sp.run(
            ["/usr/bin/ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", path],
            check=True,
            **(user("client") if name == "client" else {"env": ENV}),
        )
    Path("/home/alice/allowed").write_bytes(key.with_suffix(".pub").read_bytes())
    Path("/home/client/known").write_bytes(
        f"[{SERVER}]:2222 ".encode() + host.with_suffix(".pub").read_bytes()
    )
    cfg = BASE / "sshd_config"
    cfg.write_text(f"""ListenAddress {SERVER}
Port 2222
HostKey {host}
PermitRootLogin no
AllowUsers alice
AuthorizedKeysFile /home/alice/allowed
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
PidFile none
""")
    if migration:
        # the lab's sshd doesn't use PAM to set the user runtime directory
        with cfg.open("a") as out:
            out.write(f"SetEnv XDG_RUNTIME_DIR=/run/user/{USERS['alice']}\n")
    daemon = sp.Popen(
        ["/usr/sbin/sshd", "-D", "-e", "-f", cfg], env=ENV, stdin=sp.DEVNULL, stderr=sp.PIPE
    )
    if b"Server listening" not in daemon.stderr.readline():
        raise RuntimeError("could not start the temporary OpenSSH server")
    return daemon


def user_manager():
    """Run a separate systemd user manager in the lab's delegated cgroup."""
    if Path("/proc/self/cgroup").read_text().strip() != "0::/":
        raise SystemExit("use the README's delegated scope and --cgroup")
    mount = BASE / "cgroup"
    mount.mkdir()
    system("mount", "-t", "cgroup2", "cgroup2", mount)
    if any(p.is_dir() for p in mount.iterdir()):
        raise SystemExit("expected an empty delegated scope")
    system("mount", "--bind", mount, "/sys/fs/cgroup")
    group = mount / "alice"
    group.mkdir()
    uid = USERS["alice"]
    for path in [group, group / "cgroup.procs", group / "cgroup.subtree_control", group / "cgroup.threads"]:
        os.chown(path, uid, uid)

    Path("/run/systemd/system").mkdir(parents=True)
    units = BASE / "units"
    units.mkdir()
    unit = "[Unit]\nDescription=Test unit\nDefaultDependencies=no\n"
    for name in ("basic.target", "default.target", "sockets.target", "timers.target",
                 "paths.target", "shutdown.target", "app.slice"):
        (units / name).write_text(unit)
    for name in ("exit.target", "systemd-exit.service"):
        (units / name).symlink_to(Path("/usr/lib/systemd/user", name))
    runtime = Path("/run/user", str(uid))
    ready = runtime / "ready"
    os.mkfifo(ready)
    os.chown(ready, uid, uid)
    (units / "ready.service").write_text(
        unit + f"[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/sh -c 'echo ready > {ready}'\n"
    )
    address = f"unix:path={runtime}/bus"
    bus = sp.Popen(
        ["dbus-daemon", "--session", "--nofork", "--print-address=1", "--address=" + address],
        stdin=sp.DEVNULL, stdout=sp.PIPE, **user("alice"),
    )
    if not bus.stdout.readline().startswith(b"unix:"):
        raise RuntimeError("could not start the private user bus")
    env = user("alice")["env"] | dict(
        SYSTEMD_UNIT_PATH=f"/home/alice/.config/systemd/user:{units}",
        SYSTEMD_GENERATOR_PATH="", SYSTEMD_ENVIRONMENT_GENERATOR_PATH="",
        DBUS_SESSION_BUS_ADDRESS=address,
    )
    with ready.open("r+b", buffering=0) as pipe, selectors.DefaultSelector() as selector:
        selector.register(pipe, selectors.EVENT_READ)
        manager = sp.Popen(
            ["/bin/sh", "-ec", f"echo $$ > {group}/cgroup.procs; exec setpriv --reuid={uid} "
             f"--regid={uid} --clear-groups /usr/lib/systemd/systemd --user --unit=ready.service"],
            env=env, cwd="/home/alice", stdin=sp.DEVNULL,
        )
        if not selector.select(10) or pipe.readline() != b"ready\n":
            raise RuntimeError("the private user manager did not start")
    return manager, bus


def migration():
    system("mount", "-t", "devpts", "-o", "newinstance,mode=620,ptmxmode=666", "devpts", "/dev/pts")
    shadow = BASE / "shadow"
    os.chown(shadow, 0, Path("/usr/sbin/unix_chkpwd").stat().st_gid)
    shadow.chmod(0o640)
    # opening a session also calls pam_setcred through the auth stack
    Path("/etc/pam.d/doras").write_text(
        "auth required pam_unix.so\naccount required pam_unix.so\nsession required pam_unix.so\n"
    )
    manager, bus = user_manager()
    old = sshd(migration=True)
    try:
        cfg = Path("/home/client/.ssh/config")
        cfg.parent.mkdir(mode=0o700)
        cfg.write_text(f"""Host box
    HostName {SERVER}
    Port 2222
    BatchMode yes
    IdentityFile /home/client/id
    IdentitiesOnly yes
    UserKnownHostsFile /home/client/known
    StrictHostKeyChecking yes
""")
        for path in (cfg.parent, cfg):
            os.chown(path, USERS["client"], USERS["client"])
        known = Path("/home/client/known")
        allowed = Path("/home/alice/allowed")
        before = allowed.stat().st_mtime_ns
        with client_network():
            saved = known.rename(known.with_suffix(".saved"))
            denied = client(DORAS, "install", "alice@box", check=False)
            assert denied.returncode == 255 and b"Host key verification failed" in denied.stderr
            assert not Path("/home/alice/.config/doras").exists()
            saved.rename(known)
            denied = client(DORAS, "install", "root@box", check=False)
            assert denied.returncode == 255 and b"native root login is disabled" in denied.stderr
            denied = client(DORAS, "--compat", "root@box", "true", check=False)
            assert denied.returncode == 255 and b"Permission denied" in denied.stderr
            installed = client(DORAS, "install", "alice@box", check=False)
            if installed.returncode:
                raise RuntimeError(installed.stderr.decode(errors="replace"))
            assert allowed.stat().st_mtime_ns == before
            assert client(DORAS, "--compat", "alice@box", "id -un").stdout == b"alice\n"
            print("unknown host and root refused, trusted install and original login passed")
            fallback()
        old.terminate()
        old.wait(timeout=8)
        sp.run(["systemctl", "--user", "restart", "doras.service"], check=True, **user("alice"))
        with client_network():
            for transport in ("quic", "tcp"):
                call = client(DORAS, "run", "--transport", transport, "alice@box", "--", "id", "-un")
                assert call.stdout == b"alice\n"
                probe = f"{DORAS} tty --transport {transport} alice@box -- /usr/bin/tty"
                terminal = client("/usr/bin/script", "-qec", probe, "/dev/null")
                assert b"/dev/pts/" in terminal.stdout
            client(DORAS, "connections", "--close")
            shadow.write_text(shadow.read_text().replace(
                "alice:*:19000:0:99999:7:::", "alice:*:19000:0:99999:7::1:",
            ))
            denied = client(DORAS, "run", "--no-share", "alice@box", "--", "true", check=False)
            assert denied.returncode == 255 and b"PAM" in denied.stderr
        print("commands and terminals on both transports after stopping the old server, expired account refused")
    finally:
        if old.poll() is None:
            old.terminate()
            old.wait(timeout=8)
        if Path("/home/alice/.config/systemd/user/doras.service").exists():
            sp.run(["systemctl", "--user", "stop", "doras.service"], timeout=10, **user("alice"))
        sp.run(["systemctl", "--user", "exit"], timeout=8, **user("alice"))
        manager.wait(timeout=8)
        bus.terminate()
        bus.wait(timeout=8)


def fallback():
    box = "alice@box"
    service = lambda action: sp.run(["systemctl", "--user", action, "doras.service"], check=True, **user("alice"))
    tools = Path("/home/client/bin")
    tools.mkdir()
    (tools / "ssh").symlink_to(DORAS)
    linked = ["env", f"PATH={tools}:/usr/bin:/bin"]
    # a link named ssh takes only what ssh takes, and still finds the real one
    assert client(*linked, "ssh", box, "id -un").stdout == b"alice\n"
    assert client(*linked, "ssh", "-V").stderr.startswith(b"OpenSSH")

    refused = client(DORAS, "-A", box, "touch early", check=False)
    assert refused.returncode == 255 and b"doras fallback alice@box" in refused.stderr
    (tools / "ssh").unlink()
    (tools / "ssh").write_text("#!/bin/sh\necho another machine\n")
    (tools / "ssh").chmod(0o755)
    elsewhere = client(*linked, DORAS, "fallback", box, check=False)
    assert elsewhere.returncode == 255 and b"different machine or account" in elsewhere.stderr
    client(DORAS, "fallback", box)
    call = client(DORAS, "-A", box, "id -un; cat", data=b"input")
    assert (call.stdout, call.stderr) == (b"alice\ninput", b"")

    service("stop")
    call = client(DORAS, box, "echo ran >>once; cat; exit 7", data=b"input", check=False)
    assert (call.returncode, call.stdout) == (7, b"input") and call.stderr.endswith(b". Using ssh\n"), call
    assert Path("/home/alice/once").read_text() == "ran\n"
    terminal = client("/usr/bin/script", "-qec", f"{DORAS} -t {box} tty", "/dev/null")
    assert b"/dev/pts/" in terminal.stdout
    assert client(DORAS, "run", box, "--", "touch", "early", check=False).returncode == 255
    service("start")
    client(DORAS, "fallback", "--off", box)

    # a host that is still starting. nothing is sent until it answers
    service("stop")
    waiting = [DORAS, "-o", "ConnectTimeout=2", "-o", "ConnectionAttempts=30", box, "echo late >>late; cat"]
    call = sp.Popen(waiting, stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.PIPE, **user("client"))
    time.sleep(3)
    assert call.poll() is None
    service("start")
    assert call.communicate(b"input", timeout=30) == (b"input", b"") and call.returncode == 0
    assert Path("/home/alice/late").read_text() == "late\n"
    client(DORAS, "fallback", box)

    # another identity at the address must not lead to another way in
    profile = next(Path("/home/client/.config/doras/hosts").iterdir())
    saved = profile.read_text()
    for transport in ("auto", "quic", "tcp"):
        profile.write_text(json.dumps(json.loads(saved) | {"pin": "A" * 43, "transport": transport}))
        changed = client(DORAS, box, "touch early", check=False)
        assert changed.returncode == 255 and b"host identity changed" in changed.stderr, changed
        assert b"Using ssh" not in changed.stderr
    profile.write_text(saved)
    client(DORAS, "fallback", "--off", box)
    assert client(DORAS, "-A", box, "touch early", check=False).returncode == 255
    assert not Path("/home/alice/early").exists()
    print("optional ssh fallback ran each command once and never after an identity change")


def counters():
    stats = json.loads(system("ip", "-s", "-j", "link", "show", "s0"))[0]["stats64"]
    return [stats[k]["bytes"] for k in ("rx", "tx")]


def measure(cmd, warm, samples):
    runs = []
    for _ in range(samples):
        if not warm and cmd[0] == DORAS:
            with client_network():
                client(DORAS, "connections", "--close")
        before = counters()
        with client_network():
            start = time.perf_counter()
            result = client(*cmd, check=False)
            elapsed = (time.perf_counter() - start) * 1000
        up, down = [b - a for a, b in zip(before, counters())]
        entry = dict(ms=round(elapsed, 1), code=result.returncode, up=up, down=down)
        if cmd[0] == DORAS and not result.returncode:
            connection = json.loads(result.stdout.splitlines()[0])
            assert connection["shared"] and connection["reused"] == warm
            entry["via"] = connection["transport"]
        runs.append(entry)
    successes = [r for r in runs if r["code"] == 0]
    median = round(statistics.median(r["ms"] for r in successes), 1) if successes else None
    return dict(median_ms=median, failed=len(runs) - len(successes), runs=runs)


@contextlib.contextmanager
def paired_service(account, port):
    service = sp.Popen(
        [DORAS, "install", "--foreground", "--listen", f"{SERVER}:{port}"],
        stdin=sp.DEVNULL, stdout=sp.PIPE, **user(account),
    )
    try:
        addr = service.stdout.readline().decode().split()[2]
        code = service.stdout.readline().split()[2]
        with client_network():
            client(DORAS, "pair", addr, "--name", "box", "--code-stdin", data=code + b"\n")
        yield
    finally:
        with client_network():
            client(DORAS, "connections", "--close", check=False)
        service.terminate()
        service.wait(timeout=8)


def verify():
    """Exercise the native command path, including account isolation."""
    with client_network():
        # observe login lifetime through PAM, including the last QUIC close packet
        policy = Path("/etc/pam.d/doras")
        permit = policy.read_bytes()
        events = BASE / "sessions"
        os.mkfifo(events)
        os.chown(events, USERS["alice"], USERS["alice"])
        hook = BASE / "session-hook"
        hook.write_text(f'#!/bin/sh\necho "$PAM_TYPE" > {events}\n')
        hook.chmod(0o755)
        policy.write_bytes(permit + f"session required pam_exec.so {hook}\n".encode())
        with events.open("r+b", buffering=0) as pipe, selectors.DefaultSelector() as selector:
            selector.register(pipe, selectors.EVENT_READ)
            for flags in (["--no-share"], []):
                client(DORAS, "run", "--transport", "quic", *flags, "box", "--", "true")
                if not flags:
                    client(DORAS, "connections", "--close")
                for event in (b"open_session\n", b"close_session\n"):
                    assert selector.select(2) and pipe.readline() == event, event
        policy.write_bytes(permit)
        print("PAM sessions closed after a direct QUIC call and a shared connection close")
        assert client(DORAS, "run", "box", "--", "id", "-un").stdout == b"alice\n"
        assert client(DORAS, "box", 'printf "%s" "$HOME"').stdout == b"/home/alice"
        assert b"MemAvailable" in client(DORAS, "status", "box").stdout
        # what scripts written for ssh rely on
        usual = [DORAS, "-o", "BatchMode=yes", "-oConnectTimeout=8", "-o", "ServerAliveInterval 15"]
        assert client(*usual, "box", "-T", "-o", "StrictHostKeyChecking=accept-new", "printf ok").stdout == b"ok"
        refused = client(*usual, "-o", "ProxyJump=other", "box", "touch refused", check=False)
        assert refused.returncode == 255 and b"-o ProxyJump=other has no native form" in refused.stderr
        call = client(*usual, "-t", "box", "tty; nope", data=b"", check=False)
        assert (call.returncode, call.stdout) == (127, b"not a tty\n")
        assert call.stderr == b"Pseudo-terminal will not be allocated because stdin is not a terminal.\r\nbash: line 1: nope: command not found\n"
        refused = client(DORAS, "-tt", "box", "touch refused", data=b"", check=False)
        assert refused.returncode == 255 and b"-tt without a terminal here has no native form" in refused.stderr
        # how programs notice that they run on another machine
        where = client(DORAS, "box", "echo $SSH_CONNECTION; echo $SSH_CLIENT").stdout.split()
        assert where[4:] == [*where[:2], where[3]] and where[2:4] == [SERVER.encode(), b"4822"], where
        assert client(DORAS, "run", "box", "--", "printenv", "SSH_CLIENT", check=False).returncode == 1
        terminal = client("/usr/bin/script", "-qec", f"{DORAS} -t box 'test $(tty) = $SSH_TTY && echo named'", "/dev/null")
        assert b"named" in terminal.stdout
        settings = BASE / "environment"
        settings.write_text('# comment\nLAB_SETTING="from the host"\n')
        system("mount", "--bind", settings, "/etc/environment")
        assert client(DORAS, "run", "--no-share", "box", "--", "printenv", "LAB_SETTING").stdout == b"from the host\n"
        system("umount", "/etc/environment")
        closed = client("bash", "-c", f"{DORAS} box 'seq 300000; echo end >finished; exit 3' | head -1; exit ${{PIPESTATUS[0]}}", check=False)
        assert (closed.returncode, closed.stdout, closed.stderr) == (3, b"1\n", b"")
        assert Path("/home/alice/finished").read_text() == "end\n"
        assert not Path("/home/alice/refused").exists()
        print("ssh options, host settings and a closed local pipe passed")
        for transport in ("quic", "tcp"):
            cmd = [DORAS, "run", "--transport", transport]
            args = [b"", b"literal $HOME", b"*", b"--", b"\xff", b"one\ntwo"]
            value = client(*cmd, "box", "--", "printf", r"%s\0", *args)
            assert value.stdout == b"\0".join(args) + b"\0"
            assert client(*cmd, "--cwd", "/tmp", "box", "--", "pwd").stdout == b"/tmp\n"

            data = bytes(range(256)) * 8192
            assert client(*cmd, "box", "--", "cat", data=data).stdout == b""
            assert client(*cmd, "--stdin", "box", "--", "cat", data=data).stdout == data
            assert client(*cmd, "--stdin", "box", "--", "head", "-c", "1", data=data).stdout == data[:1]
            for size in (24576, 8388608):
                read = client(*cmd, "box", "--", "head", "-c", str(size), "/dev/zero")
                assert read.stdout == bytes(size)
            result = client(*cmd, "--script", "-", "box", data=b"printf ok; printf err >&2\n")
            assert (result.stdout, result.stderr) == (b"ok", b"err")

            command = r'printf "\000\377"; printf x >>marker; exit 255'
            before = Path("/home/alice/marker")
            size = before.stat().st_size if before.exists() else 0
            call = client(*cmd, "--json", "box", "--", "sh", "-c", command, check=False)
            events = list(map(json.loads, call.stdout.splitlines()))
            assert events[0]["reused"] and events[0]["transport"] == transport
            assert b"".join(base64.b64decode(e["data"]) for e in events if "data" in e) == b"\0\xff"
            assert call.returncode == events[-1]["outcome"]["exited"]["code"] == 255
            lookup = [DORAS, "result", "--json", "--transport", transport, "box", events[0]["id"]]
            assert json.loads(client(*lookup, check=False).stdout.splitlines()[-1]) == events[-1]
            assert before.stat().st_size == size + 1
            timeout = client(*cmd, "--timeout", "1", "box", "--", "tail", "-f", "/dev/null", check=False)
            assert timeout.returncode == 124
            print(f"{transport}: argv, streams, script, exit 255, lookup and timeout passed")

        print("expecting two PAM denials, one per transport")
        policy.write_bytes(permit.replace(b"account required pam_permit", b"account required pam_deny"))
        for transport in ("quic", "tcp"):
            denied = client(
                DORAS, "run", "--transport", transport, "--no-share", "--json",
                "box", "--", "touch", "denied", check=False,
            )
            assert json.loads(denied.stdout)["kind"] == "login"
            assert not Path("/home/alice/denied").exists()
        policy.write_bytes(permit)
        route = [DORAS, "run", "--json", "--connect-timeout", "1", "--transport", "quic", "box", "--", "true"]
        client(*route)
        system("tc", "qdisc", "add", "dev", "c0", "clsact")
        system("tc", "filter", "add", "dev", "c0", "egress", "protocol", "ip", "flower",
               "ip_proto", "udp", "dst_port", "4822", "action", "drop")
        result = client(DORAS, "run", "--no-share", "--json", "box", "--", "true")
        assert json.loads(result.stdout.splitlines()[0])["transport"] == "tcp"
        stale = list(map(json.loads, client(*route, check=False).stdout.splitlines()))
        assert stale[0]["reused"] and stale[-1]["kind"] == "unknown"
        assert stale[-1]["id"] == stale[0]["id"]
        system("tc", "qdisc", "del", "dev", "c0", "clsact")
        assert not json.loads(client(*route).stdout.splitlines()[0])["reused"]
        print("PAM denial prevented execution, UDP loss selected TCP, stale route retired")

    with paired_service("bob", 4823), client_network():
        assert client(DORAS, "run", "box", "--", "true", check=False).returncode == 255
        for account in ("alice", "bob", "alice", "bob"):
            result = client(DORAS, "run", account + "@box", "--", "id", "-un")
            assert result.stdout == account.encode() + b"\n"
        (device,) = sp.run(
            [DORAS, "devices"], check=True, capture_output=True, **user("bob"),
        ).stdout.splitlines()
        sp.run([DORAS, "devices", "--remove", device], check=True, **user("bob"))
        assert client(DORAS, "run", "bob@box", "--", "true", check=False).returncode == 255
        assert client(DORAS, "run", "alice@box", "--", "id", "-un").stdout == b"alice\n"
        print("account selection, ambiguous name and per-account revocation passed")


def pressure(samples):
    """Measure cancellation at the remote process, then time a shared call."""
    shape(*LINKS["cellular"])
    with client_network():
        for transport in ("quic", "tcp"):
            cmd = [DORAS, "run", "--transport", transport, "box", "--"]
            times = []
            for _ in range(samples):
                with sp.Popen(
                    [*cmd, "sh", "-c", "echo $$; exec yes load"],
                    stdin=sp.DEVNULL, stdout=sp.PIPE, stderr=sp.PIPE, **user("client"),
                ) as proc:
                    pid = int(proc.stdout.readline())
                    assert len(proc.stdout.read(24576)) == 24576
                    with selectors.DefaultSelector() as selector:
                        fd = os.pidfd_open(pid)
                        try:
                            selector.register(fd, selectors.EVENT_READ)
                            start = time.perf_counter()
                            proc.send_signal(signal.SIGINT)
                            if not selector.select(3):
                                raise RuntimeError("remote process did not stop in three seconds")
                            stopped = time.perf_counter()
                        finally:
                            os.close(fd)
                    assert proc.wait(timeout=3) == 130
                start_next = time.perf_counter()
                result = client(
                    DORAS, "run", "--transport", transport, "--json", "box", "--", "true",
                    check=False,
                )
                elapsed = time.perf_counter() - start_next
                events = list(map(json.loads, result.stdout.splitlines()))
                if not result.returncode:
                    assert events[0]["reused"]
                times.append(dict(
                    stop_ms=round((stopped - start) * 1000, 1),
                    settled_ms=round((start_next - start) * 1000, 1),
                    next_ms=round(elapsed * 1000, 1),
                    next_code=result.returncode,
                ))
            print(json.dumps({transport: times}), flush=True)
            client(DORAS, "connections", "--close")


def round_trips(samples):
    """Vary only the link delay, rotating the order to reduce load bias."""
    delays = [0, 100, 300]
    for _ in range(samples):
        trial = {}
        for rtt in delays:
            shape(rtt // 2, 0, 0)
            for transport in ("auto", "tcp"):
                cmd = [DORAS, "run", "--transport", transport, "--json", "box", "--", "true"]
                cold = measure(cmd, False, 1)["runs"][0]
                if cold["code"] != 0:
                    raise RuntimeError(f"failed login over {transport} at {rtt} ms")
                warm = measure(cmd, True, 1)["runs"][0]
                if warm["code"] != 0:
                    raise RuntimeError(f"failed shared command at {rtt} ms")
                trial.setdefault(transport, {})[rtt] = dict(
                    cold=cold["ms"], warm=warm["ms"], via=cold["via"],
                )
        print(json.dumps(trial), flush=True)
        delays = delays[1:] + delays[:1]


def benchmark(samples, links):
    ssh = [
        "/usr/bin/ssh", "-F", "/dev/null", "-p", "2222", "-i", "/home/client/id",
        "-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes", "-o", "StrictHostKeyChecking=yes",
        "-o", "UserKnownHostsFile=/home/client/known",
    ]
    target = "alice@" + SERVER
    old = sshd()
    try:
        for profile in links:
            shape(*LINKS[profile])
            group = {"ssh-cold": measure([*ssh, "-S", "none", target, "true"], False, samples)}
            with client_network():
                client(*ssh, "-S", CONTROL, "-M", "-fN", target)
            group["ssh-warm"] = measure([*ssh, "-S", CONTROL, target, "true"], True, samples)
            with client_network():
                client(*ssh, "-S", CONTROL, "-O", "check", target)
                client(*ssh, "-S", CONTROL, "-O", "exit", target)
            for proto in ("auto", "quic", "tcp"):
                cmd = [DORAS, "run", "--transport", proto, "--json", "box", "--", "true"]
                group[proto + "-cold"] = measure(cmd, False, samples)
                with client_network():
                    client(*cmd)
                group[proto + "-warm"] = measure(cmd, True, samples)
            with client_network():
                client(DORAS, "connections", "--close")
            print(json.dumps({profile: group}), flush=True)
    finally:
        old.terminate()
        old.wait(timeout=8)


def main(args):
    if not __debug__:
        raise SystemExit("the lab uses assertions, run Python without -O")
    if args.samples < 1:
        raise SystemExit("--samples must be positive")
    isolate(args.binary.resolve(strict=True))
    if args.check:
        # keep the optional compatibility programs out of native setup and use
        for path in ("/usr/bin/ssh", "/usr/bin/ssh-keygen", "/usr/sbin/sshd"):
            if Path(path).exists():
                system("mount", "--bind", "/dev/null", path)
                assert not os.access(path, os.X_OK)
    network()
    if args.migration:
        return migration()
    with paired_service("alice", 4822):
        if args.check:
            verify()
        elif args.pressure:
            pressure(args.samples)
        elif args.round_trips:
            round_trips(args.samples)
        else:
            benchmark(args.samples, args.links)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="target/release/doras", type=Path)
    parser.add_argument("--samples", default=5, type=int)
    parser.add_argument("--links", choices=LINKS, nargs="+", default=list(LINKS))
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true", help="check the native protocol without OpenSSH")
    mode.add_argument("--migration", action="store_true", help="test installation in a private user manager")
    mode.add_argument("--pressure", action="store_true", help="cancel a flood on the cellular profile")
    mode.add_argument("--round-trips", action="store_true", help="isolate the effect of added network delay")
    main(parser.parse_args())
