//! Single-instance plumbing: the tray app listens on a Unix socket and
//! other invocations (`flatshot-rs`, `flatshot-rs --full`, ...) hand it commands.
//!
//! The socket lives in a folder only this user can enter
//! (`$XDG_RUNTIME_DIR/flatshot-rs`), and both ends check that the other runs
//! as the same user (SO_PEERCRED), so no other account can talk to the tray
//! or pose as it. Each graphical session has its own socket and single-instance lock.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// The longest command line accepted.
const MAX_LINE: usize = 8192;

fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Our private runtime folder: created if missing, and checked to be ours
/// and closed to others if it exists.
pub fn runtime_dir() -> io::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute());
    let mut candidates = Vec::new();
    if let Some(b) = base.filter(|b| secure_dir(b).is_ok()) {
        candidates.push(b.join(crate::APP_ID));
    }
    // Without one: the temp folder, unless someone else took the name
    // there first; then (as every Flatshot of ours concludes alike) the cache.
    candidates.push(std::env::temp_dir().join(format!("{}-{}.run", crate::APP_ID, uid())));
    candidates.push(crate::config::cache_home().join(crate::APP_ID).join("run"));
    let mut last = io::Error::other("no runtime folder");
    for dir in candidates {
        match fs::DirBuilder::new().mode(0o700).recursive(true).create(&dir).and_then(|()| secure_dir(&dir)) {
            Ok(()) => return Ok(dir),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// A real folder (not a link), owned by us, that nobody else can use.
fn secure_dir(dir: &std::path::Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::other(format!("{} is not a folder", dir.display())));
    }
    if meta.uid() != uid() {
        return Err(io::Error::other(format!("{} belongs to someone else", dir.display())));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other(format!("{} is open to other users", dir.display())));
    }
    Ok(())
}

/// Include the login session (when supplied) and the active graphical backend.
/// A nested compositor can share the outer login ID. Xwayland's DISPLAY,
/// however, need not be exported to every Wayland client.
#[derive(Clone)]
struct Session(String);

impl Session {
    fn current() -> io::Result<Self> {
        // The Wayland client library consumes WAYLAND_SOCKET on connection.
        // Keep the routing decision made before the tray opens its display.
        static SESSION: std::sync::OnceLock<io::Result<Session>> = std::sync::OnceLock::new();
        SESSION.get_or_init(Self::from_environment).as_ref().cloned().map_err(|e| io::Error::new(e.kind(), e.to_string()))
    }

    fn from_environment() -> io::Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        if std::env::var_os("WAYLAND_SOCKET").is_some() {
            return Err(io::Error::other("inherited Wayland connection has no stable display identity"));
        }
        let login = std::env::var_os("XDG_SESSION_ID");
        let wayland = std::env::var_os("WAYLAND_DISPLAY").filter(|s| !s.is_empty()).map(PathBuf::from);
        let wayland = match wayland {
            Some(path) if path.is_relative() => {
                let runtime = std::env::var_os("XDG_RUNTIME_DIR")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .ok_or_else(|| io::Error::other("relative Wayland display without absolute runtime directory"))?;
                Some(runtime.join(path))
            }
            path => path,
        };
        let x11 = std::env::var_os("DISPLAY");
        Self::from_parts(login.as_deref().map(OsStrExt::as_bytes), wayland.as_deref().map(|p| p.as_os_str().as_bytes()), x11.as_deref().map(OsStrExt::as_bytes))
    }

    fn from_parts(login: Option<&[u8]>, wayland: Option<&[u8]>, x11: Option<&[u8]>) -> io::Result<Self> {
        let (backend, display) = if let Some(display) = wayland.filter(|d| !d.is_empty()) {
            ("w", display)
        } else if let Some(display) = x11.filter(|d| !d.is_empty()) {
            ("x", display)
        } else {
            return Err(io::Error::other("missing graphical display identity"));
        };
        let login = login.unwrap_or_default();
        if login.len() + display.len() > 1024 {
            return Err(io::Error::other("graphical session identity too long"));
        }
        fn hex(bytes: &[u8]) -> String {
            bytes.iter().map(|byte| format!("{byte:02x}")).collect()
        }
        Ok(Self(format!("{backend}-{}-{}", hex(login), hex(display))))
    }

    // Stable, fixed-length names fit sockaddr_un. The server compares the
    // full identity before dispatch, even if two names happen to collide.
    fn basename(&self) -> String {
        let hash = self.0.bytes().fold(0xcbf29ce484222325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3));
        format!("ipc-{hash:016x}")
    }

    fn command<'a>(&self, line: &'a str) -> Option<&'a str> {
        let (session, command) = line.split_once(' ')?;
        (session == self.0).then_some(command)
    }
}

pub fn socket_path() -> io::Result<PathBuf> {
    Ok(runtime_dir()?.join(Session::current()?.basename()))
}

/// Is the other end of `stream` this same user?
fn same_user(stream: &UnixStream) -> bool {
    match rustix::net::sockopt::socket_peercred(stream.as_fd()) {
        Ok(cred) => cred.uid.as_raw() == uid(),
        Err(_) => false,
    }
}

