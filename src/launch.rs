//! Starting wmux's own background processes: the server, and the processes
//! that still hold one session each.

use anyhow::{bail, Context, Result};

use crate::{console, session};

/// Creation flags for the detached server process.
///
/// `DETACHED_PROCESS` is the whole trick: the server gets no console at all,
/// so when the terminal window that launched it is closed, the `CTRL_CLOSE_EVENT`
/// conhost sends to that console never reaches the server.
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// Escapes a job object that would otherwise kill the server when the parent
/// terminal exits. Not every job permits breakaway, so this is best-effort.
#[cfg(windows)]
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// How long `wmux new` waits for the server to publish its pipe.
pub const SERVER_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Starts the server unless it is running, and waits for it to listen.
pub fn ensure_server() -> Result<()> {
    if session::server_running()? {
        return Ok(());
    }
    // Two commands can both find no server; the second one's server finds
    // the pipe taken and exits, and both commands use the first.
    spawn_detached(&["server".to_string()])?;
    let deadline = std::time::Instant::now() + SERVER_START_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if session::server_running()? {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    bail!(
        "the wmux server did not start within {} seconds \
         (set WMUX_LOG=1 and check %LOCALAPPDATA%\\wmux\\wmux.log)",
        SERVER_START_TIMEOUT.as_secs()
    )
}

/// The names wmux's executable ships under: its own, and tmux's, for the
/// programs and the hands that call tmux.
const EXECUTABLE_NAMES: [&str; 2] = ["wmux", "tmux"];

/// Whether the program at `path` is wmux, under either of its names.
pub fn is_wmux(path: &std::path::Path) -> bool {
    path.file_stem().is_some_and(|stem| {
        EXECUTABLE_NAMES
            .iter()
            .any(|name| stem.eq_ignore_ascii_case(name))
    })
}

/// Launches `wmux` with these arguments as a console-less background process.
pub fn spawn_detached(arguments: &[String]) -> Result<()> {
    let exe = std::env::current_exe().context("could not locate the wmux executable")?;
    // The program started is the one running. A test binary that came here
    // would start itself with these arguments, and that copy another.
    if !is_wmux(&exe) {
        bail!(
            "{} is not wmux, so it cannot be started as wmux's server",
            exe.display()
        );
    }
    console::keep_std_handles_from_children();
    spawn_detached_process(&exe, arguments)
}

/// Starts `exe` in a session of its own (`setsid`), as tmux starts its
/// server: no controlling terminal, so closing the terminal that ran
/// `wmux new` sends it no `SIGHUP`, and not in the shell's process group, so
/// the shell's job control never stops or kills it.
#[cfg(unix)]
fn spawn_detached_process(exe: &std::path::Path, arguments: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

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

#[cfg(windows)]
fn spawn_detached_process(exe: &std::path::Path, arguments: &[String]) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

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

/// The value of a variable naming a shell, when it names one.
fn shell_variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.trim().is_empty())
}

/// Picks the shell to run when the user does not name one: `WMUX_SHELL`,
/// then PowerShell. Not tmux's `SHELL`: on Windows Git Bash and Claude Code
/// set it to bash, and wmux's sessions (`run` among them) are PowerShell's.
#[cfg(windows)]
pub fn default_shell() -> String {
    if let Some(shell) = shell_variable("WMUX_SHELL") {
        return shell;
    }
    // Prefer PowerShell 7 when it is installed, fall back to Windows PowerShell.
    if which("pwsh.exe") {
        "pwsh.exe".to_string()
    } else {
        "powershell.exe".to_string()
    }
}

/// Picks the shell to run when the user does not name one, as tmux does
/// there: `WMUX_SHELL`, then the login shell `SHELL` names, then `/bin/sh`.
#[cfg(unix)]
pub fn default_shell() -> String {
    shell_variable("WMUX_SHELL")
        .or_else(|| shell_variable("SHELL"))
        .unwrap_or_else(|| "/bin/sh".to_string())
}

/// A shell command line, as tmux's run-shell and if-shell run it: by the
/// default shell (`default_shell`), the way that shell takes one: `-Command`
/// for PowerShell, `/c` for cmd, `-c` for any other (sh, bash).
pub fn shell_command(command: &str) -> std::process::Command {
    let shell = default_shell();
    // A path with spaces in it is one program; anything else may carry arguments.
    let shell = match std::path::Path::new(&shell).is_file() {
        true => vec![shell],
        false => crate::tmux::split_command(&shell),
    };
    let (program, arguments) = shell
        .split_first()
        .map_or(("pwsh.exe", &[][..]), |(p, a)| (p.as_str(), a));
    let mut process = std::process::Command::new(program);
    process.args(arguments);
    let stem = std::path::Path::new(program)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match stem.as_str() {
        "pwsh" | "powershell" => {
            process.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        }
        #[cfg(windows)]
        "cmd" => {
            use std::os::windows::process::CommandExt;
            // cmd reads its own command line, not argv: given as it is.
            process.args(["/d", "/c"]).raw_arg(command);
        }
        _ => {
            process.args(["-c", command]);
        }
    }
    process
}

/// Cheap PATH lookup; avoids pulling in a crate for one call.
#[cfg(windows)]
fn which(exe: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(exe).is_file())
}
