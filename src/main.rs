//! wmux — terminal session persistence for Windows.
//!
//! Detach a console session, close the window, reattach later. wmux
//! deliberately does *not* implement panes, splits, or a status bar: Windows
//! Terminal already does those well. The one thing Windows lacks is a session
//! that outlives its window, and that is all this tool provides.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use wmux::{
    client, console, default_host, protocol, run, server, session, target, terminal_host, tmux,
};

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

/// Default screen for `wmux new -d`. A legacy console that cannot be this
/// large (the limit depends on the monitor and console font) is clamped to
/// the largest size Windows allows.
const DETACHED_SIZE: console::Size = console::Size {
    cols: 200,
    rows: 60,
};

/// How long `wmux new` waits for the server to publish its pipe.
const SERVER_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Parser)]
#[command(
    name = "wmux",
    version,
    about = "Terminal session persistence for Windows",
    long_about = "Detach a console session, close the window, reattach later.\n\n\
                  Inside a session, press the tmux prefix Ctrl-B then d to detach.\n\
                  Press Ctrl-B twice to send a literal Ctrl-B.\n\
                  Set WMUX_PREFIX (for example ^A) to rebind the prefix.\n\n\
                  tmux's names for these commands work too (new-session, send-keys,\n\
                  capture-pane, new-window, ...), so a program written for tmux can\n\
                  call wmux through an alias."
)]
struct Cli {
    /// Use the server of this name instead of the default one, as tmux's -L
    /// does. Sessions of one server are invisible to another. WMUX_SOCKET
    /// sets it for every command.
    #[arg(short = 'L', global = true, value_name = "SOCKET")]
    socket: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a session and attach to it.
    #[command(alias = "new-session")]
    New {
        /// Session name. Defaults to the next free wmux-N.
        #[arg(short = 's', long = "session")]
        name: Option<String>,

        /// Create the session but do not attach.
        #[arg(short = 'd', long = "detached")]
        detached: bool,

        /// Width in columns. Defaults to the current terminal, or 200 with -d.
        #[arg(short = 'x', long = "cols")]
        cols: Option<u16>,

        /// Height in rows. Defaults to the current terminal, or 60 with -d.
        #[arg(short = 'y', long = "rows")]
        rows: Option<u16>,

        /// Host the program in a real, hidden console instead of a ConPTY.
        ///
        /// For programs written against the classic console API that fail or
        /// draw nothing under a pseudoconsole, typically because they need a
        /// real console window. Drive them with `key`, `send` and `capture`;
        /// interactive attach is not supported yet.
        #[arg(long)]
        legacy: bool,

        /// Rows of scrollback above the window in a --legacy console.
        /// ConPTY sessions always keep 10000 lines.
        #[arg(long, default_value_t = 0, requires = "legacy")]
        history: u16,

        /// Directory the program starts in. Defaults to the current one.
        #[arg(short = 'c', long = "start-directory")]
        start_directory: Option<std::path::PathBuf>,

        /// tmux's window name. Accepted and ignored: a session is one window.
        #[arg(short = 'n', hide = true)]
        _window_name: Option<String>,

        /// Program to run. Defaults to $WMUX_SHELL, else pwsh.exe. One
        /// argument holding a whole command line, as tmux takes it, is split.
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// Create a session and open it in a new view of the current terminal.
    ///
    /// tmux's new-window. wmux draws no windows of its own, so the session
    /// opens in a new tab of the Windows Terminal showing the current
    /// session, or else in a new console window.
    #[command(name = "new-window")]
    NewWindow {
        /// Name for the new session. Defaults to the next free wmux-N.
        #[arg(short = 'n', long = "name")]
        name: Option<String>,

        /// Create the session without opening it.
        #[arg(short = 'd', long = "detached")]
        detached: bool,

        /// Directory the program starts in. Defaults to the current one.
        #[arg(short = 'c', long = "start-directory")]
        start_directory: Option<std::path::PathBuf>,

        /// The session whose terminal to open in. Defaults to the session
        /// this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Program to run. Defaults to $WMUX_SHELL, else pwsh.exe.
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// List running sessions.
    #[command(aliases = ["list", "list-sessions"])]
    Ls {
        /// What to print for each session, in tmux's format language
        /// (#{session_name}: #{session_attached} attached).
        #[arg(short = 'F')]
        format: Option<String>,
    },

    /// List a session's windows, the way tmux's list-windows does.
    ///
    /// A session has one window.
    #[command(name = "list-windows", alias = "lsw")]
    ListWindows {
        /// Session. Defaults to the session this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Every session's windows.
        #[arg(short = 'a')]
        all: bool,

        /// What to print for each window, in tmux's format language.
        #[arg(short = 'F')]
        format: Option<String>,
    },

    /// List a window's panes, the way tmux's list-panes does.
    ///
    /// A window has one pane.
    #[command(name = "list-panes", alias = "lsp")]
    ListPanes {
        /// Window. Defaults to the session this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Every session's panes.
        #[arg(short = 'a')]
        all: bool,

        /// Every pane of the session, not only the window's.
        #[arg(short = 's')]
        session: bool,

        /// What to print for each pane, in tmux's format language.
        #[arg(short = 'F')]
        format: Option<String>,
    },

    /// Succeed when the session is running. Prints nothing.
    #[command(name = "has-session")]
    HasSession {
        /// Session: its name, =name for exactly that name, the start of a
        /// name, or a pattern.
        #[arg(short = 't', long = "target")]
        target: String,
    },

    /// Attach to an existing session.
    #[command(aliases = ["a", "attach-session"])]
    Attach {
        /// Session name. Defaults to the only running session, if there is one.
        name: Option<String>,

        /// Session name, the way tmux gives it.
        #[arg(short = 't', long = "target", conflicts_with = "name")]
        target: Option<String>,
    },

    /// Send input to a session without attaching to it.
    ///
    /// Useful from scripts and other programs that have no console of their
    /// own. Returns once the session has consumed the input.
    Send {
        /// Session name.
        #[arg(short = 't', long = "session")]
        name: String,

        /// Do not append Enter to the input.
        #[arg(long)]
        no_enter: bool,

        /// Text to type into the session.
        #[arg(trailing_var_arg = true, required = true)]
        keys: Vec<String>,
    },

    /// Type text and press keys in a session, the way tmux's send-keys does.
    ///
    /// An argument that names a key (Enter, C-c, Up, F5) is pressed; anything
    /// else is typed. Nothing is added: end with Enter to submit a line.
    #[command(name = "send-keys")]
    SendKeys {
        /// Session name. Defaults to the session this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Type every argument as text, key names included.
        #[arg(short = 'l')]
        literal: bool,

        /// Text and key names, in order.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        keys: Vec<String>,
    },

    /// Print a session's screen, the way tmux's capture-pane -p does.
    #[command(name = "capture-pane")]
    CapturePane {
        /// Session name. Defaults to the session this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Print to stdout. wmux always does; accepted for tmux's sake.
        #[arg(short = 'p')]
        _print: bool,

        /// Keep colours, as escape sequences.
        #[arg(short = 'e')]
        escapes: bool,

        /// Accepted for tmux's sake: wmux never wraps a captured line.
        #[arg(short = 'J', hide = true)]
        _join: bool,

        /// First line to print: a negative number reaches that many rows
        /// into the scrollback, and - is the start of it.
        #[arg(short = 'S', allow_hyphen_values = true)]
        start: Option<String>,
    },

    /// Print a message in tmux's format language: #{session_name},
    /// #{pane_id}, #{?pane_dead,dead,alive} and the rest.
    #[command(name = "display-message", alias = "display")]
    DisplayMessage {
        /// Session name. Defaults to the session this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Print to stdout. wmux always does; accepted for tmux's sake.
        #[arg(short = 'p')]
        _print: bool,

        /// The message. Defaults to the session's name.
        message: Option<String>,
    },

    /// Press named keys in a session: F1, Alt-F10, C-x, Down, PgUp, Enter, ...
    ///
    /// Modifiers are Ctrl-/C-, Alt-/M- and Shift-/S-. A single character is
    /// pressed literally. Returns once the session has consumed the keys.
    Key {
        /// Session name.
        #[arg(short = 't', long = "session")]
        name: String,

        /// Keys to press, in order.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        keys: Vec<String>,
    },

    /// Resize a session without attaching.
    Resize {
        /// Session name.
        #[arg(short = 't', long = "session")]
        name: String,

        /// Width in columns.
        #[arg(short = 'x', long = "cols")]
        cols: u16,

        /// Height in rows.
        #[arg(short = 'y', long = "rows")]
        rows: u16,
    },

    /// Run a command in a PowerShell session and print its serialised result.
    ///
    /// Unlike `capture`, the result does not travel over the terminal: the
    /// session writes it to a temporary file, so it is neither wrapped to the
    /// terminal width nor limited to what fits on screen.
    Run {
        /// Session name.
        #[arg(short = 't', long = "session")]
        name: String,

        /// Serialisation format: clixml, json, or text.
        #[arg(long, default_value = "clixml")]
        format: run::Format,

        /// Serialisation depth for clixml and json.
        ///
        /// Defaults to 2, matching Export-Clixml. Raising this on rich objects
        /// such as files or processes can produce gigabytes, because their
        /// graphs are recursive; prefer Select-Object to pick properties.
        #[arg(long, default_value_t = run::DEFAULT_DEPTH)]
        depth: u32,

        /// Seconds to wait for the command to finish.
        #[arg(long, default_value_t = 120)]
        timeout: u64,

        /// The PowerShell command to run.
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,
    },

    /// Print a session's visible screen as plain text.
    Capture {
        /// Session name.
        #[arg(short = 't', long = "session")]
        name: String,

        /// Poll until this text appears on screen.
        #[arg(long)]
        wait_for: Option<String>,

        /// Seconds to wait when --wait-for is given.
        #[arg(long, default_value_t = 15)]
        timeout: u64,

        /// Output format. `json` adds a console attribute per cell (two hex
        /// digits, background then foreground, e.g. 1E is yellow on blue)
        /// and the cursor position. `ansi` redraws the screen in colour:
        /// pipe it to Write-Host or save it and `Get-Content -Raw` it later.
        #[arg(long, default_value = "text")]
        format: CaptureFormat,

        /// Include up to this many rows of scrollback above the screen.
        #[arg(short = 'S', long, default_value_t = 0)]
        scrollback: u32,
    },

    /// Terminate a session and its child process.
    #[command(alias = "kill-session")]
    Kill {
        /// Session name.
        #[arg(required_unless_present = "target")]
        name: Option<String>,

        /// Session name, the way tmux gives it.
        #[arg(short = 't', long = "target", conflicts_with = "name")]
        target: Option<String>,
    },

    /// Detach the terminal viewing a session, leaving the session running.
    ///
    /// With no arguments this detaches the session you are currently inside,
    /// so `wmux detach` typed at a session's own prompt does the same thing as
    /// the prefix key. Naming a session detaches it from another terminal,
    /// which is the way out when the prefix key is not usable.
    #[command(alias = "detach-client")]
    Detach {
        /// Session name. Defaults to the session this command runs inside.
        name: Option<String>,

        /// Session name, the way tmux gives it.
        #[arg(short = 's', long = "session", conflicts_with = "name")]
        session: Option<String>,
    },

    /// Diagnostic: show the raw bytes the console delivers for each keypress.
    ///
    /// Use this when a key binding is not being recognised. It reads the
    /// console exactly the way `wmux attach` does, so whatever it prints is
    /// what the detach detector sees.
    Keys,

    /// Make wmux the default terminal, so console programs started without a
    /// window (Start menu, Explorer, Win+R, shortcuts) run in wmux sessions.
    ///
    /// Each program gets a session named after it, such as cmd-4120. One
    /// that exits with a non-zero code stays in `wmux ls` until you attach to
    /// it or kill it, so its output is never lost.
    #[command(name = "default-host")]
    DefaultHost {
        #[command(subcommand)]
        action: DefaultHostAction,
    },

    /// End every session, and the server that holds them.
    #[command(name = "kill-server")]
    KillServer,

    /// Internal: run the server in this process. With --name it holds that
    /// one session and ends with it.
    #[command(hide = true)]
    Server {
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value_t = 80)]
        cols: u16,
        #[arg(long, default_value_t = 24)]
        rows: u16,
        #[arg(long)]
        legacy: bool,
        #[arg(long, default_value_t = 0)]
        history: u16,
        /// Keep the session after its program exits with a non-zero code.
        #[arg(long)]
        keep_failed: bool,
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// Internal: the COM server Windows starts for a default-terminal handoff.
    #[command(hide = true)]
    ComServer {
        /// COM appends -Embedding.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _ignored: Vec<String>,
    },

    /// Internal: the trampoline inside a legacy session's hidden console.
    #[command(hide = true)]
    ConsoleHost {
        #[arg(long)]
        cols: u16,
        #[arg(long)]
        rows: u16,
        #[arg(long, default_value_t = 0)]
        history: u16,
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,
    },
}

#[derive(Subcommand)]
enum DefaultHostAction {
    /// Register wmux as the default terminal. Needs Windows Terminal or
    /// Windows Terminal Preview installed, for its OpenConsole.
    Enable {
        /// Also show each program through the terminal that was the default
        /// before: Windows Terminal Preview, Windows Terminal, or a console
        /// window. The session is kept either way.
        #[arg(long)]
        visible: bool,
    },
    /// Restore the default terminal that was set before.
    Disable,
    /// Show whether wmux is the default terminal.
    Status,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum CaptureFormat {
    Text,
    Json,
    Ansi,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("wmux: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // Before parsing, so even a usage error has a console to be printed on.
    // The session servers are the exception: they must stay console-less, and
    // `com-server` getting a console while wmux is the default terminal would
    // hand that console to itself and deadlock.
    let console_less = std::env::args()
        .nth(1)
        .is_some_and(|c| c == "server" || c == "com-server");
    if !console_less {
        wmux::console::ensure_console();
    }
    let cli = Cli::parse();
    use_socket(cli.socket)?;
    match cli.command {
        Command::New {
            name,
            detached,
            cols,
            rows,
            legacy,
            history,
            start_directory,
            _window_name,
            command,
        } => {
            let mode = if legacy {
                server::Mode::Legacy { history }
            } else {
                server::Mode::Pty
            };
            enter_start_directory(start_directory)?;
            let name = create_session(name, detached, cols, rows, mode, command)?;
            if detached {
                println!("{name}");
                return Ok(());
            }
            finish_attach(&name, client::attach(&name)?)
        }
        Command::NewWindow {
            name,
            detached,
            start_directory,
            target,
            command,
        } => cmd_new_window(name, detached, start_directory, target, command),
        Command::HasSession { target } => cmd_has_session(&target),
        Command::SendKeys {
            target,
            literal,
            keys,
        } => client::send_key_events(
            &target_session(target)?,
            &tmux::keys_from_arguments(&keys, literal),
        ),
        Command::CapturePane {
            target,
            escapes,
            start,
            ..
        } => {
            let scrollback = match start {
                Some(line) => tmux::scrollback_rows(&line).map_err(anyhow::Error::msg)?,
                None => 0,
            };
            let format = if escapes {
                CaptureFormat::Ansi
            } else {
                CaptureFormat::Text
            };
            cmd_capture(&target_session(target)?, None, 0, format, scrollback)
        }
        Command::DisplayMessage {
            target, message, ..
        } => {
            let session_name = target_session(target)?;
            let format = message.unwrap_or_else(|| "#S".to_string());
            print_formatted(&[session_name], &format)
        }
        Command::Key { name, keys } => cmd_key(&name, &keys),
        Command::Resize { name, cols, rows } => cmd_resize(&name, cols, rows),
        Command::Ls { format: None } => cmd_ls(),
        Command::Ls {
            format: Some(format),
        } => print_formatted(&session::list_sessions()?, &format),
        Command::ListWindows {
            target,
            all,
            format,
        } => {
            let default = if all {
                format!("#{{session_name}}:{}", tmux::LIST_WINDOWS_FORMAT)
            } else {
                tmux::LIST_WINDOWS_FORMAT.to_string()
            };
            print_formatted(&listed_sessions(target, all)?, &format.unwrap_or(default))
        }
        Command::ListPanes {
            target,
            all,
            session,
            format,
        } => {
            let default = if all {
                format!(
                    "#{{session_name}}:#{{window_index}}.{}",
                    tmux::LIST_PANES_FORMAT
                )
            } else if session {
                format!("#{{window_index}}.{}", tmux::LIST_PANES_FORMAT)
            } else {
                tmux::LIST_PANES_FORMAT.to_string()
            };
            print_formatted(&listed_sessions(target, all)?, &format.unwrap_or(default))
        }
        Command::Attach { name, target } => {
            let named = match target {
                Some(target) => Some(resolve_target(&target, target::Kind::Session)?),
                None => name,
            };
            cmd_attach(named)
        }
        Command::Send {
            name,
            no_enter,
            keys,
        } => cmd_send(&name, &keys, no_enter),
        Command::Run {
            name,
            format,
            depth,
            timeout,
            command,
        } => cmd_run(&name, &command, format, depth, timeout),
        Command::Capture {
            name,
            wait_for,
            timeout,
            format,
            scrollback,
        } => cmd_capture(&name, wait_for.as_deref(), timeout, format, scrollback),
        Command::Kill { name, target } => cmd_kill(&target_session(name.or(target))?),
        Command::Detach { name, session } => cmd_detach(name.or(session)),
        Command::Keys => cmd_keys(),
        Command::KillServer => cmd_kill_server(),
        Command::DefaultHost { action } => match action {
            DefaultHostAction::Enable { visible } => default_host::enable(visible),
            DefaultHostAction::Disable => default_host::disable(),
            DefaultHostAction::Status => default_host::status(),
        },
        Command::Server {
            name,
            cols,
            rows,
            legacy,
            history,
            keep_failed,
            command,
        } => {
            let Some(name) = name else {
                return server::run_hub();
            };
            let mode = if legacy {
                server::Mode::Legacy { history }
            } else {
                server::Mode::Pty
            };
            server::run(
                &name,
                &command,
                cols,
                rows,
                mode,
                server::ExitPolicy { keep_failed },
            )
        }
        Command::ComServer { .. } => wmux::handoff::com_server_main(),
        Command::ConsoleHost {
            cols,
            rows,
            history,
            command,
        } => {
            let code = wmux::legacy::host_main(cols, rows, history, &command)?;
            std::process::exit(code)
        }
    }
}

/// Starts a session's server and returns the session's name once it answers.
fn create_session(
    name: Option<String>,
    detached: bool,
    cols: Option<u16>,
    rows: Option<u16>,
    mode: server::Mode,
    command: Vec<String>,
) -> Result<String> {
    let name = match name {
        Some(n) => {
            session::validate_name(&n)?;
            n
        }
        None => session::next_free_name()?,
    };

    if session::session_exists(&name).unwrap_or(false) {
        bail!("a session named {name:?} is already running; use `wmux attach {name}`");
    }

    let command = match command.as_slice() {
        [] => vec![default_shell()],
        // tmux takes the whole command line as one argument.
        [line] if line.contains(char::is_whitespace) && !std::path::Path::new(line).is_file() => {
            tmux::split_command(line)
        }
        _ => command,
    };

    // An attached session takes the size of the terminal it opens in. A
    // detached one has no terminal worth copying (often there is none at all,
    // and the console fallback is a cramped 80x24), so it gets a large screen
    // that full-screen programs and `capture` can make use of. Attaching later
    // resizes it to the attaching terminal either way.
    let size = if detached {
        DETACHED_SIZE
    } else {
        console::console_size()
    };
    let cols = cols.unwrap_or(size.cols).max(1);
    let rows = rows.unwrap_or(size.rows).max(1);
    match mode {
        server::Mode::Pty => start_in_server(protocol::NewSession {
            name: name.clone(),
            cols,
            rows,
            keep_failed: false,
            // The server has a directory of its own; the program starts in
            // this command's.
            directory: std::env::current_dir()
                .map(|directory| directory.to_string_lossy().into_owned())
                .unwrap_or_default(),
            command,
        })?,
        server::Mode::Legacy { history } => {
            spawn_legacy_server(&name, &command, cols, rows, history)?
        }
    }
    wait_for_session(&name)?;
    Ok(name)
}

/// Points this command, and every process it starts, at the server `-L`
/// names. A name that could not be part of a pipe's is refused here, so it
/// is never silently the default server instead.
fn use_socket(named: Option<String>) -> Result<()> {
    let socket = match named {
        Some(socket) => socket,
        None => match std::env::var(session::SOCKET_ENV) {
            Ok(socket) if !socket.trim().is_empty() => socket.trim().to_string(),
            _ => return Ok(()),
        },
    };
    session::validate_name(&socket).context("the server name given by -L or WMUX_SOCKET")?;
    std::env::set_var(session::SOCKET_ENV, &socket);
    Ok(())
}

fn cmd_kill_server() -> Result<()> {
    if session::server_running()? {
        client::kill_server()?;
    }
    // Sessions that live in processes of their own.
    for name in session::list_sessions()? {
        let _ = client::kill(&name);
    }
    Ok(())
}

/// The server, and through it the session's program, starts in the directory
/// this process is in.
fn enter_start_directory(directory: Option<std::path::PathBuf>) -> Result<()> {
    let Some(directory) = directory else {
        return Ok(());
    };
    std::env::set_current_dir(&directory)
        .with_context(|| format!("cannot start in {}", directory.display()))
}

/// The session a command acts on: the one named, else the one it runs inside,
/// else the only one running.
fn target_session(target: Option<String>) -> Result<String> {
    if let Some(target) = target {
        return resolve_target(&target, target::Kind::Pane);
    }
    if let Ok(name) = std::env::var(session::SESSION_ENV) {
        if !name.trim().is_empty() {
            return Ok(name.trim().to_string());
        }
    }
    let mut names = session::list_sessions()?;
    match names.len() {
        0 => bail!("no sessions are running; start one with `wmux new`"),
        1 => Ok(names.remove(0)),
        n => bail!(
            "{n} sessions are running; name one with -t: {}",
            names.join(", ")
        ),
    }
}

/// The running sessions, as a tmux target is resolved against them.
struct RunningSessions;

impl target::Sessions for RunningSessions {
    fn names(&self) -> Vec<String> {
        session::list_sessions().unwrap_or_default()
    }

    fn current(&self) -> Option<String> {
        let name = std::env::var(session::SESSION_ENV).ok()?;
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_string())
    }

    fn window_name(&self, session: &str) -> Option<String> {
        match client::query_info(session) {
            Ok(protocol::ServerMsg::InfoReply { command, .. }) => Some(tmux::window_name(&command)),
            _ => None,
        }
    }

    fn ids(&self, session: &str) -> Option<protocol::Ids> {
        match client::query_info(session) {
            Ok(protocol::ServerMsg::InfoReply { ids, .. }) => Some(ids),
            _ => None,
        }
    }
}

/// The session a tmux target names.
fn resolve_target(target: &str, kind: target::Kind) -> Result<String> {
    target::resolve(target, kind, &RunningSessions).map_err(anyhow::Error::msg)
}

fn cmd_has_session(target: &str) -> Result<()> {
    resolve_target(target, target::Kind::Session).map(|_| ())
}

/// The sessions a listing command covers: all of them, or the target's.
fn listed_sessions(target: Option<String>, all: bool) -> Result<Vec<String>> {
    if all {
        return session::list_sessions();
    }
    Ok(vec![target_session(target)?])
}

/// Prints `format` once for each session, expanded with what that session,
/// its window and its pane are now.
fn print_formatted(sessions: &[String], format: &str) -> Result<()> {
    for name in sessions {
        let protocol::ServerMsg::InfoReply {
            cols,
            rows,
            clients,
            exited,
            command,
            ids,
        } = client::query_info(name)?
        else {
            bail!("session {name:?} did not say what it is");
        };
        let facts = tmux::SessionFacts {
            name,
            cols,
            rows,
            clients,
            exited,
            command: &command,
            ids,
        };
        println!("{}", wmux::format::expand(format, &tmux::variables(&facts)));
    }
    Ok(())
}

fn cmd_new_window(
    name: Option<String>,
    detached: bool,
    start_directory: Option<std::path::PathBuf>,
    target: Option<String>,
    command: Vec<String>,
) -> Result<()> {
    // Found before the new session exists, so "the only one running" can
    // still mean the session the user is looking at.
    let beside = target_session(target).ok();
    enter_start_directory(start_directory)?;
    let name = create_session(name, true, None, None, server::Mode::Pty, command)?;
    if detached {
        println!("{name}");
        return Ok(());
    }

    // A process that runs in the terminal to open in: the client attached to
    // the session beside, else this one, for a command run outside a session.
    let from_pid = beside
        .and_then(|session_name| client::attached_pids(&session_name).ok())
        .and_then(|pids| pids.first().copied())
        .unwrap_or_else(std::process::id);
    match terminal_host::open_session(&name, from_pid)? {
        terminal_host::Host::WindowsTerminal(_) => println!("{name}\ttab"),
        terminal_host::Host::Console => println!("{name}\twindow"),
    }
    Ok(())
}

fn cmd_ls() -> Result<()> {
    let names = session::list_sessions()?;
    if names.is_empty() {
        println!("no sessions");
        return Ok(());
    }
    for name in names {
        match client::query_info(&name) {
            Ok(protocol::ServerMsg::InfoReply {
                cols,
                rows,
                clients,
                exited,
                command,
                ..
            }) => {
                let state = match exited {
                    Some(code) => format!("exited {code}"),
                    None if clients > 0 => "attached".to_string(),
                    None => "detached".to_string(),
                };
                println!("{name}\t{cols}x{rows}\t{state}\t{command}");
            }
            // The session went away between listing and querying, or is busy.
            _ => println!("{name}\t?"),
        }
    }
    Ok(())
}

fn cmd_attach(name: Option<String>) -> Result<()> {
    let name = match name {
        Some(n) => n,
        None => {
            let mut names = session::list_sessions()?;
            match names.len() {
                0 => bail!("no sessions are running; start one with `wmux new`"),
                1 => names.remove(0),
                n => bail!(
                    "{n} sessions are running; name one of: {}",
                    names.join(", ")
                ),
            }
        }
    };
    finish_attach(&name, client::attach(&name)?)
}

fn finish_attach(name: &str, outcome: client::Outcome) -> Result<()> {
    match outcome {
        client::Outcome::Detached => {
            println!("[detached from {name}]");
            Ok(())
        }
        client::Outcome::Exited(code) => {
            println!("[session {name} exited with code {code}]");
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
    }
}

fn cmd_send(name: &str, keys: &[String], no_enter: bool) -> Result<()> {
    let mut text = keys.join(" ");
    if !no_enter {
        // CR, not LF: that is what a terminal sends for Enter.
        text.push('\r');
    }
    client::send_keys(name, &text)
}

fn cmd_run(
    name: &str,
    command: &[String],
    format: run::Format,
    depth: u32,
    timeout_secs: u64,
) -> Result<()> {
    let command = command.join(" ");
    let output = run::run(
        name,
        &command,
        format,
        depth,
        std::time::Duration::from_secs(timeout_secs),
    )?;
    print!("{output}");
    if !output.ends_with('\n') {
        println!();
    }
    Ok(())
}

fn cmd_key(name: &str, specs: &[String]) -> Result<()> {
    let keys = specs
        .iter()
        .map(|s| wmux::keys::Key::parse(s).map_err(anyhow::Error::msg))
        .collect::<Result<Vec<_>>>()?;
    client::send_key_events(name, &keys)
}

fn cmd_resize(name: &str, cols: u16, rows: u16) -> Result<()> {
    let (got_cols, got_rows) = client::resize(name, cols, rows)?;
    if (got_cols, got_rows) != (cols, rows) {
        bail!(
            "session {name:?} is {got_cols}x{got_rows}, not the requested {cols}x{rows} \
             (a legacy console is capped by the screen and font size, and an attached \
             client resizes the session to its own terminal)"
        );
    }
    println!("{name}\t{got_cols}x{got_rows}");
    Ok(())
}

fn cmd_capture(
    name: &str,
    wait_for: Option<&str>,
    timeout_secs: u64,
    format: CaptureFormat,
    scrollback: u32,
) -> Result<()> {
    let text = match wait_for {
        Some(needle) => Some(client::capture_wait(
            name,
            needle,
            std::time::Duration::from_secs(timeout_secs),
        )?),
        None => None,
    };
    match format {
        CaptureFormat::Text if scrollback == 0 => {
            let screen = match text {
                Some(t) => t,
                None => client::capture(name)?,
            };
            println!("{screen}");
        }
        CaptureFormat::Text => println!("{}", client::snapshot(name, scrollback)?.to_text()),
        CaptureFormat::Json => println!("{}", client::snapshot(name, scrollback)?.to_json()),
        CaptureFormat::Ansi => println!("{}", client::snapshot(name, scrollback)?.to_ansi()),
    }
    Ok(())
}

fn cmd_kill(name: &str) -> Result<()> {
    client::kill(name)?;
    println!("[killed {name}]");
    Ok(())
}

fn cmd_detach(name: Option<String>) -> Result<()> {
    let name = session::resolve_target(name, std::env::var(session::SESSION_ENV).ok())?;
    client::detach_clients(&name)?;
    println!("[detached {name}]");
    Ok(())
}

fn cmd_keys() -> Result<()> {
    use std::io::Write;

    let prefix = client::configured_prefix();
    println!("wmux keys — press keys to see the bytes wmux receives.");
    println!(
        "prefix is 0x{prefix:02x} (Ctrl-{}); press it then 'd' to detach when attached.",
        (prefix + b'@') as char
    );
    println!("Ctrl-Q quits.\n");

    let _raw = console::RawMode::enter()?;
    let mut stdout = std::io::stdout();
    let mut buf = [0u8; 256];

    loop {
        let n = console::read_console_input(&mut buf)?;
        if n == 0 {
            break;
        }
        let bytes = &buf[..n];
        let hex = bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        let printable: String = bytes
            .iter()
            .map(|b| {
                if (0x20..0x7f).contains(b) {
                    *b as char
                } else {
                    '.'
                }
            })
            .collect();
        let note = if bytes.contains(&prefix) {
            "  <- prefix seen"
        } else {
            ""
        };
        // \r\n because the console is in raw mode.
        write!(stdout, "  {hex:<40} {printable}{note}\r\n")?;
        stdout.flush()?;

        if bytes.contains(&0x11) {
            break;
        }
    }
    Ok(())
}

/// Starts a session in the server, starting the server first when none is
/// running.
fn start_in_server(request: protocol::NewSession) -> Result<()> {
    // A server ending with its last session can take a request down with
    // it. The next attempt finds none running and starts a fresh one.
    const ATTEMPTS: u32 = 3;
    let mut unreachable = None;
    for _ in 0..ATTEMPTS {
        ensure_server()?;
        match client::new_session(request.clone()) {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(refusal)) => bail!("could not start session {:?}: {refusal}", request.name),
            Err(e) => unreachable = Some(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(unreachable.expect("at least one attempt was made"))
}

/// Starts the server unless it is running, and waits for it to listen.
fn ensure_server() -> Result<()> {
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

/// Launches a legacy session's own `wmux server` process.
fn spawn_legacy_server(
    name: &str,
    command: &[String],
    cols: u16,
    rows: u16,
    history: u16,
) -> Result<()> {
    let mut arguments: Vec<String> = ["server", "--name", name, "--legacy"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for (flag, value) in [("--cols", cols), ("--rows", rows), ("--history", history)] {
        arguments.push(flag.to_string());
        arguments.push(value.to_string());
    }
    // `--` keeps clap from treating the child's own flags as ours.
    arguments.push("--".to_string());
    arguments.extend_from_slice(command);
    spawn_detached(&arguments)
}

/// Launches `wmux` with these arguments as a console-less background process.
fn spawn_detached(arguments: &[String]) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe().context("could not locate the wmux executable")?;
    console::keep_std_handles_from_children();

    let build = |flags: u32| {
        let mut c = Command::new(&exe);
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

/// Polls until the server publishes its pipe, so `new` never races `attach`.
fn wait_for_session(name: &str) -> Result<()> {
    let deadline = std::time::Instant::now() + SERVER_START_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if session::session_exists(name).unwrap_or(false) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    bail!(
        "the session server did not start within {} seconds \
         (set WMUX_LOG=1 and check %LOCALAPPDATA%\\wmux\\wmux.log)",
        SERVER_START_TIMEOUT.as_secs()
    )
}

/// Picks the shell to run when the user does not name one.
fn default_shell() -> String {
    if let Some(shell) = std::env::var_os("WMUX_SHELL") {
        if let Ok(s) = shell.into_string() {
            if !s.trim().is_empty() {
                return s;
            }
        }
    }
    // Prefer PowerShell 7 when it is installed, fall back to Windows PowerShell.
    if which("pwsh.exe") {
        "pwsh.exe".to_string()
    } else {
        "powershell.exe".to_string()
    }
}

/// Cheap PATH lookup; avoids pulling in a crate for one call.
fn which(exe: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(exe).is_file())
}
