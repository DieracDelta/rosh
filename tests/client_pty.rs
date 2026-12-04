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
    /// The rosh-server, when the test started it.
    server_pid: u32,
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
    start_client_via(extra, cmd, None, &[])
}

fn start_client_via(
    extra: &[&str],
    cmd: &[&str],
    delay: Option<Duration>,
    env: &[(&str, &str)],
) -> Term {
    let out = without_rosh_env(&mut Command::new(env!("CARGO_BIN_EXE_rosh-server")))
        .env("ROSH_SERVER_NETWORK_TMOUT", "60")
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

    let mut args: Vec<String> = extra.iter().map(|s| (*s).to_string()).collect();
    args.push("--connect".into());
    args.push(format!("127.0.0.1:{port}"));
    let mut envs: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    envs.push(("ROSH_KEY".into(), key));
    let mut t = spawn_in_pty(&args, &envs);
    t.server_pid = String::from_utf8_lossy(&out.stderr)
        .split("pid ")
        .nth(1)
        .and_then(|r| r.split(')').next())
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    t
}

/// Drop the `ROSH_*` settings of the environment running the tests (say
/// `ROSH_QUIT_KEY`, inside a rosh session): each test sets what it needs.
fn without_rosh_env(command: &mut Command) -> &mut Command {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("ROSH_") {
            command.env_remove(key);
        }
    }
    command
}

/// Run `rosh args...` in an 80x24 pty and capture everything it writes.
fn spawn_in_pty(args: &[String], env: &[(String, String)]) -> Term {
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
    let child = without_rosh_env(&mut Command::new(env!("CARGO_BIN_EXE_rosh")))
        .args(args)
        .env("TERM", "xterm-256color")
        .env("ROSH_SERVER_NETWORK_TMOUT", "60")
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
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
        server_pid: 0,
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
    let t = start_client_via(
        &[],
        &["/bin/sh", "-i"],
        Some(Duration::from_millis(250)),
        &[],
    );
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
    // Drain the pty so macOS's 1 KB output buffer does not block the client.
    let mut reader = std::fs::File::from(master);
    let drain = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while matches!(reader.read(&mut buf), Ok(n) if n > 0) {}
    });
    let status = child.wait().expect("wait");
    let took = start.elapsed();
    let _ = drain.join();
    assert!(!status.success());
    assert!(
        took >= Duration::from_secs(14) && took < Duration::from_secs(25),
        "took {took:?}"
    );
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

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port()
}

/// A TCP echo server; returns its port.
fn echo_server() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut r = s.try_clone().expect("clone");
                let mut w = s;
                let _ = std::io::copy(&mut r, &mut w);
                let _ = w.shutdown(std::net::Shutdown::Write);
            });
        }
    });
    port
}

/// Send `data` through `port`, half-close, and return everything read back.
fn roundtrip_tcp(port: u16, data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let deadline = Instant::now() + Duration::from_secs(10);
    let s = loop {
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(e) => {
                assert!(Instant::now() < deadline, "connect {port}: {e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    s.set_read_timeout(Some(Duration::from_secs(30)))
        .expect("timeout");
    let mut w = s.try_clone().expect("clone");
    let data = data.to_vec();
    let writer = std::thread::spawn(move || {
        w.write_all(&data).expect("write");
        w.shutdown(std::net::Shutdown::Write).expect("shutdown");
    });
    let mut out = Vec::new();
    let mut r = s;
    r.read_to_end(&mut out).expect("read");
    writer.join().expect("writer");
    out
}

fn test_payload(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 % 251) as u8).collect()
}

#[test]
fn local_port_forwarding() {
    let echo = echo_server();
    let port = free_port();
    let spec = format!("127.0.0.1:{port}:127.0.0.1:{echo}");
    let t = start_client(&["-L", &spec], &["/bin/sh", "-i"]);
    t.wait_screen("$", 10);
    // 2 MB: many windows' worth, so flow control is exercised.
    let data = test_payload(2 << 20);
    let back = roundtrip_tcp(port, &data);
    assert!(
        back == data,
        "echoed {} of {} bytes",
        back.len(),
        data.len()
    );
    // A second, concurrent pair of connections.
    let a = std::thread::spawn(move || roundtrip_tcp(port, b"first"));
    let b = roundtrip_tcp(port, b"second");
    assert_eq!(b, b"second");
    assert_eq!(a.join().expect("join"), b"first");
    // The terminal still works.
    t.send("echo after-$((2+2))\r");
    t.wait_screen("after-4", 10);
    t.quit();
}

#[test]
fn remote_port_forwarding() {
    let echo = echo_server();
    let port = free_port();
    let spec = format!("127.0.0.1:{port}:127.0.0.1:{echo}");
    let t = start_client(&["-R", &spec], &["/bin/sh", "-i"]);
    t.wait_screen("$", 10);
    let data = test_payload(300_000);
    assert!(roundtrip_tcp(port, &data) == data);
    t.quit();
}

#[test]
fn agent_forwarding() {
    let dir = std::env::temp_dir().join(format!("rosh-agent-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("agent.sock");
    let _ = std::fs::remove_file(&path);
    let l = std::os::unix::net::UnixListener::bind(&path).expect("bind");
    std::thread::spawn(move || {
        use std::io::Write;
        for mut s in l.incoming().flatten() {
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf).unwrap_or(0);
            let _ =
                s.write_all(format!("agent-ok:{}", String::from_utf8_lossy(&buf[..n])).as_bytes());
        }
    });
    let p = path.to_string_lossy().to_string();
    let t = start_client_via(
        &["-A"],
        &["/bin/sh", "-c", "echo SOCK=$SSH_AUTH_SOCK; sleep 30"],
        None,
        &[("SSH_AUTH_SOCK", &p)],
    );
    let (fb, _) = t.wait_screen("SOCK=/", 10);
    let text = fb.text();
    let remote = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("SOCK="))
        .expect("socket path")
        .to_string();
    let mut s =
        std::os::unix::net::UnixStream::connect(&remote).expect("connect remote agent socket");
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    use std::io::Write;
    s.write_all(b"hello").expect("write");
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf).expect("read");
    assert_eq!(&buf[..n], b"agent-ok:hello");
    t.quit();
    let _ = std::fs::remove_dir_all(&dir);
}

