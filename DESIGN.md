# rosh design notes: what was wrong with mosh, and what rosh does instead

rosh re-implements [mosh](https://github.com/mobile-shell/mosh)'s design in
Rust: a UDP State Synchronization Protocol (SSP) carrying screen states from
server to client and keystrokes from client to server, plus speculative
local echo. This document covers what we found in mosh's source (at
`decd9b7`, March 2026) and its issue tracker, what rosh changes and why, the
rosh wire protocol, and what is still missing.

rosh does **not** speak mosh's protocol. Interoperability would have frozen
the design decisions this rewrite exists to change (protobuf, OCB,
acks inside fragments).

## Architecture in one picture

```
 rosh (client)                                   rosh-server
 ─────────────                                   ───────────
 stdin ──► escape keys ──► UserStream ──SSP──►  UserStream ──► key translation ──► pty
                │                                                        │
                ▼                                                        ▼
        PredictionEngine                               vte parser ─► Framebuffer
                │                                                        │
 stdout ◄─ Display diff ◄─ overlays ◄─ Complete ◄─SSP── Complete (diff = escape bytes)
```

Both directions use the same `Transport<Local, Remote>`: each side sends
"diff from a state the receiver has (or is assumed to have) to my newest
state". Lost packets are never resent as they were; a newer diff replaces
them. The server→client diff is literally the escape-sequence stream that
turns the old screen into the new one (`Display::new_frame`), which the
client feeds to its own emulator.

## Findings and changes

Each item gives the mosh evidence (source location and/or issue) and the
rosh change. Issue numbers refer to `mobile-shell/mosh`.

### Robustness

