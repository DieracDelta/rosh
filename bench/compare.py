#!/usr/bin/env python3
"""mosh vs rosh, measured the same way.

Each run starts a server (mosh-server / rosh-server) on this machine, puts a
UDP proxy in front of it, and drives the client in a pseudo-terminal. The
proxy counts bytes and datagrams in each direction and can add delay, loss
and a bandwidth limit (with a small drop-tail queue).

    python3 -I bench/compare.py --mosh /nix/store/...-mosh-1.4.0/bin \\
        --rosh target/release [--workloads typing,flood,...] [--repeat 3]

Workloads (terminal 160x50):
  typing   200 keystrokes at 20/s into `cat`, prediction off: bytes and
           datagrams per keystroke, and echo latency (key to echo on screen)
  typing_far, typing_lossy
           the same over 80 ms of round trip; and with 10% of datagrams
           lost
  flood    `seq 1 1000000`: time until the last line shows, server CPU
  redraw   a full-screen, colored, htop-like display redrawn every 50 ms
           for 6 s: bytes, server CPU
  paging   `less` on a big file, 60 page-downs at 10/s: bytes
  idle     30 s idle: datagrams
  lossy    full-screen redraws over 40 ms delay, 10% random loss, 200 kB/s:
           time until each is fully on screen, over 8 loss patterns of 3
           redraws each (a repeat takes the next 8 patterns)
  slow     3 such redraws over 512 kbit/s, 100 ms delay, a short queue
  ecn      a busy screen, then with every datagram marked CE
  flood_noscroll, ecn_noscroll
           flood and ecn with rosh's scrollback sync off (`rosh-server
           --scrollback 0`), which is what mosh does: mosh sends the
           screen only
"""

import argparse
import heapq
import json
import os
import pty
import random
import re
import select
import socket
import struct
import subprocess
import tempfile
import termios
import fcntl
import threading
import time

COLS, ROWS = 160, 50


class Proxy:
    """UDP relay: client <-> proxy <-> server, with counters and impairments."""

    def __init__(self, server_port, delay=0.0, loss=0.0, rate=0, queue=64, seed=1):
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.bind(("127.0.0.1", 0))
        # See each datagram's ECN bits; mark forwarded ones CE on demand.
        self.sock.setsockopt(socket.IPPROTO_IP, socket.IP_RECVTOS, 1)
        self.ce_down = False
        self.tos = 0
        self.port = self.sock.getsockname()[1]
        self.server = ("127.0.0.1", server_port)
        self.client = None
        self.delay, self.loss, self.rate, self.queue_max = delay, loss, rate, queue
        self.rng = random.Random(seed)
        self.stats = {"up_bytes": 0, "up_pkts": 0, "down_bytes": 0, "down_pkts": 0,
                      "up_ect": 0, "down_ect": 0}
        self.busy_until = {"up": 0.0, "down": 0.0}
        self.inflight = {"up": 0, "down": 0}
        self.heap = []
        self.lock = threading.Condition()
        self.stop = False
        threading.Thread(target=self._recv, daemon=True).start()
        threading.Thread(target=self._send, daemon=True).start()

    def _recv(self):
        while not self.stop:
            try:
                data, anc, _, addr = self.sock.recvmsg(65536, 64)
            except OSError:
                return
            ecn = 0
            for level, kind, val in anc:
                if level == socket.IPPROTO_IP and kind == socket.IP_TOS and val:
                    ecn = val[0] & 3
            if addr == self.server:
                if self.client is None:
                    continue
                d, to = "down", self.client
            else:
                self.client = addr
                d, to = "up", self.server
            with self.lock:
                self.stats[d + "_bytes"] += len(data) + 28  # + IPv4/UDP headers
                self.stats[d + "_pkts"] += 1
                self.stats[d + "_ect"] += ecn in (1, 2)
                if self.rng.random() < self.loss:
                    continue
                now = time.monotonic()
                at = now + self.delay
                if self.rate:
                    if self.inflight[d] >= self.queue_max:
                        continue  # tail drop
                    start = max(now, self.busy_until[d])
                    self.busy_until[d] = start + (len(data) + 28) / self.rate
                    at = self.busy_until[d] + self.delay
                self.inflight[d] += 1
                heapq.heappush(self.heap, (at, id(data), d, data, to))
                self.lock.notify()

    def _send(self):
        while not self.stop:
            with self.lock:
                while not self.heap and not self.stop:
                    self.lock.wait()
                if self.stop:
                    return
                at, _, d, data, to = self.heap[0]
                now = time.monotonic()
                if at > now:
                    self.lock.wait(at - now)
                    continue
                heapq.heappop(self.heap)
                self.inflight[d] -= 1
            tos = 3 if (d == "down" and self.ce_down) else 0
            try:
                if tos != self.tos:
                    self.sock.setsockopt(socket.IPPROTO_IP, socket.IP_TOS, tos)
                    self.tos = tos
                self.sock.sendto(data, to)
            except OSError:
                pass

    def reset(self):
        with self.lock:
            for k in self.stats:
                self.stats[k] = 0

    def close(self):
        self.stop = True
        with self.lock:
            self.lock.notify_all()
        self.sock.close()


