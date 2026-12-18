//! Unix domain socket transport, with the named pipe transport's API.
//!
//! # Access control
//!
//! Every socket is in a directory of the user's own (`wmux-<uid>`, see
//! `platform::user::pipe_dir`) that only they can enter, and is itself readable and
//! writable by them alone, as tmux's are. A directory of that name owned by
//! anyone else is refused rather than used.
//!
//! # A name left behind
//!
//! A socket's file outlives a process that dies without removing it, where a
//! named pipe goes with its last handle. [`PipeListener::bind`] takes over a
//! name only when nothing answers on it, so a squatter still fails the bind
//! as `FILE_FLAG_FIRST_PIPE_INSTANCE` makes it on Windows.

use anyhow::{bail, Context, Result};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The socket directory's and the socket's own permissions: the user's alone.
const PRIVATE_DIRECTORY: u32 = 0o700;
const PRIVATE_SOCKET: u32 = 0o600;

/// A connected socket, usable concurrently from a reader thread and a writer
/// thread: a socket, unlike a synchronous pipe handle on Windows, does not
/// serialise a read against a write.
pub struct PipeConn {
    stream: UnixStream,
    /// Set by [`PipeConn::hang_up`]: nothing more is read from the peer.
    hung_up: AtomicBool,
}

impl PipeConn {
    fn from_stream(stream: UnixStream) -> PipeConn {
        PipeConn {
            stream,
            hung_up: AtomicBool::new(false),
        }
    }

    /// Stops reading from the peer: a read that is waiting returns, and so
    /// does every later one. What was already written stays readable at the
    /// other end.
    pub fn hang_up(&self) {
        self.hung_up.store(true, Ordering::SeqCst);
        let _ = self.stream.shutdown(std::net::Shutdown::Read);
    }

    /// Opens a client connection to an existing session socket.
    pub fn connect(path: &str) -> Result<PipeConn> {
        let stream = UnixStream::connect(path)
            .with_context(|| format!("could not open session socket {path}"))?;
        Ok(PipeConn::from_stream(stream))
    }

    /// The process at the other end, asked of a connection the server
    /// accepted. `None` when the system cannot say.
    pub fn client_process_id(&self) -> Option<u32> {
        peer_process_id(&self.stream)
    }

    /// The process serving the socket, asked of a connection a client opened.
    /// `None` when the system cannot say.
    pub fn server_process_id(&self) -> Option<u32> {
        peer_process_id(&self.stream)
    }

    /// Reads into `buf`, returning `Ok(0)` when the peer has gone away.
    pub fn read_bytes(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.hung_up.load(Ordering::SeqCst) {
            return Ok(0);
        }
        match (&self.stream).read(buf) {
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => Ok(0),
            Err(_) if self.hung_up.load(Ordering::SeqCst) => Ok(0),
            read => read,
        }
    }

    /// Writes the whole buffer.
    pub fn write_bytes(&self, buf: &[u8]) -> io::Result<()> {
        (&self.stream).write_all(buf)
    }
}

// Blanket `Read`/`Write` on a shared reference so the framing helpers in
// `protocol` work directly against an `Arc<PipeConn>` held by two threads.
impl Read for &PipeConn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        PipeConn::read_bytes(self, buf)
    }
}

impl Write for &PipeConn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        PipeConn::write_bytes(self, buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn peer_process_id(stream: &UnixStream) -> Option<u32> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the buffer is a `ucred` and `len` its size.
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (ok == 0 && credentials.pid > 0).then_some(credentials.pid as u32)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn peer_process_id(stream: &UnixStream) -> Option<u32> {
    /// `SOL_LOCAL` in `<sys/un.h>`.
    const SOL_LOCAL: libc::c_int = 0;
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: the buffer is a `pid_t` and `len` its size.
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        )
    };
    (ok == 0 && pid > 0).then_some(pid as u32)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
fn peer_process_id(_stream: &UnixStream) -> Option<u32> {
    None
}

/// Accepts client connections for one session.
pub struct PipeListener {
    path: String,
    listener: UnixListener,
    /// The socket file's identity, so that dropping the listener removes
    /// its own file and never a successor's of the same name.
    identity: Option<(u64, u64)>,
    closing: Arc<Closing>,
}

struct Closing {
    closed: AtomicBool,
    path: String,
}

/// Closes a [`PipeListener`] from another thread: its `accept` returns
/// `None`, now or the next time it is called.
#[derive(Clone)]
pub struct ListenerCloser(Arc<Closing>);

impl ListenerCloser {
    pub fn close(&self) {
        self.0.closed.store(true, Ordering::SeqCst);
        // A waiting `accept` returns only for a connection: make one.
        let _ = UnixStream::connect(&self.0.path);
    }
}

