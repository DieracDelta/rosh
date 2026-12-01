//! End-to-end tests against the real `rosh-server` binary (pty, daemon,
//! UDP), driven by a headless client built from the library.

use std::net::{SocketAddr, UdpSocket};
use std::process::Command;
use std::time::{Duration, Instant};

use rosh::crypto::Key;
use rosh::network::connection::Connection;
use rosh::network::transport::Transport;
use rosh::terminal::Complete;
use rosh::user::UserStream;

struct Session {
    net: Transport<UserStream, Complete>,
    sock: UdpSocket,
    start: Instant,
}

impl Session {
    fn start(cmd: &[&str], w: u16, h: u16) -> Self {
        let out = Command::new(env!("CARGO_BIN_EXE_rosh-server"))
            .arg("new")
            .arg("--")
            .args(cmd)
            .output()
            .expect("run rosh-server");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout
            .lines()
            .find(|l| l.starts_with("ROSH CONNECT"))
            .unwrap_or_else(|| {
                panic!(
                    "no connect line: {stdout} {}",
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        let mut it = line.split_whitespace().skip(2);
        let port: u16 = it.next().and_then(|p| p.parse().ok()).expect("port");
        let key = Key::from_base64(it.next().expect("key")).expect("key");
        let server: SocketAddr = ([127, 0, 0, 1], port).into();
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind");
        sock.set_read_timeout(Some(Duration::from_millis(5)))
            .expect("timeout");
        let mut net = Transport::new(
            Connection::new_client(&key, server),
            UserStream::new(),
            Complete::new(w.into(), h.into()),
            0,
        );
        net.set_send_delay(1);
        net.current_state_mut().push_resize(w, h);
        Self {
            net,
            sock,
            start: Instant::now(),
        }
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn pump(&mut self) {
        let now = self.now();
        for d in self.net.tick(now) {
            if let Some(a) = self.net.connection().remote_addr() {
                let _ = self.sock.send_to(&d, a);
            }
        }
        let mut buf = [0u8; 4096];
        while let Ok((n, from)) = self.sock.recv_from(&mut buf) {
            let now = self.now();
            let _ = self.net.recv(&buf[..n], from, now);
        }
    }

    fn screen(&self) -> String {
        self.net.latest_remote().state.fb().text()
    }

    fn wait_for(&mut self, what: &str, secs: u64) -> String {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            self.pump();
            let s = self.screen();
            if s.contains(what) {
                return s;
            }
        }
        panic!("timed out waiting for {what:?}; screen:\n{}", self.screen());
    }

    fn type_str(&mut self, s: &str) {
        self.net.current_state_mut().push_bytes(s.as_bytes());
    }

    fn shutdown(&mut self) {
        let now = self.now();
        self.net.start_shutdown(now);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !self.net.shutdown_acknowledged() {
            self.pump();
        }
    }
}

#[test]
fn shell_roundtrip() {
    let mut s = Session::start(&["/bin/sh", "-i"], 80, 24);
    s.wait_for("$", 10);
    s.type_str("echo rosh-$((6*7))\r");
    s.wait_for("rosh-42", 10);
    s.shutdown();
    assert!(s.net.shutdown_acknowledged());
}

#[test]
fn large_paste_does_not_deadlock() {
    // mosh #1356: a paste larger than the pty buffers, into a program that
    // echoes everything back, deadlocked mosh-server (blocking write).
    let mut s = Session::start(&["/bin/sh", "-c", "stty raw -echo; exec cat"], 100, 30);
    std::thread::sleep(Duration::from_millis(300));
    s.pump();
    let mut paste = String::new();
    for i in 0..4000 {
        paste.push_str(&format!(
            "line {i:05} the quick brown fox jumps over the lazy dog\r\n"
        ));
    }
    paste.push_str("THE-END-MARKER");
    s.type_str(&paste);
    s.wait_for("THE-END-MARKER", 30);
    s.shutdown();
}

#[test]
fn zero_size_resize_is_harmless() {
    // mosh #1386: a 0x0 window size aborted mosh-server.
    let mut s = Session::start(&["/bin/sh", "-i"], 80, 24);
    s.wait_for("$", 10);
    s.net.current_state_mut().push_resize(0, 0);
    s.type_str("echo still-alive\r");
    s.wait_for("still-alive", 10);
    s.shutdown();
}

#[test]
fn session_exit_shuts_down() {
    let mut s = Session::start(&["/bin/sh", "-c", "echo bye-now"], 80, 24);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !s.net.counterparty_shutdown_ack_sent() {
        s.pump();
    }
    assert!(
        s.net.counterparty_shutdown_ack_sent(),
        "server did not announce shutdown"
    );
}
