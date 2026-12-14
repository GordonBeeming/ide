//! Keeps one running copy of the app per bundle identifier and user. A later
//! launch hands its argv to the running copy and exits, so `ide <path>` from a
//! terminal opens the path in the app that's already up.
//!
//! Ownership is decided by an OS file lock, not by who binds the socket first:
//! only the lock holder may clear a stale socket or listen, so two launches
//! racing each other can't both become primary or delete each other's socket.
//! The lock is released by the OS when the holder exits or crashes.
//!
//! Transport is a local socket from `interprocess`: a Unix domain socket in a
//! verified per-user 0700 directory on macOS/Linux, a named pipe on Windows.

use std::{
    fs::{File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use interprocess::{
    local_socket::{prelude::*, ConnectOptions, ListenerOptions, Name, Stream},
    ConnectWaitMode,
};

/// A forwarded argv is a handful of paths; anything larger is not from us.
const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// A peer that connects and then stalls must not block later launches.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a secondary waits for a primary that holds the lock but hasn't
/// started listening yet (it takes the lock before Tauri finishes starting).
const CONNECT_WAIT: Duration = Duration::from_secs(2);
const CONNECT_STEP: Duration = Duration::from_millis(50);

/// Upper bound on the whole handoff, connect window included. Past it the
/// launch starts on its own instead of hanging on an unresponsive primary.
const DELIVERY_WAIT: Duration = Duration::from_secs(4);

/// How long shutdown waits to reach its own listener. Bounded because a
/// Windows connect to a busy pipe would otherwise wait forever, hanging exit.
const WAKE_WAIT: Duration = Duration::from_secs(1);

/// Sent back by the primary once it has the whole message. The secondary
/// only exits after reading it, so a launch is never reported as handed over
/// while its bytes are still in flight (a Windows pipe flushes in the
/// background and an immediate exit can cut that short).
const ACK: u8 = 0x06;

const CWD_SEPARATOR: &str = "\0\0";
const ARG_SEPARATOR: char = '\0';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forwarded {
    pub cwd: String,
    pub args: Vec<String>,
}

/// Where this identifier's lock and socket live.
#[derive(Debug, Clone)]
pub struct Endpoint {
    lock_path: PathBuf,
    socket: SocketAddr,
}

#[derive(Debug, Clone)]
enum SocketAddr {
    #[cfg_attr(windows, allow(dead_code))]
    Path(PathBuf),
    #[cfg_attr(unix, allow(dead_code))]
    Pipe(String),
}

#[derive(Debug)]
pub enum Claim {
    /// This process holds the lock and should call [`Primary::listen`].
    Primary(Primary),
    /// The running instance took this launch; the caller should exit.
    Forwarded,
}

/// Holds the ownership lock. Dropping it releases ownership.
#[derive(Debug)]
pub struct Primary {
    _lock: File,
    endpoint: Endpoint,
}

/// A primary that is listening. Dropping it (or calling
/// [`Owner::shutdown`]) stops the listener before the lock is released.
#[derive(Debug)]
pub struct Owner {
    endpoint: Endpoint,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
    // Declared last so it is released after the listener has stopped.
    _lock: File,
}

pub fn endpoint(identifier: &str) -> io::Result<Endpoint> {
    platform::endpoint(identifier)
}

/// Decides whether this launch is the primary or hands `launch` to the one
/// that is. An error means single-instance can't be used safely for this
/// launch; the caller should start normally without it.
pub fn claim(endpoint: &Endpoint, launch: &Forwarded) -> io::Result<Claim> {
    // Checked before anything else so an oversized launch never exits
    // believing it was handed over.
    let payload = encode(launch)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&endpoint.lock_path)?;
    platform::verify_lock_file(&endpoint.lock_path, &lock)?;
    match lock.try_lock() {
        Ok(()) => Ok(Claim::Primary(Primary {
            _lock: lock,
            endpoint: endpoint.clone(),
        })),
        Err(TryLockError::WouldBlock) => {
            deliver(&endpoint.socket, payload)?;
            Ok(Claim::Forwarded)
        }
        Err(TryLockError::Error(error)) => Err(error),
    }
}

impl Primary {
    /// Starts accepting forwarded launches on a dedicated thread.
    /// `on_message` runs off the main thread; callers that touch windows
    /// must hop to it themselves.
    pub fn listen<F>(self, on_message: F) -> io::Result<Owner>
    where
        F: Fn(Forwarded) + Send + Sync + 'static,
    {
        platform::remove_stale_socket(&self.endpoint.socket)?;
        let listener = ListenerOptions::new()
            .name(self.endpoint.socket.name()?)
            // Only the lock holder gets here, so anything at the address is a
            // leftover from a crashed holder and was cleared above.
            .try_overwrite(false)
            .create_sync()?;
        let on_message = Arc::new(on_message);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("single-instance".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if thread_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let stream = match stream {
                        Ok(stream) => stream,
                        Err(error) => {
                            eprintln!("single-instance: failed to accept a launch: {error}");
                            continue;
                        }
                    };
                    // Each launch is read on its own thread: named pipes have
                    // no read timeout, so a client that connects and stalls
                    // must not hold up the launches behind it.
                    let on_message = Arc::clone(&on_message);
                    let spawned = std::thread::Builder::new()
                        .name("single-instance-read".into())
                        .spawn(move || match read_message(stream) {
                            Ok(message) => on_message(message),
                            Err(error) => {
                                eprintln!("single-instance: ignored a launch message: {error}")
                            }
                        });
                    if let Err(error) = spawned {
                        eprintln!("single-instance: could not read a launch: {error}");
                    }
                }
            })?;
        Ok(Owner {
            endpoint: self.endpoint,
            stop,
            thread: Mutex::new(Some(thread)),
            _lock: self._lock,
        })
    }
}

