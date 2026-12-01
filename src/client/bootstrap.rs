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

use anyhow::{Context, Result, anyhow, bail};

use crate::crypto::Key;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Default)]
pub enum RemoteIp {
    /// Resolve the host the way ssh does (`ssh -G`).
    #[default]
    Ssh,
    /// Use the server address the ssh connection arrived on.
    Remote,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Family {
    Inet,
    Inet6,
}

pub struct Connect {
    pub addr: SocketAddr,
    pub key: Key,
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
    let mut words = vec![o.server.clone(), "new".into()];
    for kv in forwarded_env() {
        words.push("-l".into());
        words.push(kv);
    }
    if let Some(p) = &o.port {
        words.push("-p".into());
        words.push(p.clone());
    }
    if !o.scrollback {
        words.push("--scrollback".into());
        words.push("0".into());
    }
    if !o.command.is_empty() {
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

/// Ask ssh how it would resolve `host` (applies `~/.ssh/config`).
fn ssh_hostname(o: &BootstrapOptions) -> Option<String> {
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
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("hostname ").map(str::to_string))
}

fn resolve(host: &str, port: u16, family: Option<Family>) -> Option<SocketAddr> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs().ok()?.collect();
    let pick = |v6: bool| addrs.iter().copied().find(|a| a.is_ipv6() == v6);
    match family {
        Some(Family::Inet) => pick(false),
        Some(Family::Inet6) => pick(true),
        None => addrs.first().copied(),
    }
}

/// Start the server over ssh and return where and how to connect.
///
/// # Errors
/// Fails if ssh fails, the server does not start, or the address cannot be
/// determined.
pub fn start(o: &BootstrapOptions) -> Result<Connect> {
    let (prog, args) = o
        .ssh
        .split_first()
        .ok_or_else(|| anyhow!("empty ssh command"))?;
    let mut child = Command::new(prog)
        .args(args)
        .arg("-T")
        .arg(&o.host)
        .arg("--")
        .arg(remote_command(o))
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("cannot run {prog}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("no ssh stdout"))?;
    let mut found = None;
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        if let Some(c) = parse_connect(&line) {
            found = Some(c);
            break;
        }
        eprintln!("{line}");
    }
    // Do not wait for ssh: reap it in the background.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    let Some((port, key, hint)) = found else {
        bail!(
            "did not find rosh-server startup message (is rosh-server installed on the remote host?)"
        );
    };

    let addr = if let Some(ip) = o.addr {
        SocketAddr::new(ip, port)
    } else {
        let from_ssh = || {
            ssh_hostname(o)
                .or_else(|| Some(o.host.rsplit('@').next().unwrap_or(&o.host).to_string()))
                .and_then(|h| resolve(&h, port, o.family))
        };
        let from_remote = || hint.map(|ip| SocketAddr::new(ip, port));
        match o.remote_ip {
            RemoteIp::Ssh => from_ssh().or_else(from_remote),
            RemoteIp::Remote => from_remote().or_else(from_ssh),
        }
        .ok_or_else(|| anyhow!("cannot determine the server's address; use --addr"))?
    };
    Ok(Connect { addr, key })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("LANG=en_US.UTF-8"), "LANG=en_US.UTF-8");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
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
}
