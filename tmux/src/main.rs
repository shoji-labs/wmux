//! `tmux.exe`: wmux under tmux's name.
//!
//! What calls `tmux` (a script, an editor's plugin, a hand used to it) finds
//! this beside `wmux.exe`. It starts that `wmux.exe` with the same
//! arguments, in the same console with the same handles, and exits with its
//! exit code, so the call behaves as `wmux` would. A copy of `wmux.exe`
//! would do the same at many times the size.

use std::process::Command;

fn main() {
    let wmux = match std::env::current_exe() {
        Ok(exe) => exe.with_file_name("wmux.exe"),
        Err(error) => fail(&format!("cannot locate tmux.exe: {error}")),
    };
    wait_through_ctrl_c();
    match Command::new(&wmux)
        .args(std::env::args_os().skip(1))
        .status()
    {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => fail(&format!("cannot start {}: {error}", wmux.display())),
    }
}

/// Ctrl-C and Ctrl-Break reach every process in the console. wmux decides
/// what they mean; this process only waits for it. A handler, not
/// `SetConsoleCtrlHandler(None, TRUE)`: wmux would inherit that and ignore
/// Ctrl-C itself.
#[cfg(windows)]
fn wait_through_ctrl_c() {
    use windows_sys::Win32::Foundation::BOOL;
    use windows_sys::Win32::System::Console::{
        SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT,
    };

    unsafe extern "system" fn handled(event: u32) -> BOOL {
        BOOL::from(event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT)
    }

    // SAFETY: `handled` lives as long as the process and touches no state.
    unsafe {
        SetConsoleCtrlHandler(Some(handled), 1);
    }
}

#[cfg(not(windows))]
fn wait_through_ctrl_c() {}

fn fail(message: &str) -> ! {
    eprintln!("tmux: {message}");
    std::process::exit(1)
}