impl Owner {
    /// Stops accepting launches, waits for the listener thread to finish and
    /// removes the socket. Safe to call more than once.
    pub fn shutdown(&self) -> io::Result<()> {
        if self.stop.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let thread = self
            .thread
            .lock()
            .map_err(|_| io::Error::other("single-instance thread handle lock poisoned"))?
            .take();
        if let Some(thread) = thread {
            // The accept loop blocks until a client arrives; connecting is
            // what lets it see the stop flag. If nobody can connect, the
            // listener is already gone and there is nothing to join.
            match connect_bounded(&self.endpoint.socket, WAKE_WAIT) {
                Ok(wake) => {
                    drop(wake);
                    thread
                        .join()
                        .map_err(|_| io::Error::other("single-instance listener panicked"))?;
                }
                Err(error) => {
                    eprintln!("single-instance: could not wake the listener to stop it: {error}")
                }
            }
        }
        platform::remove_stale_socket(&self.endpoint.socket)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("single-instance: could not shut down cleanly: {error}");
        }
    }
}

impl SocketAddr {
    fn name(&self) -> io::Result<Name<'_>> {
        match self {
            SocketAddr::Path(path) => path
                .as_os_str()
                .to_fs_name::<interprocess::local_socket::GenericFilePath>(),
            SocketAddr::Pipe(pipe) => pipe
                .as_str()
                .to_ns_name::<interprocess::local_socket::GenericNamespaced>(),
        }
    }
}

fn encode(message: &Forwarded) -> io::Result<Vec<u8>> {
    let mut bytes = message.cwd.as_bytes().to_vec();
    bytes.extend_from_slice(CWD_SEPARATOR.as_bytes());
    bytes.extend_from_slice(message.args.join("\0").as_bytes());
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "launch arguments are {} bytes, over the {MAX_MESSAGE_BYTES}-byte handoff limit",
                bytes.len()
            ),
        ));
    }
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> io::Result<Forwarded> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let (cwd, args) = text.split_once(CWD_SEPARATOR).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "single-instance message has no cwd separator",
        )
    })?;
    let args = if args.is_empty() {
        Vec::new()
    } else {
        args.split(ARG_SEPARATOR).map(String::from).collect()
    };
    Ok(Forwarded {
        cwd: cwd.to_string(),
        args,
    })
}

