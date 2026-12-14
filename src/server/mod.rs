//! `rosh-server`: owns the pty and the authoritative terminal state.

pub mod cli;
pub mod control;
pub mod pty;

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, UdpSocket};
use std::os::fd::AsFd;
use std::process::{Command, ExitCode, Stdio};

use crate::err::{Context, Result};

use crate::channel::{Mux, Side};
use crate::crypto::Key;
use crate::network::connection::Connection;
use crate::network::transport::Transport;
use crate::sys;
use crate::terminal::Complete;
use crate::user::{UserEvent, UserStream};

pub const DEFAULT_PORT_LOW: u16 = 60001;
pub const DEFAULT_PORT_HIGH: u16 = 60999;
/// Give up if no client shows up within this long.
const TIMEOUT_IF_NO_CLIENT: u64 = 60_000;
/// A `--pipe` session (no terminal: programs' streams, not someone's shell)
/// ends after this long without hearing from its client, unless
/// `ROSH_SERVER_NETWORK_TMOUT` says otherwise: a client killed without
/// saying goodbye (its machine's program restarted) does not leave its
/// server running forever. A client that comes back after longer finds it
/// gone and gives up (client/pipe.rs), and its program connects again.
const PIPE_NETWORK_TIMEOUT: u64 = 24 * 3600 * 1000;
/// A `--pipe` session whose command has exited has nothing more to do: it
/// ends once its client has been silent this long, rather than waiting for
/// one that is gone to take the exit code (`ROSH_SERVER_FINISHED_TMOUT`).
const FINISHED_PIPE_GRACE: u64 = 60_000;
/// Read at most this much pty output per loop iteration, so network input
/// is never starved by a flood of output.
const PTY_READ_BUDGET: usize = 256 * 1024;
/// Output this soon after a keystroke counts as its echo.
const ECHO_WINDOW: u64 = 100;

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub bind_ip: Option<IpAddr>,
    pub port_low: u16,
    pub port_high: u16,
    /// `NAME=VALUE` settings from the client (locale, `COLORTERM`).
    pub env: Vec<(String, String)>,
    pub command: Option<Vec<OsString>>,
    /// Exit after this many seconds without hearing from the client.
    pub network_timeout: Option<u64>,
    /// On SIGUSR1, exit if the client has been silent this long.
    pub signal_timeout: Option<u64>,
    /// A `--pipe` session whose command exited ends once its client has
    /// been silent this many seconds (default `FINISHED_PIPE_GRACE`).
    pub finished_timeout: Option<u64>,
    /// Scrollback lines kept for the client (0 disables).
    pub scrollback: usize,
    /// No terminal: the session only carries channels (`rosh --pipe`).
    pub no_pty: bool,
}

fn is_utf8_locale_value(v: &str) -> bool {
    let v = v.to_ascii_lowercase();
    v.contains("utf-8") || v.contains("utf8")
}

fn server_locale_is_utf8() -> bool {
    for var in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
        {
            return is_utf8_locale_value(&v);
        }
    }
    false
}

/// Environment to give the session, derived from the client's settings.
fn session_env(opts: &ServerOptions) -> Vec<(OsString, OsString)> {
    let take_locale = !server_locale_is_utf8();
    opts.env
        .iter()
        .filter(|(k, _)| k == "COLORTERM" || (take_locale && (k == "LANG" || k.starts_with("LC_"))))
        .map(|(k, v)| (k.into(), v.into()))
        .collect()
}

/// `rosh-server new`: start a detached server and print the connect line.
///
/// The server re-executes itself with stdout piped back to us; once it has
/// bound its socket it prints `ROSH CONNECT`, which we relay, and exits.
/// The detached child closes its stdio so that ssh can exit.
pub fn run_new(args: &[OsString]) -> ExitCode {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("rosh-server: cannot find own executable: {e}");
            return ExitCode::FAILURE;
        }
    };
    use std::os::unix::process::CommandExt;
    let mut child = match Command::new(exe)
        .arg0("rosh-server")
        .arg("new")
        .arg("--daemon-child")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("rosh-server: cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let Some(stdout) = child.stdout.take() else {
        return ExitCode::FAILURE;
    };
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        if line.starts_with("ROSH CONNECT ") {
            let mut out = io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
            eprintln!("rosh-server: started (pid {})", child.id());
            return ExitCode::SUCCESS;
        }
        eprintln!("{line}");
    }
    let _ = child.wait();
    eprintln!("rosh-server: server failed to start");
    ExitCode::FAILURE
}

