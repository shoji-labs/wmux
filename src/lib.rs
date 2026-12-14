//! wmux — terminal session persistence for Windows.
//!
//! The crate is split into a library and a thin binary so that the session
//! protocol can be driven directly from integration tests. Attaching for real
//! needs a console; the protocol does not, which is what makes the
//! detach/reattach behaviour testable in CI.
//!
//! # Architecture
//!
//! ```text
//!   wmux new ──spawns──> wmux server (DETACHED_PROCESS, no console)
//!                             │
//!                             ├── ConPTY ──> pwsh.exe
//!                             ├── vt100::Parser  (screen model for repaint)
//!                             └── named pipe ──< wmux attach (any terminal)
//! ```
//!
//! The server keeps the terminal model because ConPTY only ever hands out a
//! *stream*. Once bytes have gone by there is no way to ask Windows what the
//! screen looks like now, so wmux replays the stream into a terminal model and
//! serialises that model back to VT for each new client.

pub mod client;
pub mod console;
pub mod default_host;
pub mod format;
pub mod handoff;
pub mod keys;
pub mod launch;
pub mod layout;
pub mod legacy;
pub mod pipe;
pub mod protocol;
pub mod run;
pub mod server;
pub mod server_ui;
pub mod session;
pub mod snapshot;
pub mod target;
pub mod tmux;

/// What `wmux -V` reports. A build not made by the release pipeline is
/// marked `-dev`, so it is never taken for the release of the same number,
/// even one installed like a release.
#[cfg(wmux_published)]
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
#[cfg(not(wmux_published))]
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "-dev");

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(not(wmux_published))]
    fn a_development_build_says_so_in_its_version() {
        const DEVELOPMENT: &str = "-dev";
        assert_eq!(
            super::VERSION,
            format!("{}{DEVELOPMENT}", env!("CARGO_PKG_VERSION"))
        );
    }
}
