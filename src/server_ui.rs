//! The server's UI: one ShojiTty application in `wmux-panes.dll`
//! (`panes/ServerUi.cs`), on a thread of its own, that draws every attached
//! client's terminal and decides what its keys do (#57), as tmux's server
//! does for all its sessions and clients.
//!
//! The server keeps the sessions, their windows and how each is divided, and
//! tells the UI; the UI answers through [`Server`], on its own thread.

use std::sync::OnceLock;

use crate::layout::{Rect, Shape, Split};

/// The library's file name, as NativeAOT names a shared library on each
/// system: the assembly's name and the system's suffix, with no `lib` prefix.
#[cfg(windows)]
const LIBRARY: &str = "wmux-panes.dll";
#[cfg(target_os = "macos")]
const LIBRARY: &str = "wmux-panes.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const LIBRARY: &str = "wmux-panes.so";

/// An export before it is known for what it is.
pub(crate) type Export = unsafe extern "system" fn() -> isize;

/// `wmux-panes.dll` (`panes/`), compiled ahead of time from .NET and
/// published beside `wmux.exe` by `build.rs`; loaded for the life of the
/// process, by the server for its UI and by the attach client for its
/// terminal ([`crate::client_ui`]).
pub(crate) struct Module {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HMODULE,
    /// What `dlopen` returned.
    #[cfg(unix)]
    handle: *mut std::ffi::c_void,
    path: std::path::PathBuf,
}

/// The library, loaded once per process.
pub(crate) fn library() -> Result<&'static Module, &'static str> {
    static LIBRARY: OnceLock<Result<Module, String>> = OnceLock::new();
    LIBRARY
        .get_or_init(Module::load)
        .as_ref()
        .map_err(String::as_str)
}

// SAFETY: a module handle is valid on any thread, for the life of the process.
unsafe impl Send for Module {}
unsafe impl Sync for Module {}

impl Module {
    #[cfg(unix)]
    fn load() -> Result<Module, String> {
        use std::os::unix::ffi::OsStrExt;
        let path = Module::path()?;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("{} has a NUL in its path", path.display()))?;
        // SAFETY: a NUL-terminated path; the library stays loaded for the
        // life of the process, so the functions found in it stay valid.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            // SAFETY: dlerror returns a NUL-terminated message, or null.
            let reason = unsafe { libc::dlerror() };
            let reason = match reason.is_null() {
                true => "no reason given".into(),
                false => unsafe { std::ffi::CStr::from_ptr(reason) }.to_string_lossy(),
            };
            return Err(format!("{} could not be loaded: {reason}", path.display()));
        }
        Ok(Module { handle, path })
    }

    #[cfg(windows)]
    fn load() -> Result<Module, String> {
        let path = Module::path()?;
        let wide: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: a NUL-terminated path; the module stays loaded for the
        // life of the process, so the functions found in it stay valid.
        let handle =
            unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryW(wide.as_ptr()) };
        if handle.is_null() {
            return Err(format!(
                "{} could not be loaded: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Module { handle, path })
    }

    /// Beside the executable: the real one, when it was started through a
    /// link (winget's).
    fn path() -> Result<std::path::PathBuf, String> {
        let exe = std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .map_err(|e| format!("could not tell where wmux.exe is: {e}"))?;
        let beside = exe.parent().unwrap_or(std::path::Path::new("."));
        // A test binary is not beside the executable: the build says where
        // it published the library.
        let built = if cfg!(test) {
            option_env!("WMUX_PANES_BUILT").map(std::path::PathBuf::from)
        } else {
            None
        };
        std::iter::once(beside.join(LIBRARY))
            .chain(built)
            .find(|place| place.is_file())
            .ok_or_else(|| format!("{LIBRARY} is not beside {}", exe.display()))
    }

    /// An export, to be transmuted to its signature by the caller.
    #[cfg(unix)]
    pub(crate) fn export(&self, name: &str) -> Result<Export, String> {
        let symbol = format!("{name}\0");
        // SAFETY: a loaded library and a NUL-terminated name.
        let address = unsafe { libc::dlsym(self.handle, symbol.as_ptr().cast()) };
        match address.is_null() {
            true => Err(format!("{} has no export {name}", self.path.display())),
            // SAFETY: a function's address, as every export of the library is.
            false => Ok(unsafe { std::mem::transmute::<*mut std::ffi::c_void, Export>(address) }),
        }
    }

    /// An export, to be transmuted to its signature by the caller.
    #[cfg(windows)]
    pub(crate) fn export(&self, name: &str) -> Result<Export, String> {
        let symbol = format!("{name}\0");
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe {
            windows_sys::Win32::System::LibraryLoader::GetProcAddress(self.handle, symbol.as_ptr())
        }
        .ok_or_else(|| format!("{} has no export {name}", self.path.display()))
    }
}

/// What the UI asks of the server. Called on the UI's thread: an
/// implementation may call [`Ui`] (which only queues), but must not wait
/// for anything the UI thread does.
pub trait Server: Send + Sync + 'static {
    /// Bytes for a client's terminal.
    fn to_client(&self, client: u32, bytes: &[u8]);
    /// The client is to be detached.
    fn detach_client(&self, client: u32);
    /// Bytes for a pane's program, as if typed.
    fn to_pane(&self, pane: u32, bytes: &[u8]);
    /// A pane's console is to take a size.
    fn resize_pane(&self, pane: u32, cols: u16, rows: u16);
    /// The title a pane's program gave itself changed (tmux's `pane_title`).
    fn pane_titled(&self, pane: u32, title: &str);
    /// The room a client's terminal has for its session's windows.
    fn window_area(&self, client: u32, cols: u16, rows: u16);
    /// A tmux command for the client's session, a key binding's.
    fn command(&self, client: u32, command: &str);
    /// A pane copied `text` (copy mode, a mouse selection): tmux's new buffer.
    fn copied(&self, pane: u32, text: &str);
    /// A format (a status line's) expanded for the client's session, its
    /// current window and that window's active pane.
    fn expand(&self, client: u32, format: &str) -> String;
}

