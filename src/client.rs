//! The attaching client.
//!
//! The client is deliberately dumb: it owns no session state. It connects to
//! the pipe, announces its terminal size, paints whatever repaint blob the
//! server sends back, and then shuttles bytes in both directions until the
//! user detaches or the session ends.
//!
//! Because it is a plain console program that speaks VT on stdout, it works
//! anywhere a console works: Windows Terminal, the VS Code terminal, or an
//! OpenSSH session from another machine.

use anyhow::{Context, Result};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::console;
use crate::console::{console_size, RawMode};
use crate::input::InputParser;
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

/// The key pressed after the prefix to detach, matching tmux's `prefix d`.
pub const DETACH_KEY: u8 = b'd';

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

/// How often the client re-reads the console size to spot a window resize.
const RESIZE_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// How a completed attach ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The user pressed the detach key; the session is still running.
    Detached,
    /// The session's child process exited with this code.
    Exited(i32),
}

/// Recognises the `prefix` + `d` detach sequence in a raw input stream.
///
/// Split out from the I/O so the escape handling can be tested without a
/// console attached.
#[derive(Debug)]
pub struct DetachDetector {
    prefix: u8,
    parser: InputParser,
    /// True once the prefix has been seen and we are waiting for what it
    /// modifies.
    armed: bool,
    /// Raw bytes withheld while armed: the prefix itself, plus any key
    /// releases that arrived before the second key. Replayed verbatim if the
    /// sequence turns out not to be a detach, so the session sees exactly what
    /// was typed and in the right order.
    held: Vec<u8>,
    /// The keys bound to a command that were pressed after the prefix and
    /// not yet taken.
    pressed: Vec<BoundKey>,
}

/// A key pressed after the prefix that tmux binds to a command wmux has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundKey {
    Window(WindowKey),
    Pane(PaneKey),
}

impl BoundKey {
    fn bound_to(key: &crate::input::Key) -> Option<BoundKey> {
        if let Some(arrow) = key.arrow() {
            return Some(BoundKey::Pane(PaneKey::Toward(arrow)));
        }
        let character = key.ch?;
        WindowKey::bound_to(character)
            .map(BoundKey::Window)
            .or_else(|| PaneKey::bound_to(character).map(BoundKey::Pane))
    }

    /// Does to `session` what the key asks.
    fn press(self, session: &str) -> Result<()> {
        match self {
            BoundKey::Window(key) => key.press(session),
            BoundKey::Pane(key) => key.press(session),
        }
    }
}

/// What a key pressed after the prefix asks of the current window's panes,
/// as tmux binds them: `%` and `"` to split, `o` and `;` for the next and
/// the last pane, and the cursor keys for the pane that way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneKey {
    SplitBeside,
    SplitBelow,
    Next,
    Last,
    Toward(crate::input::Arrow),
}

impl PaneKey {
    fn bound_to(key: u8) -> Option<PaneKey> {
        match key {
            b'%' => Some(PaneKey::SplitBeside),
            b'"' => Some(PaneKey::SplitBelow),
            b'o' => Some(PaneKey::Next),
            b';' => Some(PaneKey::Last),
            _ => None,
        }
    }

    /// Does to the active pane of `session`'s current window what the key
    /// asks.
    fn press(self, session: &str) -> Result<()> {
        use crate::input::Arrow;
        use crate::protocol::PaneStep;
        let place =
            crate::target::resolve(&format!("={session}:"), crate::target::Kind::Pane, &Running)
                .map_err(anyhow::Error::msg)?;
        let pane = place.pane().id;
        let split = |side_by_side| {
            let request = crate::protocol::SplitWindow {
                pane,
                side_by_side,
                select: true,
                ..Default::default()
            };
            split_window(session, request).map(|_| ())
        };
        match self {
            PaneKey::SplitBeside => split(true),
            PaneKey::SplitBelow => split(false),
            PaneKey::Next => step_pane(session, pane, PaneStep::Next),
            PaneKey::Last => step_pane(session, pane, PaneStep::Last),
            PaneKey::Toward(Arrow::Left) => step_pane(session, pane, PaneStep::Left),
            PaneKey::Toward(Arrow::Right) => step_pane(session, pane, PaneStep::Right),
            PaneKey::Toward(Arrow::Up) => step_pane(session, pane, PaneStep::Up),
            PaneKey::Toward(Arrow::Down) => step_pane(session, pane, PaneStep::Down),
        }
    }
}

