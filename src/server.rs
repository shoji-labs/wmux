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
use crate::layout::{Direction, Layout, Rect, Split};
use crate::legacy::{ConsoleStart, Legacy};
use crate::pipe::{ListenerCloser, PipeConn, PipeListener};
use crate::protocol::{
    Adoption, ClientMsg, Ids, NewSession, NewWindow, PaneFacts, PaneStep, ServerMsg, SplitWindow,
    Tree, WindowFacts,
};
use crate::session;
use crate::snapshot::{cells, Snapshot};
use crate::status::{Clock, StatusLine, WindowTab, STATUS_ROWS};
use crate::viewport::{Showing, Viewport};

/// How much scrollback the session model retains, in lines.
const SCROLLBACK_LINES: usize = 10_000;

/// What a screen model holds after a vt100 panic emptied it, so a capture or
/// an attach shows why the screen is gone instead of a blank.
const MODEL_RESET_NOTICE: &str =
    "[wmux: this screen was lost to an internal error; it fills again as the program draws]";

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
const LEGACY_WINDOW_NOTICE: &str = "\x1b[0m\x1b[H\x1b[2J\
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

/// An empty screen model. vt100 takes (rows, cols).
fn new_model(cols: u16, rows: u16) -> vt100::Parser {
    vt100::Parser::new(cells(rows), cells(cols), SCROLLBACK_LINES)
}

struct Pty {
    parser: Mutex<vt100::Parser>,
    writer: Mutex<Box<dyn std::io::Write + Send>>,
    control: Mutex<Box<dyn PtyControl>>,
    size: Mutex<(u16, u16)>,
}

impl Pty {
    /// Runs `f` against the screen model without letting a vt100 panic take
    /// the session down with it.
    ///
    /// vt100 0.15 panicked on a write over a wide character that a narrower
    /// size had cut in half. That panic killed the pane's pump thread while
    /// the parser's mutex was held: the mutex poisoned, every later lock
    /// panicked too, the pty was never read again, and the program blocked on
    /// its next write for good (#17).
    ///
    /// A panic inside `f` is caught instead: the model is rebuilt at the size
    /// the session has now, holding only [`MODEL_RESET_NOTICE`], and `None`
    /// comes back, so the pump keeps reading and the screen fills again as
    /// the program draws. Keep `f` small: on a panic everything it did is
    /// lost.
    fn with_parser<R>(&self, f: impl FnOnce(&mut vt100::Parser) -> R) -> Option<R> {
        // The size first, its lock dropped before the model's is taken: no
        // path holds both, so the two mutexes can never be taken inverted.
        let (cols, rows) = *self.size.lock().unwrap_or_else(|e| e.into_inner());
        let mut parser = self.parser.lock().unwrap_or_else(|e| e.into_inner());
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut parser))) {
            Ok(r) => Some(r),
            Err(panic) => {
                *parser = new_model(cols, rows);
                parser.process(MODEL_RESET_NOTICE.as_bytes());
                parser.process(b"\r\n");
                let said = panic
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("nothing");
                log(&format!(
                    "vt100 panicked ({said}); screen model reset to {cols}x{rows}"
                ));
                None
            }
        }
    }

    /// Gives the pane a new size and the model with it. False when the pane
    /// already had that size.
    fn sized(&self, cols: u16, rows: u16) -> bool {
        {
            let mut size = self.size.lock().unwrap();
            if *size == (cols, rows) {
                return false;
            }
            *size = (cols, rows);
        }
        // vt100 takes (rows, cols). A panic here rebuilds the model at the
        // size just stored, which is what the console has.
        self.with_parser(|p| p.set_size(cells(rows), cells(cols)));
        true
    }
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
    /// The pane as an attached terminal is shown it beside others. `None`
    /// for a console that is not a pseudoconsole, or without the library
    /// that draws panes: such a pane has its window to itself.
    viewport: Mutex<Option<Viewport>>,
    /// When the pane last became the active one of its window: of the panes
    /// beside another, `select-pane -L` and the like pick the latest.
    active_at: AtomicU64,
}

