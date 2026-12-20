//! The attaching client.
//!
//! The client is deliberately dumb: it owns no session state and touches no
//! console. It connects to the pipe, and ShojiTty's console relay
//! ([`crate::client_ui`]) announces its terminal's size, shows what the server
//! draws and sends back what is typed, until the user detaches or the
//! session ends.
//!
//! Because the relay speaks VT to the console it runs in, it works anywhere a
//! console works: Windows Terminal, the VS Code terminal, or an OpenSSH
//! session from another machine.

use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::client_ui;
use crate::console;
use crate::pipe::PipeConn;
use crate::protocol::{ClientMsg, ServerMsg, Tree};
use crate::session;

/// Default prefix key: Ctrl-B (0x02), matching tmux.
///
/// PSReadLine binds Ctrl-B to backward-char, so inside a session you reach the
/// literal keystroke the same way tmux users already do: press the prefix
/// twice. `WMUX_PREFIX` overrides the binding for anyone who would rather not
/// give up Ctrl-B.
pub const DEFAULT_PREFIX: u8 = 0x02;

/// Resolves the prefix key, honouring `WMUX_PREFIX`.
///
/// Accepts a caret form (`^B`, `^\`) or a bare control character. Anything
/// unparseable falls back to the default rather than failing an attach.
pub fn configured_prefix() -> u8 {
    match std::env::var("WMUX_PREFIX") {
        Ok(raw) => parse_prefix(&raw).unwrap_or(DEFAULT_PREFIX),
        Err(_) => DEFAULT_PREFIX,
    }
}

/// Parses a prefix specification such as `^B` into its control byte.
pub fn parse_prefix(raw: &str) -> Option<u8> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    match bytes {
        // Caret notation: ^A..^_ maps to 0x01..0x1F.
        [b'^', c] => {
            let upper = c.to_ascii_uppercase();
            if (b'@'..=b'_').contains(&upper) {
                Some(upper - b'@')
            } else {
                None
            }
        }
        // A single literal control byte.
        [c] if *c < 0x20 => Some(*c),
        _ => None,
    }
}

/// How a completed attach ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The user pressed the detach key; the session is still running.
    Detached,
    /// The session's child process exited with this code.
    Exited(i32),
}

/// Asks a running request to stop, from any thread: it hangs up the
/// connections the request has open, which ends a read that is waiting on
/// the server (`wait-for`, a session starting).
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<CancelState>);

#[derive(Debug, Default)]
struct CancelState {
    cancelled: AtomicBool,
    connections: Mutex<Vec<Weak<PipeConn>>>,
}

