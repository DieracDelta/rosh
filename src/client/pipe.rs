//! `rosh --pipe`: run a command on the server with no terminal, its stdin
//! and stdout connected to ours (like `ssh host -- command` without a tty),
//! over SSP. The stream survives sleep, roaming and outages; the exit code
//! is passed through.

use std::net::SocketAddr;
use std::os::fd::AsFd;

use crate::err::{Error, Result};

use super::{ClientOptions, Sockets};
use crate::channel::{Mux, Side};
use crate::crypto::Key;
use crate::network::connection::Connection;
use crate::network::transport::{Transport, TransportError};
use crate::sys;
use crate::terminal::Complete;
use crate::user::UserStream;
use crate::wire::WireError;

/// Give up if the server cannot be reached at all for this long at start.
const CONNECT_TIMEOUT: u64 = 15_000;
/// Give up once the server has been silent this long while this machine was
/// awake (`sys::now_ms` does not count sleep), though it answered before:
/// it heartbeats every few seconds, so it is gone (a `--pipe` session ends
/// after a day without its client, server/mod.rs) or out of reach. The
/// program running this connects again, rather than waiting on nothing.
/// `ROSH_PIPE_SILENCE_TMOUT` (seconds) changes it.
const SILENCE_TIMEOUT: u64 = 120_000;

