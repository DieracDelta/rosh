//! End-to-end protocol tests over a simulated lossy, delaying network with
//! a fake clock. Possible because the transport is sans-IO.

use std::collections::VecDeque;
use std::net::SocketAddr;

use rosh::crypto::Key;
use rosh::network::connection::Connection;
use rosh::network::transport::{SyncState, Transport};
use rosh::terminal::Complete;
use rosh::user::{UserEvent, UserStream};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() % 1_000_000) as f64 / 1_000_000.0 < p
    }
}

struct Link {
    queue: VecDeque<(u64, Vec<u8>)>,
    delay: u64,
    loss: f64,
    /// Bytes per millisecond (0 = unlimited); models a slow link whose
    /// queue drops packets when full.
    rate: usize,
    queue_limit: usize,
    busy_until: u64,
}

impl Link {
    fn new(delay: u64, loss: f64) -> Self {
        Self {
            queue: VecDeque::new(),
            delay,
            loss,
            rate: 0,
            queue_limit: usize::MAX,
            busy_until: 0,
        }
    }

    fn send(&mut self, now: u64, d: Vec<u8>, rng: &mut Rng) {
        if rng.chance(self.loss) {
            return;
        }
        let mut at = now + self.delay;
        if let Some(ms) = d.len().checked_div(self.rate) {
            if self.queue.len() >= self.queue_limit {
                return; // tail drop
            }
            let start = self.busy_until.max(now);
            self.busy_until = start + ms as u64 + 1;
            at = self.busy_until + self.delay;
        }
        self.queue.push_back((at, d));
    }

    fn due(&mut self, now: u64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while self.queue.front().is_some_and(|(t, _)| *t <= now) {
            if let Some((_, d)) = self.queue.pop_front() {
                out.push(d);
            }
        }
        out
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
    received_input: Vec<u8>,
    client_addr: SocketAddr,
    server_addr: SocketAddr,
    up_count: usize,
    down_count: usize,
    down_bytes: usize,
}

impl Sim {
    fn new(w: usize, h: usize, delay: u64, loss: f64, seed: u64) -> Self {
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
        Self {
            client,
            server,
            terminal,
            up: Link::new(delay, loss),
            down: Link::new(delay, loss),
            rng: Rng(seed),
            now: 0,
            received_input: Vec::new(),
            client_addr,
            server_addr,
            up_count: 0,
            down_count: 0,
            down_bytes: 0,
        }
    }

