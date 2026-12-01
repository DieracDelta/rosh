//! Runs the real `rosh` client in a pseudo-terminal against a real
//! `rosh-server`, and replays everything the client writes into an emulator
//! that records its scrollback, to check what a user would see.

use std::io::Read;
use std::os::fd::OwnedFd;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rosh::terminal::emulator::Parser;
use rosh::terminal::framebuffer::Framebuffer;
use rustix::fs::{Mode, OFlags};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};

struct Term {
    master: OwnedFd,
    output: Arc<Mutex<Vec<u8>>>,
    child: std::process::Child,
}

/// A UDP relay that delays every datagram by `delay` in each direction.
fn delay_proxy(server_port: u16, delay: Duration) -> u16 {
    use std::net::{SocketAddr, UdpSocket};
    use std::sync::mpsc;
    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind");
    let port = sock.local_addr().expect("addr").port();
    let server: SocketAddr = ([127, 0, 0, 1], server_port).into();
    let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>, SocketAddr)>();
    let out = sock.try_clone().expect("clone");
    std::thread::spawn(move || {
        while let Ok((at, d, to)) = rx.recv() {
            let now = Instant::now();
            if at > now {
                std::thread::sleep(at - now);
            }
            let _ = out.send_to(&d, to);
        }
    });
    std::thread::spawn(move || {
        let mut client: Option<SocketAddr> = None;
        let mut buf = [0u8; 4096];
        while let Ok((n, from)) = sock.recv_from(&mut buf) {
            let to = if from == server {
                match client {
                    Some(c) => c,
                    None => continue,
                }
            } else {
                client = Some(from);
                server
            };
            let _ = tx.send((Instant::now() + delay, buf[..n].to_vec(), to));
        }
    });
    port
}

fn start_client(extra: &[&str], cmd: &[&str]) -> Term {
    start_client_via(extra, cmd, None)
}

fn start_client_via(extra: &[&str], cmd: &[&str], delay: Option<Duration>) -> Term {
    let out = Command::new(env!("CARGO_BIN_EXE_rosh-server"))
        .args(["new", "--"])
        .args(cmd)
        .output()
        .expect("server");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .find(|l| l.starts_with("ROSH CONNECT"))
        .expect("connect line");
    let mut it = line.split_whitespace().skip(2);
    let mut port = it.next().expect("port").to_string();
    let key = it.next().expect("key").to_string();
    if let Some(d) = delay {
        port = delay_proxy(port.parse().expect("port"), d).to_string();
    }

    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("openpt");
    grantpt(&master).expect("grantpt");
    unlockpt(&master).expect("unlockpt");
    let name = ptsname(&master, Vec::new()).expect("ptsname");
    let slave = rustix::fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY,
        Mode::empty(),
    )
    .expect("slave");
    tcsetwinsize(
        &slave,
        Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .expect("winsize");
    let child = Command::new(env!("CARGO_BIN_EXE_rosh"))
        .args(extra)
        .arg("--connect")
        .arg(format!("127.0.0.1:{port}"))
        .env("ROSH_KEY", key)
        .env("TERM", "xterm-256color")
        .stdin(Stdio::from(slave.try_clone().expect("dup")))
        .stdout(Stdio::from(slave.try_clone().expect("dup")))
        .stderr(Stdio::from(slave))
        .spawn()
        .expect("client");
    let output = Arc::new(Mutex::new(Vec::new()));
    let reader = std::fs::File::from(master.try_clone().expect("dup"));
    let sink = output.clone();
    std::thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0u8; 65536];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            if let Ok(mut o) = sink.lock() {
                o.extend_from_slice(&buf[..n]);
            }
        }
    });
    Term {
        master,
        output,
        child,
    }
}

impl Term {
    fn send(&self, s: &str) {
        rustix::io::write(&self.master, s.as_bytes()).expect("write");
    }

    /// Replay the output so far into a fresh 80x24 terminal.
    fn replay(&self) -> (Framebuffer, Vec<String>) {
        let mut fb = Framebuffer::new(80, 24);
        fb.set_record_scrollback(true);
        let mut sink = Vec::new();
        let bytes = self.output.lock().map(|o| o.clone()).unwrap_or_default();
        Parser::default().feed(&mut fb, &mut sink, &bytes);
        let history = fb.take_scrolled_off().iter().map(|r| r.text()).collect();
        (fb, history)
    }

