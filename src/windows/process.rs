//! Starting processes on Windows: the detached server, and the shells
//! commands run in.

use anyhow::{Context, Result};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

/// Creation flags for the detached server process.
///
/// `DETACHED_PROCESS` is the whole trick: the server gets no console at all,
/// so when the terminal window that launched it is closed, the `CTRL_CLOSE_EVENT`
/// conhost sends to that console never reaches the server.
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// Escapes a job object that would otherwise kill the server when the parent
/// terminal exits. Not every job permits breakaway, so this is best-effort.
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
/// A console program started with no console window of its own.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Starts `exe` with no console, so closing the window that started it
/// does not end it.
pub fn spawn_detached(exe: &std::path::Path, arguments: &[String]) -> Result<()> {
    let build = |flags: u32| {
        let mut c = Command::new(exe);
        c.args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
        c
    };

    let preferred = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB;
    match build(preferred).spawn() {
        Ok(_) => Ok(()),
        // A job object that forbids breakaway rejects the flag outright. Fall
        // back to a plain detached spawn: the session still survives its
        // window closing, but if the launching process really was in a
        // kill-on-close job the session dies with that job. Say so rather than
        // silently downgrading, because this is exactly the case that matters
        // when launching over SSH.
        Err(_) => {
            build(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                .spawn()
                .context("failed to start the wmux session server")?;
            eprintln!(
                "wmux: warning: could not break away from the parent job object; \
                 this session may not survive its parent process exiting"
            );
            Ok(())
        }
    }
}

/// The shell when the user names none (`WMUX_SHELL` is looked at first, by
/// the caller): PowerShell 7 when it is installed, else Windows PowerShell.
/// Not tmux's `SHELL`: on Windows Git Bash and Claude Code set it to bash.
pub fn default_shell() -> String {
    match which("pwsh.exe") {
        true => "pwsh.exe".to_string(),
        false => "powershell.exe".to_string(),
    }
}

/// Gives `command` to a shell that does not take it as `-c` does, and says
/// whether it did: cmd reads its own command line, not argv, so the command
/// is passed as it is.
pub fn pass_command(process: &mut Command, shell: &str, command: &str) -> bool {
    if shell != "cmd" {
        return false;
    }
    process.args(["/d", "/c"]).raw_arg(command);
    true
}

/// A command a key binding runs shows no console window.
pub fn without_window(process: &mut Command) {
    process.creation_flags(CREATE_NO_WINDOW);
}

/// Where the server's log goes: `%LOCALAPPDATA%\wmux`.
pub fn log_directory() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|dir| std::path::Path::new(&dir).join("wmux"))
}

/// Cheap PATH lookup; avoids pulling in a crate for one call.
fn which(exe: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(exe).is_file())
}
