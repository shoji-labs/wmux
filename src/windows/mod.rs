//! What wmux does differently on Windows. `src/unix/` has a module of the
//! same name for each one that every system needs; the rest (the
//! default-terminal handoff) exist only here. Shared code reaches them as
//! `crate::platform::…`.

pub mod console;
pub mod default_host;
pub mod handoff;
pub mod legacy;
pub mod library;
pub mod pipe;
pub mod process;
pub mod user;
