//! The terminal wmux runs in, on macOS and Linux.

use crate::console::Size;

/// The terminal's size, from whichever of the standard streams is one.
pub fn console_size() -> Size {
    for fd in [libc::STDOUT_FILENO, libc::STDIN_FILENO, libc::STDERR_FILENO] {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: TIOCGWINSZ writes one `winsize`.
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0 {
            return Size {
                cols: size.ws_col,
                rows: size.ws_row,
            }
            .sanitized();
        }
    }
    Size::default()
}

/// Nothing to do: a process started from a terminal already has it, and one
/// started without has none to get.
pub fn ensure_console() {}

/// Nothing to do: [`crate::launch::spawn_detached`] gives the server
/// `/dev/null` for each stream, and a child inherits nothing else that a
/// caller would wait on.
pub fn keep_std_handles_from_children() {}
