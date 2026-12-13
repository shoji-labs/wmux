//! The session server: a detached process that owns the session's console and
//! outlives every terminal window that attaches to it.
//!
//! Two backends host the program:
//!
//! * **ConPTY** (the default). The server keeps a `vt100::Parser` fed with
//!   everything the pty emits. That parser is the reason reattach works at
//!   all: ConPTY hands us a stream of VT bytes, and once those bytes have gone
//!   past there is no way to ask Windows what the screen currently looks like.
//!   By replaying the stream into a terminal model we can render the *current*
//!   screen for a client that shows up ten minutes later.
//!   The same model also serves a **default-terminal handoff**, where Windows
//!   Terminal's OpenConsole is the pseudoconsole and wmux only receives its
//!   pipes; see [`crate::handoff`].
//! * **Legacy console** (`--legacy`). A real conhost with a hidden window, for
//!   programs that cannot run under a pseudoconsole. The screen is read
//!   straight from the console buffer; see [`crate::legacy`].

use anyhow::{Context, Result};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};

use crate::handoff::{self, Handoff};
use crate::keys::Key;
use crate::legacy::{ConsoleStart, Legacy};
use crate::pipe::{ListenerCloser, PipeConn, PipeListener};
use crate::protocol::{
    Adoption, ClientMsg, Ids, NewSession, NewWindow, PaneFacts, ServerMsg, Tree, WindowFacts,
};
use crate::session;
use crate::snapshot::Snapshot;

/// How much scrollback the session model retains, in lines.
const SCROLLBACK_LINES: usize = 10_000;

/// Read chunk for pty output.
const PTY_CHUNK: usize = 8 * 1024;

/// How many messages may be queued for a client before it is considered stuck.
///
/// A client that cannot keep up is dropped rather than allowed to stall the
/// session. Writing straight to the pipe from the pty pump would block once the
/// 64 KB pipe buffer filled, freezing output for *every* client and wedging the
/// session — which is exactly what happened before this queue existed.
const OUTBOUND_QUEUE: usize = 1024;

/// How long a handed-off session waits, after its program exits, for the
/// console host to deliver the last of its output.
const FINAL_OUTPUT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a server started for a session waits for the request to start
/// it. The client that started the server sends it at once; one that died
/// in between must not leave a server with nothing to do.
const FIRST_SESSION_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// What `attach` says about a legacy session. Interactive attach needs a
/// renderer that turns the console buffer into VT and key records back into
/// input; until that exists, say so plainly rather than show a blank screen.
const LEGACY_ATTACH_UNSUPPORTED: &str = "attach is not supported for --legacy sessions yet; \
     drive the session with `wmux key`, `wmux send` and `wmux capture`";

/// What attached clients are shown in place of a window that has no screen
/// to send them.
const LEGACY_WINDOW_NOTICE: &str = "\x1b[?1049l\x1b[0m\x1b[H\x1b[2J\
     [wmux: a --legacy window cannot be shown yet; \
     drive it with `wmux key`, `wmux send` and `wmux capture`]";

/// How the session's program is hosted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Pty,
    /// A hidden real console, with `history` rows of scrollback above the
    /// window.
    Legacy {
        history: u16,
    },
}

struct Client {
    id: u64,
    outbound: std::sync::mpsc::SyncSender<ServerMsg>,
    /// The attaching `wmux` process, which runs in the terminal showing the
    /// session.
    pid: Option<u32>,
}

/// What a session does to its pseudoconsole besides reading and writing it.
///
/// Implemented once for a ConPTY wmux created itself and once for one handed
/// over by Windows, so the terminal model, repaint and capture paths are
/// shared rather than duplicated.
pub(crate) trait PtyControl: Send {
    /// `(cols, rows)`, the wire order.
    fn resize(&mut self, cols: u16, rows: u16) -> Result<()>;
    fn kill(&mut self);
    /// Closes the pseudoconsole once its program has ended: for a session
    /// kept after a failure, and for one that ends in a server that goes on.
    fn release(&mut self) {}
}

struct OwnedPty {
    /// `None` once the pseudoconsole has been closed.
    master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
}

impl PtyControl for OwnedPty {
    fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let Some(master) = &self.master else {
            return Ok(());
        };
        // PtySize is a struct, so the order cannot be transposed here.
        master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
    }

    fn kill(&mut self) {
        let _ = self.killer.kill();
    }

    /// Dropping the master closes the pseudoconsole, which ends the output
    /// pump: in a server that outlives the session, nothing else would.
    fn release(&mut self) {
        self.master = None;
    }
}

struct Pty {
    parser: Mutex<vt100::Parser>,
    writer: Mutex<Box<dyn std::io::Write + Send>>,
    control: Mutex<Box<dyn PtyControl>>,
    size: Mutex<(u16, u16)>,
}

/// What happens when a session's program ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExitPolicy {
    /// Keep the session after a non-zero exit, so its last screen can still
    /// be listed, captured and attached to until someone kills it. Nobody
    /// watches a program wmux hosts as the default terminal, so this is the
    /// only way its failure is ever seen.
    pub keep_failed: bool,
}

enum Backend {
    // Boxed: the pty side is several mutexes, the legacy side one handle.
    Pty(Box<Pty>),
    Legacy(Legacy),
}

/// One program and the console it runs in.
struct Pane {
    id: u32,
    /// The window the pane is in.
    window: u32,
    session: Weak<Session>,
    backend: Backend,
    command: String,
    policy: ExitPolicy,
    /// Set once the program has ended in a pane that is kept.
    exited: Mutex<Option<i32>>,
    /// wmux ended the program, so its exit code is ours, not a failure.
    killed: AtomicBool,
}

/// Where a new pane goes: its ids and the session it is told it is in.
struct Seat {
    ids: Ids,
    session: Weak<Session>,
    session_name: String,
    /// What `TMUX` names as the socket.
    socket: String,
}