/// Counts the times a pane became active, across the server.
static ACTIVE_CLOCK: AtomicU64 = AtomicU64::new(1);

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
        let viewport = match &backend {
            Backend::Pty(pty) => {
                let (cols, rows) = *pty.size.lock().unwrap();
                Viewport::new(Rect {
                    left: 0,
                    top: 0,
                    cols,
                    rows,
                })
            }
            Backend::Legacy(_) => None,
        };
        Arc::new(Pane {
            id: seat.ids.pane,
            window: seat.ids.window,
            session: seat.session,
            backend,
            command,
            policy,
            exited: Mutex::new(None),
            killed: AtomicBool::new(false),
            viewport: Mutex::new(viewport),
            active_at: AtomicU64::new(0),
        })
    }

    /// The program wrote `chunk`: into the model, and out to the attached
    /// clients when the pane's window is the one they are shown.
    fn wrote(&self, sess: &Session, pty: &Pty, chunk: &[u8]) {
        // What the terminals hold first, and held while the chunk goes out:
        // a client attaching or a window being selected takes it too, so it
        // cannot interleave between the model and the stream. The model is
        // touched only inside `with_parser`, which contains a vt100 panic.
        let shown = sess.screen.lock().unwrap();
        // The chunk into the model, and if the program left the alternate
        // screen, what the model holds now: the viewport keeps no cells, so
        // what the other screen covered can only come back from the model.
        // A program changing buffers on a terminal of its own is redrawn
        // whole: the terminal itself stays on its alternate screen.
        let (left_alternate, redraw, switched) = pty
            .with_parser(|p| {
                let was_alternate = p.screen().alternate_screen();
                p.process(chunk);
                let now_alternate = p.screen().alternate_screen();
                let left = was_alternate && !now_alternate;
                (
                    left,
                    left.then(|| p.screen().contents_formatted().into_bytes()),
                    (was_alternate != now_alternate).then(|| screen_bytes(p.screen())),
                )
            })
            .unwrap_or((false, None, None));

        let on_terminals = shown.window == self.window && sess.client_count() > 0;
        if on_terminals && !shown.shared {
            // The pane has the terminal to itself, and the terminal answers
            // what the program asks of it.
            if let Some(viewport) = self.viewport.lock().unwrap().as_mut() {
                viewport.output(chunk, Showing::Hidden);
            }
            let disturbed = switched.is_some() || crate::status::disturbed_by(chunk);
            let mut out = match switched {
                Some(screen) => screen,
                None => without_buffer_switches(chunk).into_owned(),
            };
            if disturbed {
                out.extend(sess.status_drawn());
            }
            sess.broadcast(&ServerMsg::Output(out));
            return;
        }
        let focused = shown
            .active
            .as_ref()
            .is_some_and(|active| active.id == self.id);
        let showing = match (on_terminals, focused) {
            (false, _) => Showing::Hidden,
            (true, true) => Showing::Focused,
            (true, false) => Showing::Shown,
        };
        let Some(mut drawn) = self
            .viewport
            .lock()
            .unwrap()
            .as_mut()
            .map(|viewport| viewport.output(chunk, showing))
        else {
            return;
        };
        if !drawn.replies.is_empty() {
            // No terminal answers for a pane that has none to itself.
            use std::io::Write;
            let mut writer = pty.writer.lock().unwrap();
            let _ = writer
                .write_all(&drawn.replies)
                .and_then(|()| writer.flush());
        }
        if showing == Showing::Hidden {
            return;
        }
        if let Some(screen) = &redraw {
            if let Some(viewport) = self.viewport.lock().unwrap().as_mut() {
                drawn.terminal.extend(viewport.redraw(screen));
            }
        }
        if crate::status::disturbed_by(&drawn.terminal) {
            drawn.terminal.extend(sess.status_drawn());
        }
        if showing == Showing::Shown || left_alternate {
            if let Some(active) = &shown.active {
                drawn.terminal.extend(active.cursor());
            }
        }
        sess.broadcast(&ServerMsg::Output(drawn.terminal));
    }

    /// Notes that the pane has become the active one of its window.
    fn activated(&self) {
        self.active_at.store(
            ACTIVE_CLOCK.fetch_add(1, Ordering::SeqCst),
            Ordering::SeqCst,
        );
    }

    /// Gives the pane its place in its window: the size of its console and
    /// where an attached terminal shows it.
    fn place(&self, rect: Rect) {
        self.resize(rect.cols, rect.rows);
        if let Some(viewport) = self.viewport.lock().unwrap().as_mut() {
            viewport.place(rect);
        }
    }

    /// The escape sequences that draw the pane's screen in its place beside
    /// the others.
    fn drawn_in_place(&self) -> Vec<u8> {
        let Backend::Pty(pty) = &self.backend else {
            return Vec::new();
        };
        // Every caller holds `Session::screen`, as the pump does while a chunk
        // goes out: nothing of this pane's lands between the read and the draw.
        let Some(screen) = pty.with_parser(|p| p.screen().contents_formatted().into_bytes()) else {
            return Vec::new();
        };
        match self.viewport.lock().unwrap().as_mut() {
            Some(viewport) => viewport.redraw(&screen),
            None => Vec::new(),
        }
    }

    /// The escape sequences that put the terminal's cursor on the pane's.
    fn cursor(&self) -> Vec<u8> {
        match self.viewport.lock().unwrap().as_mut() {
            Some(viewport) => viewport.cursor(),
            None => Vec::new(),
        }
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
                if !pty.sized(cols, rows) {
                    return;
                }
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
            Backend::Pty(pty) => pty
                .with_parser(|p| Snapshot::from_vt100(p, scrollback))
                .context("the screen model was reset by a vt100 panic"),
            Backend::Legacy(legacy) => legacy.snapshot(scrollback),
        }
    }

    /// The visible screen as plain text, for callers with no terminal.
    fn capture_text(&self) -> String {
        match &self.backend {
            Backend::Pty(pty) => pty
                .with_parser(|p| p.screen().contents())
                .unwrap_or_else(|| MODEL_RESET_NOTICE.to_string()),
            Backend::Legacy(legacy) => legacy
                .snapshot(0)
                .map(|s| s.to_text())
                .unwrap_or_else(|e| format!("[wmux: could not read the console: {e:#}]")),
        }
    }

    fn facts(&self, place: Rect, active: bool, last: bool) -> PaneFacts {
        let (cols, rows) = self.size();
        PaneFacts {
            id: self.id,
            cols,
            rows,
            exited: self.exit_code(),
            command: self.command.clone(),
            active,
            left: place.left,
            top: place.top,
            last,
        }
    }
}

