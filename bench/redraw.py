"""Synthetic full-screen application for the native terminal lab."""

import os
import select
import sys
import time
import tty

now = time.perf_counter
frames = int(sys.argv[1])
rows = [
    (
        f"\x1b[38;5;{16+i%216}m"
        + (f" build target {i:03d}   src/module_{i%95:02d}.rs   checked    " * 3)[:116]
        + "\x1b[0m\x1b[K"
    ).encode() for i in range(400)
]


def write(data):
    view = memoryview(data)
    while view:
        view = view[os.write(1, view):]


def key(char):
    write(b"\x1b[40;1HK" + char)


def run(mode):
    start = now()
    late = produced = 0
    for frame in range(1, frames+1):
        if now() - (start + (frame-1)/60) > 1/60:
            late += 1
        mark = mode + f"{frame:03}".encode()
        out = b"\x1b[2;1H" + mark + b"\x1b[K"
        if mode != b"A" or frame == 1:
            offset = frame if mode == b"C" else 0
            out += b"\x1b[3;1H" + b"\r\n".join(rows[offset:offset+36])
        out += b"\x1b[39;1H" + mark + b"\x1b[K"
        if frame == 1:
            out = b"\x1b[2J" + out
        write(out)
        produced += len(out)
        target = start + frame/60
        while (left := target-now()) > 0 and select.select([0], [], [], left)[0]:
            char = os.read(0, 1)
            if not char or char == b"Q":
                raise SystemExit
            key(char)
    write(f"\x1b[1;1HDONE{mode.decode()} {round((now()-start)*1000)} {produced} {late}\x1b[K".encode())


def history():
    # scroll the primary screen past the top, rather than moving a window
    # inside it. All the previous lines should reach local scrollback.
    write(b"\x1b[2J\x1b[H")
    start = now()
    produced = 0
    for i in range(1, frames+1):
        out = f"L{i:04} ".encode() + rows[i][0:80] + b"\x1b[0m\x1b[K\r\n"
        write(out)
        produced += len(out)
        left = start + i/60 - now()
        if left > 0:
            select.select([], [], [], left)
    write(f"DONED {round(1000*(now()-start))} {produced}\x1b[K".encode())


def pulse():
    start = now()
    observed = False
    while now()-start < 45:
        stamp = round((now()-start)*1000)
        write(f"\x1b[2;1HR{stamp} P{os.getpid()}!\x1b[K".encode())
        if select.select([0], [], [], 0.1)[0]:
            char = os.read(0, 1)
            if not char or char == b"Q":
                raise SystemExit
            if char.isdigit():
                assert not observed, "key delivered more than once"
                observed = True
                write(b"\x1b[40;1HK" + char + b" " + str(time.perf_counter_ns()).encode() + b"!")


if os.isatty(0):
    assert os.get_terminal_size(0) == (120, 40)
    tty.setraw(0)
write(b"\x1b[2J\x1b[?25l\x1b[2;1HREADY.T\x1b[4;1H")
while char := os.read(0, 1):
    if char == b"Q":
        write(b"\x1b[?25h")
        break
    if char in (b"A", b"B", b"C"):
        run(char)
    elif char == b"D":
        history()
    elif char == b"R":
        pulse()
    elif char.isdigit():
        key(char)
    else:
        write(char)
