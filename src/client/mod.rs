//! The interactive client: local terminal, prediction, and the network.

pub mod bootstrap;
pub mod overlay;
pub mod pipe;

use std::collections::VecDeque;
use std::io::{self, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsFd;

use crate::err::{Context, Error, Result};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};

use crate::channel::{Forward, Mux, Side};
use crate::crypto::Key;
use crate::network::connection::Connection;
use crate::network::transport::{Transport, TransportError};
use crate::sys;
use crate::terminal::{Complete, Display, Framebuffer};
use crate::user::UserStream;
use crate::wire::WireError;
use overlay::{DisplayPreference, NotificationEngine, PredictionEngine};

/// Open a new source port if nothing has round-tripped for this long (the
/// NAT binding may have changed under us).
const PORT_HOP_INTERVAL: u64 = 10_000;
const MAX_OLD_SOCKET_AGE: u64 = 60_000;
const MAX_PORTS_OPEN: usize = 10;
const CONNECT_TIMEOUT: u64 = 15_000;
/// No keystrokes for this long (and no forwarded connections) counts as
/// idle, and heartbeats slow down to `ClientOptions::idle_keepalive`.
const IDLE_AFTER: u64 = 60_000;

#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub predict: DisplayPreference,
    pub predict_overwrite: bool,
    /// Escape key byte (default Ctrl-^), or `None` to disable.
    pub escape_key: Option<u8>,
    /// Datagram size override (for paths with small MTUs).
    pub datagram_size: Option<usize>,
    /// Feed lines scrolled off the remote screen into the local terminal's
    /// scrollback (instead of using the alternate screen like mosh).
    pub scrollback: bool,
    /// `-L`: listen locally, connect from the server.
    pub local_forwards: Vec<Forward>,
    /// `-R`: listen on the server, connect from here.
    pub remote_forwards: Vec<Forward>,
    /// `-A`: forward the ssh agent.
    pub agent: bool,
    /// Heartbeat interval while idle, in ms (mosh #449: fewer wakeups on
    /// battery). Equal to the normal 3 s interval to disable.
    pub idle_keepalive: u64,
    /// How long without keystrokes counts as idle (ms).
    pub idle_after: u64,
    /// A key that is sent as usual but also quits the client when the
    /// server has not acknowledged it within `quit_key_timeout` ms, as on a
    /// dead link (for a key the remote program detaches on, like a
    /// multiplexer's).
    pub quit_key: Option<u8>,
    pub quit_key_timeout: u64,
}

/// How a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Both sides agreed to end it.
    Clean,
    /// The link was lost, or the user gave up on it.
    Unclean,
    /// The quit key went unanswered (exit status 255, as ssh on failure).
    Unanswered,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            predict: DisplayPreference::Adaptive,
            predict_overwrite: false,
            escape_key: Some(0x1e),
            datagram_size: None,
            scrollback: true,
            local_forwards: Vec::new(),
            remote_forwards: Vec::new(),
            agent: false,
            idle_keepalive: 10_000,
            idle_after: IDLE_AFTER,
            quit_key: None,
            quit_key_timeout: 1000,
        }
    }
}

/// Human-readable name of a control key, e.g. `Ctrl-^`.
#[must_use]
pub fn key_name(b: u8) -> String {
    if b < 0x20 {
        format!("Ctrl-{}", char::from(b + 0x40))
    } else if b == 0x7f {
        "Ctrl-?".into()
    } else {
        char::from(b).to_string()
    }
}

