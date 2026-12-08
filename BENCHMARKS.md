# rosh vs mosh: benchmarks

All numbers come from `bench/compare.py`, which runs both tools the same
way on one machine: the server (`mosh-server` 1.4.0 / `rosh-server`) behind
a UDP proxy that counts every datagram and byte in each direction and can
add delay, loss, a bandwidth limit with a drop-tail queue, and ECN
congestion marks; the client in a 160x50 pseudo-terminal driven by the
script. Byte counts include IPv4 and UDP headers (28 bytes per datagram).

```
python3 -I bench/compare.py --mosh /nix/store/...-mosh-1.4.0/bin \
    --rosh target/release --repeat 3 --json results.json
```

Results: median of 3 runs, rosh at `509297a`, mosh 1.4.0 (nixpkgs), on an
AMD Ryzen 9 5950X running Linux 7.3, with 8 CPUs reserved for the
benchmark while it ran.

## Summary

| Workload | Metric | mosh 1.4 | rosh |
|---|---|---|---|
| typing | key-to-echo latency, median (p95) | 9.7 ms (9.7) | **1.4 ms (1.5)** |
| typing | bytes per keystroke, up / down | 106 / 113 | **63 / 66** |
| typing, 60 ms RTT, local echo | bytes per keystroke, up / down | 110 / 118 | **68 / 68** |
| startup, 40 ms RTT | connect to first screen | 202 ms | **64 ms** |
| flood (`seq 1 1000000`) | time to last line | 0.91 s | **0.42 s** |
| flood | server CPU | 0.87 s | **0.41 s** |
| flood | datagrams down | 47 | **17** |
| redraw (full-screen, 20 fps, 6 s) | bytes down | 196 kB | **110 kB** |
| redraw | server / client CPU | 0.11 / 0.09 s | **0.05 / 0.03 s** |
| paging (`less`, 60 pages) | bytes down / up | 113 / 6.3 kB | **66 / 3.8 kB** |
| idle (second minute) | datagrams / bytes per minute | 40 / 3.8 kB | **12 / 0.7 kB** |
| lossy (10% loss, 40 ms, 200 kB/s; 3 noisy full redraws) | time to each frame | 1.42 / 0.14 / 0.14 s | 0.30 / 0.31 / 0.22 s |
| lossy | bytes down | 112 kB | **30 kB** |
| slow (512 kbit/s, 100 ms, 8-packet queue) | time to each frame | 0.33 / 0.34 / 0.34 s | 0.32 / 0.33 / 0.33 s |
| ecn (200 updates/s, 20 ms RTT) | frames/s, unmarked / CE-marked | 50 / 4 | 50 / 4 |
| ecn | kB/s down, unmarked | 9.2 | **7.5** |

In one line: about 7x lower echo latency on a fast link, 3x faster
startup, 40% fewer bytes per keystroke, half the server CPU and time for
output floods, 40% fewer bytes for redraws and paging, a third of the
idle datagrams, and a lossy link's worst redraw in 0.3 s instead of 1.4 s
with about a quarter of the bytes.

## Workloads

* **typing**: 200 keystrokes at 20/s into `cat` with local echo off; the
  latency is from writing the key into the client's pty to its echo being
  drawn there. `typing_wan` is the same over a 60 ms round trip with
  adaptive local echo on (both tools then echo locally at once, so the
  latency is the same; the bytes are not).
* **flood**: `seq 1 1000000`; time until the last line is drawn (1 s of
  sleep before it subtracted), and CPU used by the server meanwhile.
* **redraw**: an htop-like full-screen colored display redrawn every 50 ms
  for 6 s.
* **paging**: `less` on a large file, 60 page-downs at 10/s.
* **idle**: one minute with nothing happening (after the first minute, when
  both tools have settled into their heartbeat).
* **startup**: from running the client to the first screen, over 40 ms of
  round trip (mosh's and rosh's own UDP startup only: the server is
  started over a stand-in for ssh that adds no delay).
* **lossy**: three screens of random colored text (hard to compress), each a
  full redraw, over 40 ms each way, 10% random loss and 200 kB/s; time from
  each redraw until its last line is on screen.
* **slow**: the same redraws over 512 kbit/s with 100 ms each way and only
  8 packets of queue: losses come only from the sender's own bursts.
* **ecn**: a screen updating 200 times a second; datagrams per second as is,
  then with every server-to-client datagram marked Congestion Experienced.

## Where the gains come from

What rosh does differently from mosh, and what each difference buys
(mosh → rosh, from the table above):

| Difference | Effect |
|---|---|
| **No send delay on interactive input.** mosh holds every frame for at least 8 ms (`SEND_MINDELAY`) to batch output; rosh sends a frame that answers a keystroke after 1 ms (8 ms for other output, 20 ms for a bare ack), and the client sends keystrokes at once. | echo 9.7 → 1.4 ms |
| **No frame throttle before the first RTT sample.** mosh paces frames by SRTT from the start, with a 1 s initial guess, so the first screen waits. | startup 202 → 64 ms |
| **A smaller wire format.** 4-byte header (31 bits of sequence number, the full 64 in the nonce) instead of 8; no chaff (0-16 random bytes per datagram in mosh); state numbers delta-encoded; version and compression flags in one byte; single-fragment instructions carry no fragment id; fragment data runs to the end of the datagram. | 106 → 63 bytes per keystroke |
| **Smaller screen diffs.** Shortest cursor moves (CUF, CHA, short CUP) or rewriting a short gap instead; spaces kept as blank cells so runs go out as ECH; REP for repeated characters; no cursor hiding and showing around every update; DEFLATE level 6 (zstd was tried: larger at these sizes). | paging 113 → 66 kB, redraw 196 → 110 kB |
| **Selective retransmission.** The receiver reports which fragments of a large update it holds and only the missing ones are resent; a timeout first probes with one fragment (most timeouts are a lost ack); a resend of something already received is re-acked at once. mosh resends the whole update, under a new id, so fragments of different attempts never combine. | lossy worst frame 1.42 → 0.30 s, 112 → 30 kB |
| **Emulator and diff CPU.** Rows are shared by reference with lineage ids (a scroll moves rows instead of copying cells, and the diff turns it into DL/IL), and cells are 24 bytes. | flood server CPU 0.87 → 0.41 s |
| **Idle back-off.** Both ends lengthen their heartbeat while nothing happens (mosh: the client only). | idle 40 → 12 datagrams per minute |

Like mosh, rosh sends its datagrams ECT(0), and a CE mark makes the
receiver echo the timestamp 500 ms early so the sender slows down: both
fall from 50 to 4 frames/s under CE marks.

Not done, because the harness shows no gain: **pacing** of fragment bursts
(the `slow` workload ties with mosh, since selective resend repairs the
tail drops cheaply).

## Other measurements

* `cargo run --release --example emubench`: terminal emulation at about 39
  MB/s (25 MB/s with local scrollback), 2000 full-screen diffs in about
  400 ms.
* Forwarding (`-L`) over SSP: 42 MB/s on loopback, 10 MB/s at 50 ms RTT.
* `tests/net_fuzz.rs` (deterministic network fuzzing, see DESIGN.md) runs
  seeded hostile-network sessions: 48 by default, more with
  `ROSH_FUZZ_SEEDS`.

## Caveats

* One machine, loopback plus a userspace proxy: the impairments are the
  proxy's, not a kernel qdisc's.
* The lossy workload uses one fixed loss pattern per tool, so its frame
  times are one sample of a random process.
