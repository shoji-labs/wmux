//! Session naming, pipe path construction, and discovery.
//!
//! Every session is reachable at a named pipe whose name embeds the SID of the
//! user who created it. Including the SID means two users on the same machine
//! can both have a session called `build` without colliding, and it makes the
//! `ls` listing naturally scoped to the current user.

use anyhow::{bail, Context, Result};

/// Prefix shared by every wmux pipe, before the SID.
const PIPE_PREFIX: &str = "wmux";

pub use crate::platform::user::current_user_sid;
use crate::platform::user::{answers, pipe_dir};

/// Longest session name we accept. Pipe names may be up to 256 characters
/// total and the SID eats a chunk of that, so we stay well clear.
pub const MAX_NAME_LEN: usize = 64;

/// Rejects session names that would be ambiguous in a pipe path or awkward on
/// a command line.
///
/// We allow ASCII alphanumerics plus `-` and `_`. Notably `.` is excluded
/// because it separates the fields of the pipe name.
pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("session name must not be empty");
    }
    if name.len() > MAX_NAME_LEN {
        bail!(
            "session name is {} characters; the maximum is {MAX_NAME_LEN}",
            name.len()
        );
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '-' || *c == '_'))
    {
        bail!("session name contains {bad:?}; only letters, digits, '-' and '_' are allowed");
    }
    Ok(())
}

/// Environment variable naming the server to talk to, as tmux's `-L` does.
/// Sessions of one socket are invisible to another.
pub const SOCKET_ENV: &str = "WMUX_SOCKET";

/// The socket every command uses unless told otherwise.
pub const DEFAULT_SOCKET: &str = "default";

/// The socket a command uses when neither `-L` nor `WMUX_SOCKET` names one:
/// the installed server's for a release build, and a server of its own for
/// any other, so a development build never reaches the installed wmux's
/// sessions. `-L default` still does.
#[cfg(wmux_release)]
pub const BUILD_SOCKET: &str = DEFAULT_SOCKET;
#[cfg(not(wmux_release))]
pub const BUILD_SOCKET: &str = "development";

/// Prefix of the pipe a server takes requests on that concern no one
/// session, such as starting one.
const SERVER_PIPE_PREFIX: &str = "wmux-server";

/// A wmux server, by its socket (tmux's `-L`): where its pipes are, and the
/// sessions it holds. Sessions of one socket are invisible to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    /// None for the default socket.
    socket: Option<String>,
}

impl Server {
    /// The server `socket` names; none, or a blank one, is the build's
    /// (`BUILD_SOCKET`). A name that could not be part of a pipe's is the
    /// default socket's.
    pub fn named(socket: Option<&str>) -> Server {
        let socket = match socket.map(str::trim) {
            Some(named) if !named.is_empty() => named,
            _ => BUILD_SOCKET,
        };
        Server {
            socket: (socket != DEFAULT_SOCKET && validate_name(socket).is_ok())
                .then(|| socket.to_string()),
        }
    }

    /// The server `WMUX_SOCKET` names.
    pub fn from_environment() -> Server {
        Server::named(std::env::var(SOCKET_ENV).ok().as_deref())
    }

    /// Its socket, when it is not the default.
    pub fn socket(&self) -> Option<&str> {
        self.socket.as_deref()
    }

    /// What every session pipe of this user and socket starts with. Names
    /// hold no `.`, so a socket's sessions never read as the default's.
    fn leaf_prefix(&self, sid: &str) -> String {
        match &self.socket {
            Some(socket) => format!("{PIPE_PREFIX}.{sid}.{socket}."),
            None => format!("{PIPE_PREFIX}.{sid}."),
        }
    }

    /// The pipe *name* (no `\\.\pipe\` prefix) that a session occupies.
    pub fn pipe_leaf_for(&self, sid: &str, name: &str) -> String {
        format!("{}{name}", self.leaf_prefix(sid))
    }

    /// The full pipe path of a session belonging to the given user SID.
    pub fn pipe_path_for(&self, sid: &str, name: &str) -> String {
        format!("{}{}", pipe_dir(), self.pipe_leaf_for(sid, name))
    }

    /// The full pipe path of a session belonging to the current user.
    pub fn pipe_path(&self, name: &str) -> Result<String> {
        validate_name(name)?;
        Ok(self.pipe_path_for(&current_user_sid()?, name))
    }