    fn step(&mut self) {
        self.now += 1;
        let now = self.now;
        for d in self.up.due(now) {
            if self
                .server
                .recv(&d, self.client_addr, now)
                .is_ok_and(|o| o.new_state)
            {
                let diff = self.server.take_remote_diff();
                let mut had_input = false;
                for ev in UserStream::parse_diff(&diff).expect("parse") {
                    match ev {
                        UserEvent::Bytes(b) => {
                            had_input = true;
                            self.received_input.extend_from_slice(&b);
                            // The "application" echoes input.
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
                // Like the real server: only input frames get echo acks,
                // and the frame that answers input does not wait.
                if had_input {
                    let n = self.server.remote_state_num();
                    self.terminal.register_input_frame(n, now);
                    self.server.expedite();
                }
                self.server.set_current_state(self.terminal.clone());
            }
        }
        for d in self.down.due(now) {
            if let Err(e) = self.client.recv(&d, self.server_addr, now) {
                eprintln!("client recv error: {e}");
            }
        }
        if self.terminal.set_echo_ack(now) {
            self.server.set_current_state(self.terminal.clone());
        }
        for d in self.client.tick(now) {
            self.up_count += 1;
            self.up.send(now, d, &mut self.rng);
        }
        for d in self.server.tick(now) {
            self.down_count += 1;
            self.down_bytes += d.len();
            self.down.send(now, d, &mut self.rng);
        }
    }

    fn host_output(&mut self, bytes: &[u8]) {
        self.terminal.act_host(bytes);
        self.server.set_current_state(self.terminal.clone());
    }

    fn converged(&self) -> bool {
        self.client.latest_remote().state.fb().text() == self.terminal.fb().text()
    }

    fn run_until_converged(&mut self, limit_ms: u64) -> u64 {
        let start = self.now;
        while self.now - start < limit_ms {
            self.step();
            if self.converged() && self.client.latest_remote().num > 0 {
                return self.now - start;
            }
        }
        panic!(
            "did not converge in {limit_ms}ms\nclient:\n{}\nserver:\n{}",
            self.client.latest_remote().state.fb().text(),
            self.terminal.fb().text()
        );
    }
}

fn big_screen_text(w: usize, h: usize, seed: u64) -> Vec<u8> {
    let mut rng = Rng(seed);
    let mut out = b"\x1b[H\x1b[2J".to_vec();
    for y in 0..h {
        out.extend_from_slice(format!("\x1b[{};1H\x1b[3{}m", y + 1, rng.next() % 8).as_bytes());
        for _ in 0..w {
            out.push(b'!' + (rng.next() % 90) as u8);
        }
    }
    out
}

#[test]
fn typing_is_reliable_and_ordered_under_loss() {
    let mut sim = Sim::new(80, 24, 40, 0.3, 7);
    let mut typed = Vec::new();
    for i in 0..200u32 {
        let b = b'a' + (i % 26) as u8;
        typed.push(b);
        sim.client.current_state_mut().push_bytes(&[b]);
        for _ in 0..30 {
            sim.step();
        }
    }
    for _ in 0..20_000 {
        sim.step();
        if sim.received_input == typed {
            break;
        }
    }
    assert_eq!(
        sim.received_input, typed,
        "every keystroke arrives exactly once, in order"
    );
    sim.run_until_converged(20_000);
    let text = sim.client.latest_remote().state.fb().text();
    assert!(text.starts_with("abcdefghij"), "{text}");
    assert!(sim.client.latest_remote().state.echo_ack() > 0);
}

#[test]
fn large_redraw_over_lossy_link_converges() {
    // mosh #832: a full redraw of a big screen needs many fragments; with
    // per-send fragment ids a single loss forces a complete retransmission.
    let (w, h) = (200, 60);
    let mut sim = Sim::new(w, h, 60, 0.15, 11);
    sim.run_until_converged(10_000);
    for round in 0..5 {
        sim.host_output(&big_screen_text(w, h, round + 100));
        let took = sim.run_until_converged(30_000);
        assert!(took < 15_000, "round {round} took {took}ms");
    }
}

#[test]
fn large_redraw_over_slow_link_with_changing_screen() {
    // A slow (≈ 50 kB/s) link with a small queue, and a clock that changes
    // every second while the big redraw is in flight.
    let (w, h) = (160, 50);
    let mut sim = Sim::new(w, h, 30, 0.02, 5);
    sim.up.rate = 50;
    sim.down.rate = 50;
    sim.down.queue_limit = 20;
    sim.run_until_converged(10_000);
    sim.host_output(&big_screen_text(w, h, 42));
    let mut seen_full = false;
    for t in 0..60_000u64 {
        sim.step();
        if t % 1000 == 0 {
            sim.host_output(format!("\x1b[1;1H{t:>8}").as_bytes());
        }
        let client = sim.client.latest_remote().state.fb().text();
        // Has the bulk of the redraw arrived (ignore the clock row)?
        let server = sim.terminal.fb().text();
        if client.lines().skip(1).eq(server.lines().skip(1)) {
            seen_full = true;
            break;
        }
    }
    assert!(
        seen_full,
        "big redraw never completed while the screen kept changing"
    );
}

#[test]
fn roaming_client_is_followed() {
    let mut sim = Sim::new(40, 10, 20, 0.0, 3);
    sim.run_until_converged(5_000);
    sim.client_addr = "192.168.1.50:7777".parse().expect("addr");
    sim.client.current_state_mut().push_bytes(b"x");
    for _ in 0..5_000 {
        sim.step();
        if sim.received_input.ends_with(b"x") {
            break;
        }
    }
    assert_eq!(sim.server.connection().remote_addr(), Some(sim.client_addr));
    assert!(sim.received_input.ends_with(b"x"));
}

#[test]
fn shutdown_handshake() {
    let mut sim = Sim::new(40, 10, 20, 0.2, 9);
    sim.run_until_converged(5_000);
    sim.client.start_shutdown(sim.now);
    for _ in 0..10_000 {
        sim.step();
        if sim.client.shutdown_acknowledged() {
            break;
        }
    }
    assert!(sim.client.shutdown_acknowledged());
    assert!(sim.server.counterparty_shutdown_ack_sent());
}

#[test]
fn diff_of_identical_terminal_is_empty() {
    let mut a = Complete::new(10, 3);
    a.act_host(b"hi");
    let b = a.clone();
    assert!(a.diff_from(&b).is_empty());
    assert!(a.same_as(&b));
}

#[test]
fn channel_events_are_delivered_reliably() {
    use rosh::channel::ChanEvent;
    let mut sim = Sim::new(80, 24, 30, 0.1, 21);
    sim.run_until_converged(5_000);
    let mut sent = Vec::new();
    for i in 0..40u64 {
        for j in 0..9u64 {
            let data: Vec<u8> = (0..32_768u64)
                .map(|k| ((k * 7 + i + j) % 251) as u8)
                .collect();
            let ev = ChanEvent::Data {
                id: 3,
                data: data.into(),
            };
            sent.push(ev.clone());
            sim.terminal.push_channel(ev);
        }
        sim.server.set_current_state(sim.terminal.clone());
        for _ in 0..50 {
            sim.step();
        }
    }
    let mut got = Vec::new();
    let mut consumed = 0;
    for _ in 0..30_000 {
        sim.step();
        let st = &sim.client.latest_remote().state;
        let (_, evs) = st.channel_since(consumed);
        consumed = st.channel_end();
        got.extend(evs);
        sim.client.rationalize_remote();
        let acked = sim.server.acked_state().channel_end();
        sim.terminal.trim_channel(acked);
        if got.len() == sent.len() {
            break;
        }
    }
    assert_eq!(got.len(), sent.len());
    assert!(got == sent);
}

#[test]
fn idle_heartbeats_slow_down_and_recover() {
    let mut sim = Sim::new(80, 24, 20, 0.0, 4);
    sim.run_until_converged(5_000);
    let count = |sim: &mut Sim, ms: u64| {
        let (u, d) = (sim.up_count, sim.down_count);
        for _ in 0..ms {
            sim.step();
        }
        (sim.up_count - u, sim.down_count - d)
    };
    let (u, d) = count(&mut sim, 60_000);
    assert!(
        (15..=25).contains(&u) && (15..=25).contains(&d),
        "normal: {u} up, {d} down"
    );

    // The client goes idle and asks for 15 s heartbeats.
    sim.client.set_ack_interval(15_000);
    sim.client.current_state_mut().push_keepalive(15_000);
    count(&mut sim, 5_000);
    let (u, d) = count(&mut sim, 60_000);
    assert!(u <= 6 && d <= 6, "idle: {u} up, {d} down");

    // Activity: back to normal, and keystrokes still flow at once.
    sim.client.set_ack_interval(3_000);
    sim.client.current_state_mut().push_keepalive(3_000);
    sim.client.current_state_mut().push_bytes(b"z");
    for _ in 0..500 {
        sim.step();
    }
    assert!(sim.received_input.ends_with(b"z"));
    let (u, d) = count(&mut sim, 60_000);
    assert!(u >= 15 && d >= 15, "active again: {u} up, {d} down");
}

/// Runs `rounds` full redraws; returns the bytes of updates, the bytes
/// sent for them, and how long each took to show.
fn redraws(sim: &mut Sim, w: usize, h: usize, rounds: u64) -> (usize, usize, Vec<u64>) {
    let (mut payload, mut sent, mut took) = (0, 0, Vec::new());
    for round in 0..rounds {
        let before = sim.terminal.clone();
        sim.host_output(&big_screen_text(w, h, round + 500));
        payload += rosh::network::fragment::Instruction {
            old_num: 1,
            new_num: 2,
            throwaway_num: 1,
            diff: sim.terminal.diff_from(&before),
        }
        .encode()
        .len();
        let start = sim.down_bytes;
        took.push(sim.run_until_converged(30_000));
        // Let acks and late copies settle before the next one.
        for _ in 0..1000 {
            sim.step();
        }
        sent += sim.down_bytes - start;
    }
    (payload, sent, took)
}

#[test]
fn lossy_link_gets_a_second_copy_not_whole_resends() {
    // On a link that loses datagrams at random, the receiver reports
    // which fragments of a large update it lacks and only those are sent
    // again; and once a report has shown such a loss, large updates go
    // out twice, so that most arrive whole with no round trip at all.
    let (w, h) = (200, 60);
    let delay = 40;
    let mut sim = Sim::new(w, h, delay, 0.10, 17);
    sim.run_until_converged(10_000);
    let (payload, sent, took) = redraws(&mut sim, w, h, 24);
    eprintln!("payload {payload} sent {sent} took {took:?}");
    // Two copies and the odd resend: far less than resending whole
    // updates until one arrives in a single piece, which at 9 fragments
    // and 10% loss is 2.6 sends each on average.
    assert!(
        sent * 2 < payload * 5,
        "sent {sent} bytes for {payload} bytes of updates at 10% loss"
    );
    // One trip across the link, without waiting for a report and a
    // resend (which is two more trips).
    let direct = took.iter().filter(|&&t| t < 2 * delay).count();
    assert!(
        direct * 4 >= took.len() * 3,
        "only {direct} of {} redraws arrived without a round trip: {took:?}",
        took.len()
    );
}

#[test]
fn clean_link_sends_large_updates_once() {
    let (w, h) = (200, 60);
    let mut sim = Sim::new(w, h, 40, 0.0, 17);
    sim.run_until_converged(10_000);
    let (payload, sent, _) = redraws(&mut sim, w, h, 6);
    // Headers, acks and heartbeats only.
    assert!(
        sent * 10 < payload * 12,
        "sent {sent} bytes for {payload} bytes of updates on a clean link"
    );
}

#[test]
fn a_full_queue_does_not_bring_second_copies() {
    // A slow link whose queue is shorter than a large update drops the
    // tail of every burst. That is not random loss: sending more would
    // only fill the queue again.
    let (w, h) = (200, 60);
    let mut sim = Sim::new(w, h, 40, 0.0, 17);
    sim.down.rate = 50;
    sim.down.queue_limit = 6;
    sim.run_until_converged(10_000);
    let (payload, sent, took) = redraws(&mut sim, w, h, 6);
    eprintln!("short queue: payload {payload} sent {sent} took {took:?}");
    // The tail was dropped and sent again...
    assert!(sent * 10 > payload * 11, "nothing was dropped");
    // ...and that is all.
    assert!(
        sent * 2 < payload * 3,
        "sent {sent} bytes for {payload} bytes of updates through a short queue"
    );
}

/// Rows `rows` filled with text that does not compress.
fn noise_rows(w: usize, rows: std::ops::Range<usize>, seed: u64) -> Vec<u8> {
    let mut rng = Rng(seed);
    let mut out = Vec::new();
    for y in rows {
        out.extend_from_slice(format!("\x1b[{};1H", y + 1).as_bytes());
        for _ in 0..w {
            out.push(b'!' + (rng.next() % 90) as u8);
        }
    }
    out
}

/// Feeds `output`, lets the server send it, and loses those datagrams.
fn lose_update(sim: &mut Sim, output: &[u8]) {
    sim.host_output(output);
    let sent = sim.down_count;
    while sim.down_count == sent {
        sim.step();
    }
    sim.down.queue.clear();
}

#[test]
fn a_large_update_does_not_build_on_a_lost_one() {
    // A small update is lost and a full redraw follows before anything
    // says so. Built on the lost state, the redraw would arrive whole and
    // be of no use, and be sent again until the sender gave that up.
    let (w, h) = (200, 60);
    let delay = 40;
    let mut sim = Sim::new(w, h, delay, 0.0, 3);
    sim.run_until_converged(10_000);
    for _ in 0..1000 {
        sim.step();
    }
    // (Not a redraw of everything: that is no smaller from the lost
    // state than from the one before it, and never was built on it.)
    lose_update(&mut sim, &noise_rows(w, 0..4, 1));
    sim.host_output(&noise_rows(w, 20..60, 2));
    let took = sim.run_until_converged(10_000);
    assert!(took < 3 * delay, "the update took {took} ms");
}

#[test]
fn nothing_is_sent_again_on_a_clean_link() {
    // Small and large updates in every order and at every pace: each
    // arrives on a state the receiver holds.
    let (w, h) = (200, 60);
    let mut sim = Sim::new(w, h, 40, 0.0, 3);
    sim.run_until_converged(10_000);
    let mut rng = Rng(9);
    for round in 0..300 {
        match rng.next() % 3 {
            0 => sim.host_output(&noise_rows(w, 0..1, round)),
            1 => sim.host_output(&noise_rows(w, 10..14, round)),
            _ => sim.host_output(&noise_rows(w, 20..60, round)),
        }
        for _ in 0..rng.next() % 120 {
            sim.step();
        }
    }
    sim.run_until_converged(10_000);
    assert_eq!(sim.server.restarts(), 0);
    assert_eq!(sim.client.restarts(), 0);
}

#[test]
fn an_update_on_a_lost_one_is_sent_again_at_once() {
    // The same with a small update after the lost one: it does build on
    // it, the receiver says it cannot use it, and the sender starts over
    // from what was acknowledged: three trips across the link, not a
    // retransmission timeout.
    let (w, h) = (80, 24);
    let delay = 40;
    let mut sim = Sim::new(w, h, delay, 0.0, 3);
    sim.run_until_converged(10_000);
    for _ in 0..1000 {
        sim.step();
    }
    lose_update(&mut sim, &noise_rows(w, 0..5, 1));
    sim.host_output(b"\x1b[10;1Hnext");
    let took = sim.run_until_converged(10_000);
    assert_eq!(sim.server.restarts(), 1);
    assert!(took < 5 * delay, "the update took {took} ms");
}

/// Datagrams the server sends for `output`, until the client shows it.
fn datagrams_for(sim: &mut Sim, output: &[u8]) -> usize {
    let before = sim.down_count;
    sim.host_output(output);
    sim.run_until_converged(10_000);
    sim.down_count - before
}

#[test]
fn one_small_datagram_lost_is_enough_to_know_the_link() {
    // The link is known to be lossy from ordinary traffic: the receiver
    // says which datagram never came, and the sender knows it was one
    // sent on its own, which no queue drops.
    let (w, h) = (200, 60);
    let mut sim = Sim::new(w, h, 40, 0.0, 3);
    sim.run_until_converged(10_000);
    // Nine fragments, and nothing else, while nothing has been lost.
    let plain = datagrams_for(&mut sim, &big_screen_text(w, h, 1));
    for _ in 0..1000 {
        sim.step();
    }
    lose_update(&mut sim, b"\x1b[1;1Hx");
    sim.run_until_converged(10_000);
    for _ in 0..1000 {
        sim.step();
    }
    // Now with repair packets behind them: two groups, two each (and an
    // ack more or less, as it falls).
    let protected = datagrams_for(&mut sim, &big_screen_text(w, h, 2));
    assert!(
        (plain + 3..=plain + 5).contains(&protected),
        "{plain} datagrams, then {protected}"
    );
}

#[test]
fn typing_on_a_lossy_link_rarely_waits_for_a_timeout() {
    // A keystroke or its echo lost used to stall typing until a
    // retransmission timeout. Small instructions go twice once the link
    // is known to be lossy, and what is still lost is asked for again as
    // soon as something arrives that builds on it.
    let delay = 40;
    let mut sim = Sim::new(80, 24, delay, 0.10, 21);
    sim.run_until_converged(10_000);
    let mut slow = 0;
    let keys = 300;
    for i in 0..keys {
        sim.client
            .current_state_mut()
            .push_bytes(&[b'a' + (i % 26) as u8]);
        sim.client.expedite();
        let start = sim.now;
        while sim.received_input.len() <= i || !sim.converged() {
            sim.step();
            assert!(sim.now - start < 10_000, "key {i} never echoed");
        }
        // There and back is two trips: more than four is a timeout.
        slow += usize::from(sim.now - start > 4 * delay);
        for _ in 0..60 {
            sim.step();
        }
    }
    // About one keystroke in nine did, at 10% loss each way.
    assert!(slow * 20 < keys, "{slow} of {keys} keystrokes waited");
}

#[test]
fn a_frame_that_answers_input_does_not_wait_out_the_frame_interval() {
    let mut sim = Sim::new(80, 24, 40, 0.0, 3);
    sim.run_until_converged(10_000);
    for _ in 0..1000 {
        sim.step();
    }
    // How long after one frame the next one goes.
    let gap = |sim: &mut Sim, expedite: bool| {
        sim.host_output(b"a");
        let sent = sim.down_count;
        while sim.down_count == sent {
            sim.step();
        }
        let first = sim.now;
        if expedite {
            sim.server.expedite();
        }
        sim.host_output(b"b");
        let sent = sim.down_count;
        while sim.down_count == sent {
            sim.step();
        }
        let gap = sim.now - first;
        for _ in 0..1000 {
            sim.step();
        }
        gap
    };
    // Half the 80 ms round trip; or the least there is.
    let paced = gap(&mut sim, false);
    let expedited = gap(&mut sim, true);
    assert!((38..=42).contains(&paced), "paced {paced} ms");
    assert!(expedited <= 21, "expedited {expedited} ms");
}

/// A stream through the server: one record of `size` bytes that do not
/// compress every `period` ms, for `count` records. `stall` drops
/// everything on its way to the client for a while (from, to, in ms).
/// Returns how long each record took to arrive.
fn stream(sim: &mut Sim, size: u64, period: u64, count: u64, stall: (u64, u64)) -> Vec<u64> {
    use rosh::channel::ChanEvent;
    let start = sim.now;
    let mut rng = Rng(77);
    let mut sent_at = Vec::new();
    let mut took = Vec::new();
    while (took.len() as u64) < count {
        let t = sim.now - start;
        if t.is_multiple_of(period) && (sent_at.len() as u64) < count {
            let data: Vec<u8> = (0..size).map(|_| rng.next() as u8).collect();
            sim.terminal.push_channel(ChanEvent::Data {
                id: 3,
                data: data.into(),
            });
            sim.server.set_current_state(sim.terminal.clone());
            sim.server.expedite();
            sent_at.push(sim.now);
        }
        sim.step();
        if (stall.0..stall.1).contains(&t) {
            sim.down.queue.clear();
        }
        let arrived = sim.client.latest_remote().state.channel_end();
        while (took.len() as u64) < arrived {
            took.push(sim.now - sent_at[took.len()]);
        }
        sim.client.rationalize_remote();
        let acked = sim.server.acked_state().channel_end();
        sim.terminal.trim_channel(acked);
        assert!(t < 120_000, "the stream stopped: {took:?}");
    }
    took
}

#[test]
fn a_stream_arrives_as_fast_as_the_link_carries_it() {
    // A record every 60 ms over 450 ms of round trip: each arrives one
    // trip later, not at the next frame the round trip allows (225 ms
    // apart).
    let delay = 225;
    let mut sim = Sim::new(80, 24, delay, 0.0, 3);
    sim.run_until_converged(10_000);
    for _ in 0..3000 {
        sim.step();
    }
    let took = stream(&mut sim, 200, 60, 50, (0, 0));
    assert!(
        took.iter().all(|&t| t <= delay + 30),
        "records took {took:?}"
    );
}

#[test]
fn a_stream_gets_back_to_its_pace_after_a_stall() {
    // The link stalls for most of a second. What piled up takes several
    // datagrams, and used to make every record after it wait for that
    // instruction's ack: what piled up during that wait was several
    // datagrams again, and so on for good, a batch per round trip.
    let delay = 225;
    let mut sim = Sim::new(80, 24, delay, 0.0, 3);
    sim.run_until_converged(10_000);
    for _ in 0..3000 {
        sim.step();
    }
    let took = stream(&mut sim, 200, 60, 150, (1000, 1800));
    let late = &took[100..];
    assert!(
        late.iter().all(|&t| t <= delay + 30),
        "long after the stall records took {late:?}"
    );
}

#[test]
fn blocked_redraws_wait_for_progress_and_recover() {
    let (w, h) = (160, 50);
    let mut sim = Sim::new(w, h, 5, 0.0, 44);
    sim.run_until_converged(1000);
    for _ in 0..500 {
        sim.step();
    }
    sim.down.loss = 1.0;
    sim.up.loss = 1.0;
    for seed in 1..=4 {
        sim.host_output(&big_screen_text(w, h, seed));
        for _ in 0..100 {
            sim.step();
        }
    }
    sim.host_output(b"\x1b[Hfinal");
    // A millisecond-per-step simulator hides an expired poll deadline.
    // Run immediately due work again at the *same* time, like the server.
    for _ in 0..1500 {
        sim.step();
        let now = sim.now;
        if sim.server.wait_time(now) == Some(0) {
            let sent = sim.server.tick(now);
            assert!(
                !sent.is_empty() || sim.server.wait_time(now) != Some(0),
                "no progress and still due at {now} ms"
            );
        }
    }
    sim.down.loss = 0.0;
    sim.up.loss = 0.0;
    sim.run_until_converged(10_000);
}

#[test]
fn small_updates_follow_a_large_one_without_waiting_for_its_ack() {
    let (w, h) = (200, 60);
    let delay = 200;
    let mut sim = Sim::new(w, h, delay, 0.0, 3);
    sim.run_until_converged(10_000);
    for _ in 0..3000 {
        sim.step();
    }
    // A full redraw, and a small change 20 ms behind it: on screen one
    // trip later, not after the redraw's ack has made the trip back.
    sim.host_output(&big_screen_text(w, h, 5));
    for _ in 0..20 {
        sim.step();
    }
    sim.host_output(b"\x1b[1;1Hsmall");
    let took = sim.run_until_converged(10_000);
    assert!(took <= delay + 40, "the small change took {took} ms");

    // The same with a fragment of the redraw lost: the small change
    // waits at the client for the fragment to be sent again, and nothing
    // starts over.
    for _ in 0..3000 {
        sim.step();
    }
    sim.host_output(&big_screen_text(w, h, 6));
    let sent = sim.down_count;
    while sim.down_count == sent {
        sim.step();
    }
    sim.down.queue.remove(3);
    for _ in 0..20 {
        sim.step();
    }
    sim.host_output(b"\x1b[2;1Hsmall again");
    let took = sim.run_until_converged(10_000);
    // The report makes the trip back, the fragment the trip out.
    assert!(took <= 3 * delay + 60, "with a fragment lost: {took} ms");
    assert_eq!(sim.server.restarts(), 0);
}

#[test]
fn only_what_answers_input_goes_twice_on_a_lossy_link() {
    let mut sim = Sim::new(80, 24, 40, 0.0, 3);
    sim.run_until_converged(10_000);
    for _ in 0..1000 {
        sim.step();
    }
    lose_update(&mut sim, b"\x1b[1;1Hx");
    sim.run_until_converged(10_000);
    for _ in 0..1000 {
        sim.step();
    }
    // The link is known to be lossy now. A frame of a screen that keeps
    // changing goes once: the next frame makes a lost one good.
    let once = datagrams_for(&mut sim, b"\x1b[3;1Hscreen");
    for _ in 0..1000 {
        sim.step();
    }
    // One that answers input goes twice.
    sim.server.expedite();
    let twice = datagrams_for(&mut sim, b"\x1b[4;1Hecho");
    assert_eq!((once, twice), (1, 2));
}

#[test]
fn a_datagram_played_back_says_nothing_twice() {
    // Someone on the path records what the client sends, among it the
    // datagram that says "I cannot apply that, send it again", and plays
    // it all back, over and over. It all authenticates. It must not make
    // the server send anything again.
    let (w, h) = (80, 24);
    let mut sim = Sim::new(w, h, 40, 0.0, 3);
    sim.run_until_converged(10_000);
    for _ in 0..1000 {
        sim.step();
    }
    lose_update(&mut sim, &noise_rows(w, 0..5, 1));
    sim.host_output(b"\x1b[10;1Hnext");
    let mut recorded: Vec<Vec<u8>> = Vec::new();
    for _ in 0..2000 {
        for (_, d) in &sim.up.queue {
            if !recorded.contains(d) {
                recorded.push(d.clone());
            }
        }
        sim.step();
    }
    assert!(sim.converged());
    assert_eq!(sim.server.restarts(), 1);
    assert!(!recorded.is_empty());

    let sent = sim.down_count;
    for round in 0..20 {
        for d in &recorded {
            sim.up.queue.push_back((sim.now + 1, d.clone()));
        }
        for _ in 0..100 {
            sim.step();
        }
        assert_eq!(sim.server.restarts(), 1, "round {round}");
    }
    assert!(sim.converged());
    // Two seconds of heartbeats at most, not answers to what was played.
    assert!(
        sim.down_count - sent <= 2,
        "{} datagrams",
        sim.down_count - sent
    );
}
