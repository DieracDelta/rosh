//! Small OS helpers: monotonic clock, signals, sockets, ptys.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rustix::net::{AddressFamily, SocketType, ipproto, sockopt};

/// Milliseconds on a monotonic clock (since first use).
#[must_use]
pub fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// A set of signals delivered as flags plus a wakeup fd for `poll`.
pub struct Signals {
    pub wake: UnixStream,
    flags: Vec<(i32, Arc<AtomicBool>)>,
}

impl Signals {
    /// # Errors
    /// Fails if handlers cannot be installed.
    pub fn new(signals: &[i32]) -> io::Result<Self> {
        let (read, write) = UnixStream::pair()?;
        read.set_nonblocking(true)?;
        write.set_nonblocking(true)?;
        let mut flags = Vec::new();
        for &s in signals {
            let flag = Arc::new(AtomicBool::new(false));
            signal_hook::flag::register(s, flag.clone())?;
            signal_hook::low_level::pipe::register(s, write.try_clone()?)?;
            flags.push((s, flag));
        }
        Ok(Self { wake: read, flags })
    }

    /// Returns and clears whether `sig` arrived.
    pub fn take(&self, sig: i32) -> bool {
        self.flags
            .iter()
            .find(|(s, _)| *s == sig)
            .is_some_and(|(_, f)| f.swap(false, Ordering::SeqCst))
    }

    /// Drain the wakeup pipe.
    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        while matches!(io::Read::read(&mut &self.wake, &mut buf), Ok(n) if n > 0) {}
    }
}