/// Run `argv` on the server. Returns the command's exit code.
///
/// # Errors
/// Fails if the network cannot be set up.
pub fn run(
    key: &Key,
    servers: Vec<SocketAddr>,
    argv: Vec<String>,
    opts: &ClientOptions,
) -> Result<u32> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let signals = sys::Signals::new(&[SIGTERM, SIGINT, SIGHUP])?;
    let now = sys::now_ms();
    let server = *servers
        .first()
        .ok_or_else(|| Error::msg("no server address"))?;
    let mut conn = Connection::new_client(key, server);
    if let Some(sz) = opts.datagram_size {
        conn.set_datagram_size(sz);
    }
    let mut net = Transport::new(conn, UserStream::new(), Complete::new(1, 1), now);
    net.set_send_delay(0);

    let mut mux = Mux::new(Side::Client)?;
    for f in &opts.local_forwards {
        mux.add_local_forward(f)?;
    }
    for f in &opts.remote_forwards {
        mux.add_remote_forward(f);
    }
    if opts.agent
        && let Some(p) = std::env::var_os("SSH_AUTH_SOCK")
    {
        mux.enable_agent(p.into());
    }
    let exec = mux.open_exec(argv)?;
    for ev in mux.take_outgoing() {
        net.current_state_mut().push_channel(ev);
    }
    let mut sockets = Sockets::new(servers, now)?;
    let mut consumed = 0;
    let start = now;
    let mut result = None;
    let mut last_heard = now;
    let silence_timeout = std::env::var("ROSH_PIPE_SILENCE_TMOUT")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .map_or(SILENCE_TIMEOUT, |s| s * 1000);

    loop {
        let now = sys::now_ms();
        let mut timeout = net.wait_time(now);
        if net.remote_state_num() == 0 {
            timeout = Some(timeout.map_or(250, |t| t.min(250)));
        }
        // Wake to notice a server gone silent.
        timeout = Some(timeout.map_or(1000, |t| t.min(1000)));
        let keys = mux.poll_keys();
        let nsock = sockets.socks.len();
        let ready = {
            let mut fds: Vec<(std::os::fd::BorrowedFd<'_>, bool, bool)> = sockets
                .socks
                .iter()
                .map(|s| (s.as_fd(), true, false))
                .collect();
            fds.push((signals.wake.as_fd(), true, false));
            for &(k, r, w) in &keys {
                match mux.fd(k) {
                    Some(fd) => fds.push((fd, r, w)),
                    None => fds.push((signals.wake.as_fd(), false, false)),
                }
            }
            sys::wait(&fds, timeout)?
        };
        let now = sys::now_ms();

        if ready[..nsock].iter().any(|r| r.0) {
            for sock in &sockets.socks {
                for d in sys::recv_all(sock, 1024) {
                    match net.recv_ecn(&d.data, d.from, now, d.ce) {
                        Ok(_) => last_heard = now,
                        Err(TransportError::Wire(WireError::Version(theirs))) => {
                            // Nothing it sends can be read, nor anything
                            // we send.
                            eprintln!(
                                "rosh: {server} speaks version {theirs} of the protocol and this client version {}",
                                crate::network::fragment::PROTOCOL_VERSION
                            );
                            return Ok(255);
                        }
                        Err(_) => {}
                    }
                }
            }
            let state = &net.latest_remote().state;
            let (_, evs) = state.channel_since(consumed);
            consumed = state.channel_end();
            for ev in evs {
                mux.handle(ev);
            }
            net.rationalize_remote();
        }
        if ready[nsock].0 {
            signals.drain();
        }
        for (&(k, _, _), &(r, w)) in keys.iter().zip(&ready[nsock + 1..]) {
            if r || w {
                mux.ready(k, r, w);
            }
        }
        for w in mux.warnings.drain(..) {
            eprintln!("rosh: {w}");
        }
        if !net.shutdown_in_progress() {
            let unsent = net
                .current_state()
                .channel_bytes_since(net.last_sent_state().end());
            let budget = net.stream_budget().saturating_sub(unsent);
            let evs = mux.take_outgoing_up_to(budget);
            if !evs.is_empty() {
                for ev in evs {
                    net.current_state_mut().push_channel(ev);
                }
                net.expedite_stream();
            }
        }

        if result.is_none()
            && let Some(code) = mux.exec_finished(exec)
        {
            result = Some(code);
            net.start_shutdown(now);
        }
        let interrupted = signals.take(SIGTERM) || signals.take(SIGINT) || signals.take(SIGHUP);
        if interrupted && !net.shutdown_in_progress() {
            result = Some(130);
            net.start_shutdown(now);
        }
        if net.shutdown_in_progress()
            && (net.shutdown_acknowledged() || net.shutdown_ack_timed_out(now))
        {
            break;
        }
        if net.counterparty_shutdown_ack_sent() {
            break;
        }
        if net.remote_state_num() == 0 && now - start > CONNECT_TIMEOUT {
            eprintln!("rosh: no response from {server}");
            return Ok(255);
        }
        if net.remote_state_num() > 0 && now - last_heard > silence_timeout {
            eprintln!("rosh: {server} stopped answering");
            return Ok(255);
        }

        if let Some(addr) =
            sockets.maintain(now, net.sent_state_acked_timestamp(), net.ack_interval())
        {
            net.connection_mut().set_remote(addr);
        }
        for step in 0..5 {
            if step > 0 {
                if net.shutdown_in_progress() || !mux.has_outgoing() {
                    break;
                }
                let unsent = net
                    .current_state()
                    .channel_bytes_since(net.last_sent_state().end());
                let budget = net.stream_budget().saturating_sub(unsent);
                let evs = mux.take_outgoing_up_to(budget);
                if evs.is_empty() {
                    break;
                }
                for ev in evs {
                    net.current_state_mut().push_channel(ev);
                }
                net.expedite_stream();
            }
            let datagrams = net.tick(now);
            if let Some(addr) = net.connection().remote_addr() {
                for d in datagrams {
                    if let Err(e) = sockets.newest().send_to(&d, addr)
                        && sys::is_msgsize(&e)
                    {
                        net.connection_mut().shrink_datagram_size();
                    }
                }
            }
        }
    }
    // The server may end the session first (command exited); make sure all
    // output is out.
    if result.is_none() {
        result = mux.exec_finished(exec).or(Some(255));
    }
    Ok(result.unwrap_or(255))
}