/// The escape sequences that make a terminal show `screen` whatever it
/// showed before: the contents, and the input modes the program asked for.
///
/// Whichever of its buffers the program is on, the terminal stays on the
/// alternate screen the client switched it to: the screen is drawn over it.
fn screen_bytes(screen: &vt100::Screen) -> Vec<u8> {
    const ERASED: &[u8] = b"\x1b[0m\x1b[H\x1b[2J";
    let mut bytes = ERASED.to_vec();
    bytes.extend(screen.state_formatted().into_bytes());
    bytes
}

/// The switches between a terminal's main and alternate buffers (DECSET
/// 1049, 1047 and 47, set or reset), exactly as programs send them.
const BUFFER_SWITCHES: [&[u8]; 6] = [
    b"\x1b[?1049h",
    b"\x1b[?1049l",
    b"\x1b[?1047h",
    b"\x1b[?1047l",
    b"\x1b[?47h",
    b"\x1b[?47l",
];

/// A program's output without its buffer switches. The attached terminal is
/// held on its alternate screen (`console::AlternateScreen`), so the shell
/// that attached gets its screen back on detach; a program changing buffers
/// is redrawn from the model instead (`Pane::wrote`).
fn without_buffer_switches(chunk: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    const ESC: u8 = 0x1b;
    if !chunk.contains(&ESC) {
        return std::borrow::Cow::Borrowed(chunk);
    }
    let mut kept = Vec::with_capacity(chunk.len());
    let mut rest = chunk;
    'scan: while let Some((&first, tail)) = rest.split_first() {
        if first == ESC {
            for switch in BUFFER_SWITCHES {
                if rest.starts_with(switch) {
                    rest = &rest[switch.len()..];
                    continue 'scan;
                }
            }
        }
        kept.push(first);
        rest = tail;
    }
    std::borrow::Cow::Owned(kept)
}

/// What an attached terminal is put into before panes are drawn on it side
/// by side: its other buffer, erased, and out of the modes a program that had
/// the whole terminal may have left it in (mouse reports would carry the
/// terminal's coordinates, not a pane's).
const SHARED_SCREEN: &[u8] =
    b"\x1b[?1049h\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[0m\x1b[H\x1b[2J";

/// A window of a session.
struct Window {
    id: u32,
    index: u32,
    /// `None` while the window is named after its program.
    name: Mutex<Option<String>>,
    panes: Mutex<Panes>,
}

/// A window's panes and how it is divided among them.
struct Panes {
    /// In the order of the layout, which is the order of their indexes.
    list: Vec<Arc<Pane>>,
    layout: Layout,
    /// The id of the pane that takes the keys.
    active: u32,
    /// The id of the pane that was active before it.
    last: Option<u32>,
}

impl Panes {
    fn of_one(pane: Arc<Pane>) -> Panes {
        let (cols, rows) = pane.size();
        pane.activated();
        Panes {
            layout: Layout::of_one_pane(pane.id, cols, rows),
            active: pane.id,
            last: None,
            list: vec![pane],
        }
    }

    fn by_id(&self, id: u32) -> Option<&Arc<Pane>> {
        self.list.iter().find(|pane| pane.id == id)
    }

    fn active(&self) -> Arc<Pane> {
        self.by_id(self.active).unwrap_or(&self.list[0]).clone()
    }

    /// Makes `id` the active pane and remembers the one that was.
    fn activate(&mut self, id: u32) {
        if self.active == id {
            return;
        }
        self.last = Some(self.active);
        self.active = id;
        if let Some(pane) = self.by_id(id) {
            pane.activated();
        }
    }

    /// Gives every pane the place the layout has for it, and puts the list
    /// in the layout's order.
    fn lay_out(&mut self) {
        let places = self.layout.panes();
        self.list
            .sort_by_key(|pane| places.iter().position(|(id, _)| *id == pane.id));
        for (id, rect) in places {
            if let Some(pane) = self.by_id(id) {
                pane.place(rect);
            }
        }
    }

    /// Fits the window to a terminal of this size.
    fn resize(&mut self, cols: u16, rows: u16) {
        if self.layout.size() == (cols, rows) {
            return;
        }
        if self.list.len() == 1 {
            // A console that is no pseudoconsole decides its own size.
            self.list[0].resize(cols, rows);
            let (cols, rows) = self.list[0].size();
            self.layout = Layout::of_one_pane(self.list[0].id, cols, rows);
            self.list[0].place(self.layout.panes()[0].1);
            return;
        }
        self.layout.resize(cols, rows);
        self.lay_out();
    }

