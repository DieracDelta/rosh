//! rosh: mobile shell client (also dispatches to `rosh-server` when invoked via that name).

use std::ffi::OsStr;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::process::ExitCode;

use rosh::channel::Forward;
use rosh::client::bootstrap::{self, BootstrapOptions, Family, RemoteIp};
use rosh::client::overlay::DisplayPreference;
use rosh::client::{ClientOptions, Exit, parse_escape_key, run};
use rosh::crypto::Key;

const VERSION: &str = concat!("rosh ", env!("CARGO_PKG_VERSION"));

const HELP: &str = "\
Mobile shell: a roaming, loss-tolerant remote terminal with local echo

Usage: rosh [OPTIONS] [HOST] [-- <COMMAND>...]

Options:
      --ssh <SSH>                     ssh command to use, with options [env: ROSH_SSH] [default: ssh]
      --server <SERVER>               Path of rosh-server on the remote host [env: ROSH_SERVER] [default: rosh-server]
  -p, --port <PORT>                   Server UDP port or range LOW:HIGH
      --predict <MODE>                Local echo: always, never, adaptive, experimental [env: ROSH_PREDICTION_DISPLAY] [default: adaptive]
      --predict-overwrite             Predict overwrite instead of insert [env: ROSH_PREDICTION_OVERWRITE]
      --remote-ip <MODE>              How to find the server's UDP address: ssh, remote [default: ssh]
      --addr <ADDR>                   Connect to this IP instead of resolving the host
      --family <FAMILY>               Address family when resolving: inet, inet6
      --escape-key <KEY>              Escape key: a character, ^X, or none [env: ROSH_ESCAPE_KEY]
      --datagram-size <BYTES>         Maximum UDP datagram size [env: ROSH_DATAGRAM_SIZE]
      --no-scrollback                 Use the alternate screen instead of local scrollback [env: ROSH_NO_SCROLLBACK]
  -L <SPEC>                           Forward a local port: [bind:]port:host:hostport
  -R <SPEC>                           Forward a remote port: [bind:]port:host:hostport
  -A, --forward-agent                 Forward the ssh agent ($SSH_AUTH_SOCK)
      --attach                        Take over a running session on the host
      --attach-pid <PID>              Take over a running session by server pid
      --quit-key <KEY>                Key that also quits if unanswered [env: ROSH_QUIT_KEY]
      --quit-key-timeout <MS>         Wait time for quit key ack [env: ROSH_QUIT_KEY_TIMEOUT] [default: 1000]
      --idle-keepalive <SECS>         Heartbeat interval while idle [env: ROSH_IDLE_KEEPALIVE] [default: 10]
      --no-ssh-config-forwards        Ignore ForwardAgent/LocalForward/RemoteForward in ~/.ssh/config
      --pipe                          Run COMMAND with no terminal (stdin/stdout)
      --connect <IP:PORT[,...]>       Connect directly to a running server (key in $ROSH_KEY) [env: ROSH_CONNECT]
      --bootstrap                     Start the server over ssh and print ROSH_KEY/ROSH_CONNECT
  -h, --help                          Print help
  -V, --version                       Print version

Examples:
  rosh user@host
  rosh --ssh 'ssh -p 2222' host -- tmux attach
  ROSH_KEY=... rosh --connect 203.0.113.5:60001
  (export $(rosh --bootstrap host); rosh host)    # start the server first, then connect