| Problem in mosh | rosh |
|---|---|
| **Pty write deadlock on large pastes** (#1356). `mosh-server.cc:882` writes user input to the pty with a blocking `swrite`. If the application is blocked writing output that mosh is not reading (vim echoing a 10 KB paste), both sides wait forever. | Pty master is non-blocking; input waits in a queue that is drained on `POLLOUT` while output keeps being read (`server/mod.rs: write_pty`). Covered by the `large_paste_does_not_deadlock` test (240 KB into `cat`). |
| **Aborts on bad input.** `Framebuffer::resize` `assert(s_width > 0)` kills the server when a client reports a 0x0 window (#1386); `fatal_assert(close(fd) == 0)` kills the client on a harmless `EIO` (#1349); `FragmentAssembly::add_fragment` asserts on inconsistent fragments; protobuf parse failures are `fatal_assert`. | Every decoder returns `Result`; nothing that comes off the network or a pty can panic. Sizes are clamped (`sane_size`), 0x0 resizes are ignored. The parser and display are fuzzed (`tests/display_fuzz.rs`), and hostile CSI parameters are unit-tested. |
| **Final output lost on exit.** Output read in the same iteration that sees EOF can miss the last state. | The last screen state is set before the shutdown starts and travels with it (`session_exit_shuts_down` test). |
| **Hangs at connect** (#814, #1273). The Perl wrapper waits for ssh to exit; a server-side process holding the session open hangs the connection. | The client stops reading ssh's output once `ROSH CONNECT` arrives and reaps ssh in the background. |
| **Display corruption from the scroll heuristic** (#1400). `terminaldisplay.cc:166` guesses a scroll by matching row *contents*; identical (e.g. blank) rows match falsely and the bookkeeping goes wrong. | Rows carry a lineage id that moves with them, so scrolls are recognized by identity rather than content. Scrolling is done with DL/IL, and the model rows are moved exactly as the terminal moves them before every row is diffed, so a wrong guess can cost bytes but never corrupt the screen. The invariant "applying diff(A→B) to A gives B" is fuzzed over 1000 random sessions, including wide characters, combining marks, scroll regions and alternate screens. |
| **Client/server disagree on character widths** (#234, #1295). Widths come from each host's libc `wcwidth`, so different libc versions draw different screens. | Both ends use the same compiled-in Unicode tables (`unicode-width`). No locale dependency at all: rosh always speaks UTF-8, removing the "locale not found" failure class (#793, #1018). |
| **Combining characters stored differently on each end.** mosh's "fallback" flag makes the server's cell and the client's re-parsed cell differ. | A combining mark with no base is printed on a real no-break space, identical on both ends. |
| **Multi-character emoji drawn as several cells.** mosh puts only zero-width marks into a cell, so a flag (🇺🇸) is two letters, a family joined by ZWJs four emoji, ❤️ narrow, 👍🏽 two cells, and modern terminals that draw them as one character disagree with mosh about the cursor. | Grapheme clusters (UAX #29, `unicode-segmentation`) share a cell, as kitty, Ghostty and WezTerm draw them: the first character's width, made wide by a flag pair or VS16. A cluster that becomes wide in the last column moves to the next line, like a wide character, so a cell is never narrow with a wide cluster. The display moves the cursor between neighbours that would otherwise join. Plain text (CJK, Latin, most emoji) skips the Unicode tables via a range check proven exact by an exhaustive test. |
| **Wide characters split at the edge.** Insert/delete-character and resize can leave half a wide character in the last column, or a narrow character inside a wide one's placeholder. | Explicit wide-character overlap rules in the emulator and the display (found by the fuzzer). |

### Performance

Measured on the same machine (heavily loaded, so absolute numbers are noisy).
Workload: `seq 1 2000000` (15.8 MB of output) into a 160x50 session over
loopback, with each client driven through a real pty (see "Benchmarks"
below).

| | flood duration | server CPU | client CPU |
|---|---|---|---|
| mosh 1.4.0 (nixpkgs) | 2.1–2.3 s | 2.0–2.2 s | 0.07–0.09 s |
| rosh, scrollback on (default) | 1.15 s | 1.1 s | 0.02 s |
| rosh `--no-scrollback` | 0.85 s | 0.8 s | 0.01–0.02 s |

Emulator throughput alone (`cargo run --release --example emubench`): 38 MB/s
without scrollback, 22 MB/s with it.

Where the time went in mosh and what rosh does instead:

* **Cells are big and rows are copied often.** mosh's `Cell` holds a
  `std::string` and a `shared_ptr` (~64 bytes); every scrolled line allocates
  a new row and frees one. rosh's `Cell` is 24 bytes: grapheme clusters and
  hyperlinks, which are rare, live in a side box. Rows are `Rc`
  copy-on-write (no atomics: everything is single-threaded), and rows that
  scroll off are recycled in place instead of freed and reallocated.
* **Keystrokes are stored one heap object per byte.** `UserStream` keeps a
  `std::deque<UserEvent>` of polymorphic actions (`user.h:74`), copied for
  each of up to 32 sent states and walked element by element (with
  assertions) to diff and subtract. A 1 MB paste costs O(bytes × states).
  rosh stores input as an append-only log of reference-counted chunks with
  absolute indices: clones are cheap, diffs are O(new chunks), equality is
  one integer comparison.
* **State equality is a full screen compare, many times per loop.**
  `TransportSender::calculate_timers` compares the current terminal with
  sent states on every loop iteration (`transportsender-impl.h:89`), which
  for a `Complete` means comparing framebuffers. rosh keeps a generation
  counter per state and only falls back to a deep (pointer-first)
  comparison when generations differ.
* **One packet per wakeup.** The client reads one datagram per `select`
  (`stmclient.cc:481`). rosh drains every socket each wakeup.
* **Server reads in 16 KB slices.** Each slice triggers a full state copy
  and timer pass. rosh reads up to 256 KB per wakeup and publishes the state
  once.

### Protocol and design

| mosh | rosh |
|---|---|
| **Fragments restart on every retransmission.** The instruction id changes whenever any instruction field changes (`transportfragment.cc:162`), and the instruction contains random chaff (`transportsender-impl.h:316`) and the current ack number. So every retransmission has a new id, the receiver throws away the fragments it already has, and a large frame on a lossy or slow link must arrive in one lossless burst. This is one cause of multi-second or indefinite redraw stalls (#832). The assembler also tracks a single id and resets when another arrives. | Acks travel in each packet header, not in the fragmented instruction (and there is no chaff), so a retransmitted diff keeps its id and fragments from different transmissions combine. The receiver reports which fragments it holds and only the missing ones are resent. The assembler keeps several partial instructions. A multi-fragment diff that times out is resent verbatim rather than replaced by a new diff to an even newer state, so a large redraw always makes progress even while the screen keeps changing. The simulator tests a 200x60 redraw under 15% loss and a 160x50 redraw over a 50 kB/s link with a 20-packet queue while a clock updates every second. |
| **Protobuf** for three tiny messages: a large C++ dependency with ABI breakage (#1278, #1306) and packaging pain (#1006). | LEB128 varints and length-prefixed bytes (`wire.rs`, ~150 lines), bounds-checked. |
| **Hand-written AES-OCB** (`ocb_internal.cc`, 1459 lines, with SIMD paths that break on some platforms, #1321) or whichever OpenSSL/Nettle/Apple backend is present. 128-bit key. | ChaCha20-Poly1305 from RustCrypto: constant-time on every CPU, audited, pure Rust. 256-bit key. The nonce is the 64-bit direction+sequence header, so reflected packets cannot authenticate. |
| **Key passed in the environment** (`MOSH_KEY`, `mosh-client.cc:167`), visible via `/proc` or old-style `ps` (#156). | The client is one binary that runs ssh itself; the key never leaves the process. A separate `--connect` mode reads `$ROSH_KEY` for manual use. |
| **Perl wrapper** (`scripts/mosh.pl`, 538 lines) that runs ssh with itself as a fake `ProxyCommand` to learn the address. | `ssh -G` resolves the host exactly as ssh would (aliases, `HostName`, `Match`), with the server-reported `SSH_CONNECTION` address as a fallback (`--remote-ip remote`). Any ssh options, `ProxyJump` and `ProxyCommand` work for the ssh step (#285, #970). |
| **Clock read from a global, sockets owned deep inside `Connection`.** The protocol cannot be tested without real networks and real time. | Sans-IO transport: time is a parameter and datagrams go to an outbox. `tests/transport_sim.rs` runs full sessions over a simulated network with loss, delay, bandwidth limits and roaming, in milliseconds of real time. |
| **No alternate screen** in the server emulator (#843, #2). After `vim` exits, its screen stays instead of the shell's. | 47/1047/1048/1049 implemented; the primary screen and cursor are restored. |
| **No scrollback** (#122, the most-upvoted open issue): mosh syncs only the visible screen and shows it in the local alternate screen. | Rows that scroll off the top of the server's primary screen become part of the synchronized state (bounded: `--scrollback N` lines, at most 64 KB per update; gaps are shown as `[rosh: N lines not shown]`). The client writes them into the local terminal's own scrollback: draw on the top row, scroll it off with a line feed at the bottom, then repaint. The client no longer uses the alternate screen, so the session's output also stays visible after exit, as with ssh. `--no-scrollback` restores mosh behavior. |
| **Resize drops the bottom of the screen** when the window gets shorter, which usually removes the shell prompt. | Rows are dropped from the top as far as needed to keep the cursor's line visible (as xterm and VTE do), and go to scrollback. |
| **MTU**: 1280-byte IP packets with fallback to 500 only after `EMSGSIZE`, which never arrives over IPsec and some VPNs (#299). | 1200-byte datagrams by default (fits a 1280-byte IPv6 minimum MTU with room for tunnel overhead) and `--datagram-size` / `ROSH_DATAGRAM_SIZE` to go lower. |
| **Cursor style** (DECSCUSR) ignored (#352). DEC special graphics, REP, faint, strikethrough missing. Backspace sent as ^H not predicted (#655). `MOSH_ESCAPE_KEY` needs a literal control character (#619). | All supported. `ROSH_ESCAPE_KEY` accepts `^X` notation or `none`. |
| **OSC 52** strings are silently truncated at 16 KB (`terminaldispatcher.cc:243`), so a larger copy arrives as corrupt base64. | OSC strings up to 64 KB; a payload that hits the limit is dropped instead of truncated. Clipboard *queries* are never forwarded (a remote program must not read the local clipboard). |

### Kept from mosh on purpose

* SSP itself: the timers (20–250 ms frame interval from SRTT, 100 ms delayed
  ack, 3 s heartbeat), the "assumed receiver state" heuristic, the
  prophylactic resend from the acknowledged state, and the shutdown
  handshake.
* Prediction: the epoch/confirmation scheme, adaptive display (shown when
  SRTT exceeds 30 ms or a prediction is slow) and underlining of
  unconfirmed predictions on slow links.
* Server-side translation of cursor keys between application and normal
  mode, so that keys are interpreted in the mode in effect when they reach
  the application.
* Client port hopping after 10 s without a round trip (new NAT bindings),
  and server roaming to the source address of any authenticated, in-order
  packet.
* The server starts the shell only once the first client packet arrives, at
  the client's window size.

## Forwarding over SSP (`-L`, `-R`, `-A`)

Port and agent forwarding need reliable byte streams. Rather than adding a
second transport (QUIC, TCP), rosh carries them in SSP itself: both
synchronized objects already contain an append-only, acknowledged, ordered
log (the client's input stream; a channel log in the server's `Complete`).
Channel events (`Open`, `Data`, `Eof`, `Close`, `Window`, `Listen`,
`Agent`) are appended to those logs, so they inherit encryption, ordering,
retransmission, roaming and sleep tolerance. Acknowledged events are
trimmed from both the sender's states and the live object.

Flow control is a per-channel credit window (1 MiB): a side reads from its
local socket only while fewer than that many bytes are unconsumed by the
peer's socket (`Window` events report bytes written). Memory is bounded on
both ends and backpressure is end to end. Half-close is propagated
(`Eof` → `shutdown(SHUT_WR)`).

One large diff (more than one fragment) is in flight at a time: another
waits until it is acknowledged; it is resent verbatim after a timeout
while its base is acknowledged, and otherwise recomputed from the
acknowledged state. Small diffs do not wait: they go out behind it, built
on it, and the receiver keeps them until the large one is whole (a lost
fragment of it is reported and sent again; nothing starts over). When
they did wait, a stream fell into a trap after any stall: what had piled
up took several datagrams, what piled up while that was acknowledged
took several again, and the stream went on in one batch per round trip
for good.

Measured through `-L` to a TCP echo server, 16 MB each way at once: about
59 MB/s on loopback and 13 MB/s with 50 ms RTT
(`tests/client_pty.rs: forwarding_throughput`). This is adequate for
agents, web UIs, databases and modest file copies; it is not a bulk
transfer protocol (no congestion control; a timed-out window is resent
whole).

## Wire protocol (version 3)

Datagram:

```
u32 header (big endian): bit 31 = direction (1 = to client),
                         bits 0-30 = low 31 bits of the sequence number
ChaCha20-Poly1305(key, nonce = 0x00000000 || u64 (direction << 63 | seq)) over:
    u16 timestamp       (ms, mod 65536; 0xffff = none)
    u16 timestamp_reply (peer's timestamp + hold time; 0xffff = none)
    varint (ack << 1 | has_report)
                        ack: newest remote state received, + 1 (0 = shutdown)
    [report]            if has_report: varint instruction_id, varint n,
                        ceil(n/8) bytes bitmap of the fragments held
    varint (index << 4 | has_loss << 3 | no_base << 2 | repairs << 1 | single)
    [varint instruction_id,   absent when single (a one-fragment instruction)
     varint fragment count]
    [u16 sequence, u8 count]  if has_loss: datagrams that never arrived
    fragment data       (to the end of the datagram)
16-byte tag
```

The receiver reconstructs the full sequence number from the 31 low bits
nearest the one it expects (as QUIC does); a wrong guess changes the nonce
and fails authentication, so it cannot be exploited. 24 bytes of fixed
overhead per datagram (mosh: 8-byte header, 16-byte tag, 4 bytes of
timestamps, protobuf framing and 0-16 bytes of chaff; rosh dropped the
chaff, whose padding hides little at terminal packet sizes).

Datagrams are sent ECN-capable (ECT(0)). A Congestion Experienced mark
makes the receiver echo that datagram's timestamp 500 ms early, so the
sender sees a longer round trip and slows its frame rate (as mosh does).

Large instructions are sent as several fragments, each saying how many
there are. The receiver reports which fragments of an incomplete
instruction it holds (the `report` above) and the sender resends only the
missing ones. It reports once the last packet of the send has arrived;
or, if the end of the burst was lost, once nothing has arrived for
several fragment times (and at least half a round trip), provided no more
than 16 fragments are still to come: a stall in the link would otherwise
have the rest of a long update sent twice. It reports again, up to three
times, if nothing arrives within a round trip and a half: the report, or
what it asked for, was lost. Behind all this is the sender's own timeout,
which first resends just the last fragment as a probe, then everything;
it has to allow for an ack the receiver holds back, so it is slow. A
completed multi-fragment instruction is acknowledged after 5 ms (not the
usual 100), since the sender holds other large diffs back until then.

An instruction is a diff from a state the receiver is taken to hold, and
a state just sent is assumed delivered for a while. Two rules keep a lost
datagram from costing more than itself. A large instruction builds on the
acknowledged state only, never on an assumed one (if that one was lost,
every fragment would be for nothing). And a receiver that gets an
instruction whose base it does not hold says so in its next datagram,
sent at once (`no_base`): the sender starts over from the acknowledged
state, three trips across the link after the loss, where a
retransmission timeout used to pass first.

### Lossy links

On a link that loses datagrams at random, an instruction of several
fragments rarely arrives whole (six fragments at 10% loss: about half the
time), and each gap costs a round trip to report and fill; a keystroke or
its echo lost stalls typing until something times out. While such a link
lasts, rosh spends a few more bytes:

* An instruction of 2 to 16 fragments is followed by **repair packets**
  (`repairs` is set on every packet of such a send; a repair packet has
  an index from the fragment count up, and its data starts with a varint,
  the length of the last fragment). The fragments form groups of at most
  six, fragment `i` in group `i mod groups`; each group has the XOR of
  its fragments, which restores any one of them, and a group of more than
  three also their sum over GF(2^8) with the `k`th fragment times `2^k`
  (as RAID 6), which with the XOR restores any two. Six fragments and two
  repair packets arrive whole 96% of the time at 10% loss, for a third
  more bytes, and nothing changes when nothing is lost: the instruction
  is complete when its fragments are.
* Fragments sent again in answer to a report go out twice.
* An instruction of at most 200 bytes that carries input or answers it
  (a keystroke, its echo), and an ack, go out twice. A frame of a screen
  that keeps changing does not: the next frame makes a lost one good.

The link is known to be lossy for 30 s after a sign of random loss, of
which there are two. The receiver tells the sender which datagrams never
came (`has_loss`: the low 16 bits of the first one's sequence number and
how many, in the next two datagrams it sends), and the sender knows what
they were: one sent on its own, or from the middle of a burst with a
later datagram of the burst arrived, is random loss; the end of a burst
is what a full queue drops, and datagrams sent at different times are an
outage. And a fragment report that shows a gap between fragments that
arrived is the same sign. Nothing extra is sent while the path signals
congestion (a CE mark received in the last 10 s, or a round trip of 500
ms or more, which is what the peer's CE marks make it).

### Frame pacing

A frame goes at most once per half round trip (20 to 250 ms), so that a
busy screen sends no more frames than are of use. A frame that carries
input, and the first frame that answers input, wait only the minimum (20
ms) after the frame before: on an 80 ms link an echo otherwise waited up
to 40 ms behind whatever frame happened to go just before the keystroke
arrived. Nor does the data of a forwarded connection wait: every piece of
a stream is wanted, as soon as it can be had.

Reassembled instruction: `u8 (version << 4 | flags)`, `varint old_num`,
`varint (new_num - old_num)` unless flag 2 is set (it is 1), `varint
(old_num - throwaway_num)` unless flag 4 is set (it is 0), then the diff:
raw DEFLATE (level 6) if flag 1 is set, which it is when that shrinks a
diff of 64 bytes or more. State number `u64::MAX` is the shutdown request.

Client → server diff: a sequence of `0, bytes keystrokes`,
`1, varint width, varint height`, `2, channel event`,
`3, varint heartbeat ms` and `4, u8 index, bytes value` (a color the
client's terminal reported) entries.

Server → client diff: `2, varint echo_ack`, `3, varint skipped, varint n`
and scrollback lines (below; they follow the client's last one, after
`skipped` that it never gets), `4, varint first, varint n, n × channel
event`, `1, varint width, varint height`, `0, bytes escape-sequences`.

Scrollback lines (with SGR attributes) are given as items until `n` lines
are reached: `varint (count << 1 | 1), varint row` for `count` lines that
read the same as rows `row`.. of the screen the diff starts from, or
`varint (length << 1)` and the text of one line. A line that scrolls off
the screen was nearly always on the screen the client already holds, so
in ordinary scrolling the scrollback costs a few bytes per update and no
line is sent twice. (Under a flood, where thousands of lines pass between
two updates, the lines kept for the scrollback were never on a screen the
client saw, and go as text.)

The version is 3. The two ends must speak the same one: a client that
hears another says so and exits.

Startup: `rosh-server new` prints `ROSH CONNECT <port> <base64 key> [ip]`
on stdout and detaches (new session, stdio closed).

## Tests

* Unit tests in every module (codec, crypto tampering, fragment loss and
  reordering, emulator behavior including hostile parameters, display
  round-trips, prediction confirm and withdraw, scrollback dedup).
* `display_fuzz`: random terminal output on random sizes; each step checks
  that the incremental diff and a full repaint both reproduce the server's
  screen, for wire and local-terminal display settings.
* `transport_sim`: sans-IO sessions over a simulated lossy, delaying,
  rate-limited network: reliable ordered typing at 30% loss, large redraws,
  roaming, shutdown.
* `net_fuzz`: deterministic network fuzzing. Each seed draws hostile links
  (jitter and reordering, random and bursty loss, duplication, corruption,
  rate limits, outages, ECN marks) and a random workload (typing, terminal
  output, resizes, roaming), then checks that keystrokes arrive exactly
  once and in order, the screen converges once the network heals, corrupt
  datagrams are rejected and the server follows the client.
  `ROSH_FUZZ_SEED=n` replays one seed, `ROSH_FUZZ_SEEDS=n` runs more.
* `server_e2e`: the real `rosh-server` binary (daemonizing, pty, UDP) with a
  library client: shell round-trip, large paste, 0x0 resize, final output
  on exit.
* `client_pty`: the real `rosh` client in a pty against a real server; its
  output is replayed into an emulator that records scrollback, to check
  that `seq 1 100` lands in the local scrollback exactly once and in order.

All of these run in `nix build` (inside the Nix sandbox).

## Benchmarks

[BENCHMARKS.md](BENCHMARKS.md) compares rosh with mosh 1.4 on the wire
and in CPU (`bench/compare.py`). `cargo run --release --example emubench`
measures emulator and diff throughput. The mosh comparison above came from running both servers with
`sh -c 'sleep 1; seq 1 2000000; echo END-MARK'` and each client in a 160x50
pty, measuring time until `END-MARK` is drawn and the server's CPU time from
`/proc/<pid>/stat` (1 s of sleep subtracted from the duration).

## Sessions, pipes and the rest

* **Reattach** (#394, #12). Every server listens on a control socket in a
  user-only directory (`$XDG_RUNTIME_DIR/rosh-UID/PID.sock`, falling back to
  the temporary directory). `rosh --attach host` runs `rosh-server attach`
  over ssh, so taking over a session needs a full ssh login. The server then
  hands out a new key and restarts the protocol state from a blank screen:
  the new client gets a full redraw at its own size plus recent scrollback,
  and the old client can no longer authenticate. `rosh-server list` shows
  sessions; with several, the only one whose client has gone quiet is
  chosen, or `--attach-pid`.
* **Pipe mode.** `rosh --pipe host -- command` runs a command with no
  terminal: stdin/stdout through an exec channel, stderr on a second
  channel, exit code passed through. The server is started with `--no-pty`.
  Like the terminal, the stream pauses through sleep and roaming instead of
  breaking. This is meant for long-lived control connections (such as
  rmux-deck's host links) that today run over ssh and need reconnect logic.
* **ssh configuration.** `ForwardAgent`, `LocalForward` and
  `RemoteForward` from `ssh -G` are applied by rosh (unix-socket and
  dynamic forwards are reported as unsupported); the bootstrap ssh runs with
  `ClearAllForwardings`, so its own short-lived forwards never clash. The
  session no longer inherits the bootstrap's (soon dead) `SSH_AUTH_SOCK`.
* **Idle keepalive back-off** (#449). After a minute without keystrokes and
  with no forwarded connections, the client asks the server for 10 s
  heartbeats (`--idle-keepalive`) and uses them itself; the "last contact"
  banner and port hopping scale their thresholds with the interval.
  Measured in the simulator: about 20 packets a minute each way normally,
  at most 6 while idle.
* **IPv4/IPv6 roaming** (#855). The client keeps every resolved server
  address (both families) and moves to the next one, with a fresh socket of
  the right family, whenever it hops ports after 10 s without a round trip.
* **Color queries** (#1145). At startup the client asks the local terminal
  for its foreground, background and cursor colors (OSC 10/11/12), filters
  the replies out of the keyboard input and reports them to the server,
  whose emulator answers applications' queries with them (same terminator
  as the query). Unknown colors are not answered, as before.
* **Reflow.** When the width changes, soft-wrapped lines of the primary
  screen are rewrapped (wide characters kept whole) and the cursor stays on
  the same character; lines that no longer fit go to the scrollback, blank
  rows below the cursor first. mosh truncates rows instead. Resizes are part
  of the display fuzzer.
* **Connection info** (#565). `Ctrl-^ i` shows server address, RTT, RTO,
  time since last contact, heartbeat interval and forwarded connections.

## Not done yet

* **X11 forwarding** (#41) and file transfer on top of the channel
  mechanism.
* **Many sessions on one UDP port** (#295).
* **Congestion control and pacing.** Like mosh, rosh adapts the frame rate
  to SRTT and backs off on ECN marks, but has no bandwidth estimate: a
  large redraw still bursts all its fragments. On the benchmark's slow,
  shallow-buffered link this costs nothing measurable (selective resend
  repairs the tail drops), so pacing waits for a link where it does.
* utmp/syslog records.
* Telling a displaced client that its session was taken over (it shows
  "last contact" until quit with `Ctrl-^ .`).