/// `cargo test --release --test client_pty -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn forwarding_throughput() {
    for delay in [None, Some(Duration::from_millis(25))] {
        let echo = echo_server();
        let port = free_port();
        let spec = format!("127.0.0.1:{port}:127.0.0.1:{echo}");
        let t = start_client_via(&["-L", &spec], &["/bin/sh", "-i"], delay, &[]);
        t.wait_screen("$", 15);
        let data = test_payload(16 << 20);
        let start = Instant::now();
        let back = roundtrip_tcp(port, &data);
        let el = start.elapsed();
        assert!(back == data);
        eprintln!(
            "one-way delay {delay:?}: 16 MB each way in {el:?} = {:.1} MB/s",
            16.0 / el.as_secs_f64()
        );
        t.quit();
    }
}

/// A stand-in for ssh: `fakessh [-G] [-T] [-o opt]... host [--] command`.
fn fake_ssh(dir: &std::path::Path, extra_config: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fakessh");
    let script = format!(
        r#"#!/bin/sh
G=0
while [ $# -gt 0 ]; do
  case "$1" in
    -G) G=1; shift;;
    -T|-n) shift;;
    -o) shift 2;;
    *) break;;
  esac
done
shift
if [ "$G" = 1 ]; then printf 'hostname 127.0.0.1\n{extra_config}'; exit 0; fi
[ "$1" = "--" ] && shift
export SSH_CONNECTION="127.0.0.1 5555 127.0.0.1 22"
# Like ssh, forward (here: consume) whatever stdin it is given while it
# runs. (A background job's stdin would be /dev/null without <&0.)
timeout 1 cat >/dev/null <&0 &
exec /bin/sh -c "$*" </dev/null
"#
    );
    std::fs::write(&path, script).expect("write fakessh");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path.to_string_lossy().into_owned()
}