/// What a key pressed after the prefix asks of the session's windows, as
/// tmux binds them: `c`, `n`, `p`, `l` and `0` to `9`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKey {
    New,
    Next,
    Previous,
    Last,
    Index(u32),
}

impl WindowKey {
    fn bound_to(key: u8) -> Option<WindowKey> {
        match key {
            b'c' => Some(WindowKey::New),
            b'n' => Some(WindowKey::Next),
            b'p' => Some(WindowKey::Previous),
            b'l' => Some(WindowKey::Last),
            b'0'..=b'9' => Some(WindowKey::Index(u32::from(key - b'0'))),
            _ => None,
        }
    }

    /// Does to `session` what the key asks.
    fn press(self, session: &str) -> Result<()> {
        let window = match self {
            WindowKey::New => {
                let request = crate::protocol::NewWindow {
                    select: true,
                    ..Default::default()
                };
                return new_window(session, request).map(|_| ());
            }
            WindowKey::Next => "+".to_string(),
            WindowKey::Previous => "-".to_string(),
            WindowKey::Last => "!".to_string(),
            WindowKey::Index(index) => index.to_string(),
        };
        let place = crate::target::resolve(
            &format!("={session}:{window}"),
            crate::target::Kind::Window,
            &Running,
        )
        .map_err(anyhow::Error::msg)?;
        select_window(session, place.window().id)
    }
}

impl DetachDetector {
    pub fn new(prefix: u8) -> Self {
        DetachDetector {
            prefix,
            parser: InputParser::new(),
            armed: false,
            held: Vec::new(),
            pressed: Vec::new(),
        }
    }

    /// The bound keys pressed since this was last asked.
    pub fn take_pressed(&mut self) -> Vec<BoundKey> {
        std::mem::take(&mut self.pressed)
    }

    /// Consumes raw console input and returns the bytes to forward to the pty
    /// plus whether the user asked to detach.
    ///
    /// Input is decoded into key presses first, because Windows Terminal
    /// delivers keys as win32-input-mode escape sequences rather than plain
    /// bytes; see [`crate::input`]. Bytes are forwarded exactly as received,
    /// so whatever encoding the terminal negotiated still reaches the session.
    ///
    /// Pressing the prefix twice forwards a single literal prefix, which is
    /// how you type Ctrl-B inside a session.
    pub fn feed(&mut self, input: &[u8]) -> (Vec<u8>, bool) {
        let keys = self.parser.feed(input);
        let mut out = Vec::with_capacity(input.len());

        for key in keys {
            if self.armed {
                if let Some(bound) = BoundKey::bound_to(&key) {
                    self.armed = false;
                    self.held.clear();
                    self.pressed.push(bound);
                    continue;
                }
                match key.ch {
                    // Key releases and other characterless events arrive
                    // between the prefix and the key it modifies. Hold them
                    // and stay armed, otherwise releasing Ctrl would cancel
                    // the binding before 'd' was ever pressed.
                    None => self.held.extend_from_slice(&key.raw),
                    Some(c) if c.eq_ignore_ascii_case(&DETACH_KEY) => {
                        self.armed = false;
                        self.held.clear();
                        return (out, true);
                    }
                    Some(c) if c == self.prefix => {
                        // Doubled prefix: emit the first one literally and
                        // swallow the second.
                        self.armed = false;
                        out.append(&mut self.held);
                    }

                    Some(_) => {
                        self.armed = false;
                        out.append(&mut self.held);
                        out.extend_from_slice(&key.raw);
                    }
                }
            } else if key.ch == Some(self.prefix) {
                self.armed = true;
                self.held.clear();
                self.held.extend_from_slice(&key.raw);
            } else {
                out.extend_from_slice(&key.raw);
            }
        }
        (out, false)
    }
}

