//! What wmux does differently on macOS and Linux. Each module here has one
//! of the same name in `src/windows/`; shared code reaches them as
//! `crate::platform::…`.

pub mod console;
pub mod legacy;
pub mod library;
pub mod pipe;
pub mod process;
pub mod user;
