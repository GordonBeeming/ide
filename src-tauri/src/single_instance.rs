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
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use interprocess::{
    local_socket::{
        prelude::*, ConnectOptions, ListenerNonblockingMode, ListenerOptions, Name, Stream,
    },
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

/// Most launches read concurrently. Named pipes have no read timeout, so a
/// peer that connects and sends nothing holds its reader until it hangs up;
/// past this many, new connections are refused rather than piling up threads.
const MAX_READERS: usize = 8;

/// How often the accept loop checks for new launches and for shutdown.
const ACCEPT_POLL: Duration = Duration::from_millis(50);

/// A request expires this long before the secondary stops waiting, leaving
/// room for the ack to travel back. Past its expiry the primary drops it, so
/// a launch that gave up and started on its own never also opens here.
const ACK_MARGIN: Duration = Duration::from_millis(500);

/// How long shutdown waits for in-flight readers to finish.
const READER_DRAIN: Duration = Duration::from_secs(1);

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
    /// A file in the private per-user directory holding the pipe name the
    /// primary chose. The name is random per run, so another account can't
    /// pre-create it; reading it requires access to this user's directory.
    #[cfg_attr(unix, allow(dead_code))]
    PipeFile(PathBuf),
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
    readers: Arc<AtomicUsize>,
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
    let lock = open_lock(endpoint)?;
    match lock.try_lock() {
        Ok(()) => become_primary(endpoint, lock),
        Err(TryLockError::WouldBlock) => {
            // Encoded only when forwarding: a launch too large to hand over
            // can still become the primary when nothing else is running.
            let delivered = encode(launch).and_then(|payload| deliver(&endpoint.socket, payload));
            match delivered {
                Ok(()) => Ok(Claim::Forwarded),
                // The primary may have exited mid-handoff; if the lock is free
                // now, this launch takes over instead of running unowned.
                Err(error) => match lock.try_lock() {
                    Ok(()) => become_primary(endpoint, lock),
                    Err(_) => Err(error),
                },
            }
        }
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Takes ownership if nothing else holds it, without forwarding anything.
/// For a launch whose arguments can't be handed over: it should still own
/// the listener when it's first, and start on its own when it isn't.
pub fn claim_ownership(endpoint: &Endpoint) -> io::Result<Option<Primary>> {
    let lock = open_lock(endpoint)?;
    match lock.try_lock() {
        Ok(()) => match become_primary(endpoint, lock)? {
            Claim::Primary(primary) => Ok(Some(primary)),
            Claim::Forwarded => Ok(None),
        },
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn open_lock(endpoint: &Endpoint) -> io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&endpoint.lock_path)?;
    platform::verify_lock_file(&endpoint.lock_path, &lock)?;
    Ok(lock)
}

fn become_primary(endpoint: &Endpoint, lock: File) -> io::Result<Claim> {
    // Cleared as soon as ownership is won, not when listening starts later,
    // so a secondary arriving in between never reads an address left by a
    // crashed primary.
    platform::remove_stale_socket(&endpoint.socket)?;
    Ok(Claim::Primary(Primary {
        _lock: lock,
        endpoint: endpoint.clone(),
    }))
}

impl Primary {
    /// Starts accepting forwarded launches on a dedicated thread.
    /// `on_message` runs off the main thread; callers that touch windows
    /// must hop to it themselves. It returns whether the app took the launch
    /// (queued it, not necessarily opened it yet); only then is the sender
    /// told it can exit.
    pub fn listen<F>(self, on_message: F) -> io::Result<Owner>
    where
        F: Fn(Forwarded) -> bool + Send + Sync + 'static,
    {
        platform::remove_stale_socket(&self.endpoint.socket)?;
        let bind = platform::bind_name(&self.endpoint.socket)?;
        let listener = ListenerOptions::new()
            .name(bind.name()?)
            // Only the lock holder gets here, so anything at the address is a
            // leftover from a crashed holder and was cleared above.
            .try_overwrite(false)
            // Accept polls instead of blocking, so shutdown only has to set a
            // flag. Waking a blocked accept with a dummy connection proved
            // unreliable on Windows named pipes. Accepted streams still block.
            .nonblocking(ListenerNonblockingMode::Accept)
            .create_sync()?;
        platform::publish(&self.endpoint.socket, &bind)?;
        let on_message = Arc::new(on_message);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let readers = Arc::new(AtomicUsize::new(0));
        let thread_readers = Arc::clone(&readers);
        let thread = std::thread::Builder::new()
            .name("single-instance".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::SeqCst) {
                    let stream = match listener.accept() {
                        Ok(stream) => stream,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(ACCEPT_POLL);
                            continue;
                        }
                        Err(error) => {
                            eprintln!("single-instance: failed to accept a launch: {error}");
                            std::thread::sleep(ACCEPT_POLL);
                            continue;
                        }
                    };
                    // Each launch is read on its own thread: named pipes have
                    // no read timeout, so a client that connects and stalls
                    // must not hold up the launches behind it.
                    if thread_readers.fetch_add(1, Ordering::SeqCst) >= MAX_READERS {
                        thread_readers.fetch_sub(1, Ordering::SeqCst);
                        eprintln!(
                            "single-instance: refused a launch, {MAX_READERS} are already being read"
                        );
                        continue;
                    }
                    let on_message = Arc::clone(&on_message);
                    let reader_count = Arc::clone(&thread_readers);
                    let reader_stop = Arc::clone(&thread_stop);
                    let spawned = std::thread::Builder::new()
                        .name("single-instance-read".into())
                        .spawn(move || {
                            if let Err(error) =
                                handle_connection(stream, &reader_stop, on_message.as_ref())
                            {
                                eprintln!("single-instance: ignored a launch: {error}");
                            }
                            reader_count.fetch_sub(1, Ordering::SeqCst);
                        });
                    if let Err(error) = spawned {
                        thread_readers.fetch_sub(1, Ordering::SeqCst);
                        eprintln!("single-instance: could not read a launch: {error}");
                    }
                }
            })?;
        Ok(Owner {
            endpoint: self.endpoint,
            stop,
            readers,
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
            // The accept loop sees the flag within one poll interval.
            thread
                .join()
                .map_err(|_| io::Error::other("single-instance listener panicked"))?;
        }
        // Readers check the flag before dispatching, so none can hand a launch
        // to this owner after it stops. Waiting for them is bounded: a
        // stalled peer must not hold up exit.
        let deadline = Instant::now() + READER_DRAIN;
        while self.readers.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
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
    /// The address a secondary connects to. For a pipe this reads the name
    /// the primary published; a missing file means it isn't listening yet.
    fn name(&self) -> io::Result<Name<'static>> {
        match self {
            SocketAddr::Path(path) => BindName::Path(path.clone()).name(),
            SocketAddr::PipeFile(file) => {
                BindName::Pipe(std::fs::read_to_string(file)?.trim().to_string()).name()
            }
        }
    }
}