impl PipeListener {
    /// Claims the socket's name, failing if a live process already owns it.
    /// `_sid` is the Windows SID the pipe's DACL grants; here the directory's
    /// permissions do that.
    pub fn bind(path: &str, _sid: &str) -> Result<PipeListener> {
        if let Some(directory) = Path::new(path).parent() {
            private_directory(directory)?;
        }
        if Path::new(path).exists() {
            if UnixStream::connect(path).is_ok() {
                bail!("could not create session socket {path}: it is in use");
            }
            // Nothing answers: a server that died without removing it.
            std::fs::remove_file(path)
                .with_context(|| format!("could not remove the stale socket {path}"))?;
        }
        let listener = UnixListener::bind(path)
            .with_context(|| format!("could not create session socket {path}"))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(PRIVATE_SOCKET))
            .with_context(|| format!("could not make {path} private"))?;
        Ok(PipeListener {
            path: path.to_string(),
            identity: identity(path),
            listener,
            closing: Arc::new(Closing {
                closed: AtomicBool::new(false),
                path: path.to_string(),
            }),
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn closer(&self) -> ListenerCloser {
        ListenerCloser(self.closing.clone())
    }

    /// Blocks until a client connects. `None` once the listener has been
    /// closed through its [`ListenerCloser`].
    pub fn accept(&mut self) -> Result<Option<PipeConn>> {
        if self.closing.closed.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let (stream, _) = self
            .listener
            .accept()
            .with_context(|| format!("could not accept on {}", self.path))?;
        if self.closing.closed.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(PipeConn::from_stream(stream)))
    }
}

impl Drop for PipeListener {
    fn drop(&mut self) {
        if self.identity.is_some() && identity(&self.path) == self.identity {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn identity(path: &str) -> Option<(u64, u64)> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

/// Makes `directory` if it is missing, and refuses it unless it is the
/// user's own and no one else's to enter.
fn private_directory(directory: &Path) -> Result<()> {
    match std::fs::DirBuilder::new()
        .mode(PRIVATE_DIRECTORY)
        .create(directory)
    {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(e).with_context(|| format!("could not create {}", directory.display()))
        }
    }
    let metadata = std::fs::symlink_metadata(directory)
        .with_context(|| format!("could not read {}", directory.display()))?;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    if !metadata.is_dir() || metadata.uid() != uid {
        bail!(
            "{} is not a directory of this user's; wmux will not put its sockets there",
            directory.display()
        );
    }
    if metadata.mode() & 0o077 != 0 {
        std::fs::set_permissions(
            directory,
            std::fs::Permissions::from_mode(PRIVATE_DIRECTORY),
        )
        .with_context(|| format!("could not make {} private", directory.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A socket path of its own for each test, short enough for the 104
    /// bytes a socket address holds on macOS.
    fn socket_path(test: &str) -> String {
        format!("/tmp/wmux-test-{}/{test}", std::process::id())
    }

    #[test]
    fn listener_and_client_exchange_frames() {
        use crate::protocol::{ClientMsg, ServerMsg};

        let path = socket_path("frames");
        let mut listener = PipeListener::bind(&path, "").unwrap();
        let server = std::thread::spawn(move || {
            let conn = Arc::new(listener.accept().unwrap().expect("the listener is open"));
            let msg = ClientMsg::read_from(&mut &*conn).unwrap();
            assert_eq!(msg, ClientMsg::Attach { cols: 90, rows: 20 });
            ServerMsg::Repaint(b"hello".to_vec())
                .write_to(&mut &*conn)
                .unwrap();
        });

        let client = Arc::new(PipeConn::connect(&path).unwrap());
        // Asked while the server's end is open: it waits for the request.
        assert_eq!(client.server_process_id(), Some(std::process::id()));
        ClientMsg::Attach { cols: 90, rows: 20 }
            .write_to(&mut &*client)
            .unwrap();
        let reply = ServerMsg::read_from(&mut &*client).unwrap();
        assert_eq!(reply, ServerMsg::Repaint(b"hello".to_vec()));

        server.join().unwrap();
    }

    #[test]
    fn a_client_that_wrote_and_left_before_accept_is_still_heard() {
        use crate::protocol::ClientMsg;

        let path = socket_path("early");
        let mut listener = PipeListener::bind(&path, "").unwrap();

        let client = PipeConn::connect(&path).unwrap();
        ClientMsg::Kill.write_to(&mut &client).unwrap();
        drop(client);

        let conn = listener.accept().unwrap().expect("the listener is open");
        assert_eq!(ClientMsg::read_from(&mut &conn).unwrap(), ClientMsg::Kill);
    }

    #[test]
    fn closing_a_listener_ends_a_waiting_accept_and_frees_the_name() {
        let path = socket_path("close");

        let mut listener = PipeListener::bind(&path, "").unwrap();
        let closer = listener.closer();
        let waiting = std::thread::spawn(move || listener.accept().unwrap().is_none());
        // Long enough for the thread to be inside `accept`; the result is the
        // same when it is not.
        std::thread::sleep(std::time::Duration::from_millis(100));
        closer.close();

        assert!(waiting.join().unwrap(), "accept should report the close");
        PipeListener::bind(&path, "").expect("the name should be free again");
    }

    #[test]
    fn binding_the_same_name_twice_fails() {
        let path = socket_path("dup");
        let _first = PipeListener::bind(&path, "").unwrap();
        assert!(
            PipeListener::bind(&path, "").is_err(),
            "a live socket's name must not be taken over"
        );
    }

    #[test]
    fn a_name_nobody_answers_on_is_taken_over() {
        let path = socket_path("stale");
        private_directory(Path::new(&path).parent().unwrap()).unwrap();
        // A server that died: the file stays, nothing listens.
        drop(UnixListener::bind(&path).unwrap());
        assert!(Path::new(&path).exists());
        PipeListener::bind(&path, "").expect("a stale socket should be replaced");
    }

    #[test]
    fn hanging_up_ends_a_waiting_read() {
        let path = socket_path("hangup");
        let mut listener = PipeListener::bind(&path, "").unwrap();
        let _client = PipeConn::connect(&path).unwrap();
        let conn = Arc::new(listener.accept().unwrap().expect("the listener is open"));
        let reader = {
            let conn = conn.clone();
            std::thread::spawn(move || conn.read_bytes(&mut [0u8; 16]).unwrap())
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        conn.hang_up();
        assert_eq!(reader.join().unwrap(), 0);
    }
}
