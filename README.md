# rosh

A mobile shell in Rust: a remote terminal that survives roaming, sleep and
packet loss, with local echo prediction. It starts from
[mosh](https://mosh.org)'s state-synchronization model and speculative
echo, then replaces the wire format and loss-recovery layer while fixing a
number of mosh's long-standing problems along the way. See
[DESIGN.md](DESIGN.md) for the analysis of mosh, the changes and the wire
protocol, and [BENCHMARKS.md](BENCHMARKS.md) for measurements against
mosh.

rosh is not wire-compatible with mosh: both ends must be rosh.

![Time from a key to its echo: mosh 9.7 ms, rosh 1.4 ms on a fast link; on a link losing 10% of packets, 95th percentile 274 ms against 89 ms](bench/charts/typing.svg)

![On a link losing 10% of packets, 9 full-screen redraws in 10 are on screen within 0.17 s with rosh, 0.89 s with mosh](bench/charts/lossy.svg)

More in [BENCHMARKS.md](BENCHMARKS.md).

Platforms: Linux (client and server, tested) and macOS (client and server;
builds for aarch64/x86_64-apple-darwin, waits with `select` there because
macOS `poll` does not support terminals; ECN is Linux-only).

## Highlights

* Remote output scrolls into your **local terminal's scrollback** (mosh's
  most requested feature); `--no-scrollback` gives the mosh behavior.
* No deadlock on large pastes, no aborts on 0x0 windows or flaky sockets,
  no hangs when ssh does not exit.
* Large redraws keep making progress on slow, lossy links (fragments from
  retransmissions are combined), and on a link that loses packets
  redraws and typing rarely wait for a retransmission at all: large
  updates carry repair packets, and keystrokes and their echoes go
  twice.
* About half the server CPU of mosh for a large output flood.
* Port forwarding (`-L`, `-R`) and ssh-agent forwarding (`-A`) that survive
  roaming and sleep like the terminal does.