/// Parse `ROSH_ESCAPE_KEY`: a single character, `^X` notation, or `none`.
#[must_use]
pub fn parse_escape_key(s: &str) -> Option<Option<u8>> {
    if s.eq_ignore_ascii_case("none") || s.is_empty() {
        return Some(None);
    }
    let b = s.as_bytes();
    match b {
        [c] if c.is_ascii() => Some(Some(*c)),
        [b'^', c] => {
            let c = c.to_ascii_uppercase();
            if c == b'?' {
                Some(Some(0x7f))
            } else if (0x40..=0x5f).contains(&c) {
                Some(Some(c - 0x40))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// UDP sockets with source-port hopping.
/// UDP sockets with source-port hopping and server-address rotation.
struct Sockets {
    socks: VecDeque<UdpSocket>,
    last_port_choice: u64,
    /// Server addresses (possibly both IPv4 and IPv6) and the one in use.
    addrs: Vec<SocketAddr>,
    current: usize,
}

impl Sockets {
    fn new(addrs: Vec<SocketAddr>, now: u64) -> io::Result<Self> {
        let mut s = Self {
            socks: VecDeque::new(),
            last_port_choice: now,
            addrs,
            current: 0,
        };
        s.open()?;
        Ok(s)
    }

    fn server(&self) -> SocketAddr {
        self.addrs[self.current]
    }

    fn open(&mut self) -> io::Result<()> {
        let bind: SocketAddr = if self.server().is_ipv6() {
            (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
        } else {
            (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
        };
        let s = UdpSocket::bind(bind)?;
        s.set_nonblocking(true)?;
        crate::sys::enable_ecn(&s);
        self.socks.push_back(s);
        while self.socks.len() > MAX_PORTS_OPEN {
            self.socks.pop_front();
        }
        Ok(())
    }

    fn newest(&self) -> &UdpSocket {
        &self.socks[self.socks.len() - 1]
    }

    /// Hop to a new source port (and the next server address, if there are
    /// several) when nothing has round-tripped for a while: the NAT binding
    /// may have changed, or we moved to a network with only the other
    /// address family (mosh #855). Returns the new server address.
    fn maintain(
        &mut self,
        now: u64,
        last_roundtrip_success: u64,
        keepalive: u64,
    ) -> Option<SocketAddr> {
        // With slow heartbeats a round trip naturally takes longer.
        let hop_after = PORT_HOP_INTERVAL.max(2 * keepalive + 1000);
        if now.saturating_sub(self.last_port_choice) > hop_after
            && now.saturating_sub(last_roundtrip_success) > hop_after
        {
            let previous = self.current;
            self.current = (self.current + 1) % self.addrs.len();
            if self.open().is_ok() {
                self.last_port_choice = now;
                return (self.current != previous).then(|| self.server());
            }
            self.current = previous;
        } else if self.socks.len() > 1
            && now.saturating_sub(self.last_port_choice) > MAX_OLD_SOCKET_AGE
        {
            while self.socks.len() > 1 {
                self.socks.pop_front();
            }
        }
        None
    }
}

/// Picks the local terminal's answers to our OSC 10/11/12 color queries
/// out of the keyboard input (they arrive on stdin), so they can be passed
/// to the server instead of being typed into the session.
#[derive(Default)]
struct ColorReplies {
    pending: Vec<u8>,
    /// Replies are only expected shortly after asking.
    until: u64,
}

impl ColorReplies {
    const QUERY: &'static str = "\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\";
    const WINDOW_MS: u64 = 2000;

    /// Split `input` into keyboard bytes and complete replies.
    fn filter(&mut self, input: &[u8], now: u64) -> (Vec<u8>, Vec<(u8, String)>) {
        let mut keys = Vec::with_capacity(input.len());
        let mut replies = Vec::new();
        for &b in input {
            if self.pending.is_empty() {
                if b == 0x1b && now <= self.until {
                    self.pending.push(b);
                } else {
                    keys.push(b);
                }
                continue;
            }
            self.pending.push(b);
            match Self::classify(&self.pending) {
                Some(true) => {
                    if let Some(r) = Self::parse(&self.pending) {
                        replies.push(r);
                    }
                    self.pending.clear();
                }
                Some(false) => {}
                None => keys.append(&mut self.pending),
            }
        }
        if !self.pending.is_empty() && now > self.until {
            keys.append(&mut self.pending);
        }
        (keys, replies)
    }

    /// `Some(true)`: a complete reply; `Some(false)`: could still become
    /// one; `None`: not a reply.
    fn classify(buf: &[u8]) -> Option<bool> {
        const PREFIX: &[u8] = b"\x1b]1";
        if buf.len() > 64 {
            return None;
        }
        for (i, &b) in buf.iter().enumerate() {
            let ok = match i {
                0..=2 => b == PREFIX[i],
                3 => (b'0'..=b'2').contains(&b),
                4 => b == b';',
                _ => {
                    if b == 0x07 || (b == b'\\' && buf[i - 1] == 0x1b) {
                        return (i == buf.len() - 1).then_some(true);
                    }
                    b.is_ascii_alphanumeric() || b == b':' || b == b'/' || b == b'#' || b == 0x1b
                }
            };
            if !ok {
                return None;
            }
        }
        Some(false)
    }

    fn parse(buf: &[u8]) -> Option<(u8, String)> {
        let idx = buf[3] - b'0';
        let body = &buf[5..];
        let body = body
            .strip_suffix(b"\x07")
            .or_else(|| body.strip_suffix(b"\x1b\\"))?;
        Some((idx, String::from_utf8(body.to_vec()).ok()?))
    }
}

/// Restores the terminal on drop.
struct RawMode {
    saved: Termios,
}

impl RawMode {
    fn enter() -> io::Result<Self> {
        let stdin = io::stdin();
        let saved = tcgetattr(stdin.as_fd())?;
        let mut raw = saved.clone();
        raw.make_raw();
        // Keep the kernel's UTF-8 awareness for anything that cares.
        raw.input_modes |= rustix::termios::InputModes::IUTF8;
        tcsetattr(stdin.as_fd(), OptionalActions::Now, &raw)?;
        Ok(Self { saved })
    }

    fn restore(&self) {
        let _ = tcsetattr(io::stdin().as_fd(), OptionalActions::Now, &self.saved);
    }

    fn reenter(&self) {
        let mut raw = self.saved.clone();
        raw.make_raw();
        let _ = tcsetattr(io::stdin().as_fd(), OptionalActions::Now, &raw);
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        self.restore();
    }
}

fn window_size() -> (u16, u16, u16, u16) {
    match tcgetwinsize(io::stdout().as_fd()) {
        Ok(ws) if ws.ws_col > 0 && ws.ws_row > 0 => {
            (ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel)
        }
        // Not a tty or a 0x0 pty (mosh #1386): pick something sane.
        _ => (80, 24, 0, 0),
    }
}

fn write_out(s: &str) -> io::Result<()> {
    if s.is_empty() {
        return Ok(());
    }
    let mut out = io::stdout().lock();
    out.write_all(s.as_bytes())?;
    out.flush()
}

/// Terminal setup. The client keeps the local terminal in application
/// cursor-key mode; the server translates for the application.
fn enter_seq(scrollback: bool) -> &'static str {
    if scrollback {
        "\x1b[?1h"
    } else {
        "\x1b[?1049h\x1b[?1h"
    }
}

fn leave_seq(scrollback: bool) -> &'static str {
    if scrollback { "" } else { "\x1b[?1049l" }
}

struct Client {
    opts: ClientOptions,
    net: Transport<UserStream, Complete>,
    sockets: Sockets,
    display: Display,
    /// What the local terminal currently shows.
    local: Framebuffer,
    predictions: PredictionEngine,
    notifications: NotificationEngine,
    repaint: bool,
    /// Rows of the local terminal (may briefly differ from the frame).
    term_rows: u16,
    /// Absolute index of the next scrollback line to write locally.
    injected_end: u64,
    quit_sequence_started: bool,
    connecting_shown: bool,
    start: u64,
    mux: Mux,
    /// Index of the next server channel event to handle.
    chan_consumed: u64,
    last_input: u64,
    colors: ColorReplies,
    /// The quit key was typed: (last state sent before it, when).
    quit_pending: Option<(u64, u64)>,
    /// The server answered in this other version of the protocol.
    server_version: Option<u8>,
}

/// Run an interactive session against `server`. Returns whether the
/// session ended cleanly.
///
/// # Errors
/// Fails if the terminal or network cannot be set up.
pub fn run(key: &Key, servers: Vec<SocketAddr>, opts: ClientOptions) -> Result<Exit> {
    let server = *servers
        .first()
        .ok_or_else(|| Error::msg("no server address"))?;
    use signal_hook::consts::{SIGCONT, SIGHUP, SIGINT, SIGTERM, SIGWINCH};
    let signals = sys::Signals::new(&[SIGWINCH, SIGTERM, SIGINT, SIGHUP, SIGCONT])?;
    let raw = RawMode::enter().context("stdin must be a terminal")?;
    let now = sys::now_ms();
    let (w, h, xp, yp) = window_size();
    let term = std::env::var("TERM").unwrap_or_default();
    let display = Display::for_term(&term);

    let mut conn = Connection::new_client(key, server);
    if let Some(sz) = opts.datagram_size {
        conn.set_datagram_size(sz);
    }
    let mut net = Transport::new(
        conn,
        UserStream::new(),
        Complete::new(w.into(), h.into()),
        now,
    );
    net.set_send_delay(0);
    net.current_state_mut().push_resize_pixels(w, h, xp, yp);
    if display.has_kitty_graphics {
        net.current_state_mut()
            .push_capabilities(crate::user::CAP_KITTY_GRAPHICS);
    }

    let mut notifications = NotificationEngine::new(now);
    if let Some(k) = opts.escape_key {
        notifications.set_escape_key_string(&key_name(k));
    }
    let mut mux = Mux::new(Side::Client)?;
    for f in &opts.local_forwards {
        mux.add_local_forward(f)
            .with_context(|| format!("cannot listen on {}", f.bind))?;
    }
    for f in &opts.remote_forwards {
        mux.add_remote_forward(f);
    }
    if opts.agent {
        match std::env::var_os("SSH_AUTH_SOCK") {
            Some(p) => mux.enable_agent(p.into()),
            None => eprintln!("rosh: -A given but SSH_AUTH_SOCK is not set"),
        }
    }
    for ev in mux.take_outgoing() {
        net.current_state_mut().push_channel(ev);
    }

    let mut predictions = PredictionEngine::default();
    predictions.display_preference = opts.predict;
    predictions.predict_overwrite = opts.predict_overwrite;

    let mut c = Client {
        sockets: Sockets::new(servers, now)?,
        opts,
        net,
        display,
        local: Framebuffer::new(w.into(), h.into()),
        predictions,
        notifications,
        repaint: false,
        term_rows: h,
        injected_end: 0,
        quit_sequence_started: false,
        connecting_shown: false,
        start: now,
        mux,
        chan_consumed: 0,
        last_input: now,
        colors: ColorReplies {
            pending: Vec::new(),
            until: now + ColorReplies::WINDOW_MS,
        },
        quit_pending: None,
        server_version: None,
    };
    let init = c.display.new_frame(false, &c.local, &c.local);
    // In scrollback mode, first scroll what is on screen into the local
    // scrollback rather than erasing it.
    let keep = if c.opts.scrollback {
        format!("\x1b[{h};1H{}", "\n".repeat(h.into()))
    } else {
        String::new()
    };
    write_out(&format!(
        "{}{keep}{init}{}",
        enter_seq(c.opts.scrollback),
        ColorReplies::QUERY
    ))?;

    let mut clean = false;
    let mut unanswered = false;
    let stdin = io::stdin();
    loop {
        let now = sys::now_ms();
        if c.server_version.is_some() {
            // Nothing it sends can be read, nor anything we send.
            break;
        }
        c.output_frame(now)?;

        let mut timeout = c.net.wait_time(now);
        let mut at_most = |t: u64| timeout = Some(timeout.map_or(t, |x| x.min(t)));
        if let Some(t) = c.predictions.wait_time() {
            at_most(t);
        }
        if let Some(t) = c.notifications.wait_time(now) {
            at_most(t);
        }
        if let Some((_, at)) = c.quit_pending {
            at_most((at + c.opts.quit_key_timeout).saturating_sub(now));
        }
        if c.still_connecting() {
            at_most(250);
        }

        let mux_keys = c.mux.poll_keys();
        let nsock = c.sockets.socks.len();
        let ready = {
            let mut fds: Vec<(std::os::fd::BorrowedFd<'_>, bool, bool)> = c
                .sockets
                .socks
                .iter()
                .map(|s| (s.as_fd(), true, false))
                .collect();
            fds.push((stdin.as_fd(), true, false));
            fds.push((signals.wake.as_fd(), true, false));
            for &(k, r, w) in &mux_keys {
                match c.mux.fd(k) {
                    Some(fd) => fds.push((fd, r, w)),
                    None => fds.push((signals.wake.as_fd(), false, false)),
                }
            }
            sys::wait(&fds, timeout)?
        };
        let now = sys::now_ms();

        if ready[..nsock].iter().any(|r| r.0) {
            c.network_input(now);
        }
        if ready[nsock].0 && !c.user_input(now, &raw)? {
            if c.net.connection().remote_addr().is_none() || c.still_connecting() {
                break;
            }
            if !c.net.shutdown_in_progress() {
                c.notifications
                    .set_notification("Exiting...", true, true, now);
                c.net.start_shutdown(now);
            }
        }
        if ready[nsock + 1].0 {
            signals.drain();
        }
        for (&(k, _, _), &(r, w)) in mux_keys.iter().zip(&ready[nsock + 2..]) {
            if r || w {
                c.mux.ready(k, r, w);
            }
        }
        c.publish_channel_events(now);
        if signals.take(SIGWINCH) {
            c.resize();
        }
        if signals.take(SIGCONT) {
            raw.reenter();
            write_out(enter_seq(c.opts.scrollback))?;
            c.repaint = true;
        }
        if signals.take(SIGTERM) || signals.take(SIGINT) || signals.take(SIGHUP) {
            if c.still_connecting() {
                break;
            }
            if !c.net.shutdown_in_progress() {
                c.notifications.set_notification(
                    "Signal received, shutting down...",
                    true,
                    true,
                    now,
                );
                c.net.start_shutdown(now);
            }
        }

        if c.net.shutdown_in_progress() && c.net.shutdown_acknowledged() {
            clean = true;
            break;
        }
        if c.net.shutdown_in_progress() && c.net.shutdown_ack_timed_out(now) {
            break;
        }
        if c.net.counterparty_shutdown_ack_sent() {
            clean = true;
            break;
        }
        if let Some((state, at)) = c.quit_pending {
            if c.net.sent_state_acked() > state {
                c.quit_pending = None;
            } else if now.saturating_sub(at) >= c.opts.quit_key_timeout {
                unanswered = true;
                break;
            }
        }

        if c.still_connecting() && !c.net.shutdown_in_progress() {
            let waited = now - c.start;
            if waited > CONNECT_TIMEOUT {
                break;
            } else if waited > 250 && !c.connecting_shown {
                c.notifications
                    .set_notification("Connecting...", true, true, now);
                c.connecting_shown = true;
            }
        } else if c.connecting_shown && c.net.remote_state_num() != 0 {
            c.notifications.set_notification("", false, true, now);
            c.connecting_shown = false;
        }

        c.adjust_keepalive(now);
        let keepalive = c.net.ack_interval();
        if let Some(addr) = c
            .sockets
            .maintain(now, c.net.sent_state_acked_timestamp(), keepalive)
        {
            c.net.connection_mut().set_remote(addr);
        }
        c.send(now);
        for _ in 0..4 {
            if !c.mux.has_outgoing() || !c.publish_channel_events(now) {
                break;
            }
            c.send(now);
        }
    }

    // Restore the terminal.
    c.notifications
        .set_notification("", false, true, sys::now_ms());
    let now = sys::now_ms();
    c.notifications.server_heard(now);
    c.notifications.server_acked(now);
    let _ = c.output_frame(now);
    let _ = write_out(&format!(
        "{}{}{}",
        if c.display.has_kitty_graphics {
            crate::terminal::kitty::DELETE_ALL_SEQ
        } else {
            ""
        },
        Display::close(),
        leave_seq(c.opts.scrollback)
    ));
    raw.restore();
    if let Some(theirs) = c.server_version {
        eprintln!(
            "\nrosh: the server speaks version {theirs} of the protocol and this client version {}.\n\
             The session was started by another version of rosh-server: start a new one.",
            crate::network::fragment::PROTOCOL_VERSION
        );
        return Ok(Exit::Unclean);
    }
    if c.still_connecting() {
        eprintln!(
            "\nrosh did not make a successful connection to {server}.\n\
             Please verify that UDP port {} is not firewalled and can reach the server.\n\
             (By default, rosh uses a UDP port between 60001 and 60999; the -p option\n\
             selects a specific port.)",
            server.port()
        );
    } else if !clean {
        eprintln!(
            "\nrosh did not shut down cleanly. The rosh-server process may still be running on the server."
        );
    }
    if unanswered {
        let name = c.opts.quit_key.map(key_name).unwrap_or_default();
        eprintln!(
            "\nrosh: the server did not answer {name} within {} ms; quitting (the session is still running there).",
            c.opts.quit_key_timeout
        );
        return Ok(Exit::Unanswered);
    }
    Ok(if clean { Exit::Clean } else { Exit::Unclean })
}

impl Client {
    fn still_connecting(&self) -> bool {
        self.net.remote_state_num() == 0
    }

    /// Write scrollback lines that arrived since last time into the local
    /// terminal's own scrollback: each line is drawn on the top row, which
    /// is then scrolled off with a line feed at the bottom. The screen is
    /// repainted afterwards.
    fn inject_scrollback(&mut self) -> io::Result<()> {
        let state = &self.net.latest_remote().state;
        if !self.opts.scrollback || state.history_end() <= self.injected_end {
            return Ok(());
        }
        let (first, lines) = state.history_since(self.injected_end);
        let rows = self.term_rows.max(1);
        let mut out = String::from("\x1b[r\x1b[0m\x1b[?7l\x1b[?25l");
        if self.display.has_kitty_graphics && !self.local.kitty_graphics().is_empty() {
            out.push_str(crate::terminal::kitty::DELETE_ALL_SEQ);
        }
        let mut push = |line: &str| {
            out.push_str("\x1b[H\x1b[2K");
            out.push_str(line);
            out.push_str("\x1b[0m\x1b[");
            out.push_str(&rows.to_string());
            out.push_str(";1H\n");
        };
        if first > self.injected_end {
            push(&format!(
                "\x1b[7m[rosh: {} lines not shown]",
                first - self.injected_end
            ));
        }
        for l in &lines {
            push(l);
        }
        out.push_str("\x1b[?7h");
        self.injected_end = state.history_end();
        self.repaint = true;
        write_out(&out)
    }

    fn output_frame(&mut self, now: u64) -> io::Result<()> {
        self.inject_scrollback()?;
        let mut frame = self.net.latest_remote().state.fb().clone();
        self.predictions.cull(&frame, now);
        self.predictions.apply(&mut frame);
        self.notifications.adjust_message(now);
        self.notifications.apply(&mut frame, now);
        let diff = self.display.new_frame(!self.repaint, &self.local, &frame);
        self.repaint = false;
        self.local = frame;
        write_out(&diff)
    }

    fn network_input(&mut self, now: u64) {
        for sock in &self.sockets.socks {
            for d in sys::recv_all(sock, 1024) {
                if let Err(TransportError::Wire(WireError::Version(v))) =
                    self.net.recv_ecn(&d.data, d.from, now, d.ce)
                {
                    self.server_version = Some(v);
                }
            }
        }
        self.notifications
            .server_heard(self.net.latest_remote().timestamp);
        self.notifications
            .server_acked(self.net.sent_state_acked_timestamp());
        self.predictions
            .set_local_frame_acked(self.net.sent_state_acked());
        self.predictions.set_send_interval(self.net.send_interval());
        self.predictions
            .set_local_frame_late_acked(self.net.latest_remote().state.echo_ack());

        // Forwarding events from the server.
        let state = &self.net.latest_remote().state;
        let (_, evs) = state.channel_since(self.chan_consumed);

        self.chan_consumed = state.channel_end();
        for ev in evs {
            self.mux.handle(ev);
        }
        self.net.rationalize_remote();
    }

    /// One line about the connection (`Ctrl-^ i`, the "lag-o-meter" of
    /// mosh #565).
    fn connection_info(&self, now: u64) -> String {
        let conn = self.net.connection();
        let heard = conn.last_heard().map_or_else(
            || "never".to_string(),
            |t| format!("{:.1}s ago", now.saturating_sub(t) as f64 / 1000.0),
        );
        let server = conn
            .remote_addr()
            .map_or_else(|| "-".to_string(), |a| a.to_string());
        let mut s = format!(
            "{server}  rtt {:.0} ms  rto {} ms  heard {heard}  heartbeat {} s",
            conn.srtt(),
            conn.rto(),
            self.net.ack_interval() / 1000
        );
        let n = self.mux.channel_count();
        if n > 0 {
            s.push_str(&format!("  {n} forwarded"));
        }
        s
    }

    /// Slow heartbeats down while idle, and back up on activity; the server
    /// is told to do the same.
    fn adjust_keepalive(&mut self, now: u64) {
        let normal = crate::network::transport::ACK_INTERVAL;
        let idle = now.saturating_sub(self.last_input) > self.opts.idle_after && self.mux.is_idle();
        let want = if idle {
            self.opts.idle_keepalive.max(normal)
        } else {
            normal
        };
        if want != self.net.ack_interval() && !self.net.shutdown_in_progress() {
            self.net.set_ack_interval(want);
            self.net
                .current_state_mut()
                .push_keepalive(u32::try_from(want).unwrap_or(u32::MAX));
            self.notifications.set_keepalive(want);
        }
    }

    fn publish_channel_events(&mut self, now: u64) -> bool {
        if let Some(w) = self.mux.warnings.pop() {
            self.notifications.set_network_error(&w, now);
            self.mux.warnings.clear();
        }
        if self.net.shutdown_in_progress() {
            return false;
        }
        let unsent = self
            .net
            .current_state()
            .channel_bytes_since(self.net.last_sent_state().end());
        let budget = self.net.stream_budget().saturating_sub(unsent);
        let evs = self.mux.take_outgoing_up_to(budget);
        if evs.is_empty() {
            return false;
        }
        for ev in evs {
            self.net.current_state_mut().push_channel(ev);
        }
        self.net.expedite_stream();
        true
    }

    /// Returns false on EOF.
    fn user_input(&mut self, now: u64, raw: &RawMode) -> io::Result<bool> {
        let mut buf = [0u8; 16384];
        let n = match rustix::io::read(io::stdin().as_fd(), &mut buf) {
            Ok(0) => return Ok(false),
            Ok(n) => n,
            Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => return Ok(true),
            Err(_) => return Ok(false),
        };
        if self.net.shutdown_in_progress() {
            return Ok(true);
        }
        let (keys, replies) = self.colors.filter(&buf[..n], now);
        for (idx, value) in replies {
            self.net.current_state_mut().push_color(idx, value);
        }
        if keys.is_empty() {
            return Ok(true);
        }
        let n = keys.len();
        buf[..n].copy_from_slice(&keys);
        self.predictions
            .set_local_frame_sent(self.net.sent_state_last());
        // Don't predict bulk input (pastes).
        let paste = n > 100;
        if paste {
            self.predictions.reset();
        }
        let mut out: Vec<u8> = Vec::with_capacity(n);
        for &b in &buf[..n] {
            if !paste {
                self.predictions.new_user_byte(b, &self.local, now);
            }
            if let Some(esc) = self.opts.escape_key {
                if self.quit_sequence_started {
                    self.quit_sequence_started = false;
                    if self.notifications.message().starts_with("Commands:") {
                        self.notifications.set_notification("", false, true, now);
                    }
                    match b {
                        b'.' => {
                            if self.net.connection().remote_addr().is_some() {
                                self.notifications.set_notification(
                                    "Exiting on user request...",
                                    true,
                                    true,
                                    now,
                                );
                                self.net.current_state_mut().push_bytes(&out);
                                self.net.start_shutdown(now);
                                return Ok(true);
                            }
                            return Ok(false);
                        }
                        0x1a => {
                            self.net.current_state_mut().push_bytes(&out);
                            out.clear();
                            self.suspend(raw)?;
                        }
                        b'^' => out.push(esc),
                        b'i' => {
                            let info = self.connection_info(now);
                            self.notifications.show_for(&info, 5000, now);
                        }
                        _ if b == esc => out.push(esc),
                        _ => {
                            out.push(esc);
                            out.push(b);
                        }
                    }
                    continue;
                }
                if b == esc {
                    self.quit_sequence_started = true;
                    let name = key_name(esc);
                    self.notifications.set_notification(
                        &format!(
                            "Commands: Ctrl-Z suspends, \".\" quits, \"i\" shows the connection, \"^\" or {name} sends {name}"
                        ),
                        true,
                        false,
                        now,
                    );
                    continue;
                }
            }
            if b == 0x0c {
                self.repaint = true;
            }
            if self.opts.quit_key == Some(b) && !paste && self.quit_pending.is_none() {
                self.quit_pending = Some((self.net.sent_state_last(), now));
            }
            out.push(b);
        }
        if !out.is_empty() {
            // Only keystrokes sent to the session count as activity (not
            // rosh's own escape commands).
            self.last_input = now;
            self.adjust_keepalive(now);
            self.net.expedite();
        }
        self.net.current_state_mut().push_bytes(&out);
        Ok(true)
    }

    fn suspend(&mut self, raw: &RawMode) -> io::Result<()> {
        write_out(&format!(
            "{}{}{}",
            if self.display.has_kitty_graphics {
                crate::terminal::kitty::DELETE_ALL_SEQ
            } else {
                ""
            },
            Display::close(),
            leave_seq(self.opts.scrollback)
        ))?;
        raw.restore();
        write_out("\n\x1b[37;44m[rosh is suspended.]\x1b[m\n")?;
        let _ = rustix::process::kill_current_process_group(rustix::process::Signal::STOP);
        // Resumed.
        raw.reenter();
        write_out(enter_seq(self.opts.scrollback))?;
        self.repaint = true;
        Ok(())
    }

    fn resize(&mut self) {
        let (w, h, xp, yp) = window_size();
        self.term_rows = h;
        if !self.net.shutdown_in_progress() {
            self.net
                .current_state_mut()
                .push_resize_pixels(w, h, xp, yp);
        }
        self.predictions.reset();
    }

    fn send(&mut self, now: u64) {
        let datagrams = self.net.tick(now);
        let Some(addr) = self.net.connection().remote_addr() else {
            return;
        };
        let mut error = None;
        for d in datagrams {
            if let Err(e) = self.sockets.newest().send_to(&d, addr) {
                if sys::is_msgsize(&e) {
                    self.net.connection_mut().shrink_datagram_size();
                }
                error = Some(e);
            }
        }
        match error {
            Some(e) => self
                .notifications
                .set_network_error(&format!("sendto: {e}"), now),
            None => self.notifications.clear_network_error(now),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_replies_are_filtered_from_keys() {
        let mut f = ColorReplies {
            pending: Vec::new(),
            until: 1000,
        };
        let (keys, r) = f.filter(b"ab\x1b]11;rgb:0000/0000/0000\x1b\\c\x1b]10;rgb:ff", 10);
        assert_eq!(keys, b"abc");
        assert_eq!(r, vec![(1, "rgb:0000/0000/0000".to_string())]);
        let (keys, r) = f.filter(b"ff/ffff/ffff\x07\x1b[A", 20);
        assert_eq!(keys, b"\x1b[A");
        assert_eq!(r, vec![(0, "rgb:ffff/ffff/ffff".to_string())]);
        // Alt-] typed by the user is passed through.
        let (keys, _) = f.filter(b"\x1b]x", 30);
        assert_eq!(keys, b"\x1b]x");
        // After the window, nothing is filtered.
        let (keys, r) = f.filter(b"\x1b]11;rgb:1/2/3\x07", 5000);
        assert!(r.is_empty());
        assert_eq!(keys, b"\x1b]11;rgb:1/2/3\x07");
    }

    #[test]
    fn hops_rotate_between_server_addresses() {
        let v4: SocketAddr = "127.0.0.1:60001".parse().expect("addr");
        let v6: SocketAddr = "[::1]:60001".parse().expect("addr");
        let Ok(mut s) = Sockets::new(vec![v4, v6], 0) else {
            return;
        };
        // Recent round trip: no hop.
        assert_eq!(s.maintain(5_000, 4_000, 3_000), None);
        // Nothing for >10 s: next address, with a socket of its family
        // (skipped where IPv6 is unavailable).
        if let Some(next) = s.maintain(11_000, 0, 3_000) {
            assert_eq!(next, v6);
            assert!(s.newest().local_addr().expect("local").is_ipv6());
            assert_eq!(s.socks.len(), 2);
            assert_eq!(s.maintain(22_000, 0, 3_000), Some(v4));
        }
        // Slow heartbeats stretch the threshold.
        let mut s = Sockets::new(vec![v4], 0).expect("socket");
        assert_eq!(s.maintain(15_000, 0, 10_000), None);
    }

    #[test]
    fn escape_keys() {
        assert_eq!(parse_escape_key("^^"), Some(Some(0x1e)));
        assert_eq!(parse_escape_key("^a"), Some(Some(0x01)));
        assert_eq!(parse_escape_key("none"), Some(None));
        assert_eq!(parse_escape_key("\x1d"), Some(Some(0x1d)));
        assert_eq!(parse_escape_key("abc"), None);
        assert_eq!(key_name(0x1e), "Ctrl-^");
    }
}
