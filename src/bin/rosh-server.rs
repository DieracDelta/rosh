//! rosh-server: started over ssh by `rosh`; serves one session.

use std::ffi::OsString;
use std::net::IpAddr;
use std::process::ExitCode;

use rosh::server::{DEFAULT_PORT_HIGH, DEFAULT_PORT_LOW, ServerOptions, run_daemon, run_new};

const VERSION: &str = concat!("rosh-server ", env!("CARGO_PKG_VERSION"));

const HELP_MAIN: &str = "\
rosh server (normally started by `rosh` over ssh)

Usage: rosh-server <COMMAND>

Commands:
  new     Start a new session and print `ROSH CONNECT <port> <key> [ip]`
  attach  Take over a running session from its current client
  list    List this user's running sessions

Options:
  -h, --help     Print help
  -V, --version  Print version";

const HELP_NEW: &str = "\
Start a new session and print `ROSH CONNECT <port> <key> [ip]`

Usage: rosh-server new [OPTIONS] [-- <COMMAND>...]

Options:
  -p, --port <PORT>            UDP port or range LOW:HIGH
  -i, --ip <IP>                Local IP address to bind
  -l, --locale <NAME=VALUE>    Environment setting from the client
      --scrollback <N>         Scrollback lines to keep for the client (0 disables) [default: 500]
      --no-pty                 No terminal: only run commands from `rosh --pipe`
      --foreground             Do not detach: stay in the foreground, log to stderr
  -h, --help                   Print help";

const HELP_ATTACH: &str = "\
Take over a running session from its current client

Usage: rosh-server attach [OPTIONS]

Options:
      --pid <PID>  Session to attach (see `list`)
  -h, --help       Print help";

const HELP_LIST: &str = "\
List this user's running sessions

Usage: rosh-server list";

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Cmd(Cmd),
    Print(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
enum Cmd {
    New(NewArgs),
    Attach { pid: Option<u32> },
    List,
}

#[derive(Debug, PartialEq, Eq)]
struct NewArgs {
    port: Option<String>,
    ip: Option<IpAddr>,
    env: Vec<String>,
    scrollback: usize,
    no_pty: bool,
    foreground: bool,
    daemon_child: bool,
    command: Vec<OsString>,
}

impl Default for NewArgs {
    fn default() -> Self {
        Self {
            port: None,
            ip: None,
            env: Vec::new(),
            scrollback: 500,
            no_pty: false,
            foreground: false,
            daemon_child: false,
            command: Vec::new(),
        }
    }
}

fn as_str(arg: &OsString) -> Result<&str, String> {
    arg.to_str()
        .ok_or_else(|| format!("non-UTF-8 argument: {}", arg.to_string_lossy()))
}

fn next_val<'a>(
    inline: Option<&'a str>,
    args: &'a [OsString],
    i: &mut usize,
    flag: &str,
) -> Result<&'a str, String> {
    if let Some(v) = inline {
        return Ok(v);
    }
    *i += 1;
    let Some(v) = args.get(*i) else {
        return Err(format!("missing value for {flag}"));
    };
    as_str(v)
}

fn parse_args(args: &[OsString]) -> Result<Parsed, String> {
    let Some(first) = args.first() else {
        return Err(format!("missing command\n\n{HELP_MAIN}"));
    };
    match as_str(first)? {
        "-h" | "--help" => Ok(Parsed::Print(HELP_MAIN)),
        "-V" | "--version" => Ok(Parsed::Print(VERSION)),
        "new" => parse_new(&args[1..]),
        "attach" => parse_attach(&args[1..]),
        "list" => parse_list(&args[1..]),
        other => Err(format!("unknown command: {other}")),
    }
}

fn parse_list(args: &[OsString]) -> Result<Parsed, String> {
    match args {
        [] => Ok(Parsed::Cmd(Cmd::List)),
        [a] if a == "-h" || a == "--help" => Ok(Parsed::Print(HELP_LIST)),
        [a, ..] => Err(format!("unexpected argument: {}", a.to_string_lossy())),
    }
}