/// What the library is given to reach the server (`UiCallbacks` in
/// `panes/ServerUi.cs`, field for field).
#[repr(C)]
struct Callbacks {
    to_client: extern "C" fn(u32, *const u8, i32),
    detach_client: extern "C" fn(u32),
    to_pane: extern "C" fn(u32, *const u8, i32),
    resize_pane: extern "C" fn(u32, i32, i32),
    window_area: extern "C" fn(u32, i32, i32),
    command: extern "C" fn(u32, *const u8, i32),
    pane_titled: extern "C" fn(u32, *const u8, i32),
    copied: extern "C" fn(u32, *const u8, i32),
    expand: extern "C" fn(u32, *const u8, i32, *mut u8, i32) -> i32,
}

/// A cell of a window's layout (`LayoutCell` in `panes/ServerUi.cs`): a
/// pane, or a cell divided into the cells that follow it.
#[repr(C)]
struct LayoutCell {
    shape: i32,
    /// The pane's id, or how many cells a divided cell holds.
    pane_or_count: u32,
    top: i32,
    left: i32,
    rows: i32,
    cols: i32,
}

impl LayoutCell {
    const PANE: i32 = 0;
    const SIDE_BY_SIDE: i32 = 1;
    const ONE_ABOVE_THE_OTHER: i32 = 2;

    fn of(shape: Shape, rect: Rect) -> LayoutCell {
        let (shape, pane_or_count) = match shape {
            Shape::Pane(pane) => (Self::PANE, pane),
            Shape::Divided(split, cells) => (
                match split {
                    Split::LeftRight => Self::SIDE_BY_SIDE,
                    Split::TopBottom => Self::ONE_ABOVE_THE_OTHER,
                },
                u32::try_from(cells).unwrap_or(u32::MAX),
            ),
        };
        LayoutCell {
            shape,
            pane_or_count,
            top: i32::from(rect.top),
            left: i32::from(rect.left),
            rows: i32::from(rect.rows),
            cols: i32::from(rect.cols),
        }
    }
}

type Start = unsafe extern "C" fn(*const Callbacks, u8) -> i32;
type PaneNew = unsafe extern "C" fn(u32, i32, i32) -> i32;
type Bytes = unsafe extern "C" fn(u32, *const u8, i32) -> i32;
type One = unsafe extern "C" fn(u32) -> i32;
type Window = unsafe extern "C" fn(u32, *const LayoutCell, i32, u32) -> i32;
type ClientAttach = unsafe extern "C" fn(u32, u32, i32, i32) -> i32;
type Size = unsafe extern "C" fn(u32, i32, i32) -> i32;
type Read = unsafe extern "C" fn(u32, *mut u8, i32) -> i32;
type ReadBack = unsafe extern "C" fn(u32, i32, *mut u8, i32) -> i32;
type Text = unsafe extern "C" fn(*const u8, i32) -> i32;

/// The started UI: the library's exports (`panes/UiExports.cs`). Every call
/// only queues work for the UI thread.
pub struct Ui {
    pane_new: PaneNew,
    pane_output: Bytes,
    pane_end: One,
    session: Bytes,
    window: Window,
    client_attach: ClientAttach,
    client_input: Bytes,
    client_resize: Size,
    client_leave: One,
    pane_text: Read,
    pane_screen: Read,
    pane_snapshot: ReadBack,
    keys_bound: Text,
    paste: Bytes,
    buffers: Text,
}

static SERVER: OnceLock<Box<dyn Server>> = OnceLock::new();
static UI: OnceLock<Result<Ui, String>> = OnceLock::new();

/// Starts the UI once per process with `server` to answer it and `prefix`,
/// a control byte, as tmux's prefix key; later calls return the same UI and
/// drop their `server`.
pub fn start(server: impl Server, prefix: u8) -> Result<&'static Ui, &'static str> {
    UI.get_or_init(|| {
        let _ = SERVER.set(Box::new(server));
        Ui::start(prefix)
    })
    .as_ref()
    .map_err(String::as_str)
}