    /// Takes a pane out; the pane before it gets its space. When it was the
    /// active one, tmux's choice takes its place: the last active, else the
    /// one before it, else the one after.
    fn remove(&mut self, id: u32) -> Option<Arc<Pane>> {
        let at = self.list.iter().position(|pane| pane.id == id)?;
        if !self.layout.close(id) {
            return None;
        }
        let removed = self.list.remove(at);
        if self.last == Some(id) {
            self.last = None;
        }
        if self.active == id {
            let heir = self
                .last
                .take()
                .filter(|last| self.by_id(*last).is_some())
                .unwrap_or(self.list[at.saturating_sub(1)].id);
            self.active = heir;
            if let Some(pane) = self.by_id(heir) {
                pane.activated();
            }
        }
        self.lay_out();
        Some(removed)
    }

    /// The pane a step from `from` leads to.
    fn step(&self, from: u32, step: PaneStep) -> Option<u32> {
        let at = self.list.iter().position(|pane| pane.id == from)?;
        let count = self.list.len();
        let recency = |id: u32| {
            self.by_id(id)
                .map_or(0, |pane| pane.active_at.load(Ordering::SeqCst))
        };
        let beside = |direction| self.layout.neighbour(from, direction, &recency);
        match step {
            PaneStep::Next => Some(self.list[(at + 1) % count].id),
            PaneStep::Previous => Some(self.list[(at + count - 1) % count].id),
            PaneStep::Last => self.last.filter(|last| self.by_id(*last).is_some()),
            PaneStep::Left => beside(Direction::Left),
            PaneStep::Right => beside(Direction::Right),
            PaneStep::Up => beside(Direction::Up),
            PaneStep::Down => beside(Direction::Down),
        }
    }

    fn facts(&self) -> Vec<PaneFacts> {
        let places = self.layout.panes();
        self.list
            .iter()
            .map(|pane| {
                let place = places
                    .iter()
                    .find(|(id, _)| *id == pane.id)
                    .map(|(_, rect)| *rect)
                    .unwrap_or_default();
                pane.facts(place, pane.id == self.active, self.last == Some(pane.id))
            })
            .collect()
    }
}

impl Window {
    fn of_one(id: u32, index: u32, name: Option<String>, pane: Arc<Pane>) -> Window {
        Window {
            id,
            index,
            name: Mutex::new(name),
            panes: Mutex::new(Panes::of_one(pane)),
        }
    }

    /// The name given, else the name of the program in the active pane.
    fn name(&self) -> String {
        let given = self.name.lock().unwrap().clone();
        given.unwrap_or_else(|| crate::tmux::window_name(&self.active_pane().command))
    }

    fn active_pane(&self) -> Arc<Pane> {
        self.panes.lock().unwrap().active()
    }

    fn pane_list(&self) -> Vec<Arc<Pane>> {
        self.panes.lock().unwrap().list.clone()
    }
}

/// What the attached clients' terminals hold. The pump of every pane takes
/// this lock before its pane's model, and so does whatever repaints, so
/// output and repaints reach the clients in one order.
#[derive(Default)]
struct Shown {
    /// The id of the window on the terminals.
    window: u32,
    /// Its panes are drawn side by side, each through its viewport. When
    /// false the window's one pane has the terminal to itself and its
    /// output goes out as the program wrote it.
    shared: bool,
    /// The active pane of a shared window, where the cursor belongs.
    active: Option<Arc<Pane>>,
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
    /// What the attached clients' terminals hold.
    screen: Mutex<Shown>,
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

    /// The id of a new window: no other has it for as long as the process
    /// runs.
    fn next_window(&self) -> u32 {
        static LONE_WINDOW: AtomicU32 = AtomicU32::new(0);
        match self {
            Home::Process => &LONE_WINDOW,
            Home::Server { hub, .. } => &hub.next_window,
        }
        .fetch_add(1, Ordering::SeqCst)
    }

    /// The id of a new pane, as lasting as a window's.
    fn next_pane(&self) -> u32 {
        static LONE_PANE: AtomicU32 = AtomicU32::new(0);
        match self {
            Home::Process => &LONE_PANE,
            Home::Server { hub, .. } => &hub.next_pane,
        }
        .fetch_add(1, Ordering::SeqCst)
    }
}

impl Session {
    /// A session with no window yet. It is not one until it has its first.
    fn new(name: String, id: u32, directory: String, home: Home) -> Arc<Session> {
        let session = Arc::new(Session {
            name,
            id,
            home,
            directory,
            windows: Mutex::new(Windows::default()),
            screen: Mutex::new(Shown::default()),
            view: Mutex::new(None),
            clients: Mutex::new(Vec::new()),
            next_client_id: AtomicU64::new(1),
            conns: Mutex::new(Vec::new()),
            dying: AtomicBool::new(false),
        });
        spawn_status_clock(Arc::downgrade(&session));
        session
    }

    /// What the status line shows now.
    fn status_line(&self) -> StatusLine {
        let (windows, current, last) = {
            let windows = self.windows.lock().unwrap();
            (windows.list.clone(), windows.current, windows.last)
        };
        StatusLine {
            session: self.name.clone(),
            windows: windows
                .iter()
                .map(|window| WindowTab {
                    index: window.index,
                    name: window.name(),
                    current: window.id == current,
                    last: Some(window.id) == last,
                })
                .collect(),
            title: std::env::var("COMPUTERNAME").unwrap_or_default(),
            clock: Clock::now(),
        }
    }

