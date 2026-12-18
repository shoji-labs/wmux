//! wmux — tmux for Windows.
//!
//! Detach a console session, close the window, reattach later; a session
//! holds windows, as tmux's does.

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use wmux::commands::{self, CommandError, Handled, Handler as _};
#[cfg(windows)]
use wmux::default_host;
use wmux::protocol::{BufferRequest, ServerMsg};
use wmux::{client, console, launch, protocol, run, server, session, target, tmux};

/// Default screen for `wmux new -d`. A legacy console that cannot be this
/// large (the limit depends on the monitor and console font) is clamped to
/// the largest size Windows allows.
const DETACHED_SIZE: console::Size = console::Size {
    cols: 200,
    rows: 60,
};

#[derive(Parser)]
#[command(
    name = "wmux",
    version = wmux::VERSION,
    about = "Terminal session persistence for Windows",
    long_about = "Detach a console session, close the window, reattach later.\n\n\
                  Inside a session, press the tmux prefix Ctrl-B then d to detach.\n\
                  Press Ctrl-B twice to send a literal Ctrl-B.\n\
                  Set WMUX_PREFIX (for example ^A) to rebind the prefix.\n\n\
                  tmux's names for these commands work too (new-session, send-keys,\n\
                  capture-pane, new-window, ...), and wmux ships as tmux.exe too,\n\
                  so a program written for tmux can call it as it is."
)]
struct Cli {
    /// Use the server of this name instead of the default one, as tmux's -L
    /// does. Sessions of one server are invisible to another. WMUX_SOCKET
    /// sets it for every command. A build not made by the release pipeline
    /// uses a server named `development` unless told otherwise, and
    /// `-L default` reaches the installed one. Goes before the command, as in tmux:
    /// after it, -L is the command's own (`select-pane -L`).
    #[arg(short = 'L', value_name = "SOCKET")]
    socket: Option<String>,

    /// The configuration file a server reads when it starts, as tmux's -f
    /// does; WMUX_CONFIG sets it too. Without either, the first of
    /// ~/.wmux.conf, ~/.tmux.conf and ~/.config/tmux/tmux.conf. Goes before
    /// the command, as -L does.
    #[arg(short = 'f', value_name = "FILE")]
    config: Option<std::path::PathBuf>,

    /// None prints the usage and succeeds: winget validates an installed
    /// command-line tool by running it bare, and fails it on a non-zero exit.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// A tmux command wmux reads from its spec (src/commands.spec):
    /// display-message, run-shell, if-shell, wait-for, paste-buffer, ...
    /// `wmux list-commands` lists them, and `<command> --help` describes one.
    #[command(external_subcommand)]
    Tmux(Vec<String>),

    /// Create a session and attach to it.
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

        /// Name for the session's first window. Defaults to its program's.
        #[arg(short = 'n')]
        window_name: Option<String>,

        /// Program to run. Defaults to $WMUX_SHELL, else the system's shell (PowerShell on Windows, $SHELL on macOS and Linux). One
        /// argument holding a whole command line, as tmux takes it, is split.
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// List running sessions.
    #[command(alias = "list")]
    Ls {
        /// What to print for each session, in tmux's format language
        /// (#{session_name}: #{session_attached} attached).
        #[arg(short = 'F')]
        format: Option<String>,
    },

    /// Attach to an existing session.
    #[command(alias = "a")]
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
    #[cfg(windows)]
    DefaultHost {
        #[command(subcommand)]
        action: DefaultHostAction,
    },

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
    #[cfg(windows)]
    ComServer {
        /// COM appends -Embedding.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _ignored: Vec<String>,
    },

