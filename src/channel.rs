//! Multiplexed reliable byte streams (port and agent forwarding) on SSP.
//!
//! SSP already carries an append-only, acknowledged, ordered log in each
//! direction (the client's input stream; the server's channel log in
//! `Complete`). Channel events ride in those logs, so they get reliability,
//! ordering, retransmission, encryption and roaming for free, without a
//! second transport. Each channel has a credit window: a side only reads
//! from its local socket while fewer than [`WINDOW`] bytes are unconsumed
//! by the peer's socket, which bounds memory on both ends and propagates
//! backpressure end to end.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use crate::wire::{Reader, WireError, WireResult, Writer};

/// Bytes a sender may have outstanding per channel.
pub const WINDOW: u64 = 1024 * 1024;
/// Largest data chunk per event.
const CHUNK: usize = 32 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Compile-time switch for event tracing (see [`trace`]).
const TRACING: bool = cfg!(debug_assertions);

/// What a newly opened channel connects to on the receiving side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `host:port`, resolved and connected by the receiver (`-L`).
    Tcp(String),
    /// A connection accepted on a remote listener (`-R`), by listen id.
    Remote(u64),
    /// The client's ssh agent.
    Agent,
    /// Run a command on the server with stdin/stdout as the stream
    /// (`rosh --pipe`).
    Exec(Vec<String>),
    /// The stderr of the exec channel `parent` (server to client).
    Stderr(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChanEvent {
    Open {
        id: u64,
        target: Target,
    },
    Data {
        id: u64,
        data: Arc<[u8]>,
    },
    /// No more data from the sender (half close).
    Eof {
        id: u64,
    },
    /// Abort the channel.
    Close {
        id: u64,
    },
    /// The receiver has written `consumed` bytes to its socket in total.
    Window {
        id: u64,
        consumed: u64,
    },
    /// Client asks the server to listen on `bind` (`-R`).
    Listen {
        listen_id: u64,
        bind: String,
    },
    /// Client asks the server to provide an ssh-agent socket.
    Agent,
    /// The command of exec channel `id` exited (128 + n for signal n).
    Exit {
        id: u64,
        code: u32,
    },
}

impl ChanEvent {
    pub fn write(&self, w: &mut Writer) {
        match self {
            Self::Open { id, target } => {
                w.u8(0).varint(*id);
                match target {
                    Target::Tcp(t) => w.u8(0).bytes(t.as_bytes()),
                    Target::Remote(l) => w.u8(1).varint(*l),
                    Target::Agent => w.u8(2),
                    Target::Exec(argv) => {
                        w.u8(3).varint(argv.len() as u64);
                        for a in argv {
                            w.bytes(a.as_bytes());
                        }
                        w
                    }
                    Target::Stderr(p) => w.u8(4).varint(*p),
                };
            }
            Self::Data { id, data } => {
                w.u8(1).varint(*id).bytes(data);
            }
            Self::Eof { id } => {
                w.u8(2).varint(*id);
            }
            Self::Close { id } => {
                w.u8(3).varint(*id);
            }
            Self::Window { id, consumed } => {
                w.u8(4).varint(*id).varint(*consumed);
            }
            Self::Listen { listen_id, bind } => {
                w.u8(5).varint(*listen_id).bytes(bind.as_bytes());
            }
            Self::Agent => {
                w.u8(6);
            }
            Self::Exit { id, code } => {
                w.u8(7).varint(*id).varint(u64::from(*code));
            }
        }
    }

    /// # Errors
    /// Fails on malformed input.
    pub fn read(r: &mut Reader<'_>) -> WireResult<Self> {
        let text =
            |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|_| WireError::Invalid("utf-8"));
        Ok(match r.u8()? {
            0 => {
                let id = r.varint()?;
                let target = match r.u8()? {
                    0 => Target::Tcp(text(r.bytes()?)?),
                    1 => Target::Remote(r.varint()?),
                    2 => Target::Agent,
                    3 => {
                        let n = r.varint()?;
                        if n > 4096 {
                            return Err(WireError::Invalid("argv too long"));
                        }
                        let mut argv = Vec::new();
                        for _ in 0..n {
                            argv.push(text(r.bytes()?)?);
                        }
                        Target::Exec(argv)
                    }
                    4 => Target::Stderr(r.varint()?),
                    _ => return Err(WireError::Invalid("channel target")),
                };
                Self::Open { id, target }
            }
            1 => Self::Data {
                id: r.varint()?,
                data: r.bytes()?.into(),
            },
            2 => Self::Eof { id: r.varint()? },
            3 => Self::Close { id: r.varint()? },
            4 => Self::Window {
                id: r.varint()?,
                consumed: r.varint()?,
            },
            5 => Self::Listen {
                listen_id: r.varint()?,
                bind: text(r.bytes()?)?,
            },
            6 => Self::Agent,
            7 => Self::Exit {
                id: r.varint()?,
                code: u32::try_from(r.varint()?).unwrap_or(255),
            },
            _ => return Err(WireError::Invalid("channel event")),
        })
    }

    /// Payload bytes (for accounting).
    #[must_use]
    pub fn data_len(&self) -> usize {
        match self {
            Self::Data { data, .. } => data.len(),
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Client,
    Server,
}

/// A port forwarding rule as given on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
    /// Address to listen on (`host:port`).
    pub bind: String,
    /// Address to connect to (`host:port`).
    pub target: String,
}

impl Forward {
    /// Parse ssh-style `[bind_address:]port:host:hostport` (IPv6 hosts in
    /// brackets).
    ///
    /// # Errors
    /// Returns a message on malformed specs.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut parts = Vec::new();
        let mut cur = String::new();
        let mut in_bracket = false;
        for c in spec.chars() {
            match c {
                '[' => in_bracket = true,
                ']' => in_bracket = false,
                ':' if !in_bracket => parts.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            }
        }
        parts.push(cur);
        let host = |h: &str| {
            if h.contains(':') {
                format!("[{h}]")
            } else {
                h.to_string()
            }
        };
        let port = |p: &str| {
            p.parse::<u16>()
                .map_err(|_| format!("bad port in {spec:?}"))
        };
        let bind_host = |b: &str| {
            if b.is_empty() || b == "*" {
                "0.0.0.0".to_string()
            } else {
                host(b)
            }
        };
        let is_path = |p: &str| p.starts_with('/');
        // ssh's forms, with unix socket paths allowed on either side.
        let (bind, target) = match parts.as_slice() {
            [l, t] if is_path(l) && is_path(t) => (l.clone(), t.clone()),
            [p, t] if is_path(t) => (format!("127.0.0.1:{}", port(p)?), t.clone()),
            [l, h, hp] if is_path(l) => (l.clone(), format!("{}:{}", host(h), port(hp)?)),
            [b, p, t] if is_path(t) => (format!("{}:{}", bind_host(b), port(p)?), t.clone()),
            [p, h, hp] => (
                format!("127.0.0.1:{}", port(p)?),
                format!("{}:{}", host(h), port(hp)?),
            ),
            [b, p, h, hp] => (
                format!("{}:{}", bind_host(b), port(p)?),
                format!("{}:{}", host(h), port(hp)?),
            ),
            _ => {
                return Err(format!(
                    "bad forward spec {spec:?} (want [bind:]port:host:hostport, or socket paths)"
                ));
            }
        };
        Ok(Self { bind, target })
    }
}

enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl Stream {
    fn fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Tcp(s) => s.as_fd(),
            Self::Unix(s) => s.as_fd(),
        }
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }
    fn shutdown_write(&self) {
        let _ = match self {
            Self::Tcp(s) => s.shutdown(Shutdown::Write),
            Self::Unix(s) => s.shutdown(Shutdown::Write),
        };
    }
    fn set_nonblocking(&self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => {
                let _ = s.set_nodelay(true);
                s.set_nonblocking(true)
            }
            Self::Unix(s) => s.set_nonblocking(true),
        }
    }
}

#[derive(Default)]
struct Chan {
    stream: Option<Stream>,
    out: VecDeque<u8>,
    sent_total: u64,
    peer_consumed: u64,
    written_total: u64,
    window_sent: u64,
    local_eof: bool,
    peer_eof: bool,
    shut_wr: bool,
    /// Server exec channel whose command has exited.
    exited: bool,
}

/// Results from helper threads.
enum Done {
    Connected(u64, io::Result<Stream>),
    Exited(u64, u32),
}

enum ListenSock {
    Tcp(TcpListener),
    Unix(UnixListener),
}

enum AcceptKind {
    /// Client `-L`: ask the server to connect to `target`.
    Local(String),
    /// Server `-R` listener.
    Remote(u64),
    /// Server agent socket.
    Agent,
}

struct Listener {
    sock: ListenSock,
    kind: AcceptKind,
    /// A unix socket file we created (removed when the listener goes, if it
    /// is still ours): held for its `Drop`.
    _path: Option<SocketFile>,
}