/// The concrete address a primary binds to.
#[derive(Debug)]
enum BindName {
    #[cfg_attr(windows, allow(dead_code))]
    Path(PathBuf),
    #[cfg_attr(unix, allow(dead_code))]
    Pipe(String),
}

impl BindName {
    fn name(&self) -> io::Result<Name<'static>> {
        match self {
            BindName::Path(path) => Ok(path
                .as_os_str()
                .to_fs_name::<interprocess::local_socket::GenericFilePath>()?
                .into_owned()),
            BindName::Pipe(pipe) => Ok(pipe
                .as_str()
                .to_ns_name::<interprocess::local_socket::GenericNamespaced>()?
                .into_owned()),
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
    let expires = SystemTime::now() + DELIVERY_WAIT - ACK_MARGIN;
    let socket = socket.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("single-instance-send".into())
        .spawn(move || {
            // The receiver is gone only when the wait below timed out, and
            // that error has already been returned to the caller.
            let _ = tx.send(send_with_retry(&socket, &payload, expires));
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

fn send_with_retry(socket: &SocketAddr, payload: &[u8], expires: SystemTime) -> io::Result<()> {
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
    stream.write_all(&unix_millis(expires)?.to_le_bytes())?;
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

fn unix_millis(time: SystemTime) -> io::Result<u64> {
    let since = time
        .duration_since(UNIX_EPOCH)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    u64::try_from(since.as_millis())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

/// Reads one request and acks it only once it's current, the owner is still
/// running, and the app took it. Anything else drops the connection without
/// an ack, so the sender falls back to starting on its own.
fn handle_connection<F>(mut stream: Stream, stop: &AtomicBool, on_message: &F) -> io::Result<()>
where
    F: Fn(Forwarded) -> bool,
{
    let (message, expires_ms) = read_request(&mut stream)?;
    if stop.load(Ordering::SeqCst) {
        return Err(io::Error::other("arrived while shutting down"));
    }
    if unix_millis(SystemTime::now())? >= expires_ms {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "arrived after the sender stopped waiting",
        ));
    }
    if !on_message(message) {
        return Err(io::Error::other("the app did not take the launch"));
    }
    stream.write_all(&[ACK])?;
    stream.flush()
}

fn read_request(stream: &mut Stream) -> io::Result<(Forwarded, u64)> {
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
    let mut expires = [0u8; 8];
    stream.read_exact(&mut expires)?;
    let mut bytes = vec![0u8; length];
    stream.read_exact(&mut bytes)?;
    Ok((decode(&bytes)?, u64::from_le_bytes(expires)))
}

#[cfg(unix)]
mod platform {
    use super::{BindName, Endpoint, SocketAddr};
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
                let uid = rustix::process::geteuid().as_raw();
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

    /// Both the directory and the lock file must belong to this process's
    /// effective user. Checking against the process itself, not the lock
    /// file's owner, matters: an attacker who pre-creates the directory can
    /// also supply a lock file, and ACLs can let this user open it.
    pub(super) fn verify_lock_file(lock_path: &Path, lock: &File) -> io::Result<()> {
        let dir = lock_path
            .parent()
            .ok_or_else(|| untrusted(lock_path, "has no parent directory"))?;
        verify_dir(dir)?;
        let euid = rustix::process::geteuid().as_raw();
        verify_owner(dir, std::fs::symlink_metadata(dir)?.uid(), euid)?;
        verify_owner(lock_path, lock.metadata()?.uid(), euid)
    }

    pub(super) fn verify_owner(path: &Path, owner_uid: u32, current_uid: u32) -> io::Result<()> {
        if owner_uid != current_uid {
            return Err(untrusted(
                path,
                &format!("is owned by uid {owner_uid}, not the current user ({current_uid})"),
            ));
        }
        Ok(())
    }

    pub(super) fn bind_name(socket: &SocketAddr) -> io::Result<BindName> {
        match socket {
            SocketAddr::Path(path) => Ok(BindName::Path(path.clone())),
            SocketAddr::PipeFile(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "named pipes are Windows-only",
            )),
        }
    }

    /// A Unix socket's path is fixed; there is nothing to publish.
    pub(super) fn publish(_socket: &SocketAddr, _bind: &BindName) -> io::Result<()> {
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
    use super::{BindName, Endpoint, SocketAddr};
    use std::{
        collections::hash_map::RandomState,
        fs::File,
        hash::BuildHasher,
        io,
        path::{Path, PathBuf},
        time::Instant,
    };

    /// `%LOCALAPPDATA%` is per-user by ACL, so the lock and the published
    /// pipe name live there. The pipe namespace itself is shared by every
    /// account, which is why the name is random per run and only readable
    /// from this directory.
    pub(super) fn endpoint(identifier: &str) -> io::Result<Endpoint> {
        let local = std::env::var_os("LOCALAPPDATA")
            .filter(|dir| !dir.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "%LOCALAPPDATA% is not set"))?;
        let dir = PathBuf::from(local).join(identifier);
        std::fs::create_dir_all(&dir)?;
        Ok(endpoint_in_dir(&dir))
    }

    pub(super) fn endpoint_in_dir(dir: &Path) -> Endpoint {
        Endpoint {
            lock_path: dir.join("single-instance.lock"),
            socket: SocketAddr::PipeFile(dir.join("single-instance.pipe")),
        }
    }

    pub(super) fn verify_lock_file(_lock_path: &Path, _lock: &File) -> io::Result<()> {
        Ok(())
    }

    /// `RandomState` keys come from the OS random source, so the name can't
    /// be guessed ahead of time by another account.
    pub(super) fn bind_name(socket: &SocketAddr) -> io::Result<BindName> {
        let SocketAddr::PipeFile(file) = socket else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unix sockets are not used on Windows",
            ));
        };
        let high = RandomState::new().hash_one(std::process::id());
        let low = RandomState::new().hash_one(Instant::now());
        let stem = file
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "ide".to_string());
        Ok(BindName::Pipe(format!("{stem}-{high:016x}{low:016x}-si")))
    }

    /// Written only after the pipe exists, and through a rename so a reader
    /// never sees a half-written name.
    pub(super) fn publish(socket: &SocketAddr, bind: &BindName) -> io::Result<()> {
        let (SocketAddr::PipeFile(file), BindName::Pipe(name)) = (socket, bind) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pipe endpoint expected",
            ));
        };
        let staging = file.with_extension("pipe.tmp");
        std::fs::write(&staging, name)?;
        std::fs::rename(&staging, file)
    }

    /// A crashed primary leaves its published name behind; the new lock
    /// holder removes it before choosing a fresh one, so a secondary never
    /// connects to a stale (and possibly squatted) name.
    pub(super) fn remove_stale_socket(socket: &SocketAddr) -> io::Result<()> {
        let SocketAddr::PipeFile(file) = socket else {
            return Ok(());
        };
        match std::fs::remove_file(file) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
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
        let dir = dir.join(identifier);
        std::fs::create_dir_all(&dir).unwrap();
        platform::endpoint_in_dir(&dir)
    }

    fn claim_primary_eventually(endpoint: &Endpoint) -> Primary {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(Claim::Primary(primary)) = claim(endpoint, &message("/", &[])) {
                return primary;
            }
            assert!(Instant::now() < deadline, "never became primary");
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
            .listen(move |forwarded| tx.send(forwarded).is_ok())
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
                .listen(move |forwarded| tx.send(forwarded).is_ok())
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
        claim_primary_eventually(&endpoint);
    }

    #[test]
    fn oversized_launch_is_refused_before_anything_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.big");
        let (tx, rx) = mpsc::channel();
        let _owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
            .listen(move |forwarded| tx.send(forwarded).is_ok())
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
            .listen(move |forwarded| tx.send(forwarded).is_ok())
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
            .listen(move |forwarded| tx.send(forwarded).is_ok())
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
        let bind = platform::bind_name(&endpoint.socket).unwrap();
        let listener = ListenerOptions::new()
            .name(bind.name().unwrap())
            .create_sync()
            .unwrap();
        platform::publish(&endpoint.socket, &bind).unwrap();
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
            .listen(|_| true)
            .unwrap();
        drop(owner);

        assert!(connect_bounded(&endpoint.socket, Duration::from_millis(500)).is_err());
        claim_primary_eventually(&endpoint);
    }

    #[test]
    fn stalled_clients_cannot_exhaust_readers_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.flood");
        let (tx, rx) = mpsc::channel();
        let _owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
            .listen(move |forwarded| tx.send(forwarded).is_ok())
            .unwrap();

        // More stalled peers than readers; the extras are refused, not queued.
        let stalled: Vec<_> = (0..MAX_READERS + 4)
            .filter_map(|_| connect_bounded(&endpoint.socket, Duration::from_secs(2)).ok())
            .collect();
        std::thread::sleep(ACCEPT_POLL * 4);
        // Once they hang up their readers are freed and handoffs work again.
        drop(stalled);
        std::thread::sleep(ACCEPT_POLL * 4);

        let sent = message("/", &["ide", "after-flood.md"]);
        assert!(matches!(claim(&endpoint, &sent).unwrap(), Claim::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), sent);
    }

    #[test]
    fn oversized_first_launch_still_becomes_primary() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.bigfirst");
        let huge = "x".repeat(MAX_MESSAGE_BYTES + 10);
        assert!(matches!(
            claim(&endpoint, &message("/", &[&huge])).unwrap(),
            Claim::Primary(_)
        ));
    }

    #[test]
    fn claim_ownership_takes_a_free_lock_and_never_forwards() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.ownership");
        let first = claim_ownership(&endpoint).unwrap();
        assert!(first.is_some());
        assert!(claim_ownership(&endpoint).unwrap().is_none());
    }

    #[test]
    fn takes_over_when_the_primary_exits_mid_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.exiting");
        let holder = primary(claim(&endpoint, &message("/", &[])).unwrap());
        // Holds the lock without ever listening, then exits.
        let exiting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(holder);
        });
        let outcome = claim(&endpoint, &message("/", &["ide"]));
        exiting.join().unwrap();
        // A fork elsewhere in this test binary can briefly keep the lock
        // looking held; then the launch falls back, which is also correct.
        match outcome {
            Ok(Claim::Primary(_)) => {}
            Ok(Claim::Forwarded) => panic!("nothing was listening to forward to"),
            Err(_) => {
                claim_primary_eventually(&endpoint);
            }
        }
    }

    #[test]
    fn expired_requests_are_dropped_without_an_ack() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.expired");
        let (tx, rx) = mpsc::channel();
        let _owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
            .listen(move |forwarded| tx.send(forwarded).is_ok())
            .unwrap();

        let payload = encode(&message("/", &["ide", "late.md"])).unwrap();
        let mut raw = connect_bounded(&endpoint.socket, Duration::from_secs(2)).unwrap();
        raw.write_all(&(payload.len() as u32).to_le_bytes())
            .unwrap();
        let already_expired = unix_millis(SystemTime::now()).unwrap() - 1;
        raw.write_all(&already_expired.to_le_bytes()).unwrap();
        raw.write_all(&payload).unwrap();
        let mut reply = [0u8; 1];
        assert!(raw.read_exact(&mut reply).is_err());
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn no_ack_when_the_app_does_not_take_the_launch() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint(dir.path(), "com.example.refused");
        let _owner = primary(claim(&endpoint, &message("/", &[])).unwrap())
            .listen(|_| false)
            .unwrap();
        assert!(claim(&endpoint, &message("/", &["ide"])).is_err());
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
            let uid = rustix::process::geteuid().as_raw();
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
                .listen(move |forwarded| tx.send(forwarded).is_ok())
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
            let error = claim(&endpoint, &message("/", &[])).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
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
                .listen(|_| true)
                .unwrap();
            assert!(socket.exists());
            owner.shutdown().unwrap();
            assert!(!socket.exists());
        }
    }
}
