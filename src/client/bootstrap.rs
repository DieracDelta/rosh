//! Starting `rosh-server` over ssh.
//!
//! mosh does this with a Perl wrapper that runs ssh with itself as a fake
//! `ProxyCommand` (to learn the resolved address), waits for ssh to exit,
//! and hands the key to `mosh-client` in an environment variable. rosh
//! does it in-process:
//!
//! * no Perl, and the key never leaves the process (mosh #156);
//! * the address comes from `ssh -G` (ssh's own resolution of the host
//!   alias), with the server-reported address as fallback, so `Host`
//!   aliases, `ProxyJump` and `ProxyCommand` in `~/.ssh/config` just work
//!   for the ssh part (mosh #285, #970);
//! * we stop reading as soon as `ROSH CONNECT` arrives instead of waiting
//!   for ssh to exit, so a server-side process that keeps ssh open cannot
//!   hang the connection (mosh #814, #1273).

use std::io::{BufRead, BufReader};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::process::{Command, Stdio};

use crate::crypto::Key;
use crate::err::{Context, Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemoteIp {
    /// Resolve the host the way ssh does (`ssh -G`).
    #[default]
    Ssh,
    /// Use the server address the ssh connection arrived on.
    Remote,
}

impl std::str::FromStr for RemoteIp {
    type Err = &'static str;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "ssh" => Ok(Self::Ssh),
            "remote" => Ok(Self::Remote),
            _ => Err("expected ssh or remote"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BootstrapOptions {
    /// The ssh command, split into words (e.g. `["ssh", "-p", "2222"]`).
    pub ssh: Vec<String>,
    /// Remote server command (e.g. `rosh-server`).
    pub server: String,
    pub host: String,
    pub port: Option<String>,
    pub command: Vec<String>,
    pub remote_ip: RemoteIp,
    /// Connect to this address instead of resolving.
    pub addr: Option<IpAddr>,
    pub family: Option<Family>,
    /// Ask the server to keep scrollback for us.
    pub scrollback: bool,
    /// Take over a running session instead of starting one
    /// (`Some(None)`: let the server pick).
    pub attach: Option<Option<u32>>,
    /// Start a session without a terminal (`rosh --pipe`); `command` is
    /// then run through a channel rather than by the server.
    pub no_pty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Inet,
    Inet6,
}

impl std::str::FromStr for Family {
    type Err = &'static str;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "inet" => Ok(Self::Inet),
            "inet6" => Ok(Self::Inet6),
            _ => Err("expected inet or inet6"),
        }
    }
}

pub struct Connect {
    /// Server addresses to try, preferred first (both address families when
    /// available, so the client can roam between IPv4 and IPv6 networks).
    pub addrs: Vec<SocketAddr>,
    pub key: Key,
    /// Forwarding settings from `~/.ssh/config` for this host.
    pub ssh_forwards: SshForwards,
}

/// `ForwardAgent`, `LocalForward` and `RemoteForward` from ssh's
/// configuration, which rosh applies itself (the bootstrap ssh connection
/// runs with all forwarding off).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SshForwards {
    pub agent: bool,
    pub local: Vec<crate::channel::Forward>,
    pub remote: Vec<crate::channel::Forward>,
    /// Settings rosh cannot honor (dynamic forwarding).
    pub ignored: Vec<String>,
}

impl SshForwards {
    /// Parse `ssh -G` output.
    #[must_use]
    pub fn parse(ssh_g: &str) -> Self {
        let mut f = Self::default();
        for line in ssh_g.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            match key {
                "forwardagent" => f.agent = value != "no",
                "localforward" | "remoteforward" => {
                    let Some((listen, target)) = value.split_once(' ') else {
                        continue;
                    };
                    match crate::channel::Forward::parse(&format!("{listen}:{target}")) {
                        Ok(fw) if key == "localforward" => f.local.push(fw),
                        Ok(fw) => f.remote.push(fw),
                        Err(_) => f.ignored.push(line.to_string()),
                    }
                }
                "dynamicforward" => f.ignored.push(line.to_string()),
                _ => {}
            }
        }
        f
    }
}