/// The program a pane runs and the console it gets.
struct Program<'a> {
    command: &'a [String],
    cols: u16,
    rows: u16,
    /// Empty for the server's own directory.
    directory: &'a str,
    /// Rows of scrollback of a hidden real console; a pseudoconsole if `None`.
    legacy: Option<u16>,
    policy: ExitPolicy,
}

impl Pane {
    fn new(seat: Seat, backend: Backend, command: String, policy: ExitPolicy) -> Arc<Pane> {
        Arc::new(Pane {
            id: seat.ids.pane,
            window: seat.ids.window,
            session: seat.session,
            backend,
            command,
            policy,
            exited: Mutex::new(None),
            killed: AtomicBool::new(false),
        })
    }

    fn exit_code(&self) -> Option<i32> {
        *self.exited.lock().unwrap()
    }

    /// Whether a program that ended with `code` leaves the pane behind.
    fn keeps(&self, code: i32) -> bool {
        code != 0 && self.policy.keep_failed && !self.killed.load(Ordering::SeqCst)
    }

    /// The program has ended.
    fn finish(self: &Arc<Self>, code: i32) {
        if let Some(sess) = self.session.upgrade() {
            sess.pane_ended(self, code);
        }
    }

    /// Closes the pseudoconsole, which ends the output pump: in a server that
    /// outlives the pane, nothing else would.
    fn release(&self) {
        if let Backend::Pty(pty) = &self.backend {
            pty.control.lock().unwrap().release();
        }
    }

    fn kill_program(&self) {
        self.killed.store(true, Ordering::SeqCst);
        match &self.backend {
            Backend::Pty(pty) => pty.control.lock().unwrap().kill(),
            Backend::Legacy(legacy) => legacy.kill(),
        }
    }

    fn resize(&self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        match &self.backend {
            Backend::Pty(pty) => {
                {
                    let mut size = pty.size.lock().unwrap();
                    if *size == (cols, rows) {
                        return;
                    }
                    *size = (cols, rows);
                }
                // vt100 takes (rows, cols).
                pty.parser.lock().unwrap().set_size(rows, cols);
                if self.exit_code().is_none() {
                    if let Err(e) = pty.control.lock().unwrap().resize(cols, rows) {
                        log(&format!("pty resize to {cols}x{rows} failed: {e:#}"));
                    }
                }
            }
            // A refused size is visible to the caller through `Info`, which
            // reports what the console actually is.
            Backend::Legacy(legacy) => {
                if let Err(e) = legacy.resize(cols, rows) {
                    log(&format!("legacy resize to {cols}x{rows} failed: {e:#}"));
                }
            }
        }
    }

    fn size(&self) -> (u16, u16) {
        match &self.backend {
            Backend::Pty(pty) => *pty.size.lock().unwrap(),
            Backend::Legacy(legacy) => legacy.size().unwrap_or((0, 0)),
        }
    }

    /// Typed input. A legacy console reads key records, so text is converted
    /// to the keypresses that would have produced it.
    fn input(&self, bytes: &[u8]) -> Result<()> {
        if let Some(code) = self.exit_code() {
            anyhow::bail!("the program exited with code {code}; nothing is reading input");
        }
        match &self.backend {
            Backend::Pty(pty) => {
                use std::io::Write;
                let mut writer = pty.writer.lock().unwrap();
                writer.write_all(bytes)?;
                writer.flush()?;
                Ok(())
            }
            Backend::Legacy(legacy) => {
                legacy.send_keys(&Key::from_text(&String::from_utf8_lossy(bytes)))
            }
        }
    }

    fn keys(&self, keys: &[Key]) -> Result<()> {
        match &self.backend {
            Backend::Pty(_) => {
                let bytes: Vec<u8> = keys.iter().flat_map(Key::to_vt).collect();
                self.input(&bytes)
            }
            Backend::Legacy(legacy) => legacy.send_keys(keys),
        }
    }

    fn snapshot(&self, scrollback: usize) -> Result<Snapshot> {
        match &self.backend {
            Backend::Pty(pty) => Ok(Snapshot::from_vt100(
                &mut pty.parser.lock().unwrap(),
                scrollback,
            )),
            Backend::Legacy(legacy) => legacy.snapshot(scrollback),
        }
    }

    /// The escape sequence blob that reproduces the current screen.
    fn repaint(&self) -> Option<Vec<u8>> {
        match &self.backend {
            Backend::Pty(pty) => Some(screen_bytes(pty.parser.lock().unwrap().screen())),
            Backend::Legacy(_) => None,
        }
    }

    /// The visible screen as plain text, for callers with no terminal.
    fn capture_text(&self) -> String {
        match &self.backend {
            Backend::Pty(pty) => pty.parser.lock().unwrap().screen().contents(),
            Backend::Legacy(legacy) => legacy
                .snapshot(0)
                .map(|s| s.to_text())
                .unwrap_or_else(|e| format!("[wmux: could not read the console: {e:#}]")),
        }
    }

    fn facts(&self) -> PaneFacts {
        let (cols, rows) = self.size();
        PaneFacts {
            id: self.id,
            cols,
            rows,
            exited: self.exit_code(),
            command: self.command.clone(),
            // A window has one pane.
            active: true,
        }
    }
}

/// The escape sequences that make a terminal show `screen` whatever it
/// showed before: which of its two buffers, the contents, and the input
/// modes the program asked for.
fn screen_bytes(screen: &vt100::Screen) -> Vec<u8> {
    const ALTERNATE_BUFFER: &[u8] = b"\x1b[?1049h";
    const MAIN_BUFFER: &[u8] = b"\x1b[?1049l";
    let mut bytes = if screen.alternate_screen() {
        ALTERNATE_BUFFER.to_vec()
    } else {
        MAIN_BUFFER.to_vec()
    };
    bytes.extend(screen.state_formatted());
    bytes
}

/// A window of a session. It holds one pane.
struct Window {
    id: u32,
    index: u32,
    /// `None` while the window is named after its program.
    name: Mutex<Option<String>>,
    pane: Arc<Pane>,
}

impl Window {
    fn name(&self) -> String {
        let given = self.name.lock().unwrap().clone();
        given.unwrap_or_else(|| crate::tmux::window_name(&self.pane.command))
    }
}

