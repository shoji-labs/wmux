//! wmux — terminal session persistence and tmux's commands, on Windows,
//! macOS and Linux.
//!
//! The crate is split into a library and a thin binary so that the session
//! protocol can be driven directly from integration tests. Attaching for real
//! needs a terminal; the protocol does not, which is what makes the
//! detach/reattach behaviour testable in CI.
//!
//! # Architecture
//!
//! ```text
//!   wmux new ──spawns──> wmux server (no terminal of its own)
//!                             │
//!                             ├── pseudoconsole (ConPTY, or a Unix pty) ──> the shell
//!                             ├── the panes library (ShojiTty: screen models, drawing, input)
//!                             └── named pipe / Unix socket ──< wmux attach (any terminal)
//! ```
//!
//! The server keeps a terminal model of every pane because a pseudoconsole
//! only ever hands out a *stream*. Once bytes have gone by there is no way
//! to ask what the screen looks like now, so the server's UI (ShojiTty, in
//! the panes library) replays the stream into a screen model per pane,
//! draws each new client from it, and answers `capture` from it.

/// What wmux does differently on each system: `src/windows/` or
/// `src/unix/`, with a module of the same name in each for what every
/// system needs.
#[cfg_attr(windows, path = "windows/mod.rs")]
#[cfg_attr(unix, path = "unix/mod.rs")]
mod platform;

#[cfg(windows)]
pub use platform::{default_host, handoff};
pub use platform::{legacy, pipe};

pub mod buffers;
pub mod client;
pub mod client_ui;
pub mod commands;
pub mod config;
pub mod console;
pub mod exec;
pub mod format;
pub mod keys;
pub mod launch;
pub mod layout;
pub mod protocol;
pub mod run;
pub mod server;
pub mod server_ui;
pub mod session;
pub mod snapshot;
pub mod target;
pub mod tmux;

/// What `wmux -V` reports. A build not made by the release pipeline names
/// its commit, machine and profile (`0.18.1-f9029b-x64rel`), so it is never
/// taken for the release of the same number, even one installed like it.
#[cfg(wmux_published)]
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
#[cfg(not(wmux_published))]
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "-", env!("WMUX_BUILD_TAG"));

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(not(wmux_published))]
    fn an_unpublished_build_names_its_commit_machine_and_profile() {
        const COMMIT_DIGITS: usize = 6;
        let tag = super::VERSION
            .strip_prefix(concat!(env!("CARGO_PKG_VERSION"), "-"))
            .expect("the package version first");
        let (commit, build) = tag.split_once('-').expect("commit-machineprofile");
        assert_eq!(commit.len(), COMMIT_DIGITS, "{tag}");
        assert!(commit.chars().all(|c| c.is_ascii_hexdigit()), "{tag}");
        assert!(build.ends_with("dbg") || build.ends_with("rel"), "{tag}");
    }
}