/// Attaches to a running session and blocks until detach or session exit.
pub fn attach(name: &str) -> Result<Outcome> {
    let path = session::pipe_path(name)?;
    let conn = Arc::new(
        PipeConn::connect(&path)
            .with_context(|| format!("no session named {name:?} is running"))?,
    );

    // Raw mode is restored by the guard's Drop on every exit path below.
    let _raw = RawMode::enter()?;
    // Declared after raw mode, so dropped before it: the terminal leaves the
    // alternate screen while it still interprets escape sequences.
    let _screen = crate::console::AlternateScreen::enter(std::io::stdout())?;

    let size = console_size();
    ClientMsg::Attach {
        cols: size.cols,
        rows: size.rows,
    }
    .write_to(&mut &*conn)
    .context("failed to announce the attach")?;

    let detached = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));

    spawn_input_pump(
        name.to_string(),
        conn.clone(),
        detached.clone(),
        finished.clone(),
    );
    spawn_resize_watcher(conn.clone(), finished.clone(), size);

    let outcome = pump_output(&conn, &detached);

    finished.store(true, Ordering::SeqCst);
    // Leave the cursor somewhere sane and drop any partial styling, so the
    // shell the user returns to is not wearing the session's colours.
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(b"\x1b[0m\r\n");
    let _ = stdout.flush();

    outcome
}

/// Reads the server side of the connection and paints it to stdout.
fn pump_output(conn: &Arc<PipeConn>, detached: &Arc<AtomicBool>) -> Result<Outcome> {
    let mut stdout = std::io::stdout();
    loop {
        match ServerMsg::read_from(&mut &**conn) {
            Ok(ServerMsg::Repaint(bytes)) | Ok(ServerMsg::Output(bytes)) => {
                stdout.write_all(&bytes)?;
                stdout.flush()?;
            }
            Ok(ServerMsg::Exited(code)) => return Ok(Outcome::Exited(code)),
            // Someone ran `wmux detach` from outside.
            Ok(ServerMsg::Detached) => return Ok(Outcome::Detached),
            // An attached client never asks for these, but ignoring them keeps
            // the stream in sync if a future version starts pushing them.
            Ok(ServerMsg::InfoReply { .. })
            | Ok(ServerMsg::CaptureReply(_))
            | Ok(ServerMsg::ClientsReply(_))
            | Ok(ServerMsg::Done)
            | Ok(ServerMsg::Adopted(_))
            | Ok(ServerMsg::Tree(_))
            | Ok(ServerMsg::Opened { .. })
            | Ok(ServerMsg::Snapshot(_)) => {}
            // The session refused the attach, e.g. a legacy console session.
            Ok(ServerMsg::Error(msg)) => anyhow::bail!("{msg}"),
            Err(_) => {
                // The connection dropped. If we asked to detach, that is the
                // server acknowledging by closing; otherwise the session died
                // underneath us, which we also report as a detach so the user
                // is not shown a spurious error.
                if detached.load(Ordering::SeqCst) {
                    return Ok(Outcome::Detached);
                }
                return Ok(Outcome::Detached);
            }
        }
    }
}

