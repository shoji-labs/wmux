//! wmux — tmux for Windows.
//!
//! Detach a console session, close the window, reattach later; a session
//! holds windows, as tmux's does.

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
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

        /// Name for the session's first window. Defaults to its program's.
        #[arg(short = 'n')]
        window_name: Option<String>,

        /// Program to run. Defaults to $WMUX_SHELL, else the system's shell (PowerShell on Windows, $SHELL on macOS and Linux). One
        /// argument holding a whole command line, as tmux takes it, is split.
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// Open another window in a session, the way tmux's new-window does.
    #[command(name = "new-window", alias = "neww")]
    NewWindow {
        /// Name for the window. Defaults to its program's.
        #[arg(short = 'n')]
        name: Option<String>,

        /// Do not make it the session's current window.
        #[arg(short = 'd')]
        detached: bool,

        /// Directory the program starts in. Defaults to the current one.
        #[arg(short = 'c', long = "start-directory")]
        start_directory: Option<std::path::PathBuf>,

        /// The session, and the index to give the window (build:3).
        /// Defaults to the session this command runs inside and its lowest
        /// free index.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Print where the window is.
        #[arg(short = 'P')]
        print: bool,

        /// What -P prints, in tmux's format language.
        #[arg(short = 'F')]
        format: Option<String>,

        /// Program to run. Defaults to $WMUX_SHELL, else the system's shell (PowerShell on Windows, $SHELL on macOS and Linux).
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// Make a window its session's current one.
    #[command(name = "select-window", alias = "selectw")]
    SelectWindow {
        /// Window: session:index, a name, @id, or + - ! for the next, the
        /// previous and the last one.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// Move to the session's next window.
    #[command(name = "next-window", alias = "next")]
    NextWindow {
        /// Session. Defaults to the session this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// Move to the session's previous window.
    #[command(name = "previous-window", alias = "prev")]
    PreviousWindow {
        /// Session. Defaults to the session this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// Move to the window that was current before this one.
    #[command(name = "last-window", alias = "last")]
    LastWindow {
        /// Session. Defaults to the session this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// End a window and its program. A session ends with its last window.
    #[command(name = "kill-window", alias = "killw")]
    KillWindow {
        /// Window. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// Name a window.
    #[command(name = "rename-window", alias = "renamew")]
    RenameWindow {
        /// Window. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        name: String,
    },

    /// Divide a pane in two and start a program in the new part, the way
    /// tmux's split-window does.
    #[command(name = "split-window", alias = "splitw", disable_help_flag = true)]
    SplitWindow {
        /// Put the new pane beside the old one.
        #[arg(short = 'h')]
        horizontal: bool,

        /// Put the new pane below the old one. The default.
        #[arg(short = 'v')]
        vertical: bool,

        /// Put the new pane to the left of the old one, or above it.
        #[arg(short = 'b')]
        before: bool,

        /// Do not make the new pane the active one.
        #[arg(short = 'd')]
        detached: bool,

        /// Size of the new pane: columns or rows, or a percentage (30%) of
        /// the pane that is divided.
        #[arg(short = 'l')]
        size: Option<String>,

        /// Size of the new pane as a percentage. tmux's older spelling of -l.
        #[arg(short = 'p')]
        percentage: Option<u16>,

        /// Directory the program starts in. Defaults to the current one.
        #[arg(short = 'c', long = "start-directory")]
        start_directory: Option<std::path::PathBuf>,

        /// The pane to divide. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Print where the pane is.
        #[arg(short = 'P')]
        print: bool,

        /// What -P prints, in tmux's format language.
        #[arg(short = 'F')]
        format: Option<String>,

        #[arg(long, action = clap::ArgAction::Help)]
        help: Option<bool>,

        /// Program to run. Defaults to $WMUX_SHELL, else the system's shell (PowerShell on Windows, $SHELL on macOS and Linux).
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// Make a pane the active one of its window.
    #[command(name = "select-pane", alias = "selectp")]
    SelectPane {
        /// The pane to the left of the target.
        #[arg(short = 'L')]
        left: bool,

        /// The pane to the right of the target.
        #[arg(short = 'R')]
        right: bool,

        /// The pane above the target.
        #[arg(short = 'U')]
        up: bool,

        /// The pane below the target.
        #[arg(short = 'D')]
        down: bool,

        /// The pane that was active before.
        #[arg(short = 'l')]
        last: bool,

        /// Pane. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// Make active the pane that was active before.
    #[command(name = "last-pane", alias = "lastp")]
    LastPane {
        /// Window. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// End a pane and its program. A window ends with its last pane.
    #[command(name = "kill-pane", alias = "killp")]
    KillPane {
        /// Pane. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// Trade the pane's place with the pane before it (-U) or after it (-D),
    /// in tmux's order.
    #[command(name = "swap-pane", alias = "swapp")]
    SwapPane {
        /// With the pane before it.
        #[arg(short = 'U')]
        up: bool,

        /// With the pane after it (the default).
        #[arg(short = 'D')]
        down: bool,

        /// Pane. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// Move every pane of a window one place, towards the first (-U, the
    /// default) or the last (-D).
    #[command(name = "rotate-window", alias = "rotatew")]
    RotateWindow {
        /// Towards the first place; the first pane goes to the last.
        #[arg(short = 'U')]
        up: bool,

        /// Towards the last place; the last pane goes to the first.
        #[arg(short = 'D')]
        down: bool,

        /// Window. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// Move a pane's border (-L, -R, -U, -D, by ADJUSTMENT cells), or zoom
    /// the pane to the whole window and back (-Z).
    #[command(name = "resize-pane", alias = "resizep")]
    ResizePane {
        /// Its left border, leftwards.
        #[arg(short = 'L')]
        left: bool,

        /// Rightwards.
        #[arg(short = 'R')]
        right: bool,

        /// Upwards.
        #[arg(short = 'U')]
        up: bool,

        /// Downwards.
        #[arg(short = 'D')]
        down: bool,

        /// Zoom: the pane has the whole window, or gives it back.
        #[arg(short = 'Z')]
        zoom: bool,

        /// Pane. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// How many cells the border moves; tmux's default is one.
        adjustment: Option<u16>,
    },

    /// Lay a window's panes out as one of tmux's presets: even-horizontal,
    /// even-vertical, main-horizontal, main-vertical or tiled.
    #[command(name = "select-layout", alias = "selectl")]
    SelectLayout {
        /// The preset after the one chosen last.
        #[arg(short = 'n')]
        next: bool,

        /// The preset before the one chosen last.
        #[arg(short = 'p')]
        previous: bool,

        /// Window. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// The preset.
        layout: Option<String>,
    },

    /// Read a tmux configuration file into the running server, as tmux's
    /// source-file does: what it binds and sets replaces what was.
    #[command(name = "source-file", alias = "source")]
    SourceFile {
        /// No complaint about a file that does not exist.
        #[arg(short = 'q')]
        quiet: bool,

        /// A session of the server. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// The files, read in order.
        #[arg(required = true)]
        paths: Vec<String>,
    },

    /// Bind a key to a command: the key after the prefix, or with -n the key
    /// on its own. The command is tmux's, several separated by \; (';').
    #[command(name = "bind-key", alias = "bind")]
    BindKey {
        /// Bind the key on its own, without the prefix (tmux's root table).
        #[arg(short = 'n')]
        root: bool,

        /// Accepted for tmux's sake: a key repeats without the prefix in tmux.
        #[arg(short = 'r')]
        repeat: bool,

        /// The key table: prefix (the default) or root.
        #[arg(short = 'T', value_name = "TABLE")]
        table: Option<String>,

        /// The key, as tmux names it: C-a, M-Left, F5, |.
        key: String,

        /// The command it runs.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },

    /// Unbind a key, wmux's own binding of it included.
    #[command(name = "unbind-key", alias = "unbind")]
    UnbindKey {
        /// Every key of the table.
        #[arg(short = 'a')]
        all: bool,

        /// The key on its own, without the prefix (tmux's root table).
        #[arg(short = 'n')]
        root: bool,

        /// No complaint about a key that is not bound.
        #[arg(short = 'q')]
        quiet: bool,

        /// The key table: prefix (the default) or root.
        #[arg(short = 'T', value_name = "TABLE")]
        table: Option<String>,

        /// The key, as tmux names it.
        #[arg(required_unless_present = "all")]
        key: Option<String>,
    },

    /// Set an option of the server, as tmux's set-option does: prefix is
    /// applied, and every other option is kept for when wmux uses it.
    #[command(name = "set-option", alias = "set")]
    SetOption {
        /// Accepted for tmux's sake: wmux's options are the server's.
        #[arg(short = 'g')]
        global: bool,

        /// Unset the option.
        #[arg(short = 'u')]
        unset: bool,

        /// No complaint about an option wmux does not know.
        #[arg(short = 'q')]
        quiet: bool,

        /// The option: prefix, or any of tmux's.
        option: String,

        /// Its value.
        value: Option<String>,
    },

    /// Lay a window's panes out as the preset after the one chosen last.
    #[command(name = "next-layout", alias = "nextl")]
    NextLayout {
        /// Window. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// Lay a window's panes out as the preset before the one chosen last.
    #[command(name = "previous-layout", alias = "prevl")]
    PreviousLayout {
        /// Window. Defaults to the one this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,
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

    /// Set a paste buffer to DATA, tmux's set-buffer: a new buffer, or the
    /// one -b names.
    #[command(name = "set-buffer", alias = "setb")]
    SetBuffer {
        /// The buffer's name. Without it, a new buffer (buffer0, buffer1, ...).
        #[arg(short = 'b')]
        name: Option<String>,

        /// Add DATA to the end of the buffer.
        #[arg(short = 'a')]
        append: bool,

        /// The text.
        #[arg(allow_hyphen_values = true)]
        data: String,
    },

    /// Print a paste buffer, tmux's show-buffer: the newest, or the one -b names.
    #[command(name = "show-buffer", alias = "showb")]
    ShowBuffer {
        #[arg(short = 'b')]
        name: Option<String>,
    },

    /// List the paste buffers, the newest first, tmux's list-buffers.
    #[command(name = "list-buffers", alias = "lsb")]
    ListBuffers {
        /// Each buffer's line: #{buffer_name}, #{buffer_size}, #{buffer_sample}.
        #[arg(short = 'F')]
        format: Option<String>,
    },

    /// Delete a paste buffer, tmux's delete-buffer: the newest, or the one -b names.
    #[command(name = "delete-buffer", alias = "deleteb")]
    DeleteBuffer {
        #[arg(short = 'b')]
        name: Option<String>,
    },

    /// Set a paste buffer from a file, or from standard input for -, tmux's load-buffer.
    #[command(name = "load-buffer", alias = "loadb")]
    LoadBuffer {
        #[arg(short = 'b')]
        name: Option<String>,

        path: String,
    },

    /// Write a paste buffer to a file, or to standard output for -, tmux's save-buffer.
    #[command(name = "save-buffer", alias = "saveb")]
    SaveBuffer {
        /// Add to the end of the file.
        #[arg(short = 'a')]
        append: bool,

        #[arg(short = 'b')]
        name: Option<String>,

        path: String,
    },

    /// Paste a paste buffer into a pane, tmux's paste-buffer: bracketed when
    /// the pane's program asked for that.
    #[command(name = "paste-buffer", alias = "pasteb")]
    PasteBuffer {
        /// The pane. Defaults to the pane this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        #[arg(short = 'b')]
        name: Option<String>,

        /// Delete the buffer after pasting it.
        #[arg(short = 'd')]
        delete: bool,

        /// Accepted for tmux's sake: wmux brackets whenever the program asked.
        #[arg(short = 'p')]
        _bracket: bool,

        /// Accepted for tmux's sake.
        #[arg(short = 'r')]
        _raw: bool,
    },

    /// Wait on a channel until another command signals it, tmux's wait-for:
    /// how scripts wait for each other.
    #[command(name = "wait-for", alias = "wait")]
    WaitFor {
        /// Wake everyone waiting on the channel.
        #[arg(short = 'S', group = "step")]
        signal: bool,

        /// Take the channel's lock, waiting until no one else holds it.
        #[arg(short = 'L', group = "step")]
        lock: bool,

        /// Let the channel's lock go.
        #[arg(short = 'U', group = "step")]
        unlock: bool,

        channel: String,
    },

    /// Run a shell command, tmux's run-shell: its formats (#{pane_id})
    /// expanded for the target pane, its output printed.
    #[command(name = "run-shell")]
    RunShell {
        /// The pane whose formats the command names. Defaults to the pane
        /// this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Start it and return at once.
        #[arg(short = 'b')]
        background: bool,

        /// A tmux command, not a shell command.
        #[arg(short = 'C')]
        tmux_command: bool,

        command: String,
    },

    /// Run one tmux command or another by a shell command's success,
    /// tmux's if-shell.
    #[command(name = "if-shell", alias = "if")]
    IfShell {
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Accepted for tmux's sake: the condition is always waited for.
        #[arg(short = 'b')]
        _background: bool,

        /// The condition is a format: true unless it expands to nothing or 0.
        #[arg(short = 'F')]
        format: bool,

        condition: String,

        /// The tmux command run when the condition holds.
        then: String,

        /// The tmux command run when it does not.
        otherwise: Option<String>,
    },

    /// Print a message in tmux's format language: #{session_name},
    /// #{pane_id}, #{?pane_dead,dead,alive} and the rest.
    #[command(name = "display-message", alias = "display")]
    DisplayMessage {
        /// Session name. Defaults to the session this command runs inside.
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// Print to stdout. Without it the message shows on the status line
        /// of the session's clients, and prints when none is attached.
        #[arg(short = 'p')]
        print: bool,

        /// How long the status line shows it, in milliseconds; tmux's
        /// display-time option (750) by default.
        #[arg(short = 'd')]
        milliseconds: Option<u32>,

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
    #[cfg(windows)]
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
        } => {
            let mode = if legacy {
                server::Mode::Legacy { history }
            } else {
                server::Mode::Pty
            };
            enter_start_directory(start_directory)?;
            let name = create_session(name, detached, cols, rows, mode, command)?;
            if let Some(window_name) = window_name {
                let first = client::tree(&name)?.windows.first().map(|window| window.id);
                client::rename_window(&name, first.unwrap_or_default(), &window_name)?;
            }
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
            print,
            format,
            command,
        } => cmd_new_window(NewWindowArguments {
            name,
            detached,
            start_directory,
            target,
            format: print.then(|| format.unwrap_or_else(|| tmux::NEW_WINDOW_FORMAT.to_string())),
            command,
        }),
        Command::SelectWindow { target } => {
            let place = place(target, target::Kind::Window)?;
            client::select_window(&place.session, place.window().id)
        }
        Command::NextWindow { target } => step_window(target, "+", "no next window"),
        Command::PreviousWindow { target } => step_window(target, "-", "no previous window"),
        Command::LastWindow { target } => step_window(target, "!", "no last window"),
        Command::KillWindow { target } => {
            let place = place(target, target::Kind::Window)?;
            client::kill_window(&place.session, place.window().id)
        }
        Command::RenameWindow { target, name } => {
            let place = place(target, target::Kind::Window)?;
            client::rename_window(&place.session, place.window().id, &name)
        }
        Command::SplitWindow {
            horizontal,
            vertical: _,
            before,
            detached,
            size,
            percentage,
            start_directory,
            target,
            print,
            format,
            help: _,
            command,
        } => cmd_split_window(SplitWindowArguments {
            side_by_side: horizontal,
            before,
            detached,
            size: pane_size(size.as_deref(), percentage)?,
            start_directory,
            target,
            format: print.then(|| format.unwrap_or_else(|| tmux::NEW_WINDOW_FORMAT.to_string())),
            command,
        }),
        Command::SelectPane {
            left,
            right,
            up,
            down,
            last,
            target,
        } => {
            use protocol::PaneStep;
            let place = place(target, target::Kind::Pane)?;
            let steps = [
                (left, PaneStep::Left),
                (right, PaneStep::Right),
                (up, PaneStep::Up),
                (down, PaneStep::Down),
                (last, PaneStep::Last),
            ];
            match steps.iter().find(|(asked, _)| *asked) {
                Some((_, step)) => client::step_pane(&place.session, place.pane().id, *step),
                None => client::select_pane(&place.session, place.pane().id),
            }
        }
        Command::LastPane { target } => {
            let place = place(target, target::Kind::Window)?;
            client::step_pane(&place.session, place.pane().id, protocol::PaneStep::Last)
        }
        Command::KillPane { target } => {
            let place = place(target, target::Kind::Pane)?;
            client::kill_pane(&place.session, place.pane().id)
        }
        Command::SwapPane {
            up,
            down: _,
            target,
        } => {
            let place = place(target, target::Kind::Pane)?;
            let way = if up { "-U" } else { "-D" };
            client::pane_command(&place.session, place.pane().id, &format!("swap-pane {way}"))
        }
        Command::RotateWindow {
            up: _,
            down,
            target,
        } => {
            let place = place(target, target::Kind::Window)?;
            let way = if down { "-D" } else { "-U" };
            client::pane_command(
                &place.session,
                place.pane().id,
                &format!("rotate-window {way}"),
            )
        }
        Command::SelectLayout {
            next,
            previous,
            target,
            layout,
        } => {
            let place = place(target, target::Kind::Window)?;
            let command = match (next, previous, layout) {
                (true, ..) => "next-layout".to_string(),
                (_, true, _) => "previous-layout".to_string(),
                (_, _, Some(layout)) => format!("select-layout {layout}"),
                // tmux's select-layout with no preset lays out the last chosen again.
                _ => "select-layout -n".to_string(),
            };
            client::pane_command(&place.session, place.pane().id, &command)
        }
        Command::NextLayout { target } => {
            let place = place(target, target::Kind::Window)?;
            client::pane_command(&place.session, place.pane().id, "next-layout")
        }
        Command::SourceFile {
            quiet,
            target,
            paths,
        } => {
            let mut words = vec!["source-file".to_string()];
            if quiet {
                words.push("-q".into());
            }
            words.extend(paths);
            server_command(target, &words)
        }
        Command::BindKey {
            root,
            repeat,
            table,
            key,
            command,
        } => {
            let mut words = vec!["bind-key".to_string()];
            words.extend(root.then(|| "-n".to_string()));
            words.extend(repeat.then(|| "-r".to_string()));
            words.extend(
                table
                    .into_iter()
                    .flat_map(|table| ["-T".to_string(), table]),
            );
            words.push(key);
            words.extend(program(command));
            server_command(None, &words)
        }
        Command::UnbindKey {
            all,
            root,
            quiet,
            table,
            key,
        } => {
            let mut words = vec!["unbind-key".to_string()];
            words.extend(all.then(|| "-a".to_string()));
            words.extend(root.then(|| "-n".to_string()));
            words.extend(quiet.then(|| "-q".to_string()));
            words.extend(
                table
                    .into_iter()
                    .flat_map(|table| ["-T".to_string(), table]),
            );
            words.extend(key);
            server_command(None, &words)
        }
        Command::SetOption {
            global,
            unset,
            quiet,
            option,
            value,
        } => {
            let mut words = vec!["set-option".to_string()];
            words.extend(global.then(|| "-g".to_string()));
            words.extend(unset.then(|| "-u".to_string()));
            words.extend(quiet.then(|| "-q".to_string()));
            words.push(option);
            words.extend(value);
            server_command(None, &words)
        }
        Command::PreviousLayout { target } => {
            let place = place(target, target::Kind::Window)?;
            client::pane_command(&place.session, place.pane().id, "previous-layout")
        }
        Command::ResizePane {
            left,
            right,
            up,
            down,
            zoom,
            target,
            adjustment,
        } => {
            let place = place(target, target::Kind::Pane)?;
            let command = if zoom {
                "resize-pane -Z".to_string()
            } else {
                let way = match (left, right, up, down) {
                    (true, ..) => "-L",
                    (_, true, ..) => "-R",
                    (_, _, true, _) => "-U",
                    (.., true) => "-D",
                    _ => anyhow::bail!("resize-pane needs -L, -R, -U, -D or -Z"),
                };
                format!("resize-pane {way} {}", adjustment.unwrap_or(1))
            };
            client::pane_command(&place.session, place.pane().id, &command)
        }
        Command::HasSession { target } => place(Some(target), target::Kind::Session).map(|_| ()),
        Command::SendKeys {
            target,
            literal,
            keys,
        } => client::send_key_events(
            &place(target, target::Kind::Pane)?,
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
            let place = place(target, target::Kind::Pane)?;
            cmd_capture((&place).into(), None, 0, format, scrollback)
        }
        Command::DisplayMessage {
            target,
            print,
            milliseconds,
            message,
        } => {
            let place = place(target, target::Kind::Pane)?;
            let format = message.unwrap_or_else(|| "#S".to_string());
            if print || place.tree.clients == 0 {
                print_formatted(&[place], &format);
                return Ok(());
            }
            let mut words = vec!["display-message".to_string()];
            if let Some(milliseconds) = milliseconds {
                words.extend(["-d".to_string(), milliseconds.to_string()]);
            }
            words.extend(["--".to_string(), format]);
            client::pane_command(&place.session, place.pane().id, &wmux::config::join(&words))
        }
        Command::Key { name, keys } => cmd_key(&name, &keys),
        Command::Resize { name, cols, rows } => cmd_resize(&name, cols, rows),
        Command::Ls { format: None } => cmd_ls(),
        Command::Ls {
            format: Some(format),
        } => {
            for name in session::list_sessions()? {
                print_formatted(
                    &[place(Some(format!("={name}:")), target::Kind::Session)?],
                    &format,
                );
            }
            Ok(())
        }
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
            let mut windows = Vec::new();
            for session in listed_sessions(target, all)? {
                windows.extend(windows_of(&session));
            }
            print_formatted(&windows, &format.unwrap_or(default));
            Ok(())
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
            let windows = if all || session {
                let mut windows = Vec::new();
                for session in listed_sessions(target, all)? {
                    windows.extend(windows_of(&session));
                }
                windows
            } else {
                vec![place(target, target::Kind::Window)?]
            };
            let panes: Vec<target::Place> = windows.iter().flat_map(panes_of).collect();
            print_formatted(&panes, &format.unwrap_or(default));
            Ok(())
        }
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
        Command::KillServer => cmd_kill_server(),
        Command::WaitFor {
            signal,
            lock,
            unlock,
            channel,
        } => {
            let step = match (signal, lock, unlock) {
                (true, _, _) => protocol::WaitStep::Signal,
                (_, true, _) => protocol::WaitStep::Lock,
                (_, _, true) => protocol::WaitStep::Unlock,
                _ => protocol::WaitStep::Wait,
            };
            client::wait_for(&channel, step)
        }
        Command::RunShell {
            target,
            background,
            tmux_command,
            command,
        } => {
            let command = formatted(target.clone(), &command);
            if tmux_command {
                return tmux_commands(target, &command);
            }
            let mut shell = launch::shell_command(&command);
            if background {
                shell
                    .spawn()
                    .with_context(|| format!("can't run {command:?}"))?;
                return Ok(());
            }
            let status = shell
                .status()
                .with_context(|| format!("can't run {command:?}"))?;
            match status.code() {
                Some(0) => Ok(()),
                code => bail!("'{command}' returned {}", code.unwrap_or(-1)),
            }
        }
        Command::IfShell {
            target,
            format,
            condition,
            then,
            otherwise,
            ..
        } => {
            let condition = formatted(target.clone(), &condition);
            let holds = match format {
                true => wmux::format::is_true(&condition),
                false => launch::shell_command(&condition)
                    .stdout(std::process::Stdio::null())
                    .status()
                    .with_context(|| format!("can't run {condition:?}"))?
                    .success(),
            };
            match (holds, otherwise) {
                (true, _) => tmux_commands(target, &then),
                (false, Some(otherwise)) => tmux_commands(target, &otherwise),
                (false, None) => Ok(()),
            }
        }
        Command::SetBuffer { name, append, data } => buffer_done(BufferRequest::Set {
            name,
            text: data,
            append,
        }),
        Command::ShowBuffer { name } => {
            for (_, text) in buffers_of(BufferRequest::Show { name })? {
                print!("{text}");
            }
            Ok(())
        }
        Command::ListBuffers { format } => {
            let format = format.unwrap_or_else(|| wmux::buffers::LIST_FORMAT.to_string());
            for (name, text) in buffers_of(BufferRequest::List)? {
                let buffer = wmux::buffers::Buffer::named(name, text);
                println!("{}", wmux::format::expand(&format, &buffer.variables()));
            }
            Ok(())
        }
        Command::DeleteBuffer { name } => buffer_done(BufferRequest::Delete { name }),
        Command::LoadBuffer { name, path } => {
            let text = match path.as_str() {
                "-" => {
                    let mut text = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
                    text
                }
                path => {
                    std::fs::read_to_string(path).with_context(|| format!("can't read {path}"))?
                }
            };
            buffer_done(BufferRequest::Set {
                name,
                text,
                append: false,
            })
        }
        Command::SaveBuffer { append, name, path } => {
            let text: String = buffers_of(BufferRequest::Show { name })?
                .into_iter()
                .map(|(_, text)| text)
                .collect();
            match path.as_str() {
                "-" => print!("{text}"),
                path => {
                    let mut file = std::fs::OpenOptions::new()
                        .create(true)
                        .write(true)
                        .append(append)
                        .truncate(!append)
                        .open(path)
                        .with_context(|| format!("can't write {path}"))?;
                    std::io::Write::write_all(&mut file, text.as_bytes())?;
                }
            }
            Ok(())
        }
        Command::PasteBuffer {
            target,
            name,
            delete,
            ..
        } => {
            let place = place(target, target::Kind::Pane)?;
            buffer_done(BufferRequest::Paste {
                pane: place.pane().id,
                name,
                delete,
            })
        }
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

/// Runs one of the server's own commands (a configuration file's), through
/// a session of it: the one the target names, else the one this runs inside.
fn server_command(target: Option<String>, words: &[String]) -> Result<()> {
    let place = place(target, target::Kind::Session)?;
    client::pane_command(&place.session, place.pane().id, &wmux::config::join(words))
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

/// The size `split-window` was given for the new pane, by `-l` or `-p`.
fn pane_size(size: Option<&str>, percentage: Option<u16>) -> Result<Option<wmux::layout::Size>> {
    use wmux::layout::Size;
    let number = |text: &str| {
        text.parse::<u16>()
            .map_err(|_| anyhow::anyhow!("size is not a number: {text}"))
    };
    match (size, percentage) {
        (Some(size), _) => match size.strip_suffix('%') {
            Some(percent) => Ok(Some(Size::Percent(number(percent)?))),
            None => Ok(Some(Size::Cells(number(size)?))),
        },
        (None, Some(percent)) => Ok(Some(Size::Percent(percent))),
        (None, None) => Ok(None),
    }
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
