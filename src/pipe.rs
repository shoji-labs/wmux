//! The transport between clients and the server: a named pipe on Windows,
//! a Unix domain socket elsewhere. Both give the same [`PipeConn`],
//! [`PipeListener`] and [`ListenerCloser`], so nothing above this module
//! knows which it has.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use windows::*;
