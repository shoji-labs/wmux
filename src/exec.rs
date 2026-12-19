//! Running a tmux command: what `wmux.exe` does for one on its command line,
//! and what the library does inside another program (see
//! `docs/in-process.md`). Nothing here prints, exits, changes the current
//! directory, sets an environment variable or reads stdin: inside another
//! program each of those belongs to the whole process. What a command needs
//! from its caller comes in a [`Context`]; what it produces goes to an
//! [`Output`].

use std::cell::RefCell;
use std::io::Read as _;
use std::path::PathBuf;

use anyhow::{bail, Context as _, Result};

use crate::client::Client;
use crate::commands::{self, CommandError, Handled, Handler as _};
use crate::format::Variables;
use crate::protocol::{self, BufferRequest, ServerMsg};
use crate::{config, console, launch, server, session, target, tmux};

pub use crate::client::Cancel;

/// Default screen for a detached session. A legacy console that cannot be
/// this large (the limit depends on the monitor and console font) is clamped
/// to the largest size Windows allows.
const DETACHED_SIZE: console::Size = console::Size {
    cols: 200,
    rows: 60,
};

/// What a command needs from whoever runs it.
#[derive(Clone, Debug)]
pub struct Context {
    /// The server (`-L`); None: the build's default.
    pub socket: Option<String>,
    /// The session a command with no target acts on (`WMUX_SESSION`).
    pub session: Option<String>,
    /// The pane the command runs in (`TMUX_PANE`).
    pub pane: Option<u32>,
    /// Where new programs start: the caller's location.
    pub directory: PathBuf,
    /// The wmux executable, which starts the server.
    pub program: PathBuf,
    pub cancel: Cancel,
}

impl Context {
    /// This process's: its current directory, its own executable, and
    /// `WMUX_SOCKET`, `WMUX_SESSION` and `TMUX_PANE`.
    pub fn from_process() -> Result<Context> {
        Ok(Context {
            socket: std::env::var(session::SOCKET_ENV).ok(),
            session: session::session_from_environment(),
            pane: session::pane_from_environment(),
            directory: std::env::current_dir().context("can't read the current directory")?,
            program: std::env::current_exe().context("can't find wmux itself")?,
            cancel: Cancel::default(),
        })
    }

    /// The client that asks the server for this context.
    pub fn client(&self) -> Client {
        Client {
            server: session::Server::named(self.socket.as_deref()),
            session: self.session.clone(),
            pane: self.pane,
            cancel: self.cancel.clone(),
        }
    }
}

/// Where a command's results go.
pub trait Output {
    /// Text as it is: a buffer, a captured pane, a usage line.
    fn text(&mut self, text: &str);

    /// One listed session, window, pane or buffer: the format to show it in,
    /// and the variables the format is expanded with.
    fn row(&mut self, format: &str, variables: &Variables);

    /// Attaches the caller's terminal to a session. Only a program that owns
    /// a terminal can.
    fn attach(&mut self, session: &str) -> Result<()> {
        bail!("attaching needs a terminal: run `wmux attach -t {session}`")
    }

    /// What `load-buffer -` reads.
    fn input(&mut self) -> Result<String> {
        bail!("there is no input to read a buffer from")
    }
}

/// Runs one tmux command, given as its words. `--help` after the name
/// describes it.
pub fn execute(words: &[String], context: &Context, output: &mut dyn Output) -> Handled {
    let spec = commands::find(words.first().map_or("", String::as_str))?;
    if words
        .iter()
        .skip(1)
        .take_while(|word| *word != "--")
        .any(|word| word == "--help")
    {
        output.text(&spec.help());
        return Ok(());
    }
    let command = commands::TmuxCommand::parse(words)?;
    let handled = with_executor(context, output, |executor| executor.handle(command));
    // A cancelled request fails however its connection happened to end.
    match handled {
        Err(_) if context.cancel.is_cancelled() => Err(CommandError::Cancelled),
        handled => handled,
    }
}

/// Runs `run` with an executor for `context`, for what the executable does
/// that is no tmux command.
pub fn with_executor<T>(
    context: &Context,
    output: &mut dyn Output,
    run: impl FnOnce(&Executor) -> T,
) -> T {
    let executor = Executor {
        context,
        client: context.client(),
        output: RefCell::new(output),
    };
    run(&executor)
}

