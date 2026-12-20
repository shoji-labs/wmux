//! Starting processes on macOS and Linux: the detached server, and the
//! shells commands run in.

use anyhow::{Context, Result};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

/// Starts `exe` in a session of its own (`setsid`), as tmux starts its
/// server: no controlling terminal, so closing the terminal that ran
/// `wmux new` sends it no `SIGHUP`, and not in the shell's process group, so
/// the shell's job control never stops or kills it.
pub fn spawn_detached(exe: &std::path::Path, arguments: &[String]) -> Result<()> {
    let mut command = Command::new(exe);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe, which is all a pre_exec hook may
    // call between fork and exec.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let mut child = command
        .spawn()
        .context("failed to start the wmux session server")?;
    // The server never exits while this process waits on it; reap it from a
    // thread so it does not stay a zombie should this process outlive it.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// The shell when the user names none (`WMUX_SHELL` is looked at first, by
/// the caller), as tmux picks one: the login shell `SHELL` names, else
/// `/bin/sh`.
pub fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.trim().is_empty())
        .unwrap_or_else(|| "/bin/sh".to_string())
}

/// Every shell here takes a command as `-c` does, or as PowerShell's
/// `-Command`: none needs it passed another way.
pub fn pass_command(_process: &mut Command, _shell: &str, _command: &str) -> bool {
    false
}

/// Nothing to do: a process has no window of its own to hide.
pub fn without_window(_process: &mut Command) {}

/// Where the server's log goes: `~/Library/Logs/wmux` on macOS, as its
/// programs' logs are; `$XDG_STATE_HOME/wmux` elsewhere, or
/// `~/.local/state/wmux`.
pub fn log_directory() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    if cfg!(target_os = "macos") {
        return home.map(|home| home.join("Library/Logs/wmux"));
    }
    std::env::var_os("XDG_STATE_HOME")
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| home.map(|home| home.join(".local/state")))
        .map(|state| state.join("wmux"))
}

/// A program and the processes it starts, which end together when
/// [`Tree::kill`] is called: a process group of its own.
pub struct Tree {
    group: libc::pid_t,
}

impl Tree {
    /// Starts `command` as the leader of a new process group, which what it
    /// starts joins.
    pub fn spawn(command: &mut Command) -> std::io::Result<(std::process::Child, Tree)> {
        let child = command.process_group(0).spawn()?;
        let group = child.id() as libc::pid_t;
        Ok((child, Tree { group }))
    }

    /// Ends every process in the group.
    pub fn kill(&self, child: &mut std::process::Child) {
        // SAFETY: signals a process group this process created.
        unsafe { libc::kill(-self.group, libc::SIGKILL) };
        let _ = child.kill();
    }
}

/// Kills the program `pid` outright unless it has exited within `grace`:
/// for one that a hangup did not end, such as a shell still starting.
/// `exited` is set once the program is reaped, so its id is never reused by
/// then.
pub fn kill_unless_exited(
    pid: u32,
    exited: std::sync::Arc<std::sync::atomic::AtomicBool>,
    grace: std::time::Duration,
) {
    std::thread::spawn(move || {
        std::thread::sleep(grace);
        if !exited.load(std::sync::atomic::Ordering::SeqCst) {
            crate::server::log(&format!("program {pid} outlived its hangup; killing it"));
            // SAFETY: signals a process this server started and has not reaped.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
    });
}
