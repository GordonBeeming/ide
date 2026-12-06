//! Keeps one running copy of the app per bundle identifier. A later launch
//! hands its argv to the running copy over a Unix socket and exits, so
//! `ide <path>` from a terminal opens the path in the app that's already up.
//!
//! The socket lives in the per-user temp dir (`$TMPDIR` on macOS, mode 0700)
//! rather than the shared `/tmp`, so another local account can't connect and
//! make this app open paths of its choosing.

use std::{
    io::{self, Read, Write},
    os::unix::{
        fs::FileTypeExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    thread::JoinHandle,
    time::Duration,
};

/// `sun_path` holds 104 bytes on macOS, including the trailing NUL.
const MAX_SOCKET_PATH_BYTES: usize = 103;

/// A forwarded argv is a handful of paths; anything larger is not from us.
const MAX_MESSAGE_BYTES: u64 = 64 * 1024;

/// A peer that connects and then stalls must not block later launches.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

const CWD_SEPARATOR: &str = "\0\0";
const ARG_SEPARATOR: char = '\0';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forwarded {
    pub cwd: String,
    pub args: Vec<String>,
}

pub fn socket_path(identifier: &str) -> io::Result<PathBuf> {
    socket_path_in(&std::env::temp_dir(), identifier)
}

fn socket_path_in(dir: &Path, identifier: &str) -> io::Result<PathBuf> {
    let name = format!("{}_si.sock", identifier.replace(['.', '-'], "_"));
    let path = dir.join(name);
    if path.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "single-instance socket path is longer than {MAX_SOCKET_PATH_BYTES} bytes: {}",
                path.display()
            ),
        ));
    }
    Ok(path)
}

fn encode(message: &Forwarded) -> Vec<u8> {
    let mut bytes = message.cwd.as_bytes().to_vec();
    bytes.extend_from_slice(CWD_SEPARATOR.as_bytes());
    bytes.extend_from_slice(message.args.join("\0").as_bytes());
    bytes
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

/// Sends `message` to a running instance. `Ok(false)` means nobody is
/// listening, so the caller is the first instance and should call `listen`.
pub fn notify_running(path: &Path, message: &Forwarded) -> io::Result<bool> {
    let mut stream = match UnixStream::connect(path) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    stream.write_all(&encode(message))?;
    stream.shutdown(std::net::Shutdown::Write)?;
    Ok(true)
}

/// Binds the socket and hands each forwarded launch to `on_message` from a
/// dedicated thread. `on_message` runs off the main thread; callers that touch
/// windows must hop to it themselves.
pub fn listen<F>(path: &Path, on_message: F) -> io::Result<JoinHandle<()>>
where
    F: Fn(Forwarded) + Send + 'static,
{
    remove_stale_socket(path)?;
    let listener = UnixListener::bind(path)?;
    std::thread::Builder::new()
        .name("single-instance".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream.and_then(read_message) {
                    Ok(message) => on_message(message),
                    Err(error) => eprintln!("single-instance: ignored a launch message: {error}"),
                }
            }
        })
}

fn read_message(stream: UnixStream) -> io::Result<Forwarded> {
    match stream.set_read_timeout(Some(READ_TIMEOUT)) {
        Ok(()) => {}
        // macOS answers EINVAL when the peer has already written and closed,
        // the usual case for a launch that hands off and exits. Everything it
        // sent is buffered, so the read below can't stall.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
        Err(error) => return Err(error),
    }
    let mut bytes = Vec::new();
    stream.take(MAX_MESSAGE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "single-instance message is too large",
        ));
    }
    decode(&bytes)
}

/// A crashed instance leaves its socket file behind. Only a socket is removed,
/// so a misconfigured path can never delete a regular file.
fn remove_stale_socket(path: &Path) -> io::Result<()> {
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

pub fn cleanup(path: &Path) -> io::Result<()> {
    match remove_stale_socket(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn message(cwd: &str, args: &[&str]) -> Forwarded {
        Forwarded {
            cwd: cwd.to_string(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
        }
    }

    #[test]
    fn round_trips_cwd_and_args() {
        let original = message("/Users/me/My Project", &["/Applications/ide.app", "a b.md"]);
        assert_eq!(decode(&encode(&original)).unwrap(), original);
    }

    #[test]
    fn round_trips_empty_args() {
        let original = message("/tmp", &[]);
        assert_eq!(decode(&encode(&original)).unwrap(), original);
    }

    #[test]
    fn rejects_message_without_separator() {
        assert_eq!(
            decode(b"no separator").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn socket_name_flattens_identifier() {
        let dir = Path::new("/tmp");
        assert_eq!(
            socket_path_in(dir, "com.gordonbeeming.ide-dev").unwrap(),
            dir.join("com_gordonbeeming_ide_dev_si.sock")
        );
    }

    #[test]
    fn rejects_socket_path_over_sun_path_limit() {
        let dir = PathBuf::from(format!("/{}", "d".repeat(120)));
        assert!(socket_path_in(&dir, "com.example").is_err());
    }

    #[test]
    fn no_listener_means_first_instance() {
        let dir = tempfile::tempdir().unwrap();
        let path = socket_path_in(dir.path(), "com.example.first").unwrap();
        assert!(!notify_running(&path, &message("/", &[])).unwrap());
    }

    #[test]
    fn forwards_argv_to_the_running_instance() {
        let dir = tempfile::tempdir().unwrap();
        let path = socket_path_in(dir.path(), "com.example.forward").unwrap();
        let (tx, rx) = mpsc::channel();
        listen(&path, move |forwarded| {
            let _ = tx.send(forwarded);
        })
        .unwrap();

        let sent = message("/work", &["ide", "/work/readme.md"]);
        assert!(notify_running(&path, &sent).unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), sent);
    }

    #[test]
    fn takes_over_a_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = socket_path_in(dir.path(), "com.example.stale").unwrap();
        // Bound and dropped: the file stays, nothing accepts on it.
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        assert!(!notify_running(&path, &message("/", &[])).unwrap());

        let (tx, rx) = mpsc::channel();
        listen(&path, move |forwarded| {
            let _ = tx.send(forwarded);
        })
        .unwrap();
        let sent = message("/", &["ide"]);
        assert!(notify_running(&path, &sent).unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), sent);
    }

    #[test]
    fn refuses_to_replace_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = socket_path_in(dir.path(), "com.example.file").unwrap();
        std::fs::write(&path, b"not a socket").unwrap();
        assert!(listen(&path, |_| {}).is_err());
        assert!(path.is_file());
    }

    #[test]
    fn drops_oversized_messages_and_keeps_listening() {
        let dir = tempfile::tempdir().unwrap();
        let path = socket_path_in(dir.path(), "com.example.big").unwrap();
        let (tx, rx) = mpsc::channel();
        listen(&path, move |forwarded| {
            let _ = tx.send(forwarded);
        })
        .unwrap();

        let huge = "x".repeat(MAX_MESSAGE_BYTES as usize + 10);
        // The listener stops reading at the cap and hangs up, so the sender
        // may see a broken pipe depending on how much the kernel buffered.
        match notify_running(&path, &message("/", &[&huge])) {
            Ok(sent) => assert!(sent),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::BrokenPipe),
        }
        let sent = message("/", &["ide"]);
        assert!(notify_running(&path, &sent).unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), sent);
    }
}