    /// The escape sequences that draw the status line on the attached
    /// terminal. Nothing until a client has said how big its terminal is.
    fn status_drawn(&self) -> Vec<u8> {
        match *self.view.lock().unwrap() {
            Some((cols, rows)) => self.status_line().drawn(cols, rows),
            None => Vec::new(),
        }
    }

    /// Draws the status line again on the attached terminals.
    fn show_status(&self) {
        let _shown = self.screen.lock().unwrap();
        if self.client_count() > 0 {
            self.broadcast(&ServerMsg::Output(self.status_drawn()));
        }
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
        let (window_id, pane_id) = (self.home.next_window(), self.home.next_pane());
        let pane = start(self.seat(window_id, pane_id)?)?;
        let window = Arc::new(Window::of_one(window_id, index, name, pane));
        log(&format!(
            "session {} has window @{window_id} at {index} with pane %{pane_id}",
            self.name
        ));
        if windows.list.is_empty() {
            windows.current = window_id;
        }
        let at = windows
            .list
            .iter()
            .position(|listed| listed.index > index)
            .unwrap_or(windows.list.len());
        windows.list.insert(at, window.clone());
        Ok(window)
    }

    /// Where a new pane of this session goes.
    fn seat(self: &Arc<Self>, window: u32, pane: u32) -> Result<Seat> {
        Ok(Seat {
            ids: Ids {
                server_pid: std::process::id(),
                session: self.id,
                window,
                pane,
            },
            session: Arc::downgrade(self),
            session_name: self.name.clone(),
            socket: self.home.socket(&self.name)?,
        })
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
        let (cols, rows) = self
            .current_window()
            .map_or((0, 0), |window| window.panes.lock().unwrap().layout.size());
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
        } else {
            self.show_status();
        }
        let pane = window.active_pane().id;
        Ok((window.id, pane))
    }

    /// Divides a pane's place in two and starts a program in the new part;
    /// returns the ids of the window and of the new pane.
    fn split_window(self: &Arc<Self>, request: SplitWindow) -> Result<(u32, u32)> {
        let target = self
            .pane(request.pane)
            .ok_or_else(|| anyhow::anyhow!("can't find pane: %{}", request.pane))?;
        let window = self
            .window(target.window)
            .ok_or_else(|| anyhow::anyhow!("can't find window: @{}", target.window))?;
        if let Some(reason) = crate::viewport::unavailable() {
            anyhow::bail!("panes cannot be drawn: {reason}");
        }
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
        let split = if request.side_by_side {
            Split::LeftRight
        } else {
            Split::TopBottom
        };

        // Held until the pane is listed: a program that ends at once must
        // find its pane there to remove it.
        let mut panes = window.panes.lock().unwrap();
        if panes
            .list
            .iter()
            .any(|pane| pane.viewport.lock().unwrap().is_none())
        {
            anyhow::bail!("a --legacy window cannot be split");
        }
        let new = self.home.next_pane();
        panes
            .layout
            .split(target.id, new, split, request.before, request.size)
            .map_err(|_| anyhow::anyhow!("pane too small"))?;
        let place = panes.layout.rect(new).unwrap_or_default();
        let started = self.seat(window.id, new).and_then(|seat| {
            start_pane(
                &Program {
                    command: &command,
                    cols: place.cols,
                    rows: place.rows,
                    directory: &directory,
                    legacy: None,
                    policy: ExitPolicy::default(),
                },
                seat,
            )
        });
        let pane = match started {
            Ok(pane) => pane,
            Err(e) => {
                panes.layout.close(new);
                return Err(e);
            }
        };
        log(&format!(
            "window @{} of session {} has pane %{new}",
            window.id, self.name
        ));
        panes.list.push(pane);
        panes.lay_out();
        if request.select {
            panes.activate(new);
        }
        drop(panes);
        self.redraw();
        Ok((window.id, new))
    }

    fn window(&self, id: u32) -> Option<Arc<Window>> {
        self.windows.lock().unwrap().by_id(id).cloned()
    }

    fn current_window(&self) -> Option<Arc<Window>> {
        let windows = self.windows.lock().unwrap();
        windows.by_id(windows.current).cloned()
    }

    /// The pane that takes the keys: the active one of the current window.
    fn current_pane(&self) -> Option<Arc<Pane>> {
        self.current_window().map(|window| window.active_pane())
    }

    fn pane(&self, id: u32) -> Option<Arc<Pane>> {
        self.panes().into_iter().find(|pane| pane.id == id)
    }

    fn panes(&self) -> Vec<Arc<Pane>> {
        let windows: Vec<Arc<Window>> = self.windows.lock().unwrap().list.clone();
        windows
            .iter()
            .flat_map(|window| window.pane_list())
            .collect()
    }

    /// Resizes the window a pane has to itself, for a client that named the
    /// pane. A window of several panes is the size of the attached terminal.
    fn resize_window_of(&self, pane: &Pane, cols: u16, rows: u16) {
        let Some(window) = self.window(pane.window) else {
            return;
        };
        let mut panes = window.panes.lock().unwrap();
        if panes.list.len() == 1 {
            panes.resize(cols, rows);
        } else {
            log(&format!(
                "pane %{} shares its window; not resized to {cols}x{rows}",
                pane.id
            ));
        }
    }

    /// How many panes the session has in all its windows.
    fn pane_count(&self) -> usize {
        self.panes().len()
    }

    /// Makes a pane the active one of its window. False when the session
    /// has none with that id.
    fn select_pane(&self, id: u32) -> bool {
        let Some(window) = self.pane(id).and_then(|pane| self.window(pane.window)) else {
            return false;
        };
        window.panes.lock().unwrap().activate(id);
        self.redraw();
        true
    }

    /// Makes active the pane a step from `from` leads to. A step that
    /// leads nowhere is nothing, as in tmux, but for the last pane.
    fn step_pane(&self, from: u32, step: PaneStep) -> std::result::Result<(), String> {
        let missing = || format!("can't find pane: %{from}");
        let window = self
            .pane(from)
            .and_then(|pane| self.window(pane.window))
            .ok_or_else(missing)?;
        let to = window.panes.lock().unwrap().step(from, step);
        match to {
            Some(to) => {
                self.select_pane(to);
                Ok(())
            }
            None if step == PaneStep::Last => Err("no last pane".into()),
            None => Ok(()),
        }
    }

    /// Ends a pane's program, and with it the pane. False when the session
    /// has none with that id.
    fn kill_pane(&self, id: u32) -> bool {
        match self.pane(id) {
            Some(pane) => {
                self.end_pane(&pane);
                true
            }
            None => false,
        }
    }

    /// Makes a window the current one. False when the session has none with
    /// that id.
    fn select_window(&self, id: u32) -> bool {
        {
            let mut windows = self.windows.lock().unwrap();
            if windows.by_id(id).is_none() {
                return false;
            }
            windows.make_current(id);
        }
        self.redraw();
        true
    }

    fn rename_window(&self, id: u32, name: String) -> bool {
        {
            let windows = self.windows.lock().unwrap();
            let Some(window) = windows.by_id(id) else {
                return false;
            };
            *window.name.lock().unwrap() = Some(name);
        }
        self.show_status();
        true
    }

    /// Puts the current window in front of the attached clients, at their
    /// size, whatever their terminals held.
    fn redraw(&self) {
        let mut shown = self.screen.lock().unwrap();
        let screen = self.paint(&mut shown);
        if self.client_count() > 0 {
            self.broadcast(&ServerMsg::Repaint(screen));
        }
    }

    /// The attached terminal changed size. A window of one pane needs no
    /// repaint, only its status line: its console redraws itself at the new
    /// size.
    fn resized(&self, cols: u16, rows: u16) {
        *self.view.lock().unwrap() = Some((cols, rows));
        let mut shown = self.screen.lock().unwrap();
        let screen = self.paint(&mut shown);
        if self.client_count() == 0 {
            return;
        }
        if shown.shared {
            self.broadcast(&ServerMsg::Repaint(screen));
        } else {
            self.broadcast(&ServerMsg::Output(self.status_drawn()));
        }
    }

    /// The escape sequences that make a terminal show the current window
    /// whatever it showed before, with the window fitted to the attached
    /// terminal. `shown` is left saying what that is.
    fn paint(&self, shown: &mut Shown) -> Vec<u8> {
        let Some(window) = self.current_window() else {
            return Vec::new();
        };
        let view = *self.view.lock().unwrap();
        let mut panes = window.panes.lock().unwrap();
        // The window takes the terminal less the status line.
        if let Some((cols, rows)) = view.filter(|(_, rows)| *rows > STATUS_ROWS) {
            panes.resize(cols, rows - STATUS_ROWS);
        }
        shown.window = window.id;
        shown.shared = panes.list.len() > 1;
        if !shown.shared {
            shown.active = None;
            let mut screen = match &panes.list[0].backend {
                // `shown` is held, as the pump holds it while a chunk goes
                // out: nothing of this pane's lands between read and draw.
                Backend::Pty(pty) => pty
                    .with_parser(|p| screen_bytes(p.screen()))
                    .unwrap_or_default(),
                Backend::Legacy(_) => LEGACY_WINDOW_NOTICE.as_bytes().to_vec(),
            };
            drop(panes);
            screen.extend(self.status_drawn());
            return screen;
        }
        let active = panes.active();
        let mut screen = SHARED_SCREEN.to_vec();
        screen.extend(panes.layout.borders(active.id));
        for pane in &panes.list {
            screen.extend(pane.drawn_in_place());
        }
        drop(panes);
        screen.extend(self.status_drawn());
        screen.extend(active.cursor());
        shown.active = Some(active);
        screen
    }

    /// A pane's program has ended. The pane goes, and with the last pane
    /// its window, unless it failed in a pane that keeps failures: that one
    /// stays, holding the final screen.
    fn pane_ended(&self, pane: &Arc<Pane>, code: i32) {
        if !pane.keeps(code) {
            self.remove_pane(pane, code);
            return;
        }
        log(&format!(
            "program failed with code {code}; keeping pane %{}",
            pane.id
        ));
        *pane.exited.lock().unwrap() = Some(code);
        pane.release();
        if self.pane_count() == 1 {
            // There is nothing left to drive: attached clients are told, and
            // return to their shell.
            self.broadcast(&ServerMsg::Exited(code));
            self.clients.lock().unwrap().clear();
        }
    }

    /// Takes a pane out of its window, and the window out of the session
    /// when it was its last.
    fn remove_pane(&self, pane: &Arc<Pane>, code: i32) {
        let Some(window) = self.window(pane.window) else {
            return;
        };
        {
            let mut panes = window.panes.lock().unwrap();
            if panes.list.len() > 1 {
                if panes.remove(pane.id).is_none() {
                    return;
                }
                pane.release();
                log(&format!("window @{} lost pane %{}", window.id, pane.id));
            } else {
                drop(panes);
                self.close_window(window.id, code);
                return;
            }
        }
        if !self.dying.load(Ordering::SeqCst) {
            self.redraw();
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
            for pane in closed.pane_list() {
                pane.release();
            }
            (heir, windows.list.len())
        };
        log(&format!("session {} lost window @{id}", self.name));
        if left == 0 {
            self.leave(code);
        } else if heir.is_some() && !self.dying.load(Ordering::SeqCst) {
            self.redraw();
        }
    }

    /// Ends a window and its program. False when the session has none with
    /// that id.
    fn kill_window(&self, id: u32) -> bool {
        let Some(window) = self.window(id) else {
            return false;
        };
        for pane in window.pane_list() {
            self.end_pane(&pane);
        }
        true
    }

    fn end_pane(&self, pane: &Arc<Pane>) {
        // A kept pane has no program left; ending it removes the pane.
        match pane.exit_code() {
            Some(code) => self.remove_pane(pane, code),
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
                    panes: window.panes.lock().unwrap().facts(),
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
            parser: Mutex::new(new_model(cols, rows)),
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
            parser: Mutex::new(new_model(cols, rows)),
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

/// Keeps the clock on a session's status line current, for as long as the
/// session lasts.
fn spawn_status_clock(session: Weak<Session>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(crate::status::CLOCK_INTERVAL);
        let Some(session) = session.upgrade() else {
            return;
        };
        if session.dying.load(Ordering::SeqCst) {
            return;
        }
        session.show_status();
    });
}

