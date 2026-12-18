//! The console wmux runs in, on Windows: its size, getting one when a
//! command needs it, and keeping its handles from the processes wmux starts.

use windows_sys::Win32::System::Console::{
    GetConsoleScreenBufferInfo, GetStdHandle, CONSOLE_SCREEN_BUFFER_INFO, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE,
};

use crate::console::Size;

/// Current size of the console window (not the scrollback buffer).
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
#[repr(C)]
struct AllocConsoleOptions {
    mode: i32,
    use_show_window: i32,
    show_window: u16,
}

/// `ALLOC_CONSOLE_MODE_DEFAULT`: a new console unless the parent asked for
/// none with `DETACHED_PROCESS`.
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

/// Stops the processes this one starts from inheriting its standard handles.
///
/// A caller that captures a command's output waits until every holder of that
/// pipe lets go of it. The server outlives the command that started it, so a
/// server that inherited the pipe would keep the caller waiting for as long
/// as it ran.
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
