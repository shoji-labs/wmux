//! The session server: a detached process that owns the session's console and
//! outlives every terminal window that attaches to it.
//!
//! Two backends host the program:
//!
//! * **ConPTY** (the default). Everything the pty emits goes to the UI
//!   (`wmux-panes.dll`), whose ShojiTty screen model keeps each pane's screen
//!   and history. That model is the reason reattach works at all: ConPTY
//!   hands us a stream of VT bytes, and once those bytes have gone past there
//!   is no way to ask Windows what the screen currently looks like. The UI
//!   draws the *current* screen for a client that shows up ten minutes later,
//!   and `capture` reads it there ([`server_ui::Ui::pane_text`]).
//!   The same path also serves a **default-terminal handoff**, where Windows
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

use crate::buffers::{self, Buffer, Buffers};
use crate::commands::{self, CommandError, Handled, Handler as _};
#[cfg(windows)]
use crate::handoff::{self, Handoff};
use crate::keys::Key;
use crate::layout::{Direction, Layout, Preset, Rect, Shape, Split};
use crate::legacy::{ConsoleStart, Legacy};
use crate::pipe::{ListenerCloser, PipeConn, PipeListener};
use crate::protocol::{
    Adoption, BufferRequest, ClientMsg, Ids, NewSession, NewWindow, PaneFacts, PaneStep, ServerMsg,
    SplitWindow, Tree, WaitStep, WindowFacts,
};
use crate::server_ui;
use crate::session;
use crate::snapshot::Snapshot;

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
#[cfg(windows)]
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
    /// Its id in the server's UI, unique in the process.
    id: u32,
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
    /// The program's process id, and whether it has exited (set once it is
    /// reaped): what a kill it ignored is followed up with.
    #[cfg(unix)]
    program: Option<u32>,
    #[cfg(unix)]
    exited: Arc<std::sync::atomic::AtomicBool>,
}

/// How long a program has to end after the hangup `kill` sends it on macOS
/// and Linux before it is killed outright.
#[cfg(unix)]
const HANGUP_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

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
        // A hangup on macOS and Linux, which a shell still starting can miss:
        // the program is killed outright if it is still running after it.
        let _ = self.killer.kill();
        #[cfg(unix)]
        if let Some(program) = self.program {
            crate::platform::process::kill_unless_exited(
                program,
                self.exited.clone(),
                HANGUP_GRACE,
            );
        }
    }

    /// Dropping the master closes the pseudoconsole, which ends the output
    /// pump: in a server that outlives the session, nothing else would.
    fn release(&mut self) {
        self.master = None;
    }
}

struct Pty {
    writer: Mutex<Box<dyn std::io::Write + Send>>,
    control: Mutex<Box<dyn PtyControl>>,
    size: Mutex<(u16, u16)>,
}

impl Pty {
    /// Gives the pane a new size. False when the pane already had that size.
    fn sized(&self, cols: u16, rows: u16) -> bool {
        let mut size = self.size.lock().unwrap();
        if *size == (cols, rows) {
            return false;
        }
        *size = (cols, rows);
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
    /// When the pane last became the active one of its window: of the panes
    /// beside another, `select-pane -L` and the like pick the latest.
    active_at: AtomicU64,
    /// The title its program gave itself, as the UI read it from its output.
    title: Mutex<String>,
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
        let pane = Arc::new(Pane {
            id: seat.ids.pane,
            window: seat.ids.window,
            session: seat.session,
            backend,
            command,
            policy,
            exited: Mutex::new(None),
            killed: AtomicBool::new(false),
            active_at: AtomicU64::new(0),
            title: Mutex::new(String::new()),
        });
        // A pseudoconsole's output is drawn by the UI; a hidden real
        // console has none to draw.
        if let (Backend::Pty(pty), Some(ui)) = (&pane.backend, server_ui::running()) {
            UiPeers::pane_started(&pane);
            let (cols, rows) = *pty.size.lock().unwrap();
            ui.pane_new(pane.id, cols, rows);
        }
        pane
    }

    /// The program wrote `chunk`: the UI draws it wherever the pane is shown
    /// and keeps it in the pane's screen and history.
    fn wrote(&self, chunk: &[u8]) {
        if let Some(ui) = server_ui::running() {
            ui.pane_output(self.id, chunk);
        }
    }

    /// The title the program gave itself; empty when it gave none.
    fn title(&self) -> String {
        self.title.lock().unwrap().clone()
    }

    /// The UI, which keeps a pseudoconsole pane's screen, or why it is not
    /// running.
    fn screens() -> Result<&'static server_ui::Ui> {
        server_ui::running().ok_or_else(|| {
            anyhow::anyhow!(
                "the screen is kept by {}, which is not running: {}",
                crate::platform::library::PANES,
                server_ui::failure().unwrap_or("it was not started")
            )
        })
    }

    /// The escape sequences that draw the pane's screen on a terminal of its
    /// size, as the UI keeps it; empty for a hidden real console.
    fn screen(&self) -> Vec<u8> {
        match &self.backend {
            Backend::Pty(_) => Pane::screens()
                .ok()
                .and_then(|ui| ui.pane_screen(self.id))
                .unwrap_or_default(),
            Backend::Legacy(_) => Vec::new(),
        }
    }

    /// Notes that the pane has become the active one of its window.
    fn activated(&self) {
        self.active_at.store(
            ACTIVE_CLOCK.fetch_add(1, Ordering::SeqCst),
            Ordering::SeqCst,
        );
    }

    /// Gives the pane its place in its window: the size of its console.
    fn place(&self, rect: Rect) {
        self.resize(rect.cols, rect.rows);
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
            Backend::Pty(_) => Pane::screens()?
                .pane_cells(self.id, scrollback)
                .and_then(|cells| Snapshot::from_cells(&cells))
                .context("the UI did not give the pane's screen"),
            Backend::Legacy(legacy) => legacy.snapshot(scrollback),
        }
    }

    /// The visible screen as plain text, for callers with no terminal.
    fn capture_text(&self) -> String {
        match &self.backend {
            Backend::Pty(_) => Pane::screens()
                .and_then(|ui| {
                    ui.pane_text(self.id)
                        .context("the UI did not give the pane's screen")
                })
                .unwrap_or_else(|e| format!("[wmux: {e:#}]")),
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
            title: self.title(),
        }
    }
}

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
    /// The active pane has the whole window (tmux's `resize-pane -Z`); the
    /// layout is kept for when it no longer has.
    zoomed: bool,
    /// The preset layout chosen last, where `next-layout` steps from.
    preset: Option<Preset>,
}