A session key is for one run of the client: to connect again (the client
was killed, the machine rebooted) use --attach, which gets a new one.";

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Run(Box<Cli>),
    Print(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
struct Cli {
    host: Option<String>,
    command: Vec<String>,
    ssh: String,
    server: String,
    port: Option<String>,
    predict: DisplayPreference,
    predict_overwrite: bool,
    remote_ip: RemoteIp,
    addr: Option<IpAddr>,
    family: Option<Family>,
    escape_key: Option<String>,
    datagram_size: Option<usize>,
    no_scrollback: bool,
    local_forward: Vec<Forward>,
    remote_forward: Vec<Forward>,
    agent: bool,
    attach: bool,
    attach_pid: Option<u32>,
    quit_key: Option<String>,
    quit_key_timeout: u64,
    idle_keepalive: u64,
    no_ssh_config_forwards: bool,
    pipe: bool,
    connect: Option<Vec<SocketAddr>>,
    bootstrap: bool,
}

fn parse_addrs(s: &str) -> Result<Vec<SocketAddr>, String> {
    let addrs = s
        .split(',')
        .map(|a| {
            a.trim()
                .parse::<SocketAddr>()
                .map_err(|e| format!("{a}: {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if addrs.is_empty() {
        return Err("no address".into());
    }
    Ok(addrs)
}

fn parse_bool_env(name: &str, v: &str) -> Result<bool, String> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("bad boolean in {name}: {v}")),
    }
}

fn next_val<'a>(
    inline: Option<&'a str>,
    args: &'a [String],
    i: &mut usize,
    flag: &str,
) -> Result<&'a str, String> {
    if let Some(v) = inline {
        return Ok(v);
    }
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_args<F>(args: &[String], mut env: F) -> Result<Parsed, String>
where
    F: FnMut(&str) -> Option<String>,
{
    let non_empty = |k: &str, env: &mut F| env(k).filter(|v| !v.is_empty());

    let mut cli = Cli {
        host: None,
        command: Vec::new(),
        ssh: non_empty("ROSH_SSH", &mut env).unwrap_or_else(|| "ssh".into()),
        server: non_empty("ROSH_SERVER", &mut env).unwrap_or_else(|| "rosh-server".into()),
        port: None,
        predict: match non_empty("ROSH_PREDICTION_DISPLAY", &mut env) {
            Some(v) => v
                .parse()
                .map_err(|e| format!("ROSH_PREDICTION_DISPLAY: {e}"))?,
            None => DisplayPreference::default(),
        },
        predict_overwrite: match non_empty("ROSH_PREDICTION_OVERWRITE", &mut env) {
            Some(v) => parse_bool_env("ROSH_PREDICTION_OVERWRITE", &v)?,
            None => false,
        },
        remote_ip: RemoteIp::default(),
        addr: None,
        family: None,
        escape_key: non_empty("ROSH_ESCAPE_KEY", &mut env),
        datagram_size: match non_empty("ROSH_DATAGRAM_SIZE", &mut env) {
            Some(v) => Some(
                v.parse()
                    .map_err(|_| format!("bad ROSH_DATAGRAM_SIZE: {v}"))?,
            ),
            None => None,
        },
        no_scrollback: match non_empty("ROSH_NO_SCROLLBACK", &mut env) {
            Some(v) => parse_bool_env("ROSH_NO_SCROLLBACK", &v)?,
            None => false,
        },
        local_forward: Vec::new(),
        remote_forward: Vec::new(),
        agent: false,
        attach: false,
        attach_pid: None,
        quit_key: non_empty("ROSH_QUIT_KEY", &mut env),
        quit_key_timeout: match non_empty("ROSH_QUIT_KEY_TIMEOUT", &mut env) {
            Some(v) => v
                .parse()
                .map_err(|_| format!("bad ROSH_QUIT_KEY_TIMEOUT: {v}"))?,
            None => 1000,
        },
        idle_keepalive: match non_empty("ROSH_IDLE_KEEPALIVE", &mut env) {
            Some(v) => v
                .parse()
                .map_err(|_| format!("bad ROSH_IDLE_KEEPALIVE: {v}"))?,
            None => 10,
        },
        no_ssh_config_forwards: false,
        pipe: false,
        connect: match non_empty("ROSH_CONNECT", &mut env) {
            Some(v) => Some(parse_addrs(&v).map_err(|e| format!("ROSH_CONNECT: {e}"))?),
            None => None,
        },
        bootstrap: false,
    };

    let mut i = 0;
    while i < args.len() {
        let s = args[i].as_str();
        if s == "--" {
            cli.command = args[i + 1..].to_vec();
            break;
        }
        let (flag, inline) = match s.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (s, None),
        };
        match flag {
            "-h" | "--help" if inline.is_none() => return Ok(Parsed::Print(HELP)),
            "-V" | "--version" if inline.is_none() => return Ok(Parsed::Print(VERSION)),
            "--ssh" => cli.ssh = next_val(inline, args, &mut i, flag)?.to_string(),
            "--server" => cli.server = next_val(inline, args, &mut i, flag)?.to_string(),
            "-p" | "--port" => cli.port = Some(next_val(inline, args, &mut i, flag)?.to_string()),
            "--predict" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.predict = v.parse().map_err(|e| format!("--predict: {e}"))?;
            }
            "--predict-overwrite" if inline.is_none() => cli.predict_overwrite = true,
            "--remote-ip" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.remote_ip = v.parse().map_err(|e| format!("--remote-ip: {e}"))?;
            }
            "--addr" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.addr = Some(v.parse().map_err(|_| format!("bad --addr: {v}"))?);
            }
            "--family" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.family = Some(v.parse().map_err(|e| format!("--family: {e}"))?);
            }
            "--escape-key" => {
                cli.escape_key = Some(next_val(inline, args, &mut i, flag)?.to_string());
            }
            "--datagram-size" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.datagram_size =
                    Some(v.parse().map_err(|_| format!("bad --datagram-size: {v}"))?);
            }
            "--no-scrollback" if inline.is_none() => cli.no_scrollback = true,
            "-L" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.local_forward
                    .push(Forward::parse(v).map_err(|e| format!("-L {v}: {e}"))?);
            }
            "-R" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.remote_forward
                    .push(Forward::parse(v).map_err(|e| format!("-R {v}: {e}"))?);
            }
            "-A" | "--forward-agent" if inline.is_none() => cli.agent = true,
            "--attach" if inline.is_none() => cli.attach = true,
            "--attach-pid" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.attach_pid = Some(v.parse().map_err(|_| format!("bad --attach-pid: {v}"))?);
            }
            "--quit-key" => {
                cli.quit_key = Some(next_val(inline, args, &mut i, flag)?.to_string());
            }
            "--quit-key-timeout" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.quit_key_timeout = v
                    .parse()
                    .map_err(|_| format!("bad --quit-key-timeout: {v}"))?;
            }
            "--idle-keepalive" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.idle_keepalive = v
                    .parse()
                    .map_err(|_| format!("bad --idle-keepalive: {v}"))?;
            }
            "--no-ssh-config-forwards" if inline.is_none() => cli.no_ssh_config_forwards = true,
            "--pipe" if inline.is_none() => cli.pipe = true,
            "--connect" => {
                let v = next_val(inline, args, &mut i, flag)?;
                cli.connect = Some(parse_addrs(v).map_err(|e| format!("--connect: {e}"))?);
            }
            "--bootstrap" if inline.is_none() => cli.bootstrap = true,
            _ if inline.is_none() && s.len() > 2 && s.starts_with("-p") => {
                cli.port = Some(s[2..].to_string());
            }
            _ if inline.is_none() && s.len() > 2 && s.starts_with("-L") => {
                let v = &s[2..];
                cli.local_forward
                    .push(Forward::parse(v).map_err(|e| format!("-L {v}: {e}"))?);
            }
            _ if inline.is_none() && s.len() > 2 && s.starts_with("-R") => {
                let v = &s[2..];
                cli.remote_forward
                    .push(Forward::parse(v).map_err(|e| format!("-R {v}: {e}"))?);
            }
            _ if s.starts_with('-') => return Err(format!("unknown option: {s}")),
            _ if cli.host.is_none() => cli.host = Some(s.to_string()),
            _ => {
                return Err(format!(
                    "unexpected argument: {s} (use `--` before a remote command)"
                ));
            }
        }
        i += 1;
    }

    if cli.pipe && cli.bootstrap {
        return Err("--pipe cannot be used with --bootstrap".into());
    }
    if cli.pipe && cli.command.is_empty() {
        return Err("--pipe requires a command after `--`".into());
    }
    Ok(Parsed::Run(Box::new(cli)))
}