/// The UI, once started.
pub fn running() -> Option<&'static Ui> {
    UI.get()?.as_ref().ok()
}

/// Why the UI is not running, when it was started and failed.
pub fn failure() -> Option<&'static str> {
    UI.get()?.as_ref().err().map(String::as_str)
}

impl Ui {
    fn start(prefix: u8) -> Result<Ui, String> {
        let module = library()?;
        let export = |name: &'static str| module.export(name);
        // SAFETY: each export has the signature its type declares
        // (panes/UiExports.cs).
        let (start, ui) = unsafe {
            (
                std::mem::transmute::<Export, Start>(export("wmux_ui_start")?),
                Ui {
                    pane_new: std::mem::transmute::<Export, PaneNew>(export("wmux_ui_pane_new")?),
                    pane_output: std::mem::transmute::<Export, Bytes>(export(
                        "wmux_ui_pane_output",
                    )?),
                    pane_end: std::mem::transmute::<Export, One>(export("wmux_ui_pane_end")?),
                    session: std::mem::transmute::<Export, Bytes>(export("wmux_ui_session")?),
                    window: std::mem::transmute::<Export, Window>(export("wmux_ui_window")?),
                    client_attach: std::mem::transmute::<Export, ClientAttach>(export(
                        "wmux_ui_client_attach",
                    )?),
                    client_input: std::mem::transmute::<Export, Bytes>(export(
                        "wmux_ui_client_input",
                    )?),
                    client_resize: std::mem::transmute::<Export, Size>(export(
                        "wmux_ui_client_resize",
                    )?),
                    client_leave: std::mem::transmute::<Export, One>(export(
                        "wmux_ui_client_leave",
                    )?),
                    pane_text: std::mem::transmute::<Export, Read>(export("wmux_ui_pane_text")?),
                    pane_screen: std::mem::transmute::<Export, Read>(export(
                        "wmux_ui_pane_screen",
                    )?),
                    pane_snapshot: std::mem::transmute::<Export, ReadBack>(export(
                        "wmux_ui_pane_snapshot",
                    )?),
                    keys_bound: std::mem::transmute::<Export, Text>(export("wmux_ui_keys_bound")?),
                    paste: std::mem::transmute::<Export, Bytes>(export("wmux_ui_paste")?),
                    buffers: std::mem::transmute::<Export, Text>(export("wmux_ui_buffers")?),
                },
            )
        };
        let callbacks = Callbacks {
            to_client,
            detach_client,
            to_pane,
            resize_pane,
            window_area,
            command,
            pane_titled,
            copied,
            expand,
        };
        // SAFETY: the library copies the callbacks before returning.
        match unsafe { start(&callbacks, prefix) } {
            0 => Ok(ui),
            _ => Err("the UI in wmux-panes.dll did not start".to_string()),
        }
    }

    /// A pane's program started, `cols` by `rows`.
    pub fn pane_new(&self, pane: u32, cols: u16, rows: u16) {
        // SAFETY: integers only.
        unsafe { (self.pane_new)(pane, i32::from(cols), i32::from(rows)) };
    }

    /// A pane's program wrote `bytes`: drawn wherever the pane is shown,
    /// and kept in the pane's screen and history, which the UI holds.
    pub fn pane_output(&self, pane: u32, bytes: &[u8]) {
        // SAFETY: a buffer of the length given, copied before the call returns.
        unsafe { (self.pane_output)(pane, bytes.as_ptr(), len(bytes)) };
    }

    /// A pane is gone.
    pub fn pane_end(&self, pane: u32) {
        // SAFETY: an integer only.
        unsafe { (self.pane_end)(pane) };
    }

    /// Pastes `text` into a pane's program, bracketed when it asked for
    /// that (tmux's paste-buffer). False when the UI failed to take it.
    pub fn paste(&self, pane: u32, text: &str) -> bool {
        // SAFETY: a buffer of the length given, copied before the call returns.
        unsafe { (self.paste)(pane, text.as_ptr(), len(text.as_bytes())) == 0 }
    }

    /// The server's paste buffers, the newest first, for the menu that
    /// chooses one (tmux's choose-buffer): each name and text ended by NUL.
    pub fn buffers(&self, buffers: &[(String, String)]) {
        let mut listed = String::new();
        for (name, text) in buffers {
            listed.push_str(name);
            listed.push('\0');
            listed.push_str(&text.replace('\0', ""));
            listed.push('\0');
        }
        // SAFETY: a buffer of the length given, copied before the call returns.
        unsafe { (self.buffers)(listed.as_ptr(), len(listed.as_bytes())) };
    }

    /// The key tables a configuration file or a command set, as
    /// [`crate::config::described`] writes them.
    pub fn keys_bound(&self, described: &str) {
        // SAFETY: a buffer of the length given, copied before the call returns.
        unsafe { (self.keys_bound)(described.as_ptr(), len(described.as_bytes())) };
    }

