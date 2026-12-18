//! Starting wmux's own background processes: the server, and the processes
//! that still hold one session each. How a process is started is the
//! system's (`crate::platform::process`).

use anyhow::{bail, Context, Result};

use crate::platform::process;
use crate::{console, session};

/// How long `wmux new` waits for the server to publish its pipe.
pub const SERVER_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Where to look when the server does not start, for an error to say.
pub fn log_hint() -> String {
    match process::log_directory() {
        Some(dir) => format!("set WMUX_LOG=1 and check {}", dir.join(LOG_FILE).display()),
        None => "set WMUX_LOG=1 for a log".to_string(),
    }
}

/// The server's log, in [`process::log_directory`].
pub const LOG_FILE: &str = "wmux.log";

/// Starts the server from `program` (the wmux executable) unless it is
/// running, and waits for it to listen.
pub fn ensure_server(server: &session::Server, program: &std::path::Path) -> Result<()> {
    if server.running()? {
        return Ok(());
    }
    // Two commands can both find no server; the second one's server finds
    // the pipe taken and exits, and both commands use the first.
    // The server serves the socket this command uses, which a command run
    // in process names in its context rather than in the environment.
    let mut arguments: Vec<String> = match server.socket() {
        Some(socket) => vec!["-L".to_string(), socket.to_string()],
        None => Vec::new(),
    };
    arguments.push("server".to_string());
    spawn(program, &arguments)?;
    let deadline = std::time::Instant::now() + SERVER_START_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if server.running()? {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    bail!(
        "the wmux server did not start within {} seconds ({})",
        SERVER_START_TIMEOUT.as_secs(),
        log_hint()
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

/// Launches `wmux` with these arguments as a background process that
/// outlives the terminal that started it.
pub fn spawn_detached(arguments: &[String]) -> Result<()> {
    let exe = std::env::current_exe().context("could not locate the wmux executable")?;
    spawn(&exe, arguments)
}

/// Launches `program`, which must be wmux, as `spawn_detached` does.
fn spawn(exe: &std::path::Path, arguments: &[String]) -> Result<()> {
    // The program started is the one running. A test binary that came here
    // would start itself with these arguments, and that copy another.
    if !is_wmux(exe) {
        bail!(
            "{} is not wmux, so it cannot be started as wmux's server",
            exe.display()
        );
    }
    console::keep_std_handles_from_children();
    process::spawn_detached(exe, arguments)
}

/// Picks the shell to run when the user does not name one: `WMUX_SHELL`,
/// then the system's (`platform::process::default_shell`).
pub fn default_shell() -> String {
    std::env::var("WMUX_SHELL")
        .ok()
        .filter(|shell| !shell.trim().is_empty())
        .unwrap_or_else(process::default_shell)
}

/// A shell command line, as tmux's run-shell and if-shell run it: by the
/// default shell (`default_shell`), the way that shell takes one: `-Command`
/// for PowerShell, `-c` for sh, bash or zsh, and whatever else the system
/// knows of (`platform::process::pass_command`: cmd's `/c`).
pub fn shell_command(command: &str) -> std::process::Command {
    let shell = default_shell();
    // A path with spaces in it is one program; anything else may carry arguments.
    let mut shell = match std::path::Path::new(&shell).is_file() {
        true => vec![shell],
        false => crate::tmux::split_command(&shell),
    };
    if shell.is_empty() {
        shell.push(process::default_shell());
    }
    let (program, arguments) = shell.split_first().expect("a shell was named");
    let mut started = std::process::Command::new(program);
    started.args(arguments);
    let stem = std::path::Path::new(program)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match stem.as_str() {
        "pwsh" | "powershell" => {
            started.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        }
        other if process::pass_command(&mut started, other, command) => {}
        _ => {
            started.args(["-c", command]);
        }
    }
    started
}
