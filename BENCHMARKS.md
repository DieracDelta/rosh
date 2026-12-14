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

Results: median of 3 runs, rosh at `bc15c19` (built with rustc 1.98.1),
mosh 1.4.0 (nixpkgs), on an AMD Ryzen 9 5950X running Linux 7.3, with 8
CPUs reserved for each benchmark while it ran (`bench/run.sh`). The run is
in [`bench/results`](bench/results), and `bench/charts.py` draws the
charts from it, as TikZ (the `.tex` of each is beside its `.svg` in
[`bench/charts`](bench/charts)).

![Time from a key to its echo](bench/charts/typing.svg)

![Time to draw a full-screen redraw on a link losing 10% of packets, all 72 redraws](bench/charts/lossy.svg)

![Bytes on the wire as a share of mosh's](bench/charts/bytes.svg)

![Startup and output flood](bench/charts/speed.svg)

## Summary

| Workload | Metric | mosh 1.4 | rosh |
|---|---|---|---|
| typing | key-to-echo latency, median (p95) | 9.7 ms (9.8) | **1.4 ms (1.5)** |
| typing | bytes per keystroke, up / down | 106 / 113 | **61 / 64** |
| typing, 80 ms RTT | key-to-echo latency, median (p95) | 89.8 ms (90.8) | **84.5 ms (88.5)** |
| typing, 80 ms RTT, 10% loss | key-to-echo latency, median (p95), slowest | 90.7 ms (274), 471 | **84.5 ms (88.5), 267** |
| typing, 80 ms RTT, 10% loss | bytes per keystroke, up / down | 120 / 241 | 119 / **196** |
| typing, 60 ms RTT, local echo | bytes per keystroke, up / down | 109 / 118 | **67 / 67** |
| startup, 40 ms RTT | connect to first screen | 201 ms | **64 ms** |
| flood (`seq 1 1000000`) | time to last line | 0.88 s | **0.40 s** |
| flood | server CPU | 0.85 s | **0.39 s** |
| flood | datagrams down | 46 | **17** |
| flood | bytes down | 12.6 kB | 15.8 kB with scrollback; **2.7 kB** without |
| redraw (full-screen, 20 fps, 6 s) | bytes down | 196 kB | **111 kB** |
| redraw | server / client CPU | 0.11 / 0.08 s | **0.04 / 0.03 s** |
| paging (`less`, 60 pages) | bytes down / up | 113 / 6.2 kB | **66 / 3.6 kB** |
| idle (second minute) | datagrams / bytes per minute | 40 / 3.8 kB | **12 / 0.7 kB** |
| lossy (10% loss, 40 ms, 200 kB/s; 72 noisy full redraws) | time to a frame, median / 90th percentile / worst | 0.13 / 0.89 / 1.51 s | **0.09 / 0.17 / 0.41 s** |
| lossy | bytes down per 3 redraws | 76 kB | **29 kB** |
| slow (512 kbit/s, 100 ms, 8-packet queue) | time to each frame | 0.22 / 0.22 / 0.22 s | 0.22 / 0.22 / 0.22 s |
| ecn (200 updates/s, 20 ms RTT) | frames/s, unmarked / CE-marked | 50 / 4 | 50 / 4 |
| ecn | kB/s down, unmarked / CE-marked | 9.2 / 1.5 | **6.6 / 1.2** |

In one line: about 7x lower echo latency on a fast link and a faster echo
on a long one, an echo that hardly notices 10% loss (the 95th percentile
is 89 ms where mosh's is 274 ms), 3x faster startup, 40% fewer bytes per
keystroke, about half the server CPU and time for output floods, 40%
fewer bytes for redraws and paging, a third of the idle datagrams, and on
a lossy link nine redraws in ten within 0.17 s where mosh needs 0.89 s,
for less than two-fifths of the bytes.

Where rosh is not ahead:

* **flood, bytes**: rosh also sends the lines that scrolled off the
  screen, for the client's scrollback, which mosh does not have. Without
  it (`--scrollback 0`) rosh sends about a fifth of mosh's bytes.
* **lossy**: of the 72 redraws rosh was faster than mosh on 41, level
  with it (within 2 ms) on 25, and slower on 6: redraws that lost a
  datagram before the link was known to be lossy, where mosh's lost
  none.
* **slow**, **roam**, and the frame rate under **ecn** marks are ties.
* On the worst link of the other suites ([below](#more-suites)), slow
  keystrokes and median screen age on an agent's output are level with
  mosh's, and keystrokes spend more bytes on second copies.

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
| **No frame throttle before the first RTT sample.** mosh paces frames by SRTT from the start, with a 1 s initial guess, so the first screen waits. | startup 203 → 63 ms |
| **A smaller wire format.** 4-byte header (31 bits of sequence number, the full 64 in the nonce) instead of 8; no chaff (0-16 random bytes per datagram in mosh); state numbers that take no bytes in the usual case; version and flags in one byte; single-fragment instructions carry no fragment id; fragment data runs to the end of the datagram. | 107 → 61 bytes per keystroke |
| **Smaller screen diffs.** Shortest cursor moves (CUF, CHA, short CUP) or rewriting a short gap instead; spaces kept as blank cells so runs go out as ECH; REP for repeated characters; no cursor hiding and showing around every update; DEFLATE level 6 (zstd was tried: larger at these sizes). | paging 113 → 66 kB, redraw 196 → 111 kB |
| **Selective retransmission.** The receiver reports which fragments of a large update it holds and only the missing ones are resent; it reports a lost end of a burst itself, without waiting for the sender to time out. mosh resends the whole update, under a new id, so fragments of different attempts never combine. | lossy worst frame 1.50 → 0.41 s |
| **Repair packets.** On a link known to lose datagrams at random, a large update is followed by one or two repair packets per six fragments, which restore any one or two that are lost with no round trip; a keystroke, its echo, an ack and whatever is sent again go out twice. The link is known from what the receiver says never arrived. | lossy 90th percentile 0.90 → 0.17 s, for 98 → 29 kB; echo with 10% loss, 95th percentile 273 → 89 ms |
| **Nothing builds on what was lost.** A large update is a diff from the acknowledged state only; a receiver that cannot apply an update says so at once, and the sender starts over from what was acknowledged. | (the tail of both rows above) |
| **Emulator and diff CPU.** Rows are shared by reference with lineage ids (a scroll moves rows instead of copying cells, and the diff turns it into DL/IL), and cells are 24 bytes. | flood server CPU 0.82 → 0.37 s |
| **Idle back-off.** Both ends lengthen their heartbeat while nothing happens (mosh: the client only). | idle 40 → 12 datagrams per minute |
| **Scrollback from the client's own screen.** A line that scrolls off was nearly always on the screen the client already holds, so the update names the rows and the client keeps them. | ecn 9.1 → 6.6 kB/s, with scrollback, which mosh does not have |
| **Pipelined multi-fragment updates with delivery-rate pacing.** Up to four multi-fragment updates fly in parallel under a congestion window, paced from measured delivery rate and minimum RTT after queue drops, while channel data is budgeted into bounded chunks instead of growing into one giant update. | forwarding 57 → 141 MB/s (loopback), 11 → 16.3 MB/s (50 ms RTT); PCM over two bars 190 → 23 kB/s on the wire, 19 → 8.3 s median |

Like mosh, rosh sends its datagrams ECT(0), and a CE mark makes the
receiver echo the timestamp 500 ms early so the sender slows down: both
fall from 50 to 4 frames/s under CE marks.

## Other measurements

* `cargo run --release --example emubench`: terminal emulation at about 37
  MB/s (24 MB/s with local scrollback), 2000 full-screen diffs in about
  426 ms.
* Forwarding (`-L`) over SSP: 137 MB/s on loopback, 16.5 MB/s at 50 ms RTT.
* `tests/net_fuzz.rs` (deterministic network fuzzing, see DESIGN.md) runs
  3000 seeded hostile-network sessions in about 43 s
  (`ROSH_FUZZ_SEEDS=3000`; 48 by default).

## More suites

`bench/compare.py --suite mosh|network|streams` measures what the table
above does not, in the same run.

### mosh's own tests

![mosh's benchmark program and the loss test of the mosh paper](bench/charts/mosh-tests.svg)

mosh has one benchmark program (`src/examples/benchmark.cc`: for each
keystroke, predict its echo, lay it over the screen, compute the output);
`examples/predictbench.rs` is the same loop on rosh's client: 38 µs
against 22 µs a keystroke (rustc 1.98.1; 19 µs on 1.99.0). The mosh paper
tested loss with 100 ms of round trip and 29% of datagrams lost each way,
no local echo: here mosh's median is 152 ms (mean 230, 95th percentile
571) and rosh's 102 ms (mean 132, 95th percentile 305). Its other result,
how many keystrokes show at once over half a second of round trip, comes
out the same for both (95%; its traces of real typing are not published,
so the typing is made up).

### Links that fade, stop and move

![Typing on links that fade as radio does](bench/charts/cellular.svg)

Two models of cellular links, each over four patterns of fades: **LTE**
(60 to 100 ms round trip, short fades that lose about 2% of datagrams in
bursts) and **two bars** (300 to 600 ms round trip, a third of a second of
fade every few seconds, 320 kbit/s).

| Workload | Metric | mosh 1.4 | rosh |
|---|---|---|---|
| typing, LTE | key-to-echo, median / p95 / slowest | 89.8 / 114 / 716 ms | **81.0 / 98.5 / 366 ms** |
| typing, LTE | bytes per keystroke, up / down | 121 / 225 | **110 / 166** |
| typing, two bars | key-to-echo, median / p95 / slowest | 520 / 929 / 2231 ms | **473** / 956 / **1776 ms** |
| typing, two bars | bytes per keystroke, up / down | 195 / 222 | 251 / 245 |
| agent output, LTE | screen age, median / p95 | 183 / 301 ms | **180 / 293 ms** |
| agent output, LTE | kB/s down | 4.5 | **3.4** |
| agent output, two bars | screen age, median / p95 | 470 / 1028 ms | 493 / 1080 ms |
| agent output, two bars | quarter-second marks never shown, of about 190 | 30 | **24** |
| link gone for 2, 10, 30 s | fresh screen after it returns (median of 6 / 4 / 2 outages) | 75 / 75 / 61 ms | **70** / 88 / 73 ms |
| client's address changes | longest the screen stood still (median of 6 roams) | 124 ms | 124 ms |

On two bars rosh's typical echo is sooner and its tail varies with where
keystrokes land relative to the fades; it spends more bytes there, on the
second copies of keystrokes and echoes. An agent's output (prose arriving
in bursts, a status line, blocks of tool output) is measured by how old
what is on screen is as time goes by, so skipped frames count: rosh is
fresher on LTE for fewer bytes, and close on two bars with a fifth fewer
skipped marks and 25% fewer bytes. After an outage or an address change
both recover within a tenth of a second.

### Streams

![Audio frames through a forwarded connection against the link's own delay](bench/charts/audio.svg)

Records through a forwarded connection (`-L`), as Oxbow sends a microphone
to the machine that transcribes it. mosh forwards nothing, so the
comparison is with the link's own one-way delay.

| Stream | Link | Arrives after, median / p95 | On the wire |
|---|---|---|---|
| speech codec, 240 bytes every 60 ms | LTE | 41 / 50 ms (the link: about 40) | 6.1 kB/s for 4.0 |
| speech codec | two bars | 247 / 716 ms (the link: about 225) | 6.1 kB/s for 4.0 |
| 24 kHz PCM as base64 JSON, 16 kB every 250 ms | clean, 80 ms RTT | 41 / 41 ms | 51 kB/s for 64 |
| PCM | LTE | 56 / 142 ms (down: 56 / 59) | 64 kB/s for 64 |
| PCM | two bars | does not keep up: 8.8 s late | 23 kB/s for 64 |

A stream the link can carry arrives at the link's own pace. PCM at 512
kbit/s over a 320 kbit/s link still cannot keep up in real time, but
delivery-rate pacing and channel budgeting keep wire traffic below the
link's capacity instead of flooding it (23 kB/s against 190 kB/s before,
cutting median lag from 19 s to 8.8 s).

## Caveats

* One machine, loopback plus a userspace proxy: the impairments are the
  proxy's, not a kernel qdisc's.
* The links are models, not traces of real ones, and the typing is evenly
  spaced keys, not a person's.