fn parse_attach(args: &[OsString]) -> Result<Parsed, String> {
    let mut pid = None;
    let mut i = 0;
    while i < args.len() {
        let s = as_str(&args[i])?;
        if s == "-h" || s == "--help" {
            return Ok(Parsed::Print(HELP_ATTACH));
        }
        if let Some(rest) = s.strip_prefix("--pid") {
            let inline = match rest {
                "" => None,
                r if r.starts_with('=') => Some(&r[1..]),
                _ => return Err(format!("unknown option: {s}")),
            };
            let v = next_val(inline, args, &mut i, "--pid")?;
            pid = Some(v.parse::<u32>().map_err(|_| format!("bad pid: {v}"))?);
        } else {
            return Err(format!("unexpected argument: {s}"));
        }
        i += 1;
    }
    Ok(Parsed::Cmd(Cmd::Attach { pid }))
}

fn parse_new(args: &[OsString]) -> Result<Parsed, String> {
    let mut out = NewArgs::default();
    let mut i = 0;
    while i < args.len() {
        let raw = &args[i];
        if raw == "--" {
            out.command = args[i + 1..].to_vec();
            break;
        }
        let s = as_str(raw)?;
        let (flag, inline) = match s.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (s, None),
        };
        match flag {
            "-h" | "--help" if inline.is_none() => return Ok(Parsed::Print(HELP_NEW)),
            "-p" | "--port" => {
                out.port = Some(next_val(inline, args, &mut i, flag)?.to_string());
            }
            "-i" | "--ip" => {
                let v = next_val(inline, args, &mut i, flag)?;
                out.ip = Some(v.parse::<IpAddr>().map_err(|_| format!("bad ip: {v}"))?);
            }
            "-l" | "--locale" => {
                out.env
                    .push(next_val(inline, args, &mut i, flag)?.to_string());
            }
            "-c" | "--colors" => {
                let v = next_val(inline, args, &mut i, flag)?;
                let _: u32 = v.parse().map_err(|_| format!("bad colors: {v}"))?;
            }
            "-s" if inline.is_none() => {}
            "--scrollback" => {
                let v = next_val(inline, args, &mut i, flag)?;
                out.scrollback = v
                    .parse::<usize>()
                    .map_err(|_| format!("bad scrollback: {v}"))?;
            }
            "--no-pty" if inline.is_none() => out.no_pty = true,
            "--foreground" if inline.is_none() => out.foreground = true,
            "--daemon-child" if inline.is_none() => out.daemon_child = true,
            _ if inline.is_none() && s.len() > 2 && s.starts_with("-p") => {
                out.port = Some(s[2..].to_string());
            }
            _ if inline.is_none() && s.len() > 2 && s.starts_with("-i") => {
                let v = &s[2..];
                out.ip = Some(v.parse::<IpAddr>().map_err(|_| format!("bad ip: {v}"))?);
            }
            _ if inline.is_none() && s.len() > 2 && s.starts_with("-l") => {
                out.env.push(s[2..].to_string());
            }
            _ if inline.is_none() && s.len() > 2 && s.starts_with("-c") => {
                let v = &s[2..];
                let _: u32 = v.parse().map_err(|_| format!("bad colors: {v}"))?;
            }
            _ => return Err(format!("unknown option: {s}")),
        }
        i += 1;
    }
    Ok(Parsed::Cmd(Cmd::New(out)))
}

fn parse_ports(s: Option<&str>) -> Result<(u16, u16), String> {
    let Some(s) = s else {
        return Ok((DEFAULT_PORT_LOW, DEFAULT_PORT_HIGH));
    };
    let parse = |p: &str| p.parse::<u16>().map_err(|_| format!("bad port: {p}"));
    match s.split_once(':') {
        Some((lo, hi)) => {
            let (lo, hi) = (parse(lo)?, parse(hi)?);
            if lo == 0 || lo > hi {
                return Err(format!("bad port range: {s}"));
            }
            Ok((lo, hi))
        }
        None => {
            let p = parse(s)?;
            Ok((p, p))
        }
    }
}

fn env_secs(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok().filter(|&s| s > 0)
}

fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().collect();
    let cmd = match parse_args(&raw[1..]) {
        Ok(Parsed::Print(text)) => {
            println!("{text}");
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Cmd(cmd)) => cmd,
        Err(e) => {
            eprintln!("rosh-server: {e}");
            return ExitCode::from(2);
        }
    };
    let args = match cmd {
        Cmd::New(args) => args,
        Cmd::Attach { pid } => return attach(pid),
        Cmd::List => {
            for (_, i) in rosh::server::control::list_sessions() {
                println!("{}\tidle {}s\t{}", i.pid, i.idle_ms / 1000, i.command);
            }
            return ExitCode::SUCCESS;
        }
    };
    let (port_low, port_high) = match parse_ports(args.port.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("rosh-server: {e}");
            return ExitCode::FAILURE;
        }
    };
    let opts = ServerOptions {
        bind_ip: args.ip,
        port_low,
        port_high,
        env: args
            .env
            .iter()
            .filter_map(|kv| {
                kv.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect(),
        command: (!args.command.is_empty()).then(|| args.command.clone()),
        network_timeout: env_secs("ROSH_SERVER_NETWORK_TMOUT"),
        signal_timeout: env_secs("ROSH_SERVER_SIGNAL_TMOUT"),
        finished_timeout: env_secs("ROSH_SERVER_FINISHED_TMOUT"),
        scrollback: args.scrollback,
        no_pty: args.no_pty,
    };
    if args.foreground || args.daemon_child {
        return match run_daemon(&opts, args.daemon_child) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("rosh-server: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    // Re-run ourselves detached with the same arguments (after "new").
    let pos = raw
        .iter()
        .position(|a| a == "new")
        .map_or(raw.len(), |p| p + 1);
    run_new(&raw[pos..])
}

fn attach(pid: Option<u32>) -> ExitCode {
    use rosh::server::control;
    let sessions = control::list_sessions();
    let path = match control::choose(&sessions, pid) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("rosh-server: {e}");
            return ExitCode::FAILURE;
        }
    };
    match control::attach(&path) {
        Ok(line) => {
            let ip = std::env::var("SSH_CONNECTION")
                .ok()
                .and_then(|s| s.split_whitespace().nth(2).map(str::to_string))
                .unwrap_or_default();
            println!("{line} {ip}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rosh-server: attach failed: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(xs: &[&str]) -> Vec<OsString> {
        xs.iter().map(OsString::from).collect()
    }

    #[test]
    fn parse_new_flags_and_command() {
        let parsed = parse_args(&os(&[
            "new",
            "-s",
            "-c",
            "256",
            "-l",
            "LANG=C.UTF-8",
            "--port=60001:60010",
            "-i127.0.0.1",
            "--scrollback",
            "0",
            "--no-pty",
            "--foreground",
            "--",
            "sh",
            "-c",
            "echo hi",
        ]));
        assert_eq!(
            parsed,
            Ok(Parsed::Cmd(Cmd::New(NewArgs {
                port: Some("60001:60010".into()),
                ip: Some("127.0.0.1".parse().expect("ip")),
                env: vec!["LANG=C.UTF-8".into()],
                scrollback: 0,
                no_pty: true,
                foreground: true,
                daemon_child: false,
                command: os(&["sh", "-c", "echo hi"]),
            })))
        );
    }

    #[test]
    fn parse_attach_and_list() {
        assert_eq!(
            parse_args(&os(&["attach"])),
            Ok(Parsed::Cmd(Cmd::Attach { pid: None }))
        );
        assert_eq!(
            parse_args(&os(&["attach", "--pid", "42"])),
            Ok(Parsed::Cmd(Cmd::Attach { pid: Some(42) }))
        );
        assert_eq!(
            parse_args(&os(&["attach", "--pid=99"])),
            Ok(Parsed::Cmd(Cmd::Attach { pid: Some(99) }))
        );
        assert_eq!(parse_args(&os(&["list"])), Ok(Parsed::Cmd(Cmd::List)));
    }

    #[test]
    fn rejects_unknown_and_missing_values() {
        assert!(parse_args(&os(&[])).is_err());
        assert!(parse_args(&os(&["bogus"])).is_err());
        assert!(parse_args(&os(&["new", "--port"])).is_err());
        assert!(parse_args(&os(&["new", "--unknown"])).is_err());
        assert!(parse_args(&os(&["attach", "--pid", "abc"])).is_err());
        assert!(parse_args(&os(&["list", "extra"])).is_err());
    }
}