impl Panes {
    fn of_one(pane: Arc<Pane>) -> Panes {
        let (cols, rows) = pane.size();
        pane.activated();
        Panes {
            layout: Layout::of_one_pane(pane.id, cols, rows),
            active: pane.id,
            last: None,
            zoomed: false,
            preset: None,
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
        self.unzoom(); // another pane shown: the window is laid out again, as in tmux
        self.last = Some(self.active);
        self.active = id;
        if let Some(pane) = self.by_id(id) {
            pane.activated();
        }
    }

    /// Gives every pane the place the layout has for it, and puts the list
    /// in the layout's order; a zoomed window's active pane has all of it.
    fn lay_out(&mut self) {
        let places = self.layout.panes();
        self.list
            .sort_by_key(|pane| places.iter().position(|(id, _)| *id == pane.id));
        for (id, rect) in places {
            if let Some(pane) = self.by_id(id) {
                pane.place(rect);
            }
        }
        if self.zoomed {
            let whole = self.whole();
            self.active().place(whole);
        }
    }

    /// The window's whole area.
    fn whole(&self) -> Rect {
        let (cols, rows) = self.layout.size();
        Rect {
            left: 0,
            top: 0,
            cols,
            rows,
        }
    }

    /// tmux's `resize-pane -Z`: the active pane has the whole window, or,
    /// when it had, the window is laid out again. A window of one pane is
    /// all that pane already.
    fn toggle_zoom(&mut self) {
        if self.list.len() > 1 {
            self.zoomed = !self.zoomed;
            self.lay_out();
        }
    }

    /// The window laid out again, if its active pane had all of it.
    fn unzoom(&mut self) {
        if self.zoomed {
            self.zoomed = false;
            self.lay_out();
        }
    }

    /// `id` trades places with the pane before it in tmux's order, or after it.
    fn swap(&mut self, id: u32, before: bool) {
        let count = self.list.len();
        let Some(at) = self.list.iter().position(|pane| pane.id == id) else {
            return;
        };
        if count < 2 {
            return;
        }
        let other = self.list[(if before { at + count - 1 } else { at + 1 }) % count].id;
        self.zoomed = false;
        self.layout.swap(id, other);
        self.lay_out();
    }

    /// The panes laid out as `preset` lays them, in their order.
    fn arrange(&mut self, preset: Preset) -> std::result::Result<(), String> {
        let ids: Vec<u32> = self.layout.panes().into_iter().map(|(id, _)| id).collect();
        let (cols, rows) = self.layout.size();
        self.layout =
            Layout::arranged(preset, &ids, cols, rows).map_err(|_| "pane too small".to_string())?;
        self.zoomed = false;
        self.preset = Some(preset);
        self.lay_out();
        Ok(())
    }

    /// The preset after the one chosen last, or before it; the first when
    /// none was.
    fn arrange_next(&mut self, forward: bool) -> std::result::Result<(), String> {
        let next = match self.preset {
            Some(preset) => preset.step(forward),
            None if forward => Preset::ALL[0],
            None => Preset::ALL[Preset::ALL.len() - 1],
        };
        self.arrange(next)
    }

    /// Every pane moves a place in tmux's order.
    fn rotate(&mut self, up: bool) {
        self.zoomed = false;
        self.layout.rotate(up);
        self.lay_out();
    }

    /// What the UI shows: the layout's cells, or only the zoomed pane.
    fn shown_cells(&self) -> Vec<(Shape, Rect)> {
        if self.zoomed {
            vec![(Shape::Pane(self.active), self.whole())]
        } else {
            self.layout.cells()
        }
    }

    /// Moves the border beside a pane (`resize-pane`).
    fn resize_pane(&mut self, id: u32, split: Split, change: i32) {
        self.zoomed = false;
        self.layout.resize_pane(id, split, change, true);
        self.lay_out();
    }

    /// Gives a cell of the layout the size the mouse dragged the border
    /// after it to (tmux's `resize-pane -M`).
    fn resize_cell(&mut self, index: usize, size: u16) {
        self.zoomed = false;
        self.layout.resize_cell(index, size);
        self.lay_out();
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
        self.zoomed = false;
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

/// Where `next-window` and its kin lead.
#[derive(Debug, Clone, Copy)]
enum WindowStep {
    Next,
    Previous,
    Last,
    /// The window at this index.
    Index(u32),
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
    /// The room for the windows on the terminal of the client that attached
    /// or resized last, as its UI tells it.
    view: Mutex<Option<(u16, u16)>>,
    clients: Mutex<Vec<Client>>,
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
            Home::Process => session::Server::from_environment().pipe_path(session_name),
            Home::Server { .. } => session::Server::from_environment().server_pipe_path(),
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
        Arc::new(Session {
            name,
            id,
            home,
            directory,
            windows: Mutex::new(Windows::default()),
            view: Mutex::new(None),
            clients: Mutex::new(Vec::new()),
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
            .any(|pane| matches!(pane.backend, Backend::Legacy(_)))
        {
            anyhow::bail!("a --legacy window cannot be split");
        }
        let new = self.home.next_pane();
        panes.unzoom(); // a split shows the window's panes again, as in tmux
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
        self.show();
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
        self.show();
        true
    }

    /// tmux's `resize-pane -L/-R/-U/-D`: the border beside `id` moves
    /// `cells` that way, as far as the panes can shrink.
    fn resize_pane(
        &self,
        id: u32,
        direction: Direction,
        cells: u16,
    ) -> std::result::Result<(), String> {
        let window = self
            .pane(id)
            .and_then(|pane| self.window(pane.window))
            .ok_or_else(|| format!("can't find pane: %{id}"))?;
        let cells = i32::from(cells);
        let (split, change) = match direction {
            Direction::Left => (Split::LeftRight, -cells),
            Direction::Right => (Split::LeftRight, cells),
            Direction::Up => (Split::TopBottom, -cells),
            Direction::Down => (Split::TopBottom, cells),
        };
        window.panes.lock().unwrap().resize_pane(id, split, change);
        self.show();
        Ok(())
    }

    /// tmux's `swap-pane -U` and `-D`: the pane trades places with the one
    /// before it in tmux's order (`before`), or after it, the first and the
    /// last being neighbours. It stays the active one.
    fn swap_pane(&self, id: u32, before: bool) -> std::result::Result<(), String> {
        let window = self
            .pane(id)
            .and_then(|pane| self.window(pane.window))
            .ok_or_else(|| format!("can't find pane: %{id}"))?;
        window.panes.lock().unwrap().swap(id, before);
        self.show();
        Ok(())
    }

    /// Changes the panes of the pane's window, then shows them.
    fn with_panes(
        &self,
        id: u32,
        change: impl FnOnce(&mut Panes) -> std::result::Result<(), String>,
    ) -> std::result::Result<(), String> {
        let window = self
            .pane(id)
            .and_then(|pane| self.window(pane.window))
            .ok_or_else(|| format!("can't find pane: %{id}"))?;
        let changed = change(&mut window.panes.lock().unwrap());
        self.show();
        changed
    }

    /// tmux's `rotate-window`: every pane of the pane's window moves a place.
    fn rotate_window(&self, id: u32, up: bool) -> std::result::Result<(), String> {
        let window = self
            .pane(id)
            .and_then(|pane| self.window(pane.window))
            .ok_or_else(|| format!("can't find pane: %{id}"))?;
        window.panes.lock().unwrap().rotate(up);
        self.show();
        Ok(())
    }

    /// tmux's `resize-pane -Z`: the window's active pane has all of it, or
    /// gives it back.
    fn toggle_zoom(&self, id: u32) -> std::result::Result<(), String> {
        let window = self
            .pane(id)
            .and_then(|pane| self.window(pane.window))
            .ok_or_else(|| format!("can't find pane: %{id}"))?;
        window.panes.lock().unwrap().toggle_zoom();
        self.show();
        Ok(())
    }

    /// The mouse dragged a border of the shown window: the cell before it
    /// (numbered as the UI was given the layout) is now `size` cells.
    fn resize_cell(&self, index: usize, size: u16) -> std::result::Result<(), String> {
        let window = self.current_window().ok_or("no current window")?;
        window.panes.lock().unwrap().resize_cell(index, size);
        self.show();
        Ok(())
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
        self.show();
        true
    }

    fn rename_window(&self, id: u32, name: String) -> bool {
        let windows = self.windows.lock().unwrap();
        let Some(window) = windows.by_id(id) else {
            return false;
        };
        *window.name.lock().unwrap() = Some(name);
        drop(windows);
        self.show();
        true
    }

    /// Tells the UI what the session's clients are to see: its windows on
    /// the status line, as tmux lists them, and the current window laid out
    /// for their terminals.
    fn show(&self) {
        let Some(ui) = server_ui::running() else {
            return;
        };
        let (entries, current) = {
            let windows = self.windows.lock().unwrap();
            let entries: Vec<String> = windows
                .list
                .iter()
                .map(|window| {
                    let flag = if window.id == windows.current {
                        "*"
                    } else if windows.last == Some(window.id) {
                        "-"
                    } else {
                        ""
                    };
                    // tmux's flag for a window whose active pane has all of it.
                    let zoomed = if window.panes.lock().unwrap().zoomed {
                        "Z"
                    } else {
                        ""
                    };
                    format!("{}:{}{flag}{zoomed}", window.index, window.name())
                })
                .collect();
            (entries, windows.by_id(windows.current).cloned())
        };
        ui.session(self.id, &self.name, &entries);
        let Some(window) = current else {
            return;
        };
        let view = *self.view.lock().unwrap();
        let mut panes = window.panes.lock().unwrap();
        if let Some((cols, rows)) = view {
            panes.resize(cols, rows);
        }
        ui.window(self.id, &panes.shown_cells(), panes.active);
    }

    /// The room for the windows on the attached terminal changed.
    fn resized(&self, cols: u16, rows: u16) {
        *self.view.lock().unwrap() = Some((cols, rows));
        self.show();
    }

    /// Runs a key binding's tmux command for the session's current pane.
    fn key_command(self: &Arc<Self>, command: &str) {
        let Some(pane) = self.current_pane() else {
            return;
        };
        // tmux says why on its status line; for now the log does.
        if let Err(why) = self.pane_command(&pane, command) {
            log(&format!("{command}: {why}"));
        }
    }

    /// Runs a tmux command for a pane: a key binding's for the active pane,
    /// or `tmux`'s from the command line for the pane it names.
    fn pane_command(
        self: &Arc<Self>,
        pane: &Arc<Pane>,
        command: &str,
    ) -> std::result::Result<(), String> {
        let words = crate::tmux::split_command(command);
        // tmux's `;` between commands, as a binding of several has them.
        if words.iter().any(|word| word == ";") {
            for part in words
                .split(|word| word == ";")
                .filter(|part| !part.is_empty())
            {
                self.pane_command(pane, &crate::config::join(part))?;
            }
            return Ok(());
        }
        // The UI's mouse drag, what tmux binds to `resize-pane -M`: a size,
        // not a movement, so a drag reported twice or late still leaves the
        // border where the mouse put it. wmux's own word, not tmux's.
        if let [name, index, size] = words.as_slice() {
            if name == "resize-cell" {
                return match (index.parse(), size.parse()) {
                    (Ok(index), Ok(size)) => self.resize_cell(index, size),
                    _ => Err("resize-cell needs a cell and a size".to_string()),
                };
            }
        }
        let parsed = crate::commands::TmuxCommand::parse(&words)?;
        // A configuration file's commands: the server's, not the pane's.
        if let Some(done) = crate::config::run(&parsed) {
            return done.map(|()| UiPeers::keys_changed());
        }
        Binding {
            session: self,
            pane,
        }
        .handle(parsed)
        .map_err(|why| why.to_string())
    }

    /// Makes current the window a step from the current one leads to.
    fn step_window(&self, step: WindowStep) -> std::result::Result<(), String> {
        let to = {
            let windows = self.windows.lock().unwrap();
            let count = windows.list.len();
            let at = windows
                .list
                .iter()
                .position(|window| window.id == windows.current)
                .unwrap_or(0);
            match step {
                WindowStep::Next => windows.list.get((at + 1) % count.max(1)),
                WindowStep::Previous => windows.list.get((at + count.max(1) - 1) % count.max(1)),
                WindowStep::Last => windows.last.and_then(|last| windows.by_id(last)),
                WindowStep::Index(index) => windows.list.iter().find(|w| w.index == index),
            }
            .map(|window| window.id)
        };
        match to {
            Some(id) if self.select_window(id) => Ok(()),
            _ => Err("no such window".into()),
        }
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
            self.show();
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
            self.show();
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

    fn attach(&self, conn: Arc<PipeConn>) -> u32 {
        static NEXT_CLIENT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT_CLIENT.fetch_add(1, Ordering::Relaxed);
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

    fn detach(&self, id: u32) {
        self.clients.lock().unwrap().retain(|c| c.id != id);
    }

    /// Queues a message for one attached client. Never blocks, and drops a
    /// client that filled its queue, as [`Session::broadcast`] does.
    fn send_to(&self, id: u32, msg: ServerMsg) {
        let mut clients = self.clients.lock().unwrap();
        let stuck = clients
            .iter()
            .find(|client| client.id == id)
            .is_some_and(|client| client.outbound.try_send(msg).is_err());
        if stuck {
            log(&format!("dropping unresponsive client: {id}"));
            clients.retain(|client| client.id != id);
        }
    }

    fn client_pids(&self) -> Vec<u32> {
        let clients = self.clients.lock().unwrap();
        clients.iter().filter_map(|c| c.pid).collect()
    }

    fn client_count(&self) -> u32 {
        self.clients.lock().unwrap().len() as u32
    }

    /// A format expanded for one of the session's panes, as tmux expands a
    /// command's formats for its target; as written when the pane is gone.
    fn expand_for(&self, pane: u32, format: &str) -> String {
        let tree = self.tree();
        let found = tree.windows.iter().enumerate().find_map(|(window, facts)| {
            let position = facts.panes.iter().position(|facts| facts.id == pane)?;
            Some((window, position))
        });
        let Some((window, position)) = found else {
            return format.to_string();
        };
        let place = crate::target::Place::at(self.name.clone(), tree, window, position);
        crate::format::expand(format, &crate::tmux::variables(&place))
    }

    /// tmux's display-message: `text` on the status line of the session's
    /// clients, for `milliseconds` (display-time when 0).
    fn display(&self, text: &str, milliseconds: u32) -> std::result::Result<(), String> {
        match server_ui::running() {
            Some(ui) if self.client_count() > 0 => {
                ui.message(self.id, text, milliseconds);
                Ok(())
            }
            _ => Err("no client is attached to show the message".into()),
        }
    }

    /// A status line's format expanded for the session's current window and
    /// that window's active pane, as tmux expands status-left and status-right.
    fn status_text(&self, format: &str) -> String {
        let tree = self.tree();
        let Some(window) = tree.windows.iter().position(|window| window.current) else {
            return String::new();
        };
        let pane = tree.windows[window]
            .panes
            .iter()
            .position(|pane| pane.active)
            .unwrap_or(0);
        let place = crate::target::Place::at(self.name.clone(), tree, window, pane);
        crate::format::expand(format, &crate::tmux::variables(&place))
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

impl Drop for Pane {
    fn drop(&mut self) {
        if let (Backend::Pty(_), Some(ui)) = (&self.backend, server_ui::running()) {
            ui.pane_end(self.id);
        }
    }
}

/// What the server's UI reaches through its ids: the attached clients and
/// the panes of every session in the process.
struct UiPeers;

/// The UI's clients, each with the session it is attached to.
static UI_CLIENTS: Mutex<Vec<(u32, Weak<Session>)>> = Mutex::new(Vec::new());
/// The panes the UI draws.
static UI_PANES: Mutex<Vec<(u32, Weak<Pane>)>> = Mutex::new(Vec::new());

impl UiPeers {
    /// Starts the server's UI, which draws every client of the process, with
    /// the prefix key the server's environment names (`WMUX_PREFIX`), then
    /// reads the configuration file, as tmux's server does when it starts.
    fn start() {
        if let Err(reason) = server_ui::start(UiPeers, crate::client::configured_prefix()) {
            log(&format!("the UI did not start: {reason}"));
            return;
        }
        for problem in crate::config::load() {
            log(&format!("configuration: {problem}"));
        }
        Self::keys_changed();
    }

    /// Tells the UI the key tables, after a file or a command changed them.
    fn keys_changed() {
        if let Some(ui) = server_ui::running() {
            ui.keys_bound(&crate::config::described());
        }
    }

    fn pane_started(pane: &Arc<Pane>) {
        let mut panes = UI_PANES.lock().unwrap();
        panes.retain(|(_, known)| known.strong_count() > 0);
        panes.push((pane.id, Arc::downgrade(pane)));
    }

    fn client_attached(id: u32, sess: &Arc<Session>) {
        UI_CLIENTS.lock().unwrap().push((id, Arc::downgrade(sess)));
    }

    fn client_left(id: u32) {
        UI_CLIENTS.lock().unwrap().retain(|(known, _)| *known != id);
    }

    fn pane(id: u32) -> Option<Arc<Pane>> {
        let panes = UI_PANES.lock().unwrap();
        panes
            .iter()
            .find(|(known, _)| *known == id)
            .and_then(|(_, pane)| pane.upgrade())
    }

    fn session_of(client: u32) -> Option<Arc<Session>> {
        let clients = UI_CLIENTS.lock().unwrap();
        clients
            .iter()
            .find(|(known, _)| *known == client)
            .and_then(|(_, sess)| sess.upgrade())
    }
}

impl server_ui::Server for UiPeers {
    fn to_client(&self, client: u32, bytes: &[u8]) {
        if let Some(sess) = UiPeers::session_of(client) {
            sess.send_to(client, ServerMsg::Output(bytes.to_vec()));
        }
    }

    fn detach_client(&self, client: u32) {
        if let Some(sess) = UiPeers::session_of(client) {
            sess.send_to(client, ServerMsg::Detached);
        }
    }

    fn to_pane(&self, pane: u32, bytes: &[u8]) {
        if let Some(pane) = UiPeers::pane(pane) {
            if let Err(e) = pane.input(bytes) {
                log(&format!("input dropped: {e:#}"));
            }
        }
    }

    fn resize_pane(&self, pane: u32, cols: u16, rows: u16) {
        if let Some(pane) = UiPeers::pane(pane) {
            pane.resize(cols, rows);
        }
    }

    fn pane_titled(&self, pane: u32, title: &str) {
        if let Some(pane) = UiPeers::pane(pane) {
            *pane.title.lock().unwrap() = title.to_string();
        }
    }

    fn window_area(&self, client: u32, cols: u16, rows: u16) {
        if let Some(sess) = UiPeers::session_of(client) {
            sess.resized(cols, rows);
        }
    }

    fn command(&self, client: u32, command: &str) {
        let Some(sess) = UiPeers::session_of(client) else {
            return;
        };
        // Off the UI thread: a new window or pane starts a program.
        let command = command.to_string();
        std::thread::spawn(move || sess.key_command(&command));
    }

    fn expand(&self, client: u32, format: &str) -> String {
        match UiPeers::session_of(client) {
            Some(sess) => sess.status_text(format),
            None => format.to_string(),
        }
    }

    fn copied(&self, _pane: u32, text: &str) {
        let request = BufferRequest::Set {
            name: None,
            text: text.to_string(),
            append: false,
        };
        // Off the UI thread, which the new list is posted back to.
        std::thread::spawn(move || buffer_request(request));
    }
}

/// tmux's paste buffers: the server's, the same from every session.
static BUFFERS: Mutex<Buffers> = Mutex::new(Buffers::new());

/// Carries out a tmux buffer command; a change is shown to the UI, whose
/// menu chooses among the buffers.
fn buffer_request(request: BufferRequest) -> ServerMsg {
    let listed = |buffer: &Buffer| (buffer.name.clone(), buffer.text.clone());
    let changes = !matches!(request, BufferRequest::Show { .. } | BufferRequest::List);
    let mut buffers = BUFFERS.lock().unwrap();
    let reply = match request {
        BufferRequest::Set { name, text, append } => buffers
            .set(name.as_deref(), &text, append)
            .map(|()| ServerMsg::Done),
        BufferRequest::Show { name } => buffers
            .get(name.as_deref())
            .map(|buffer| ServerMsg::Buffers(vec![listed(buffer)]))
            .ok_or_else(|| buffers::no_buffer(name.as_deref())),
        BufferRequest::List => Ok(ServerMsg::Buffers(
            buffers.list().iter().map(listed).collect(),
        )),
        BufferRequest::Delete { name } => buffers.delete(name.as_deref()).map(|()| ServerMsg::Done),
        BufferRequest::Paste { pane, name, delete } => {
            match buffers
                .get(name.as_deref())
                .map(|buffer| buffer.text.clone())
            {
                None => Err(buffers::no_buffer(name.as_deref())),
                Some(text) => paste(pane, &text)
                    .and_then(|()| match delete {
                        true => buffers.delete(name.as_deref()),
                        false => Ok(()),
                    })
                    .map(|()| ServerMsg::Done),
            }
        }
    };
    if changes {
        if let Some(ui) = server_ui::running() {
            ui.buffers(&buffers.list().iter().map(listed).collect::<Vec<_>>());
        }
    }
    reply.unwrap_or_else(ServerMsg::Error)
}

/// A wait-for channel: who waits on it, whether it was signalled with no one
/// waiting, how many times it was signalled, and whether its lock is held.
#[derive(Debug, Default)]
struct Channel {
    waiters: usize,
    woken: bool,
    signals: u64,
    locked: bool,
}

/// tmux's wait-for channels, the server's, and the change every waiter
/// waits on.
static CHANNELS: std::sync::LazyLock<(
    Mutex<std::collections::HashMap<String, Channel>>,
    std::sync::Condvar,
)> = std::sync::LazyLock::new(Default::default);

/// Carries out a wait-for, blocking the caller until it is done.
fn wait_for(name: &str, step: WaitStep) -> ServerMsg {
    let (lock, changed) = &*CHANNELS;
    let mut channels = lock.lock().unwrap();
    match step {
        WaitStep::Signal => {
            let channel = channels.entry(name.to_string()).or_default();
            match channel.waiters {
                0 => channel.woken = true,
                _ => channel.signals += 1,
            }
            changed.notify_all();
        }
        WaitStep::Wait => {
            let channel = channels.entry(name.to_string()).or_default();
            if channel.woken {
                channel.woken = false;
                return ServerMsg::Done;
            }
            channel.waiters += 1;
            let signals = channel.signals;
            channels = changed
                .wait_while(channels, |channels| {
                    channels.get(name).is_some_and(|c| c.signals == signals)
                })
                .unwrap();
            if let Some(channel) = channels.get_mut(name) {
                channel.waiters -= 1;
            }
        }
        WaitStep::Lock => {
            channels = changed
                .wait_while(channels, |channels| {
                    channels.get(name).is_some_and(|c| c.locked)
                })
                .unwrap();
            channels.entry(name.to_string()).or_default().locked = true;
        }
        WaitStep::Unlock => match channels.get_mut(name) {
            Some(channel) if channel.locked => {
                channel.locked = false;
                changed.notify_all();
            }
            _ => return ServerMsg::Error(format!("channel {name} not locked")),
        },
    }
    ServerMsg::Done
}

/// A shell command a binding runs (run-shell, if-shell's condition), with no
/// console of its own: whether it succeeded, and what it wrote.
fn run_shell(command: &str) -> std::result::Result<(bool, String), String> {
    use std::process::Stdio;
    let mut process = crate::launch::shell_command(command);
    crate::platform::process::without_window(&mut process);
    process
        .stdin(Stdio::null())
        .output()
        .map(|output| {
            let mut written = String::from_utf8_lossy(&output.stdout).into_owned();
            written.push_str(&String::from_utf8_lossy(&output.stderr));
            (output.status.success(), written)
        })
        .map_err(|e| format!("{e}"))
}

/// The last line a command wrote, the one a status line has room for.
fn last_line(written: &str) -> Option<&str> {
    written
        .lines()
        .map(str::trim_end)
        .rfind(|line| !line.is_empty())
}

/// A tmux command run for a pane: a key binding's, for the active one, or
/// one from the command line for the pane it names.
struct Binding<'a> {
    session: &'a Arc<Session>,
    pane: &'a Arc<Pane>,
}

impl Binding<'_> {
    /// The pane a binding's -t names: its own when none, else a pane id.
    fn pane_named(&self, target: Option<&str>) -> std::result::Result<u32, String> {
        match target {
            None => Ok(self.pane.id),
            Some(target) => target
                .strip_prefix('%')
                .and_then(|id| id.parse().ok())
                .ok_or_else(|| format!("can't find pane: {target}")),
        }
    }

    /// A binding's window commands act on its own window; -t is not read.
    fn own_window(target: Option<&str>) -> std::result::Result<(), String> {
        match target {
            None => Ok(()),
            Some(target) => Err(format!("a key binding can't name a window yet: {target}")),
        }
    }

    fn step(&self, step: PaneStep) -> Handled {
        Ok(self.session.step_pane(self.pane.id, step)?)
    }
}

impl crate::commands::Handler for Binding<'_> {
    fn new_window(&self, command: commands::NewWindow) -> Handled {
        let program = std::iter::once(command.shell_command)
            .flatten()
            .chain(command.argument);
        self.session
            .new_window(NewWindow {
                name: command.window_name.unwrap_or_default(),
                select: !command.detached,
                directory: command.start_directory.unwrap_or_default(),
                command: program.collect(),
                ..Default::default()
            })
            .map(|_| ())
            .map_err(|e| CommandError::Failed(format!("{e:#}")))
    }

    fn split_window(&self, command: commands::SplitWindow) -> Handled {
        let size =
            crate::layout::Size::parse(command.size.as_deref(), command.percentage.as_deref())?;
        let program = std::iter::once(command.shell_command)
            .flatten()
            .chain(command.argument);
        self.session
            .split_window(SplitWindow {
                pane: self.pane_named(command.target_pane.as_deref())?,
                side_by_side: command.horizontal,
                before: command.before,
                select: !command.detached,
                size,
                directory: command.start_directory.unwrap_or_default(),
                command: program.collect(),
            })
            .map(|_| ())
            .map_err(|e| CommandError::Failed(format!("{e:#}")))
    }

    fn select_pane(&self, command: commands::SelectPane) -> Handled {
        let steps = [
            (command.left, PaneStep::Left),
            (command.right, PaneStep::Right),
            (command.up, PaneStep::Up),
            (command.down, PaneStep::Down),
            (command.last, PaneStep::Last),
        ];
        if let Some((_, step)) = steps.iter().find(|(asked, _)| *asked) {
            return self.step(*step);
        }
        match command.target_pane.as_deref() {
            Some(":.+") => self.step(PaneStep::Next),
            target => {
                let id = self.pane_named(target)?;
                match self.session.select_pane(id) {
                    true => Ok(()),
                    false => Err(format!("can't find pane: %{id}").into()),
                }
            }
        }
    }

    fn last_pane(&self, command: commands::LastPane) -> Handled {
        Self::own_window(command.target_window.as_deref())?;
        self.step(PaneStep::Last)
    }

    fn kill_pane(&self, command: commands::KillPane) -> Handled {
        let id = self.pane_named(command.target_pane.as_deref())?;
        match self.session.kill_pane(id) {
            true => Ok(()),
            false => Err(format!("can't find pane: %{id}").into()),
        }
    }

    fn kill_window(&self, command: commands::KillWindow) -> Handled {
        Self::own_window(command.target_window.as_deref())?;
        match self.session.kill_window(self.pane.window) {
            true => Ok(()),
            false => Err(format!("can't find window: @{}", self.pane.window).into()),
        }
    }

    fn resize_pane(&self, command: commands::ResizePane) -> Handled {
        /// tmux moves a border one cell unless told how far.
        const ONE_CELL: &str = "1";
        let id = self.pane_named(command.target_pane.as_deref())?;
        if command.zoom {
            return Ok(self.session.toggle_zoom(id)?);
        }
        let ways = [
            (command.left, Direction::Left),
            (command.right, Direction::Right),
            (command.up, Direction::Up),
            (command.down, Direction::Down),
        ];
        let Some((given, direction)) = ways
            .into_iter()
            .find_map(|(way, direction)| way.map(|given| (given, direction)))
        else {
            return Err("resize-pane needs -L, -R, -U, -D or -Z".to_string().into());
        };
        let amount = given
            .or(command.adjustment)
            .unwrap_or_else(|| ONE_CELL.to_string());
        let cells = amount
            .parse()
            .map_err(|_| format!("adjustment {amount} is invalid"))?;
        Ok(self.session.resize_pane(id, direction, cells)?)
    }

    fn next_window(&self, _: commands::NextWindow) -> Handled {
        Ok(self.session.step_window(WindowStep::Next)?)
    }

    fn previous_window(&self, _: commands::PreviousWindow) -> Handled {
        Ok(self.session.step_window(WindowStep::Previous)?)
    }

    fn last_window(&self, _: commands::LastWindow) -> Handled {
        Ok(self.session.step_window(WindowStep::Last)?)
    }

    fn select_window(&self, command: commands::SelectWindow) -> Handled {
        let step = match (
            command.last,
            command.next,
            command.previous,
            command.target_window.as_deref(),
        ) {
            (true, ..) => WindowStep::Last,
            (_, true, ..) => WindowStep::Next,
            (_, _, true, _) => WindowStep::Previous,
            (.., Some(target)) => match target.strip_prefix(":=").map(str::parse::<u32>) {
                Some(Ok(index)) => WindowStep::Index(index),
                _ => return Err(format!("can't find window: {target}").into()),
            },
            _ => return Ok(()),
        };
        Ok(self.session.step_window(step)?)
    }

    fn swap_pane(&self, command: commands::SwapPane) -> Handled {
        match (command.up, command.down) {
            (true, _) => Ok(self.session.swap_pane(self.pane.id, true)?),
            (_, true) => Ok(self.session.swap_pane(self.pane.id, false)?),
            _ => Err("swap-pane needs -U or -D".to_string().into()),
        }
    }

    fn rotate_window(&self, command: commands::RotateWindow) -> Handled {
        Ok(self.session.rotate_window(self.pane.id, !command.down)?)
    }

    fn next_layout(&self, _: commands::NextLayout) -> Handled {
        Ok(self
            .session
            .with_panes(self.pane.id, |panes| panes.arrange_next(true))?)
    }

    fn previous_layout(&self, _: commands::PreviousLayout) -> Handled {
        Ok(self
            .session
            .with_panes(self.pane.id, |panes| panes.arrange_next(false))?)
    }

    fn select_layout(&self, command: commands::SelectLayout) -> Handled {
        match (command.next, command.previous, command.layout_name) {
            (_, true, _) => self.previous_layout(Default::default()),
            (false, _, Some(name)) => match Preset::named(&name) {
                Some(preset) => Ok(self
                    .session
                    .with_panes(self.pane.id, |panes| panes.arrange(preset))?),
                None => Err(format!("unknown layout: {name}").into()),
            },
            // tmux's select-layout with no preset lays out the last chosen again.
            _ => self.next_layout(Default::default()),
        }
    }

    fn display_message(&self, command: commands::DisplayMessage) -> Handled {
        let milliseconds = match command.delay.as_deref() {
            Some(delay) => delay
                .parse()
                .map_err(|_| format!("-d {delay}: not a time"))?,
            None => 0,
        };
        let text = self
            .session
            .expand_for(self.pane.id, command.message.as_deref().unwrap_or("#S"));
        match command.print {
            true => Ok(()),
            false => Ok(self.session.display(&text, milliseconds)?),
        }
    }

    fn run_shell(&self, command: commands::RunShell) -> Handled {
        let Some(program) = command.shell_command else {
            return Err("run-shell needs a command".to_string().into());
        };
        let line = std::iter::once(program)
            .chain(command.argument)
            .collect::<Vec<_>>()
            .join(" ");
        let line = self.session.expand_for(self.pane.id, &line);
        let (sess, pane) = (self.session.clone(), self.pane.clone());
        let tmux_command = command.tmux_command;
        // tmux shows what the command wrote in the pane; wmux shows its
        // last line on the status line, as a message.
        let run = move || {
            let result = match tmux_command {
                true => sess.pane_command(&pane, &line),
                false => run_shell(&line).and_then(|(succeeded, written)| {
                    if let Some(last) = last_line(&written) {
                        let _ = sess.display(last, 0);
                    }
                    match succeeded {
                        true => Ok(()),
                        false => Err("returned an error".into()),
                    }
                }),
            };
            if let Err(why) = result {
                log(&format!("run-shell {line}: {why}"));
            }
        };
        match command.background {
            true => drop(std::thread::spawn(run)),
            false => run(),
        }
        Ok(())
    }

    fn if_shell(&self, command: commands::IfShell) -> Handled {
        let condition = self.session.expand_for(self.pane.id, &command.condition);
        let holds = match command.format {
            true => crate::format::is_true(&condition),
            false => run_shell(&condition)?.0,
        };
        let chosen = match holds {
            true => Some(&command.then),
            false => command.otherwise.as_ref(),
        };
        match chosen {
            Some(chosen) => Ok(self.session.pane_command(self.pane, chosen)?),
            None => Ok(()),
        }
    }

    fn wait_for(&self, command: commands::WaitFor) -> Handled {
        let step = match (command.signal, command.lock, command.unlock) {
            (true, _, _) => WaitStep::Signal,
            (_, true, _) => WaitStep::Lock,
            (_, _, true) => WaitStep::Unlock,
            _ => WaitStep::Wait,
        };
        match wait_for(&command.name, step) {
            ServerMsg::Error(why) => Err(why.into()),
            _ => Ok(()),
        }
    }

    fn paste_buffer(&self, command: commands::PasteBuffer) -> Handled {
        match buffer_request(BufferRequest::Paste {
            pane: self.pane.id,
            name: command.buffer_name,
            delete: command.delete,
        }) {
            ServerMsg::Error(why) => Err(why.into()),
            _ => Ok(()),
        }
    }
}

/// Text into a pane's program as a paste: by the UI, which brackets it when
/// the program asked for that; typed, where there is no UI.
fn paste(pane: u32, text: &str) -> std::result::Result<(), String> {
    let found = UiPeers::pane(pane).ok_or_else(|| format!("can't find pane: %{pane}"))?;
    match server_ui::running() {
        Some(ui) if ui.paste(pane, text) => Ok(()),
        Some(_) => Err("the UI did not take the paste".into()),
        None => found.input(text.as_bytes()).map_err(|e| format!("{e:#}")),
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
    #[cfg(not(windows))]
    fn adopt(self: &Arc<Self>, _adoption: Adoption) -> Result<String> {
        anyhow::bail!("only Windows hands wmux a console to adopt")
    }

    /// Takes over a console Windows handed to another wmux process, and
    /// returns the name its session was given.
    #[cfg(windows)]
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
            ClientMsg::Buffer(request) => buffer_request(request),
            ClientMsg::WaitFor { channel, step } => wait_for(&channel, step),
            ClientMsg::Version => ServerMsg::Version(crate::protocol::PROTOCOL),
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
    let path = session::Server::from_environment().server_pipe_path_for(&sid);
    let mut listener =
        PipeListener::bind(&path, &sid).context("a wmux server is already running")?;
    log(&format!("server listening on {path}"));
    leave_the_callers_directory();
    UiPeers::start();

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
    let home = crate::platform::user::home().unwrap_or_else(std::env::temp_dir);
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
    UiPeers::start();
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
#[cfg(windows)]
pub(crate) struct ForeignPty {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn std::io::Write + Send>,
    pub control: Box<dyn PtyControl>,
    /// Blocks until the program ends and returns its exit code.
    pub wait: Box<dyn FnOnce() -> i32 + Send>,
}

/// Hosts a pseudoconsole that was created elsewhere: the default-terminal
/// handoff, where OpenConsole owns the console and wmux gets its pipes.
#[cfg(windows)]
pub(crate) fn run_foreign(
    listener: PipeListener,
    name: &str,
    pty: ForeignPty,
    cols: u16,
    rows: u16,
    command: String,
    policy: ExitPolicy,
) -> Result<()> {
    UiPeers::start();
    let sess = Session::new(name.to_string(), 0, String::new(), Home::Process);
    sess.open_window(None, None, |seat| {
        Ok(foreign_pane(pty, cols, rows, command, policy, seat))
    })?;
    serve(listener, sess)
}

/// Makes a pane of a pseudoconsole that was created elsewhere.
#[cfg(windows)]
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
    // agree with the pane before the first byte is drawn.
    if let Err(e) = control.resize(cols, rows) {
        log(&format!("initial resize to {cols}x{rows} failed: {e:#}"));
    }
    let pane = Pane::new(
        seat,
        Backend::Pty(Box::new(Pty {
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
    let path = session::Server::from_environment().pipe_path_for(&sid, name);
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
    #[cfg(unix)]
    let program_id = child.process_id();
    let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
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
            writer: Mutex::new(writer),
            control: Mutex::new(Box::new(OwnedPty {
                master: Some(pair.master),
                killer,
                #[cfg(unix)]
                program: program_id,
                #[cfg(unix)]
                exited: exited.clone(),
            })),
            size: Mutex::new((cols, rows)),
        })),
        command.join(" "),
        program.policy,
    );

    spawn_pty_pump(pane.clone(), reader);
    spawn_child_reaper(pane.clone(), child, exited);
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

/// Streams pty output to the UI, which draws it and keeps the pane's screen.
fn spawn_pty_pump(
    pane: Arc<Pane>,
    mut reader: Box<dyn Read + Send>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; PTY_CHUNK];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => pane.wrote(&buf[..n]),
                Err(e) => {
                    log(&format!("pty read failed: {e}"));
                    break;
                }
            }
        }
    })
}

/// Waits for the child and takes its pane down when it exits; `exited` says
/// it has been reaped.
fn spawn_child_reaper(
    pane: Arc<Pane>,
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
    exited: Arc<std::sync::atomic::AtomicBool>,
) {
    std::thread::spawn(move || {
        let code = match child.wait() {
            Ok(status) => status.exit_code() as i32,
            Err(e) => {
                log(&format!("waiting for the child failed: {e}"));
                -1
            }
        };
        exited.store(true, Ordering::SeqCst);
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
    // The client's id in the UI, once it attached.
    let mut attached: Option<u32> = None;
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
                    // A kept session shows its last screen and how it ended,
                    // then lets the client go: there is nothing left to drive.
                    if let Some(code) = pane.exit_code().filter(|_| sess.pane_count() == 1) {
                        ServerMsg::Repaint(pane.screen()).write_to(&mut &*conn)?;
                        ServerMsg::Exited(code).write_to(&mut &*conn)?;
                        return Ok(());
                    }
                    let Some(ui) = server_ui::running() else {
                        let why = server_ui::failure().unwrap_or("it was not started");
                        ServerMsg::Error(format!("the server cannot draw: {why}"))
                            .write_to(&mut &*conn)?;
                        return Ok(());
                    };
                    let id = sess.attach(conn.clone());
                    UiPeers::client_attached(id, &sess);
                    // Told what to show first: the UI lays the session out
                    // for this terminal once it has asked for its room.
                    sess.show();
                    ui.client_attach(id, sess.id, cols, rows);
                    attached = Some(id);
                }
                ClientMsg::Input(bytes) if attached.is_some() => {
                    if let (Some(ui), Some(id)) = (server_ui::running(), attached) {
                        ui.client_input(id, &bytes);
                    }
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
                ClientMsg::Resize { cols, rows } => match (&addressed, attached) {
                    (_, Some(id)) => {
                        if let Some(ui) = server_ui::running() {
                            ui.client_resize(id, cols, rows);
                        }
                    }
                    (None, None) => sess.resized(cols, rows),
                    (Some(pane), None) => sess.resize_window_of(pane, cols, rows),
                },
                ClientMsg::Detach => return Ok(()),
                ClientMsg::Kill => {
                    log(&format!("session {} killed on request", sess.name));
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
                ClientMsg::PaneCommand { pane, command } => {
                    let reply = match sess.pane(pane) {
                        Some(found) => match sess.pane_command(&found, &command) {
                            Ok(()) => ServerMsg::Done,
                            Err(why) => ServerMsg::Error(why),
                        },
                        None => ServerMsg::Error(format!("can't find pane: %{pane}")),
                    };
                    reply.write_to(&mut &*conn)?;
                }
                ClientMsg::Buffer(request) => buffer_request(request).write_to(&mut &*conn)?,
                ClientMsg::WaitFor { channel, step } => {
                    wait_for(&channel, step).write_to(&mut &*conn)?
                }
                ClientMsg::Version => {
                    ServerMsg::Version(crate::protocol::PROTOCOL).write_to(&mut &*conn)?
                }
                ClientMsg::NewSession(_) | ClientMsg::AdoptSession(_) | ClientMsg::KillServer => {
                    ServerMsg::Error("that is asked of the server, not of a session".into())
                        .write_to(&mut &*conn)?;
                }
            }
        }
    })();

    if let Some(id) = attached {
        if let Some(ui) = server_ui::running() {
            ui.client_leave(id);
        }
        UiPeers::client_left(id);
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

/// Appends a line to `wmux.log` in the system's log directory
/// (`platform::process::log_directory`) when `WMUX_LOG` is set.
///
/// A detached server has no console, so this is the only way to see what it
/// is doing. Off by default to avoid writing to disk during normal use.
pub fn log(message: &str) {
    if std::env::var_os("WMUX_LOG").is_none() {
        return;
    }
    let Some(dir) = crate::platform::process::log_directory() else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(crate::launch::LOG_FILE))
    {
        let _ = writeln!(f, "[{}] {}", std::process::id(), message);
    }
}