    /// Internal: the trampoline inside a legacy session's hidden console.
    #[command(hide = true)]
    #[cfg(windows)]
    ConsoleHost {
        /// The pipe the server asks this process to read and drive the
        /// console over.
        #[arg(long)]
        control: String,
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
#[cfg(windows)]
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
    if let Some(config) = cli.config {
        // The server this command starts, if it starts one, reads it.
        std::env::set_var(wmux::config::CONFIG_ENV, config);
    }
    let Some(command) = cli.command else {
        Cli::command().print_help()?;
        return Ok(());
    };
    match command {
        Command::New {
            name,
            detached,
            cols,
            rows,
            legacy,
            history,
            start_directory,
            window_name,
            command,
        } => cmd_new(NewSessionArguments {
            name,
            detached,
            cols,
            rows,
            mode: match legacy {
                true => server::Mode::Legacy { history },
                false => server::Mode::Pty,
            },
            start_directory,
            window_name,
            command,
        }),
        Command::Key { name, keys } => cmd_key(&name, &keys),
        Command::Resize { name, cols, rows } => cmd_resize(&name, cols, rows),
        Command::Ls { format } => cmd_list_sessions(format),
        Command::Attach { name, target } => {
            let named = match target {
                Some(target) => Some(place(Some(target), target::Kind::Session)?.session),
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
        } => cmd_capture(
            (&name).into(),
            wait_for.as_deref(),
            timeout,
            format,
            scrollback,
        ),
        Command::Kill { name, target } => {
            cmd_kill(&place(name.or(target), target::Kind::Session)?.session)
        }
        Command::Detach { name, session } => cmd_detach(name.or(session)),
        Command::Keys => cmd_keys(),
        Command::Tmux(words) => tmux_command_line(words),
        #[cfg(windows)]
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
        #[cfg(windows)]
        Command::ComServer { .. } => wmux::handoff::com_server_main(),
        #[cfg(windows)]
        Command::ConsoleHost {
            control,
            cols,
            rows,
            history,
            command,
        } => {
            let code = wmux::legacy::host_main(cols, rows, history, &control, &command)?;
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

    let mut command = program(command);
    if command.is_empty() {
        command.push(launch::default_shell());
    }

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
    start_in_server(protocol::NewSession {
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
        legacy: match mode {
            server::Mode::Pty => None,
            server::Mode::Legacy { history } => Some(history),
        },
    })?;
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
            _ if session::BUILD_SOCKET == session::DEFAULT_SOCKET => return Ok(()),
            // The build's own server, named so the sessions' programs inherit it.
            _ => session::BUILD_SOCKET.to_string(),
        },
    };
    session::validate_name(&socket).context("the server name given by -L or WMUX_SOCKET")?;
    std::env::set_var(session::SOCKET_ENV, &socket);
    Ok(())
}

/// `text` with its formats expanded for the target pane, when there is one
/// to name; as it is otherwise.
fn formatted(target: Option<String>, text: &str) -> String {
    match place(target, target::Kind::Pane) {
        Ok(place) => wmux::format::expand(text, &tmux::variables(&place)),
        Err(_) => text.to_string(),
    }
}

/// What `new` and tmux's new-session ask for.
struct NewSessionArguments {
    name: Option<String>,
    detached: bool,
    cols: Option<u16>,
    rows: Option<u16>,
    mode: server::Mode,
    start_directory: Option<std::path::PathBuf>,
    window_name: Option<String>,
    command: Vec<String>,
}

/// Creates a session, and attaches to it unless detached.
fn cmd_new(arguments: NewSessionArguments) -> Result<()> {
    enter_start_directory(arguments.start_directory)?;
    let name = create_session(
        arguments.name,
        arguments.detached,
        arguments.cols,
        arguments.rows,
        arguments.mode,
        arguments.command,
    )?;
    if let Some(window_name) = arguments.window_name {
        let first = client::tree(&name)?.windows.first().map(|window| window.id);
        client::rename_window(&name, first.unwrap_or_default(), &window_name)?;
    }
    if arguments.detached {
        println!("{name}");
        return Ok(());
    }
    finish_attach(&name, client::attach(&name)?)
}

/// The sessions, as wmux lists them, or each in `format`.
fn cmd_list_sessions(format: Option<String>) -> Result<()> {
    let Some(format) = format else {
        return cmd_ls();
    };
    for name in session::list_sessions()? {
        print_formatted(
            &[place(Some(format!("={name}:")), target::Kind::Session)?],
            &format,
        );
    }
    Ok(())
}

/// A tmux command from the command line, read by its spec: `--help`
/// describes it, and a command wmux does not run yet says so.
fn tmux_command_line(words: Vec<String>) -> Result<()> {
    let spec =
        commands::find(words.first().map_or("", String::as_str)).map_err(anyhow::Error::msg)?;
    if words
        .iter()
        .skip(1)
        .take_while(|word| *word != "--")
        .any(|word| word == "--help")
    {
        print!("{}", spec.help());
        return Ok(());
    }
    let command = commands::TmuxCommand::parse(&words).map_err(anyhow::Error::msg)?;
    CommandLine
        .handle(command)
        .map_err(|why| anyhow::anyhow!("{why}"))
}

/// The tmux commands wmux runs from the command line. A command that acts in
/// a session's server goes to it as its words, which the server reads as a
/// key binding's, for the pane the command's target names.
struct CommandLine;

impl CommandLine {
    /// `words` to the server of `place`'s session, for its pane.
    fn forward(place: &target::Place, words: &[String]) -> Handled {
        client::pane_command(&place.session, place.pane().id, &wmux::config::join(words))
            .map_err(failed)
    }
}

fn failed(why: anyhow::Error) -> CommandError {
    CommandError::Failed(format!("{why:#}"))
}

/// A command's program: the words after its flags.
fn program_of(shell_command: Option<String>, argument: Vec<String>) -> Vec<String> {
    program(shell_command.into_iter().chain(argument).collect())
}

impl commands::Handler for CommandLine {
    fn display_message(&self, command: commands::DisplayMessage) -> Handled {
        let place = place(command.target_pane.clone(), target::Kind::Pane).map_err(failed)?;
        let format = command.message.unwrap_or_else(|| "#S".to_string());
        // With no client to show it, it prints, as before tmux's -p was needed.
        if command.print || place.tree.clients == 0 {
            print_formatted(&[place], &format);
            return Ok(());
        }
        Self::forward(
            &place,
            &commands::DisplayMessage {
                target_pane: None,
                message: Some(format),
                ..command
            }
            .to_words(),
        )
    }

    fn paste_buffer(&self, command: commands::PasteBuffer) -> Handled {
        let place = place(command.target_pane.clone(), target::Kind::Pane).map_err(failed)?;
        Self::forward(
            &place,
            &commands::PasteBuffer {
                target_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn wait_for(&self, command: commands::WaitFor) -> Handled {
        let step = match (command.signal, command.lock, command.unlock) {
            (true, _, _) => protocol::WaitStep::Signal,
            (_, true, _) => protocol::WaitStep::Lock,
            (_, _, true) => protocol::WaitStep::Unlock,
            _ => protocol::WaitStep::Wait,
        };
        client::wait_for(&command.name, step).map_err(failed)
    }

    fn run_shell(&self, command: commands::RunShell) -> Handled {
        let Some(program) = command.shell_command else {
            return Err(CommandError::Failed("run-shell needs a command".into()));
        };
        let line = std::iter::once(program)
            .chain(command.argument)
            .collect::<Vec<_>>()
            .join(" ");
        let line = formatted(command.target_pane.clone(), &line);
        if command.tmux_command {
            return tmux_commands(command.target_pane, &line).map_err(failed);
        }
        let mut shell = launch::shell_command(&line);
        if command.background {
            shell
                .spawn()
                .map_err(|why| CommandError::Failed(format!("can't run {line:?}: {why}")))?;
            return Ok(());
        }
        let status = shell
            .status()
            .map_err(|why| CommandError::Failed(format!("can't run {line:?}: {why}")))?;
        match status.code() {
            Some(0) => Ok(()),
            code => Err(CommandError::Failed(format!(
                "'{line}' returned {}",
                code.unwrap_or(-1)
            ))),
        }
    }

    fn if_shell(&self, command: commands::IfShell) -> Handled {
        let condition = formatted(command.target_pane.clone(), &command.condition);
        let holds = match command.format {
            true => wmux::format::is_true(&condition),
            false => launch::shell_command(&condition)
                .stdout(std::process::Stdio::null())
                .status()
                .map_err(|why| CommandError::Failed(format!("can't run {condition:?}: {why}")))?
                .success(),
        };
        let chosen = match holds {
            true => Some(command.then),
            false => command.otherwise,
        };
        match chosen {
            Some(chosen) => tmux_commands(command.target_pane, &chosen).map_err(failed),
            None => Ok(()),
        }
    }

    fn new_session(&self, command: commands::NewSession) -> Handled {
        let number = |text: Option<String>| {
            text.map(|text| {
                text.parse::<u16>()
                    .map_err(|_| CommandError::Failed(format!("not a size: {text}")))
            })
            .transpose()
        };
        cmd_new(NewSessionArguments {
            name: command.session_name,
            detached: command.detached,
            cols: number(command.width)?,
            rows: number(command.height)?,
            mode: server::Mode::Pty,
            start_directory: command.start_directory.map(std::path::PathBuf::from),
            window_name: command.window_name,
            command: program_of(command.shell_command, command.argument),
        })
        .map_err(failed)
    }

    fn attach_session(&self, command: commands::AttachSession) -> Handled {
        let named = match command.target_session {
            Some(target) => Some(
                place(Some(target), target::Kind::Session)
                    .map_err(failed)?
                    .session,
            ),
            None => None,
        };
        cmd_attach(named).map_err(failed)
    }

    fn kill_session(&self, command: commands::KillSession) -> Handled {
        let place = place(command.target_session, target::Kind::Session).map_err(failed)?;
        cmd_kill(&place.session).map_err(failed)
    }

    fn detach_client(&self, command: commands::DetachClient) -> Handled {
        cmd_detach(command.target_session).map_err(failed)
    }

    fn kill_server(&self, _: commands::KillServer) -> Handled {
        cmd_kill_server().map_err(failed)
    }

    fn list_sessions(&self, command: commands::ListSessions) -> Handled {
        cmd_list_sessions(command.format).map_err(failed)
    }

    fn has_session(&self, command: commands::HasSession) -> Handled {
        place(command.target_session, target::Kind::Session)
            .map(|_| ())
            .map_err(failed)
    }

    fn new_window(&self, command: commands::NewWindow) -> Handled {
        cmd_new_window(NewWindowArguments {
            name: command.window_name,
            detached: command.detached,
            start_directory: command.start_directory.map(std::path::PathBuf::from),
            target: command.target_window,
            format: command.print.then(|| {
                command
                    .format
                    .unwrap_or_else(|| tmux::NEW_WINDOW_FORMAT.to_string())
            }),
            command: program_of(command.shell_command, command.argument),
        })
        .map_err(failed)
    }

    fn split_window(&self, command: commands::SplitWindow) -> Handled {
        cmd_split_window(SplitWindowArguments {
            side_by_side: command.horizontal,
            before: command.before,
            detached: command.detached,
            size: wmux::layout::Size::parse(
                command.size.as_deref(),
                command.percentage.as_deref(),
            )?,
            start_directory: command.start_directory.map(std::path::PathBuf::from),
            target: command.target_pane,
            format: command.print.then(|| {
                command
                    .format
                    .unwrap_or_else(|| tmux::NEW_WINDOW_FORMAT.to_string())
            }),
            command: program_of(command.shell_command, command.argument),
        })
        .map_err(failed)
    }

    fn select_window(&self, command: commands::SelectWindow) -> Handled {
        let step = match (command.last, command.next, command.previous) {
            (true, ..) => Some(("!", "no last window")),
            (_, true, _) => Some(("+", "no next window")),
            (.., true) => Some(("-", "no previous window")),
            _ => None,
        };
        if let Some((step, none)) = step {
            return step_window(command.target_window, step, none).map_err(failed);
        }
        let place = place(command.target_window, target::Kind::Window).map_err(failed)?;
        client::select_window(&place.session, place.window().id).map_err(failed)
    }

    fn next_window(&self, command: commands::NextWindow) -> Handled {
        step_window(command.target_session, "+", "no next window").map_err(failed)
    }

    fn previous_window(&self, command: commands::PreviousWindow) -> Handled {
        step_window(command.target_session, "-", "no previous window").map_err(failed)
    }

    fn last_window(&self, command: commands::LastWindow) -> Handled {
        step_window(command.target_session, "!", "no last window").map_err(failed)
    }

    fn kill_window(&self, command: commands::KillWindow) -> Handled {
        let place = place(command.target_window, target::Kind::Window).map_err(failed)?;
        client::kill_window(&place.session, place.window().id).map_err(failed)
    }

    fn rename_window(&self, command: commands::RenameWindow) -> Handled {
        let place = place(command.target_window, target::Kind::Window).map_err(failed)?;
        client::rename_window(&place.session, place.window().id, &command.new_name).map_err(failed)
    }

    fn select_pane(&self, command: commands::SelectPane) -> Handled {
        use protocol::PaneStep;
        let place = place(command.target_pane, target::Kind::Pane).map_err(failed)?;
        let steps = [
            (command.left, PaneStep::Left),
            (command.right, PaneStep::Right),
            (command.up, PaneStep::Up),
            (command.down, PaneStep::Down),
            (command.last, PaneStep::Last),
        ];
        match steps.iter().find(|(asked, _)| *asked) {
            Some((_, step)) => client::step_pane(&place.session, place.pane().id, *step),
            None => client::select_pane(&place.session, place.pane().id),
        }
        .map_err(failed)
    }

    fn last_pane(&self, command: commands::LastPane) -> Handled {
        let place = place(command.target_window, target::Kind::Window).map_err(failed)?;
        client::step_pane(&place.session, place.pane().id, protocol::PaneStep::Last).map_err(failed)
    }

    fn kill_pane(&self, command: commands::KillPane) -> Handled {
        let place = place(command.target_pane, target::Kind::Pane).map_err(failed)?;
        client::kill_pane(&place.session, place.pane().id).map_err(failed)
    }

    fn swap_pane(&self, command: commands::SwapPane) -> Handled {
        let place = place(command.dst_pane.clone(), target::Kind::Pane).map_err(failed)?;
        Self::forward(
            &place,
            &commands::SwapPane {
                dst_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn rotate_window(&self, command: commands::RotateWindow) -> Handled {
        let place = place(command.target_window.clone(), target::Kind::Window).map_err(failed)?;
        Self::forward(
            &place,
            &commands::RotateWindow {
                target_window: None,
                ..command
            }
            .to_words(),
        )
    }

    fn resize_pane(&self, command: commands::ResizePane) -> Handled {
        let place = place(command.target_pane.clone(), target::Kind::Pane).map_err(failed)?;
        Self::forward(
            &place,
            &commands::ResizePane {
                target_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn select_layout(&self, command: commands::SelectLayout) -> Handled {
        let place = place(command.target_pane.clone(), target::Kind::Window).map_err(failed)?;
        Self::forward(
            &place,
            &commands::SelectLayout {
                target_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn next_layout(&self, command: commands::NextLayout) -> Handled {
        let place = place(command.target_window.clone(), target::Kind::Window).map_err(failed)?;
        Self::forward(
            &place,
            &commands::NextLayout {
                target_window: None,
            }
            .to_words(),
        )
    }

    fn previous_layout(&self, command: commands::PreviousLayout) -> Handled {
        let place = place(command.target_window.clone(), target::Kind::Window).map_err(failed)?;
        Self::forward(
            &place,
            &commands::PreviousLayout {
                target_window: None,
            }
            .to_words(),
        )
    }

    fn source_file(&self, command: commands::SourceFile) -> Handled {
        let place = place(command.target_pane.clone(), target::Kind::Session).map_err(failed)?;
        Self::forward(
            &place,
            &commands::SourceFile {
                target_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn bind_key(&self, command: commands::BindKey) -> Handled {
        let place = place(None, target::Kind::Session).map_err(failed)?;
        // One argument holding a whole command, as a shell passes it, is split.
        let words = program_of(command.command, command.argument);
        let (first, rest) = match words.split_first() {
            Some((first, rest)) => (Some(first.clone()), rest.to_vec()),
            None => (None, Vec::new()),
        };
        Self::forward(
            &place,
            &commands::BindKey {
                command: first,
                argument: rest,
                ..command
            }
            .to_words(),
        )
    }

    fn unbind_key(&self, command: commands::UnbindKey) -> Handled {
        let place = place(None, target::Kind::Session).map_err(failed)?;
        Self::forward(&place, &command.to_words())
    }

    fn set_option(&self, command: commands::SetOption) -> Handled {
        let place = place(None, target::Kind::Session).map_err(failed)?;
        Self::forward(
            &place,
            &commands::SetOption {
                target_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn set_window_option(&self, command: commands::SetWindowOption) -> Handled {
        let place = place(None, target::Kind::Session).map_err(failed)?;
        Self::forward(
            &place,
            &commands::SetWindowOption {
                target_window: None,
                ..command
            }
            .to_words(),
        )
    }

    fn list_windows(&self, command: commands::ListWindows) -> Handled {
        let default = match command.all {
            true => format!("#{{session_name}}:{}", tmux::LIST_WINDOWS_FORMAT),
            false => tmux::LIST_WINDOWS_FORMAT.to_string(),
        };
        let mut windows = Vec::new();
        for session in listed_sessions(command.target_session, command.all).map_err(failed)? {
            windows.extend(windows_of(&session));
        }
        print_formatted(&windows, &command.format.unwrap_or(default));
        Ok(())
    }

    fn list_panes(&self, command: commands::ListPanes) -> Handled {
        let default = if command.all {
            format!(
                "#{{session_name}}:#{{window_index}}.{}",
                tmux::LIST_PANES_FORMAT
            )
        } else if command.session {
            format!("#{{window_index}}.{}", tmux::LIST_PANES_FORMAT)
        } else {
            tmux::LIST_PANES_FORMAT.to_string()
        };
        let windows = if command.all || command.session {
            let mut windows = Vec::new();
            for session in listed_sessions(command.target_window, command.all).map_err(failed)? {
                windows.extend(windows_of(&session));
            }
            windows
        } else {
            vec![place(command.target_window, target::Kind::Window).map_err(failed)?]
        };
        let panes: Vec<target::Place> = windows.iter().flat_map(panes_of).collect();
        print_formatted(&panes, &command.format.unwrap_or(default));
        Ok(())
    }

    fn send_keys(&self, command: commands::SendKeys) -> Handled {
        let place = place(command.target_pane, target::Kind::Pane).map_err(failed)?;
        client::send_key_events(
            &place,
            &tmux::keys_from_arguments(&command.key, command.literal),
        )
        .map_err(failed)
    }

    fn capture_pane(&self, command: commands::CapturePane) -> Handled {
        let scrollback = match command.start_line {
            Some(line) => tmux::scrollback_rows(&line)?,
            None => 0,
        };
        let format = match command.escapes {
            true => CaptureFormat::Ansi,
            false => CaptureFormat::Text,
        };
        let place = place(command.target_pane, target::Kind::Pane).map_err(failed)?;
        cmd_capture((&place).into(), None, 0, format, scrollback).map_err(failed)
    }

    fn set_buffer(&self, command: commands::SetBuffer) -> Handled {
        let text = command
            .data
            .ok_or_else(|| CommandError::Failed("no data specified".into()))?;
        buffer_done(BufferRequest::Set {
            name: command.buffer_name,
            text,
            append: command.append,
        })
        .map_err(failed)
    }

    fn show_buffer(&self, command: commands::ShowBuffer) -> Handled {
        for (_, text) in buffers_of(BufferRequest::Show {
            name: command.buffer_name,
        })
        .map_err(failed)?
        {
            print!("{text}");
        }
        Ok(())
    }

    fn list_buffers(&self, command: commands::ListBuffers) -> Handled {
        let format = command
            .format
            .unwrap_or_else(|| wmux::buffers::LIST_FORMAT.to_string());
        for (name, text) in buffers_of(BufferRequest::List).map_err(failed)? {
            let buffer = wmux::buffers::Buffer::named(name, text);
            println!("{}", wmux::format::expand(&format, &buffer.variables()));
        }
        Ok(())
    }

    fn delete_buffer(&self, command: commands::DeleteBuffer) -> Handled {
        buffer_done(BufferRequest::Delete {
            name: command.buffer_name,
        })
        .map_err(failed)
    }

    fn load_buffer(&self, command: commands::LoadBuffer) -> Handled {
        let text = match command.path.as_str() {
            "-" => {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
                    .map_err(|why| CommandError::Failed(why.to_string()))?;
                text
            }
            path => std::fs::read_to_string(path)
                .map_err(|why| CommandError::Failed(format!("can't read {path}: {why}")))?,
        };
        buffer_done(BufferRequest::Set {
            name: command.buffer_name,
            text,
            append: false,
        })
        .map_err(failed)
    }

    fn save_buffer(&self, command: commands::SaveBuffer) -> Handled {
        let text: String = buffers_of(BufferRequest::Show {
            name: command.buffer_name,
        })
        .map_err(failed)?
        .into_iter()
        .map(|(_, text)| text)
        .collect();
        match command.path.as_str() {
            "-" => print!("{text}"),
            path => {
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .append(command.append)
                    .truncate(!command.append)
                    .open(path)
                    .map_err(|why| CommandError::Failed(format!("can't write {path}: {why}")))?;
                std::io::Write::write_all(&mut file, text.as_bytes())
                    .map_err(|why| CommandError::Failed(why.to_string()))?;
            }
        }
        Ok(())
    }

    fn list_commands(&self, command: commands::ListCommands) -> Handled {
        for spec in commands::SPECS {
            if command
                .command
                .as_deref()
                .is_none_or(|name| name == spec.name || spec.alias == Some(name))
            {
                println!("{}", spec.usage_with_alias());
            }
        }
        Ok(())
    }
}

/// tmux commands (`;` between them) run in turn, each as wmux runs it from
/// the command line; a command with no -t of its own acts on `target`'s
/// session through `WMUX_SESSION` and `TMUX_PANE`.
fn tmux_commands(target: Option<String>, commands: &str) -> Result<()> {
    let here = std::env::current_exe().context("can't find wmux itself")?;
    let words = tmux::split_command(commands);
    let place = place(target, target::Kind::Pane).ok();
    for command in words
        .split(|word| word == ";")
        .filter(|part| !part.is_empty())
    {
        let mut wmux = std::process::Command::new(&here);
        wmux.args(command);
        if let Some(place) = &place {
            wmux.env(session::SESSION_ENV, &place.session)
                .env("TMUX_PANE", format!("%{}", place.pane().id));
        }
        let status = wmux
            .status()
            .with_context(|| format!("can't run {command:?}"))?;
        if !status.success() {
            bail!("{} failed", command.join(" "));
        }
    }
    Ok(())
}

/// A buffer command whose reply says only that it was carried out.
fn buffer_done(request: BufferRequest) -> Result<()> {
    client::buffer(request).map(|_| ())
}

/// The buffers a buffer command answered with: each name and text.
fn buffers_of(request: BufferRequest) -> Result<Vec<(String, String)>> {
    match client::buffer(request)? {
        ServerMsg::Buffers(buffers) => Ok(buffers),
        other => bail!("unexpected reply to a buffer command: {other:?}"),
    }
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

/// What a command acts on: what its target names, else the pane it runs
/// inside, else the only session running.
fn place(target: Option<String>, kind: target::Kind) -> Result<target::Place> {
    target::resolve(&target.unwrap_or_default(), kind, &client::Running).map_err(anyhow::Error::msg)
}

/// The program and arguments a command line names. tmux takes the whole
/// command line as one argument, so a lone argument that is no file is split.
fn program(command: Vec<String>) -> Vec<String> {
    match command.as_slice() {
        [line] if line.contains(char::is_whitespace) && !std::path::Path::new(line).is_file() => {
            tmux::split_command(line)
        }
        _ => command,
    }
}

/// The sessions a listing command covers: all of them, or the target's.
fn listed_sessions(target: Option<String>, all: bool) -> Result<Vec<String>> {
    if all {
        return session::list_sessions();
    }
    Ok(vec![place(target, target::Kind::Session)?.session])
}

/// Each window of a session, at its active pane. None for a session that
/// went away since it was listed.
fn windows_of(session: &str) -> Vec<target::Place> {
    let Ok(first) = place(Some(format!("={session}:^")), target::Kind::Window) else {
        return Vec::new();
    };
    (0..first.tree.windows.len())
        .map(|position| first.at_window(position))
        .collect()
}

/// Each pane of the window a place is in.
fn panes_of(window: &target::Place) -> Vec<target::Place> {
    (0..window.window().panes.len())
        .map(|position| window.at_pane(position))
        .collect()
}

/// Prints `format` once for each place, expanded with what that pane, its
/// window and its session are now.
fn print_formatted(places: &[target::Place], format: &str) {
    for place in places {
        println!("{}", wmux::format::expand(format, &tmux::variables(place)));
    }
}

/// Makes the window `step` names (`+`, `-`, `!`) the current one of the
/// target's session. `none` is what tmux says when there is no such window.
fn step_window(target: Option<String>, step: &str, none: &str) -> Result<()> {
    let from = place(target, target::Kind::Session)?;
    let to = place(
        Some(format!("={}:{step}", from.session)),
        target::Kind::Window,
    )
    .map_err(|_| anyhow::anyhow!("{none}"))?;
    if to.window().id == from.window().id {
        bail!("{none}");
    }
    client::select_window(&to.session, to.window().id)
}

struct SplitWindowArguments {
    side_by_side: bool,
    before: bool,
    detached: bool,
    size: Option<wmux::layout::Size>,
    start_directory: Option<std::path::PathBuf>,
    target: Option<String>,
    /// What to print about the new pane, if anything.
    format: Option<String>,
    command: Vec<String>,
}

fn cmd_split_window(arguments: SplitWindowArguments) -> Result<()> {
    let target = place(arguments.target, target::Kind::Pane)?;
    // tmux starts the program where the command was run, unless told.
    let mut directory = std::env::current_dir().unwrap_or_default();
    if let Some(named) = arguments.start_directory {
        directory.push(named);
    }
    let (_, pane) = client::split_window(
        &target.session,
        protocol::SplitWindow {
            pane: target.pane().id,
            side_by_side: arguments.side_by_side,
            before: arguments.before,
            select: !arguments.detached,
            size: arguments.size,
            directory: directory.to_string_lossy().into_owned(),
            command: program(arguments.command),
        },
    )?;
    if let Some(format) = arguments.format {
        let session = &target.session;
        let opened = place(Some(format!("={session}:.%{pane}")), target::Kind::Pane)?;
        print_formatted(&[opened], &format);
    }
    Ok(())
}

struct NewWindowArguments {
    name: Option<String>,
    detached: bool,
    start_directory: Option<std::path::PathBuf>,
    target: Option<String>,
    /// What to print about the new window, if anything.
    format: Option<String>,
    command: Vec<String>,
}

fn cmd_new_window(arguments: NewWindowArguments) -> Result<()> {
    let (session, index) =
        target::resolve_new_window(&arguments.target.unwrap_or_default(), &client::Running)
            .map_err(anyhow::Error::msg)?;
    // tmux starts the program where the command was run, unless told.
    let mut directory = std::env::current_dir().unwrap_or_default();
    if let Some(named) = arguments.start_directory {
        directory.push(named);
    }
    let (window, _) = client::new_window(
        &session,
        protocol::NewWindow {
            name: arguments.name.unwrap_or_default(),
            index,
            select: !arguments.detached,
            directory: directory.to_string_lossy().into_owned(),
            command: program(arguments.command),
        },
    )?;
    if let Some(format) = arguments.format {
        let opened = place(Some(format!("={session}:@{window}")), target::Kind::Window)?;
        print_formatted(&[opened], &format);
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
    name: client::PaneRef,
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
    let prefix = client::configured_prefix();
    println!("wmux keys — press keys to see the bytes wmux receives.");
    println!(
        "prefix is 0x{prefix:02x} (Ctrl-{}); press it then 'd' to detach when attached.",
        (prefix + b'@') as char
    );
    println!("Ctrl-Q quits.\n");
    // ShojiTty reads the console as an attached session's terminal is read;
    // each read comes back as a line to show.
    wmux::client_ui::relay(&KeysShown::new(prefix), wmux::client_ui::options::NONE)
}

/// `wmux keys`: each read from the terminal, shown back as a line of hex.
struct KeysShown {
    prefix: u8,
    lines: std::sync::Mutex<std::sync::mpsc::Receiver<Option<Vec<u8>>>>,
    next: std::sync::Mutex<std::sync::mpsc::Sender<Option<Vec<u8>>>>,
}

impl KeysShown {
    /// Ctrl-Q.
    const QUIT: u8 = 0x11;

    fn new(prefix: u8) -> KeysShown {
        let (next, lines) = std::sync::mpsc::channel();
        KeysShown {
            prefix,
            lines: std::sync::Mutex::new(lines),
            next: std::sync::Mutex::new(next),
        }
    }

    fn line(&self, bytes: &[u8]) -> String {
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
        let note = if bytes.contains(&self.prefix) {
            "  <- prefix seen"
        } else {
            ""
        };
        // \r\n: nothing turns a line feed into a new line here.
        format!("  {hex:<40} {printable}{note}\r\n")
    }
}

impl wmux::client_ui::Peer for KeysShown {
    fn read(&self, into: &mut [u8]) -> usize {
        match self.lines.lock().unwrap().recv() {
            Ok(Some(line)) => {
                let n = line.len().min(into.len());
                into[..n].copy_from_slice(&line[..n]);
                n
            }
            Ok(None) | Err(_) => 0,
        }
    }

    fn typed(&self, bytes: &[u8]) {
        let next = self.next.lock().unwrap();
        let _ = next.send(Some(self.line(bytes).into_bytes()));
        if bytes.contains(&Self::QUIT) {
            let _ = next.send(None);
        }
    }

    fn resized(&self, _cols: u16, _rows: u16) {}
}

/// Starts a session in the server, starting the server first when none is
/// running.
fn start_in_server(request: protocol::NewSession) -> Result<()> {
    // A server ending with its last session can take a request down with
    // it. The next attempt finds none running and starts a fresh one.
    const ATTEMPTS: u32 = 3;
    let mut unreachable = None;
    for _ in 0..ATTEMPTS {
        launch::ensure_server()?;
        match client::new_session(request.clone()) {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(refusal)) => bail!("could not start session {:?}: {refusal}", request.name),
            Err(e) => unreachable = Some(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(unreachable.expect("at least one attempt was made"))
}

/// Polls until the server publishes its pipe, so `new` never races `attach`.
fn wait_for_session(name: &str) -> Result<()> {
    let deadline = std::time::Instant::now() + launch::SERVER_START_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if session::session_exists(name).unwrap_or(false) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    bail!(
        "the session server did not start within {} seconds ({})",
        launch::SERVER_START_TIMEOUT.as_secs(),
        launch::log_hint()
    )
}