    fn server_pipe_leaf_for(&self, sid: &str) -> String {
        let socket = self.socket.as_deref().unwrap_or(DEFAULT_SOCKET);
        format!("{SERVER_PIPE_PREFIX}.{sid}.{socket}")
    }

    /// The full path of the server's own pipe, for the given user SID.
    pub fn server_pipe_path_for(&self, sid: &str) -> String {
        format!("{}{}", pipe_dir(), self.server_pipe_leaf_for(sid))
    }

    /// The full path of the current user's server's own pipe.
    pub fn server_pipe_path(&self) -> Result<String> {
        Ok(self.server_pipe_path_for(&current_user_sid()?))
    }

    /// Whether the server is running. A directory listing, for the reason
    /// [`Server::session_exists`] gives.
    pub fn running(&self) -> Result<bool> {
        let leaf = self.server_pipe_leaf_for(&current_user_sid()?);
        Ok(pipe_directory_names()?.contains(&leaf))
    }

    /// Recovers a session name from a pipe leaf name, if it belongs to `sid`.
    pub fn session_name_from_leaf(&self, sid: &str, leaf: &str) -> Option<String> {
        let prefix = self.leaf_prefix(sid);
        leaf.strip_prefix(&prefix)
            .filter(|rest| !rest.is_empty() && validate_name(rest).is_ok())
            .map(|rest| rest.to_string())
    }

    /// The names of every live session of the current user.
    ///
    /// Windows exposes named pipes as a directory listing, so discovery is a
    /// filtered `read_dir`. A pipe only exists while its server process holds
    /// it open, which makes this listing self-cleaning: if a session server
    /// dies, its pipe disappears and it stops showing up here.
    pub fn list_sessions(&self) -> Result<Vec<String>> {
        let sid = current_user_sid()?;
        let mut names: Vec<String> = pipe_directory_names()?
            .iter()
            .filter_map(|leaf| self.session_name_from_leaf(&sid, leaf))
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// Whether a session with this name is live.
    ///
    /// Deliberately a directory listing rather than a `Path::exists` on the
    /// pipe path. Probing a named pipe with the ordinary filesystem APIs
    /// opens a *client* connection to it, which consumes the instance the
    /// server is waiting on and breaks the session. Enumerating the pipe
    /// directory is a read-only operation with no such side effect.
    pub fn session_exists(&self, name: &str) -> Result<bool> {
        validate_name(name)?;
        Ok(self.list_sessions()?.iter().any(|n| n == name))
    }

    /// The next free `wmux-N` style name.
    pub fn next_free_name(&self) -> Result<String> {
        let existing = self.list_sessions().unwrap_or_default();
        for n in 0.. {
            let candidate = format!("wmux-{n}");
            if !existing.contains(&candidate) {
                return Ok(candidate);
            }
        }
        unreachable!("the loop above returns for some n")
    }
}

/// The names in the pipe directory. A directory that does not exist (no
/// server has made it yet) holds none.
fn pipe_directory_names() -> Result<Vec<String>> {
    let dir = pipe_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("failed to list {dir}")),
    };
    Ok(entries
        .flatten()
        // Pipe names are almost always ASCII; skip anything that is not
        // valid UTF-16-to-UTF-8 rather than failing the whole listing.
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|leaf| answers(&dir, leaf))
        .collect())
}

/// Environment variable the server sets inside every session, naming it.
///
/// Anything running in a session inherits this, which is how commands like
/// `wmux detach` can tell which session they are inside without being told.
pub const SESSION_ENV: &str = "WMUX_SESSION";

/// Resolves which session a command should act on.
///
/// An explicit name always wins. Otherwise fall back to the session the caller
/// is running inside, and fail with something actionable if it is neither.
pub fn resolve_target(explicit: Option<String>, from_env: Option<String>) -> Result<String> {
    if let Some(name) = explicit {
        validate_name(&name)?;
        return Ok(name);
    }
    match from_env {
        Some(name) if !name.trim().is_empty() => {
            let name = name.trim().to_string();
            validate_name(&name)?;
            Ok(name)
        }
        _ => bail!(
            "not running inside a wmux session, so there is nothing to detach.\n\
             Name a session explicitly, for example `wmux detach build`, or run \
             `wmux ls` to see what is running."
        ),
    }
}

