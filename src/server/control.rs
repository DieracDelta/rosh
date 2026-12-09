//! Per-session control socket: lets a new client take over a running
//! session (`rosh --attach`), e.g. after the original client machine
//! rebooted (mosh #394, #12).
//!
//! Each server listens on `<runtime dir>/rosh-<uid>/<pid>.sock` in a
//! directory only the user can access, so only the session's owner (the
//! same user, logged in over ssh) can attach. Attaching hands out a fresh
//! key; the old client can no longer authenticate.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Directories that may hold the control sockets of this user's sessions,
/// in order of preference.
#[must_use]
pub fn session_dirs() -> Vec<PathBuf> {
    let uid = rustix::process::getuid().as_raw();
    let mut dirs: Vec<PathBuf> = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .into_iter()
        .collect();
    dirs.push(std::env::temp_dir());
    dirs.into_iter()
        .map(|b| b.join(format!("rosh-{uid}")))
        .collect()
}

/// Whether `dir` is a directory of ours that nobody else can put anything
/// in. A socket anywhere else may be another user's: answering `ATTACH`
/// with a server of their own, they would have our client typing into
/// their program.
fn trusted(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(dir).is_ok_and(|meta| {
        meta.is_dir()
            && meta.uid() == rustix::process::getuid().as_raw()
            && meta.mode() & 0o022 == 0
    })
}

/// Status line of a session, as returned by `INFO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub pid: u32,
    /// Milliseconds since the client was last heard from.
    pub idle_ms: u64,
    pub command: String,
}

impl SessionInfo {
    fn to_line(&self) -> String {
        format!(
            "pid={} idle_ms={} command={}",
            self.pid, self.idle_ms, self.command
        )
    }

    fn parse(line: &str) -> Option<Self> {
        let mut pid = None;
        let mut idle_ms = None;
        let (fields, command) = line.trim_end().split_once(" command=")?;
        for kv in fields.split_whitespace() {
            match kv.split_once('=')? {
                ("pid", v) => pid = v.parse().ok(),
                ("idle_ms", v) => idle_ms = v.parse().ok(),
                _ => {}
            }
        }
        Some(Self {
            pid: pid?,
            idle_ms: idle_ms?,
            command: command.to_string(),
        })
    }
}

/// The server side: a non-blocking listener.
pub struct Control {
    pub listener: UnixListener,
    path: PathBuf,
}

