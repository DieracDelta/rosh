//! Deterministic network fuzzing: the whole protocol (client and server
//! transports, terminal emulation, user stream) over simulated links with
//! seeded impairments, under a random workload, checking invariants.
//!
//! The transport is sans-IO, so a run is a pure function of its seed:
//! a failure prints the seed and the link it drew, and
//! `ROSH_FUZZ_SEED=<seed> cargo test --test net_fuzz` replays exactly it.
//! `ROSH_FUZZ_SEEDS=<n>` runs more seeds (default 48).
//!
//! Links: base delay plus jitter (so reordering), random and bursty
//! (Gilbert-Elliott) loss, duplication, corruption, a rate limit with a
//! tail-drop queue, outages, and ECN congestion marks. Workload: typing,
//! random terminal output (escape sequences, scrolling, wide characters,
//! the alternate screen), window resizes and client roaming.
//!
//! Invariants:
//! - every keystroke reaches the application exactly once, in order;
//! - once the network heals, the client's screen converges to the server's;
//! - a corrupted datagram is always rejected, never applied;
//! - the server follows the client to its latest address;
//! - nothing panics.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::net::SocketAddr;

use rosh::crypto::Key;
use rosh::network::connection::Connection;
use rosh::network::transport::Transport;
use rosh::terminal::Complete;
use rosh::user::{UserEvent, UserStream};

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        // splitmix64 so that nearby seeds diverge immediately.
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        Self((z ^ (z >> 31)) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() % 1_000_000) as f64 / 1_000_000.0 < p
    }
    fn unit(&mut self) -> f64 {
        (self.next() % 1_000_000) as f64 / 1_000_000.0
    }
}

#[derive(Debug, Clone)]
struct LinkParams {
    delay: u64,
    jitter: u64,
    loss: f64,
    /// Gilbert-Elliott: chance per packet of entering / leaving the bad
    /// state, and the loss rate while in it.
    burst_enter: f64,
    burst_leave: f64,
    burst_loss: f64,
    dup: f64,
    corrupt: f64,
    ce: f64,
    /// Bytes per millisecond, 0 = unlimited.
    rate: usize,
    queue: usize,
}

impl LinkParams {
    fn draw(rng: &mut Rng) -> Self {
        let rate = if rng.chance(0.3) {
            20 + rng.below(200) as usize
        } else {
            0
        };
        Self {
            delay: rng.below(150),
            jitter: if rng.chance(0.5) { rng.below(60) } else { 0 },
            loss: rng.unit() * 0.35,
            burst_enter: if rng.chance(0.4) {
                rng.unit() * 0.02
            } else {
                0.0
            },
            burst_leave: 0.05 + rng.unit() * 0.3,
            burst_loss: 0.5 + rng.unit() * 0.5,
            dup: if rng.chance(0.3) {
                rng.unit() * 0.1
            } else {
                0.0
            },
            corrupt: if rng.chance(0.3) {
                rng.unit() * 0.05
            } else {
                0.0
            },
            ce: if rng.chance(0.3) {
                rng.unit() * 0.2
            } else {
                0.0
            },
            rate,
            queue: 4 + rng.below(60) as usize,
        }
    }
}

struct Packet {
    data: Vec<u8>,
    corrupted: bool,
    ce: bool,
}

struct Link {
    p: LinkParams,
    /// (arrival time, sequence) -> packet; a heap so jitter reorders.
    queue: BinaryHeap<Reverse<(u64, u64)>>,
    packets: std::collections::HashMap<u64, Packet>,
    seq: u64,
    busy_until: u64,
    bad: bool,
    down: bool,
    healed: bool,
}

impl Link {
    fn new(p: LinkParams) -> Self {
        Self {
            p,
            queue: BinaryHeap::new(),
            packets: std::collections::HashMap::new(),
            seq: 0,
            busy_until: 0,
            bad: false,
            down: false,
            healed: false,
        }
    }

    fn send(&mut self, now: u64, data: Vec<u8>, rng: &mut Rng) {
        if self.down {
            return;
        }
        if !self.healed {
            if self.bad {
                if rng.chance(self.p.burst_leave) {
                    self.bad = false;
                }
            } else if rng.chance(self.p.burst_enter) {
                self.bad = true;
            }
            let loss = if self.bad {
                self.p.burst_loss
            } else {
                self.p.loss
            };
            if rng.chance(loss) {
                return;
            }
        }
        let copies = if !self.healed && rng.chance(self.p.dup) {
            2
        } else {
            1
        };
        for _ in 0..copies {
            let mut at = now + self.p.delay;
            if !self.healed && self.p.jitter > 0 {
                at += rng.below(self.p.jitter + 1);
            }
            if let Some(ms) = data.len().checked_div(self.p.rate) {
                if self.queue.len() >= self.p.queue {
                    return; // tail drop
                }
                let start = self.busy_until.max(now);
                self.busy_until = start + ms as u64 + 1;
                at = at.max(self.busy_until + self.p.delay);
            }
            let mut d = data.clone();
            let corrupted = !self.healed && rng.chance(self.p.corrupt);
            if corrupted {
                let i = rng.below(d.len() as u64) as usize;
                d[i] ^= 1 << rng.below(8);
            }
            let ce = !self.healed && rng.chance(self.p.ce);
            self.seq += 1;
            self.queue.push(Reverse((at, self.seq)));
            self.packets.insert(
                self.seq,
                Packet {
                    data: d,
                    corrupted,
                    ce,
                },
            );
        }
    }

