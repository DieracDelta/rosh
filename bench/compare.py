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
import base64
import heapq
import json
import math
import os
import pty
import random
import re
import select
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import fcntl
import threading
import time

COLS, ROWS = 160, 50


class Proxy:
    """UDP relay: client <-> proxy <-> server, with counters and impairments.

    Beyond a fixed delay, uniform loss and a rate limit with a drop-tail
    queue, a link can have:

      jitter   extra delay per datagram, uniform in [0, jitter] seconds,
               without reordering (a datagram never overtakes the one
               before it, as in a real queue)
      fade     (good_s, bad_s, loss): the link alternates between good
               periods and fades of those mean lengths (exponentially
               distributed, each direction on its own), and loses that
               share of datagrams during a fade. Radio loss comes in
               bursts like this, not one datagram in ten at random.

    and, while running: `blackout(seconds)` drops everything both ways (a
    tunnel, a dead zone), and `roam()` moves the client to a new address
    as the server sees it (Wi-Fi to cellular, a NAT rebinding).
    """

    def __init__(self, server_port, delay=0.0, loss=0.0, rate=0, queue=64, seed=1,
                 jitter=0.0, fade=None):
        # Facing the client, and facing the server (replaced on a roam).
        self.sock = self._socket()
        self.up = self._socket()
        self.old_ups = []
        self.ce_down = False
        self.tos = 0
        self.port = self.sock.getsockname()[1]
        self.server = ("127.0.0.1", server_port)
        self.client = None
        self.delay, self.loss, self.rate, self.queue_max = delay, loss, rate, queue
        self.jitter, self.fade = jitter, fade
        self.rng = random.Random(seed)
        # Their own generators: a link without jitter or fades draws the
        # same losses as before these existed.
        self.jitter_rng = random.Random(seed + 1000)
        self.fade_rng = random.Random(seed + 2000)
        self.fading = {"up": [False, 0.0], "down": [False, 0.0]}  # in a fade, until
        self.blackout_until = 0.0
        self.stats = {"up_bytes": 0, "up_pkts": 0, "down_bytes": 0, "down_pkts": 0,
                      "up_ect": 0, "down_ect": 0}
        # Datagrams handed on, as (time, direction): what got through.
        self.delivered = []
        self.busy_until = {"up": 0.0, "down": 0.0}
        self.last_at = {"up": 0.0, "down": 0.0}
        self.inflight = {"up": 0, "down": 0}
        self.heap = []
        self.order = 0
        self.lock = threading.Condition()
        self.stop = False
        threading.Thread(target=self._recv, daemon=True).start()
        threading.Thread(target=self._send, daemon=True).start()

    @staticmethod
    def _socket():
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        sock.bind(("127.0.0.1", 0))
        # See each datagram's ECN bits; mark forwarded ones CE on demand.
        sock.setsockopt(socket.IPPROTO_IP, socket.IP_RECVTOS, 1)
        return sock

    def blackout(self, seconds):
        with self.lock:
            self.blackout_until = time.monotonic() + seconds

    def roam(self):
        with self.lock:
            self.old_ups.append(self.up)
            self.up = self._socket()

    def _in_fade(self, d, now):
        if not self.fade:
            return False
        good_s, bad_s, _ = self.fade
        state = self.fading[d]
        if state[1] == 0.0:
            state[1] = now + self.fade_rng.expovariate(1 / good_s)
        while now >= state[1]:
            state[0] = not state[0]
            state[1] += self.fade_rng.expovariate(1 / (bad_s if state[0] else good_s))
        return state[0]

    def _recv(self):
        while not self.stop:
            with self.lock:
                socks = [self.sock, self.up] + self.old_ups
            try:
                ready, _, _ = select.select(socks, [], [], 0.05)
            except (OSError, ValueError):
                return
            for sock in ready:
                try:
                    data, anc, _, addr = sock.recvmsg(65536, 64)
                except OSError:
                    return
                self._arrived(sock, data, anc, addr)

    def _arrived(self, sock, data, anc, addr):
        ecn = 0
        for level, kind, val in anc:
            if level == socket.IPPROTO_IP and kind == socket.IP_TOS and val:
                ecn = val[0] & 3
        with self.lock:
            if sock is self.sock:
                self.client = addr
                d = "up"
            elif self.client is None:
                return
            else:
                d = "down"
            self.stats[d + "_bytes"] += len(data) + 28  # + IPv4/UDP headers
            self.stats[d + "_pkts"] += 1
            self.stats[d + "_ect"] += ecn in (1, 2)
            if self.rng.random() < self.loss:
                return
            now = time.monotonic()
            if sock is not self.sock and sock is not self.up:
                return  # sent to an address the client has left
            if now < self.blackout_until:
                return
            if self._in_fade(d, now) and self.fade_rng.random() < self.fade[2]:
                return
            at = now + self.delay
            if self.rate:
                if self.inflight[d] >= self.queue_max:
                    return  # tail drop
                start = max(now, self.busy_until[d])
                self.busy_until[d] = start + (len(data) + 28) / self.rate
                at = self.busy_until[d] + self.delay
            if self.jitter:
                at = max(at + self.jitter_rng.uniform(0, self.jitter), self.last_at[d])
                self.last_at[d] = at
            self.inflight[d] += 1
            # In arrival order among datagrams due at the same moment
            # (as jitter makes them): a link does not reorder.
            self.order += 1
            heapq.heappush(self.heap, (at, self.order, d, data))
            self.lock.notify()

    def _send(self):
        while not self.stop:
            with self.lock:
                while not self.heap and not self.stop:
                    self.lock.wait()
                if self.stop:
                    return
                at, _, d, data = self.heap[0]
                now = time.monotonic()
                if at > now:
                    self.lock.wait(at - now)
                    continue
                heapq.heappop(self.heap)
                self.inflight[d] -= 1
                up, client = self.up, self.client
                if now < self.blackout_until:
                    continue  # was in the air when the link went
                self.delivered.append((now, d))
            try:
                if d == "up":
                    up.sendto(data, self.server)
                else:
                    tos = 3 if self.ce_down else 0
                    if tos != self.tos:
                        self.sock.setsockopt(socket.IPPROTO_IP, socket.IP_TOS, tos)
                        self.tos = tos
                    self.sock.sendto(data, client)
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
        for sock in [self.sock, self.up] + self.old_ups:
            sock.close()