/// Forwards keystrokes, watching for the detach sequence.
fn spawn_input_pump(
    session: String,
    conn: Arc<PipeConn>,
    detached: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let mut detector = DetachDetector::new(configured_prefix());
        let mut buf = [0u8; 1024];
        loop {
            if finished.load(Ordering::SeqCst) {
                return;
            }
            // Reads the console handle directly rather than going through
            // std::io::stdin(); see console::read_console_input for why.
            let n = match console::read_console_input(&mut buf) {
                Ok(0) => {
                    crate::server::log("input: console returned EOF");
                    return;
                }
                Ok(n) => n,
                Err(e) => {
                    crate::server::log(&format!("input: read failed: {e}"));
                    return;
                }
            };
            // With WMUX_LOG set this records exactly what the console handed
            // us, which is the only way to tell a key-translation problem from
            // a detector problem without a debugger attached to a live TTY.
            crate::server::log(&format!(
                "input: {n} bytes [{}] prefix=0x{:02x}",
                buf[..n]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                configured_prefix()
            ));

            let (forward, detach) = detector.feed(&buf[..n]);
            if detach {
                crate::server::log("input: detach sequence recognised");
            }
            if !forward.is_empty() && ClientMsg::Input(forward).write_to(&mut &*conn).is_err() {
                return;
            }
            for key in detector.take_pressed() {
                // tmux says why on its status line; there is none yet.
                if let Err(e) = key.press(&session) {
                    crate::server::log(&format!("input: {key:?} did nothing: {e:#}"));
                }
            }
            if detach {
                detached.store(true, Ordering::SeqCst);
                let _ = ClientMsg::Detach.write_to(&mut &*conn);
                return;
            }
        }
    });
}

/// Polls the console size and tells the server when the window changes.
///
/// Windows has no SIGWINCH; polling is the standard approach and 200 ms is
/// well inside the threshold where a resize feels instant.
fn spawn_resize_watcher(
    conn: Arc<PipeConn>,
    finished: Arc<AtomicBool>,
    initial: crate::console::Size,
) {
    std::thread::spawn(move || {
        let mut last = initial;
        loop {
            std::thread::sleep(RESIZE_POLL);
            if finished.load(Ordering::SeqCst) {
                return;
            }
            let now = console_size();
            if now != last {
                last = now;
                let resize = ClientMsg::Resize {
                    cols: now.cols,
                    rows: now.rows,
                };
                if resize.write_to(&mut &*conn).is_err() {
                    return;
                }
            }
        }
    });
}

/// Asks the running server to start a session, and returns once it has.
///
/// The outer error is a server that could not be asked, which is worth
/// another try with a fresh one; the inner is the server's refusal.
pub fn new_session(request: crate::protocol::NewSession) -> Result<Result<(), String>> {
    match ask_server(ClientMsg::NewSession(request))? {
        ServerMsg::Done => Ok(Ok(())),
        ServerMsg::Error(msg) => Ok(Err(msg)),
        other => anyhow::bail!("unexpected reply to new-session: {other:?}"),
    }
}

/// Asks the running server to end every session it holds, and itself.
pub fn kill_server() -> Result<()> {
    match ask_server(ClientMsg::KillServer)? {
        ServerMsg::Done => Ok(()),
        ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
        other => anyhow::bail!("unexpected reply to kill-server: {other:?}"),
    }
}

/// One request made of the server itself, and its reply.
fn ask_server(request: ClientMsg) -> Result<ServerMsg> {
    let conn = PipeConn::connect(&session::server_pipe_path()?)
        .context("the wmux server is not running")?;
    request.write_to(&mut &conn)?;
    ServerMsg::read_from(&mut &conn).context("the wmux server did not answer")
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

impl PaneRef<'_> {
    /// A connection to the session whose requests are for the pane.
    fn connect(self) -> Result<PipeConn> {
        let path = session::pipe_path(self.session)?;
        let conn = PipeConn::connect(&path)
            .with_context(|| format!("no session named {:?} is running", self.session))?;
        if let Some(pane) = self.pane {
            ClientMsg::Pane(pane).write_to(&mut &conn)?;
        }
        Ok(conn)
    }
}

/// The running sessions, as a tmux target is resolved against them.
pub struct Running;

impl crate::target::Sessions for Running {
    fn names(&self) -> Vec<String> {
        session::list_sessions().unwrap_or_default()
    }