    fn due(&mut self, now: u64) -> Vec<Packet> {
        let mut out = Vec::new();
        while let Some(Reverse((at, seq))) = self.queue.peek().copied() {
            if at > now {
                break;
            }
            self.queue.pop();
            if let Some(p) = self.packets.remove(&seq) {
                out.push(p);
            }
        }
        out
    }

    fn heal(&mut self) {
        self.healed = true;
        self.down = false;
        self.bad = false;
    }
}

struct Sim {
    client: Transport<UserStream, Complete>,
    server: Transport<Complete, UserStream>,
    terminal: Complete,
    up: Link,
    down: Link,
    rng: Rng,
    now: u64,
    typed: Vec<u8>,
    received_input: Vec<u8>,
    client_addr: SocketAddr,
    server_addr: SocketAddr,
    outage_until: u64,
    log: Vec<String>,
}

impl Sim {
    fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let (w, h) = (20 + rng.below(140) as usize, 5 + rng.below(50) as usize);
        let up = LinkParams::draw(&mut rng);
        let down = LinkParams::draw(&mut rng);
        let key = Key::generate().expect("rng");
        let server_addr: SocketAddr = "10.0.0.1:60001".parse().expect("addr");
        let client_addr: SocketAddr = "10.0.0.2:5555".parse().expect("addr");
        let terminal = Complete::new(w, h);
        let mut client = Transport::new(
            Connection::new_client(&key, server_addr),
            UserStream::new(),
            Complete::new(w, h),
            0,
        );
        client.set_send_delay(1);
        client.current_state_mut().push_resize(w as u16, h as u16);
        let server = Transport::new(
            Connection::new_server(&key),
            terminal.clone(),
            UserStream::new(),
            0,
        );
        let log = vec![format!("size {w}x{h}\nup {up:?}\ndown {down:?}")];
        Self {
            client,
            server,
            terminal,
            up: Link::new(up),
            down: Link::new(down),
            rng,
            now: 0,
            typed: Vec::new(),
            received_input: Vec::new(),
            client_addr,
            server_addr,
            outage_until: 0,
            log,
        }
    }

    fn step(&mut self) {
        self.now += 1;
        let now = self.now;
        for p in self.up.due(now) {
            let r = self.server.recv_ecn(&p.data, self.client_addr, now, p.ce);
            if p.corrupted {
                assert!(r.is_err(), "server accepted a corrupted datagram");
                continue;
            }
            if r.is_ok_and(|o| o.new_state) {
                let diff = self.server.take_remote_diff();
                let mut had_input = false;
                for ev in UserStream::parse_diff(&diff).expect("parse") {
                    match ev {
                        UserEvent::Bytes(b) => {
                            had_input = true;
                            self.received_input.extend_from_slice(&b);
                            let echo = self.terminal.act_user(&b);
                            self.terminal.act_host(&echo);
                        }
                        UserEvent::Resize { width, height, .. } => {
                            had_input = true;
                            self.terminal.resize(width.into(), height.into());
                        }
                        UserEvent::Keepalive(ms) => self.server.set_ack_interval(ms.into()),
                        UserEvent::Channel(_)
                        | UserEvent::Color { .. }
                        | UserEvent::Capabilities(_) => {}
                    }
                }
                if had_input {
                    let n = self.server.remote_state_num();
                    self.terminal.register_input_frame(n, now);
                }
                self.server.set_current_state(self.terminal.clone());
            }
        }
        for p in self.down.due(now) {
            let r = self.client.recv_ecn(&p.data, self.server_addr, now, p.ce);
            if p.corrupted {
                assert!(r.is_err(), "client accepted a corrupted datagram");
            }
        }
        if self.terminal.set_echo_ack(now) {
            self.server.set_current_state(self.terminal.clone());
        }
        for d in self.client.tick(now) {
            self.up.send(now, d, &mut self.rng);
        }
        for d in self.server.tick(now) {
            self.down.send(now, d, &mut self.rng);
        }
        if self.outage_until != 0 && now >= self.outage_until {
            self.outage_until = 0;
            self.up.down = false;
            self.down.down = false;
        }
    }

    fn random_output(&mut self) -> Vec<u8> {
        let (w, h) = {
            let fb = self.terminal.fb();
            (fb.width(), fb.height())
        };
        let mut out = Vec::new();
        for _ in 0..1 + self.rng.below(12) {
            match self.rng.below(16) {
                0..=4 => {
                    for _ in 0..self.rng.below(80) {
                        out.push(b' ' + self.rng.below(95) as u8);
                    }
                }
                5 => out.extend_from_slice(b"\r\n"),
                6 => out.extend_from_slice(
                    format!(
                        "\x1b[{};{}H",
                        1 + self.rng.below(h as u64 + 2),
                        1 + self.rng.below(w as u64 + 2)
                    )
                    .as_bytes(),
                ),
                7 => out.extend_from_slice(
                    format!(
                        "\x1b[{}m",
                        [0, 1, 4, 7, 31, 42, 38, 48][self.rng.below(8) as usize]
                    )
                    .as_bytes(),
                ),
                8 => out.extend_from_slice(
                    [&b"\x1b[K"[..], b"\x1b[2J", b"\x1b[J", b"\x1b[1K"][self.rng.below(4) as usize],
                ),
                9 => out.extend_from_slice(
                    format!(
                        "\x1b[{}{}",
                        1 + self.rng.below(4),
                        ["L", "M", "P", "@", "S", "T", "X"][self.rng.below(7) as usize]
                    )
                    .as_bytes(),
                ),
                10 => out.extend_from_slice(
                    format!(
                        "\x1b[{};{}r",
                        1 + self.rng.below(h as u64),
                        1 + self.rng.below(h as u64 + 1)
                    )
                    .as_bytes(),
                ),
                11 => out.extend_from_slice("漢字ｶﾅé\u{301}🙂\t".as_bytes()),
                12 => out.extend_from_slice(
                    [&b"\x1b[?1049h"[..], b"\x1b[?1049l"][self.rng.below(2) as usize],
                ),
                13 => {
                    // A burst of scrolling.
                    for i in 0..self.rng.below(3 * h as u64) {
                        out.extend_from_slice(format!("line {i}\r\n").as_bytes());
                    }
                }
                14 => out.extend_from_slice(b"\x1b7\x1b[5;5Hsaved\x1b8"),
                _ => out.extend_from_slice(b"\x1b[r\x1b[0m"),
            }
        }
        out
    }

    /// The random workload, for `ms` of simulated time.
    fn workload(&mut self, ms: u64) {
        for _ in 0..ms {
            let r = self.rng.next() % 100_000;
            if r < 1500 {
                let b = b'a' + self.rng.below(26) as u8;
                self.typed.push(b);
                self.client.current_state_mut().push_bytes(&[b]);
            } else if r < 1900 {
                let out = self.random_output();
                self.terminal.act_host(&out);
                self.server.set_current_state(self.terminal.clone());
            } else if r < 1910 {
                let (w, h) = (
                    10 + self.rng.below(150) as u16,
                    3 + self.rng.below(60) as u16,
                );
                self.log.push(format!("{}: resize {w}x{h}", self.now));
                self.client.current_state_mut().push_resize(w, h);
            } else if r < 1913 {
                self.client_addr = SocketAddr::from((
                    [192, 168, 1, self.rng.below(250) as u8],
                    1024 + self.rng.below(60_000) as u16,
                ));
                self.log
                    .push(format!("{}: roam to {}", self.now, self.client_addr));
            } else if r < 1915 && self.outage_until == 0 {
                self.outage_until = self.now + 500 + self.rng.below(8000);
                self.log
                    .push(format!("{}: outage until {}", self.now, self.outage_until));
                self.up.down = true;
                self.down.down = true;
            }
            self.step();
        }
    }

    fn converged(&self) -> bool {
        self.received_input == self.typed
            && self.client.latest_remote().state.fb().text() == self.terminal.fb().text()
    }
}