/// The session named by `WMUX_SESSION`, which the server sets inside every
/// session.
pub fn session_from_environment() -> Option<String> {
    let name = std::env::var(SESSION_ENV).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The pane named by `TMUX_PANE` (`%N`), which the server sets inside every
/// pane.
pub fn pane_from_environment() -> Option<u32> {
    let pane = std::env::var("TMUX_PANE").ok()?;
    pane.trim().strip_prefix('%')?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "S-1-5-21-1111111111-2222222222-3333333333-1001";

    #[test]
    fn ordinary_names_are_accepted() {
        for name in ["build", "a", "my-session_2", "WMUX9"] {
            validate_name(name).unwrap_or_else(|e| panic!("{name} should be valid: {e}"));
        }
    }

    #[test]
    #[cfg(not(wmux_release))]
    fn a_development_build_has_a_server_of_its_own() {
        const DEVELOPMENT_SOCKET: &str = "development";
        assert_eq!(BUILD_SOCKET, DEVELOPMENT_SOCKET);
        assert_ne!(BUILD_SOCKET, DEFAULT_SOCKET);
        assert!(validate_name(BUILD_SOCKET).is_ok());
    }

    #[test]
    fn empty_name_is_rejected() {
        assert!(validate_name("").is_err());
    }

    #[test]
    fn overlong_name_is_rejected() {
        let name = "a".repeat(MAX_NAME_LEN + 1);
        assert!(validate_name(&name).is_err());
        assert!(validate_name(&"a".repeat(MAX_NAME_LEN)).is_ok());
    }

    #[test]
    fn path_separators_and_dots_are_rejected() {
        // A name that escaped validation could redirect the pipe path.
        for name in [r"..\..\evil", "a/b", "a.b", "a b", "a\\b", "a\0b"] {
            assert!(validate_name(name).is_err(), "{name} should be rejected");
        }
    }

    #[test]
    fn pipe_path_embeds_sid_and_name() {
        const SESSION: &str = "build";
        const SOCKET: &str = "tests";
        assert_eq!(
            Server::named(Some(SOCKET)).pipe_path_for(SID, SESSION),
            format!(r"{}wmux.{SID}.{SOCKET}.{SESSION}", pipe_dir())
        );
        assert_eq!(
            Server::named(Some(DEFAULT_SOCKET)).pipe_path_for(SID, SESSION),
            format!(r"{}wmux.{SID}.{SESSION}", pipe_dir())
        );
    }

    #[test]
    fn leaf_roundtrips_through_session_name() {
        let server = Server::from_environment();
        let leaf = server.pipe_leaf_for(SID, "build");
        assert_eq!(
            server.session_name_from_leaf(SID, &leaf).as_deref(),
            Some("build")
        );
    }

    #[test]
    fn leaf_from_another_user_is_ignored() {
        let server = Server::from_environment();
        let leaf = server.pipe_leaf_for("S-1-5-21-9-9-9-500", "build");
        assert_eq!(server.session_name_from_leaf(SID, &leaf), None);
    }

    #[test]
    fn an_explicit_name_wins_over_the_environment() {
        let got = resolve_target(Some("chosen".into()), Some("ambient".into())).unwrap();
        assert_eq!(got, "chosen");
    }

    #[test]
    fn the_ambient_session_is_used_when_no_name_is_given() {
        let got = resolve_target(None, Some("ambient".into())).unwrap();
        assert_eq!(got, "ambient");
    }

    #[test]
    fn surrounding_whitespace_in_the_environment_is_ignored() {
        let got = resolve_target(None, Some("  ambient \n".into())).unwrap();
        assert_eq!(got, "ambient");
    }

    #[test]
    fn outside_a_session_with_no_name_is_an_actionable_error() {
        for env in [None, Some(String::new()), Some("   ".into())] {
            let err = resolve_target(None, env).unwrap_err().to_string();
            assert!(
                err.contains("not running inside a wmux session"),
                "unhelpful error: {err}"
            );
            assert!(err.contains("wmux ls"), "should point somewhere: {err}");
        }
    }

    #[test]
    fn a_bogus_ambient_session_name_is_rejected() {
        assert!(resolve_target(None, Some("../evil".into())).is_err());
    }

    #[test]
    fn unrelated_pipes_are_ignored() {
        for leaf in ["chrome.sync", "wmux", "wmuxfoo", "wmux..build"] {
            assert_eq!(
                Server::from_environment().session_name_from_leaf(SID, leaf),
                None,
                "{leaf}"
            );
        }
    }
}