/// Runs the handoff on a helper thread so a primary that accepts but never
/// answers can't hang this launch: past [`DELIVERY_WAIT`] it gives up and the
/// caller starts normally.
fn deliver(socket: &SocketAddr, payload: Vec<u8>) -> io::Result<()> {
    let socket = socket.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("single-instance-send".into())
        .spawn(move || {
            // The receiver is gone only when the wait below timed out, and
            // that error has already been returned to the caller.
            let _ = tx.send(send_with_retry(&socket, &payload));
        })?;
    match rx.recv_timeout(DELIVERY_WAIT) {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the running instance did not confirm the launch",
        )),
    }
}

fn connect_bounded(socket: &SocketAddr, wait: Duration) -> io::Result<Stream> {
    ConnectOptions::new()
        .name(socket.name()?)
        .wait_mode(ConnectWaitMode::Timeout(wait))
        .connect_sync()
}

fn send_with_retry(socket: &SocketAddr, payload: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + CONNECT_WAIT;
    let mut stream = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // Bounds the wait on a busy pipe or socket; Windows returns "busy"
        // straight away and the loop retries inside the window.
        let attempt = connect_bounded(socket, remaining.max(CONNECT_STEP));
        match attempt {
            Ok(stream) => break stream,
            Err(error) if is_retryable(&error) && Instant::now() < deadline => {
                std::thread::sleep(CONNECT_STEP);
            }
            Err(error) => return Err(error),
        }
    };
    let length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "launch message is too large"))?;
    stream.write_all(&length.to_le_bytes())?;
    stream.write_all(payload)?;
    stream.flush()?;
    let mut ack = [0u8; 1];
    stream.read_exact(&mut ack)?;
    if ack[0] != ACK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the running instance sent an unexpected reply",
        ));
    }
    Ok(())
}

/// The primary holds the lock but isn't listening yet, or its pipe is busy
/// with another launch.
fn is_retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::ResourceBusy
    )
}

fn read_message(mut stream: Stream) -> io::Result<Forwarded> {
    match stream.set_recv_timeout(Some(READ_TIMEOUT)) {
        Ok(()) => {}
        // macOS answers EINVAL when the peer has already closed its end.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
        // Named pipes have no read timeout; the listener reads each launch on
        // its own thread so a stalled client only ties up that thread.
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {}
        Err(error) => return Err(error),
    }
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "single-instance message is too large",
        ));
    }
    let mut bytes = vec![0u8; length];
    stream.read_exact(&mut bytes)?;
    let message = decode(&bytes)?;
    stream.write_all(&[ACK])?;
    stream.flush()?;
    Ok(message)
}

/// FNV-1a: stable across Rust releases and builds, unlike `DefaultHasher`,
/// so every build of the app derives the same pipe name.
#[cfg_attr(not(windows), allow(dead_code))]
fn stable_hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(unix)]
mod platform {
    use super::{Endpoint, SocketAddr};
    use std::{
        fs::{DirBuilder, File},
        io,
        os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
        path::{Path, PathBuf},
    };

    /// `sun_path` holds 104 bytes on macOS (108 on Linux), including the NUL.
    const MAX_SOCKET_PATH_BYTES: usize = 103;
    const DIR_NAME: &str = "ide-si";