    /// A session's name, and its windows as its status line lists them.
    pub fn session(&self, session: u32, name: &str, windows: &[String]) {
        let status = std::iter::once(name)
            .chain(windows.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        // SAFETY: a buffer of the length given, copied before the call returns.
        unsafe { (self.session)(session, status.as_ptr(), len(status.as_bytes())) };
    }

    /// A session's current window: its layout's cells, each before the
    /// cells it is divided into ([`crate::layout::Layout::cells`]), and the
    /// active pane.
    pub fn window(&self, session: u32, cells: &[(Shape, Rect)], active: u32) {
        let cells: Vec<LayoutCell> = cells
            .iter()
            .map(|(shape, rect)| LayoutCell::of(*shape, *rect))
            .collect();
        let count = i32::try_from(cells.len()).unwrap_or(i32::MAX);
        // SAFETY: an array of `count` cells, copied before the call returns.
        unsafe { (self.window)(session, cells.as_ptr(), count, active) };
    }

    /// A client attached to `session` with a terminal of `cols` by `rows`.
    pub fn client_attach(&self, client: u32, session: u32, cols: u16, rows: u16) {
        // SAFETY: integers only.
        unsafe { (self.client_attach)(client, session, i32::from(cols), i32::from(rows)) };
    }

    /// A client's terminal sent `bytes`: keys, mouse, answers.
    pub fn client_input(&self, client: u32, bytes: &[u8]) {
        // SAFETY: a buffer of the length given, copied before the call returns.
        unsafe { (self.client_input)(client, bytes.as_ptr(), len(bytes)) };
    }

    /// A client's terminal changed size.
    pub fn client_resize(&self, client: u32, cols: u16, rows: u16) {
        // SAFETY: integers only.
        unsafe { (self.client_resize)(client, i32::from(cols), i32::from(rows)) };
    }

    /// A client left.
    pub fn client_leave(&self, client: u32) {
        // SAFETY: an integer only.
        unsafe { (self.client_leave)(client) };
    }

    /// A pane's screen as text, a line per row (`capture-pane -p`). Waits
    /// for the UI thread; `None` when it has no such pane or did not answer.
    pub fn pane_text(&self, pane: u32) -> Option<String> {
        // SAFETY: a buffer of the capacity given, filled before the call returns.
        let text = read_out(|to, capacity| unsafe { (self.pane_text)(pane, to, capacity) })?;
        Some(String::from_utf8_lossy(&text).into_owned())
    }

    /// A pane's screen as the escape sequences that draw it on a terminal of
    /// its size, as [`Ui::pane_text`] reads it.
    pub fn pane_screen(&self, pane: u32) -> Option<Vec<u8>> {
        // SAFETY: a buffer of the capacity given, filled before the call returns.
        read_out(|to, capacity| unsafe { (self.pane_screen)(pane, to, capacity) })
    }

    /// A pane's cells, with up to `history` rows of its history above its
    /// screen, as [`crate::snapshot::Snapshot::from_cells`] reads them.
    /// Waits for the UI thread, as [`Ui::pane_text`] does.
    pub fn pane_cells(&self, pane: u32, history: usize) -> Option<Vec<u8>> {
        let history = i32::try_from(history).unwrap_or(i32::MAX);
        // SAFETY: a buffer of the capacity given, filled before the call returns.
        read_out(|to, capacity| unsafe { (self.pane_snapshot)(pane, history, to, capacity) })
    }
}

/// What a read export answers: asked again with room enough when it did
/// not fit; `None` when it failed.
fn read_out(mut read: impl FnMut(*mut u8, i32) -> i32) -> Option<Vec<u8>> {
    const FIRST_GUESS: usize = 64 * 1024;
    let mut buffer = vec![0u8; FIRST_GUESS];
    loop {
        let length = usize::try_from(read(buffer.as_mut_ptr(), len(&buffer))).ok()?;
        if length <= buffer.len() {
            buffer.truncate(length);
            return Some(buffer);
        }
        buffer = vec![0u8; length];
    }
}

fn len(bytes: &[u8]) -> i32 {
    i32::try_from(bytes.len()).unwrap_or(i32::MAX)
}

fn server() -> &'static dyn Server {
    SERVER
        .get()
        .expect("the UI calls back only once started")
        .as_ref()
}

/// A buffer the library passes to a callback, live for the call.
fn bytes<'a>(start: *const u8, length: i32) -> &'a [u8] {
    match usize::try_from(length) {
        Ok(length) if !start.is_null() && length > 0 => {
            // SAFETY: the library passes a buffer of the length it gives.
            unsafe { std::slice::from_raw_parts(start, length) }
        }
        _ => &[],
    }
}

fn size(n: i32) -> u16 {
    u16::try_from(n.max(1)).unwrap_or(u16::MAX)
}