impl Control {
    /// # Errors
    /// Fails if the directory or socket cannot be created.
    pub fn bind() -> io::Result<Self> {
        let mut last = io::Error::other("no directory for the control socket");
        for dir in session_dirs() {
            match Self::bind_in(&dir) {
                Ok(c) => return Ok(c),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn bind_in(dir: &Path) -> io::Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        let dir = dir.to_path_buf();
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        // Refuse a directory someone else owns or can write to.
        let meta = std::fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || meta.uid() != rustix::process::getuid().as_raw() {
            return Err(io::Error::other(format!("{} is not ours", dir.display())));
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let path = dir.join(format!("{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, path })
    }

    /// Accept one pending request. `info` describes the session;
    /// `attach` performs a takeover and returns the `ROSH CONNECT` line.
    pub fn handle(&self, info: &SessionInfo, attach: &mut dyn FnMut() -> Option<String>) {
        while let Ok((stream, _)) = self.listener.accept() {
            let _ = serve_one(stream, info, attach);
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn serve_one(
    stream: UnixStream,
    info: &SessionInfo,
    attach: &mut dyn FnMut() -> Option<String>,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let reply = match line.trim() {
        "INFO" => info.to_line(),
        "ATTACH" => attach().unwrap_or_else(|| "ERROR cannot attach".into()),
        _ => "ERROR unknown request".into(),
    };
    (&stream).write_all(format!("{reply}\n").as_bytes())
}

fn request(path: &Path, req: &str) -> io::Result<String> {
    let s = UnixStream::connect(path)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    (&s).write_all(format!("{req}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line)?;
    Ok(line.trim_end().to_string())
}

/// Running sessions of this user (stale sockets are removed).
#[must_use]
pub fn list_sessions() -> Vec<(PathBuf, SessionInfo)> {
    let mut out = Vec::new();
    let entries = session_dirs()
        .into_iter()
        .filter(|d| trusted(d))
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten();
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "sock") {
            continue;
        }
        match request(&path, "INFO") {
            Ok(line) => {
                if let Some(info) = SessionInfo::parse(&line) {
                    out.push((path, info));
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::ConnectionRefused
                    || e.kind() == io::ErrorKind::NotFound =>
            {
                let _ = std::fs::remove_file(&path);
            }
            Err(_) => {}
        }
    }
    out.sort_by_key(|(_, i)| i.pid);
    out
}

/// Choose a session to attach to: the given pid, the only session, or the
/// only one whose client has gone quiet.
///
/// # Errors
/// Returns a message listing the candidates when the choice is ambiguous.
pub fn choose(sessions: &[(PathBuf, SessionInfo)], pid: Option<u32>) -> Result<PathBuf, String> {
    const DETACHED_MS: u64 = 10_000;
    let describe = || {
        sessions
            .iter()
            .map(|(_, i)| {
                format!(
                    "  pid {} (idle {}s): {}",
                    i.pid,
                    i.idle_ms / 1000,
                    i.command
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    if let Some(pid) = pid {
        return sessions
            .iter()
            .find(|(_, i)| i.pid == pid)
            .map(|(p, _)| p.clone())
            .ok_or_else(|| format!("no session with pid {pid}; sessions:\n{}", describe()));
    }
    match sessions {
        [] => Err("no running rosh sessions".into()),
        [(p, _)] => Ok(p.clone()),
        _ => {
            let idle: Vec<_> = sessions
                .iter()
                .filter(|(_, i)| i.idle_ms >= DETACHED_MS)
                .collect();
            match idle.as_slice() {
                [(p, _)] => Ok(p.clone()),
                _ => Err(format!(
                    "several sessions; choose one with --attach-pid:\n{}",
                    describe()
                )),
            }
        }
    }
}

/// Ask the session at `path` to hand over to us; returns its connect line.
///
/// # Errors
/// Fails if the session cannot be reached or refuses.
pub fn attach(path: &Path) -> io::Result<String> {
    let line = request(path, "ATTACH")?;
    if line.starts_with("ROSH CONNECT ") {
        Ok(line)
    } else {
        Err(io::Error::other(line))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_closed_directories_hold_sessions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rosh-trust-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).expect("mkdir");
        let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m));
        mode(0o700).expect("chmod");
        assert!(trusted(&dir));
        // Anyone could have put a socket in these.
        for open in [0o777, 0o770, 0o702] {
            mode(open).expect("chmod");
            assert!(!trusted(&dir), "{open:o}");
        }
        mode(0o700).expect("chmod");
        // Not through a link either (someone else's directory behind it).
        let link = dir.with_extension("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&dir, &link).expect("symlink");
        assert!(!trusted(&link));
        assert!(!trusted(&dir.join("missing")));
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn info_roundtrip_and_choice() {
        let i = SessionInfo {
            pid: 42,
            idle_ms: 12_000,
            command: "-zsh with spaces".into(),
        };
        assert_eq!(SessionInfo::parse(&i.to_line()), Some(i.clone()));
        let busy = SessionInfo {
            pid: 7,
            idle_ms: 100,
            command: "x".into(),
        };
        let s = vec![(PathBuf::from("/a"), i), (PathBuf::from("/b"), busy)];
        assert_eq!(choose(&s, None), Ok(PathBuf::from("/a")));
        assert_eq!(choose(&s, Some(7)), Ok(PathBuf::from("/b")));
        assert!(choose(&s, Some(9)).is_err());
        assert!(choose(&[], None).is_err());
    }
}
