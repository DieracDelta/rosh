//! Pseudo-terminal allocation and the session child process.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

use rustix::fs::{Mode, OFlags};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{InputModes, OptionalActions, Winsize, tcgetattr, tcsetattr, tcsetwinsize};

pub struct Pty {
    pub master: OwnedFd,
    pub child: Child,
}

#[must_use]
pub fn winsize(width: u16, height: u16, xpixel: u16, ypixel: u16) -> Winsize {
    Winsize {
        ws_row: height,
        ws_col: width,
        ws_xpixel: xpixel,
        ws_ypixel: ypixel,
    }
}

/// What to run in the session.
pub struct SessionCommand {
    /// Program and arguments; `None` means the user's login shell.
    pub argv: Option<Vec<OsString>>,
    /// Extra environment for the child.
    pub env: Vec<(OsString, OsString)>,
}

fn login_shell() -> (OsString, OsString) {
    let shell = std::env::var_os("SHELL")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    let base = std::path::Path::new(&shell)
        .file_name()
        .map_or_else(|| shell.clone(), std::ffi::OsStr::to_os_string);
    let mut argv0 = OsString::from("-");
    argv0.push(base);
    (shell, argv0)
}

/// The pty master, close-on-exec.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
fn open_master() -> io::Result<OwnedFd> {
    Ok(openpt(
        OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC,
    )?)
}

/// The pty master, close-on-exec (macOS has no `O_CLOEXEC` for
/// `posix_openpt`; nothing forks between the two calls in rosh-server).
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
fn open_master() -> io::Result<OwnedFd> {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;
    Ok(master)
}

/// Allocate a pty of the given size and start the session in it.
///
/// # Errors
/// Fails if the pty cannot be set up or the program cannot be started.
pub fn spawn(
    cmd: &SessionCommand,
    width: u16,
    height: u16,
    xpixel: u16,
    ypixel: u16,
) -> io::Result<Pty> {
    let master = open_master()?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let name = ptsname(&master, Vec::new())?;
    let slave = rustix::fs::open(
        std::ffi::OsStr::from_bytes(name.as_bytes()),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;

    // The client always speaks UTF-8.
    if let Ok(mut t) = tcgetattr(&slave) {
        t.input_modes |= InputModes::IUTF8;
        let _ = tcsetattr(&slave, OptionalActions::Now, &t);
    }
    tcsetwinsize(&slave, winsize(width, height, xpixel, ypixel))?;

    let mut command = match &cmd.argv {
        Some(argv) if !argv.is_empty() => {
            let mut c = Command::new(&argv[0]);
            c.args(&argv[1..]);
            c
        }
        _ => {
            let (shell, argv0) = login_shell();
            let mut c = Command::new(shell);
            c.arg0(argv0);
            c
        }
    };
    command
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave))
        .env("TERM", "xterm-256color")
        .env_remove("ROSH_KEY")
        // The bootstrap ssh session (and its agent socket) is gone; an
        // agent is only available through rosh's own forwarding (-A).
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("SSH_TTY");
    for (k, v) in &cmd.env {
        command.env(k, v);
    }
    match std::env::var_os("HOME") {
        Some(home) if std::path::Path::new(&home).is_dir() => command.current_dir(home),
        _ => command.current_dir("/"),
    };
    // SAFETY: the closure runs in the forked child before exec and only
    // makes async-signal-safe system calls (setsid, ioctl).
    #[allow(unsafe_code)]
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid()?;
            rustix::process::ioctl_tiocsctty(std::io::stdin().as_fd())?;
            Ok(())
        });
    }
    let child = command.spawn()?;
    crate::sys::set_nonblocking(&master)?;
    Ok(Pty { master, child })
}

pub fn resize(
    master: &OwnedFd,
    width: u16,
    height: u16,
    xpixel: u16,
    ypixel: u16,
) -> io::Result<()> {
    Ok(tcsetwinsize(
        master,
        winsize(width, height, xpixel, ypixel),
    )?)
}