fn connect(path: &std::path::Path, timeout: Duration) -> Option<UnixStream> {
    let stream = UnixStream::connect(path).ok()?;
    if !same_user(&stream) {
        crate::warn!("ignoring {}: it isn't served by this user", path.display());
        return None;
    }
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    Some(stream)
}

fn exchange(path: &std::path::Path, session: &Session, command: &str, timeout: Duration) -> Option<String> {
    let mut stream = connect(path, timeout)?;
    let command = command.replace(['\n', '\r'], " ");
    if command.len() >= MAX_LINE {
        return None;
    }
    let line = format!("{} {command}\n", session.0);
    stream.write_all(line.as_bytes()).ok()?;
    let mut reply = Vec::new();
    let mut reader = BufReader::new((&stream).take(MAX_LINE as u64 * 8));
    reader.read_until(b'\n', &mut reply).ok()?;
    let text = String::from_utf8_lossy(&reply).trim().to_string();
    text.strip_prefix("ok").map(|rest| rest.trim().to_string())
}

/// Deliver a command to the running tray app. False if none answers.
pub fn send(command: &str) -> bool {
    send_timeout(command, Duration::from_millis(1500))
}

pub fn send_timeout(command: &str, timeout: Duration) -> bool {
    query(command, timeout).is_some()
}

/// Send `command` and return the reply after "ok" (None if no tray app answers).
pub fn query(command: &str, timeout: Duration) -> Option<String> {
    let session = Session::current().ok()?;
    exchange(&runtime_dir().ok()?.join(session.basename()), &session, command, timeout)
}

/// The Python Flatshot's tray socket (QLocalServer in the temp folder):
/// it runs alongside, on its own.
pub fn legacy_socket() -> PathBuf {
    std::env::temp_dir().join(format!("flatshot-{}", uid()))
}

// Limit descriptors, work per GUI turn, and the lifetime of an entire exchange.
const MAX_CLIENTS: usize = 8;
const ACCEPT_BUDGET: usize = 4;
const CLIENT_LIFETIME: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

struct Client<S> {
    stream: S,
    expires: Instant,
    line: Vec<u8>,
    reply: Option<(Vec<u8>, usize)>,
}

impl<S: Read + Write> Client<S> {
    fn new(stream: S, now: Instant) -> Self {
        Self { stream, expires: now + CLIENT_LIFETIME, line: Vec::new(), reply: None }
    }

    /// At most one nonblocking read and one write per turn. Keep the client
    /// only while an incomplete request or reply still has time to finish.
    fn poll(&mut self, now: Instant, session: &Session, status: &dyn Fn() -> String, commands: &mut Vec<String>) -> bool {
        if now >= self.expires {
            return false;
        }
        if self.reply.is_none() {
            let mut chunk = [0; 4096];
            let count = match self.stream.read(&mut chunk) {
                Ok(0) => return false,
                Ok(count) => count,
                Err(e) => return matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted),
            };
            let newline = chunk[..count].iter().position(|b| *b == b'\n');
            let end = newline.unwrap_or(count);
            if self.line.len() + end >= MAX_LINE + session.0.len() + 1 {
                return false;
            }
            self.line.extend_from_slice(&chunk[..end]);
            if newline.is_none() {
                return true;
            }
            let Some(command) = std::str::from_utf8(&self.line).ok().and_then(|s| session.command(s)).map(str::trim) else {
                return false;
            };
            let reply = if command == "status" {
                format!("ok {}\n", status()).into_bytes()
            } else {
                if !command.is_empty() && command != "ping" {
                    commands.push(command.to_owned());
                }
                b"ok\n".to_vec()
            };
            self.reply = Some((reply, 0));
        }
        let (reply, written) = self.reply.as_mut().unwrap();
        match self.stream.write(&reply[*written..]) {
            Ok(0) => false,
            Ok(n) => {
                *written += n;
                *written < reply.len()
            }
            Err(e) => matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted),
        }
    }
}

pub struct Server {
    pub listener: UnixListener,
    clients: Vec<Client<UnixStream>>,
    _lock: File,
    session: Session,
}

impl Server {
    /// Start serving, unless another tray app already does (Ok(None)).
    pub fn bind() -> io::Result<Option<Server>> {
        Self::bind_in(&runtime_dir()?, Session::current()?)
    }