impl Cancel {
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
        for connection in self.0.connections.lock().unwrap().drain(..) {
            if let Some(connection) = connection.upgrade() {
                connection.hang_up();
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    /// Hangs `connection` up when cancelled, and at once if it already is.
    fn watch(&self, connection: &Arc<PipeConn>) {
        let mut connections = self.0.connections.lock().unwrap();
        connections.retain(|watched| watched.strong_count() > 0);
        connections.push(Arc::downgrade(connection));
        if self.is_cancelled() {
            connection.hang_up();
        }
    }
}

/// Who asks: the server to ask, the session and pane a request with no
/// target is for, and what cancels it. Nothing here is read from the
/// process; [`Client::from_environment`] is what the executable uses.
#[derive(Clone, Debug)]
pub struct Client {
    pub server: session::Server,
    /// The session a command with no target acts on.
    pub session: Option<String>,
    /// The pane a command runs in.
    pub pane: Option<u32>,
    pub cancel: Cancel,
}

impl Client {
    /// A client of `server` that is in no session.
    pub fn of(server: session::Server) -> Client {
        Client {
            server,
            session: None,
            pane: None,
            cancel: Cancel::default(),
        }
    }

    /// This process's: `WMUX_SOCKET`, `WMUX_SESSION` and `TMUX_PANE`.
    pub fn from_environment() -> Client {
        Client {
            session: session::session_from_environment(),
            pane: session::pane_from_environment(),
            ..Client::of(session::Server::from_environment())
        }
    }

    /// A connection to `path`, hung up if the request is cancelled.
    fn connect(&self, path: &str) -> Result<Arc<PipeConn>> {
        let connection = Arc::new(PipeConn::connect(path)?);
        self.cancel.watch(&connection);
        Ok(connection)
    }

    /// A connection to the session whose requests are for the pane.
    fn open(&self, to: PaneRef) -> Result<Arc<PipeConn>> {
        let path = self.server.pipe_path(to.session)?;
        let connection = self
            .connect(&path)
            .with_context(|| format!("no session named {:?} is running", to.session))?;
        if let Some(pane) = to.pane {
            ClientMsg::Pane(pane).write_to(&mut &*connection)?;
        }
        Ok(connection)
    }

    /// Attaches to a running session and blocks until detach or session exit.
    ///
    /// The client only carries bytes: ShojiTty reads and writes the terminal
    /// ([`crate::client_ui`]); what the server's UI draws goes to it, and what
    /// it sends (keys, mouse, answers, its size) goes to the UI, which decides
    /// what each key does.
    pub fn attach(&self, name: &str) -> Result<Outcome> {
        let conn = self.open(PaneRef::from(name))?;
        let session = Attached {
            conn,
            shown: Mutex::new(Vec::new()),
            attached: Mutex::new(false),
            ended: Mutex::new(None),
        };
        client_ui::relay(&session, client_ui::options::ATTACHED)?;
        let ended = session.ended.lock().unwrap().take();
        match ended {
            Some(Ok(outcome)) => Ok(outcome),
            Some(Err(refused)) => anyhow::bail!("{refused}"),
            // The relay ends only once the session has: never without a reason.
            None => Ok(Outcome::Detached),
        }
    }

    /// Asks the running server to start a session, and returns once it has.
    ///
    /// The outer error is a server that could not be asked, which is worth
    /// another try with a fresh one; the inner is the server's refusal.
    pub fn new_session(&self, request: crate::protocol::NewSession) -> Result<Result<(), String>> {
        match self.ask_server(ClientMsg::NewSession(request))? {
            ServerMsg::Done => Ok(Ok(())),
            ServerMsg::Error(msg) => Ok(Err(msg)),
            other => anyhow::bail!("unexpected reply to new-session: {other:?}"),
        }
    }

    /// Asks the running server to end every session it holds, and itself.
    pub fn kill_server(&self) -> Result<()> {
        match self.ask_server(ClientMsg::KillServer)? {
            ServerMsg::Done => Ok(()),
            ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
            other => anyhow::bail!("unexpected reply to kill-server: {other:?}"),
        }
    }

    /// Asks the server to carry out a tmux buffer command; its refusal is the
    /// error.
    pub fn buffer(&self, request: crate::protocol::BufferRequest) -> Result<ServerMsg> {
        match self.ask_server(ClientMsg::Buffer(request))? {
            ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
            reply => Ok(reply),
        }
    }

    /// tmux's wait-for: returns once the server has done it (for a wait, once
    /// the channel is signalled; for a lock, once it is held).
    pub fn wait_for(&self, channel: &str, step: crate::protocol::WaitStep) -> Result<()> {
        match self.ask_server(ClientMsg::WaitFor {
            channel: channel.to_string(),
            step,
        })? {
            ServerMsg::Done => Ok(()),
            ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
            other => anyhow::bail!("unexpected reply to wait-for: {other:?}"),
        }
    }

    /// One request made of the server itself, and its reply.
    fn ask_server(&self, request: ClientMsg) -> Result<ServerMsg> {
        let conn = self
            .connect(&self.server.server_pipe_path()?)
            .context("the wmux server is not running")?;
        request
            .write_to(&mut &*conn)
            .map_err(|error| self.explained(error))?;
        ServerMsg::read_from(&mut &*conn)
            .map_err(|error| self.explained(error))
            .context("the wmux server did not answer")
    }

    /// The protocol the running server speaks: None when no server runs, and 0
    /// for a server older than [`crate::protocol::PROTOCOL`].
    pub fn server_protocol(&self) -> Option<u32> {
        let conn = self.connect(&self.server.server_pipe_path().ok()?).ok()?;
        ClientMsg::Version.write_to(&mut &*conn).ok()?;
        match ServerMsg::read_from(&mut &*conn) {
            Ok(ServerMsg::Version(protocol)) => Some(protocol),
            _ => Some(0),
        }
    }

    /// `error`, with the protocol mismatch that explains it when there is one.
    /// Asked only after a request failed, so a server of the same wmux costs
    /// nothing, and one of an older wmux keeps serving what it still can.
    fn explained(&self, error: impl Into<anyhow::Error>) -> anyhow::Error {
        let error = error.into();
        match protocol_mismatch(self.server_protocol()) {
            Some(why) => error.context(why),
            None => error,
        }
    }

    /// One request made of a session, and its reply.
    fn ask_session(&self, name: &str, request: ClientMsg) -> Result<ServerMsg> {
        let conn = self.open(PaneRef::from(name))?;
        request
            .write_to(&mut &*conn)
            .map_err(|error| self.explained(error))?;
        ServerMsg::read_from(&mut &*conn)
            .map_err(|error| self.explained(error))
            .with_context(|| format!("session {name:?} did not answer"))
    }

    /// A session's windows and panes. A server from before windows does not
    /// know the request and hangs up; what it holds is one window with one pane.
    pub fn tree(&self, name: &str) -> Result<Tree> {
        if let Ok(ServerMsg::Tree(tree)) = self.ask_session(name, ClientMsg::Tree) {
            return Ok(tree);
        }
        match self.query_info(name)? {
            ServerMsg::InfoReply {
                cols,
                rows,
                clients,
                exited,
                command,
                ids,
            } => Ok(Tree::of_one_pane(
                ids,
                clients,
                crate::tmux::window_name(&command),
                crate::protocol::PaneFacts {
                    id: ids.pane,
                    cols,
                    rows,
                    exited,
                    command,
                    active: true,
                    ..Default::default()
                },
            )),
            other => anyhow::bail!("session {name:?} did not say what it holds: {other:?}"),
        }
    }

    /// Opens a window in a session and returns its id and its pane's.
    pub fn new_window(
        &self,
        name: &str,
        request: crate::protocol::NewWindow,
    ) -> Result<(u32, u32)> {
        match self.ask_session(name, ClientMsg::NewWindow(request))? {
            ServerMsg::Opened { window, pane } => Ok((window, pane)),
            ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
            other => anyhow::bail!("unexpected reply to new-window: {other:?}"),
        }
    }

    /// Makes the window with this id its session's current one.
    pub fn select_window(&self, name: &str, window: u32) -> Result<()> {
        done(self.ask_session(name, ClientMsg::SelectWindow(window))?)
    }

    /// Ends the window with this id, and its program.
    pub fn kill_window(&self, name: &str, window: u32) -> Result<()> {
        done(self.ask_session(name, ClientMsg::KillWindow(window))?)
    }

    pub fn rename_window(&self, name: &str, window: u32, new_name: &str) -> Result<()> {
        let request = ClientMsg::RenameWindow {
            window,
            name: new_name.to_string(),
        };
        done(self.ask_session(name, request)?)
    }

    /// Divides a pane of a session in two and returns the ids of the window and
    /// of the new pane.
    pub fn split_window(
        &self,
        name: &str,
        request: crate::protocol::SplitWindow,
    ) -> Result<(u32, u32)> {
        match self.ask_session(name, ClientMsg::SplitWindow(request))? {
            ServerMsg::Opened { window, pane } => Ok((window, pane)),
            ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
            other => anyhow::bail!("unexpected reply to split-window: {other:?}"),
        }
    }

    /// Makes the pane with this id the active one of its window.
    pub fn select_pane(&self, name: &str, pane: u32) -> Result<()> {
        done(self.ask_session(name, ClientMsg::SelectPane(pane))?)
    }

    /// Makes active the pane a step from the one with this id leads to.
    pub fn step_pane(&self, name: &str, pane: u32, step: crate::protocol::PaneStep) -> Result<()> {
        done(self.ask_session(name, ClientMsg::StepPane { pane, step })?)
    }

    /// Ends the pane with this id, and its program.
    pub fn kill_pane(&self, name: &str, pane: u32) -> Result<()> {
        done(self.ask_session(name, ClientMsg::KillPane(pane))?)
    }

    /// Runs a tmux command (`swap-pane -D`, `rotate-window`, `resize-pane -Z`)
    /// for a pane, as a key binding runs it for the active one.
    pub fn pane_command(&self, name: &str, pane: u32, command: &str) -> Result<()> {
        done(self.ask_session(
            name,
            ClientMsg::PaneCommand {
                pane,
                command: command.to_string(),
            },
        )?)
    }

    /// Opens a short-lived connection just to ask a pane about itself.
    pub fn query_info<'a>(&self, to: impl Into<PaneRef<'a>>) -> Result<ServerMsg> {
        let conn = self.open(to.into())?;
        ClientMsg::Info.write_to(&mut &*conn)?;
        ServerMsg::read_from(&mut &*conn).context("session did not answer the info request")
    }

    /// The process ids of the clients attached to a session, oldest first.
    ///
    /// Each is a `wmux` process running in the terminal that shows the session.
    /// A server from before this request existed closes the connection instead of
    /// answering, which is reported as an error like any other.
    pub fn attached_pids(&self, name: &str) -> Result<Vec<u32>> {
        let conn = self.open(PaneRef::from(name))?;
        ClientMsg::Clients.write_to(&mut &*conn)?;
        match ServerMsg::read_from(&mut &*conn).context("session did not list its clients")? {
            ServerMsg::ClientsReply(pids) => Ok(pids),
            other => anyhow::bail!("unexpected reply to the clients request: {other:?}"),
        }
    }

    /// Sends literal input to a session without attaching.
    ///
    /// The call round-trips a capture afterwards, so it returns only once the
    /// server has actually consumed the bytes and written them to the pty. Without
    /// that handshake a caller that exits immediately could close the pipe before
    /// the input was read.
    pub fn send_keys<'a>(&self, to: impl Into<PaneRef<'a>>, keys: &str) -> Result<()> {
        let conn = self.open(to.into())?;
        ClientMsg::Input(keys.as_bytes().to_vec()).write_to(&mut &*conn)?;
        ClientMsg::Capture.write_to(&mut &*conn)?;
        match ServerMsg::read_from(&mut &*conn)? {
            ServerMsg::CaptureReply(_) => Ok(()),
            other => anyhow::bail!("unexpected reply to send: {other:?}"),
        }
    }