/// The detached server process.
///
/// # Errors
/// Fails if the socket cannot be bound or the key generated.
pub fn run_daemon(opts: &ServerOptions, detach: bool) -> Result<()> {
    if detach {
        // New session: no controlling terminal, immune to ssh's SIGHUP.
        let _ = rustix::process::setsid();
    }
    let socket = sys::bind_udp(opts.bind_ip, opts.port_low, opts.port_high).with_context(|| {
        format!(
            "cannot bind UDP port in {}:{}",
            opts.port_low, opts.port_high
        )
    })?;
    let port = socket.local_addr()?.port();
    let key = Key::generate()?;

    // Hint for the client: the address the ssh connection reached.
    let ip_hint = std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|s| s.split_whitespace().nth(2).map(str::to_string))
        .unwrap_or_default();
    {
        let mut out = io::stdout().lock();
        writeln!(out, "ROSH CONNECT {port} {} {ip_hint}", key.to_base64())?;
        out.flush()?;
    }
    if detach {
        let null = sys::dev_null()?;
        rustix::stdio::dup2_stdout(&null)?;
        match std::env::var_os("ROSH_SERVER_LOG") {
            Some(path) => {
                let log = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)?;
                rustix::stdio::dup2_stderr(&log)?;
            }
            None => rustix::stdio::dup2_stderr(&null)?,
        }
    }
    serve(opts, &socket, &key)
}

struct Server<'a> {
    opts: &'a ServerOptions,
    socket: &'a UdpSocket,
    terminal: Complete,
    net: Transport<Complete, UserStream>,
    pty: Option<pty::Pty>,
    to_pty: VecDeque<u8>,
    size: Option<(u16, u16, u16, u16)>,
    last_remote_num: u64,
    last_remote_time: u64,
    mux: Mux,
    /// A client has connected at least once.
    ever_connected: bool,
    /// When keystrokes last arrived.
    last_input: u64,
    /// Unsent changes beyond a new echo ack (screen, size, channels).
    urgent: bool,
}