/// Wait for readiness. `fds` are (fd, want read, want write); returns
/// (readable, writable) per fd. Interrupted waits return no events.
///
/// # Errors
/// Propagates unexpected `poll` failures.
#[cfg(not(target_vendor = "apple"))]
pub fn wait(
    fds: &[(std::os::fd::BorrowedFd<'_>, bool, bool)],
    timeout_ms: Option<u64>,
) -> io::Result<Vec<(bool, bool)>> {
    use rustix::event::{PollFd, PollFlags, poll};
    let mut pfds: Vec<PollFd<'_>> = fds
        .iter()
        .map(|(fd, r, w)| {
            let mut flags = PollFlags::empty();
            if *r {
                flags |= PollFlags::IN;
            }
            if *w {
                flags |= PollFlags::OUT;
            }
            PollFd::from_borrowed_fd(*fd, flags)
        })
        .collect();
    let ts = timeout_ms.map(|ms| rustix::event::Timespec {
        tv_sec: i64::try_from(ms / 1000).unwrap_or(i64::MAX),
        // c_long: 32 bits on 32-bit targets such as MIPS32, 64 elsewhere.
        tv_nsec: rustix::event::Nsecs::try_from((ms % 1000) * 1_000_000).unwrap_or(0),
    });
    match poll(&mut pfds, ts.as_ref()) {
        Ok(_) => {}
        Err(rustix::io::Errno::INTR) => return Ok(vec![(false, false); fds.len()]),
        Err(e) => return Err(e.into()),
    }
    Ok(pfds
        .iter()
        .zip(fds)
        .map(|(p, (_, r, w))| {
            let ev = p.revents();
            let bad = ev.intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL);
            (
                *r && (ev.contains(PollFlags::IN) || bad),
                *w && (ev.contains(PollFlags::OUT) || bad),
            )
        })
        .collect())
}

/// Wait for readiness (see the other `wait`). macOS's `poll` does not
/// support devices, so it fails on terminals and ptys: use `select`.
///
/// # Errors
/// Propagates unexpected `select` failures, and descriptors beyond
/// `FD_SETSIZE`.
#[cfg(target_vendor = "apple")]
pub fn wait(
    fds: &[(std::os::fd::BorrowedFd<'_>, bool, bool)],
    timeout_ms: Option<u64>,
) -> io::Result<Vec<(bool, bool)>> {
    wait_select(fds, timeout_ms)
}

/// `wait` with `select` (built everywhere for its tests).
#[cfg(any(target_vendor = "apple", test))]
fn wait_select(
    fds: &[(std::os::fd::BorrowedFd<'_>, bool, bool)],
    timeout_ms: Option<u64>,
) -> io::Result<Vec<(bool, bool)>> {
    use nix::sys::select::{FdSet, select};
    use nix::sys::time::TimeVal;
    use std::os::fd::AsRawFd;
    const FD_SETSIZE: i32 = 1024;
    if fds.iter().any(|(fd, _, _)| fd.as_raw_fd() >= FD_SETSIZE) {
        return Err(io::Error::other("file descriptor beyond FD_SETSIZE"));
    }
    let mut read = FdSet::new();
    let mut write = FdSet::new();
    for (fd, r, w) in fds {
        if *r {
            read.insert(*fd);
        }
        if *w {
            write.insert(*fd);
        }
    }
    let mut tv = timeout_ms.map(|ms| {
        // time_t and suseconds_t differ in width between platforms.
        TimeVal::new(
            (ms / 1000).try_into().unwrap_or(i32::MAX.into()),
            ((ms % 1000) * 1000).try_into().unwrap_or(0),
        )
    });
    match select(None, &mut read, &mut write, None, tv.as_mut()) {
        Ok(_) => {}
        Err(nix::errno::Errno::EINTR) => return Ok(vec![(false, false); fds.len()]),
        Err(e) => return Err(e.into()),
    }
    Ok(fds
        .iter()
        .map(|(fd, r, w)| (*r && read.contains(*fd), *w && write.contains(*fd)))
        .collect())
}

/// Bind a UDP socket to `ip` (default: dual-stack any) on the first free
/// port in `low..=high`.
///
/// # Errors
/// Fails if no port in the range can be bound.
pub fn bind_udp(ip: Option<std::net::IpAddr>, low: u16, high: u16) -> io::Result<UdpSocket> {
    let candidates: Vec<std::net::IpAddr> = match ip {
        Some(ip) => vec![ip],
        None => vec![
            std::net::Ipv6Addr::UNSPECIFIED.into(),
            std::net::Ipv4Addr::UNSPECIFIED.into(),
        ],
    };
    let mut last_err = io::Error::other("no ports to try");
    for ip in candidates {
        let family = if ip.is_ipv6() {
            AddressFamily::INET6
        } else {
            AddressFamily::INET
        };
        let fd = match rustix::net::socket(family, SocketType::DGRAM, Some(ipproto::UDP)) {
            Ok(fd) => fd,
            Err(e) => {
                last_err = e.into();
                continue;
            }
        };
        if ip.is_ipv6() && ip.is_unspecified() {
            let _ = sockopt::set_ipv6_v6only(&fd, false);
        }
        let dual_stack = ip.is_ipv6() && ip.is_unspecified();
        for port in low..=high {
            // macOS (BSD) lets `[::]:port` bind even while another process
            // holds the port for IPv4; IPv4 datagrams then go to that process
            // (say, a mosh-server on 60001), never to us. Linux refuses the
            // bind. Skip such ports everywhere: probe IPv4 first.
            if dual_stack && !ipv4_port_free(port) {
                last_err = io::Error::from(io::ErrorKind::AddrInUse);
                continue;
            }
            match rustix::net::bind(&fd, &SocketAddr::new(ip, port)) {
                Ok(()) => {
                    let sock = UdpSocket::from(fd);
                    sock.set_nonblocking(true)?;
                    enable_ecn(&sock);
                    return Ok(sock);
                }
                Err(e) => last_err = e.into(),
            }
        }
    }
    Err(last_err)
}

/// Whether no socket holds UDP `port` for IPv4 (on any address).
fn ipv4_port_free(port: u16) -> bool {
    std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).is_ok()
}

/// Is this a "datagram too large" send error?
#[must_use]
pub fn is_msgsize(e: &io::Error) -> bool {
    e.raw_os_error() == Some(rustix::io::Errno::MSGSIZE.raw_os_error())
}

/// ECN codepoints (the low two bits of the TOS / traffic class byte).
const ECN_ECT0: i32 = 0b10;
#[cfg(target_os = "linux")]
const ECN_CE: u8 = 0b11;

/// Mark our datagrams ECN-capable (ECT(0)) and ask for each received
/// datagram's ECN bits, so routers with active queue management can tell
/// us about congestion before they drop (see [`Datagram::ce`]). Best
/// effort: a socket that refuses still works without ECN.
pub fn enable_ecn(sock: &UdpSocket) {
    #[cfg(target_os = "linux")]
    {
        use nix::sys::socket::{setsockopt, sockopt as nso};
        // A dual-stack IPv6 socket carries IPv4 too: set both families.
        let _ = setsockopt(sock, nso::Ipv4Tos, &ECN_ECT0);
        let _ = setsockopt(sock, nso::IpRecvTos, &true);
        let _ = setsockopt(sock, nso::Ipv6TClass, &ECN_ECT0);
        let _ = setsockopt(sock, nso::Ipv6RecvTClass, &true);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (sock, ECN_ECT0);
}

/// One received datagram.
pub struct Datagram {
    pub data: Vec<u8>,
    pub from: SocketAddr,
    /// A router on the way marked it Congestion Experienced.
    pub ce: bool,
}

/// Receive one datagram, with its ECN bits where the OS reports them.
#[cfg(target_os = "linux")]
fn recv_one(sock: &UdpSocket, buf: &mut [u8]) -> io::Result<(usize, SocketAddr, bool)> {
    use nix::sys::socket::{ControlMessageOwned, MsgFlags, SockaddrStorage, recvmsg};
    use std::os::fd::AsRawFd;
    let mut iov = [io::IoSliceMut::new(buf)];
    // Room for one IP_TOS (a byte) or IPV6_TCLASS (an int) message.
    let mut cmsg = nix::cmsg_space!(i32);
    let msg = recvmsg::<SockaddrStorage>(
        sock.as_raw_fd(),
        &mut iov,
        Some(&mut cmsg),
        MsgFlags::empty(),
    )?;
    let mut ecn = 0u8;
    if let Ok(cmsgs) = msg.cmsgs() {
        for c in cmsgs {
            match c {
                ControlMessageOwned::Ipv4Tos(tos) => ecn = tos & 0b11,
                ControlMessageOwned::Ipv6TClass(tc) => ecn = (tc & 0b11) as u8,
                _ => {}
            }
        }
    }
    let from = msg
        .address
        .as_ref()
        .and_then(|a| {
            a.as_sockaddr_in()
                .map(|v4| SocketAddr::V4((*v4).into()))
                .or_else(|| a.as_sockaddr_in6().map(|v6| SocketAddr::V6((*v6).into())))
        })
        .ok_or_else(|| io::Error::other("datagram without a source address"))?;
    Ok((msg.bytes, from, ecn == ECN_CE))
}

#[cfg(not(target_os = "linux"))]
fn recv_one(sock: &UdpSocket, buf: &mut [u8]) -> io::Result<(usize, SocketAddr, bool)> {
    sock.recv_from(buf).map(|(n, from)| (n, from, false))
}

/// Receive all pending datagrams from a non-blocking socket.
pub fn recv_all(sock: &UdpSocket, limit: usize) -> Vec<Datagram> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; crate::network::connection::RECEIVE_MTU + 1];
    while out.len() < limit {
        match recv_one(sock, &mut buf) {
            Ok((n, from, ce)) if n <= crate::network::connection::RECEIVE_MTU => {
                out.push(Datagram {
                    data: buf[..n].to_vec(),
                    from,
                    ce,
                });
            }
            Ok(_) => {} // oversize: not ours
            Err(_) => break,
        }
    }
    out
}

pub fn set_nonblocking(fd: impl AsFd) -> io::Result<()> {
    let flags = rustix::fs::fcntl_getfl(&fd)?;
    rustix::fs::fcntl_setfl(&fd, flags | rustix::fs::OFlags::NONBLOCK)?;
    Ok(())
}

/// Open `/dev/null` for reading and writing.
///
/// # Errors
/// Fails if `/dev/null` cannot be opened.
pub fn dev_null() -> io::Result<OwnedFd> {
    Ok(rustix::fs::open(
        "/dev/null",
        rustix::fs::OFlags::RDWR | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsFd;

    #[test]
    fn a_port_held_for_ipv4_elsewhere_is_skipped() {
        // Another process (say, a mosh-server) has the port for IPv4 only.
        // Find two adjacent free ports, then hold the first for IPv4.
        let (held, port) = (0..50)
            .find_map(|_| {
                let held = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
                let port = held.local_addr().ok()?.port();
                let next = port.checked_add(1)?;
                std::net::UdpSocket::bind(("0.0.0.0", next)).ok()?;
                Some((held, port))
            })
            .expect("two adjacent free ports");
        let sock = bind_udp(None, port, port + 1).expect("bind");
        assert_eq!(sock.local_addr().expect("addr").port(), port + 1);
        assert!(bind_udp(None, port, port).is_err(), "only the held port");
        drop(held);
    }

    #[test]
    fn select_wait_reports_readiness_and_times_out() {
        let (mut a, b) = UnixStream::pair().expect("pair");
        let fds = [(b.as_fd(), true, false), (a.as_fd(), false, true)];
        // Nothing to read yet; the other end is writable.
        assert_eq!(
            wait_select(&fds, Some(10)).expect("wait"),
            vec![(false, false), (false, true)]
        );
        a.write_all(b"x").expect("write");
        let fds = [(b.as_fd(), true, false)];
        assert_eq!(
            wait_select(&fds, Some(1000)).expect("wait"),
            vec![(true, false)]
        );
        // A timeout with nothing ready returns no events.
        let (_c, d) = UnixStream::pair().expect("pair");
        let fds = [(d.as_fd(), true, false)];
        assert_eq!(
            wait_select(&fds, Some(5)).expect("wait"),
            vec![(false, false)]
        );
    }
}