#[test]
fn ssh_bootstrap_config_forwards_and_attach() {
    let dir = std::env::temp_dir().join(format!("rosh-boot-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let echo = echo_server();
    let port = free_port();
    let ssh = fake_ssh(
        &dir,
        &format!("localforward [127.0.0.1]:{port} [127.0.0.1]:{echo}\\n"),
    );
    let server = env!("CARGO_BIN_EXE_rosh-server").to_string();
    let args = |more: &[&str]| -> Vec<String> {
        let mut v = vec![
            "--ssh".to_string(),
            ssh.clone(),
            "--server".into(),
            server.clone(),
        ];
        v.extend(more.iter().map(|s| (*s).to_string()));
        v
    };
    // A new session; LocalForward from the ssh config is applied.
    // A marker so that we attach to this session and not another test's.
    let mark = format!("ROSH_TEST_MARK={}", std::process::id());
    let mut a = spawn_in_pty(
        &args(&["somehost", "--", "env", &mark, "/bin/sh", "-i"]),
        &[],
    );
    a.wait_screen("$", 15);
    a.send("echo first-$((5*5))\r");
    a.wait_screen("first-25", 10);
    assert_eq!(roundtrip_tcp(port, b"via ssh config"), b"via ssh config");

    // Another client takes the session over through ssh.
    let list = Command::new(&server)
        .arg("list")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let pid = list
        .lines()
        .find(|l| l.contains(&mark))
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or_else(|| panic!("session not listed: {list}"))
        .to_string();
    let b = spawn_in_pty(
        &args(&["--no-ssh-config-forwards", "--attach-pid", &pid, "somehost"]),
        &[],
    );
    b.wait_screen("first-25", 15);
    b.send("echo second-$((6*6))\r");
    b.wait_screen("second-36", 10);
    b.quit();
    let _ = std::fs::remove_dir_all(&dir);
    // The displaced client is locked out; get rid of it.
    let _ = a.child.kill();
    let _ = a.child.wait();
}

/// `--bootstrap` starts the server over ssh without a terminal and prints
/// how to reach it; the same command run with that in its environment
/// connects without ssh (here: an ssh that would fail).
#[test]
fn bootstrap_then_connect() {
    let dir = std::env::temp_dir().join(format!("rosh-bootstrap-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let ssh = fake_ssh(&dir, "");
    let server = env!("CARGO_BIN_EXE_rosh-server");
    let session = [
        "somehost",
        "--",
        "sh",
        "-c",
        "echo booted-$((7*7)); sleep 30",
    ];
    let out = without_rosh_env(&mut Command::new(env!("CARGO_BIN_EXE_rosh")))
        .args(["--ssh", &ssh, "--server", server, "--bootstrap"])
        .args(session)
        .env("ROSH_SERVER_NETWORK_TMOUT", "60")
        .stdin(Stdio::null())
        .output()
        .expect("bootstrap");
    assert!(out.status.success(), "{out:?}");
    let printed = String::from_utf8_lossy(&out.stdout).into_owned();
    let env: Vec<(String, String)> = printed
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(names, ["ROSH_KEY", "ROSH_CONNECT"], "{printed}");

    let mut args: Vec<String> = ["--ssh", "/bin/false", "--server", server]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    args.extend(session.iter().map(|s| (*s).to_string()));
    let t = spawn_in_pty(&args, &env);
    t.wait_screen("booted-49", 15);
    t.quit();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pipe_mode_runs_a_command_without_a_terminal() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!("rosh-pipe-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let ssh = fake_ssh(&dir, "");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rosh"))
        .args([
            "--ssh",
            &ssh,
            "--server",
            env!("CARGO_BIN_EXE_rosh-server"),
            "--pipe",
            "somehost",
            "--",
        ])
        .args(["sh", "-c", "wc -c; echo on-stderr >&2; exit 7"])
        .env("ROSH_SERVER_NETWORK_TMOUT", "60")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rosh --pipe");
    let mut stdin = child.stdin.take().expect("stdin");
    let writer = std::thread::spawn(move || {
        stdin.write_all(&test_payload(3 << 20)).expect("write");
    });
    let out = child.wait_with_output().expect("wait");
    writer.join().expect("writer");
    assert_eq!(
        out.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        (3 << 20).to_string()
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("on-stderr"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The pid of the one rosh session server whose control socket is under
/// `runtime` (the test's `XDG_RUNTIME_DIR`), once it is up.
fn pipe_server_pid(runtime: &std::path::Path) -> u32 {
    for _ in 0..100 {
        let found = std::fs::read_dir(runtime)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|d| d.file_name().to_string_lossy().starts_with("rosh-"))
            .flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten().flatten())
            .find_map(|f| {
                f.file_name()
                    .to_string_lossy()
                    .strip_suffix(".sock")?
                    .parse()
                    .ok()
            });
        if let Some(pid) = found {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("no session server came up");
}

fn alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

fn pipe_client(dir: &std::path::Path, runtime: &std::path::Path, cmd: &str) -> std::process::Child {
    let ssh = fake_ssh(dir, "");
    Command::new(env!("CARGO_BIN_EXE_rosh"))
        .args([
            "--ssh",
            &ssh,
            "--server",
            env!("CARGO_BIN_EXE_rosh-server"),
            "--pipe",
            "somehost",
            "--",
            "sh",
            "-c",
            cmd,
        ])
        .env("XDG_RUNTIME_DIR", runtime)
        .env("ROSH_SERVER_FINISHED_TMOUT", "2")
        .env("ROSH_PIPE_SILENCE_TMOUT", "3")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rosh --pipe")
}

#[test]
fn a_pipe_session_ends_when_its_command_has_and_its_client_is_gone() {
    // The client is killed without a goodbye (its program restarted): the
    // server must not wait for it forever once the command is over.
    let dir = std::env::temp_dir().join(format!("rosh-pipe-gc-{}", std::process::id()));
    let runtime = dir.join("run");
    std::fs::create_dir_all(&runtime).expect("mkdir");
    let mut client = pipe_client(&dir, &runtime, "sleep 1");
    let server = pipe_server_pid(&runtime);
    client.kill().expect("kill the client");
    let _ = client.wait();
    // The command exits at 1 s; the client is silent from now: 2 s more.
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(server) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        !alive(server),
        "the session server {server} is still running"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_pipe_client_gives_up_on_a_server_that_is_gone() {
    // Its server ended (or was killed): the client exits, so its program
    // connects again, rather than waiting on nothing.
    let dir = std::env::temp_dir().join(format!("rosh-pipe-gone-{}", std::process::id()));
    let runtime = dir.join("run");
    std::fs::create_dir_all(&runtime).expect("mkdir");
    let mut client = pipe_client(&dir, &runtime, "sleep 60");
    let server = pipe_server_pid(&runtime);
    // Let it connect, then the server goes without a word.
    std::thread::sleep(Duration::from_secs(1));
    signal(server, rustix::process::Signal::KILL);
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = client.try_wait().expect("wait") {
            break Some(status);
        }
        if Instant::now() > deadline {
            let _ = client.kill();
            break None;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(
        status.and_then(|s| s.code()),
        Some(255),
        "the client did not give up"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn color_queries_answered_with_local_terminal_colors() {
    // The remote program asks for the background color (OSC 11) and shows
    // the answer; the "local terminal" (this test) answered rosh's own
    // query at startup.
    let t = start_client(
        &[],
        &[
            "/bin/sh",
            "-c",
            "sleep 1; stty -echo -icanon; printf '\\033]11;?\\007'; head -c 24 | tr '\\033\\007' 'EG'; echo; sleep 30",
        ],
    );
    std::thread::sleep(Duration::from_millis(200));
    t.send("\x1b]11;rgb:1111/2222/3333\x1b\\");
    // BEL-terminated, like the query: this is the server's answer, not our
    // reply (ST-terminated) leaking through as keystrokes.
    t.wait_screen("E]11;rgb:1111/2222/3333G", 10);
    t.quit();
}

#[test]
fn idle_backoff_and_connection_info() {
    let t = start_client_via(
        &["--idle-keepalive", "15"],
        &["/bin/sh", "-i"],
        None,
        &[("ROSH_IDLE_AFTER_MS", "1000")],
    );
    t.wait_screen("$", 10);
    // Idle for 1 s; the client notices at its next wakeup (3 s heartbeat).
    std::thread::sleep(Duration::from_millis(4500));
    // Ctrl-^ i shows the connection; we have been idle, so 15 s heartbeats.
    t.send("\x1ei");
    let (fb, _) = t.wait_screen("heartbeat 15 s", 10);
    assert!(fb.row(0).text().contains("rtt"), "{}", fb.row(0).text());
    // Typing makes it active again.
    t.send("echo x\r");
    std::thread::sleep(Duration::from_millis(300));
    t.send("\x1ei");
    t.wait_screen("heartbeat 3 s", 10);
    t.quit();
}

fn signal(pid: u32, sig: rustix::process::Signal) {
    let pid = rustix::process::Pid::from_raw(pid as i32).expect("pid");
    rustix::process::kill_process(pid, sig).expect("kill");
}

#[test]
fn quit_key_is_sent_on_a_working_link_and_quits_on_a_dead_one() {
    use rustix::process::Signal;
    // Working link: the key reaches the program; the client stays.
    let t = start_client(
        &["--quit-key", "^Q"],
        &[
            "/bin/sh",
            "-c",
            "stty raw -echo; head -c1 | od -An -tx1; sleep 30",
        ],
    );
    std::thread::sleep(Duration::from_millis(500));
    t.send("\x11");
    t.wait_screen("11", 10);
    std::thread::sleep(Duration::from_millis(1500));
    let mut t = t;
    assert!(
        t.child.try_wait().expect("wait").is_none(),
        "client quit on a working link"
    );
    t.quit();

    // Dead link (server stopped): ^Q quits within the timeout, status 255.
    let mut t = start_client(&["--quit-key", "^Q"], &["/bin/sh", "-c", "sleep 30"]);
    t.wait_screen("", 5);
    std::thread::sleep(Duration::from_millis(500));
    signal(t.server_pid, Signal::STOP);
    t.send("\x11");
    let start = Instant::now();
    let status = loop {
        if let Some(st) = t.child.try_wait().expect("wait") {
            break st;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "did not quit on a dead link"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    signal(t.server_pid, Signal::CONT);
    assert_eq!(status.code(), Some(255));

    // Without --quit-key, ^Q on a dead link does not quit.
    let mut t = start_client(&[], &["/bin/sh", "-c", "sleep 30"]);
    std::thread::sleep(Duration::from_millis(500));
    signal(t.server_pid, Signal::STOP);
    t.send("\x11");
    std::thread::sleep(Duration::from_secs(2));
    assert!(t.child.try_wait().expect("wait").is_none());
    signal(t.server_pid, Signal::CONT);
    t.quit();
}

#[test]
fn unix_socket_remote_forward() {
    use std::io::Write;
    // Like a sudo-agent relay: a socket on the server forwarded to one here.
    let dir = std::env::temp_dir().join(format!("rosh-unix-fwd-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let local = dir.join("local.sock");
    let remote = dir.join("remote.sock");
    let _ = std::fs::remove_file(&local);
    let l = std::os::unix::net::UnixListener::bind(&local).expect("bind");
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf).unwrap_or(0);
            let _ = s.write_all(format!("relay:{}", String::from_utf8_lossy(&buf[..n])).as_bytes());
        }
    });
    let spec = format!("{}:{}", remote.display(), local.display());
    let t = start_client(&["-R", &spec], &["/bin/sh", "-i"]);
    t.wait_screen("$", 10);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut s = loop {
        match std::os::unix::net::UnixStream::connect(&remote) {
            Ok(s) => break s,
            Err(e) => {
                assert!(Instant::now() < deadline, "{e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    s.write_all(b"sudo?").expect("write");
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf).expect("read");
    assert_eq!(&buf[..n], b"relay:sudo?");
    t.quit();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_host_without_rosh_server_exits_127_and_unreachable_does_not() {
    // Callers (rmux-deck) fall back to SSH for a host without rosh-server,
    // but must not mistake an unreachable host for one.
    let dir = std::env::temp_dir().join(format!("rosh-missing-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let ssh = fake_ssh(&dir, "");
    let run = |ssh: &str| {
        Command::new(env!("CARGO_BIN_EXE_rosh"))
            .args([
                "--pipe",
                "--ssh",
                ssh,
                "--server",
                "no-such-rosh-server-here",
            ])
            .args(["somehost", "--", "true"])
            .stdin(Stdio::null())
            .output()
            .expect("run rosh")
    };
    let out = run(&ssh);
    assert_eq!(
        out.status.code(),
        Some(127),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("rosh-server is not installed on somehost")
    );
    // ssh itself failing (exit 255, like an unreachable host): not 127.
    let down = dir.join("downssh");
    std::fs::write(&down, "#!/bin/sh\nexit 255\n").expect("write");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&down, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let out = run(&down.to_string_lossy());
    assert_eq!(out.status.code(), Some(1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn what_ssh_says_is_shown_only_when_the_server_does_not_start() {
    // After a network change, ssh's shared connection is dead: it complains
    // ("Broken pipe") and connects afresh. That must not litter the session.
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("rosh-ssh-stderr-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let ssh = fake_ssh(&dir, "");
    let noisy = dir.join("noisyssh");
    std::fs::write(
        &noisy,
        format!(
            "#!/bin/sh\necho 'mux_client_request_session: read from master failed: Broken pipe' >&2\nexec {ssh} \"$@\"\n"
        ),
    )
    .expect("write");
    let refused = dir.join("refusedssh");
    std::fs::write(
        &refused,
        "#!/bin/sh\necho 'ssh: connect to host somehost port 22: Connection refused' >&2\nexit 255\n",
    )
    .expect("write");
    for path in [&noisy, &refused] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let run = |ssh: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_rosh"))
            .args(["--pipe", "--ssh"])
            .arg(ssh)
            .args(["--server", env!("CARGO_BIN_EXE_rosh-server")])
            .args(["somehost", "--", "echo", "hello"])
            .env("ROSH_SERVER_NETWORK_TMOUT", "60")
            .stdin(Stdio::null())
            .output()
            .expect("run rosh")
    };
    let ok = run(&noisy);
    let said = String::from_utf8_lossy(&ok.stderr);
    assert!(ok.status.success(), "{said}");
    assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), "hello");
    assert!(!said.contains("Broken pipe"), "ssh's noise shown: {said}");
    let failed = run(&refused);
    let said = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success());
    assert!(
        said.contains("Connection refused"),
        "ssh's error hidden: {said}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