    pub(super) fn endpoint(identifier: &str) -> io::Result<Endpoint> {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "$HOME is not set"))?;
        endpoint_for_home(&home, Path::new("/tmp"), identifier)
    }

    /// Anchored on `$HOME` rather than `$TMPDIR` or `$XDG_RUNTIME_DIR`: those
    /// are missing in some launch environments (sanitised shells, sudo, ssh),
    /// and two launches that disagree on the directory never find each other.
    /// A home path too long for `sun_path` falls back to a per-uid directory
    /// under `short_base`; it gets the same 0700 and owner checks, so a
    /// squatter there can only stop the handoff, never receive it.
    pub(super) fn endpoint_for_home(
        home: &Path,
        short_base: &Path,
        identifier: &str,
    ) -> io::Result<Endpoint> {
        let cache = if cfg!(target_os = "macos") {
            home.join("Library/Caches")
        } else {
            home.join(".cache")
        };
        match endpoint_in(&cache, identifier) {
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                let uid = std::fs::metadata(home)?.uid();
                endpoint_at(short_base.join(format!("{DIR_NAME}-{uid}")), identifier)
            }
            result => result,
        }
    }

    pub(super) fn endpoint_in(base: &Path, identifier: &str) -> io::Result<Endpoint> {
        endpoint_at(base.join(DIR_NAME), identifier)
    }

    fn endpoint_at(dir: PathBuf, identifier: &str) -> io::Result<Endpoint> {
        let stem = identifier.replace(['.', '-'], "_");
        let socket = dir.join(format!("{stem}.sock"));
        // Checked before anything is created, so a too-long path leaves no
        // directory behind.
        if socket.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "single-instance socket path is longer than {MAX_SOCKET_PATH_BYTES} bytes: {}",
                    socket.display()
                ),
            ));
        }
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        verify_dir(&dir)?;
        Ok(Endpoint {
            lock_path: dir.join(format!("{stem}.lock")),
            socket: SocketAddr::Path(socket),
        })
    }

    /// A real directory (not a symlink) that only its owner can enter.
    /// Ownership itself is checked against the lock file this process
    /// creates inside it, in [`verify_lock_file`].
    pub(super) fn verify_dir(dir: &Path) -> io::Result<()> {
        let metadata = std::fs::symlink_metadata(dir)?;
        if !metadata.file_type().is_dir() {
            return Err(untrusted(dir, "is not a directory (or is a symlink)"));
        }
        let mode = metadata.mode() & 0o777;
        if mode != 0o700 {
            return Err(untrusted(dir, &format!("has mode {mode:o}, expected 700")));
        }
        Ok(())
    }

    /// The lock file was just opened by this process, so its owner is the
    /// current user (when it already existed, only that user could have
    /// written into a 0700 directory). The directory must have the same owner,
    /// or someone else controls where this launch's argv would go.
    pub(super) fn verify_lock_file(lock_path: &Path, lock: &File) -> io::Result<()> {
        let dir = lock_path
            .parent()
            .ok_or_else(|| untrusted(lock_path, "has no parent directory"))?;
        verify_dir(dir)?;
        let dir_uid = std::fs::symlink_metadata(dir)?.uid();
        verify_owner(dir, dir_uid, lock.metadata()?.uid())
    }

    pub(super) fn verify_owner(dir: &Path, dir_uid: u32, current_uid: u32) -> io::Result<()> {
        if dir_uid != current_uid {
            return Err(untrusted(
                dir,
                &format!("is owned by uid {dir_uid}, not the current user ({current_uid})"),
            ));
        }
        Ok(())
    }

    /// A crashed primary leaves its socket file behind. Only a socket is
    /// removed, so a misconfigured path can never delete a regular file.
    pub(super) fn remove_stale_socket(socket: &SocketAddr) -> io::Result<()> {
        let SocketAddr::Path(path) = socket else {
            return Ok(());
        };
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "single-instance path exists and is not a socket: {}",
                    path.display()
                ),
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn untrusted(path: &Path, why: &str) -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("single-instance directory {} {why}", path.display()),
        )
    }
}

#[cfg(windows)]
mod platform {
    use super::{stable_hash, Endpoint, SocketAddr};
    use std::{fs::File, io, path::Path, path::PathBuf};