def cpu_seconds(pid):
    try:
        with open(f"/proc/{pid}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    except OSError:
        return None


class Session:
    def __init__(self, tool, bins, command, proxy_args, predict="never", server_args=()):
        env = dict(os.environ, LANG="C.UTF-8", TERM="xterm-256color")
        env.pop("SSH_AUTH_SOCK", None)
        # From an ssh login, mosh-server binds only to the address in
        # SSH_CONNECTION, not to 127.0.0.1 where the proxy sends.
        env.pop("SSH_CONNECTION", None)
        env.pop("SSH_CLIENT", None)
        if tool == "mosh":
            out = subprocess.run(
                [bins + "/mosh-server", "new", "-s", "-c", "256", "-l", "LANG=C.UTF-8", "--"] + command,
                capture_output=True, text=True, env=env, timeout=10)
            m = re.search(r"MOSH CONNECT (\d+) (\S+)", out.stdout)
            self.server_pid = int(re.search(r"pid = (\d+)", out.stderr).group(1))
            port, key = int(m.group(1)), m.group(2)
            self.proxy = Proxy(port, **proxy_args)
            argv = [bins + "/mosh-client", "127.0.0.1", str(self.proxy.port)]
            cenv = dict(env, MOSH_KEY=key, MOSH_PREDICTION_DISPLAY=predict)
        else:
            out = subprocess.run(
                [bins + "/rosh-server", "new", *server_args, "--"] + command,
                capture_output=True, text=True, env=dict(env, ROSH_SERVER_NETWORK_TMOUT="120"), timeout=10)
            m = re.search(r"ROSH CONNECT (\d+) (\S+)", out.stdout)
            self.server_pid = int(re.search(r"pid (\d+)", out.stderr).group(1))
            port, key = int(m.group(1)), m.group(2)
            self.proxy = Proxy(port, **proxy_args)
            argv = [bins + "/rosh", "--predict", predict, "--connect", f"127.0.0.1:{self.proxy.port}"]
            cenv = dict(env, ROSH_KEY=key)
        self.started = time.monotonic()
        pid, fd = pty.fork()
        if pid == 0:
            os.execve(argv[0], argv, cenv)
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
        self.pid, self.fd = pid, fd
        self.buf = bytearray()
        self.events = []  # (time, offset)
        self.lock = threading.Lock()
        self.alive = True
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        while self.alive:
            r, _, _ = select.select([self.fd], [], [], 0.05)
            if not r:
                continue
            try:
                d = os.read(self.fd, 1 << 20)
            except OSError:
                return
            if not d:
                return
            with self.lock:
                self.events.append((time.monotonic(), len(self.buf)))
                self.buf += d

    def output_since(self, offset):
        with self.lock:
            return bytes(self.buf[offset:])

    def size(self):
        with self.lock:
            return len(self.buf)

    def wait_for(self, needle, timeout, since=0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.lock:
                i = self.buf.find(needle, since)
                if i >= 0:
                    # When did the byte at i arrive?
                    for t, off in reversed(self.events):
                        if off <= i:
                            return t
            time.sleep(0.002)
        return None

    def send(self, data):
        os.write(self.fd, data)

    def close(self):
        try:
            os.write(self.fd, b"\x1e.")
        except OSError:
            pass
        time.sleep(0.3)
        self.alive = False
        try:
            os.kill(self.pid, 9)
        except OSError:
            pass
        try:
            _, _, ru = os.wait4(self.pid, 0)
            self.client_cpu = ru.ru_utime + ru.ru_stime
        except ChildProcessError:
            self.client_cpu = None
        try:
            os.kill(self.server_pid, 15)
        except OSError:
            pass
        self.proxy.close()


def settle(s, quiet=0.5, timeout=10):
    """Wait until the client has drawn nothing new for `quiet` seconds."""
    deadline = time.monotonic() + timeout
    last = s.size()
    stable_since = time.monotonic()
    while time.monotonic() < deadline:
        time.sleep(0.05)
        n = s.size()
        if n != last:
            last, stable_since = n, time.monotonic()
        elif time.monotonic() - stable_since >= quiet:
            return


def traffic(s):
    return dict(s.proxy.stats)


# ---------------------------------------------------------------- workloads

def w_typing(tool, bins, tmp, delay=0.0, predict="never", loss=0.0):
    s = Session(tool, bins, ["sh", "-c", "stty -icanon; exec cat >/dev/null"],
                {"delay": delay, "loss": loss, "seed": 3}, predict=predict)
    s.wait_for(b"\x1b", 10)
    settle(s, 1.0)
    s.proxy.reset()
    lat = []
    # Non-ASCII letters never occur in escape sequences, so finding one in
    # the output means its echo was drawn.
    chars = [ch.encode() for ch in "ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏÐÑÒÓÔÕÖØÙÚÛÜÝÞß"]
    for i in range(200):
        c = chars[i % len(chars)]
        off = s.size()
        t0 = time.monotonic()
        s.send(c)
        t = s.wait_for(c, 2.0, since=off)
        if t is not None:
            lat.append((t - t0) * 1000)
        time.sleep(max(0.0, 0.05 - (time.monotonic() - t0)))
    settle(s, 1.0)
    st = traffic(s)
    s.close()
    lat.sort()
    return {
        "echo_ms_median": round(lat[len(lat) // 2], 2) if lat else None,
        "echo_ms_p95": round(lat[int(len(lat) * 0.95)], 2) if lat else None,
        "echo_ms_worst": round(lat[-1], 2) if len(lat) == 200 else None,
        "up_bytes_per_key": round(st["up_bytes"] / 200, 1),
        "down_bytes_per_key": round(st["down_bytes"] / 200, 1),
        "up_pkts_per_key": round(st["up_pkts"] / 200, 2),
        "down_pkts_per_key": round(st["down_pkts"] / 200, 2),
    }


def w_flood(tool, bins, tmp, server_args=()):
    s = Session(tool, bins, ["sh", "-c", "sleep 1; seq 1 1000000; echo FLOOD-DONE; sleep 60"], {},
                server_args=server_args)
    s.wait_for(b"\x1b", 10)
    s.proxy.reset()
    c0 = cpu_seconds(s.server_pid)
    t0 = time.monotonic()
    t = s.wait_for(b"FLOOD-DONE", 120)
    c1 = cpu_seconds(s.server_pid)
    st = traffic(s)
    s.close()
    return {
        "seconds": round(t - t0 - 1.0, 2) if t else None,
        "server_cpu_s": round(c1 - c0, 2),
        "down_kbytes": round(st["down_bytes"] / 1000, 1),
        "down_pkts": st["down_pkts"],
        "client_cpu_s": round(s.client_cpu, 2) if s.client_cpu is not None else None,
    }


def make_frames(tmp):
    """Five htop-like frames: colored bars and numbers changing per frame."""
    rng = random.Random(7)
    paths = []
    for f in range(5):
        out = ["\x1b[H"]
        for y in range(ROWS):
            if y < 8:
                n = rng.randint(10, 100)
                out.append(f"\x1b[1;36m{y:>3}\x1b[0m[\x1b[32m{'|' * n}\x1b[0m{' ' * (100 - n)}] {n:5.1f}%\x1b[K\r\n")
            else:
                pid = 1000 + y * 7
                cpu = rng.random() * 100
                mem = rng.random() * 10
                line = f"{pid:>7} user      20   0 {rng.randint(10000, 999999):>8} {rng.randint(1000, 99999):>7} S {cpu:5.1f} {mem:4.1f}  0:{rng.randint(0, 59):02}.{rng.randint(0, 99):02} /usr/bin/process-{y}"
                color = "\x1b[7m" if y == 10 else ""
                out.append(f"{color}{line:<{COLS}}\x1b[0m" + ("\r\n" if y < ROWS - 1 else ""))
        p = os.path.join(tmp, f"frame{f}")
        with open(p, "w") as fh:
            fh.write("".join(out))
        paths.append(p)
    return paths


def w_redraw(tool, bins, tmp):
    frames = make_frames(tmp)
    script = "sleep 1; i=0; while [ $i -lt 120 ]; do cat " + frames[0].rsplit("/", 1)[0] + "/frame$((i % 5)); i=$((i+1)); sleep 0.05; done; printf 'REDRAW-DONE'; sleep 60"
    s = Session(tool, bins, ["sh", "-c", script], {})
    s.wait_for(b"\x1b", 10)
    s.proxy.reset()
    c0 = cpu_seconds(s.server_pid)
    s.wait_for(b"REDRAW-DONE", 60)
    c1 = cpu_seconds(s.server_pid)
    settle(s, 0.5)
    st = traffic(s)
    s.close()
    return {
        "down_kbytes": round(st["down_bytes"] / 1000, 1),
        "down_pkts": st["down_pkts"],
        "up_pkts": st["up_pkts"],
        "server_cpu_s": round(c1 - c0, 2),
        "client_cpu_s": round(s.client_cpu, 2) if s.client_cpu is not None else None,
    }


def w_paging(tool, bins, tmp):
    text = os.path.join(tmp, "big.txt")
    if not os.path.exists(text):
        rng = random.Random(3)
        words = "the quick brown fox jumps over lazy dog terminal state sync protocol packet".split()
        with open(text, "w") as fh:
            for i in range(20000):
                fh.write(f"{i:6} " + " ".join(rng.choice(words) for _ in range(rng.randint(3, 20))) + "\n")
    s = Session(tool, bins, ["less", text], {})
    s.wait_for(b"quick", 10)
    settle(s, 1.0)
    s.proxy.reset()
    for _ in range(60):
        s.send(b" ")
        time.sleep(0.1)
    settle(s, 1.0)
    st = traffic(s)
    s.close()
    return {
        "down_kbytes": round(st["down_bytes"] / 1000, 1),
        "down_pkts": st["down_pkts"],
        "up_kbytes": round(st["up_bytes"] / 1000, 1),
        "up_pkts": st["up_pkts"],
    }


def w_idle(tool, bins, tmp):
    """An idle session in its second minute (after any back-off)."""
    s = Session(tool, bins, ["sh", "-c", "sleep 600"], {})
    s.wait_for(b"\x1b", 10)
    time.sleep(70)
    s.proxy.reset()
    time.sleep(30)
    st = traffic(s)
    s.close()
    return {"pkts_per_min": round((st["up_pkts"] + st["down_pkts"]) * 2, 1),
            "bytes_per_min": (st["up_bytes"] + st["down_bytes"]) * 2}


def w_startup(tool, bins, tmp):
    """Client start to the first screen of the session (server already
    running, as after ssh)."""
    s = Session(tool, bins, ["sh", "-c", "echo STARTED-OK; sleep 30"], {"delay": 0.02})
    t = s.wait_for(b"STARTED-OK", 15)
    s.close()
    return {"ms": round((t - s.started) * 1000, 1) if t else None}


def make_noise_frames(tmp):
    """Three screens of random colored text: a full redraw each, hard to
    compress (worst case for a lossy or slow link)."""
    rng = random.Random(11)
    alphabet = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 .,;:-"
    for f in (1, 2, 3):
        out = ["\x1b[H"]
        for y in range(ROWS - 10):
            out.append(f"\x1b[{y + 1};1H")
            for x in range(COLS):
                if rng.random() < 0.15:
                    out.append(f"\x1b[3{rng.randint(1, 7)}m")
                out.append(rng.choice(alphabet))
            out.append("\x1b[0m")
        with open(os.path.join(tmp, f"noise{f}"), "w") as fh:
            fh.write("".join(out))
    return tmp


def redraws(tool, bins, tmp, link):
    """Three noise frames 4 s apart over `link`: seconds from the moment
    each starts to be written until it is fully on screen, and kB sent."""
    d = make_noise_frames(tmp)
    stamps = os.path.join(tmp, "stamps")
    open(stamps, "w").close()
    # Each frame ends with a marker on a row of its own (a diff would send
    # only the changed part of a marker in the same place). The time each
    # starts is written down first, by the same clock as ours.
    script = ("sleep 1; for i in 1 2 3; do date +%%s.%%N >> %s; cat %s/noise$i; "
              "printf '\\033[%%s;1H\\033[2KFRAME-MARKER-%%s' $((40 + i)) $i; sleep 4; done; sleep 60"
              % (stamps, d))
    wall = time.time() - time.monotonic()
    s = Session(tool, bins, ["sh", "-c", script], link)
    s.wait_for(b"\x1b", 15)
    shown = [s.wait_for(f"FRAME-MARKER-{i}".encode(), 30) for i in (1, 2, 3)]
    st = traffic(s)
    s.close()
    with open(stamps) as fh:
        started = [float(x) - wall for x in fh.read().split()]
    times = [round(t - t0, 3) if t else None for t, t0 in zip(shown, started)]
    return times, round(st["down_bytes"] / 1000, 1)


LOSSY_PATTERNS = 8
lossy_runs = {}


def w_lossy(tool, bins, tmp):
    """Random loss is a different pattern every time, and one pattern says
    little: a redraw that happens to lose nothing is as fast as the link,
    one that loses its last datagram waits for a timeout. So: several
    patterns (the proxy's seed), the same ones for each tool."""
    first = lossy_runs.get(tool, 0) * LOSSY_PATTERNS
    lossy_runs[tool] = lossy_runs.get(tool, 0) + 1
    frames, kbytes = [], []
    for seed in range(first + 1, first + LOSSY_PATTERNS + 1):
        times, kb = redraws(tool, bins, tmp,
                            {"delay": 0.04, "loss": 0.10, "rate": 200_000, "queue": 40, "seed": seed})
        frames += times
        kbytes.append(kb)
    done = sorted(t for t in frames if t is not None)
    return {
        "frame_s": frames,
        "median_s": done[len(done) // 2] if done else None,
        "p90_s": done[int(len(done) * 0.9)] if done else None,
        "worst_s": done[-1] if len(done) == len(frames) else None,
        "down_kbytes_per_pattern": round(sum(kbytes) / len(kbytes), 1),
    }


def w_slow(tool, bins, tmp):
    """The same redraws over a slow link with a shallow buffer (512 kbit/s,
    100 ms each way, 8 packets of queue, no random loss): losses here come
    only from the sender's own bursts overflowing the queue."""
    times, kb = redraws(tool, bins, tmp, {"delay": 0.1, "rate": 64_000, "queue": 8})
    return {"frame_s": times, "down_kbytes": kb}


def w_ecn(tool, bins, tmp, server_args=()):
    """A screen updating 200 times a second, 20 ms round trip: frames sent
    per second as is, then with every server-to-client datagram marked
    Congestion Experienced (a router asking the sender to slow down)."""
    s = Session(tool, bins, ["sh", "-c", "while :; do date +%s.%N; sleep 0.005; done"],
                {"delay": 0.01}, server_args=server_args)
    s.wait_for(b"\x1b", 10)
    time.sleep(1.0)

    def window(seconds):
        s.proxy.reset()
        time.sleep(seconds)
        return traffic(s)

    clean = window(4.0)
    s.proxy.ce_down = True
    time.sleep(3.0)  # let the congestion signal take effect
    marked = window(4.0)
    s.close()
    return {
        "ect_up": round(clean["up_ect"] / max(1, clean["up_pkts"]), 2),
        "ect_down": round(clean["down_ect"] / max(1, clean["down_pkts"]), 2),
        "down_pkts_per_s": round(clean["down_pkts"] / 4.0, 1),
        "down_pkts_per_s_ce": round(marked["down_pkts"] / 4.0, 1),
        "down_kbytes_per_s": round(clean["down_bytes"] / 4000.0, 1),
        "down_kbytes_per_s_ce": round(marked["down_bytes"] / 4000.0, 1),
    }


def w_flood_noscroll(tool, bins, tmp):
    return w_flood(tool, bins, tmp, ("--scrollback", "0"))


def w_ecn_noscroll(tool, bins, tmp):
    return w_ecn(tool, bins, tmp, ("--scrollback", "0"))


def w_typing_far(tool, bins, tmp):
    """80 ms round trip, local echo off: what the far end adds to it."""
    return w_typing(tool, bins, tmp, delay=0.04)


def w_typing_lossy(tool, bins, tmp):
    """80 ms round trip and 10% of datagrams lost each way, local echo off:
    how long a keystroke's echo takes when either can be the one lost."""
    return w_typing(tool, bins, tmp, delay=0.04, loss=0.10)


def w_typing_wan(tool, bins, tmp):
    """60 ms round trip, local echo on (adaptive, both tools' default):
    what the user sees."""
    return w_typing(tool, bins, tmp, delay=0.03, predict="adaptive")


WORKLOADS = {
    "typing": w_typing,
    "typing_wan": w_typing_wan,
    "typing_far": w_typing_far,
    "typing_lossy": w_typing_lossy,
    "flood": w_flood,
    "redraw": w_redraw,
    "paging": w_paging,
    "idle": w_idle,
    "startup": w_startup,
    "lossy": w_lossy,
    "slow": w_slow,
    "ecn": w_ecn,
    "flood_noscroll": w_flood_noscroll,
    "ecn_noscroll": w_ecn_noscroll,
}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--mosh", required=True, help="directory with mosh-server and mosh-client")
    ap.add_argument("--rosh", required=True, help="directory with rosh-server and rosh")
    ap.add_argument("--workloads", default=",".join(WORKLOADS))
    ap.add_argument("--tools", default="mosh,rosh")
    ap.add_argument("--json", help="write results here")
    ap.add_argument("--repeat", type=int, default=1)
    args = ap.parse_args()
    results = {}
    with tempfile.TemporaryDirectory() as tmp:
        for w in args.workloads.split(","):
            for tool in args.tools.split(","):
                bins = args.mosh if tool == "mosh" else args.rosh
                for _ in range(args.repeat):
                    r = WORKLOADS[w](tool, bins, tmp)
                    results.setdefault(w, {}).setdefault(tool, []).append(r)
                    print(f"{w:10} {tool:5} {json.dumps(r)}", flush=True)
    if args.json:
        with open(args.json, "w") as fh:
            json.dump(results, fh, indent=1)


if __name__ == "__main__":
    main()