/// Runs the tmux commands for a context, its results going to an output.
pub struct Executor<'a> {
    context: &'a Context,
    client: Client,
    output: RefCell<&'a mut dyn Output>,
}

/// What `new` and tmux's new-session ask for.
pub struct NewSessionArguments {
    pub name: Option<String>,
    pub detached: bool,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub mode: server::Mode,
    pub start_directory: Option<PathBuf>,
    pub window_name: Option<String>,
    pub command: Vec<String>,
}

struct SplitWindowArguments {
    side_by_side: bool,
    before: bool,
    detached: bool,
    size: Option<crate::layout::Size>,
    start_directory: Option<std::path::PathBuf>,
    target: Option<String>,
    /// What to print about the new pane, if anything.
    format: Option<String>,
    command: Vec<String>,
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

impl Executor<'_> {
    /// `words` to the server of `place`'s session, for its pane.
    fn forward(&self, place: &target::Place, words: &[String]) -> Handled {
        self.client
            .pane_command(&place.session, place.pane().id, &config::join(words))
            .map_err(failed)
    }
}

impl Executor<'_> {
    fn text(&self, text: &str) {
        self.output.borrow_mut().text(text);
    }

    /// One row for each place, with what that pane, its window and its
    /// session are now.
    fn print_formatted(&self, places: &[target::Place], format: &str) {
        for place in places {
            self.output
                .borrow_mut()
                .row(format, &tmux::variables(place));
        }
    }

    /// Runs `shell` to its end, and kills it and everything it started if
    /// the command is cancelled first.
    fn finish(
        &self,
        shell: &mut std::process::Command,
        line: &str,
    ) -> Result<std::process::ExitStatus, CommandError> {
        const POLL: std::time::Duration = std::time::Duration::from_millis(20);
        // What it prints is the command's output: inside another program the
        // console is not the caller's to write to.
        let (mut child, tree) = crate::platform::process::Tree::spawn(
            shell
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped()),
        )
        .map_err(|why| CommandError::Failed(format!("can't run {line:?}: {why}")))?;
        let printed = [
            child
                .stdout
                .take()
                .map(|out| Box::new(out) as Box<dyn std::io::Read + Send>),
            child
                .stderr
                .take()
                .map(|out| Box::new(out) as Box<dyn std::io::Read + Send>),
        ]
        .map(|stream| {
            std::thread::spawn(move || {
                let mut text = Vec::new();
                if let Some(mut stream) = stream {
                    let _ = stream.read_to_end(&mut text);
                }
                text
            })
        });
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|why| CommandError::Failed(format!("can't wait for {line:?}: {why}")))?
            {
                for reader in printed {
                    let text = reader.join().unwrap_or_default();
                    if !text.is_empty() {
                        self.text(&String::from_utf8_lossy(&text));
                    }
                }
                return Ok(status);
            }
            if self.context.cancel.is_cancelled() {
                // What the shell started too: it would run on, and hold the
                // pipes the readers wait on.
                tree.kill(&mut child);
                let _ = child.wait();
                return Err(CommandError::Cancelled);
            }
            std::thread::sleep(POLL);
        }
    }

    /// Where a new program starts: the caller's directory, or `named` in it.
    fn directory(&self, named: Option<PathBuf>) -> PathBuf {
        match named {
            Some(named) => self.context.directory.join(named),
            None => self.context.directory.clone(),
        }
    }

    /// Creates a session, and attaches to it unless detached.
    pub fn new_session(&self, arguments: NewSessionArguments) -> Result<()> {
        let directory = self.directory(arguments.start_directory);
        if !directory.is_dir() {
            bail!("cannot start in {}", directory.display());
        }
        let name = self.create_session(
            arguments.name,
            arguments.detached,
            arguments.cols,
            arguments.rows,
            arguments.mode,
            directory,
            arguments.command,
        )?;
        if let Some(window_name) = arguments.window_name {
            let first = self
                .client
                .tree(&name)?
                .windows
                .first()
                .map(|window| window.id);
            self.client
                .rename_window(&name, first.unwrap_or_default(), &window_name)?;
        }
        if arguments.detached {
            let created = place(
                &self.client,
                Some(format!("={name}:")),
                target::Kind::Session,
            )?;
            self.print_formatted(&[created], "#{session_name}");
            return Ok(());
        }
        self.output.borrow_mut().attach(&name)
    }

    /// The sessions, as wmux lists them, or each in `format`.
    pub fn list_sessions(&self, format: Option<String>) -> Result<()> {
        let Some(format) = format else {
            return self.list_sessions_plain();
        };
        for name in self.client.server.list_sessions()? {
            self.print_formatted(
                &[place(
                    &self.client,
                    Some(format!("={name}:")),
                    target::Kind::Session,
                )?],
                &format,
            );
        }
        Ok(())
    }

    /// The sessions, as wmux lists them: name, size, state and program.
    fn list_sessions_plain(&self) -> Result<()> {
        let names = self.client.server.list_sessions()?;
        if names.is_empty() {
            self.text("no sessions\n");
            return Ok(());
        }
        for name in names {
            match self.client.query_info(&name) {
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
                    self.text(&format!("{name}\t{cols}x{rows}\t{state}\t{command}\n"));
                }
                // The session went away between listing and querying, or is busy.
                _ => self.text(&format!("{name}\t?\n")),
            }
        }
        Ok(())
    }

    /// Attaches to the session named, or to the only one running.
    pub fn attach(&self, name: Option<String>) -> Result<()> {
        let name = match name {
            Some(name) => name,
            None => {
                let mut names = self.client.server.list_sessions()?;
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
        self.output.borrow_mut().attach(&name)
    }

    /// Ends the session the target names.
    pub fn kill(&self, target: Option<String>) -> Result<()> {
        let name = place(&self.client, target, target::Kind::Session)?.session;
        self.client.kill(&name)?;
        self.text(&format!("[killed {name}]\n"));
        Ok(())
    }

    /// Detaches every client of the session named, or of the current one.
    pub fn detach(&self, name: Option<String>) -> Result<()> {
        let name = session::resolve_target(name, self.client.session.clone())?;
        self.client.detach_clients(&name)?;
        self.text(&format!("[detached {name}]\n"));
        Ok(())
    }

    /// tmux commands (`;` between them) run in turn; a command with no -t of
    /// its own acts on `target`'s session and pane.
    fn run_commands(&self, target: Option<String>, commands: &str) -> Handled {
        let words = tmux::split_command(commands);
        let mut context = self.context.clone();
        if let Ok(place) = place(&self.client, target, target::Kind::Pane) {
            context.pane = Some(place.pane().id);
            context.session = Some(place.session);
        }
        for command in words
            .split(|word| word == ";")
            .filter(|part| !part.is_empty())
        {
            if context.cancel.is_cancelled() {
                return Err(CommandError::Cancelled);
            }
            let mut output = self.output.borrow_mut();
            execute(command, &context, &mut **output)?;
        }
        Ok(())
    }

    fn split_window(&self, arguments: SplitWindowArguments) -> Result<()> {
        let target = place(&self.client, arguments.target, target::Kind::Pane)?;
        // tmux starts the program where the command was run, unless told.
        let directory = self.directory(arguments.start_directory);
        let (_, pane) = self.client.split_window(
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
            let opened = place(
                &self.client,
                Some(format!("={session}:.%{pane}")),
                target::Kind::Pane,
            )?;
            self.print_formatted(&[opened], &format);
        }
        Ok(())
    }

    fn new_window(&self, arguments: NewWindowArguments) -> Result<()> {
        let (session, index) =
            target::resolve_new_window(&arguments.target.unwrap_or_default(), &self.client)
                .map_err(anyhow::Error::msg)?;
        // tmux starts the program where the command was run, unless told.
        let directory = self.directory(arguments.start_directory);
        let (window, _) = self.client.new_window(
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
            let opened = place(
                &self.client,
                Some(format!("={session}:@{window}")),
                target::Kind::Window,
            )?;
            self.print_formatted(&[opened], &format);
        }
        Ok(())
    }

    /// Starts a session's server and returns the session's name once it answers.
    #[allow(clippy::too_many_arguments)]
    fn create_session(
        &self,
        name: Option<String>,
        detached: bool,
        cols: Option<u16>,
        rows: Option<u16>,
        mode: server::Mode,
        directory: std::path::PathBuf,
        command: Vec<String>,
    ) -> Result<String> {
        let name = match name {
            Some(n) => {
                session::validate_name(&n)?;
                n
            }
            None => self.client.server.next_free_name()?,
        };

        if self.client.server.session_exists(&name).unwrap_or(false) {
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
        self.start_in_server(protocol::NewSession {
            name: name.clone(),
            cols,
            rows,
            keep_failed: false,
            // The server has a directory of its own; the program starts in
            // this command's.
            directory: directory.to_string_lossy().into_owned(),
            command,
            legacy: match mode {
                server::Mode::Pty => None,
                server::Mode::Legacy { history } => Some(history),
            },
        })?;
        wait_for_session(&self.client, &name)?;
        Ok(name)
    }

    /// Starts a session in the server, starting the server first when none is
    /// running.
    fn start_in_server(&self, request: protocol::NewSession) -> Result<()> {
        // A server ending with its last session can take a request down with
        // it. The next attempt finds none running and starts a fresh one.
        const ATTEMPTS: u32 = 3;
        let mut unreachable = None;
        for _ in 0..ATTEMPTS {
            launch::ensure_server(&self.client.server, &self.context.program)?;
            match self.client.new_session(request.clone()) {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(refusal)) => bail!("could not start session {:?}: {refusal}", request.name),
                Err(e) => unreachable = Some(e),
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Err(unreachable.expect("at least one attempt was made"))
    }
}

impl commands::Handler for Executor<'_> {
    fn display_message(&self, command: commands::DisplayMessage) -> Handled {
        let place = place(
            &self.client,
            command.target_pane.clone(),
            target::Kind::Pane,
        )
        .map_err(failed)?;
        let format = command.message.unwrap_or_else(|| "#S".to_string());
        // With no client to show it, it prints, as before tmux's -p was needed.
        if command.print || place.tree.clients == 0 {
            self.print_formatted(&[place], &format);
            return Ok(());
        }
        self.forward(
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
        let place = place(
            &self.client,
            command.target_pane.clone(),
            target::Kind::Pane,
        )
        .map_err(failed)?;
        self.forward(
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
        self.client.wait_for(&command.name, step).map_err(failed)
    }

    fn run_shell(&self, command: commands::RunShell) -> Handled {
        let Some(program) = command.shell_command else {
            return Err(CommandError::Failed("run-shell needs a command".into()));
        };
        let line = std::iter::once(program)
            .chain(command.argument)
            .collect::<Vec<_>>()
            .join(" ");
        let line = formatted(&self.client, command.target_pane.clone(), &line);
        if command.tmux_command {
            return self.run_commands(command.target_pane, &line);
        }
        let mut shell = launch::shell_command(&line);
        shell.current_dir(&self.context.directory);
        if command.background {
            shell
                .spawn()
                .map_err(|why| CommandError::Failed(format!("can't run {line:?}: {why}")))?;
            return Ok(());
        }
        let status = self.finish(&mut shell, &line)?;
        match status.code() {
            Some(0) => Ok(()),
            code => Err(CommandError::Failed(format!(
                "'{line}' returned {}",
                code.unwrap_or(-1)
            ))),
        }
    }

    fn if_shell(&self, command: commands::IfShell) -> Handled {
        let condition = formatted(
            &self.client,
            command.target_pane.clone(),
            &command.condition,
        );
        let holds = match command.format {
            true => crate::format::is_true(&condition),
            false => self
                .finish(
                    launch::shell_command(&condition)
                        .current_dir(&self.context.directory)
                        .stdout(std::process::Stdio::null()),
                    &condition,
                )?
                .success(),
        };
        let chosen = match holds {
            true => Some(command.then),
            false => command.otherwise,
        };
        match chosen {
            Some(chosen) => self.run_commands(command.target_pane, &chosen),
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
        self.new_session(NewSessionArguments {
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
                place(&self.client, Some(target), target::Kind::Session)
                    .map_err(failed)?
                    .session,
            ),
            None => None,
        };
        self.attach(named).map_err(failed)
    }

    fn kill_session(&self, command: commands::KillSession) -> Handled {
        self.kill(command.target_session).map_err(failed)
    }

    fn detach_client(&self, command: commands::DetachClient) -> Handled {
        self.detach(command.target_session).map_err(failed)
    }

    fn kill_server(&self, _: commands::KillServer) -> Handled {
        kill_server(&self.client).map_err(failed)
    }

    fn list_sessions(&self, command: commands::ListSessions) -> Handled {
        self.list_sessions(command.format).map_err(failed)
    }

    fn has_session(&self, command: commands::HasSession) -> Handled {
        place(&self.client, command.target_session, target::Kind::Session)
            .map(|_| ())
            .map_err(failed)
    }

    fn new_window(&self, command: commands::NewWindow) -> Handled {
        self.new_window(NewWindowArguments {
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
        self.split_window(SplitWindowArguments {
            side_by_side: command.horizontal,
            before: command.before,
            detached: command.detached,
            size: crate::layout::Size::parse(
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
            return step_window(&self.client, command.target_window, step, none).map_err(failed);
        }
        let place =
            place(&self.client, command.target_window, target::Kind::Window).map_err(failed)?;
        self.client
            .select_window(&place.session, place.window().id)
            .map_err(failed)
    }

    fn next_window(&self, command: commands::NextWindow) -> Handled {
        step_window(&self.client, command.target_session, "+", "no next window").map_err(failed)
    }

    fn previous_window(&self, command: commands::PreviousWindow) -> Handled {
        step_window(
            &self.client,
            command.target_session,
            "-",
            "no previous window",
        )
        .map_err(failed)
    }

    fn last_window(&self, command: commands::LastWindow) -> Handled {
        step_window(&self.client, command.target_session, "!", "no last window").map_err(failed)
    }

    fn kill_window(&self, command: commands::KillWindow) -> Handled {
        let place =
            place(&self.client, command.target_window, target::Kind::Window).map_err(failed)?;
        self.client
            .kill_window(&place.session, place.window().id)
            .map_err(failed)
    }

    fn rename_window(&self, command: commands::RenameWindow) -> Handled {
        let place =
            place(&self.client, command.target_window, target::Kind::Window).map_err(failed)?;
        self.client
            .rename_window(&place.session, place.window().id, &command.new_name)
            .map_err(failed)
    }

    fn select_pane(&self, command: commands::SelectPane) -> Handled {
        use protocol::PaneStep;
        let place = place(&self.client, command.target_pane, target::Kind::Pane).map_err(failed)?;
        let steps = [
            (command.left, PaneStep::Left),
            (command.right, PaneStep::Right),
            (command.up, PaneStep::Up),
            (command.down, PaneStep::Down),
            (command.last, PaneStep::Last),
        ];
        match steps.iter().find(|(asked, _)| *asked) {
            Some((_, step)) => self
                .client
                .step_pane(&place.session, place.pane().id, *step),
            None => self.client.select_pane(&place.session, place.pane().id),
        }
        .map_err(failed)
    }

    fn last_pane(&self, command: commands::LastPane) -> Handled {
        let place =
            place(&self.client, command.target_window, target::Kind::Window).map_err(failed)?;
        self.client
            .step_pane(&place.session, place.pane().id, protocol::PaneStep::Last)
            .map_err(failed)
    }

    fn kill_pane(&self, command: commands::KillPane) -> Handled {
        let place = place(&self.client, command.target_pane, target::Kind::Pane).map_err(failed)?;
        self.client
            .kill_pane(&place.session, place.pane().id)
            .map_err(failed)
    }

    fn swap_pane(&self, command: commands::SwapPane) -> Handled {
        let place =
            place(&self.client, command.dst_pane.clone(), target::Kind::Pane).map_err(failed)?;
        self.forward(
            &place,
            &commands::SwapPane {
                dst_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn rotate_window(&self, command: commands::RotateWindow) -> Handled {
        let place = place(
            &self.client,
            command.target_window.clone(),
            target::Kind::Window,
        )
        .map_err(failed)?;
        self.forward(
            &place,
            &commands::RotateWindow {
                target_window: None,
                ..command
            }
            .to_words(),
        )
    }

    fn resize_pane(&self, command: commands::ResizePane) -> Handled {
        let place = place(
            &self.client,
            command.target_pane.clone(),
            target::Kind::Pane,
        )
        .map_err(failed)?;
        self.forward(
            &place,
            &commands::ResizePane {
                target_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn select_layout(&self, command: commands::SelectLayout) -> Handled {
        let place = place(
            &self.client,
            command.target_pane.clone(),
            target::Kind::Window,
        )
        .map_err(failed)?;
        self.forward(
            &place,
            &commands::SelectLayout {
                target_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn next_layout(&self, command: commands::NextLayout) -> Handled {
        let place = place(
            &self.client,
            command.target_window.clone(),
            target::Kind::Window,
        )
        .map_err(failed)?;
        self.forward(
            &place,
            &commands::NextLayout {
                target_window: None,
            }
            .to_words(),
        )
    }

    fn previous_layout(&self, command: commands::PreviousLayout) -> Handled {
        let place = place(
            &self.client,
            command.target_window.clone(),
            target::Kind::Window,
        )
        .map_err(failed)?;
        self.forward(
            &place,
            &commands::PreviousLayout {
                target_window: None,
            }
            .to_words(),
        )
    }

    fn source_file(&self, command: commands::SourceFile) -> Handled {
        let place = place(
            &self.client,
            command.target_pane.clone(),
            target::Kind::Session,
        )
        .map_err(failed)?;
        self.forward(
            &place,
            &commands::SourceFile {
                target_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn bind_key(&self, command: commands::BindKey) -> Handled {
        let place = place(&self.client, None, target::Kind::Session).map_err(failed)?;
        // One argument holding a whole command, as a shell passes it, is split.
        let words = program_of(command.command, command.argument);
        let (first, rest) = match words.split_first() {
            Some((first, rest)) => (Some(first.clone()), rest.to_vec()),
            None => (None, Vec::new()),
        };
        self.forward(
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
        let place = place(&self.client, None, target::Kind::Session).map_err(failed)?;
        self.forward(&place, &command.to_words())
    }

    fn set_option(&self, command: commands::SetOption) -> Handled {
        let place = place(&self.client, None, target::Kind::Session).map_err(failed)?;
        self.forward(
            &place,
            &commands::SetOption {
                target_pane: None,
                ..command
            }
            .to_words(),
        )
    }

    fn set_window_option(&self, command: commands::SetWindowOption) -> Handled {
        let place = place(&self.client, None, target::Kind::Session).map_err(failed)?;
        self.forward(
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
        for session in
            listed_sessions(&self.client, command.target_session, command.all).map_err(failed)?
        {
            windows.extend(windows_of(&self.client, &session));
        }
        self.print_formatted(&windows, &command.format.unwrap_or(default));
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
            for session in
                listed_sessions(&self.client, command.target_window, command.all).map_err(failed)?
            {
                windows.extend(windows_of(&self.client, &session));
            }
            windows
        } else {
            vec![place(&self.client, command.target_window, target::Kind::Window).map_err(failed)?]
        };
        let panes: Vec<target::Place> = windows.iter().flat_map(panes_of).collect();
        self.print_formatted(&panes, &command.format.unwrap_or(default));
        Ok(())
    }

    fn send_keys(&self, command: commands::SendKeys) -> Handled {
        let place = place(&self.client, command.target_pane, target::Kind::Pane).map_err(failed)?;
        self.client
            .send_key_events(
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
        let place = place(&self.client, command.target_pane, target::Kind::Pane).map_err(failed)?;
        let screen = match (command.escapes, scrollback) {
            (false, 0) => self.client.capture(&place),
            (false, _) => self
                .client
                .snapshot(&place, scrollback)
                .map(|screen| screen.to_text()),
            (true, _) => self
                .client
                .snapshot(&place, scrollback)
                .map(|screen| screen.to_ansi()),
        }
        .map_err(failed)?;
        self.text(&format!("{screen}\n"));
        Ok(())
    }

    fn set_buffer(&self, command: commands::SetBuffer) -> Handled {
        let text = command
            .data
            .ok_or_else(|| CommandError::Failed("no data specified".into()))?;
        buffer_done(
            &self.client,
            BufferRequest::Set {
                name: command.buffer_name,
                text,
                append: command.append,
            },
        )
        .map_err(failed)
    }

    fn show_buffer(&self, command: commands::ShowBuffer) -> Handled {
        for (_, text) in buffers_of(
            &self.client,
            BufferRequest::Show {
                name: command.buffer_name,
            },
        )
        .map_err(failed)?
        {
            self.text(&text);
        }
        Ok(())
    }

    fn list_buffers(&self, command: commands::ListBuffers) -> Handled {
        let format = command
            .format
            .unwrap_or_else(|| crate::buffers::LIST_FORMAT.to_string());
        for (name, text) in buffers_of(&self.client, BufferRequest::List).map_err(failed)? {
            let buffer = crate::buffers::Buffer::named(name, text);
            self.output.borrow_mut().row(&format, &buffer.variables());
        }
        Ok(())
    }

    fn delete_buffer(&self, command: commands::DeleteBuffer) -> Handled {
        buffer_done(
            &self.client,
            BufferRequest::Delete {
                name: command.buffer_name,
            },
        )
        .map_err(failed)
    }

    fn load_buffer(&self, command: commands::LoadBuffer) -> Handled {
        let text = match command.path.as_str() {
            "-" => self.output.borrow_mut().input().map_err(failed)?,
            path => std::fs::read_to_string(path)
                .map_err(|why| CommandError::Failed(format!("can't read {path}: {why}")))?,
        };
        buffer_done(
            &self.client,
            BufferRequest::Set {
                name: command.buffer_name,
                text,
                append: false,
            },
        )
        .map_err(failed)
    }

    fn save_buffer(&self, command: commands::SaveBuffer) -> Handled {
        let text: String = buffers_of(
            &self.client,
            BufferRequest::Show {
                name: command.buffer_name,
            },
        )
        .map_err(failed)?
        .into_iter()
        .map(|(_, text)| text)
        .collect();
        match command.path.as_str() {
            "-" => self.text(&text),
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
                self.text(&format!("{}\n", spec.usage_with_alias()));
            }
        }
        Ok(())
    }
}

fn failed(why: anyhow::Error) -> CommandError {
    CommandError::Failed(format!("{why:#}"))
}

/// A command's program: the words after its flags.
fn program_of(shell_command: Option<String>, argument: Vec<String>) -> Vec<String> {
    program(shell_command.into_iter().chain(argument).collect())
}

/// `text` with its formats expanded for the target pane, when there is one
/// to name; as it is otherwise.
fn formatted(client: &Client, target: Option<String>, text: &str) -> String {
    match place(client, target, target::Kind::Pane) {
        Ok(place) => crate::format::expand(text, &tmux::variables(&place)),
        Err(_) => text.to_string(),
    }
}

/// A buffer command whose reply says only that it was carried out.
fn buffer_done(client: &Client, request: BufferRequest) -> Result<()> {
    client.buffer(request).map(|_| ())
}

/// The buffers a buffer command answered with: each name and text.
fn buffers_of(client: &Client, request: BufferRequest) -> Result<Vec<(String, String)>> {
    match client.buffer(request)? {
        ServerMsg::Buffers(buffers) => Ok(buffers),
        other => bail!("unexpected reply to a buffer command: {other:?}"),
    }
}

fn kill_server(client: &Client) -> Result<()> {
    if client.server.running()? {
        client.kill_server()?;
    }
    // Sessions that live in processes of their own.
    for name in client.server.list_sessions()? {
        let _ = client.kill(&name);
    }
    Ok(())
}

/// What a command acts on: what its target names, else the pane it runs
/// inside, else the only session running.
pub fn place(client: &Client, target: Option<String>, kind: target::Kind) -> Result<target::Place> {
    target::resolve(&target.unwrap_or_default(), kind, client).map_err(anyhow::Error::msg)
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
fn listed_sessions(client: &Client, target: Option<String>, all: bool) -> Result<Vec<String>> {
    if all {
        return client.server.list_sessions();
    }
    Ok(vec![place(client, target, target::Kind::Session)?.session])
}

/// Each window of a session, at its active pane. None for a session that
/// went away since it was listed.
fn windows_of(client: &Client, session: &str) -> Vec<target::Place> {
    let Ok(first) = place(client, Some(format!("={session}:^")), target::Kind::Window) else {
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

/// Makes the window `step` names (`+`, `-`, `!`) the current one of the
/// target's session. `none` is what tmux says when there is no such window.
fn step_window(client: &Client, target: Option<String>, step: &str, none: &str) -> Result<()> {
    let from = place(client, target, target::Kind::Session)?;
    let to = place(
        client,
        Some(format!("={}:{step}", from.session)),
        target::Kind::Window,
    )
    .map_err(|_| anyhow::anyhow!("{none}"))?;
    if to.window().id == from.window().id {
        bail!("{none}");
    }
    client.select_window(&to.session, to.window().id)
}

/// Polls until the server publishes its pipe, so `new` never races `attach`.
fn wait_for_session(client: &Client, name: &str) -> Result<()> {
    let deadline = std::time::Instant::now() + launch::SERVER_START_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if client.cancel.is_cancelled() {
            bail!("cancelled");
        }
        if client.server.session_exists(name).unwrap_or(false) {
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