    fn current(&self) -> Option<String> {
        let name = std::env::var(session::SESSION_ENV).ok()?;
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_string())
    }

    fn current_pane(&self) -> Option<u32> {
        let pane = std::env::var("TMUX_PANE").ok()?;
        pane.trim().strip_prefix('%')?.parse().ok()
    }

    fn tree(&self, session: &str) -> Option<Tree> {
        tree(session).ok()
    }
}

/// One request made of a session, and its reply.
fn ask_session(name: &str, request: ClientMsg) -> Result<ServerMsg> {
    let conn = PaneRef::from(name).connect()?;
    request.write_to(&mut &conn)?;
    ServerMsg::read_from(&mut &conn).with_context(|| format!("session {name:?} did not answer"))
}

/// A reply that says only whether the request was carried out.
fn done(reply: ServerMsg) -> Result<()> {
    match reply {
        ServerMsg::Done => Ok(()),
        ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
        other => anyhow::bail!("unexpected reply: {other:?}"),
    }
}

/// A session's windows and panes. A server from before windows does not
/// know the request and hangs up; what it holds is one window with one pane.
pub fn tree(name: &str) -> Result<Tree> {
    if let Ok(ServerMsg::Tree(tree)) = ask_session(name, ClientMsg::Tree) {
        return Ok(tree);
    }
    match query_info(name)? {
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
pub fn new_window(name: &str, request: crate::protocol::NewWindow) -> Result<(u32, u32)> {
    match ask_session(name, ClientMsg::NewWindow(request))? {
        ServerMsg::Opened { window, pane } => Ok((window, pane)),
        ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
        other => anyhow::bail!("unexpected reply to new-window: {other:?}"),
    }
}

/// Makes the window with this id its session's current one.
pub fn select_window(name: &str, window: u32) -> Result<()> {
    done(ask_session(name, ClientMsg::SelectWindow(window))?)
}

/// Ends the window with this id, and its program.
pub fn kill_window(name: &str, window: u32) -> Result<()> {
    done(ask_session(name, ClientMsg::KillWindow(window))?)
}

pub fn rename_window(name: &str, window: u32, new_name: &str) -> Result<()> {
    let request = ClientMsg::RenameWindow {
        window,
        name: new_name.to_string(),
    };
    done(ask_session(name, request)?)
}

/// Divides a pane of a session in two and returns the ids of the window and
/// of the new pane.
pub fn split_window(name: &str, request: crate::protocol::SplitWindow) -> Result<(u32, u32)> {
    match ask_session(name, ClientMsg::SplitWindow(request))? {
        ServerMsg::Opened { window, pane } => Ok((window, pane)),
        ServerMsg::Error(msg) => anyhow::bail!("{msg}"),
        other => anyhow::bail!("unexpected reply to split-window: {other:?}"),
    }
}

/// Makes the pane with this id the active one of its window.
pub fn select_pane(name: &str, pane: u32) -> Result<()> {
    done(ask_session(name, ClientMsg::SelectPane(pane))?)
}

/// Makes active the pane a step from the one with this id leads to.
pub fn step_pane(name: &str, pane: u32, step: crate::protocol::PaneStep) -> Result<()> {
    done(ask_session(name, ClientMsg::StepPane { pane, step })?)
}

/// Ends the pane with this id, and its program.
pub fn kill_pane(name: &str, pane: u32) -> Result<()> {
    done(ask_session(name, ClientMsg::KillPane(pane))?)
}

/// Opens a short-lived connection just to ask a pane about itself.
pub fn query_info<'a>(to: impl Into<PaneRef<'a>>) -> Result<ServerMsg> {
    let conn = to.into().connect()?;
    ClientMsg::Info.write_to(&mut &conn)?;
    ServerMsg::read_from(&mut &conn).context("session did not answer the info request")
}

/// The process ids of the clients attached to a session, oldest first.
///
/// Each is a `wmux` process running in the terminal that shows the session.
/// A server from before this request existed closes the connection instead of
/// answering, which is reported as an error like any other.
pub fn attached_pids(name: &str) -> Result<Vec<u32>> {
    let path = session::pipe_path(name)?;
    let conn = PipeConn::connect(&path)
        .with_context(|| format!("no session named {name:?} is running"))?;
    ClientMsg::Clients.write_to(&mut &conn)?;
    match ServerMsg::read_from(&mut &conn).context("session did not list its clients")? {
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
pub fn send_keys<'a>(to: impl Into<PaneRef<'a>>, keys: &str) -> Result<()> {
    let conn = to.into().connect()?;
    ClientMsg::Input(keys.as_bytes().to_vec()).write_to(&mut &conn)?;
    ClientMsg::Capture.write_to(&mut &conn)?;
    match ServerMsg::read_from(&mut &conn)? {
        ServerMsg::CaptureReply(_) => Ok(()),
        other => anyhow::bail!("unexpected reply to send: {other:?}"),
    }
}

/// Sends named keypresses. Like [`send_keys`], returns only once the server
/// has delivered them; for a legacy session that means the program has read
/// each one, or a per-key timeout passed.
pub fn send_key_events<'a>(to: impl Into<PaneRef<'a>>, keys: &[crate::keys::Key]) -> Result<()> {
    let conn = to.into().connect()?;
    ClientMsg::Keys(keys.to_vec()).write_to(&mut &conn)?;
    ClientMsg::Capture.write_to(&mut &conn)?;
    match ServerMsg::read_from(&mut &conn)? {
        ServerMsg::CaptureReply(_) => Ok(()),
        other => anyhow::bail!("unexpected reply to key: {other:?}"),
    }
}

/// Reads the screen with attributes, plus up to `scrollback` rows of history.
pub fn snapshot<'a>(
    to: impl Into<PaneRef<'a>>,
    scrollback: u32,
) -> Result<crate::snapshot::Snapshot> {
    let conn = to.into().connect()?;
    ClientMsg::Snapshot { scrollback }.write_to(&mut &conn)?;
    match ServerMsg::read_from(&mut &conn)? {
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
pub fn resize(name: &str, cols: u16, rows: u16) -> Result<(u16, u16)> {
    let path = session::pipe_path(name)?;
    let conn = PipeConn::connect(&path)
        .with_context(|| format!("no session named {name:?} is running"))?;
    ClientMsg::Resize { cols, rows }.write_to(&mut &conn)?;
    ClientMsg::Info.write_to(&mut &conn)?;
    match ServerMsg::read_from(&mut &conn)? {
        ServerMsg::InfoReply { cols, rows, .. } => Ok((cols, rows)),
        other => anyhow::bail!("unexpected reply to resize: {other:?}"),
    }
}

/// Reads back the session's visible screen as plain text.
pub fn capture<'a>(to: impl Into<PaneRef<'a>>) -> Result<String> {
    let conn = to.into().connect()?;
    ClientMsg::Capture.write_to(&mut &conn)?;
    match ServerMsg::read_from(&mut &conn)? {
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
    to: impl Into<PaneRef<'a>>,
    needle: &str,
    timeout: std::time::Duration,
) -> Result<String> {
    let to = to.into();
    let deadline = std::time::Instant::now() + timeout;
    let mut last = String::new();
    while std::time::Instant::now() < deadline {
        last = capture(to)?;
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
pub fn detach_clients(name: &str) -> Result<()> {
    let path = session::pipe_path(name)?;
    let conn = PipeConn::connect(&path)
        .with_context(|| format!("no session named {name:?} is running"))?;
    ClientMsg::DetachClients.write_to(&mut &conn)?;
    // Round-trip so we return only once the server has acted on it.
    ClientMsg::Capture.write_to(&mut &conn)?;
    let _ = ServerMsg::read_from(&mut &conn)?;
    Ok(())
}

/// Asks a session to terminate its child process.
pub fn kill(name: &str) -> Result<()> {
    let path = session::pipe_path(name)?;
    let conn = PipeConn::connect(&path)
        .with_context(|| format!("no session named {name:?} is running"))?;
    ClientMsg::Kill.write_to(&mut &conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detector() -> DetachDetector {
        DetachDetector::new(DEFAULT_PREFIX)
    }

    #[test]
    fn ordinary_typing_passes_straight_through() {
        let (out, detach) = detector().feed(b"echo hello\r");
        assert_eq!(out, b"echo hello\r");
        assert!(!detach);
    }

    #[test]
    fn prefix_then_d_detaches_and_forwards_nothing() {
        let mut d = detector();
        let (out, detach) = d.feed(&[DEFAULT_PREFIX, b'd']);
        assert!(out.is_empty());
        assert!(detach);
    }

    #[test]
    fn uppercase_d_also_detaches() {
        let mut d = detector();
        let (_, detach) = d.feed(&[DEFAULT_PREFIX, b'D']);
        assert!(detach);
    }

    #[test]
    fn prefix_split_across_reads_still_detaches() {
        // The prefix and the key routinely land in different console reads.
        let mut d = detector();
        let (out, detach) = d.feed(&[DEFAULT_PREFIX]);
        assert!(out.is_empty());
        assert!(!detach);
        let (out, detach) = d.feed(b"d");
        assert!(out.is_empty());
        assert!(detach);
    }

    #[test]
    fn doubled_prefix_sends_one_literal_prefix() {
        let mut d = detector();
        let (out, detach) = d.feed(&[DEFAULT_PREFIX, DEFAULT_PREFIX]);
        assert_eq!(out, vec![DEFAULT_PREFIX]);
        assert!(!detach);
    }

    #[test]
    fn prefix_followed_by_an_unbound_key_forwards_both() {
        let mut d = detector();
        let (out, detach) = d.feed(&[DEFAULT_PREFIX, b'x']);
        assert_eq!(out, vec![DEFAULT_PREFIX, b'x']);
        assert!(!detach);
    }

    #[test]
    fn text_before_the_detach_is_still_forwarded() {
        let mut d = detector();
        let (out, detach) = d.feed(&[b'h', b'i', DEFAULT_PREFIX, b'd']);
        assert_eq!(out, b"hi");
        assert!(detach);
    }

    #[test]
    fn arrow_key_escape_sequences_are_untouched() {
        let mut d = detector();
        let (out, detach) = d.feed(b"\x1b[A\x1b[B\x1b[C\x1b[D");
        assert_eq!(out, b"\x1b[A\x1b[B\x1b[C\x1b[D");
        assert!(!detach);
    }

    #[test]
    fn ctrl_c_is_forwarded_not_intercepted() {
        let mut d = detector();
        let (out, detach) = d.feed(&[0x03]);
        assert_eq!(out, vec![0x03]);
        assert!(!detach);
    }

    // The sequences below were captured from a real Windows Terminal session.
    // Windows Terminal negotiates win32-input-mode, so keys arrive as escape
    // sequences rather than bare bytes, which is what broke detaching.
    const CTRL_DOWN: &[u8] = b"\x1b[17;29;0;1;40;1_";
    const CTRL_UP: &[u8] = b"\x1b[17;29;0;0;32;1_";
    const B_DOWN_CTRL: &[u8] = b"\x1b[66;48;2;1;40;1_";
    const B_UP_CTRL: &[u8] = b"\x1b[66;48;2;0;40;1_";
    const D_DOWN: &[u8] = b"\x1b[68;32;100;1;32;1_";
    const D_UP: &[u8] = b"\x1b[68;32;100;0;32;1_";

    #[test]
    fn win32_input_mode_ctrl_b_then_d_detaches() {
        let mut d = detector();
        let mut all = Vec::new();
        all.extend_from_slice(CTRL_DOWN);
        all.extend_from_slice(B_DOWN_CTRL);
        all.extend_from_slice(B_UP_CTRL);
        all.extend_from_slice(CTRL_UP);
        all.extend_from_slice(D_DOWN);

        let (forward, detach) = d.feed(&all);
        assert!(detach, "Ctrl-B then d must detach in win32-input-mode");
        // The B and d keystrokes must not reach the session.
        assert!(
            !contains(&forward, B_DOWN_CTRL),
            "the prefix leaked to the session"
        );
        assert!(!contains(&forward, D_DOWN), "the detach key leaked");
    }

    #[test]
    fn win32_input_mode_releases_do_not_cancel_the_prefix() {
        // The release of Ctrl-B arrives before 'd' is pressed. If that
        // disarmed the detector, detaching would be impossible.
        let mut d = detector();
        let (_, detach) = d.feed(B_DOWN_CTRL);
        assert!(!detach);
        let (out, detach) = d.feed(B_UP_CTRL);
        assert!(!detach, "a key release must not resolve the binding");
        assert!(out.is_empty(), "the release should be held, not forwarded");
        let (_, detach) = d.feed(D_DOWN);
        assert!(detach, "the sequence should still complete");
    }

    #[test]
    fn win32_input_mode_ordinary_typing_is_forwarded_verbatim() {
        let mut d = detector();
        let (forward, detach) = d.feed(D_DOWN);
        assert!(!detach);
        assert_eq!(
            forward,
            D_DOWN.to_vec(),
            "keys the session should see must pass through byte for byte"
        );
    }

    #[test]
    fn win32_input_mode_prefix_then_unbound_key_replays_both() {
        let mut d = detector();
        let mut all = Vec::new();
        all.extend_from_slice(B_DOWN_CTRL);
        all.extend_from_slice(B_UP_CTRL);
        // 'x' is not a binding, so the whole thing must reach the session.
        let x_down = b"\x1b[88;45;120;1;32;1_";
        all.extend_from_slice(x_down);

        let (forward, detach) = d.feed(&all);
        assert!(!detach);
        assert!(contains(&forward, B_DOWN_CTRL), "prefix should be replayed");
        assert!(contains(&forward, x_down), "the key should be replayed");
        let prefix_at = find(&forward, B_DOWN_CTRL).unwrap();
        let x_at = find(&forward, x_down).unwrap();
        assert!(prefix_at < x_at, "replay must preserve typing order");
    }

    #[test]
    fn win32_input_mode_doubled_prefix_sends_one_literal() {
        let mut d = detector();
        let mut all = Vec::new();
        all.extend_from_slice(B_DOWN_CTRL);
        all.extend_from_slice(B_UP_CTRL);
        all.extend_from_slice(B_DOWN_CTRL);

        let (forward, detach) = d.feed(&all);
        assert!(!detach);
        assert_eq!(
            count(&forward, B_DOWN_CTRL),
            1,
            "exactly one literal prefix should reach the session"
        );
    }

    #[test]
    fn win32_input_mode_uppercase_d_also_detaches() {
        let mut d = detector();
        d.feed(B_DOWN_CTRL);
        // Shift-D: char 68 = 'D'.
        let (_, detach) = d.feed(b"\x1b[68;32;68;1;48;1_");
        assert!(detach);
    }

    #[test]
    fn win32_input_mode_key_up_of_d_alone_does_nothing() {
        let mut d = detector();
        let (forward, detach) = d.feed(D_UP);
        assert!(!detach);
        assert_eq!(forward, D_UP.to_vec());
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        find(haystack, needle).is_some()
    }

    fn count(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .filter(|window| *window == needle)
            .count()
    }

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

    #[test]
    fn a_custom_prefix_detaches_on_d() {
        let mut d = DetachDetector::new(0x01);
        let (out, detach) = d.feed(&[0x01, b'd']);
        assert!(out.is_empty());
        assert!(detach);
        // ...and Ctrl-B is now just ordinary input.
        let mut d = DetachDetector::new(0x01);
        let (out, detach) = d.feed(&[0x02]);
        assert_eq!(out, vec![0x02]);
        assert!(!detach);
    }
}
