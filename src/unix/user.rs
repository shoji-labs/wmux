//! The user, and where their sockets are, on macOS and Linux.

use anyhow::Result;

/// The user's home directory.
pub fn home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(std::path::PathBuf::from)
}

/// The directory a Unix user's sockets live in, as tmux's do:
/// `$TMUX_TMPDIR` or `/tmp`, then `wmux-<uid>`. Not `$TMPDIR`: on macOS that
/// is a path long enough that a socket in it passes the 104 bytes a socket
/// address holds. [`crate::pipe::PipeListener::bind`] makes it, private to
/// the user.
pub fn pipe_dir() -> String {
    let base = std::env::var("TMUX_TMPDIR")
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .unwrap_or_else(|| "/tmp".to_string());
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    format!("{}/wmux-{uid}/", base.trim_end_matches('/'))
}

/// Whether a server is behind this name. A socket's file stays when its
/// server dies or exits without removing it, so only a connection tells, as
/// tmux finds out; the server reads the end of it as a client that left.
pub fn answers(dir: &str, leaf: &str) -> bool {
    std::os::unix::net::UnixStream::connect(format!("{dir}{leaf}")).is_ok()
}

/// The user's uid, which plays the SID's part in every path: the directory
/// of sockets is already the user's alone, so this only keeps one shape of
/// name on every system.
pub fn current_user_sid() -> Result<String> {
    // SAFETY: getuid cannot fail.
    Ok(unsafe { libc::getuid() }.to_string())
}