    /// Sends named keypresses. Like [`send_keys`], returns only once the server
    /// has delivered them; for a legacy session that means the program has read
    /// each one, or a per-key timeout passed.
    pub fn send_key_events<'a>(
        &self,
        to: impl Into<PaneRef<'a>>,
        keys: &[crate::keys::Key],
    ) -> Result<()> {
        let conn = self.open(to.into())?;
        ClientMsg::Keys(keys.to_vec()).write_to(&mut &*conn)?;
        ClientMsg::Capture.write_to(&mut &*conn)?;
        match ServerMsg::read_from(&mut &*conn)? {
            ServerMsg::CaptureReply(_) => Ok(()),
            other => anyhow::bail!("unexpected reply to key: {other:?}"),
        }
    }

    /// Reads the screen with attributes, plus up to `scrollback` rows of history.
    pub fn snapshot<'a>(
        &self,
        to: impl Into<PaneRef<'a>>,
        scrollback: u32,
    ) -> Result<crate::snapshot::Snapshot> {
        let conn = self.open(to.into())?;
        ClientMsg::Snapshot { scrollback }.write_to(&mut &*conn)?;
        match ServerMsg::read_from(&mut &*conn)? {
            ServerMsg::Snapshot(snap) => Ok(snap),
            ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
            other => anyhow::bail!("unexpected reply to snapshot: {other:?}"),
        }
    }

    /// Resizes a session without attaching and returns the size it ended up as.
    ///
    /// The result can differ from the request: a legacy console cannot exceed
    /// the largest window the screen and font allow, and an attached client
    /// resizes the session to its own terminal.
    pub fn resize(&self, name: &str, cols: u16, rows: u16) -> Result<(u16, u16)> {
        let conn = self.open(PaneRef::from(name))?;
        ClientMsg::Resize { cols, rows }.write_to(&mut &*conn)?;
        ClientMsg::Info.write_to(&mut &*conn)?;
        match ServerMsg::read_from(&mut &*conn)? {
            ServerMsg::InfoReply { cols, rows, .. } => Ok((cols, rows)),
            other => anyhow::bail!("unexpected reply to resize: {other:?}"),
        }
    }

    /// Reads back the session's visible screen as plain text.
    pub fn capture<'a>(&self, to: impl Into<PaneRef<'a>>) -> Result<String> {
        let conn = self.open(to.into())?;
        ClientMsg::Capture.write_to(&mut &*conn)?;
        match ServerMsg::read_from(&mut &*conn)? {
            ServerMsg::CaptureReply(text) => Ok(text),
            other => anyhow::bail!("unexpected reply to capture: {other:?}"),
        }
    }

    /// Polls `capture` until `needle` appears on screen or the deadline passes.
    ///
    /// Automation needs this: after sending a command there is no signal that the
    /// shell has finished with it, and sleeping a guessed interval is both slower
    /// and less reliable than waiting for the output to show up.
    pub fn capture_wait<'a>(
        &self,
        to: impl Into<PaneRef<'a>>,
        needle: &str,
        timeout: std::time::Duration,
    ) -> Result<String> {
        let to = to.into();
        let deadline = std::time::Instant::now() + timeout;
        let mut last = String::new();
        while std::time::Instant::now() < deadline {
            if self.cancel.is_cancelled() {
                anyhow::bail!("cancelled");
            }
            last = self.capture(to)?;
            if last.contains(needle) {
                return Ok(last);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        anyhow::bail!("{needle:?} did not appear within {timeout:?}; screen was:\n{last}")
    }

    /// Detaches every client attached to a session, from outside it.
    ///
    /// The escape hatch for when the prefix key cannot be used: swallowed by the
    /// terminal emulator, remapped, or simply not working. Run it from any other
    /// terminal and the attached client returns to its shell.
    pub fn detach_clients(&self, name: &str) -> Result<()> {
        let conn = self.open(PaneRef::from(name))?;
        ClientMsg::DetachClients.write_to(&mut &*conn)?;
        // Round-trip so we return only once the server has acted on it.
        ClientMsg::Capture.write_to(&mut &*conn)?;
        let _ = ServerMsg::read_from(&mut &*conn)?;
        Ok(())
    }

    /// Asks a session to terminate its child process.
    pub fn kill(&self, name: &str) -> Result<()> {
        let conn = self.open(PaneRef::from(name))?;
        ClientMsg::Kill.write_to(&mut &*conn)?;
        Ok(())
    }
}

/// A session attached to through its pipe, as the terminal relay's other side.
struct Attached {
    conn: Arc<PipeConn>,
    /// What the session sent that the terminal has not taken yet.
    shown: Mutex<Vec<u8>>,
    /// Whether the attach was announced: the terminal's first size does it.
    attached: Mutex<bool>,
    /// How the attach ended, or why the session refused it.
    ended: Mutex<Option<std::result::Result<Outcome, String>>>,
}

impl Attached {
    fn end(&self, how: std::result::Result<Outcome, String>) -> usize {
        *self.ended.lock().unwrap() = Some(how);
        0
    }
}

impl client_ui::Peer for Attached {
    fn read(&self, into: &mut [u8]) -> usize {
        let mut shown = self.shown.lock().unwrap();
        while shown.is_empty() {
            match ServerMsg::read_from(&mut &*self.conn) {
                Ok(ServerMsg::Repaint(bytes)) | Ok(ServerMsg::Output(bytes)) => *shown = bytes,
                Ok(ServerMsg::Exited(code)) => return self.end(Ok(Outcome::Exited(code))),
                // The prefix and d, or `wmux detach` from outside.
                Ok(ServerMsg::Detached) => return self.end(Ok(Outcome::Detached)),
                // The session refused the attach, e.g. a legacy console session.
                Ok(ServerMsg::Error(msg)) => return self.end(Err(msg)),
                // An attached client never asks for these, but ignoring them
                // keeps the stream in sync if a future version pushes them.
                Ok(_) => {}
                // The connection dropped: the session died underneath us,
                // which is reported as a detach so the user is not shown a
                // spurious error.
                Err(_) => return self.end(Ok(Outcome::Detached)),
            }
        }
        let n = shown.len().min(into.len());
        into[..n].copy_from_slice(&shown[..n]);
        shown.drain(..n);
        n
    }

    fn typed(&self, bytes: &[u8]) {
        // Held while writing, so nothing typed goes ahead of the attach.
        let attached = self.attached.lock().unwrap();
        if *attached {
            let _ = ClientMsg::Input(bytes.to_vec()).write_to(&mut &*self.conn);
        }
    }

    fn resized(&self, cols: u16, rows: u16) {
        let size = console::Size { cols, rows }.sanitized();
        let mut attached = self.attached.lock().unwrap();
        let said = if *attached {
            ClientMsg::Resize {
                cols: size.cols,
                rows: size.rows,
            }
        } else {
            ClientMsg::Attach {
                cols: size.cols,
                rows: size.rows,
            }
        };
        if said.write_to(&mut &*self.conn).is_ok() {
            *attached = true;
        }
    }
}

/// What an [`Attachment`] reports, on a thread of its own.
#[derive(Debug)]
pub enum Shown<'a> {
    /// Terminal output to draw: the whole screen first, then what changes.
    Output(&'a [u8]),
    /// The attachment is over, and nothing more is shown: detached, the
    /// session's program exited, or the session refused it.
    Ended(std::result::Result<Outcome, String>),
}

/// A session attached to without a terminal, for a program that draws it
/// itself (VTree, a cmdlet): the session's UI draws, the host shows the
/// bytes and sends the keys, as `wmux attach` does for a console.
pub struct Attachment {
    conn: Arc<PipeConn>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Client {
    /// Attaches to the session `name` at `cols` by `rows`. What it shows goes
    /// to `shown` on a thread of the attachment's, until [`Shown::Ended`].
    pub fn attach_without_terminal(
        &self,
        name: &str,
        cols: u16,
        rows: u16,
        mut shown: impl FnMut(Shown) + Send + 'static,
    ) -> Result<Attachment> {
        let conn = self.open(PaneRef::from(name))?;
        let size = console::Size { cols, rows }.sanitized();
        ClientMsg::Attach {
            cols: size.cols,
            rows: size.rows,
        }
        .write_to(&mut &*conn)?;
        let reading = Arc::clone(&conn);
        let reader = std::thread::Builder::new()
            .name("wmux attachment".into())
            .spawn(move || {
                let ended = loop {
                    match ServerMsg::read_from(&mut &*reading) {
                        Ok(ServerMsg::Repaint(bytes)) | Ok(ServerMsg::Output(bytes)) => {
                            shown(Shown::Output(&bytes))
                        }
                        Ok(ServerMsg::Exited(code)) => break Ok(Outcome::Exited(code)),
                        Ok(ServerMsg::Error(refused)) => break Err(refused),
                        // Detached, or the connection ended: by
                        // [`Attachment::detach`], or the session's going.
                        Ok(ServerMsg::Detached) | Err(_) => break Ok(Outcome::Detached),
                        Ok(_) => {}
                    }
                };
                shown(Shown::Ended(ended));
            })?;
        Ok(Attachment {
            conn,
            reader: Some(reader),
        })
    }
}

impl Attachment {
    /// What the host's terminal sends (VT input: keys, mouse, answers).
    pub fn input(&self, bytes: &[u8]) -> Result<()> {
        ClientMsg::Input(bytes.to_vec()).write_to(&mut &*self.conn)?;
        Ok(())
    }

    /// The host's terminal changed size.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let size = console::Size { cols, rows }.sanitized();
        ClientMsg::Resize {
            cols: size.cols,
            rows: size.rows,
        }
        .write_to(&mut &*self.conn)?;
        Ok(())
    }

    /// Detaches, leaving the session running, and returns once nothing more
    /// will be shown. Not from the thread that shows: it waits for it.
    pub fn detach(mut self) {
        self.end();
    }

    fn end(&mut self) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        let _ = ClientMsg::Detach.write_to(&mut &*self.conn);
        self.conn.hang_up();
        let _ = reader.join();
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        self.end();
    }
}

