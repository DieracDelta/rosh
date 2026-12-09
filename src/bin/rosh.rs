//! rosh: mobile shell client.

use std::net::{IpAddr, SocketAddr};
use std::process::ExitCode;

use clap::Parser;
use rosh::channel::Forward;
use rosh::client::bootstrap::{self, BootstrapOptions, Family, RemoteIp};
use rosh::client::overlay::DisplayPreference;
use rosh::client::{ClientOptions, Exit, parse_escape_key, run};
use rosh::crypto::Key;

#[derive(Parser)]
#[command(
    name = "rosh",
    version,
    about = "Mobile shell: a roaming, loss-tolerant remote terminal with local echo",
    after_help = "Examples:\n  rosh user@host\n  rosh --ssh 'ssh -p 2222' host -- tmux attach\n  ROSH_KEY=... rosh --connect 203.0.113.5:60001\n  (export $(rosh --bootstrap host); rosh host)    # start the server first, then connect\n\nA session key is for one run of the client: to connect again (the client\nwas killed, the machine rebooted) use --attach, which gets a new one."
)]
struct Cli {
    /// [user@]host to connect to (anything ssh accepts, including aliases).
    host: Option<String>,
    /// Command to run instead of the login shell.
    #[arg(last = true)]
    command: Vec<String>,
    /// ssh command to use, with options (shell-style quoting).
    #[arg(long, default_value = "ssh", env = "ROSH_SSH")]
    ssh: String,
    /// Path of rosh-server on the remote host.
    #[arg(long, default_value = "rosh-server", env = "ROSH_SERVER")]
    server: String,
    /// Server UDP port or range LOW:HIGH.
    #[arg(short = 'p', long)]
    port: Option<String>,
    /// Local echo prediction.
    #[arg(long, value_enum, default_value_t, env = "ROSH_PREDICTION_DISPLAY")]
    predict: DisplayPreference,
    /// Predict overwrite instead of insert.
    #[arg(long, env = "ROSH_PREDICTION_OVERWRITE")]
    predict_overwrite: bool,
    /// How to find the server's UDP address.
    #[arg(long, value_enum, default_value_t)]
    remote_ip: RemoteIp,
    /// Connect to this IP instead of resolving the host.
    #[arg(long)]
    addr: Option<IpAddr>,
    /// Address family when resolving.
    #[arg(long, value_enum)]
    family: Option<Family>,
    /// Escape key: a character, ^X notation, or "none" (default ^^).
    #[arg(long, env = "ROSH_ESCAPE_KEY")]
    escape_key: Option<String>,
    /// Maximum UDP datagram size in bytes (for VPNs with small MTUs).
    #[arg(long, env = "ROSH_DATAGRAM_SIZE")]
    datagram_size: Option<usize>,
    /// Use the alternate screen like mosh instead of feeding remote output
    /// into the local terminal's scrollback.
    #[arg(long, env = "ROSH_NO_SCROLLBACK")]
    no_scrollback: bool,
    /// Forward a local port: [bind_address:]port:host:hostport (connections
    /// to the local port are made to host:hostport from the server).
    #[arg(short = 'L', value_name = "SPEC", value_parser = Forward::parse)]
    local_forward: Vec<Forward>,
    /// Forward a remote port: [bind_address:]port:host:hostport (the server
    /// listens; connections are made to host:hostport from here).
    #[arg(short = 'R', value_name = "SPEC", value_parser = Forward::parse)]
    remote_forward: Vec<Forward>,
    /// Forward the ssh agent ($SSH_AUTH_SOCK) to the session.
    #[arg(short = 'A', long = "forward-agent")]
    agent: bool,
    /// Take over a running session on the host (after the original client
    /// went away) instead of starting a new one.
    #[arg(long)]
    attach: bool,
    /// Like --attach, choosing the session by server pid
    /// (`rosh-server list` on the host shows them).
    #[arg(long, value_name = "PID")]
    attach_pid: Option<u32>,
    /// A key (character or ^X) that is sent as usual but also quits when the
    /// server has not acknowledged it in time, as on a dead link: set it to
    /// the remote program's detach key.
    #[arg(long, env = "ROSH_QUIT_KEY")]
    quit_key: Option<String>,
    /// Milliseconds to wait for the quit key's acknowledgment.
    #[arg(long, env = "ROSH_QUIT_KEY_TIMEOUT", default_value_t = 1000)]
    quit_key_timeout: u64,
    /// Heartbeat interval in seconds after a minute without typing (saves
    /// battery and radio wakeups; 3 disables the back-off).
    #[arg(
        long,
        value_name = "SECS",
        default_value_t = 10,
        env = "ROSH_IDLE_KEEPALIVE"
    )]
    idle_keepalive: u64,
    /// Ignore ForwardAgent/LocalForward/RemoteForward in ~/.ssh/config.
    #[arg(long)]
    no_ssh_config_forwards: bool,
    /// Run COMMAND with no terminal, its stdin/stdout connected to ours
    /// (like `ssh host -- command`), surviving sleep and roaming.
    #[arg(long, requires = "command")]
    pipe: bool,
    /// Connect directly to a running server (key in $ROSH_KEY), trying the
    /// addresses in order. A host and the options that start the server are
    /// then ignored: a command run with --bootstrap connects when run again
    /// with its output in the environment.
    #[arg(
        long,
        value_name = "IP:PORT[,IP:PORT...]",
        env = "ROSH_CONNECT",
        value_parser = parse_addrs
    )]
    connect: Option<Addrs>,
    /// Only start the server (or with --attach/--attach-pid, take one over)
    /// over ssh: print ROSH_KEY=... and ROSH_CONNECT=... and exit without
    /// touching the terminal. Running the same command with both set in the
    /// environment connects to it. (Forwarding from ~/.ssh/config is not
    /// carried over: give -L/-R/-A to the second run.)
    #[arg(long, conflicts_with = "pipe")]
    bootstrap: bool,
}

/// Server addresses for --connect, in order.
#[derive(Debug, Clone)]
struct Addrs(Vec<SocketAddr>);

fn parse_addrs(s: &str) -> Result<Addrs, String> {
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
    Ok(Addrs(addrs))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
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

    let (key, addrs) = if let Some(Addrs(addrs)) = cli.connect.filter(|_| !cli.bootstrap) {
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
                eprintln!("rosh: {e:#}");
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
                eprintln!("rosh: {e:#}");
                ExitCode::from(255)
            }
        };
    }
    match run(&key, addrs, opts) {
        Ok(Exit::Clean) => ExitCode::SUCCESS,
        Ok(Exit::Unclean) => ExitCode::FAILURE,
        Ok(Exit::Unanswered) => ExitCode::from(255),
        Err(e) => {
            eprintln!("rosh: {e:#}");
            ExitCode::FAILURE
        }
    }
}