/// A session's windows, in index order.
#[derive(Default)]
struct Windows {
    list: Vec<Arc<Window>>,
    /// The id of the window the session shows.
    current: u32,
    /// The id of the window that was current before it.
    last: Option<u32>,
}

impl Windows {
    fn by_id(&self, id: u32) -> Option<&Arc<Window>> {
        self.list.iter().find(|window| window.id == id)
    }

    fn lowest_free_index(&self) -> u32 {
        (0..)
            .find(|index| self.list.iter().all(|window| window.index != *index))
            .expect("fewer windows than indexes")
    }

    /// Makes `id` current and remembers the window that was.
    fn make_current(&mut self, id: u32) {
        if self.current != id {
            self.last = Some(self.current);
            self.current = id;
        }
    }

    /// Takes a window out, and returns the one that becomes current in its
    /// place when it was: tmux's choice, the last one, else the one before
    /// it, else the one after.
    fn remove(&mut self, id: u32) -> Option<(Arc<Window>, Option<Arc<Window>>)> {
        let at = self.list.iter().position(|window| window.id == id)?;
        let removed = self.list.remove(at);
        if self.last == Some(id) {
            self.last = None;
        }
        if self.current != id || self.list.is_empty() {
            return Some((removed, None));
        }
        let heir = self
            .last
            .take()
            .and_then(|last| self.by_id(last).cloned())
            .unwrap_or_else(|| self.list[at.saturating_sub(1)].clone());
        self.current = heir.id;
        Some((removed, Some(heir)))
    }
}

struct Session {
    name: String,
    id: u32,
    home: Home,
    /// Where a window's program starts when its command names no directory:
    /// where the session was started.
    directory: String,
    windows: Mutex<Windows>,
    /// The id of the pane attached clients are shown.
    shown: AtomicU32,
    /// The size of the terminal of the client that attached or resized last.
    view: Mutex<Option<(u16, u16)>>,
    clients: Mutex<Vec<Client>>,
    next_client_id: AtomicU64,
    /// Every connection being served, attached or not.
    conns: Mutex<Vec<Weak<PipeConn>>>,
    /// The session is being killed: its windows go without one of them
    /// being shown in place of another.
    dying: AtomicBool,
}

/// Where a session lives, which decides what its end takes with it.
enum Home {
    /// A process of its own, which ends when the session does: a console
    /// handed over by Windows when the server could not be reached.
    Process,
    /// The server, which goes on for its other sessions.
    Server {
        hub: Arc<Hub>,
        /// Closes the session's pipe listener.
        door: ListenerCloser,
    },
}

impl Home {
    /// What `TMUX` names as the socket: the pipe of whatever holds the
    /// session.
    fn socket(&self, session_name: &str) -> Result<String> {
        match self {
            Home::Process => session::pipe_path(session_name),
            Home::Server { .. } => session::server_pipe_path(),
        }
    }

    /// The ids of a new window and of its pane: no other has them for as
    /// long as the process runs.
    fn next_window_and_pane(&self) -> (u32, u32) {
        static LONE_WINDOW: AtomicU32 = AtomicU32::new(0);
        static LONE_PANE: AtomicU32 = AtomicU32::new(0);
        let (window, pane) = match self {
            Home::Process => (&LONE_WINDOW, &LONE_PANE),
            Home::Server { hub, .. } => (&hub.next_window, &hub.next_pane),
        };
        (
            window.fetch_add(1, Ordering::SeqCst),
            pane.fetch_add(1, Ordering::SeqCst),
        )
    }
}

impl Session {
    /// A session with no window yet. It is not one until it has its first.
    fn new(name: String, id: u32, directory: String, home: Home) -> Arc<Session> {
        Arc::new(Session {
            name,
            id,
            home,
            directory,
            windows: Mutex::new(Windows::default()),
            shown: AtomicU32::new(0),
            view: Mutex::new(None),
            clients: Mutex::new(Vec::new()),
            next_client_id: AtomicU64::new(1),
            conns: Mutex::new(Vec::new()),
            dying: AtomicBool::new(false),
        })
    }

    /// Adds a window whose pane `start` makes. The first window is the
    /// current one.
    fn open_window(
        self: &Arc<Self>,
        name: Option<String>,
        index: Option<u32>,
        start: impl FnOnce(Seat) -> Result<Arc<Pane>>,
    ) -> Result<Arc<Window>> {
        // Held until the window is listed: a program that ends at once must
        // find its window there to remove it.
        let mut windows = self.windows.lock().unwrap();
        let index = match index {
            Some(index) if windows.list.iter().any(|window| window.index == index) => {
                anyhow::bail!("index {index} in use")
            }
            Some(index) => index,
            None => windows.lowest_free_index(),
        };
        let (window_id, pane_id) = self.home.next_window_and_pane();
        let pane = start(Seat {
            ids: Ids {
                server_pid: std::process::id(),
                session: self.id,
                window: window_id,
                pane: pane_id,
            },
            session: Arc::downgrade(self),
            session_name: self.name.clone(),
            socket: self.home.socket(&self.name)?,
        })?;
        let window = Arc::new(Window {
            id: window_id,
            index,
            name: Mutex::new(name),
            pane,
        });
        log(&format!(
            "session {} has window @{window_id} at {index} with pane %{pane_id}",
            self.name
        ));
        if windows.list.is_empty() {
            windows.current = window_id;
            self.shown.store(pane_id, Ordering::SeqCst);
        }
        let at = windows
            .list
            .iter()
            .position(|listed| listed.index > index)
            .unwrap_or(windows.list.len());
        windows.list.insert(at, window.clone());
        Ok(window)
    }