/// Split a command line into words like a POSIX shell (quotes and
/// backslashes; no expansions), for `--ssh` values such as
/// `ssh -o 'RemoteForward=9000 localhost:9000'`.
///
/// # Errors
/// Fails on an unterminated quote.
pub fn shell_words(s: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => cur.push(c),
                        None => return Err(format!("unterminated quote in {s:?}")),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => cur.push(c),
                            Some(c) => {
                                cur.push('\\');
                                cur.push(c);
                            }
                            None => return Err(format!("unterminated quote in {s:?}")),
                        },
                        Some(c) => cur.push(c),
                        None => return Err(format!("unterminated quote in {s:?}")),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(c) = chars.next() {
                    cur.push(c);
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

/// Quote a word for a POSIX shell.
#[must_use]
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Locale and color settings forwarded to the server session.
fn forwarded_env() -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in std::env::vars() {
        if (k == "LANG" || k.starts_with("LC_") || k == "COLORTERM") && !v.is_empty() {
            out.push(format!("{k}={v}"));
        }
    }
    out.sort();
    out
}

fn remote_command(o: &BootstrapOptions) -> String {
    if let Some(pid) = o.attach {
        let mut s = format!("{} attach", o.server);
        if let Some(p) = pid {
            s.push_str(&format!(" --pid {p}"));
        }
        return s;
    }
    let mut words = vec![o.server.clone(), "new".into()];
    for kv in forwarded_env() {
        words.push("-l".into());
        words.push(kv);
    }
    if let Some(p) = &o.port {
        words.push("-p".into());
        words.push(p.clone());
    }
    if !o.scrollback || o.no_pty {
        words.push("--scrollback".into());
        words.push("0".into());
    }
    if o.no_pty {
        words.push("--no-pty".into());
    } else if !o.command.is_empty() {
        words.push("--".into());
        words.extend(o.command.iter().cloned());
    }
    // The server command itself may contain spaces/arguments on purpose
    // (e.g. `--server="nix run .#rosh-server --"`); leave it unquoted.
    let mut s = o.server.clone();
    for w in &words[1..] {
        s.push(' ');
        s.push_str(&shell_quote(w));
    }
    s
}

fn parse_connect(line: &str) -> Option<(u16, Key, Option<IpAddr>)> {
    let mut it = line
        .trim()
        .strip_prefix("ROSH CONNECT ")?
        .split_whitespace();
    let port = it.next()?.parse().ok()?;
    let key = Key::from_base64(it.next()?).ok()?;
    let ip = it.next().and_then(|s| s.parse().ok());
    Some((port, key, ip))
}

/// The most of ssh's stderr kept to explain a failure.
const STDERR_KEPT: usize = 64 * 1024;

/// Read ssh's stderr until it closes (never blocking ssh on a full pipe),
/// keeping the first `STDERR_KEPT` bytes.
fn keep_stderr(
    stderr: Option<std::process::ChildStderr>,
) -> Option<std::thread::JoinHandle<Vec<u8>>> {
    let mut stderr = stderr?;
    std::thread::Builder::new()
        .name("ssh-stderr".into())
        .spawn(move || {
            let mut kept = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match std::io::Read::read(&mut stderr, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = STDERR_KEPT.saturating_sub(kept.len());
                        kept.extend_from_slice(&buf[..n.min(room)]);
                    }
                }
            }
            kept
        })
        .ok()
}

/// A host that ssh would read as an option (`-oProxyCommand=...`): refused,
/// whoever put it together.
fn option_like(host: &str) -> bool {
    host.starts_with('-')
}

