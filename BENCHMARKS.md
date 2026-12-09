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

Results: median of 3 runs, rosh at `c4ac8ad`, mosh 1.4.0 (nixpkgs), on an
AMD Ryzen 9 5950X running Linux 7.3, with 8 CPUs reserved for the
benchmark while it ran (`bench/run.sh`). The run is in
[`bench/results`](bench/results), and `bench/charts.py` draws the charts
from it, as TikZ (the `.tex` of each is beside its `.svg` in
[`bench/charts`](bench/charts)).

![Time from a key to its echo](bench/charts/typing.svg)

![Time to draw a full-screen redraw on a link losing 10% of packets, all 72 redraws](bench/charts/lossy.svg)

![Bytes on the wire as a share of mosh's](bench/charts/bytes.svg)

![Startup and output flood](bench/charts/speed.svg)

## Summary

| Workload | Metric | mosh 1.4 | rosh |
|---|---|---|---|
| typing | key-to-echo latency, median (p95) | 9.7 ms (9.7) | **1.4 ms (1.5)** |
| typing | bytes per keystroke, up / down | 106 / 113 | **61 / 64** |
| typing, 80 ms RTT | key-to-echo latency, median (p95) | 89.8 ms (90.8) | **84.5 ms (88.5)** |
| typing, 80 ms RTT, 10% loss | key-to-echo latency, median (p95) | 90.7 ms (273) | **84.5 ms (88.6)** |
| typing, 80 ms RTT, 10% loss | bytes per keystroke, up / down | 120 / 241 | 118 / 264 |
| typing, 60 ms RTT, local echo | bytes per keystroke, up / down | 110 / 118 | **67 / 67** |
| startup, 40 ms RTT | connect to first screen | 203 ms | **64 ms** |
| flood (`seq 1 1000000`) | time to last line | 0.83 s | **0.43 s** |
| flood | server CPU | 0.81 s | **0.42 s** |
| flood | datagrams down | 43 | **17** |
| flood | bytes down | 11.8 kB | 15.7 kB with scrollback; **2.5 kB** without |
| redraw (full-screen, 20 fps, 6 s) | bytes down | 196 kB | **111 kB** |
| redraw | server / client CPU | 0.10 / 0.08 s | **0.04 / 0.03 s** |
| paging (`less`, 60 pages) | bytes down / up | 113 / 6.3 kB | **65.5 / 3.6 kB** |
| idle (second minute) | datagrams / bytes per minute | 40 / 3.8 kB | **12 / 0.7 kB** |
| lossy (10% loss, 40 ms, 200 kB/s; 72 noisy full redraws) | time to a frame, median / 90th percentile / worst | 0.13 / 0.90 / 1.51 s | **0.09 / 0.17 / 0.42 s** |
| lossy | bytes down per 3 redraws | 93 kB | **29 kB** |
| slow (512 kbit/s, 100 ms, 8-packet queue) | time to each frame | 0.22 / 0.22 / 0.22 s | 0.22 / 0.22 / 0.22 s |
| ecn (200 updates/s, 20 ms RTT) | frames/s, unmarked / CE-marked | 50 / 4 | 50 / 4 |
| ecn | kB/s down, unmarked / CE-marked | 9.2 / 1.4 | **6.6 / 1.2** |

In one line: about 7x lower echo latency on a fast link and a faster echo
on a long one, an echo that hardly notices 10% loss (the 95th percentile
is 89 ms where mosh's is 273 ms), 3x faster startup, 40% fewer bytes per
keystroke, half the server CPU and time for output floods, 40% fewer
bytes for redraws and paging, a third of the idle datagrams, and on a
lossy link nine redraws in ten within 0.17 s where mosh needs 0.9 s, for
a third of the bytes.

Where rosh is not ahead:

* **flood, bytes**: rosh also sends the lines that scrolled off the
  screen, for the client's scrollback, which mosh does not have. Without
  it (`--scrollback 0`) rosh sends a fifth of mosh's bytes.
* **typing with 10% loss, bytes down**: echoes go out twice on a lossy
  link, which is what keeps the 95th percentile at 89 ms.
* **lossy**: of the 72 redraws rosh was faster than mosh on 38, level
  with it (within 2 ms) on 30, and slower on 4: redraws that lost a
  datagram before the link was known to be lossy, where mosh's lost
  none.
* **slow** and the frame rate under **ecn** marks are ties.

## Workloads

* **typing**: 200 keystrokes at 20/s into `cat` with local echo off; the
  latency is from writing the key into the client's pty to its echo being
  drawn there. Then the same over 80 ms of round trip, where the latency
  is what the far end and the protocol add to the link's own; with 10% of
  datagrams lost each way; and over 60 ms with adaptive local echo on
  (both tools then echo locally at once, so the latency is the same; the
  bytes are not).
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
  the moment each starts to be written until its last line is on screen.
  Random loss is a different pattern every time, and one pattern says
  little (a redraw that loses nothing is as fast as the link, whatever
  sent it), so each run takes 8 patterns, the same ones for both tools:
  72 redraws over the 3 runs.
* **slow**: three such redraws over 512 kbit/s with 100 ms each way and
  only 8 packets of queue: losses come only from the sender's own bursts.
* **ecn**: a screen updating 200 times a second; datagrams per second as is,
  then with every server-to-client datagram marked Congestion Experienced.

## Where the gains come from

What rosh does differently from mosh, and what each difference buys
(mosh → rosh, from the table above):

| Difference | Effect |
|---|---|
| **No send delay on interactive input.** mosh holds every frame for at least 8 ms (`SEND_MINDELAY`) to batch output; rosh sends a frame that answers a keystroke after 1 ms (8 ms for other output, 20 ms for a bare ack), and the client sends keystrokes at once. A frame that carries input or answers it also waits only the minimum frame interval after the frame before, not half the round trip. | echo 9.7 → 1.4 ms; over 80 ms, 89.8 → 84.5 ms |
| **No frame throttle before the first RTT sample.** mosh paces frames by SRTT from the start, with a 1 s initial guess, so the first screen waits. | startup 203 → 64 ms |
| **A smaller wire format.** 4-byte header (31 bits of sequence number, the full 64 in the nonce) instead of 8; no chaff (0-16 random bytes per datagram in mosh); state numbers that take no bytes in the usual case; version and flags in one byte; single-fragment instructions carry no fragment id; fragment data runs to the end of the datagram. | 106 → 61 bytes per keystroke |
| **Smaller screen diffs.** Shortest cursor moves (CUF, CHA, short CUP) or rewriting a short gap instead; spaces kept as blank cells so runs go out as ECH; REP for repeated characters; no cursor hiding and showing around every update; DEFLATE level 6 (zstd was tried: larger at these sizes). | paging 113 → 65.5 kB, redraw 196 → 111 kB |
| **Selective retransmission.** The receiver reports which fragments of a large update it holds and only the missing ones are resent; it reports a lost end of a burst itself, without waiting for the sender to time out. mosh resends the whole update, under a new id, so fragments of different attempts never combine. | lossy worst frame 1.51 → 0.42 s |
| **Repair packets.** On a link known to lose datagrams at random, a large update is followed by one or two repair packets per six fragments, which restore any one or two that are lost with no round trip; a keystroke, its echo and an ack go out twice. The link is known from what the receiver says never arrived. | lossy 90th percentile 0.90 → 0.17 s, for 93 → 29 kB; echo with 10% loss, 95th percentile 273 → 89 ms |
| **Nothing builds on what was lost.** A large update is a diff from the acknowledged state only; a receiver that cannot apply an update says so at once, and the sender starts over from what was acknowledged. | (the tail of both rows above) |
| **Emulator and diff CPU.** Rows are shared by reference with lineage ids (a scroll moves rows instead of copying cells, and the diff turns it into DL/IL), and cells are 24 bytes. | flood server CPU 0.81 → 0.42 s |
| **Idle back-off.** Both ends lengthen their heartbeat while nothing happens (mosh: the client only). | idle 40 → 12 datagrams per minute |
| **Scrollback from the client's own screen.** A line that scrolls off was nearly always on the screen the client already holds, so the update names the rows and the client keeps them. | ecn 9.2 → 6.6 kB/s, with scrollback, which mosh does not have |

Like mosh, rosh sends its datagrams ECT(0), and a CE mark makes the
receiver echo the timestamp 500 ms early so the sender slows down: both
fall from 50 to 4 frames/s under CE marks.

Not done, because the harness shows no gain: **pacing** of fragment bursts
(the `slow` workload ties with mosh, since selective resend repairs the
tail drops cheaply).

## Other measurements

* `cargo run --release --example emubench`: terminal emulation at about 39
  MB/s (23 MB/s with local scrollback), 2000 full-screen diffs in about
  410 ms.
* Forwarding (`-L`) over SSP: 59 MB/s on loopback, 13 MB/s at 50 ms RTT.
* `tests/net_fuzz.rs` (deterministic network fuzzing, see DESIGN.md) runs
  3000 seeded hostile-network sessions in about 42 s
  (`ROSH_FUZZ_SEEDS=3000`; 48 by default).

## More suites

`bench/compare.py --suite mosh|network|streams` measures what the table
above does not: the tests of mosh's own paper, links modelled on cellular
ones (loss in fades, delay that varies, a rate limit), the link gone for
seconds, the client's address changing, an agent's output, and records
through a forwarded connection as Oxbow sends a microphone. From the
same machine and the same code (`890dfb6`), median of 3 runs:

![mosh's benchmark program and the loss test of the mosh paper](bench/charts/mosh-tests.svg)

![Typing on links that fade as radio does](bench/charts/cellular.svg)

mosh has one benchmark program (`src/examples/benchmark.cc`: for each
keystroke, predict its echo, lay it over the screen, compute the output);
`examples/predictbench.rs` is the same loop on rosh's client. The mosh
paper tested loss with 100 ms of round trip and 29% of datagrams lost
each way, no local echo; its other result, how many keystrokes show at
once over half a second of round trip, comes out the same for both here
(95%; its traces of real typing are not published, so the typing is made
up). The link gone for 2, 10 and 30 s and the client's address changing
are ties: both show a fresh screen within about a tenth of a second of
the link coming back.

## Caveats

* One machine, loopback plus a userspace proxy: the impairments are the
  proxy's, not a kernel qdisc's.
* The links are models, not traces of real ones, and the typing is 20
  evenly spaced keys a second, not a person's.