    /// Opens the window a client asked for and returns its id and its
    /// pane's.
    fn new_window(self: &Arc<Self>, request: NewWindow) -> Result<(u32, u32)> {
        let command = if request.command.is_empty() {
            vec![crate::launch::default_shell()]
        } else {
            request.command
        };
        let directory = if request.directory.is_empty() {
            self.directory.clone()
        } else {
            request.directory
        };
        // The size of the window beside it, which is the attached terminal's.
        let (cols, rows) = self.current_pane().map_or((0, 0), |pane| pane.size());
        let name = (!request.name.is_empty()).then_some(request.name);
        let window = self.open_window(name, request.index, |seat| {
            start_pane(
                &Program {
                    command: &command,
                    cols,
                    rows,
                    directory: &directory,
                    legacy: None,
                    policy: ExitPolicy::default(),
                },
                seat,
            )
        })?;
        if request.select {
            self.select_window(window.id);
        }
        Ok((window.id, window.pane.id))
    }

    fn current_pane(&self) -> Option<Arc<Pane>> {
        let windows = self.windows.lock().unwrap();
        windows
            .by_id(windows.current)
            .map(|window| window.pane.clone())
    }

    fn pane(&self, id: u32) -> Option<Arc<Pane>> {
        let windows = self.windows.lock().unwrap();
        windows
            .list
            .iter()
            .map(|window| &window.pane)
            .find(|pane| pane.id == id)
            .cloned()
    }

    fn panes(&self) -> Vec<Arc<Pane>> {
        let windows = self.windows.lock().unwrap();
        windows
            .list
            .iter()
            .map(|window| window.pane.clone())
            .collect()
    }

    fn window_count(&self) -> usize {
        self.windows.lock().unwrap().list.len()
    }

    /// Makes a window the current one. False when the session has none with
    /// that id.
    fn select_window(&self, id: u32) -> bool {
        let pane = {
            let mut windows = self.windows.lock().unwrap();
            let Some(pane) = windows.by_id(id).map(|window| window.pane.clone()) else {
                return false;
            };
            windows.make_current(id);
            pane
        };
        self.show(&pane);
        true
    }

    fn rename_window(&self, id: u32, name: String) -> bool {
        let windows = self.windows.lock().unwrap();
        let Some(window) = windows.by_id(id) else {
            return false;
        };
        *window.name.lock().unwrap() = Some(name);
        true
    }

    /// Puts a pane in front of the attached clients, at their size.
    fn show(&self, pane: &Pane) {
        if self.shown.swap(pane.id, Ordering::SeqCst) == pane.id || self.client_count() == 0 {
            return;
        }
        if let Some((cols, rows)) = *self.view.lock().unwrap() {
            pane.resize(cols, rows);
        }
        match &pane.backend {
            // Under the model's lock, so the pump sends nothing of this
            // pane's between what the screen holds and the screen itself.
            Backend::Pty(pty) => {
                let parser = pty.parser.lock().unwrap();
                self.broadcast(&ServerMsg::Repaint(screen_bytes(parser.screen())));
            }
            Backend::Legacy(_) => {
                self.broadcast(&ServerMsg::Repaint(
                    LEGACY_WINDOW_NOTICE.as_bytes().to_vec(),
                ));
            }
        }
    }

    /// A pane's program has ended. Its window ends with it, unless it failed
    /// in a pane that keeps failures: that one stays, holding the final
    /// screen.
    fn pane_ended(&self, pane: &Arc<Pane>, code: i32) {
        if !pane.keeps(code) {
            self.close_window(pane.window, code);
            return;
        }
        log(&format!(
            "program failed with code {code}; keeping pane %{}",
            pane.id
        ));
        *pane.exited.lock().unwrap() = Some(code);
        pane.release();
        if self.window_count() == 1 {
            // There is nothing left to drive: attached clients are told, and
            // return to their shell.
            self.broadcast(&ServerMsg::Exited(code));
            self.clients.lock().unwrap().clear();
        }
    }