    fn bind_in(dir: &std::path::Path, session: Session) -> io::Result<Option<Server>> {
        let basename = session.basename();
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(format!("{basename}.lock")))?;
        if rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
            return Ok(None); // another tray app has it
        }
        let path = dir.join(basename);
        // Ours from a crash (the lock says nobody else serves): replace it.
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Some(Server { listener, clients: Vec::new(), _lock: lock, session }))
    }

    pub fn next_poll(&self) -> Option<Duration> {
        (!self.clients.is_empty()).then_some(POLL_INTERVAL)
    }

    pub fn accept(&mut self, status: &dyn Fn() -> String) -> Vec<String> {
        let now = Instant::now();
        self.clients.retain(|c| c.expires > now);
        for _ in 0..ACCEPT_BUDGET {
            let Ok((stream, _)) = self.listener.accept() else { break };
            if self.clients.len() < MAX_CLIENTS && same_user(&stream) && stream.set_nonblocking(true).is_ok() {
                self.clients.push(Client::new(stream, now));
            }
        }
        let mut commands = Vec::new();
        self.clients.retain_mut(|c| c.poll(Instant::now(), &self.session, status, &mut commands));
        commands
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_by_graphical_session() {
        let first = Session::from_parts(Some(b"7"), Some(b"wayland-0"), None).unwrap();
        let same = Session::from_parts(Some(b"7"), Some(b"wayland-0"), Some(b":0")).unwrap();
        assert_eq!(first.basename(), same.basename());
        let line = format!("{} status", same.0);
        assert_eq!(first.command(&line), Some("status"));
        for other in [
            Session::from_parts(Some(b"8"), Some(b"wayland-0"), None),
            Session::from_parts(Some(b"7"), Some(b"wayland-1"), None),
            Session::from_parts(Some(b"7"), None, Some(b"wayland-0")),
        ] {
            let other = other.unwrap();
            assert_ne!(first.basename(), other.basename());
            assert!(other.command(&line).is_none());
        }
        assert!(Session::from_parts(Some(b"7"), None, None).is_err());
    }

    #[derive(Default)]
    struct TestStream {
        input: std::collections::VecDeque<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for TestStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(part) = self.input.pop_front() else { return Err(io::ErrorKind::WouldBlock.into()) };
            buf[..part.len()].copy_from_slice(&part);
            Ok(part.len())
        }
    }

    impl Write for TestStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = buf.len().min(2);
            self.output.extend_from_slice(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn fragmented_command_and_reply_advance_once_per_turn() {
        let now = Instant::now();
        let session = Session("session".to_owned());
        let mut client = Client::new(TestStream::default(), now);
        let mut commands = Vec::new();
        client.stream.input.push_back(b"session ".to_vec());
        assert!(client.poll(now, &session, &String::new, &mut commands));
        assert!(commands.is_empty());
        assert!(client.poll(now, &session, &String::new, &mut commands));
        client.stream.input.push_back(b"settings\n".to_vec());
        assert!(client.poll(now, &session, &String::new, &mut commands));
        assert_eq!(client.stream.output, b"ok");
        assert!(!client.poll(now, &session, &String::new, &mut commands));
        assert_eq!(client.stream.output, b"ok\n");
        assert_eq!(commands, ["settings"]);
    }

    #[test]
    fn partial_request_expires_at_original_deadline() {
        let now = Instant::now();
        let session = Session("session".to_owned());
        let mut client = Client::new(TestStream::default(), now);
        let mut commands = Vec::new();
        client.stream.input.push_back(b"session ".to_vec());
        assert!(client.poll(now + CLIENT_LIFETIME / 2, &session, &String::new, &mut commands));
        client.stream.input.push_back(b"settings\n".to_vec());
        assert!(!client.poll(now + CLIENT_LIFETIME, &session, &String::new, &mut commands));
        assert!(commands.is_empty());
        assert!(client.stream.output.is_empty());
    }

    #[test]
    fn round_trip() {
        let tmp = std::env::temp_dir().join(format!("flatshot-ipc-test-{}", crate::util::random_hex(4)));
        fs::DirBuilder::new().mode(0o700).create(&tmp).unwrap();
        let session = || Session::from_parts(Some(b"7"), Some(b"wayland-0"), None).unwrap();
        let mut server = Server::bind_in(&tmp, session()).unwrap().expect("first server");
        assert!(Server::bind_in(&tmp, session()).unwrap().is_none(), "a second one must not serve");
        let other = Session::from_parts(Some(b"8"), Some(b"wayland-1"), None).unwrap();
        let _other_server = Server::bind_in(&tmp, other).unwrap().expect("a different session can bind");
        let path = tmp.join(session().basename());
        let t = std::thread::spawn(move || {
            (exchange(&path, &session(), "screens 0 pin", Duration::from_millis(1500)).is_some(), exchange(&path, &session(), "status", Duration::from_secs(2)))
        });
        let mut got = Vec::new();
        let start = std::time::Instant::now();
        while got.is_empty() && start.elapsed() < Duration::from_secs(5) {
            got.extend(server.accept(&|| "{\"version\":\"x\"}".into()));
            std::thread::sleep(Duration::from_millis(5));
        }
        // (the status query comes after the command)
        let start = std::time::Instant::now();
        while !t.is_finished() && start.elapsed() < Duration::from_secs(5) {
            server.accept(&|| "{\"version\":\"x\"}".into());
            std::thread::sleep(Duration::from_millis(5));
        }
        let (sent, status) = t.join().unwrap();
        assert!(sent);
        assert_eq!(got, vec!["screens 0 pin".to_string()]);
        assert_eq!(status.as_deref(), Some("{\"version\":\"x\"}"));
        let _ = fs::remove_dir_all(&tmp);
    }
}