/// A unix socket file a listener created: its path, and which file it was.
/// Another listener on the same path (a later connection forwarding the same
/// socket, as with `StreamLocalBindUnlink`) replaces the file; the earlier
/// one then leaves the path alone when it goes, rather than removing the
/// later one's socket from under it.
struct SocketFile {
    path: PathBuf,
    id: (u64, u64),
}

impl SocketFile {
    fn at(path: PathBuf) -> io::Result<Self> {
        let id = file_id(&path)?;
        Ok(Self { path, id })
    }
}

fn file_id(path: &std::path::Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path)?;
    Ok((m.dev(), m.ino()))
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        if file_id(&self.path).is_ok_and(|id| id == self.id) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Listen on `addr`: `host:port`, or a unix socket path (a stale socket
/// file there is replaced, like ssh's `StreamLocalBindUnlink`).
fn listen_at(addr: &str) -> io::Result<(ListenSock, Option<SocketFile>)> {
    if addr.starts_with('/') {
        use std::os::unix::fs::FileTypeExt;
        let path = PathBuf::from(addr);
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket()) {
            let _ = std::fs::remove_file(&path);
        }
        let l = UnixListener::bind(&path)?;
        l.set_nonblocking(true)?;
        let file = SocketFile::at(path)?;
        Ok((ListenSock::Unix(l), Some(file)))
    } else {
        let l = TcpListener::bind(addr)?;
        l.set_nonblocking(true)?;
        Ok((ListenSock::Tcp(l), None))
    }
}

/// Identifies a pollable object of the mux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Wake,
    Listener(usize),
    Chan(u64),
}

pub struct Mux {
    side: Side,
    next_id: u64,
    chans: BTreeMap<u64, Chan>,
    listeners: Vec<Listener>,
    out: VecDeque<ChanEvent>,
    out_bytes: usize,
    wake_rx: UnixStream,
    wake_tx: UnixStream,
    done_tx: mpsc::Sender<Done>,
    done_rx: mpsc::Receiver<Done>,
    /// Server: number of exec channels started.
    pub execs_started: usize,
    /// Server: number of exec channels whose command exited.
    pub execs_exited: usize,
    /// Client: exit codes of exec channels.
    exit_codes: HashMap<u64, u32>,
    /// Client: thread copying exec output to stdout.
    stdout_thread: Option<std::thread::JoinHandle<()>>,
    /// Client: listen id -> local target for `-R`.
    remote_targets: HashMap<u64, String>,
    /// Client: our ssh agent socket.
    agent_path: Option<PathBuf>,
    /// Server: the agent socket we created (and its directory).
    agent_socket: Option<(PathBuf, PathBuf)>,
    /// Human-readable problems to show the user.
    pub warnings: Vec<String>,
}

impl Mux {
    /// # Errors
    /// Fails if the internal wakeup pipe cannot be created.
    pub fn new(side: Side) -> io::Result<Self> {
        let (wake_rx, wake_tx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        let (done_tx, done_rx) = mpsc::channel();
        Ok(Self {
            side,
            next_id: 0,
            chans: BTreeMap::new(),
            listeners: Vec::new(),
            out: VecDeque::new(),
            out_bytes: 0,
            wake_rx,
            wake_tx,
            done_tx,
            done_rx,
            execs_started: 0,
            execs_exited: 0,
            exit_codes: HashMap::new(),
            stdout_thread: None,
            remote_targets: HashMap::new(),
            agent_path: None,
            agent_socket: None,
            warnings: Vec::new(),
        })
    }

    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id * 2 + u64::from(self.side == Side::Server)
    }

    /// A new client took over: drop its predecessor's channels and remote
    /// listeners (keep the agent socket; the session's environment points
    /// at it).
    pub fn reset_for_new_client(&mut self) {
        self.chans.clear();
        self.out.clear();
        self.out_bytes = 0;
        self.remote_targets.clear();
        self.listeners
            .retain(|l| matches!(l.kind, AcceptKind::Agent));
    }

    fn push_out(&mut self, ev: ChanEvent) {
        self.out_bytes += ev.data_len();
        self.out.push_back(ev);
    }

    /// Whether outgoing channel events are waiting to be sent.
    #[must_use]
    pub fn has_outgoing(&self) -> bool {
        !self.out.is_empty()
    }

    /// Events to transmit to the peer.
    pub fn take_outgoing(&mut self) -> Vec<ChanEvent> {
        self.take_outgoing_up_to(usize::MAX)
    }