* Alternate screen support (the shell's screen comes back after `vim`),
  DECSCUSR cursor shapes, DEC line drawing, OSC 52 up to 64 KB.
* One binary per side. No Perl, protobuf, OpenSSL or locale
  requirements; ChaCha20-Poly1305 with 256-bit keys; the session key never
  leaves the client process.

## Usage

```sh
rosh user@host                         # login shell
rosh host -- tmux new -A -s main       # run a command
rosh --ssh 'ssh -p 2222 -J bastion' host
rosh --predict always host             # always show local echo
rosh -A -L 8080:localhost:80 -R 9000:localhost:9000 host   # agent + port forwarding
```

`rosh-server` must be on the remote `PATH` (or pass `--server /path/to/rosh-server`).
The server listens on a UDP port in 60001–60999 (`-p PORT` or `-p LOW:HIGH`
to choose), so that range must be open in the server's firewall.

While connected, `Ctrl-^ .` quits, `Ctrl-^ Ctrl-Z` suspends, `Ctrl-^ i`
shows connection details, and `Ctrl-^ ^` sends a literal `Ctrl-^`.

```sh
rosh --attach host                     # take over a running session (e.g. after a reboot)
rosh --pipe host -- some-daemon --stdio  # no terminal: stdin/stdout to a remote command
```

### Client options

| option | env | meaning |
|---|---|---|
| `--ssh CMD` | `ROSH_SSH` | ssh command and options (default `ssh`) |
| `--server CMD` | `ROSH_SERVER` | remote server command (default `rosh-server`) |
| `-p PORT[:HIGH]` | | server UDP port or range |
| `--predict MODE` | `ROSH_PREDICTION_DISPLAY` | `adaptive` (default), `always`, `never`, `experimental` |
| `--predict-overwrite` | `ROSH_PREDICTION_OVERWRITE` | predict overwrite instead of insert |
| `--no-scrollback` | `ROSH_NO_SCROLLBACK` | use the alternate screen instead of the local scrollback |
| `--escape-key K` | `ROSH_ESCAPE_KEY` | a character, `^X` notation, or `none` (default `^^`) |
| `--datagram-size N` | `ROSH_DATAGRAM_SIZE` | max UDP payload, for VPNs with small MTUs (default 1200) |
| `--remote-ip ssh\|remote` | | find the server address via `ssh -G` (default) or from the server's `SSH_CONNECTION` |
| `--addr IP` | | connect to this address instead |
| `--family inet\|inet6` | | address family when resolving |
| `-L [bind:]port:host:hostport` | | listen locally; connections go to host:hostport from the server |
| `-R [bind:]port:host:hostport` | | listen on the server; connections go to host:hostport from here |
| `-A` | | forward the ssh agent (`$SSH_AUTH_SOCK`) to the session |
| | | (`-L`/`-R` also take unix socket paths on either side, as ssh does) |
| `--quit-key K` | `ROSH_QUIT_KEY` | a key sent as usual that also quits (status 255) if the server does not acknowledge it within `--quit-key-timeout` ms (default 1000), as on a dead link; e.g. a multiplexer's detach key |
| `--attach`, `--attach-pid PID` | | take over a running session on the host instead of starting one |
| `--pipe` | | run the command without a terminal, stdin/stdout/exit code passed through |
| `--idle-keepalive SECS` | `ROSH_IDLE_KEEPALIVE` | heartbeat interval after a minute idle (default 10; 3 disables) |
| `--no-ssh-config-forwards` | | ignore `ForwardAgent`/`LocalForward`/`RemoteForward` from `~/.ssh/config` |
| `--connect IP:PORT` | `ROSH_KEY` | attach to an already started server (key from the environment) |

### Server options (`rosh-server new`)

`-p PORT[:HIGH]`, `-i IP` (bind address), `-l NAME=VALUE` (locale and
`COLORTERM` from the client; locale is used only if the server's own locale
is not UTF-8), `--scrollback N` (lines kept for the client, default 500,
0 disables), `--no-pty` (for `--pipe`), `--foreground` (do not detach; for
debugging), `-- command...`. `rosh-server list` shows the user's sessions;
`rosh-server attach [--pid PID]` hands one to a new client.

Environment: `ROSH_SERVER_NETWORK_TMOUT=SECONDS` exits after that long
without hearing from the client (for `--pipe` sessions, a day unless set);
`ROSH_SERVER_FINISHED_TMOUT=SECONDS` ends a `--pipe` session whose command
has exited once its client has been silent that long (default 60);
`ROSH_SERVER_SIGNAL_TMOUT=SECONDS` makes `SIGUSR1` end sessions idle that
long; `ROSH_SERVER_LOG=PATH` keeps the detached server's stderr.

Terminal sessions wait for their client however long it is away, as mosh's
do. `--pipe` sessions carry programs' streams, which connect again: so a
client killed without a goodbye does not leave its server running for good,
and a `rosh --pipe` client exits (255) once its server has been silent for
two minutes of this machine's waking time (`ROSH_PIPE_SILENCE_TMOUT=SECONDS`),
rather than waiting on a server that is gone.

Starting a server by hand (for example where ssh is not available):

```sh
server$ rosh-server new
ROSH CONNECT 60001 ab3...Kq 
client$ ROSH_KEY=ab3...Kq rosh --connect 203.0.113.5:60001
```

## Nix

Add the overlay to your nixpkgs: `pkgs.rosh` (both programs) is then built
by your nixpkgs, with its Rust. This flake's own nixpkgs (its only input)
is not used or fetched for that; `inputs.rosh.inputs.nixpkgs.follows =
"nixpkgs"` keeps it out of your lock file as well.

```nix
{
  inputs.rosh.url = "git+https://forgejo.desktop.restivo.me/jrestivo/rosh.git";
  # nixpkgs.overlays = [ rosh.overlays.default ];
  # environment.systemPackages = [ pkgs.rosh ];
}
```

On NixOS the module does that and opens the firewall:

```nix
  # in a nixosSystem's modules:
  #   rosh.nixosModules.default
  #   { programs.rosh.enable = true; }   # installs rosh + rosh-server, opens UDP 60001-60999
```

`programs.rosh.openFirewall` (default true), `programs.rosh.firewallInterfaces`
(e.g. `[ "tailscale0" ]`; empty means all interfaces) and
`programs.rosh.portRange` control the firewall. The module builds rosh from
the system's own `pkgs` too (it uses `pkgs.rosh` where the overlay is
applied).

## Building

```sh
nix build                       # binaries in result/bin, runs all tests
nix develop -c cargo test
nix develop -c cargo clippy --all-targets
nix develop -c cargo run --release --example emubench
```

Plain `cargo build --release` works too (Rust 2024 edition; pure-Rust crates, no third-party C libraries).

## Layout

| path | contents |
|---|---|
| `src/wire.rs` | varint/bytes codec |
| `src/crypto.rs` | ChaCha20-Poly1305 sessions, keys |
| `src/network/` | sans-IO datagram layer (`connection`), fragments, SSP (`transport`) |
| `src/user.rs` | client→server state: the input stream |
| `src/terminal/` | cells, framebuffer, emulator (on `vte`), display diff, `Complete` (server→client state) |
| `src/channel.rs` | forwarding: channel events, credit windows, socket multiplexer |
| `src/client/` | client loop, prediction and status overlays, ssh bootstrap |
| `src/server/` | server loop, pty |
| `tests/` | display fuzzing, network simulation, real-binary end-to-end tests |

## License

GPL-3.0-or-later, like mosh, whose design and algorithms rosh follows.
