//! The console wmux runs in: its size, getting one when a command needs it,
//! and keeping its handles from the processes wmux starts.
//!
//! Reading and writing it while a session is shown (its modes, keys, mouse,
//! the alternate screen) is ShojiTty's: see [`crate::client_ui`].

#[cfg(windows)]
use windows_sys::Win32::System::Console::{
    GetConsoleScreenBufferInfo, GetStdHandle, CONSOLE_SCREEN_BUFFER_INFO, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE,
};

/// Terminal dimensions in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Size {
    /// Clamps degenerate sizes. A zero dimension makes ConPTY unhappy, and a
    /// minimized or hidden window can legitimately report one.
    pub fn sanitized(self) -> Size {
        Size {
            cols: self.cols.max(1),
            rows: self.rows.max(1),
        }
    }
}

impl Default for Size {
    fn default() -> Self {
        Size { cols: 80, rows: 24 }
    }
}

/// Current size of the console window (not the scrollback buffer).
#[cfg(windows)]
pub fn console_size() -> Size {
    unsafe {
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
        if GetConsoleScreenBufferInfo(stdout, &mut info) == 0 {
            return Size::default();
        }
        let window = info.srWindow;
        Size {
            cols: (window.Right - window.Left + 1).max(1) as u16,
            rows: (window.Bottom - window.Top + 1).max(1) as u16,
        }
        .sanitized()
    }
}

/// `ALLOC_CONSOLE_OPTIONS` from consoleapi.h (Windows 11 24H2+).
#[cfg(windows)]
#[repr(C)]
struct AllocConsoleOptions {
    mode: i32,
    use_show_window: i32,
    show_window: u16,
}

/// `ALLOC_CONSOLE_MODE_DEFAULT`: a new console unless the parent asked for
/// none with `DETACHED_PROCESS`.
#[cfg(windows)]
const ALLOC_CONSOLE_MODE_DEFAULT: i32 = 0;

/// Gives this process the console it would have had without the manifest's
/// `consoleAllocationPolicy=detached` (see `build.rs`).
///
/// The policy exists for `wmux com-server`, which COM starts with no console
/// and must not get one. Every command that talks to a console calls this
/// first, so run from Win+R, or with `CREATE_NEW_CONSOLE` (the legacy console
/// host, the `--visible` viewer), it gets a console as before. A process that
/// inherited one keeps it.
///
/// Windows before 24H2 ignores the policy and has already allocated the
/// console, and has no `AllocConsoleWithOptions` either, so this does nothing
/// there.
#[cfg(windows)]
pub fn ensure_console() {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    type AllocConsoleWithOptions =
        unsafe extern "system" fn(*const AllocConsoleOptions, *mut i32) -> i32;

    let kernel32: Vec<u16> = "kernel32.dll".encode_utf16().chain([0]).collect();
    unsafe {
        let module = GetModuleHandleW(kernel32.as_ptr());
        if module.is_null() {
            return;
        }
        let Some(proc) = GetProcAddress(module, c"AllocConsoleWithOptions".as_ptr().cast()) else {
            return;
        };
        let alloc: AllocConsoleWithOptions = std::mem::transmute(proc);
        let options = AllocConsoleOptions {
            mode: ALLOC_CONSOLE_MODE_DEFAULT,
            use_show_window: 0,
            show_window: 0,
        };
        let mut result = 0;
        alloc(&options, &mut result);
    }
}

#[cfg(not(windows))]
pub fn ensure_console() {}

/// The terminal's size, from whichever of the standard streams is one.
#[cfg(unix)]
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

/// Nothing to do on Unix: [`crate::launch::spawn_detached`] gives the
/// server `/dev/null` for each stream, and a Unix child inherits nothing
/// else that a caller would wait on.
#[cfg(unix)]
pub fn keep_std_handles_from_children() {}

/// Stops the processes this one starts from inheriting its standard handles.
///
/// A caller that captures a command's output waits until every holder of that
/// pipe lets go of it. The server outlives the command that started it, so a
/// server that inherited the pipe would keep the caller waiting for as long
/// as it ran.
#[cfg(windows)]
pub fn keep_std_handles_from_children() {
    use windows_sys::Win32::Foundation::{
        SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::STD_ERROR_HANDLE;

    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: a standard handle belongs to the process for its whole
        // life, and clearing a flag on it does not close or replace it.
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_dimensions_are_clamped_to_one() {
        let s = Size { cols: 0, rows: 0 }.sanitized();
        assert_eq!(s, Size { cols: 1, rows: 1 });
    }

    #[test]
    fn ordinary_dimensions_survive_sanitizing() {
        let s = Size {
            cols: 120,
            rows: 30,
        };
        assert_eq!(s.sanitized(), s);
    }

    #[test]
    fn default_size_is_a_classic_terminal() {
        assert_eq!(Size::default(), Size { cols: 80, rows: 24 });
    }
}