    /// `%LOCALAPPDATA%` is per-user by ACL, so the lock lives there. The pipe
    /// name is keyed on that directory rather than `USERNAME`, because a local
    /// and a domain account can share a short name but never a profile.
    pub(super) fn endpoint(identifier: &str) -> io::Result<Endpoint> {
        let local = std::env::var_os("LOCALAPPDATA")
            .filter(|dir| !dir.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "%LOCALAPPDATA% is not set"))?;
        let account = stable_hash(local.as_encoded_bytes());
        let dir = PathBuf::from(local).join(identifier);
        std::fs::create_dir_all(&dir)?;
        Ok(Endpoint {
            lock_path: dir.join("single-instance.lock"),
            socket: SocketAddr::Pipe(format!("{identifier}-{account:016x}-si")),
        })
    }

    pub(super) fn verify_lock_file(_lock_path: &Path, _lock: &File) -> io::Result<()> {
        Ok(())
    }

    /// Named pipes vanish with their last handle; nothing is left behind.
    pub(super) fn remove_stale_socket(_socket: &SocketAddr) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::{mpsc, Arc, Barrier};

    fn message(cwd: &str, args: &[&str]) -> Forwarded {
        Forwarded {
            cwd: cwd.to_string(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
        }
    }

    #[cfg(unix)]
    fn test_endpoint(dir: &Path, identifier: &str) -> Endpoint {
        platform::endpoint_in(dir, identifier).unwrap()
    }

    #[cfg(windows)]
    fn test_endpoint(dir: &Path, identifier: &str) -> Endpoint {
        // Unique per test run so parallel tests and leftover pipes never meet.
        let unique = format!(
            "{identifier}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
        )
        .replace([' ', ':', '{', '}', ','], "_");
        Endpoint {
            lock_path: dir.join(format!("{identifier}.lock")),
            socket: SocketAddr::Pipe(unique),
        }
    }

    /// Other tests in this binary spawn child processes, and a fork briefly
    /// shares every open fd (the lock included) until the child execs. So a
    /// lock that was just released can look held for a moment.
    fn wait_until_lock_is_free(endpoint: &Endpoint) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&endpoint.lock_path)
                .unwrap();
            if lock.try_lock().is_ok() {
                return;
            }
            assert!(Instant::now() < deadline, "lock was never released");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn primary(claim: Claim) -> Primary {
        match claim {
            Claim::Primary(primary) => primary,
            Claim::Forwarded => panic!("expected to become primary"),
        }
    }

    #[test]
    fn round_trips_cwd_and_args() {
        let original = message("/Users/me/My Project", &["/Applications/ide.app", "a b.md"]);
        assert_eq!(decode(&encode(&original).unwrap()).unwrap(), original);
    }

    #[test]
    fn round_trips_empty_args() {
        let original = message("/tmp", &[]);
        assert_eq!(decode(&encode(&original).unwrap()).unwrap(), original);
    }

    #[test]
    fn rejects_message_without_separator() {
        assert_eq!(
            decode(b"no separator").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn first_claim_becomes_primary() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.first");
        assert!(matches!(
            claim(&endpoint, &message("/", &[])).unwrap(),
            Claim::Primary(_)
        ));
    }

    #[test]
    fn forwards_argv_to_the_primary() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.forward");
        let (tx, rx) = mpsc::channel();
        let _owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
            .listen(move |forwarded| {
                let _ = tx.send(forwarded);
            })
            .unwrap();

        let sent = message("/work", &["ide", "/work/readme.md"]);
        assert!(matches!(claim(&endpoint, &sent).unwrap(), Claim::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), sent);
    }

    #[test]
    fn exactly_one_of_two_racing_claims_wins_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.race");
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = mpsc::channel();
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let endpoint = endpoint.clone();
                let barrier = Arc::clone(&barrier);
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let lock = OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .write(true)
                        .open(&endpoint.lock_path)
                        .unwrap();
                    barrier.wait();
                    let won = lock.try_lock().is_ok();
                    tx.send(won).unwrap();
                    // Hold the lock until both threads have tried.
                    barrier.wait();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let wins: Vec<bool> = rx.try_iter().collect();
        assert_eq!(wins.iter().filter(|won| **won).count(), 1);
    }

    #[test]
    fn secondary_waits_for_a_primary_that_is_still_starting() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.slow");
        let starting = primary(claim(&endpoint, &message("/", &[])).unwrap());
        let (tx, rx) = mpsc::channel();
        let starter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            starting
                .listen(move |forwarded| {
                    let _ = tx.send(forwarded);
                })
                .unwrap()
        });

        let sent = message("/", &["ide", "late.md"]);
        assert!(matches!(claim(&endpoint, &sent).unwrap(), Claim::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), sent);
        drop(starter.join().unwrap());
    }

    #[test]
    fn secondary_gives_up_when_the_lock_holder_never_listens() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.mute");
        let _holder = primary(claim(&endpoint, &message("/", &[])).unwrap());
        let started = Instant::now();
        assert!(claim(&endpoint, &message("/", &["ide"])).is_err());
        assert!(started.elapsed() >= CONNECT_WAIT);
    }

    #[test]
    fn released_lock_lets_the_next_launch_take_over() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.handover");
        drop(primary(claim(&endpoint, &message("/", &[])).unwrap()));
        wait_until_lock_is_free(&endpoint);
        assert!(matches!(
            claim(&endpoint, &message("/", &[])).unwrap(),
            Claim::Primary(_)
        ));
    }

    #[test]
    fn oversized_launch_is_refused_before_anything_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.big");
        let (tx, rx) = mpsc::channel();
        let _owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
            .listen(move |forwarded| {
                let _ = tx.send(forwarded);
            })
            .unwrap();

        let huge = "x".repeat(MAX_MESSAGE_BYTES + 10);
        let error = claim(&endpoint, &message("/", &[&huge])).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn listener_drops_an_oversized_raw_write_and_keeps_listening() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.raw");
        let (tx, rx) = mpsc::channel();
        let _owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
            .listen(move |forwarded| {
                let _ = tx.send(forwarded);
            })
            .unwrap();

        let mut raw = connect_bounded(&endpoint.socket, Duration::from_secs(2)).unwrap();
        let claimed = (MAX_MESSAGE_BYTES as u32 + 10).to_le_bytes();
        raw.write_all(&claimed).unwrap();
        // The listener rejects the header and hangs up without an ack.
        let mut reply = [0u8; 1];
        assert!(raw.read_exact(&mut reply).is_err());
        drop(raw);

        let sent = message("/", &["ide"]);
        assert!(matches!(claim(&endpoint, &sent).unwrap(), Claim::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), sent);
    }

    #[test]
    fn a_stalled_client_does_not_block_later_launches() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.stall");
        let (tx, rx) = mpsc::channel();
        let _owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
            .listen(move |forwarded| {
                let _ = tx.send(forwarded);
            })
            .unwrap();

        // Connected, never writes, never closes for the rest of the test.
        let _stalled = connect_bounded(&endpoint.socket, Duration::from_secs(2)).unwrap();

        let sent = message("/", &["ide", "after-stall.md"]);
        assert!(matches!(claim(&endpoint, &sent).unwrap(), Claim::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), sent);
    }

    #[test]
    fn gives_up_on_a_primary_that_never_acknowledges() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.noack");
        let _holder = primary(claim(&endpoint, &message("/", &[])).unwrap());
        // Something listens at the address but never answers.
        let listener = ListenerOptions::new()
            .name(endpoint.socket.name().unwrap())
            .create_sync()
            .unwrap();
        let _silent = std::thread::spawn(move || {
            let held: Vec<_> = listener.incoming().take(1).collect();
            std::thread::sleep(DELIVERY_WAIT * 2);
            drop(held);
        });

        let started = Instant::now();
        let error = claim(&endpoint, &message("/", &["ide"])).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < DELIVERY_WAIT + Duration::from_secs(2));
    }

    #[test]
    fn dropping_the_owner_stops_listening_and_releases_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.shutdown");
        let owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
            .listen(|_| {})
            .unwrap();
        drop(owner);

        assert!(connect_bounded(&endpoint.socket, Duration::from_millis(500)).is_err());
        wait_until_lock_is_free(&endpoint);
        assert!(matches!(
            claim(&endpoint, &message("/", &[])).unwrap(),
            Claim::Primary(_)
        ));
    }

    #[test]
    fn stable_hash_does_not_change_between_builds() {
        // FNV-1a reference values; a change here would split launches across
        // app versions onto different pipe names.
        assert_eq!(stable_hash(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(stable_hash(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::{fs::PermissionsExt, net::UnixListener};

        #[test]
        fn socket_name_flattens_identifier() {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = test_endpoint(dir.path(), "com.gordonbeeming.ide-dev");
            let SocketAddr::Path(socket) = &endpoint.socket else {
                panic!("expected a socket path");
            };
            assert_eq!(
                socket,
                &dir.path().join("ide-si/com_gordonbeeming_ide_dev.sock")
            );
        }

        #[test]
        fn rejects_socket_path_over_sun_path_limit() {
            let dir = tempfile::tempdir().unwrap();
            let deep = dir.path().join("d".repeat(100));
            assert!(platform::endpoint_in(&deep, "com.example").is_err());
        }

        #[test]
        fn long_home_falls_back_to_a_short_per_user_directory() {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("h".repeat(90));
            std::fs::create_dir_all(&home).unwrap();
            let short = tempfile::tempdir().unwrap();
            let endpoint =
                platform::endpoint_for_home(&home, short.path(), "com.example.longhome").unwrap();
            let SocketAddr::Path(socket) = &endpoint.socket else {
                panic!("expected a socket path");
            };
            let uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&home).unwrap());
            assert!(socket.starts_with(short.path().join(format!("ide-si-{uid}"))));
            // Nothing was left half-created under the long home.
            assert!(!home.join(".cache/ide-si").exists());
            assert!(!home.join("Library/Caches/ide-si").exists());
        }

        #[test]
        fn rejects_a_directory_others_can_enter() {
            let dir = tempfile::tempdir().unwrap();
            let shared = dir.path().join("ide-si");
            std::fs::create_dir(&shared).unwrap();
            std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
            let error = platform::endpoint_in(dir.path(), "com.example").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }

        #[test]
        fn rejects_a_symlinked_directory() {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().join("real");
            std::fs::create_dir(&real).unwrap();
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::os::unix::fs::symlink(&real, dir.path().join("ide-si")).unwrap();
            let error = platform::endpoint_in(dir.path(), "com.example").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }

        #[test]
        fn rejects_a_directory_owned_by_someone_else() {
            let error = platform::verify_owner(Path::new("/x"), 0, 501).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(platform::verify_owner(Path::new("/x"), 501, 501).is_ok());
        }

        #[test]
        fn primary_takes_over_a_stale_socket() {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = test_endpoint(dir.path(), "com.example.stale");
            let SocketAddr::Path(socket) = &endpoint.socket else {
                panic!("expected a socket path");
            };
            // Bound and dropped: the file stays, nothing accepts on it.
            drop(UnixListener::bind(socket).unwrap());
            assert!(socket.exists());

            let (tx, rx) = mpsc::channel();
            let _owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
                .listen(move |forwarded| {
                    let _ = tx.send(forwarded);
                })
                .unwrap();
            let sent = message("/", &["ide"]);
            assert!(matches!(claim(&endpoint, &sent).unwrap(), Claim::Forwarded));
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), sent);
        }

        #[test]
        fn refuses_to_replace_a_regular_file() {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = test_endpoint(dir.path(), "com.example.file");
            let SocketAddr::Path(socket) = &endpoint.socket else {
                panic!("expected a socket path");
            };
            std::fs::write(socket, b"not a socket").unwrap();
            let held = primary(claim(&endpoint, &message("/", &[])).unwrap());
            assert!(held.listen(|_| {}).is_err());
            assert!(socket.is_file());
        }

        #[test]
        fn cleanup_removes_the_socket() {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = test_endpoint(dir.path(), "com.example.cleanup");
            let SocketAddr::Path(socket) = endpoint.socket.clone() else {
                panic!("expected a socket path");
            };
            let owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
                .listen(|_| {})
                .unwrap();
            assert!(socket.exists());
            owner.shutdown().unwrap();
            assert!(!socket.exists());
        }
    }
}