/// The pane a request is for: a session, and one of its panes when that is
/// not the one the session shows.
#[derive(Debug, Clone, Copy)]
pub struct PaneRef<'a> {
    pub session: &'a str,
    pub pane: Option<u32>,
}

impl<'a> From<&'a str> for PaneRef<'a> {
    fn from(session: &'a str) -> Self {
        PaneRef {
            session,
            pane: None,
        }
    }
}

impl<'a> From<&'a String> for PaneRef<'a> {
    fn from(session: &'a String) -> Self {
        PaneRef::from(session.as_str())
    }
}

impl<'a> From<&'a crate::target::Place> for PaneRef<'a> {
    fn from(place: &'a crate::target::Place) -> Self {
        PaneRef {
            session: &place.session,
            pane: Some(place.pane().id),
        }
    }
}

impl crate::target::Sessions for Client {
    fn names(&self) -> Vec<String> {
        self.server.list_sessions().unwrap_or_default()
    }

    fn current(&self) -> Option<String> {
        self.session.clone()
    }

    fn current_pane(&self) -> Option<u32> {
        self.pane
    }

    fn tree(&self, session: &str) -> Option<Tree> {
        Client::tree(self, session).ok()
    }
}

/// What explains a request's failure when the running server is another
/// wmux's, which speaks another protocol; None when it is not.
pub fn protocol_mismatch(server: Option<u32>) -> Option<String> {
    let server = server?;
    (server != crate::protocol::PROTOCOL).then(|| {
        format!(
            "the running wmux server speaks protocol {server} and this wmux {}: \
             `wmux kill-server` restarts it, ending its sessions",
            crate::protocol::PROTOCOL
        )
    })
}

/// A reply that says only whether the request was carried out.
fn done(reply: ServerMsg) -> Result<()> {
    match reply {
        ServerMsg::Done => Ok(()),
        ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
        other => anyhow::bail!("unexpected reply: {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_prefix_matches_tmux() {
        assert_eq!(DEFAULT_PREFIX, 0x02, "tmux uses Ctrl-B");
    }

    #[test]
    fn caret_notation_parses_to_control_bytes() {
        assert_eq!(parse_prefix("^B"), Some(0x02));
        assert_eq!(parse_prefix("^b"), Some(0x02));
        assert_eq!(parse_prefix("^A"), Some(0x01));
        // ^\ is 0x1C, the other common multiplexer prefix.
        assert_eq!(parse_prefix(r"^\"), Some(0x1C));
    }

    #[test]
    fn literal_control_byte_parses() {
        assert_eq!(parse_prefix("\x02"), Some(0x02));
    }

    #[test]
    fn nonsense_prefixes_are_rejected() {
        for raw in ["", "hello", "^", "abc", "^^^"] {
            assert_eq!(parse_prefix(raw), None, "{raw:?}");
        }
    }
}