fn serve(opts: &ServerOptions, socket: &UdpSocket, key: &Key) -> Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM, SIGUSR1};
    let signals = sys::Signals::new(&[SIGTERM, SIGINT, SIGUSR1])?;
    let start = sys::now_ms();
    let mut terminal = Complete::new(80, 24);
    terminal.set_scrollback(opts.scrollback);
    let mut s = Server {
        opts,
        socket,
        net: Transport::new(
            Connection::new_server(key),
            terminal.clone(),
            UserStream::new(),
            start,
        ),
        terminal,
        pty: None,
        to_pty: VecDeque::new(),
        size: None,
        last_remote_num: 0,
        last_remote_time: start,
        mux: Mux::new(Side::Server)?,
        ever_connected: false,
        last_input: 0,
        urgent: false,
    };
    let control = match control::Control::bind() {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("rosh-server: no control socket (attach disabled): {e}");
            None
        }
    };
    let command_name = opts.command.as_ref().map_or_else(
        || std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()),
        |c| {
            c.iter()
                .map(|a| a.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ")
        },
    );
    let network_timeout_ms = opts
        .network_timeout
        .map(|s| s * 1000)
        .or(opts.no_pty.then_some(PIPE_NETWORK_TIMEOUT));
    let signal_timeout_ms = opts.signal_timeout.map(|s| s * 1000);
    let finished_grace_ms = opts
        .finished_timeout
        .map_or(FINISHED_PIPE_GRACE, |s| s * 1000);

    loop {
        let now = sys::now_ms();
        let mut timeout = s.net.wait_time(now);
        let mut at_most = |t: u64| timeout = Some(timeout.map_or(t, |x| x.min(t)));
        if let Some(t) = s.terminal.wait_time(now) {
            at_most(t);
        }
        if s.net.remote_state_num() == 0 || s.net.shutdown_in_progress() {
            at_most(5000);
        }
        if let Some(limit) = network_timeout_ms {
            at_most(limit.saturating_sub(now - s.last_remote_time));
        }
        let finished =
            s.opts.no_pty && s.mux.execs_started > 0 && s.mux.execs_exited >= s.mux.execs_started;
        if finished {
            at_most(
                FINISHED_PIPE_GRACE
                    .saturating_sub(now - s.last_remote_time)
                    .max(100),
            );
        }

        let reading_pty = !s.net.shutdown_in_progress();
        let mux_keys = s.mux.poll_keys();
        let ready = {
            let mut fds = vec![
                (socket.as_fd(), true, false),
                (signals.wake.as_fd(), true, false),
            ];
            let has_pty = s.pty.is_some() && reading_pty;
            if let Some(p) = &s.pty
                && reading_pty
            {
                fds.push((p.master.as_fd(), true, !s.to_pty.is_empty()));
            } else {
                // Keep indices stable.
                fds.push((signals.wake.as_fd(), false, false));
            }
            let _ = has_pty;
            match &control {
                Some(c) => fds.push((c.listener.as_fd(), true, false)),
                None => fds.push((signals.wake.as_fd(), false, false)),
            }
            for &(k, r, w) in &mux_keys {
                if let Some(fd) = s.mux.fd(k) {
                    fds.push((fd, r, w));
                } else {
                    fds.push((signals.wake.as_fd(), false, false));
                }
            }
            sys::wait(&fds, timeout)?
        };
        let now = sys::now_ms();

        if ready[0].0 {
            s.receive(now);
        }
        if ready[1].0 {
            signals.drain();
        }
        if ready[2].0 {
            s.read_pty(now);
        }
        if ready[2].1 {
            s.write_pty();
        }
        if ready[3].0
            && let Some(c) = &control
        {
            let info = control::SessionInfo {
                pid: std::process::id(),
                idle_ms: now.saturating_sub(s.last_remote_time),
                command: command_name.clone(),
            };
            c.handle(&info, &mut || s.takeover(now));
        }
        for (&(k, _, _), &(r, w)) in mux_keys.iter().zip(&ready[4..]) {
            if r || w {
                s.mux.ready(k, r, w);
            }
        }
        s.publish_channel_events();
        // Writes queued this iteration (keystrokes, terminal replies).
        if !s.to_pty.is_empty() {
            s.write_pty();
        }

        if s.terminal.set_echo_ack(now) && !s.net.shutdown_in_progress() {
            s.net.set_current_state(s.terminal.clone());
        }

        let silent_for = now - s.last_remote_time;
        let finished =
            s.opts.no_pty && s.mux.execs_started > 0 && s.mux.execs_exited >= s.mux.execs_started;
        let mut idle_shutdown = network_timeout_ms.is_some_and(|l| silent_for >= l)
            || (finished && silent_for >= finished_grace_ms);
        if signals.take(SIGUSR1) && signal_timeout_ms.is_none_or(|l| silent_for >= l) {
            idle_shutdown = true;
        }
        if signals.take(SIGTERM) || signals.take(SIGINT) || idle_shutdown {
            if s.net.connection().remote_addr().is_some() && !s.net.shutdown_in_progress() {
                s.net.start_shutdown(now);
            } else {
                break;
            }
        }
        if s.net.shutdown_in_progress()
            && (s.net.shutdown_acknowledged() || s.net.shutdown_ack_timed_out(now))
        {
            break;
        }
        if s.net.counterparty_shutdown_ack_sent() {
            break;
        }
        if !s.ever_connected && now - start >= TIMEOUT_IF_NO_CLIENT {
            eprintln!(
                "rosh-server: no connection within {}s",
                TIMEOUT_IF_NO_CLIENT / 1000
            );
            break;
        }

        // Echoes and redraws in answer to keystrokes go out after 1 ms;
        // other output is collected for up to 8 ms (mosh always waits 8). A
        // change that is only a new echo ack waits up to 20 ms for output to
        // ride along with, instead of using up the frame and delaying the
        // next echo by a whole frame interval.
        let interactive = now.saturating_sub(s.last_input) < ECHO_WINDOW;
        s.net.set_send_delay(match (s.urgent, interactive) {
            (true, true) => 1,
            (true, false) => 8,
            (false, _) => 20,
        });
        if s.send(now) {
            s.urgent = false;
        }
        for _ in 0..4 {
            if !s.mux.has_outgoing() || !s.publish_channel_events() {
                break;
            }
            if s.send(now) {
                s.urgent = false;
            }
        }
    }

    if let Some(mut p) = s.pty.take() {
        drop(p.master); // hangs up the session
        let _ = p.child.try_wait();
    }
    Ok(())
}