    fn wait_screen(&self, what: &str, secs: u64) -> (Framebuffer, Vec<String>) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let (fb, h) = self.replay();
            if fb.text().contains(what) {
                return (fb, h);
            }
            assert!(
                Instant::now() < deadline,
                "timeout waiting for {what:?}:\n{}",
                fb.text()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn quit(mut self) {
        self.send("\x1e.");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(st)) = self.child.try_wait() {
                assert!(st.success(), "client exit status {st}");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        panic!("client did not exit");
    }
}

#[test]
fn output_lands_in_local_scrollback_in_order() {
    let t = start_client(&[], &["/bin/sh", "-i"]);
    t.wait_screen("$", 10);
    t.send("seq 1 100; echo DONE-$((1+1))\r");
    let (fb, history) = t.wait_screen("DONE-2", 10);
    // Everything the user could scroll through, top to bottom.
    let mut all: Vec<String> = history.clone();
    all.extend(fb.text().lines().map(str::to_string));
    let numbers: Vec<u32> = all.iter().filter_map(|l| l.trim().parse().ok()).collect();
    assert_eq!(
        numbers,
        (1..=100).collect::<Vec<_>>(),
        "scrollback:\n{}",
        all.join("\n")
    );
    t.quit();
}

#[test]
fn local_echo_prediction_on_slow_link() {
    // 250 ms each way: typed characters should appear long before the
    // server's echo can arrive.
    let t = start_client_via(&[], &["/bin/sh", "-i"], Some(Duration::from_millis(250)));
    t.wait_screen("$", 15);
    // Let the first prediction epoch get confirmed by a real echo.
    t.send("e");
    t.wait_screen("$ e", 10);
    std::thread::sleep(Duration::from_millis(1500));
    let sent = Instant::now();
    t.send("cho fast");
    t.wait_screen("$ echo fast", 10);
    let shown = sent.elapsed();
    assert!(
        shown < Duration::from_millis(400),
        "prediction took {shown:?} (RTT is 500 ms)"
    );
    t.send("\r");
    t.wait_screen("\nfast", 10);
    t.quit();
}

#[test]
fn window_resize_reaches_the_application() {
    let t = start_client(&[], &["/bin/sh", "-i"]);
    t.wait_screen("$", 10);
    tcsetwinsize(
        &t.master,
        Winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .expect("winsize");
    let pid = rustix::process::Pid::from_raw(t.child.id() as i32).expect("pid");
    rustix::process::kill_process(pid, rustix::process::Signal::WINCH).expect("kill");
    std::thread::sleep(Duration::from_millis(300));
    t.send("stty size\r");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let bytes = t.output.lock().map(|o| o.clone()).unwrap_or_default();
        if String::from_utf8_lossy(&bytes).contains("30 100") {
            break;
        }
        assert!(Instant::now() < deadline, "resize not seen");
        std::thread::sleep(Duration::from_millis(50));
    }
    t.quit();
}

#[test]
fn unreachable_server_times_out() {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("openpt");
    grantpt(&master).expect("grantpt");
    unlockpt(&master).expect("unlockpt");
    let name = ptsname(&master, Vec::new()).expect("ptsname");
    let slave = rustix::fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY,
        Mode::empty(),
    )
    .expect("slave");
    let key = rosh::crypto::Key::generate().expect("key").to_base64();
    // A port nobody listens on.
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    let port = sock.local_addr().expect("addr").port();
    drop(sock);
    let start = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_rosh"))
        .arg("--connect")
        .arg(format!("127.0.0.1:{port}"))
        .env("ROSH_KEY", key)
        .stdin(Stdio::from(slave.try_clone().expect("dup")))
        .stdout(Stdio::from(slave.try_clone().expect("dup")))
        .stderr(Stdio::from(slave))
        .spawn()
        .expect("client");
    let status = child.wait().expect("wait");
    let took = start.elapsed();
    assert!(!status.success());
    assert!(
        took >= Duration::from_secs(14) && took < Duration::from_secs(25),
        "took {took:?}"
    );
    drop(master);
}

#[test]
fn no_scrollback_mode_uses_alternate_screen() {
    let t = start_client(&["--no-scrollback"], &["/bin/sh", "-i"]);
    t.wait_screen("$", 10);
    t.send("echo hello-alt\r");
    t.wait_screen("hello-alt", 10);
    let bytes = t.output.lock().map(|o| o.clone()).unwrap_or_default();
    assert!(String::from_utf8_lossy(&bytes).contains("\x1b[?1049h"));
    t.quit();
}