fn invoked_as_server() -> bool {
    std::env::args_os()
        .next()
        .is_some_and(|arg0| Path::new(&arg0).file_name() == Some(OsStr::new("rosh-server")))
}

fn main() -> ExitCode {
    if invoked_as_server() {
        return rosh::server::cli::main();
    }
    let raw: Vec<String> = match std::env::args_os()
        .skip(1)
        .map(|a| {
            a.into_string()
                .map_err(|o| format!("non-UTF-8 argument: {}", o.to_string_lossy()))
        })
        .collect()
    {
        Ok(a) => a,
        Err(e) => {
            eprintln!("rosh: {e}");
            return ExitCode::from(2);
        }
    };
    let cli = match parse_args(&raw, |k| std::env::var(k).ok()) {
        Ok(Parsed::Print(text)) => {
            println!("{text}");
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Run(cli)) => *cli,
        Err(e) => {
            eprintln!("rosh: {e}");
            return ExitCode::from(2);
        }
    };

    let escape_key = match cli.escape_key.as_deref().map(parse_escape_key) {
        None => Some(0x1e),
        Some(Some(k)) => k,
        Some(None) => {
            eprintln!("rosh: bad escape key (use a character, ^X, or none)");
            return ExitCode::FAILURE;
        }
    };
    let quit_key = match cli.quit_key.as_deref().map(parse_escape_key) {
        None | Some(Some(None)) => None,
        Some(Some(Some(k))) if Some(k) != escape_key => Some(k),
        Some(_) => {
            eprintln!("rosh: bad quit key (a character or ^X, not the escape key)");
            return ExitCode::FAILURE;
        }
    };
    let mut opts = ClientOptions {
        predict: cli.predict,
        predict_overwrite: cli.predict_overwrite,
        escape_key,
        datagram_size: cli.datagram_size,
        scrollback: !cli.no_scrollback,
        local_forwards: cli.local_forward,
        remote_forwards: cli.remote_forward,
        agent: cli.agent,
        idle_keepalive: cli.idle_keepalive.saturating_mul(1000),
        idle_after: std::env::var("ROSH_IDLE_AFTER_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60_000),
        quit_key,
        quit_key_timeout: cli.quit_key_timeout.max(1),
    };

    let (key, addrs) = if let Some(addrs) = cli.connect.filter(|_| !cli.bootstrap) {
        let Some(key) = std::env::var("ROSH_KEY")
            .ok()
            .and_then(|k| Key::from_base64(&k).ok())
        else {
            eprintln!("rosh: --connect needs the session key in $ROSH_KEY");
            return ExitCode::FAILURE;
        };
        (key, addrs)
    } else {
        let Some(host) = cli.host else {
            eprintln!("rosh: missing host (see --help)");
            return ExitCode::FAILURE;
        };
        let ssh = match bootstrap::shell_words(&cli.ssh) {
            Ok(w) if !w.is_empty() => w,
            Ok(_) => {
                eprintln!("rosh: --ssh is empty");
                return ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("rosh: --ssh: {e}");
                return ExitCode::FAILURE;
            }
        };
        let b = BootstrapOptions {
            ssh,
            server: cli.server,
            host,
            port: cli.port,
            command: cli.command.clone(),
            remote_ip: cli.remote_ip,
            addr: cli.addr,
            family: cli.family,
            scrollback: !cli.no_scrollback,
            attach: (cli.attach || cli.attach_pid.is_some()).then_some(cli.attach_pid),
            no_pty: cli.pipe,
        };
        match bootstrap::start(&b) {
            Ok(c) if cli.bootstrap => {
                let addrs: Vec<String> = c.addrs.iter().map(ToString::to_string).collect();
                println!("ROSH_KEY={}", c.key.to_base64());
                println!("ROSH_CONNECT={}", addrs.join(","));
                return ExitCode::SUCCESS;
            }
            Ok(c) => {
                if !cli.no_ssh_config_forwards {
                    let f = c.ssh_forwards;
                    opts.agent |= f.agent;
                    opts.local_forwards.extend(f.local);
                    opts.remote_forwards.extend(f.remote);
                    for i in f.ignored {
                        eprintln!("rosh: not supported, ignoring ssh setting: {i}");
                    }
                }
                (c.key, c.addrs)
            }
            Err(e) => {
                eprintln!("rosh: {e}");
                if e.downcast_ref::<bootstrap::ServerMissing>().is_some() {
                    return ExitCode::from(bootstrap::ServerMissing::EXIT_CODE);
                }
                return ExitCode::FAILURE;
            }
        }
    };

    if cli.pipe {
        return match rosh::client::pipe::run(&key, addrs, cli.command, &opts) {
            Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(255)),
            Err(e) => {
                eprintln!("rosh: {e}");
                ExitCode::from(255)
            }
        };
    }
    match run(&key, addrs, opts) {
        Ok(Exit::Clean) => ExitCode::SUCCESS,
        Ok(Exit::Unclean) => ExitCode::FAILURE,
        Ok(Exit::Unanswered) => ExitCode::from(255),
        Err(e) => {
            eprintln!("rosh: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|&x| x.to_string()).collect()
    }

    #[test]
    fn parses_common_client_flags_and_env() {
        let env = |k: &str| match k {
            "ROSH_SSH" => Some("ssh -p 2222".to_string()),
            "ROSH_PREDICTION_DISPLAY" => Some("always".to_string()),
            "ROSH_NO_SCROLLBACK" => Some("1".to_string()),
            _ => None,
        };
        let Parsed::Run(cli) = parse_args(
            &s(&[
                "-A",
                "-L",
                "8080:localhost:80",
                "-R9000:localhost:9000",
                "--port=60001:60010",
                "--remote-ip",
                "remote",
                "--family=inet6",
                "--attach-pid",
                "42",
                "user@host",
                "--",
                "tmux",
                "attach",
            ]),
            env,
        )
        .expect("parse") else {
            panic!("expected Run");
        };
        assert_eq!(cli.ssh, "ssh -p 2222");
        assert_eq!(cli.predict, DisplayPreference::Always);
        assert!(cli.no_scrollback);
        assert!(cli.agent);
        assert_eq!(cli.local_forward.len(), 1);
        assert_eq!(cli.remote_forward.len(), 1);
        assert_eq!(cli.port.as_deref(), Some("60001:60010"));
        assert_eq!(cli.remote_ip, RemoteIp::Remote);
        assert_eq!(cli.family, Some(Family::Inet6));
        assert_eq!(cli.attach_pid, Some(42));
        assert_eq!(cli.host.as_deref(), Some("user@host"));
        assert_eq!(cli.command, s(&["tmux", "attach"]));
    }

    #[test]
    fn enforces_pipe_and_bootstrap_rules() {
        assert!(parse_args(&s(&["--pipe", "host"]), |_| None).is_err());
        assert!(parse_args(&s(&["--pipe", "--bootstrap", "host", "--", "id"]), |_| None).is_err());
        assert!(parse_args(&s(&["--pipe", "host", "--", "id"]), |_| None).is_ok());
        assert!(parse_args(&s(&["--unknown"]), |_| None).is_err());
        assert!(parse_args(&s(&["a", "b"]), |_| None).is_err());
    }
}