    /// Takes a window out of the session. The session ends with its last.
    fn close_window(&self, id: u32, code: i32) {
        let is_only = {
            let windows = self.windows.lock().unwrap();
            windows.list.len() == 1 && windows.by_id(id).is_some()
        };
        if is_only && self.client_count() > 0 {
            // While the session still lists its window: one with none would
            // look gone to a command, yet hold its name.
            self.broadcast(&ServerMsg::Exited(code));
            // Let the per-client writer threads drain before the pipe
            // disappears.
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        let (heir, left) = {
            let mut windows = self.windows.lock().unwrap();
            let Some((closed, heir)) = windows.remove(id) else {
                return;
            };
            closed.pane.release();
            (heir, windows.list.len())
        };
        log(&format!("session {} lost window @{id}", self.name));
        if left == 0 {
            self.leave(code);
        } else if let Some(heir) = heir {
            if !self.dying.load(Ordering::SeqCst) {
                self.show(&heir.pane);
            }
        }
    }

    /// Ends a window and its program. False when the session has none with
    /// that id.
    fn kill_window(&self, id: u32) -> bool {
        let pane = {
            let windows = self.windows.lock().unwrap();
            windows.by_id(id).map(|window| window.pane.clone())
        };
        match pane {
            Some(pane) => {
                self.end_pane(&pane);
                true
            }
            None => false,
        }
    }

    fn end_pane(&self, pane: &Arc<Pane>) {
        // A kept pane has no program left; ending it removes its window.
        match pane.exit_code() {
            Some(code) => self.close_window(pane.window, code),
            None => pane.kill_program(),
        }
    }

    /// Ends every window, and with the last of them the session.
    fn kill(&self) {
        self.dying.store(true, Ordering::SeqCst);
        for pane in self.panes() {
            self.end_pane(&pane);
        }
    }

    /// The session is over: there is nothing left to run, show or keep.
    fn leave(&self, code: i32) {
        let Home::Server { hub, door } = &self.home else {
            std::process::exit(code);
        };
        log(&format!("session {} ended with code {code}", self.name));
        door.close();
        self.clients.lock().unwrap().clear();
        // The session's name stays listed while a connection to it is open.
        for conn in self.conns.lock().unwrap().drain(..) {
            if let Some(conn) = conn.upgrade() {
                conn.hang_up();
            }
        }
        hub.forget(&self.name);
    }

    /// Notes a connection so the session's end can close it.
    fn remember(&self, conn: &Arc<PipeConn>) {
        let mut conns = self.conns.lock().unwrap();
        conns.retain(|known| known.strong_count() > 0);
        conns.push(Arc::downgrade(conn));
    }

    /// Queues a message for every attached client.
    ///
    /// Never blocks: each client owns a bounded queue drained by its own
    /// writer thread. A client that fills its queue is dropped, because one
    /// unresponsive terminal must not be able to freeze the session.
    fn broadcast(&self, msg: &ServerMsg) {
        let mut dead = Vec::new();
        {
            let clients = self.clients.lock().unwrap();
            for client in clients.iter() {
                if client.outbound.try_send(msg.clone()).is_err() {
                    dead.push(client.id);
                }
            }
        }
        if !dead.is_empty() {
            log(&format!("dropping unresponsive clients: {dead:?}"));
            let mut clients = self.clients.lock().unwrap();
            clients.retain(|c| !dead.contains(&c.id));
        }
    }

    fn attach(&self, conn: Arc<PipeConn>) -> u64 {
        let id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        let pid = conn.client_process_id();
        let (outbound, inbox) = std::sync::mpsc::sync_channel::<ServerMsg>(OUTBOUND_QUEUE);

        // One writer thread per client. Blocking here only ever affects the
        // client that is not reading.
        std::thread::spawn(move || {
            while let Ok(msg) = inbox.recv() {
                if msg.write_to(&mut &*conn).is_err() {
                    break;
                }
            }
        });

        self.clients
            .lock()
            .unwrap()
            .push(Client { id, outbound, pid });
        id
    }

    fn detach(&self, id: u64) {
        self.clients.lock().unwrap().retain(|c| c.id != id);
    }

    fn client_pids(&self) -> Vec<u32> {
        let clients = self.clients.lock().unwrap();
        clients.iter().filter_map(|c| c.pid).collect()
    }

    fn client_count(&self) -> u32 {
        self.clients.lock().unwrap().len() as u32
    }

    fn tree(&self) -> Tree {
        let windows = self.windows.lock().unwrap();
        Tree {
            server_pid: std::process::id(),
            session: self.id,
            clients: self.client_count(),
            windows: windows
                .list
                .iter()
                .map(|window| WindowFacts {
                    id: window.id,
                    index: window.index,
                    name: window.name(),
                    current: window.id == windows.current,
                    last: windows.last == Some(window.id),
                    panes: vec![window.pane.facts()],
                })
                .collect(),
        }
    }
}

/// The server: one process that holds every session started through it, as
/// tmux's server does. It starts with the first session and ends with the
/// last.
#[derive(Default)]
pub struct Hub {
    sessions: Mutex<Vec<(String, Arc<Session>)>>,
    next_session: AtomicU32,
    next_window: AtomicU32,
    next_pane: AtomicU32,
}

impl Hub {
    /// Starts a session and serves it on its own pipe.
    fn open(self: &Arc<Self>, request: NewSession) -> Result<()> {
        if request.command.is_empty() {
            anyhow::bail!("no program was named for session {:?}", request.name);
        }
        // Claim the name first, as `run` does.
        let listener = bind(&request.name)?;
        let name = request.name.clone();
        self.host(name, listener, request.directory.clone(), |seat| {
            start_pane(&Program::of(&request), seat)
        })
    }

    /// Takes over a console Windows handed to another wmux process, and
    /// returns the name its session was given.
    fn adopt(self: &Arc<Self>, adoption: Adoption) -> Result<String> {
        // SAFETY: the sender duplicated these handles into this process for
        // it to own; nothing else here knows their values.
        let handoff = unsafe { Handoff::adopted(adoption) };
        let (name, listener) = handoff::claim_name(&handoff.session_base())?;
        let (pty, command) = handoff.into_pty()?;
        let (cols, rows) = handoff::HANDOFF_SIZE;
        self.host(name.clone(), listener, String::new(), |seat| {
            Ok(foreign_pane(
                pty,
                cols,
                rows,
                command,
                handoff::HANDOFF_POLICY,
                seat,
            ))
        })?;
        Ok(name)
    }

    /// Gives a session its id and its place in the server, starts its first
    /// window's pane with `start`, lists it and serves it on its own pipe.
    fn host(
        self: &Arc<Self>,
        name: String,
        listener: PipeListener,
        directory: String,
        start: impl FnOnce(Seat) -> Result<Arc<Pane>>,
    ) -> Result<()> {
        // Held until the session is listed: a program that ends at once must
        // find its session there to remove it.
        let mut sessions = self.sessions.lock().unwrap();
        let sess = Session::new(
            name.clone(),
            self.next_session.fetch_add(1, Ordering::SeqCst),
            directory,
            Home::Server {
                hub: self.clone(),
                door: listener.closer(),
            },
        );
        sess.open_window(None, None, start)?;
        log(&format!("session {name} is ${}", sess.id));
        sessions.push((name, sess.clone()));
        drop(sessions);
        std::thread::spawn(move || {
            if let Err(e) = serve(listener, sess) {
                log(&format!("session listener ended: {e:#}"));
            }
        });
        Ok(())
    }

    /// A session has ended. The server ends with its last one, as tmux's
    /// does (`exit-empty`).
    fn forget(&self, name: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|(listed, _)| listed != name);
        if sessions.is_empty() {
            log("the last session ended; the server ends with it");
            std::process::exit(0);
        }
    }

    fn exit_if_empty(&self) {
        if self.sessions.lock().unwrap().is_empty() {
            log("no sessions; the server ends");
            std::process::exit(0);
        }
    }

    /// Ends every session. Each one's removal is what ends the server.
    fn kill_sessions(&self) {
        // Not under the lock: a kept session removes itself as it is killed.
        let sessions: Vec<Arc<Session>> = {
            let listed = self.sessions.lock().unwrap();
            listed.iter().map(|(_, sess)| sess.clone()).collect()
        };
        for sess in sessions {
            sess.kill();
        }
    }