extern "C" fn to_client(client: u32, start: *const u8, length: i32) {
    server().to_client(client, bytes(start, length));
}

extern "C" fn detach_client(client: u32) {
    server().detach_client(client);
}

extern "C" fn to_pane(pane: u32, start: *const u8, length: i32) {
    server().to_pane(pane, bytes(start, length));
}

extern "C" fn resize_pane(pane: u32, cols: i32, rows: i32) {
    server().resize_pane(pane, size(cols), size(rows));
}

extern "C" fn window_area(client: u32, cols: i32, rows: i32) {
    server().window_area(client, size(cols), size(rows));
}

extern "C" fn command(client: u32, start: *const u8, length: i32) {
    server().command(client, &String::from_utf8_lossy(bytes(start, length)));
}

extern "C" fn pane_titled(pane: u32, start: *const u8, length: i32) {
    server().pane_titled(pane, &String::from_utf8_lossy(bytes(start, length)));
}

extern "C" fn copied(pane: u32, start: *const u8, length: i32) {
    server().copied(pane, &String::from_utf8_lossy(bytes(start, length)));
}

/// The expanded format into the caller's buffer when it fits; its length
/// either way, so a longer one is asked for again with room for it.
extern "C" fn expand(
    client: u32,
    start: *const u8,
    length: i32,
    out: *mut u8,
    capacity: i32,
) -> i32 {
    let expanded = server().expand(client, &String::from_utf8_lossy(bytes(start, length)));
    let expanded = expanded.as_bytes();
    if !out.is_null() && usize::try_from(capacity).is_ok_and(|room| expanded.len() <= room) {
        // SAFETY: the caller's buffer holds `capacity` bytes, and the text fits.
        unsafe { std::ptr::copy_nonoverlapping(expanded.as_ptr(), out, expanded.len()) };
    }
    len(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Layout;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// What the UI asked of the test server, in order.
    #[derive(Debug, Clone, PartialEq)]
    enum Asked {
        ToClient(u32, Vec<u8>),
        Detach(u32),
        ToPane(u32, Vec<u8>),
        WindowArea(u32, u16, u16),
        Command(u32, String),
        Titled(u32, String),
    }

    static ASKED: Mutex<Vec<Asked>> = Mutex::new(Vec::new());

    struct Recorder;

    fn record(asked: Asked) {
        ASKED.lock().unwrap().push(asked);
    }

    impl Server for Recorder {
        fn to_client(&self, client: u32, bytes: &[u8]) {
            record(Asked::ToClient(client, bytes.to_vec()));
        }
        fn detach_client(&self, client: u32) {
            record(Asked::Detach(client));
        }
        fn to_pane(&self, pane: u32, bytes: &[u8]) {
            record(Asked::ToPane(pane, bytes.to_vec()));
        }
        fn resize_pane(&self, _pane: u32, _cols: u16, _rows: u16) {}
        fn pane_titled(&self, pane: u32, title: &str) {
            record(Asked::Titled(pane, title.to_string()));
        }
        fn window_area(&self, client: u32, cols: u16, rows: u16) {
            record(Asked::WindowArea(client, cols, rows));
        }
        fn command(&self, client: u32, command: &str) {
            record(Asked::Command(client, command.to_string()));
        }
        fn copied(&self, _pane: u32, _text: &str) {}
        fn expand(&self, _client: u32, format: &str) -> String {
            format.to_string()
        }
    }

    const SESSION_NAME: &str = "work";
    /// A pane title no host name or clock digit is likely to share a cell
    /// with, so the redrawn status line carries it whole.
    const TITLE: &str = "ZQXJK";
    /// What a program writes to set it (OSC 2).
    const TITLE_SET: &str = "\x1b]2;ZQXJK\x07";
    const COLS: u16 = 80;
    const ROWS: u16 = 24;
    /// The row tmux's status line takes.
    const STATUS_ROWS: u16 = 1;
    const CTRL_B: u8 = 0x02;
    /// Long enough for the UI thread on a loaded CI machine.
    const PATIENCE: Duration = Duration::from_secs(20);

    fn ui() -> &'static Ui {
        start(Recorder, CTRL_B).unwrap_or_else(|reason| panic!("{reason}"))
    }

    /// Waits until the UI has asked something `wanted` says yes to.
    fn until(wanted: impl Fn(&Asked) -> bool, what: &str) {
        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline {
            if ASKED.lock().unwrap().iter().any(&wanted) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("never {what}: {:?}", ASKED.lock().unwrap());
    }

    fn shown(client: u32, text: &str) -> impl Fn(&Asked) -> bool + '_ {
        move |asked| matches!(asked, Asked::ToClient(c, bytes) if *c == client && String::from_utf8_lossy(bytes).contains(text))
    }

    /// The client's terminal as it looks after all it was sent: a frame
    /// carries only the cells that changed.
    fn screen_of(client: u32) -> String {
        let nonzero = |n| std::num::NonZeroU16::new(n).expect("a terminal has rows and columns");
        let mut terminal = vt100::Parser::new(nonzero(ROWS), nonzero(COLS), 0);
        for asked in ASKED.lock().unwrap().iter() {
            if let Asked::ToClient(c, bytes) = asked {
                if *c == client {
                    terminal.process(bytes);
                }
            }
        }
        terminal.screen().contents()
    }

    /// Waits until the client's terminal shows `text`.
    fn until_on_screen(client: u32, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline {
            if screen_of(client).contains(text) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("never showed {text:?}:\n{}", screen_of(client));
    }

    /// A window of the test terminal's size, divided into `panes` side by
    /// side as the server divides one.
    fn side_by_side(panes: &[u32]) -> Layout {
        let mut layout = Layout::of_one_pane(panes[0], COLS, ROWS - STATUS_ROWS);
        for pair in panes.windows(2) {
            layout
                .split(pair[0], pair[1], Split::LeftRight, false, None)
                .expect("room for the panes of a test");
        }
        layout
    }

    /// Each test its own session, panes and client, since they share one UI:
    /// `panes` side by side, the first active, then a client attached.
    fn attached(session: u32, panes: &[u32], client: u32) -> &'static Ui {
        let ui = ui();
        let layout = side_by_side(panes);
        for (pane, rect) in layout.panes() {
            ui.pane_new(pane, rect.cols, rect.rows);
        }
        ui.session(session, SESSION_NAME, &["0:pwsh*".to_string()]);
        ui.window(session, &layout.cells(), panes[0]);
        ui.client_attach(client, session, COLS, ROWS);
        until(
            shown(client, &format!("[{SESSION_NAME}]")),
            "drew the status line",
        );
        ui
    }

    #[test]
    fn a_pane_s_output_is_shown_and_kept_for_capture() {
        const SESSION: u32 = 1;
        const PANE: u32 = 101;
        const CLIENT: u32 = 201;
        const SAID: &str = "from the program";
        let ui = attached(SESSION, &[PANE], CLIENT);
        ui.pane_output(PANE, SAID.as_bytes());
        until(shown(CLIENT, SAID), "showed the output");
        let text = ui.pane_text(PANE).expect("the UI has the pane");
        assert_eq!(text.lines().next(), Some(SAID));
    }

    #[test]
    fn a_pane_s_cells_and_history_are_read_from_the_ui() {
        const PANE: u32 = 120;
        const COLS: u16 = 10;
        const ROWS: u16 = 2;
        const WRITTEN: [&str; 4] = ["one", "two", "three", "four"];
        /// Red (ANSI 1) is the console's 4.
        const RED_ON_BLACK: u8 = 0x04;
        let ui = ui();
        ui.pane_new(PANE, COLS, ROWS);
        ui.pane_output(PANE, format!("\x1b[31m{}", WRITTEN.join("\r\n")).as_bytes());
        let history = WRITTEN.len() - usize::from(ROWS);
        let deadline = Instant::now() + PATIENCE;
        let snapshot = loop {
            let cells = ui.pane_cells(PANE, history).expect("the UI has the pane");
            let snapshot =
                crate::snapshot::Snapshot::from_cells(&cells).expect("cells the snapshot reads");
            if snapshot.to_text().ends_with(WRITTEN[WRITTEN.len() - 1]) || Instant::now() > deadline
            {
                break snapshot;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(snapshot.to_text(), WRITTEN.join("\n"));
        assert_eq!(usize::from(snapshot.history), history);
        assert_eq!(snapshot.row(0)[0].attr, RED_ON_BLACK);
    }

    #[test]
    fn the_window_gets_the_terminal_but_the_status_line() {
        const SESSION: u32 = 2;
        const PANE: u32 = 102;
        const CLIENT: u32 = 202;
        attached(SESSION, &[PANE], CLIENT);
        until(
            |asked| *asked == Asked::WindowArea(CLIENT, COLS, ROWS - STATUS_ROWS),
            "claimed the window area",
        );
        until(
            shown(CLIENT, &format!("[{SESSION_NAME}]")),
            "drew the status line",
        );
    }

    #[test]
    fn a_key_reaches_the_active_pane() {
        const SESSION: u32 = 3;
        const PANE: u32 = 103;
        const CLIENT: u32 = 203;
        let ui = attached(SESSION, &[PANE], CLIENT);
        ui.client_input(CLIENT, b"x");
        until(
            |asked| matches!(asked, Asked::ToPane(p, bytes) if *p == PANE && bytes == b"x"),
            "typed the key",
        );
    }

    #[test]
    fn prefix_then_d_detaches() {
        const SESSION: u32 = 4;
        const PANE: u32 = 104;
        const CLIENT: u32 = 204;
        let ui = attached(SESSION, &[PANE], CLIENT);
        ui.client_input(CLIENT, &[CTRL_B, b'd']);
        until(
            |asked| *asked == Asked::Detach(CLIENT),
            "detached the client",
        );
        let typed = ASKED
            .lock()
            .unwrap()
            .iter()
            .any(|asked| matches!(asked, Asked::ToPane(p, _) if *p == PANE));
        assert!(!typed, "the prefix and d are the UI's, not the program's");
    }

    #[test]
    fn prefix_then_percent_asks_for_a_split() {
        const SESSION: u32 = 5;
        const PANE: u32 = 105;
        const CLIENT: u32 = 205;
        let ui = attached(SESSION, &[PANE], CLIENT);
        ui.client_input(CLIENT, &[CTRL_B, b'%']);
        until(
            |asked| *asked == Asked::Command(CLIENT, "split-window -h".to_string()),
            "asked for the split",
        );
    }

    #[test]
    fn panes_side_by_side_have_a_border_between() {
        const SESSION: u32 = 6;
        const LEFT: u32 = 106;
        const RIGHT: u32 = 107;
        const CLIENT: u32 = 206;
        const VERTICAL: &str = "│";
        attached(SESSION, &[LEFT, RIGHT], CLIENT);
        until(shown(CLIENT, VERTICAL), "drew the border");
    }

    #[test]
    fn a_pane_divided_again_joins_its_border_to_the_one_beside_it() {
        const SESSION: u32 = 13;
        const LEFT: u32 = 115;
        const ABOVE: u32 = 116;
        const BELOW: u32 = 117;
        const CLIENT: u32 = 213;
        /// Where the line between the panes at the right meets the line at their left.
        const JOINED: &str = "├";
        let ui = attached(SESSION, &[LEFT, ABOVE], CLIENT);
        let mut layout = side_by_side(&[LEFT, ABOVE]);
        layout
            .split(ABOVE, BELOW, Split::TopBottom, false, None)
            .expect("room for a pane below");
        let below = layout.rect(BELOW).expect("the new pane is in the layout");
        ui.pane_new(BELOW, below.cols, below.rows);
        ui.window(SESSION, &layout.cells(), LEFT);
        until_on_screen(CLIENT, JOINED);
    }

    /// An SGR mouse report (xterm's 1006): `button` as the terminal codes
    /// it, at a 0-based cell, pressed or moved (`M`) or released (`m`).
    fn mouse(button: u8, column: u16, row: u16, end: char) -> Vec<u8> {
        format!("\x1b[<{button};{};{}{end}", column + 1, row + 1).into_bytes()
    }

    #[test]
    fn dragging_the_border_moves_it_with_the_mouse() {
        const SESSION: u32 = 8;
        const LEFT: u32 = 109;
        const RIGHT: u32 = 110;
        const CLIENT: u32 = 208;
        const LEFT_BUTTON: u8 = 0;
        /// xterm adds 32 to the button of a motion report.
        const LEFT_DRAGGED: u8 = LEFT_BUTTON + 32;
        const ANY_ROW: u16 = 4;
        const DRAG: u16 = 3;
        /// The window's cell comes first, then the cells it is divided into.
        const LEFT_CELL: usize = 1;
        let ui = attached(SESSION, &[LEFT, RIGHT], CLIENT);
        let border = side_by_side(&[LEFT, RIGHT])
            .rect(LEFT)
            .map(|left| left.cols) // the column after the left pane
            .expect("the left pane is in the layout");
        ui.client_input(CLIENT, &mouse(LEFT_BUTTON, border, ANY_ROW, 'M'));
        ui.client_input(CLIENT, &mouse(LEFT_DRAGGED, border + DRAG, ANY_ROW, 'M'));
        ui.client_input(CLIENT, &mouse(LEFT_BUTTON, border + DRAG, ANY_ROW, 'm'));
        let dragged = format!("resize-cell {LEFT_CELL} {}", border + DRAG);
        until(
            |asked| *asked == Asked::Command(CLIENT, dragged.clone()),
            "asked to drag the border",
        );
    }

    #[test]
    fn the_wheel_scrolls_back_through_the_pane_s_history() {
        const SESSION: u32 = 10;
        const PANE: u32 = 112;
        const CLIENT: u32 = 210;
        const WHEEL_UP: u8 = 64;
        /// tmux scrolls five rows a notch.
        const WHEEL_ROWS: usize = 5;
        const HISTORY_ROWS: usize = 12;
        const INSIDE_THE_PANE: (u16, u16) = (10, 5);
        let ui = attached(SESSION, &[PANE], CLIENT);
        let pane_rows = usize::from(ROWS - STATUS_ROWS);
        let lines: Vec<String> = (0..pane_rows + HISTORY_ROWS)
            .map(|n| format!("line {n:02}"))
            .collect();
        ui.pane_output(PANE, lines.join("\r\n").as_bytes());
        until_on_screen(CLIENT, &lines[lines.len() - 1]);
        let (column, row) = INSIDE_THE_PANE;
        ui.client_input(CLIENT, &mouse(WHEEL_UP, column, row, 'M'));
        // tmux's copy-mode position, and a row that had scrolled off.
        until_on_screen(CLIENT, &format!("[{WHEEL_ROWS}/{HISTORY_ROWS}]"));
        until_on_screen(CLIENT, &lines[HISTORY_ROWS - WHEEL_ROWS]);
    }

    #[test]
    fn a_left_drag_selects_the_pane_s_text_and_copies_it() {
        const SESSION: u32 = 11;
        const PANE: u32 = 113;
        const CLIENT: u32 = 211;
        const LEFT_BUTTON: u8 = 0;
        /// xterm adds 32 to the button of a motion report.
        const LEFT_DRAGGED: u8 = LEFT_BUTTON + 32;
        const ROW: &str = "0123456789ABCDEFGHIJ";
        /// `(row, column)`: the pane fills the window from its first cell.
        const PRESSED: (u16, u16) = (0, 10);
        const LET_GO: (u16, u16) = (0, 15);
        /// What the drag takes of `ROW`, as OSC 52 carries it: base64 of "ABCDEF".
        const SELECTED_TEXT_ENCODED: &str = "QUJDREVG";
        let ui = attached(SESSION, &[PANE], CLIENT);
        ui.pane_output(PANE, ROW.as_bytes());
        until_on_screen(CLIENT, ROW);
        ui.client_input(CLIENT, &mouse(LEFT_BUTTON, PRESSED.1, PRESSED.0, 'M'));
        ui.client_input(CLIENT, &mouse(LEFT_DRAGGED, LET_GO.1, LET_GO.0, 'M'));
        ui.client_input(CLIENT, &mouse(LEFT_BUTTON, LET_GO.1, LET_GO.0, 'm'));
        until(
            shown(CLIENT, &format!("\x1b]52;c;{SELECTED_TEXT_ENCODED}")),
            "copied the selection to the clipboard",
        );
    }

    #[test]
    fn the_right_button_s_menu_pastes_the_clipboard_the_client_answers_with() {
        const SESSION: u32 = 12;
        const PANE: u32 = 114;
        const CLIENT: u32 = 212;
        const RIGHT_BUTTON: u8 = 2;
        const INSIDE_THE_PANE: (u16, u16) = (10, 5);
        const COPIED: &str = "foo";
        /// `COPIED` as OSC 52 carries it: base64.
        const COPIED_ENCODED: &str = "Zm9v";
        let ui = attached(SESSION, &[PANE], CLIENT);
        let (column, row) = INSIDE_THE_PANE;
        ui.client_input(CLIENT, &mouse(RIGHT_BUTTON, column, row, 'M'));
        ui.client_input(CLIENT, &mouse(RIGHT_BUTTON, column, row, 'm'));
        /// What ShojiTty writes to ask the terminal what its clipboard holds (OSC 52).
        const CLIPBOARD_REQUEST: &str = "\x1b]52;c;?\x07";
        let request = CLIPBOARD_REQUEST.to_string();
        until(shown(CLIENT, &request), "asked for the clipboard");
        ui.client_input(CLIENT, format!("\x1b]52;c;{COPIED_ENCODED}\x07").as_bytes());
        /// tmux's pane menu opens with Paste first, its P marked: the rest is drawn after it.
        const PASTE_SHOWN: &str = "aste";
        until(shown(CLIENT, PASTE_SHOWN), "the pane menu with Paste");
        const PASTE_KEY: &[u8] = b"p";
        ui.client_input(CLIENT, PASTE_KEY);
        until(
            |asked| matches!(asked, Asked::ToPane(p, bytes) if *p == PANE && bytes == COPIED.as_bytes()),
            "pasted the clipboard",
        );
    }

    #[test]
    fn prefix_then_ctrl_or_alt_arrow_resizes_the_pane() {
        const SESSION: u32 = 9;
        const PANE: u32 = 111;
        const CLIENT: u32 = 209;
        const CTRL_RIGHT: &[u8] = b"\x1b[1;5C";
        const ALT_UP: &[u8] = b"\x1b[1;3A";
        let ui = attached(SESSION, &[PANE], CLIENT);
        ui.client_input(CLIENT, &[&[CTRL_B], CTRL_RIGHT].concat());
        until(
            |asked| *asked == Asked::Command(CLIENT, "resize-pane -R".to_string()),
            "asked to resize by one",
        );
        ui.client_input(CLIENT, &[&[CTRL_B], ALT_UP].concat());
        until(
            |asked| *asked == Asked::Command(CLIENT, "resize-pane -U 5".to_string()),
            "asked to resize by five",
        );
    }

    #[test]
    fn the_active_pane_s_title_is_on_the_status_line() {
        const SESSION: u32 = 7;
        const PANE: u32 = 108;
        const CLIENT: u32 = 207;
        let ui = attached(SESSION, &[PANE], CLIENT);
        ui.pane_output(PANE, TITLE_SET.as_bytes());
        until_on_screen(CLIENT, &format!("\"{TITLE}\""));
        until(
            |asked| *asked == Asked::Titled(PANE, TITLE.to_string()),
            "told the server the title",
        );
    }
}