/// Streams pty output into the terminal model and out to the clients
/// attached to the session, while the pane's window is the one it shows.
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
                    let Some(sess) = pane.session.upgrade() else {
                        pty.with_parser(|p| p.process(&buf[..n]));
                        continue;
                    };
                    pane.wrote(&sess, pty, &buf[..n]);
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
                    if matches!(pane.backend, Backend::Legacy(_)) {
                        ServerMsg::Error(LEGACY_ATTACH_UNSUPPORTED.into()).write_to(&mut &*conn)?;
                        return Ok(());
                    }
                    let fits =
                        sess.view.lock().unwrap().replace((cols, rows)) == Some((cols, rows));
                    // What the terminals hold stays held until the client is
                    // registered: it sees exactly one copy of the current
                    // screen and then only what follows it.
                    let mut shown = sess.screen.lock().unwrap();
                    let screen = sess.paint(&mut shown);
                    if !fits && shown.shared {
                        // The window was laid out anew for this terminal.
                        sess.broadcast(&ServerMsg::Repaint(screen.clone()));
                    }
                    ServerMsg::Repaint(screen).write_to(&mut &*conn)?;
                    // A kept session shows its last screen and how it ended,
                    // then lets the client go: there is nothing left to drive.
                    if let Some(code) = pane.exit_code().filter(|_| sess.pane_count() == 1) {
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
                ClientMsg::Resize { cols, rows } => match &addressed {
                    None if attached.is_some() => sess.resized(cols, rows),
                    // Asked for a window of this size, as `resize-window`: a
                    // terminal that size and its status line.
                    None => sess.resized(cols, rows.saturating_add(STATUS_ROWS)),
                    Some(pane) => sess.resize_window_of(pane, cols, rows),
                },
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
                ClientMsg::SplitWindow(request) => {
                    let reply = match sess.split_window(request) {
                        Ok((window, pane)) => ServerMsg::Opened { window, pane },
                        Err(e) => ServerMsg::Error(format!("create pane failed: {e:#}")),
                    };
                    reply.write_to(&mut &*conn)?;
                }
                ClientMsg::SelectPane(id) => {
                    done_if_pane(sess.select_pane(id), id).write_to(&mut &*conn)?;
                }
                ClientMsg::StepPane { pane, step } => {
                    let reply = match sess.step_pane(pane, step) {
                        Ok(()) => ServerMsg::Done,
                        Err(why) => ServerMsg::Error(why),
                    };
                    reply.write_to(&mut &*conn)?;
                }
                ClientMsg::KillPane(id) => {
                    done_if_pane(sess.kill_pane(id), id).write_to(&mut &*conn)?;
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

/// The same for a pane.
fn done_if_pane(found: bool, pane: u32) -> ServerMsg {
    if found {
        ServerMsg::Done
    } else {
        ServerMsg::Error(format!("can't find pane: %{pane}"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_programs_buffer_switches_never_reach_the_terminal() {
        let drawn_before = "prompt";
        let drawn_after = "editor";
        for switch in BUFFER_SWITCHES {
            let mut chunk = drawn_before.as_bytes().to_vec();
            chunk.extend_from_slice(switch);
            chunk.extend_from_slice(drawn_after.as_bytes());
            let expected = format!("{drawn_before}{drawn_after}");
            assert_eq!(
                without_buffer_switches(&chunk).as_ref(),
                expected.as_bytes()
            );
        }
    }

    #[test]
    fn other_private_modes_pass_through() {
        let cursor_shown_then_hidden = b"\x1b[?25h\x1b[?25l\x1b[?1049";
        assert_eq!(
            without_buffer_switches(cursor_shown_then_hidden).as_ref(),
            cursor_shown_then_hidden
        );
    }

    #[test]
    fn a_repainted_screen_keeps_the_terminal_on_its_buffer() {
        use std::num::NonZeroU16;
        const ROWS: NonZeroU16 = NonZeroU16::new(5).unwrap();
        const COLS: NonZeroU16 = NonZeroU16::new(20).unwrap();
        const NO_SCROLLBACK: usize = 0;
        let mut parser = vt100::Parser::new(ROWS, COLS, NO_SCROLLBACK);
        let enter_editor = b"\x1b[?1049hediting";
        parser.process(enter_editor);
        let repaint = screen_bytes(parser.screen());
        assert_eq!(
            without_buffer_switches(&repaint).as_ref(),
            repaint.as_slice()
        );
    }

    struct StubControl;

    impl PtyControl for StubControl {
        fn resize(&mut self, _cols: u16, _rows: u16) -> Result<()> {
            Ok(())
        }
        fn kill(&mut self) {}
    }

    /// A `Pty` whose pty side is stubbed: these tests only use the model.
    fn pty(cols: u16, rows: u16) -> Pty {
        Pty {
            parser: Mutex::new(new_model(cols, rows)),
            writer: Mutex::new(Box::new(Vec::<u8>::new()) as Box<dyn std::io::Write + Send>),
            control: Mutex::new(Box::new(StubControl) as Box<dyn PtyControl>),
            size: Mutex::new((cols, rows)),
        }
    }

    /// A panic inside the model must neither escape nor poison the lock: the
    /// model comes back holding only the notice and the next use succeeds.
    /// Before `with_parser` that panic killed the pump thread and froze the
    /// session for good (#17).
    #[test]
    fn a_panicking_model_use_rebuilds_the_model_and_survives() {
        const ROWS: u16 = 24;
        // Wide enough that the notice is one row.
        let cols = MODEL_RESET_NOTICE.len() as u16 + 1;
        const LOST: &[u8] = b"hello";
        let pty = pty(cols, ROWS);
        assert!(
            pty.with_parser(|p| {
                p.process(LOST);
                panic!("a panic inside vt100");
            })
            .is_none(),
            "the caller sees the panic as None"
        );

        let text = pty
            .with_parser(|p| p.screen().contents())
            .expect("the next lock is not poisoned");
        assert_eq!(text.trim_end(), MODEL_RESET_NOTICE);
    }

    /// The rebuilt model follows the size the session has now, so a program
    /// that repaints repaints to what the terminal actually is.
    #[test]
    fn the_rebuilt_model_takes_the_current_size() {
        const BUILT: (u16, u16) = (80, 24);
        const CURRENT: (u16, u16) = (100, 30);
        let (current_cols, current_rows) = CURRENT;
        let pty = pty(BUILT.0, BUILT.1);
        *pty.size.lock().unwrap() = CURRENT;
        assert!(pty
            .with_parser(|p| {
                p.process(b"x");
                panic!("a panic inside vt100");
            })
            .is_none());

        // vt100 gives (rows, cols).
        let (rows, cols) = pty.with_parser(|p| p.screen().size()).unwrap();
        assert_eq!((cols.get(), rows.get()), (current_cols, current_rows));
    }

    /// The input behind #17: a narrower size cuts a wide character in half
    /// at the right edge, and the program then writes over what is left of
    /// it. The model must take that and keep the screen, not be reset.
    #[test]
    fn writing_over_a_wide_character_cut_by_a_resize_keeps_the_screen() {
        const ROWS: u16 = 2;
        const KEPT: &str = "あ";
        const CUT: &str = "い";
        const WIDE_CELLS: u16 = 2;
        const FULL_COLS: u16 = 2 * WIDE_CELLS;
        // One column short: the left half of `CUT` becomes the last cell.
        const CUT_COLS: u16 = FULL_COLS - 1;
        const OVER: &str = "x";
        let pty = pty(FULL_COLS, ROWS);
        pty.with_parser(|p| p.process(format!("{KEPT}{CUT}").as_bytes()))
            .expect("two wide characters fill the row");

        assert!(pty.sized(CUT_COLS, ROWS), "the size changed");
        // Cursor positions are 1-based, so the last column is `CUT_COLS`.
        let over_the_cut_half = format!("\x1b[1;{CUT_COLS}H{OVER}");
        pty.with_parser(|p| p.process(over_the_cut_half.as_bytes()))
            .expect("the model takes a write over half a wide character");

        let text = pty.with_parser(|p| p.screen().contents()).unwrap();
        assert_eq!(text.trim_end(), format!("{KEPT}{OVER}"));
    }
}
