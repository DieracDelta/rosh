//! rosh-server: started over ssh by `rosh`; serves one session.

use std::ffi::OsString;
use std::net::IpAddr;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use rosh::server::{DEFAULT_PORT_HIGH, DEFAULT_PORT_LOW, ServerOptions, run_daemon, run_new};

#[derive(Parser)]
#[command(
    name = "rosh-server",
    version,
    about = "rosh server (normally started by `rosh` over ssh)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start a new session and print `ROSH CONNECT <port> <key> [ip]`.
    New(NewArgs),
    /// Take over a running session from its current client and print
    /// `ROSH CONNECT <port> <key> [ip]` for the new one.
    Attach {
        /// Session to attach (see `list`); default: the only session, or
        /// the only one whose client has gone quiet.
        #[arg(long)]
        pid: Option<u32>,
    },
    /// List this user's running sessions.
    List,
}

#[derive(clap::Args, Clone)]
struct NewArgs {
    /// UDP port or range LOW:HIGH.
    #[arg(short = 'p', long = "port")]
    port: Option<String>,
    /// Local IP address to bind.
    #[arg(short = 'i', long = "ip")]
    ip: Option<IpAddr>,
    /// Environment setting from the client, e.g. LANG=en_US.UTF-8.
    #[arg(short = 'l', long = "locale", value_name = "NAME=VALUE")]
    env: Vec<String>,
    /// Accepted for mosh compatibility; rosh always offers 256 colors.
    #[arg(short = 'c', long = "colors", hide = true)]
    colors: Option<u32>,
    /// Accepted for mosh compatibility.
    #[arg(short = 's', hide = true)]
    s: bool,
    /// Scrollback lines to keep for the client (0 disables).
    #[arg(long, default_value_t = 500)]
    scrollback: usize,
    /// No terminal: the session only runs commands the client asks for
    /// (`rosh --pipe`).
    #[arg(long)]
    no_pty: bool,
    /// Do not detach (debugging): stay in the foreground, log to stderr.
    #[arg(long)]
    foreground: bool,
    #[arg(long, hide = true)]
    daemon_child: bool,
    /// Command to run instead of the login shell.
    #[arg(last = true)]
    command: Vec<OsString>,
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
    let cli = Cli::parse();
    let args = match cli.cmd {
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