fn run(seed: u64) {
    let mut sim = Sim::new(seed);
    let context = |sim: &Sim| format!("seed {seed}\n{}", sim.log.join("\n"));
    sim.workload(20_000);
    // The network heals (no more loss, reordering, outages); everything
    // must then get through.
    sim.up.heal();
    sim.down.heal();
    sim.outage_until = 0;
    let start = sim.now;
    while !sim.converged() && sim.now - start < 120_000 {
        sim.step();
    }
    // A client that roamed at the very end, with nothing left to send,
    // is found again at its next heartbeat.
    let settled = sim.now;
    while sim.server.connection().remote_addr() != Some(sim.client_addr)
        && sim.now - settled < 4_000
    {
        sim.step();
    }
    assert_eq!(
        String::from_utf8_lossy(&sim.received_input),
        String::from_utf8_lossy(&sim.typed),
        "keystrokes lost, duplicated or reordered\n{}",
        context(&sim)
    );
    assert_eq!(
        sim.client.latest_remote().state.fb().text(),
        sim.terminal.fb().text(),
        "client screen did not converge\n{}",
        context(&sim)
    );
    assert_eq!(
        sim.server.connection().remote_addr(),
        Some(sim.client_addr),
        "server lost track of the client\n{}",
        context(&sim)
    );
}

#[test]
fn protocol_survives_hostile_networks() {
    if let Some(seed) = std::env::var("ROSH_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        run(seed);
        return;
    }
    let n: u64 = std::env::var("ROSH_FUZZ_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(48);
    for seed in 0..n {
        run(seed);
    }
}