impl Server<'_> {
    fn receive(&mut self, now: u64) {
        for sys::Datagram { data: d, from, ce } in sys::recv_all(self.socket, 1024) {
            match self.net.recv_ecn(&d, from, now, ce) {
                Ok(o) => {
                    if o.roamed {
                        eprintln!("rosh-server: client at {from}");
                    }
                }
                Err(e) => eprintln!("rosh-server: dropped packet from {from}: {e}"),
            }
        }
        if self.net.remote_state_num() == self.last_remote_num {
            return;
        }
        self.last_remote_num = self.net.remote_state_num();
        self.last_remote_time = now;
        self.ever_connected = true;
        let diff = self.net.take_remote_diff();
        let events = match UserStream::parse_diff(&diff) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("rosh-server: bad user stream: {e}");
                return;
            }
        };
        let mut had_input = false;
        let mut resized = None;
        for ev in &events {
            match ev {
                UserEvent::Bytes(b) => {
                    let bytes = self.terminal.act_user(b);
                    self.to_pty.extend(bytes);
                    had_input = true;
                    self.last_input = now;
                }
                UserEvent::Resize {
                    width,
                    height,
                    xpixel,
                    ypixel,
                } => {
                    if *width > 0 && *height > 0 {
                        resized = Some((*width, *height, *xpixel, *ypixel));
                    }
                }
                UserEvent::Capabilities(caps) => {
                    self.terminal
                        .fb_mut()
                        .set_kitty_graphics_capable(*caps & crate::user::CAP_KITTY_GRAPHICS != 0);
                }
                UserEvent::Channel(ev) => self.mux.handle(ev.clone()),
                UserEvent::Keepalive(ms) => self.net.set_ack_interval(u64::from(*ms)),
                UserEvent::Color { idx, value } => {
                    if value.len() < 64 {
                        self.terminal
                            .fb_mut()
                            .set_reported_color(usize::from(*idx), value.clone());
                    }
                }
            }
        }
        if let Some((w, h, xp, yp)) = resized {
            self.urgent = true;
            self.size = Some((w, h, xp, yp));
            self.terminal.resize(w.into(), h.into());
            self.terminal.fb_mut().set_pixel_size(xp, yp);
            if let Some(p) = &self.pty
                && let Err(e) = pty::resize(&p.master, w, h, xp, yp)
            {
                eprintln!("rosh-server: resize: {e}");
            }
        }
        if had_input || resized.is_some() {
            self.terminal
                .register_input_frame(self.last_remote_num, now);
            self.net.expedite();
        }
        if self.pty.is_none() && !self.opts.no_pty && !self.net.shutdown_in_progress() {
            let (w, h, xp, yp) = self.size.unwrap_or((80, 24, 0, 0));
            let mut env = session_env(self.opts);
            if let Some(sock) = self.mux.agent_socket() {
                env.push(("SSH_AUTH_SOCK".into(), sock.into()));
            }
            let cmd = pty::SessionCommand {
                argv: self.opts.command.clone(),
                env,
            };
            match pty::spawn(&cmd, w, h, xp, yp) {
                Ok(p) => self.pty = Some(p),
                Err(e) => {
                    let msg = format!("rosh-server: cannot start session: {e}\r\n");
                    self.terminal.act_host(msg.as_bytes());
                    // The final state travels with the shutdown request.
                    self.net.set_current_state(self.terminal.clone());
                    self.net.start_shutdown(now);
                }
            }
        }
        if !self.net.shutdown_in_progress() {
            self.net.set_current_state(self.terminal.clone());
        }
    }

    /// Hand the session to a new client: fresh key, fresh protocol state;
    /// the old client can no longer authenticate. Returns the connect line.
    fn takeover(&mut self, now: u64) -> Option<String> {
        if self.net.shutdown_in_progress() {
            return None;
        }
        let key = Key::generate().ok()?;
        let port = self.socket.local_addr().ok()?.port();
        self.terminal.reset_for_new_client();
        self.mux.reset_for_new_client();
        // The new client starts from a blank state; the first update is a
        // full redraw (plus recent scrollback).
        let mut net = Transport::new(
            Connection::new_server(&key),
            Complete::new(1, 1),
            UserStream::new(),
            now,
        );
        net.set_current_state(self.terminal.clone());
        self.net = net;
        self.last_remote_num = 0;
        self.last_remote_time = now;
        eprintln!("rosh-server: session handed to a new client");
        Some(format!("ROSH CONNECT {port} {}", key.to_base64()))
    }

    /// Queue channel events produced by the mux for the client, and forget
    /// the ones the client has acknowledged.
    fn publish_channel_events(&mut self) -> bool {
        let acked = self.net.acked_state().channel_end();
        self.terminal.trim_channel(acked);
        for w in self.mux.warnings.drain(..) {
            eprintln!("rosh-server: {w}");
        }
        if self.net.shutdown_in_progress() {
            return false;
        }
        let unsent = self
            .terminal
            .channel_bytes_since(self.net.last_sent_state().channel_end());
        let budget = self.net.stream_budget().saturating_sub(unsent);
        let evs = self.mux.take_outgoing_up_to(budget);
        if evs.is_empty() {
            return false;
        }
        for ev in evs {
            self.terminal.push_channel(ev);
        }
        // A stream is not a screen: every piece of it is wanted, as soon
        // as it can be had (governed by `cwnd` and pacing).
        self.net.expedite_stream();
        self.urgent = true;
        self.net.set_current_state(self.terminal.clone());
        true
    }

    fn read_pty(&mut self, now: u64) {
        let Some(p) = &self.pty else { return };
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0;
        let mut changed = false;
        let mut ended = false;
        while total < PTY_READ_BUDGET {
            match rustix::io::read(&p.master, &mut buf).map_err(io::Error::from) {
                Ok(0) => {
                    ended = true;
                    break;
                }
                Ok(n) => {
                    total += n;
                    let reply = self.terminal.act_host(&buf[..n]);
                    self.to_pty.extend(reply);
                    changed = true;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    // EIO: the session has exited.
                    ended = true;
                    break;
                }
            }
        }
        if changed {
            // Even when ending: the last output travels with the shutdown.
            self.net.set_current_state(self.terminal.clone());
            self.urgent = true;
        }
        if ended {
            self.net.start_shutdown(now);
        }
    }

    /// Non-blocking write of queued input. mosh writes user input with a
    /// blocking loop, which deadlocks when the application is itself
    /// blocked writing output that mosh is not reading (#1356: large
    /// pastes into vim). Here input waits in a queue while output keeps
    /// flowing.
    fn write_pty(&mut self) {
        let Some(p) = &self.pty else {
            return;
        };
        while !self.to_pty.is_empty() {
            let (a, _) = self.to_pty.as_slices();
            match rustix::io::write(&p.master, a) {
                Ok(0) => break,
                Ok(n) => {
                    self.to_pty.drain(..n);
                }
                Err(rustix::io::Errno::INTR) => {}
                Err(_) => break, // EAGAIN (full) or EIO (gone)
            }
        }
    }

    /// Returns whether anything was sent.
    fn send(&mut self, now: u64) -> bool {
        let datagrams = self.net.tick(now);
        let Some(addr) = self.net.connection().remote_addr() else {
            return false;
        };
        let sent = !datagrams.is_empty();
        for d in datagrams {
            if let Err(e) = self.socket.send_to(&d, addr)
                && sys::is_msgsize(&e)
            {
                self.net.connection_mut().shrink_datagram_size();
            }
        }
        sent
    }
}