/// `ssh -G host`: ssh's effective configuration for the host.
fn ssh_g(o: &BootstrapOptions) -> Option<String> {
    if option_like(&o.host) {
        return None;
    }
    let (prog, args) = o.ssh.split_first()?;
    let out = Command::new(prog)
        .args(args)
        .arg("-G")
        .arg(&o.host)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn resolve_all(host: &str, port: u16, family: Option<Family>) -> Vec<SocketAddr> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let mut addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map(Iterator::collect)
        .unwrap_or_default();
    match family {
        Some(Family::Inet) => addrs.retain(SocketAddr::is_ipv4),
        Some(Family::Inet6) => addrs.retain(SocketAddr::is_ipv6),
        None => {}
    }
    addrs
}

/// The remote host has no rosh-server: ssh ran the command and the remote
/// shell answered "command not found" (status 127). Callers can fall back
/// to something else for this host; `rosh` exits with
/// [`ServerMissing::EXIT_CODE`].
#[derive(Debug)]
pub struct ServerMissing {
    pub host: String,
}

impl std::fmt::Display for ServerMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "rosh-server is not installed on {} (or not on its PATH; see --server)",
            self.host
        )
    }
}

impl std::error::Error for ServerMissing {}

impl ServerMissing {
    /// `rosh`'s exit status for this (the shell's "command not found").
    pub const EXIT_CODE: u8 = 127;
}