    /// Events to transmit to the peer, taking at most `budget` bytes of
    /// channel data so a stream does not build one oversized instruction.
    /// Window credits always go at once; other control events go in FIFO
    /// order while not blocked behind data.
    pub fn take_outgoing_up_to(&mut self, budget: usize) -> Vec<ChanEvent> {
        let mut taken = Vec::new();
        // Receive-window credits are for the opposite direction and must
        // never wait behind outgoing data.
        let mut i = 0;
        while i < self.out.len() {
            if matches!(self.out[i], ChanEvent::Window { .. }) {
                if let Some(ev) = self.out.remove(i) {
                    taken.push(ev);
                }
            } else {
                i += 1;
            }
        }
        let mut bytes = 0usize;
        while let Some(front) = self.out.front() {
            let len = front.data_len();
            if len == 0 {
                if let Some(ev) = self.out.pop_front() {
                    taken.push(ev);
                }
            } else if bytes + len <= budget {
                if let Some(ev) = self.out.pop_front() {
                    bytes += len;
                    self.out_bytes -= len;
                    taken.push(ev);
                }
            } else if bytes == 0 && budget > 0 {
                if let Some(ChanEvent::Data { id, data }) = self.out.pop_front() {
                    let head: Arc<[u8]> = data[..budget].into();
                    let tail: Arc<[u8]> = data[budget..].into();
                    self.out.push_front(ChanEvent::Data { id, data: tail });
                    self.out_bytes -= budget;
                    taken.push(ChanEvent::Data { id, data: head });
                }
                break;
            } else {
                break;
            }
        }
        if TRACING {
            for e in &taken {
                trace(self.side, &format!("out {e:?}"));
            }
        }
        taken
    }

    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.chans.is_empty() && self.listeners.is_empty()
    }

    /// Client `-L`: listen locally, forward connections via the server.
    ///
    /// # Errors
    /// Fails if the local address cannot be bound.
    pub fn add_local_forward(&mut self, f: &Forward) -> io::Result<()> {
        let (sock, path) = listen_at(&f.bind)?;
        self.listeners.push(Listener {
            sock,
            kind: AcceptKind::Local(f.target.clone()),
            _path: path,
        });
        Ok(())
    }

    /// Client `-R`: ask the server to listen, and connect here on accept.
    pub fn add_remote_forward(&mut self, f: &Forward) {
        self.next_id += 1;
        let listen_id = self.next_id;
        self.remote_targets.insert(listen_id, f.target.clone());
        self.push_out(ChanEvent::Listen {
            listen_id,
            bind: f.bind.clone(),
        });
    }

    /// Client `-A`: forward the agent at `path`.
    pub fn enable_agent(&mut self, path: PathBuf) {
        self.agent_path = Some(path);
        self.push_out(ChanEvent::Agent);
    }

    /// Client: run `argv` on the server, with this process's stdin and
    /// stdout as its stdin and stdout. Returns the channel id.
    ///
    /// # Errors
    /// Fails if the local socket pair cannot be created.
    pub fn open_exec(&mut self, argv: Vec<String>) -> io::Result<u64> {
        let (ours, theirs) = UnixStream::pair()?;
        let to_stdout = theirs.try_clone()?;
        std::thread::spawn(move || {
            let mut w = theirs;
            let _ = io::copy(&mut io::stdin(), &mut w);
            let _ = w.shutdown(Shutdown::Write);
        });
        self.stdout_thread = Some(std::thread::spawn(move || {
            let mut r = to_stdout;
            let mut out = io::stdout();
            let mut buf = [0u8; 32 * 1024];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 || out.write_all(&buf[..n]).is_err() {
                    break;
                }
                let _ = out.flush();
            }
        }));
        let stream = Stream::Unix(ours);
        stream.set_nonblocking()?;
        let id = self.new_id();
        self.chans.insert(
            id,
            Chan {
                stream: Some(stream),
                ..Chan::default()
            },
        );
        self.push_out(ChanEvent::Open {
            id,
            target: Target::Exec(argv),
        });
        Ok(id)
    }

    /// Client: exec channel `id` is over: the command exited and all of its
    /// output has been written to stdout. Returns the exit code.
    pub fn exec_finished(&mut self, id: u64) -> Option<u32> {
        let code = self.exit_code(id)?;
        let drained = self.chans.get(&id).is_none_or(|c| c.shut_wr);
        if !drained {
            return None;
        }
        if let Some(t) = self.stdout_thread.take() {
            let _ = t.join();
        }
        Some(code)
    }

    /// Client: the exit code of exec channel `id`, once known.
    #[must_use]
    pub fn exit_code(&self, id: u64) -> Option<u32> {
        self.exit_codes.get(&id).copied()
    }

    #[must_use]
    pub fn has_channel(&self, id: u64) -> bool {
        self.chans.contains_key(&id)
    }

    #[must_use]
    pub fn channel_count(&self) -> usize {
        self.chans.len()
    }

    /// Server: start `argv` for exec channel `id` (stdin/stdout on a socket
    /// pair, stderr on its own channel).
    fn spawn_exec(&mut self, id: u64, argv: &[String]) -> io::Result<()> {
        use std::process::{Command, Stdio};
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::other("empty command"))?;
        let (ours, theirs) = UnixStream::pair()?;
        let (err_ours, err_theirs) = UnixStream::pair()?;
        let mut cmd = Command::new(prog);
        cmd.args(args)
            .stdin(Stdio::from(std::os::fd::OwnedFd::from(theirs.try_clone()?)))
            .stdout(Stdio::from(std::os::fd::OwnedFd::from(theirs)))
            .stderr(Stdio::from(std::os::fd::OwnedFd::from(err_theirs)))
            .env_remove("ROSH_KEY");
        if let Some(sock) = self.agent_socket() {
            cmd.env("SSH_AUTH_SOCK", sock);
        } else {
            cmd.env_remove("SSH_AUTH_SOCK");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|h| std::path::Path::new(h).is_dir()) {
            cmd.current_dir(home);
        }
        let mut child = cmd.spawn()?;
        drop(cmd); // closes our copies of the child's ends
        self.execs_started += 1;
        let stream = Stream::Unix(ours);
        stream.set_nonblocking()?;
        self.chans.insert(
            id,
            Chan {
                stream: Some(stream),
                ..Chan::default()
            },
        );
        let err = Stream::Unix(err_ours);
        err.set_nonblocking()?;
        err.shutdown_write();
        let err_id = self.new_id();
        self.chans.insert(
            err_id,
            Chan {
                stream: Some(err),
                // Nothing flows to a command's stderr.
                peer_eof: true,
                shut_wr: true,
                ..Chan::default()
            },
        );
        self.push_out(ChanEvent::Open {
            id: err_id,
            target: Target::Stderr(id),
        });
        let tx = self.done_tx.clone();
        let wake = self.wake_tx.try_clone();
        std::thread::spawn(move || {
            use std::os::unix::process::ExitStatusExt;
            let code = match child.wait() {
                Ok(st) => st.code().map_or_else(
                    || 128 + st.signal().unwrap_or(0).unsigned_abs(),
                    i32::unsigned_abs,
                ),
                Err(_) => 255,
            };
            let _ = tx.send(Done::Exited(id, code));
            if let Ok(mut w) = wake {
                let _ = w.write(&[1]);
            }
        });
        Ok(())
    }

    /// Server: path of the agent socket for `SSH_AUTH_SOCK`, if requested.
    #[must_use]
    pub fn agent_socket(&self) -> Option<&PathBuf> {
        self.agent_socket.as_ref().map(|(sock, _)| sock)
    }

    /// Objects to poll: (key, want read, want write).
    #[must_use]
    pub fn poll_keys(&self) -> Vec<(Key, bool, bool)> {
        let mut keys = vec![(Key::Wake, true, false)];
        keys.extend((0..self.listeners.len()).map(|i| (Key::Listener(i), true, false)));
        for (&id, c) in &self.chans {
            if c.stream.is_some() {
                let want_read = !c.local_eof
                    && self.out_bytes < WINDOW as usize
                    && c.sent_total - c.peer_consumed < WINDOW;
                let want_write = !c.out.is_empty();
                if want_read || want_write {
                    keys.push((Key::Chan(id), want_read, want_write));
                }
            }
        }
        keys
    }

    /// The fd for a key returned by [`Mux::poll_keys`].
    #[must_use]
    pub fn fd(&self, key: Key) -> Option<BorrowedFd<'_>> {
        match key {
            Key::Wake => Some(self.wake_rx.as_fd()),
            Key::Listener(i) => self.listeners.get(i).map(|l| match &l.sock {
                ListenSock::Tcp(s) => s.as_fd(),
                ListenSock::Unix(s) => s.as_fd(),
            }),
            Key::Chan(id) => self
                .chans
                .get(&id)
                .and_then(|c| c.stream.as_ref())
                .map(Stream::fd),
        }
    }

    /// Handle readiness reported by `poll`.
    pub fn ready(&mut self, key: Key, readable: bool, writable: bool) {
        match key {
            Key::Wake => {
                if readable {
                    let mut b = [0u8; 64];
                    while matches!((&self.wake_rx).read(&mut b), Ok(n) if n > 0) {}
                    self.finish_connects();
                }
            }
            Key::Listener(i) => {
                if readable {
                    self.accept(i);
                }
            }
            Key::Chan(id) => {
                if writable {
                    self.flush(id);
                }
                if readable {
                    self.read_chan(id);
                }
            }
        }
    }

    fn accept(&mut self, i: usize) {
        loop {
            let Some(l) = self.listeners.get(i) else {
                return;
            };
            let stream = match &l.sock {
                ListenSock::Tcp(s) => s.accept().map(|(s, _)| Stream::Tcp(s)),
                ListenSock::Unix(s) => s.accept().map(|(s, _)| Stream::Unix(s)),
            };
            let Ok(stream) = stream else { return };
            if stream.set_nonblocking().is_err() {
                continue;
            }
            let target = match &l.kind {
                AcceptKind::Local(t) => Target::Tcp(t.clone()),
                AcceptKind::Remote(lid) => Target::Remote(*lid),
                AcceptKind::Agent => Target::Agent,
            };
            let id = self.new_id();
            self.chans.insert(
                id,
                Chan {
                    stream: Some(stream),
                    ..Chan::default()
                },
            );
            self.push_out(ChanEvent::Open { id, target });
        }
    }

    fn read_chan(&mut self, id: u64) {
        let mut buf = vec![0u8; CHUNK];
        loop {
            if self.out_bytes >= WINDOW as usize {
                break;
            }
            let Some(c) = self.chans.get_mut(&id) else {
                return;
            };
            if c.local_eof || c.sent_total - c.peer_consumed >= WINDOW {
                break;
            }
            let room = usize::try_from(WINDOW - (c.sent_total - c.peer_consumed))
                .unwrap_or(CHUNK)
                .min((WINDOW as usize).saturating_sub(self.out_bytes));
            let Some(s) = c.stream.as_mut() else { return };
            match s.read(&mut buf[..room.min(CHUNK)]) {
                Ok(0) => {
                    c.local_eof = true;
                    self.push_out(ChanEvent::Eof { id });
                }
                Ok(n) => {
                    c.sent_total += n as u64;
                    self.push_out(ChanEvent::Data {
                        id,
                        data: buf[..n].into(),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.abort(id);
                    return;
                }
            }
        }
        self.maybe_finish(id);
    }

    fn flush(&mut self, id: u64) {
        let Some(c) = self.chans.get_mut(&id) else {
            return;
        };
        let Some(s) = c.stream.as_mut() else { return };
        let mut failed = false;
        while !c.out.is_empty() {
            let (a, _) = c.out.as_slices();
            match s.write(a) {
                Ok(0) => break,
                Ok(n) => {
                    c.out.drain(..n);
                    c.written_total += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            self.abort(id);
            return;
        }
        let mut window_update = None;
        if c.written_total - c.window_sent >= WINDOW / 8
            || (c.out.is_empty() && c.written_total > c.window_sent)
        {
            c.window_sent = c.written_total;
            window_update = Some(c.written_total);
        }
        if c.out.is_empty() && c.peer_eof && !c.shut_wr {
            s.shutdown_write();
            c.shut_wr = true;
        }
        if let Some(consumed) = window_update {
            self.push_out(ChanEvent::Window { id, consumed });
        }
        self.maybe_finish(id);
    }

    fn maybe_finish(&mut self, id: u64) {
        if let Some(c) = self.chans.get(&id)
            && c.local_eof
            && (c.shut_wr || c.exited)
        {
            self.chans.remove(&id);
        }
    }

    fn abort(&mut self, id: u64) {
        if self.chans.remove(&id).is_some() {
            self.push_out(ChanEvent::Close { id });
        }
    }

    fn start_connect(&mut self, id: u64, f: impl FnOnce() -> io::Result<Stream> + Send + 'static) {
        self.chans.insert(id, Chan::default());
        let tx = self.done_tx.clone();
        let wake = self.wake_tx.try_clone();
        std::thread::spawn(move || {
            let r = f();
            let _ = tx.send(Done::Connected(id, r));
            if let Ok(mut w) = wake {
                let _ = w.write(&[1]);
            }
        });
    }

    fn finish_connects(&mut self) {
        while let Ok(done) = self.done_rx.try_recv() {
            let (id, r) = match done {
                Done::Connected(id, r) => (id, r),
                Done::Exited(id, code) => {
                    self.execs_exited += 1;
                    self.push_out(ChanEvent::Exit { id, code });
                    if let Some(c) = self.chans.get_mut(&id) {
                        c.exited = true;
                    }
                    self.maybe_finish(id);
                    continue;
                }
            };
            match r {
                Ok(s) if s.set_nonblocking().is_ok() => {
                    if let Some(c) = self.chans.get_mut(&id) {
                        c.stream = Some(s);
                        self.flush(id);
                    }
                }
                Ok(_) | Err(_) => {
                    if let Err(e) = r {
                        self.warnings.push(format!("forwarding: {e}"));
                    }
                    self.abort(id);
                }
            }
        }
    }

    /// Handle an event from the peer.
    pub fn handle(&mut self, ev: ChanEvent) {
        if TRACING {
            trace(self.side, &format!("in {ev:?}"));
        }
        match ev {
            ChanEvent::Open { id, target } => {
                if self.chans.contains_key(&id) {
                    return;
                }
                match (self.side, target) {
                    (Side::Server, Target::Tcp(t)) => {
                        self.start_connect(id, move || connect_target(&t))
                    }
                    (Side::Client, Target::Remote(lid)) => {
                        match self.remote_targets.get(&lid).cloned() {
                            Some(t) => self.start_connect(id, move || connect_target(&t)),
                            None => self.push_out(ChanEvent::Close { id }),
                        }
                    }
                    (Side::Client, Target::Agent) => match self.agent_path.clone() {
                        Some(p) => {
                            self.start_connect(id, move || UnixStream::connect(p).map(Stream::Unix))
                        }
                        None => self.push_out(ChanEvent::Close { id }),
                    },
                    (Side::Server, Target::Exec(argv)) => {
                        if let Err(e) = self.spawn_exec(id, &argv) {
                            self.warnings.push(format!("cannot run {argv:?}: {e}"));
                            self.push_out(ChanEvent::Exit { id, code: 127 });
                            self.push_out(ChanEvent::Close { id });
                        }
                    }
                    (Side::Client, Target::Stderr(_)) => match UnixStream::pair() {
                        Ok((ours, theirs)) => {
                            std::thread::spawn(move || {
                                let mut r = theirs;
                                let _ = io::copy(&mut r, &mut io::stderr());
                            });
                            let stream = Stream::Unix(ours);
                            if stream.set_nonblocking().is_ok() {
                                self.chans.insert(
                                    id,
                                    Chan {
                                        stream: Some(stream),
                                        local_eof: true,
                                        ..Chan::default()
                                    },
                                );
                            }
                        }
                        Err(_) => self.push_out(ChanEvent::Close { id }),
                    },
                    _ => self.push_out(ChanEvent::Close { id }),
                }
            }
            ChanEvent::Exit { id, code } => {
                self.exit_codes.insert(id, code);
            }
            ChanEvent::Data { id, data } => {
                if let Some(c) = self.chans.get_mut(&id) {
                    c.out.extend(data.iter());
                    self.flush(id);
                }
            }
            ChanEvent::Eof { id } => {
                if let Some(c) = self.chans.get_mut(&id) {
                    c.peer_eof = true;
                    self.flush(id);
                }
            }
            ChanEvent::Close { id } => {
                self.chans.remove(&id);
            }
            ChanEvent::Window { id, consumed } => {
                if let Some(c) = self.chans.get_mut(&id) {
                    c.peer_consumed = c.peer_consumed.max(consumed.min(c.sent_total));
                }
            }
            ChanEvent::Listen { listen_id, bind } => {
                if self.side != Side::Server {
                    return;
                }
                match listen_at(&bind) {
                    Ok((sock, path)) => self.listeners.push(Listener {
                        sock,
                        kind: AcceptKind::Remote(listen_id),
                        _path: path,
                    }),
                    Err(e) => self.warnings.push(format!("cannot listen on {bind}: {e}")),
                }
            }
            ChanEvent::Agent => {
                if self.side == Side::Server && self.agent_socket.is_none() {
                    match create_agent_socket() {
                        Ok((l, sock, dir)) => {
                            self.listeners.push(Listener {
                                sock: ListenSock::Unix(l),
                                kind: AcceptKind::Agent,
                                // Removed with its directory, in Mux::drop.
                                _path: None,
                            });
                            self.agent_socket = Some((sock, dir));
                        }
                        Err(e) => self.warnings.push(format!("agent forwarding: {e}")),
                    }
                }
            }
        }
    }
}

impl Drop for Mux {
    fn drop(&mut self) {
        if let Some((sock, dir)) = &self.agent_socket {
            let _ = std::fs::remove_file(sock);
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// Connect to `host:port` or a unix socket path.
fn connect_target(target: &str) -> io::Result<Stream> {
    if target.starts_with('/') {
        return UnixStream::connect(target).map(Stream::Unix);
    }
    let mut last = io::Error::other(format!("cannot resolve {target}"));
    for addr in target.to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => return Ok(Stream::Tcp(s)),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// A private directory with a listening agent socket in it, under
/// `$XDG_RUNTIME_DIR` if usable, else the temporary directory.
fn create_agent_socket() -> io::Result<(UnixListener, PathBuf, PathBuf)> {
    let mut bases: Vec<PathBuf> = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .into_iter()
        .collect();
    bases.push(std::env::temp_dir());
    let mut last = io::Error::other("no directory for the agent socket");
    for base in bases {
        match agent_socket_in(&base) {
            Ok(r) => return Ok(r),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn agent_socket_in(base: &std::path::Path) -> io::Result<(UnixListener, PathBuf, PathBuf)> {
    use std::os::unix::fs::DirBuilderExt;
    let mut rnd = [0u8; 6];
    crate::crypto::random_bytes(&mut rnd);
    let tag: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let dir = base.join(format!("rosh-{}-{tag}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let sock = dir.join("agent.sock");
    let l = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            let _ = std::fs::remove_dir(&dir);
            return Err(e);
        }
    };
    l.set_nonblocking(true)?;
    Ok((l, sock, dir))
}

/// Debug tracing of channel events to `$ROSH_TRACE_DIR/{Client,Server}.log`.
fn trace(side: Side, msg: &str) {
    static DIR: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();
    let Some(dir) = DIR.get_or_init(|| std::env::var_os("ROSH_TRACE_DIR")) else {
        return;
    };
    use std::io::Write as _;
    let path = std::path::Path::new(dir).join(format!("{side:?}.log"));
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let msg: String = msg.chars().take(200).collect();
        let _ = writeln!(f, "{msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_unix_socket_is_left_to_its_new_listener() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("rosh-socket-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("agent.sock");
        let addr = path.to_str().ok_or_else(|| io::Error::other("path"))?;
        let (first_sock, first_file) = listen_at(addr)?;
        // A later connection forwards the same socket: it takes the path.
        let (second_sock, second_file) = listen_at(addr)?;
        // The first one goes: the second's socket stays, and answers.
        drop((first_sock, first_file));
        assert!(path.exists(), "the later listener's socket was removed");
        assert!(UnixStream::connect(&path).is_ok());
        // The second one goes: its socket goes with it.
        drop((second_sock, second_file));
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir)
    }

    #[test]
    fn forward_specs() {
        assert_eq!(
            Forward::parse("8080:localhost:80"),
            Ok(Forward {
                bind: "127.0.0.1:8080".into(),
                target: "localhost:80".into()
            })
        );
        assert_eq!(
            Forward::parse("*:8080:[::1]:80"),
            Ok(Forward {
                bind: "0.0.0.0:8080".into(),
                target: "[::1]:80".into()
            })
        );
        assert!(Forward::parse("8080:x").is_err());
        // Unix sockets, as in ssh.
        assert_eq!(
            Forward::parse("/r/agent.sock:/l/agent.sock"),
            Ok(Forward {
                bind: "/r/agent.sock".into(),
                target: "/l/agent.sock".into()
            })
        );
        assert_eq!(
            Forward::parse("9000:/l/x.sock").map(|f| f.bind),
            Ok("127.0.0.1:9000".into())
        );
        assert_eq!(
            Forward::parse("/r/x.sock:localhost:80").map(|f| f.target),
            Ok("localhost:80".into())
        );
    }

    #[test]
    fn event_roundtrip() {
        let evs = [
            ChanEvent::Open {
                id: 4,
                target: Target::Tcp("a:1".into()),
            },
            ChanEvent::Open {
                id: 5,
                target: Target::Remote(2),
            },
            ChanEvent::Data {
                id: 4,
                data: Arc::from(&b"xyz"[..]),
            },
            ChanEvent::Eof { id: 4 },
            ChanEvent::Close { id: 4 },
            ChanEvent::Window {
                id: 4,
                consumed: 99,
            },
            ChanEvent::Listen {
                listen_id: 1,
                bind: "127.0.0.1:9".into(),
            },
            ChanEvent::Agent,
        ];
        let mut w = Writer::new();
        for e in &evs {
            e.write(&mut w);
        }
        let buf = w.finish();
        let mut r = Reader::new(&buf);
        for e in &evs {
            assert_eq!(&ChanEvent::read(&mut r).expect("read"), e);
        }
        assert!(r.is_empty());
    }
}
