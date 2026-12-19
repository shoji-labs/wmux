//! wmux — tmux for Windows.
//!
//! Detach a console session, close the window, reattach later; a session
//! holds windows, as tmux's does.

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
#[cfg(windows)]
use wmux::default_host;
use wmux::exec;
use wmux::{client, run, server, session, target};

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
        } => in_library(|executor| {
            executor.new_session(exec::NewSessionArguments {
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
            })
        }),
        Command::Key { name, keys } => cmd_key(&name, &keys),
        Command::Resize { name, cols, rows } => cmd_resize(&name, cols, rows),
        Command::Ls { format } => in_library(|executor| executor.list_sessions(format)),
        Command::Attach { name, target } => {
            let named = match target {
                Some(target) => Some(
                    exec::place(
                        &client::Client::from_environment(),
                        Some(target),
                        target::Kind::Session,
                    )?
                    .session,
                ),
                None => name,
            };
            in_library(|executor| executor.attach(named))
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
        Command::Kill { name, target } => in_library(|executor| executor.kill(name.or(target))),
        Command::Detach { name, session } => {
            in_library(|executor| executor.detach(name.or(session)))
        }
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

/// The executable's output: the terminal it was started in.
struct Terminal;

impl exec::Output for Terminal {
    fn text(&mut self, text: &str) {
        print!("{text}");
    }

    fn row(&mut self, format: &str, variables: &wmux::format::Variables) {
        println!("{}", wmux::format::expand(format, variables));
    }

    fn attach(&mut self, session: &str) -> Result<()> {
        finish_attach(session, client::Client::from_environment().attach(session)?)
    }

    fn input(&mut self) -> Result<String> {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
        Ok(text)
    }
}

/// Runs `run` with an executor for this process.
fn in_library(run: impl FnOnce(&exec::Executor) -> Result<()>) -> Result<()> {
    exec::with_executor(&exec::Context::from_process()?, &mut Terminal, run)
}

/// A tmux command from the command line.
fn tmux_command_line(words: Vec<String>) -> Result<()> {
    exec::execute(&words, &exec::Context::from_process()?, &mut Terminal)
        .map_err(|why| anyhow::anyhow!("{why}"))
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
    client::Client::from_environment().send_keys(name, &text)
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
    client::Client::from_environment().send_key_events(name, &keys)
}

fn cmd_resize(name: &str, cols: u16, rows: u16) -> Result<()> {
    let (got_cols, got_rows) = client::Client::from_environment().resize(name, cols, rows)?;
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
        Some(needle) => Some(client::Client::from_environment().capture_wait(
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
                None => client::Client::from_environment().capture(name)?,
            };
            println!("{screen}");
        }
        CaptureFormat::Text => println!(
            "{}",
            client::Client::from_environment()
                .snapshot(name, scrollback)?
                .to_text()
        ),
        CaptureFormat::Json => println!(
            "{}",
            client::Client::from_environment()
                .snapshot(name, scrollback)?
                .to_json()
        ),
        CaptureFormat::Ansi => println!(
            "{}",
            client::Client::from_environment()
                .snapshot(name, scrollback)?
                .to_ansi()
        ),
    }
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