/// Start the server over ssh and return where and how to connect.
///
/// # Errors
/// [`ServerMissing`] when the remote host has no rosh-server.
/// Fails if ssh fails, the server does not start, or the address cannot be
/// determined.
pub fn start(o: &BootstrapOptions) -> Result<Connect> {
    if option_like(&o.host) {
        return Err(Error::msg(format!("not a host name: {}", o.host)));
    }
    let (prog, args) = o
        .ssh
        .split_first()
        .ok_or_else(|| Error::msg("empty ssh command"))?;
    let mut child = Command::new(prog)
        .args(args)
        .arg("-T")
        // rosh does the forwarding itself; the bootstrap connection is
        // short-lived and must not grab ports or agent sockets.
        .args([
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ForwardX11=no",
        ])
        .arg(&o.host)
        .arg("--")
        .arg(remote_command(o))
        // Like `ssh -n`: ssh would forward our stdin to the remote command,
        // swallowing keystrokes typed meanwhile, or a pipe's whole input in
        // `--pipe` mode. Prompts use /dev/tty.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Kept, not shown: once the server is up, what ssh said on the way
        // (a dead shared connection's "Broken pipe", a host-key notice)
        // would only litter the session's first screen. Shown if it fails.
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run {prog}"))?;
    let said = keep_stderr(child.stderr.take());
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::msg("no ssh stdout"))?;
    let mut found = None;
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        if let Some(c) = parse_connect(&line) {
            found = Some(c);
            break;
        }
        eprintln!("{line}");
    }
    let Some((port, key, hint)) = found else {
        // ssh closed its output without the startup line: it has exited
        // (or is about to). 127 is the remote shell's "command not found";
        // ssh itself fails with 255. What ssh said explains it.
        let status = child.wait().ok().and_then(|s| s.code());
        if let Some(said) = said.and_then(|thread| thread.join().ok()) {
            eprint!("{}", String::from_utf8_lossy(&said));
        }
        if status == Some(127) {
            return Err(ServerMissing {
                host: o.host.clone(),
            }
            .into());
        }
        return Err(Error::msg(
            "did not find rosh-server startup message (is rosh-server installed on the remote host?)",
        ));
    };
    // Do not wait for ssh: reap it in the background.
    std::thread::spawn(move || {
        let _ = child.wait();
    });

    let config = ssh_g(o);
    let ssh_forwards = config
        .as_deref()
        .map(SshForwards::parse)
        .unwrap_or_default();
    let mut addrs = Vec::new();
    if let Some(ip) = o.addr {
        addrs.push(SocketAddr::new(ip, port));
    } else {
        let host = config
            .as_deref()
            .and_then(|c| c.lines().find_map(|l| l.strip_prefix("hostname ")))
            .unwrap_or_else(|| o.host.rsplit('@').next().unwrap_or(&o.host))
            .to_string();
        let from_ssh = resolve_all(&host, port, o.family);
        let from_remote: Vec<SocketAddr> = hint
            .map(|ip| SocketAddr::new(ip, port))
            .into_iter()
            .collect();
        let (first, second) = match o.remote_ip {
            RemoteIp::Ssh => (from_ssh, from_remote),
            RemoteIp::Remote => (from_remote, from_ssh),
        };
        for a in first.into_iter().chain(second) {
            if !addrs.contains(&a) {
                addrs.push(a);
            }
        }
    }
    if addrs.is_empty() {
        return Err(Error::msg(
            "cannot determine the server's address; use --addr",
        ));
    }
    Ok(Connect {
        addrs,
        key,
        ssh_forwards,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_that_reads_as_an_ssh_option_is_refused() {
        let o = BootstrapOptions {
            // Would run on this machine, were it handed to ssh.
            ssh: vec!["false".into()],
            server: "rosh-server".into(),
            host: "-oProxyCommand=touch /tmp/rosh-must-not-exist".into(),
            port: None,
            command: Vec::new(),
            remote_ip: RemoteIp::Ssh,
            addr: None,
            family: None,
            scrollback: true,
            attach: None,
            no_pty: false,
        };
        let err = start(&o).err().expect("refused").to_string();
        assert!(err.contains("not a host name"), "{err}");
        assert!(ssh_g(&o).is_none());
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("LANG=en_US.UTF-8"), "LANG=en_US.UTF-8");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn splitting() {
        assert_eq!(
            shell_words("ssh -o 'RemoteForward=9000 localhost:9000' -p\\ 2 \"a \\\"b\\\"\""),
            Ok(vec![
                "ssh".to_string(),
                "-o".into(),
                "RemoteForward=9000 localhost:9000".into(),
                "-p 2".into(),
                "a \"b\"".into()
            ])
        );
        assert_eq!(
            shell_words("  ssh   x ''"),
            Ok(vec!["ssh".to_string(), "x".into(), String::new()])
        );
        assert!(shell_words("ssh 'x").is_err());
    }

    #[test]
    fn connect_line() {
        let k = Key::generate().expect("rng");
        let line = format!("ROSH CONNECT 60001 {} 10.1.2.3\r", k.to_base64());
        let (p, key, ip) = parse_connect(&line).expect("parse");
        assert_eq!(p, 60001);
        assert_eq!(key, k);
        assert_eq!(ip, Some("10.1.2.3".parse().expect("ip")));
        assert!(parse_connect("MOSH CONNECT 1 x").is_none());
    }

    #[test]
    fn ssh_config_forwards() {
        let g = "hostname h\nforwardagent yes\nlocalforward [127.0.0.1]:8080 [localhost]:80\n\
                 localforward 9090 [::1]:90\nremoteforward 7000 [localhost]:7000\n\
                 remoteforward /tmp/a.sock /tmp/b.sock\ndynamicforward 1080\n";
        let f = SshForwards::parse(g);
        assert!(f.agent);
        assert_eq!(f.local.len(), 2);
        assert_eq!(f.local[0].bind, "127.0.0.1:8080");
        assert_eq!(f.local[0].target, "localhost:80");
        assert_eq!(f.local[1].target, "[::1]:90");
        assert_eq!(f.remote.len(), 2);
        assert_eq!(f.remote[1].bind, "/tmp/a.sock");
        assert_eq!(f.remote[1].target, "/tmp/b.sock");
        assert_eq!(f.ignored.len(), 1); // dynamicforward
        assert!(!SshForwards::parse("forwardagent no").agent);
    }

    #[test]
    fn attach_command() {
        let o = BootstrapOptions {
            ssh: vec!["ssh".into()],
            server: "rosh-server".into(),
            host: "h".into(),
            port: None,
            command: vec![],
            remote_ip: RemoteIp::Ssh,
            addr: None,
            family: None,
            scrollback: true,
            attach: Some(Some(42)),
            no_pty: false,
        };
        assert_eq!(remote_command(&o), "rosh-server attach --pid 42");
    }
}