def cpu_seconds(pid):
    try:
        with open(f"/proc/{pid}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    except OSError:
        return None


class Session:
    def __init__(self, tool, bins, command, proxy_args, predict="never", server_args=(),
                 client_args=()):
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
            argv = [bins + "/rosh", "--predict", predict, *client_args,
                    "--connect", f"127.0.0.1:{self.proxy.port}"]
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

    def wait_match(self, pattern, timeout):
        """Wait for output matching `pattern` (bytes regex). A screen that
        changes faster than frames go out skips states, so a test cannot
        wait for one particular state: only for any of a kind."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.lock:
                if re.search(pattern, self.buf):
                    return True
            time.sleep(0.005)
        return False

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


def spread(values, digits=1, scale=1000.0):
    """Median, 95th percentile and worst of `values` (seconds, as ms)."""
    done = sorted(v for v in values if v is not None)
    if not done:
        return {"median": None, "p95": None, "worst": None}
    return {
        "median": round(done[len(done) // 2] * scale, digits),
        "p95": round(done[int(len(done) * 0.95)] * scale, digits),
        "worst": round(done[-1] * scale, digits) if len(done) == len(values) else None,
    }


# Links, as models (not traces): what a session meets away from a desk.
#   wan   a clean path of 80 ms round trip
#   lte   a good cellular link: 60 to 100 ms round trip, short fades that
#         lose about 2% of datagrams in bursts, 12 Mbit/s
#   bad   two bars: 300 to 600 ms round trip, fades of a third of a second
#         every few seconds (7% lost, in bursts), 320 kbit/s and a short
#         queue
LINKS = {
    "wan": {"delay": 0.04},
    "lte": {"delay": 0.03, "jitter": 0.02, "fade": (4.0, 0.15, 0.6),
            "rate": 1_500_000, "queue": 100, "seed": 5},
    "bad": {"delay": 0.15, "jitter": 0.15, "fade": (3.0, 0.3, 0.8),
            "rate": 40_000, "queue": 30, "seed": 5},
}


def patterns(link):
    """`link` several times over, if what it does is drawn at random: one
    pattern of fades says as little as one pattern of loss does (and the
    pattern a tool meets depends on how many datagrams it sends), so
    these workloads pool several."""
    if any(link.get(k) for k in ("fade", "loss", "jitter")):
        return [dict(link, seed=seed) for seed in (5, 6, 7, 8)]
    return [link]


# ------------------------------------------------- mosh's own evaluation

def w_typing_loss29(tool, bins, tmp):
    """The loss test of the mosh paper (USENIX ATC 2012, section 4): 100 ms
    of round trip and 29% of datagrams lost each way (half of all round
    trips lose something), no local echo. The paper reports the median,
    mean and standard deviation of keystroke response; for mosh 222 ms,
    329 ms and 1.63 s."""
    s = Session(tool, bins, ["sh", "-c", "stty -icanon; exec cat >/dev/null"],
                {"delay": 0.05, "loss": 0.29, "seed": 3})
    s.wait_for(b"\x1b", 15)
    settle(s, 1.0)
    lat = []
    chars = [ch.encode() for ch in "ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏÐÑÒÓÔÕÖØÙÚÛÜÝÞß"]
    for i in range(200):
        c = chars[i % len(chars)]
        off = s.size()
        t0 = time.monotonic()
        s.send(c)
        t = s.wait_for(c, 20.0, since=off)
        lat.append(t - t0 if t is not None else None)
        time.sleep(max(0.0, 0.25 - (time.monotonic() - t0)))
    s.close()
    done = [v for v in lat if v is not None]
    mean = sum(done) / len(done)
    return {
        "response_ms": spread(lat),
        "mean_ms": round(mean * 1000, 1),
        "stddev_ms": round((sum((v - mean) ** 2 for v in done) / len(done)) ** 0.5 * 1000, 1),
        "never": len(lat) - len(done),
    }


def w_typing_predict(tool, bins, tmp):
    """What the mosh paper measures first: how soon the user sees each
    keystroke over a long path (half a second of round trip, as on its 3G
    link), with local echo as the tool chooses to show it. Its traces of
    real sessions are not published, so this types lines of text as a
    person does (uneven gaps, a line every few dozen keys, the odd
    correction) into a program that echoes; keys that only move about
    cannot be seen in the output and are not counted. Mosh showed 70% of
    keystrokes at once on its traces."""
    rng = random.Random(4)
    s = Session(tool, bins, ["sh", "-c", "exec cat"], {"delay": 0.25}, predict="adaptive")
    s.wait_for(b"\x1b", 15)
    settle(s, 2.0)
    chars = [ch.encode() for ch in "ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏÐÑÒÓÔÕÖØÙÚÛÜÝÞß"]
    lat = []
    for i in range(300):
        # A line ends every 20 to 60 keys; a correction now and then.
        if i and rng.random() < 1 / 40:
            s.send(b"\r")
            time.sleep(rng.uniform(0.6, 1.5))
        elif rng.random() < 1 / 25:
            s.send(b"\x7f")
            time.sleep(rng.uniform(0.1, 0.3))
        c = chars[i % len(chars)]
        off = s.size()
        t0 = time.monotonic()
        s.send(c)
        t = s.wait_for(c, 5.0, since=off)
        lat.append(t - t0 if t is not None else None)
        # Gaps between keys: mostly 80 to 250 ms, sometimes a pause.
        gap = rng.lognormvariate(math.log(0.14), 0.5)
        time.sleep(max(0.0, min(gap, 1.5) - (time.monotonic() - t0)))
    s.close()
    done = [v for v in lat if v is not None]
    return {
        "shown_at_once": round(sum(v < 0.02 for v in done) / len(lat), 2),
        "response_ms": spread(lat),
        "mean_ms": round(sum(done) / len(done) * 1000, 1),
    }


# ------------------------------------------- a link that comes and goes

def ticker(tmp, hz=50):
    """A session whose screen changes `hz` times a second: token `Tn.` at
    a place of its own each time, so that it is drawn whole whatever the
    client showed before. Returns the command and the file where the time
    of each token is written."""
    stamps = os.path.join(tmp, "ticks")
    open(stamps, "w").close()
    script = os.path.join(tmp, "ticker.py")
    with open(script, "w") as fh:
        fh.write(
            "import sys, time\n"
            "out = open(sys.argv[1], 'a')\n"
            "n = 0\n"
            "while True:\n"
            "    n += 1\n"
            "    out.write('%d %.6f\\n' % (n, time.time())); out.flush()\n"
            "    sys.stdout.write('\\033[2J\\033[%d;%dHT%d.' % (n % 37 + 2, n % 11 * 12 + 1, n))\n"
            "    sys.stdout.flush()\n"
            f"    time.sleep({1 / hz})\n")
    return [sys.executable, "-I", script, stamps], stamps


def shown_ticks(s, stamps):
    """(time written, time shown) of every token the client drew."""
    wall = time.time() - time.monotonic()
    with open(stamps) as fh:
        written = {int(n): float(t) - wall for n, t in (line.split() for line in fh)}
    out = []
    with s.lock:
        buf, events = bytes(s.buf), list(s.events)
    for m in re.finditer(rb"T(\d+)\.", buf):
        n = int(m.group(1))
        if n in written:
            shown = next(t for t, off in reversed(events) if off <= m.start())
            out.append((written[n], shown))
    return out


def w_outage(tool, bins, tmp, seconds=10.0, times=4):
    """The link goes away for a while (a tunnel, a lift) under a screen
    that keeps changing, and comes back: how long until the client shows
    something written after it came back. Several times over, each a
    little longer than the last by an odd amount: the answer depends on
    where in a tool's rhythm of frames the link happens to return."""
    rng = random.Random(9)
    command, stamps = ticker(tmp)
    s = Session(tool, bins, command, {"delay": 0.04})
    s.wait_match(rb"T\d\d+\.", 20)
    backs = []
    for _ in range(times):
        time.sleep(rng.uniform(2.0, 2.2))
        gone = seconds + rng.uniform(0, 0.2)
        s.proxy.blackout(gone)
        backs.append(s.proxy.blackout_until)
        time.sleep(gone + 4.0)
    shown = shown_ticks(s, stamps)
    delivered = list(s.proxy.delivered)
    s.close()
    fresh, first = [], []
    for back in backs:
        after = [t for written, t in shown if written >= back]
        down = next((t for t, d in delivered if t >= back and d == "down"), None)
        fresh.append(min(after) - back if after else None)
        first.append(down - back if down else None)
    return {
        "fresh_screen_ms": spread(fresh, digits=0),
        "first_datagram_down_ms": spread(first, digits=0),
    }


def w_outage_short(tool, bins, tmp):
    return w_outage(tool, bins, tmp, 2.0, times=6)


def w_outage_long(tool, bins, tmp):
    return w_outage(tool, bins, tmp, 30.0, times=2)


def w_roam(tool, bins, tmp):
    """The client's address changes (Wi-Fi to cellular) under a changing
    screen: the longest the screen stood still around the change, six
    times over. The server keeps sending to the old address until it
    hears from the new one."""
    rng = random.Random(9)
    command, stamps = ticker(tmp)
    s = Session(tool, bins, command, {"delay": 0.04})
    s.wait_match(rb"T\d\d+\.", 20)
    moves = []
    for _ in range(6):
        time.sleep(rng.uniform(3.0, 3.3))
        moves.append(time.monotonic())
        s.proxy.roam()
    time.sleep(3.0)
    shown = sorted(t for _, t in shown_ticks(s, stamps))
    s.close()
    gaps = list(zip(shown, shown[1:]))
    usual = sorted(b - a for a, b in gaps if b < moves[0])
    still = []
    for moved in moves:
        around = [b - a for a, b in gaps if a <= moved + 2.0 and b >= moved]
        still.append(max(around) if around else None)
    return {
        "longest_still_ms": spread(still, digits=0),
        "usual_still_ms": round(usual[len(usual) // 2] * 1000) if usual else None,
    }


# ----------------------------------------------------- what Oxbow carries

def agent(tmp, seconds=20):
    """Output like a coding agent's: prose arriving a few words at a time
    and scrolling, a status line redrawn ten times a second, a block of
    tool output now and then. A marker `Mn.` is written four times a
    second, with its time, to measure how stale the screen is."""
    stamps = os.path.join(tmp, "marks")
    open(stamps, "w").close()
    script = os.path.join(tmp, "agent.py")
    with open(script, "w") as fh:
        fh.write(r"""
import random, sys, time
rng = random.Random(8)
words = [''.join(rng.choice('abcdefghijklmnopqrstuvwxyz') for _ in range(rng.randint(2, 9))) for _ in range(400)]
out = open(sys.argv[1], 'a')
w = sys.stdout.write
w('\033[2J\033[1;44r\033[44;1H')
start = time.time(); tick = 0; col = 0; marks = 0; tokens = 0
while time.time() - start < float(sys.argv[2]):
    tick += 1
    # About 60 words a second, in bursts as tokens arrive.
    for _ in range(rng.choice((0, 1, 1, 2))):
        word = rng.choice(words); tokens += 1
        if col + len(word) > 100:
            w('\r\n'); col = 0
        w(word + ' '); col += len(word) + 1
    if tick % 250 == 0:
        w('\r\n\033[2m$ cargo test\r\n')
        for i in range(30):
            w('test %s::%s ... \033[32mok\033[0;2m\r\n' % (rng.choice(words), rng.choice(words)))
        w('\033[0m'); col = 0
    if tick % 5 == 0:
        w('\0337\033[46;1H\033[2K\033[7m %s  %d tokens  %.1fs \033[0m\0338'
          % ('|/-\\'[tick // 5 % 4], tokens, time.time() - start))
    if tick % 12 == 0:
        marks += 1
        out.write('%d %.6f\n' % (marks, time.time())); out.flush()
        w('\0337\033[48;1H\033[2K\033[%dGM%d.\0338' % (marks % 9 * 14 + 1, marks))
    sys.stdout.flush()
    time.sleep(0.02)
time.sleep(60)
""")
    return [sys.executable, "-I", script, stamps, str(seconds)], stamps


def w_agent(tool, bins, tmp, link=None):
    links = patterns(link or {})
    seconds = 20 if len(links) == 1 else 12
    behind, age, never, kbytes, pkts = [], [], 0, [], []
    for one in links:
        command, stamps = agent(tmp, seconds)
        s = Session(tool, bins, command, one)
        s.wait_match(rb"M\d+\.", 30)
        s.proxy.reset()
        began = time.monotonic()
        time.sleep(seconds + 4)
        st = traffic(s)
        took = min(seconds, time.monotonic() - began)
        wall = time.time() - time.monotonic()
        with open(stamps) as fh:
            written = {int(n): float(t) - wall for n, t in (line.split() for line in fh)}
        with s.lock:
            buf, events = bytes(s.buf), list(s.events)
        s.close()
        stale = {}
        for m in re.finditer(rb"M(\d+)\.", buf):
            n = int(m.group(1))
            if n in written and n not in stale:
                shown = next(t for t, off in reversed(events) if off <= m.start())
                stale[n] = shown - written[n]
        behind += [stale[n] for n in written if n > 2 and n in stale]
        never += sum(n not in stale for n in written if n > 2)
        # How old what the screen shows is, as time goes by: between two
        # marks shown, the first of them keeps ageing. (How long a mark
        # shown took to arrive says less: a mark that is skipped counts
        # for nothing there, and it is the stalest of all.)
        timeline = sorted((stale[n] + written[n], written[n]) for n in stale if n > 2)
        for (at, was), (until, _) in zip(timeline, timeline[1:]):
            t = at
            while t < until:
                age.append(t - was)
                t += 0.01
        kbytes.append(st["down_bytes"] / 1000 / took)
        pkts.append(st["down_pkts"] / took)
    return {
        "screen_age_ms": spread(age),
        "behind_ms": spread(behind),
        "marks_never_shown": never,
        "down_kbytes_per_s": round(sum(kbytes) / len(kbytes), 1),
        "down_pkts_per_s": round(sum(pkts) / len(pkts), 1),
    }


def w_agent_wan(tool, bins, tmp):
    return w_agent(tool, bins, tmp, LINKS["wan"])


def w_agent_lte(tool, bins, tmp):
    return w_agent(tool, bins, tmp, LINKS["lte"])


def w_agent_bad(tool, bins, tmp):
    return w_agent(tool, bins, tmp, LINKS["bad"])


def w_typing_lte(tool, bins, tmp):
    return typing_on(tool, bins, LINKS["lte"])


def w_typing_bad(tool, bins, tmp):
    return typing_on(tool, bins, LINKS["bad"])


def typing_on(tool, bins, link):
    """Key to echo on `link`, local echo off: what the far end and the
    link add, with every key that waits for a retransmission in the
    tail."""
    links = patterns(link)
    keys = 200 // len(links)
    chars = [ch.encode() for ch in "ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏÐÑÒÓÔÕÖØÙÚÛÜÝÞß"]
    lat, up, down = [], 0, 0
    for one in links:
        s = Session(tool, bins, ["sh", "-c", "stty -icanon; exec cat >/dev/null"], one)
        s.wait_for(b"\x1b", 15)
        settle(s, 1.0)
        s.proxy.reset()
        for i in range(keys):
            c = chars[i % len(chars)]
            off = s.size()
            t0 = time.monotonic()
            s.send(c)
            t = s.wait_for(c, 10.0, since=off)
            lat.append(t - t0 if t is not None else None)
            time.sleep(max(0.0, 0.15 - (time.monotonic() - t0)))
        st = traffic(s)
        s.close()
        up += st["up_bytes"]
        down += st["down_bytes"]
    return {
        "echo_ms": spread(lat),
        "never": sum(v is None for v in lat),
        "up_bytes_per_key": round(up / len(lat), 1),
        "down_bytes_per_key": round(down / len(lat), 1),
    }


# ------------------------------------------------ streams (rosh only)

def speech(seconds, rate=24000, seed=6):
    """s16le mono PCM that is not noise: a voice-like buzz with formants
    and pauses, so that it compresses as speech does (a little)."""
    rng = random.Random(seed)
    out = bytearray()
    phase = 0.0
    level = 0.0
    for i in range(int(seconds * rate)):
        if i % (rate // 8) == 0:  # a new syllable, or silence
            target = rng.choice((0.0, 0.3, 0.6, 0.9))
            pitch = rng.uniform(90, 180)
        level += (target - level) * 0.002
        phase += pitch / rate
        v = sum(math.sin(2 * math.pi * phase * k) / k for k in (1, 2, 3, 5, 8))
        v = level * v * 0.4 + rng.gauss(0, 0.01)
        out += struct.pack("<h", max(-32767, min(32767, int(v * 32767))))
    return bytes(out)


def w_stream(tool, bins, tmp, link, record, period, up=True):
    """Records through a forwarded connection, as Oxbow sends a microphone
    to the machine that transcribes it (`up`: client to server) or speech
    back to be played: one record of `record(n)` bytes every `period`
    seconds. How long each takes to arrive whole, and the bytes on the
    wire for the bytes sent. mosh forwards nothing, so there is no
    comparison: the least possible is the link's own delay."""
    if tool != "rosh":
        return {"skipped": "mosh has no forwarding"}
    links = patterns(link)
    seconds = 20 if len(links) == 1 else 12
    took_ms, never, sent, wire, pkts = [], 0, [], [], []
    for one in links:
        r = stream(bins, one, record, period, seconds, up)
        took_ms += r["took"]
        never += r["never"]
        sent.append(r["sent"])
        wire.append(r["wire"])
        pkts.append(r["pkts"])
    return {
        "arrives_ms": spread(took_ms, digits=0),
        "never": never,
        "sent_kbytes_per_s": round(sum(sent) / len(sent), 1),
        "wire_kbytes_per_s": round(sum(wire) / len(wire), 1),
        "wire_pkts_per_s": round(sum(pkts) / len(pkts), 1),
    }


def stream(bins, link, record, period, seconds, up):
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    probe = socket.socket()
    probe.bind(("127.0.0.1", 0))
    local = probe.getsockname()[1]
    probe.close()
    spec = f"{local}:127.0.0.1:{listener.getsockname()[1]}"
    s = Session("rosh", bins, ["sh", "-c", "sleep 600"], link, client_args=("-L", spec))
    s.wait_for(b"\x1b", 15)
    time.sleep(1.0)
    near = socket.create_connection(("127.0.0.1", local), timeout=10)
    far, _ = listener.accept()
    src, dst = (near, far) if up else (far, near)
    count = int(seconds / period)
    sent, got = {}, {}

    def read():
        buf = b""
        dst.settimeout(seconds + 60)
        try:
            while len(got) < count:
                data = dst.recv(1 << 16)
                if not data:
                    return
                buf += data
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    got[int(line.split(b" ", 1)[0])] = time.monotonic()
        except OSError:
            pass

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    time.sleep(0.5)
    s.proxy.reset()
    payload = 0
    start = time.monotonic()
    for n in range(count):
        body = record(n)
        payload += len(body)
        sent[n] = time.monotonic()
        src.sendall(b"%d " % n + body + b"\n")
        time.sleep(max(0.0, start + (n + 1) * period - time.monotonic()))
    reader.join(seconds + 30)
    st = traffic(s)
    took = time.monotonic() - start
    for sock in (near, far, listener):
        sock.close()
    s.close()
    d = "up" if up else "down"
    return {
        "took": [got[n] - sent[n] for n in sent if n in got],
        "never": sum(n not in got for n in sent),
        "sent": payload / 1000 / seconds,
        "wire": st[d + "_bytes"] / 1000 / took,
        "pkts": st[d + "_pkts"] / took,
    }


def pcm_records(seconds):
    """Oxbow's microphone today: a quarter second of 24 kHz PCM, base64 in
    a JSON record."""
    audio = speech(seconds + 1)
    def record(n):
        piece = audio[n * 12000:(n + 1) * 12000]
        return (b'{"v":1,"op":"audio","utterance_id":"u1","seq":%d,"pcm":"' % n
                + base64.b64encode(piece) + b'"}')
    return record


def opus_records(n):
    """What a speech codec would send: 60 ms at 24 kbit/s, which does not
    compress further."""
    return base64.b64encode(random.Random(n).randbytes(180))


def w_voice_up_wan(tool, bins, tmp):
    return w_stream(tool, bins, tmp, LINKS["wan"], pcm_records(20), 0.25)


def w_voice_up_lte(tool, bins, tmp):
    return w_stream(tool, bins, tmp, LINKS["lte"], pcm_records(20), 0.25)


def w_voice_up_bad(tool, bins, tmp):
    return w_stream(tool, bins, tmp, LINKS["bad"], pcm_records(20), 0.25)


def w_voice_down_lte(tool, bins, tmp):
    return w_stream(tool, bins, tmp, LINKS["lte"], pcm_records(20), 0.25, up=False)


def w_codec_up_lte(tool, bins, tmp):
    return w_stream(tool, bins, tmp, LINKS["lte"], opus_records, 0.06)


def w_codec_up_bad(tool, bins, tmp):
    return w_stream(tool, bins, tmp, LINKS["bad"], opus_records, 0.06)


# The table of BENCHMARKS.md.
CORE = {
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
# What the mosh paper measured.
MOSH = {
    "typing_loss29": w_typing_loss29,
    "typing_predict": w_typing_predict,
}
# Links that fade, stop and move.
NETWORK = {
    "typing_lte": w_typing_lte,
    "typing_bad": w_typing_bad,
    "outage_short": w_outage_short,
    "outage": w_outage,
    "outage_long": w_outage_long,
    "roam": w_roam,
    "agent": w_agent,
    "agent_wan": w_agent_wan,
    "agent_lte": w_agent_lte,
    "agent_bad": w_agent_bad,
}
# What rosh carries beside the terminal.
STREAMS = {
    "voice_up_wan": w_voice_up_wan,
    "voice_up_lte": w_voice_up_lte,
    "voice_up_bad": w_voice_up_bad,
    "voice_down_lte": w_voice_down_lte,
    "codec_up_lte": w_codec_up_lte,
    "codec_up_bad": w_codec_up_bad,
}
SUITES = {"core": CORE, "mosh": MOSH, "network": NETWORK, "streams": STREAMS}
WORKLOADS = {**CORE, **MOSH, **NETWORK, **STREAMS}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--mosh", required=True, help="directory with mosh-server and mosh-client")
    ap.add_argument("--rosh", required=True, help="directory with rosh-server and rosh")
    ap.add_argument("--suite", default="core",
                    help="core (default), mosh, network, streams, or all")
    ap.add_argument("--workloads", help="these, not a suite's")
    ap.add_argument("--tools", default="mosh,rosh")
    ap.add_argument("--json", help="write results here")
    ap.add_argument("--repeat", type=int, default=1)
    args = ap.parse_args()
    results = {}
    with tempfile.TemporaryDirectory() as tmp:
        names = (args.workloads.split(",") if args.workloads
                 else list(WORKLOADS if args.suite == "all" else SUITES[args.suite]))
        for w in names:
            for tool in args.tools.split(","):
                bins = args.mosh if tool == "mosh" else args.rosh
                for _ in range(args.repeat):
                    r = WORKLOADS[w](tool, bins, tmp)
                    results.setdefault(w, {}).setdefault(tool, []).append(r)
                    print(f"{w:14} {tool:5} {json.dumps(r)}", flush=True)
    if args.json:
        with open(args.json, "w") as fh:
            json.dump(results, fh, indent=1)


if __name__ == "__main__":
    main()