    /// Answers one request made of the server itself.
    fn answer(self: &Arc<Self>, conn: PipeConn) {
        let Ok(request) = ClientMsg::read_from(&mut &conn) else {
            return;
        };
        let reply = match request {
            ClientMsg::NewSession(request) => match self.open(request) {
                Ok(()) => ServerMsg::Done,
                Err(e) => ServerMsg::Error(format!("{e:#}")),
            },
            ClientMsg::AdoptSession(adoption) => match self.adopt(adoption) {
                Ok(name) => ServerMsg::Adopted(name),
                Err(e) => ServerMsg::Error(format!("{e:#}")),
            },
            ClientMsg::KillServer => {
                log("kill-server");
                // Answered first: the last session to go takes the server,
                // and this thread, with it.
                let _ = ServerMsg::Done.write_to(&mut &conn);
                self.kill_sessions();
                self.exit_if_empty();
                return;
            }
            _ => ServerMsg::Error("that is asked of a session, not of the server".into()),
        };
        let _ = reply.write_to(&mut &conn);
        // A server that failed to start its first session has nothing to
        // wait for.
        self.exit_if_empty();
    }
}

/// Runs the server in the current process. Never returns normally: the
/// process exits when its last session ends.
pub fn run_hub() -> Result<()> {
    let sid = session::current_user_sid()?;
    let path = session::server_pipe_path_for(&sid);
    let mut listener =
        PipeListener::bind(&path, &sid).context("a wmux server is already running")?;
    log(&format!("server listening on {path}"));
    leave_the_callers_directory();

    let hub = Arc::new(Hub::default());
    let unused = hub.clone();
    std::thread::spawn(move || {
        std::thread::sleep(FIRST_SESSION_WAIT);
        unused.exit_if_empty();
    });
    loop {
        match listener.accept() {
            Ok(Some(conn)) => {
                let hub = hub.clone();
                std::thread::spawn(move || hub.answer(conn));
            }
            Ok(None) => return Ok(()),
            Err(e) => {
                log(&format!("accept failed: {e:#}"));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// The server starts in the directory of whoever asked for the first session
/// and would keep that directory from being removed or renamed for as long
/// as it runs. Each program is started in the directory its client names.
fn leave_the_callers_directory() {
    let home = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    if let Err(e) = std::env::set_current_dir(&home) {
        log(&format!("could not move to {}: {e}", home.display()));
    }
}

/// Runs a session server in the current process. Never returns normally: it
/// exits the process when the child terminates or a client asks it to.
pub fn run(
    name: &str,
    command: &[String],
    cols: u16,
    rows: u16,
    mode: Mode,
    policy: ExitPolicy,
) -> Result<()> {
    // Claim the name first. If another server already owns it we want to fail
    // now rather than after spawning a shell nobody can reach.
    let listener = bind(name)?;

    let legacy = match mode {
        Mode::Pty => None,
        Mode::Legacy { history } => Some(history),
    };
    let program = Program {
        command,
        cols,
        rows,
        directory: "",
        legacy,
        policy,
    };
    let sess = Session::new(name.to_string(), 0, String::new(), Home::Process);
    sess.open_window(None, None, |seat| start_pane(&program, seat))?;
    serve(listener, sess)
}

impl<'a> Program<'a> {
    /// The program a new session asks for.
    fn of(request: &'a NewSession) -> Program<'a> {
        Program {
            command: &request.command,
            cols: request.cols,
            rows: request.rows,
            directory: &request.directory,
            legacy: request.legacy,
            policy: ExitPolicy {
                keep_failed: request.keep_failed,
            },
        }
    }
}

/// Starts a program in the kind of console it asks for.
fn start_pane(program: &Program, seat: Seat) -> Result<Arc<Pane>> {
    if program.command.is_empty() {
        anyhow::bail!("no program was named");
    }
    match program.legacy {
        Some(history) => start_legacy(program, history, seat),
        None => start_pty(program, seat),
    }
}

/// A pseudoconsole somebody else created, handed to wmux to host.
pub(crate) struct ForeignPty {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn std::io::Write + Send>,
    pub control: Box<dyn PtyControl>,
    /// Blocks until the program ends and returns its exit code.
    pub wait: Box<dyn FnOnce() -> i32 + Send>,
}

/// Hosts a pseudoconsole that was created elsewhere: the default-terminal
/// handoff, where OpenConsole owns the console and wmux gets its pipes.
pub(crate) fn run_foreign(
    listener: PipeListener,
    name: &str,
    pty: ForeignPty,
    cols: u16,
    rows: u16,
    command: String,
    policy: ExitPolicy,
) -> Result<()> {
    let sess = Session::new(name.to_string(), 0, String::new(), Home::Process);
    sess.open_window(None, None, |seat| {
        Ok(foreign_pane(pty, cols, rows, command, policy, seat))
    })?;
    serve(listener, sess)
}

/// Makes a pane of a pseudoconsole that was created elsewhere.
fn foreign_pane(
    pty: ForeignPty,
    cols: u16,
    rows: u16,
    command: String,
    policy: ExitPolicy,
    seat: Seat,
) -> Arc<Pane> {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let mut control = pty.control;
    // The console was created at whatever size its program asked for. Make it
    // agree with the model before the first byte is parsed.
    if let Err(e) = control.resize(cols, rows) {
        log(&format!("initial resize to {cols}x{rows} failed: {e:#}"));
    }
    let pane = Pane::new(
        seat,
        Backend::Pty(Box::new(Pty {
            parser: Mutex::new(vt100::Parser::new(rows, cols, SCROLLBACK_LINES)),
            writer: Mutex::new(pty.writer),
            control: Mutex::new(control),
            size: Mutex::new((cols, rows)),
        })),
        command,
        policy,
    );
    let pump = spawn_pty_pump(pane.clone(), pty.reader);
    let reaper = pane.clone();
    let wait = pty.wait;
    std::thread::spawn(move || {
        let code = wait();
        log(&format!("handed-off program exited with code {code}"));
        // The program can exit before its last output has crossed the pipe.
        // A kept session exists to show that output, so wait for the console
        // host to close the pipe, within reason.
        let deadline = std::time::Instant::now() + FINAL_OUTPUT_WAIT;
        while !pump.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        reaper.finish(code);
    });
    pane
}

/// Claims a session name by creating its pipe.
pub(crate) fn bind(name: &str) -> Result<PipeListener> {
    session::validate_name(name)?;
    let sid = session::current_user_sid()?;
    let path = session::pipe_path_for(&sid, name);
    let listener = PipeListener::bind(&path, &sid)
        .with_context(|| format!("session {name:?} is already running"))?;
    log(&format!("listening on {}", listener.path()));
    Ok(listener)
}

fn serve(mut listener: PipeListener, sess: Arc<Session>) -> Result<()> {
    // Accept loop. Each client gets a thread; there are never many.
    loop {
        match listener.accept() {
            Ok(Some(conn)) => {
                let sess = sess.clone();
                std::thread::spawn(move || {
                    if let Err(e) = serve_client(sess, conn) {
                        log(&format!("client handler ended: {e:#}"));
                    }
                });
            }
            // The session ended in a server that goes on.
            Ok(None) => return Ok(()),
            Err(e) => {
                log(&format!("accept failed: {e:#}"));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// Starts a program in a pseudoconsole of its own.
fn start_pty(program: &Program, seat: Seat) -> Result<Arc<Pane>> {
    let command = program.command;
    let (cols, rows) = (program.cols.max(1), program.rows.max(1));
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("failed to create a pseudoconsole")?;

    let mut builder = CommandBuilder::new(&command[0]);
    for arg in &command[1..] {
        builder.arg(arg);
    }
    if !program.directory.is_empty() {
        builder.cwd(program.directory);
    } else if let Ok(cwd) = std::env::current_dir() {
        builder.cwd(cwd);
    }
    // Let programs inside the session know they are hosted by wmux, and give
    // them a terminal type that implies VT support.
    builder.env(session::SESSION_ENV, &seat.session_name);
    builder.env("TERM", "xterm-256color");
    for (variable, value) in crate::tmux::session_environment(&seat.socket, seat.ids) {
        builder.env(variable, value);
    }

    let child = pair
        .slave
        .spawn_command(builder)
        .with_context(|| format!("failed to start {:?}", command[0]))?;
    // Dropping the slave here is what lets the pty signal EOF once the child
    // and all its descendants have exited.
    drop(pair.slave);

    let killer = child.clone_killer();
    let reader = pair
        .master
        .try_clone_reader()
        .context("failed to clone the pty reader")?;
    let writer = pair
        .master
        .take_writer()
        .context("failed to take the pty writer")?;

    let pane = Pane::new(
        seat,
        Backend::Pty(Box::new(Pty {
            parser: Mutex::new(vt100::Parser::new(rows, cols, SCROLLBACK_LINES)),
            writer: Mutex::new(writer),
            control: Mutex::new(Box::new(OwnedPty {
                master: Some(pair.master),
                killer,
            })),
            size: Mutex::new((cols, rows)),
        })),
        command.join(" "),
        program.policy,
    );

    spawn_pty_pump(pane.clone(), reader);
    spawn_child_reaper(pane.clone(), child);
    Ok(pane)
}

/// Starts a program in a hidden console of its own, with `history` rows of
/// scrollback.
fn start_legacy(program: &Program, history: u16, seat: Seat) -> Result<Arc<Pane>> {
    let mut environment = vec![(session::SESSION_ENV.to_string(), seat.session_name.clone())];
    for (variable, value) in crate::tmux::session_environment(&seat.socket, seat.ids) {
        environment.push((variable.to_string(), value));
    }
    let legacy = Legacy::spawn(&ConsoleStart {
        command: program.command,
        cols: program.cols.max(1),
        rows: program.rows.max(1),
        history,
        directory: program.directory,
        environment: &environment,
    })?;
    let pane = Pane::new(
        seat,
        Backend::Legacy(legacy),
        format!("[legacy] {}", program.command.join(" ")),
        program.policy,
    );

    let reaper = pane.clone();
    std::thread::spawn(move || {
        let Backend::Legacy(legacy) = &reaper.backend else {
            unreachable!()
        };
        let code = legacy.wait();
        log(&format!("legacy program exited with code {code}"));
        reaper.finish(code);
    });
    Ok(pane)
}

/// Streams pty output into the terminal model and out to the clients
/// attached to the session, while the pane is the one it shows.
fn spawn_pty_pump(
    pane: Arc<Pane>,
    mut reader: Box<dyn Read + Send>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let Backend::Pty(pty) = &pane.backend else {
            return;
        };
        let mut buf = vec![0u8; PTY_CHUNK];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    // The model first, and held while the chunk goes out, so
                    // a client attaching or a window being selected right now
                    // cannot see a screen that is behind the live stream.
                    let mut parser = pty.parser.lock().unwrap();
                    parser.process(chunk);
                    if let Some(sess) = pane.session.upgrade() {
                        if sess.shown.load(Ordering::SeqCst) == pane.id {
                            sess.broadcast(&ServerMsg::Output(chunk.to_vec()));
                        }
                    }
                }
                Err(e) => {
                    log(&format!("pty read failed: {e}"));
                    break;
                }
            }
        }
    })
}

/// Waits for the child and takes its pane down when it exits.
fn spawn_child_reaper(pane: Arc<Pane>, mut child: Box<dyn portable_pty::Child + Send + Sync>) {
    std::thread::spawn(move || {
        let code = match child.wait() {
            Ok(status) => status.exit_code() as i32,
            Err(e) => {
                log(&format!("waiting for the child failed: {e}"));
                -1
            }
        };
        if pane.keeps(code) {
            // ConPTY can still be rendering the program's last output; a kept
            // pane exists to show it. The pipe never reaches EOF here (the
            // pty stays open), so there is nothing better to wait on.
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        pane.finish(code);
    });
}

fn serve_client(sess: Arc<Session>, conn: PipeConn) -> Result<()> {
    let conn = Arc::new(conn);
    sess.remember(&conn);
    let mut attached: Option<u64> = None;
    // The pane the client named for its requests, if it named one.
    let mut addressed: Option<Arc<Pane>> = None;

    let result = (|| -> Result<()> {
        loop {
            let msg = match ClientMsg::read_from(&mut &*conn) {
                Ok(m) => m,
                // Peer closed: treat as an implicit detach.
                Err(_) => return Ok(()),
            };
            // The session can lose its last window while a request is on its
            // way.
            let Some(pane) = addressed.clone().or_else(|| sess.current_pane()) else {
                return Ok(());
            };
            match msg {
                ClientMsg::Pane(id) => match sess.pane(id) {
                    Some(pane) => addressed = Some(pane),
                    None => {
                        ServerMsg::Error(format!("can't find pane: %{id}"))
                            .write_to(&mut &*conn)?;
                        return Ok(());
                    }
                },
                ClientMsg::Attach { cols, rows } => {
                    if pane.repaint().is_none() {
                        ServerMsg::Error(LEGACY_ATTACH_UNSUPPORTED.into()).write_to(&mut &*conn)?;
                        return Ok(());
                    }
                    *sess.view.lock().unwrap() = Some((cols, rows));
                    pane.resize(cols, rows);
                    // Repaint after the resize, and before registering, so the
                    // client sees exactly one copy of the current screen and
                    // then only subsequent output.
                    let screen = pane.repaint().unwrap_or_default();
                    ServerMsg::Repaint(screen).write_to(&mut &*conn)?;
                    // A kept session shows its last screen and how it ended,
                    // then lets the client go: there is nothing left to drive.
                    if let Some(code) = pane.exit_code().filter(|_| sess.window_count() == 1) {
                        ServerMsg::Exited(code).write_to(&mut &*conn)?;
                        return Ok(());
                    }
                    attached = Some(sess.attach(conn.clone()));
                }
                ClientMsg::Input(bytes) => match pane.input(&bytes) {
                    // Typed at a window whose program has ended: the client
                    // is still attached to the session.
                    Err(e) if attached.is_some() => log(&format!("input dropped: {e:#}")),
                    sent => sent?,
                },
                ClientMsg::Keys(keys) => {
                    if let Err(e) = pane.keys(&keys) {
                        log(&format!("sending keys failed: {e:#}"));
                    }
                }
                ClientMsg::Resize { cols, rows } => {
                    if addressed.is_none() {
                        *sess.view.lock().unwrap() = Some((cols, rows));
                    }
                    pane.resize(cols, rows);
                }
                ClientMsg::Detach => return Ok(()),
                ClientMsg::Kill => {
                    sess.kill();
                    return Ok(());
                }
                ClientMsg::DetachClients => {
                    let n = sess.client_count();
                    log(&format!("detaching {n} client(s) on request"));
                    sess.broadcast(&ServerMsg::Detached);
                    // Let the writer threads deliver the notice before the
                    // client list is torn down.
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    sess.clients.lock().unwrap().clear();
                }
                ClientMsg::Capture => {
                    let text = pane.capture_text();
                    ServerMsg::CaptureReply(text).write_to(&mut &*conn)?;
                }
                ClientMsg::Snapshot { scrollback } => {
                    let reply = match pane.snapshot(scrollback as usize) {
                        Ok(snap) => ServerMsg::Snapshot(snap),
                        Err(e) => ServerMsg::Error(format!("{e:#}")),
                    };
                    reply.write_to(&mut &*conn)?;
                }
                ClientMsg::Clients => {
                    ServerMsg::ClientsReply(sess.client_pids()).write_to(&mut &*conn)?;
                }
                ClientMsg::Info => {
                    let (cols, rows) = pane.size();
                    ServerMsg::InfoReply {
                        cols,
                        rows,
                        clients: sess.client_count(),
                        exited: pane.exit_code(),
                        command: pane.command.clone(),
                        ids: Ids {
                            server_pid: std::process::id(),
                            session: sess.id,
                            window: pane.window,
                            pane: pane.id,
                        },
                    }
                    .write_to(&mut &*conn)?;
                }
                ClientMsg::Tree => ServerMsg::Tree(sess.tree()).write_to(&mut &*conn)?,
                ClientMsg::NewWindow(request) => {
                    let reply = match sess.new_window(request) {
                        Ok((window, pane)) => ServerMsg::Opened { window, pane },
                        Err(e) => ServerMsg::Error(format!("create window failed: {e:#}")),
                    };
                    reply.write_to(&mut &*conn)?;
                }
                ClientMsg::SelectWindow(id) => {
                    done_if(sess.select_window(id), id).write_to(&mut &*conn)?;
                }
                ClientMsg::KillWindow(id) => {
                    done_if(sess.kill_window(id), id).write_to(&mut &*conn)?;
                }
                ClientMsg::RenameWindow { window, name } => {
                    done_if(sess.rename_window(window, name), window).write_to(&mut &*conn)?;
                }
                ClientMsg::NewSession(_) | ClientMsg::AdoptSession(_) | ClientMsg::KillServer => {
                    ServerMsg::Error("that is asked of the server, not of a session".into())
                        .write_to(&mut &*conn)?;
                }
            }
        }
    })();

    if let Some(id) = attached {
        sess.detach(id);
    }
    result
}

/// The reply to a request about the window with this id: done, or tmux's
/// words for a window that is not there.
fn done_if(found: bool, window: u32) -> ServerMsg {
    if found {
        ServerMsg::Done
    } else {
        ServerMsg::Error(format!("can't find window: @{window}"))
    }
}

/// Appends a line to `%LOCALAPPDATA%\wmux\wmux.log` when `WMUX_LOG` is set.
///
/// A detached server has no console, so this is the only way to see what it
/// is doing. Off by default to avoid writing to disk during normal use.
pub fn log(message: &str) {
    if std::env::var_os("WMUX_LOG").is_none() {
        return;
    }
    let Some(dir) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let dir = std::path::Path::new(&dir).join("wmux");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("wmux.log"))
    {
        let _ = writeln!(f, "[{}] {}", std::process::id(), message);
    }
}
