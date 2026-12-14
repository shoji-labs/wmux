//! A pane as the attached terminal is shown it: ShojiTty's viewport proxy,
//! which rewrites what the pane's program writes so that it lands inside the
//! pane's rectangle and nowhere else.
//!
//! The proxy is .NET code compiled ahead of time into `wmux-panes.dll`
//! (`panes/`), which lives beside `wmux.exe` and is loaded the first time a
//! pane is made. Without it wmux still runs, one pane to a window.

use std::ffi::c_void;
use std::sync::OnceLock;

use crate::layout::Rect;

const LIBRARY: &str = "wmux-panes.dll";

/// How much of a pane's output the attached terminal gets. The values are
/// the library's (`panes/HostedPane.cs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Showing {
    /// Nothing: the pane is followed, not drawn.
    Hidden = 0,
    /// Its output, with the cursor left hidden for the active pane to place.
    Shown = 1,
    /// Its output and its cursor: the active pane.
    Focused = 2,
}

/// What a pane's output became.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Drawn {
    /// For the attached terminal. Empty when the pane is hidden.
    pub terminal: Vec<u8>,
    /// For the program: the answers to what it asked the terminal.
    pub replies: Vec<u8>,
}

type Handle = *mut c_void;

type New = unsafe extern "C" fn(i32, i32, i32, i32) -> Handle;
type Free = unsafe extern "C" fn(Handle);
type Place = unsafe extern "C" fn(Handle, i32, i32, i32, i32) -> i32;
type Output = unsafe extern "C" fn(Handle, *const u8, i32, i32) -> i32;
type Redraw = unsafe extern "C" fn(Handle, *const u8, i32) -> i32;
type Cursor = unsafe extern "C" fn(Handle) -> i32;
type Pending = unsafe extern "C" fn(Handle, i32) -> i32;
type Take = unsafe extern "C" fn(Handle, i32, *mut u8, i32) -> i32;
/// An export before it is known for what it is.
pub(crate) type Export = unsafe extern "system" fn() -> isize;

/// The library's exports (`panes/PaneExports.cs`).
struct Library {
    new: New,
    free: Free,
    place: Place,
    output: Output,
    redraw: Redraw,
    cursor: Cursor,
    pending: Pending,
    take: Take,
}

/// The library, or why there is none.
fn library() -> &'static Result<Library, String> {
    static LOADED: OnceLock<Result<Library, String>> = OnceLock::new();
    LOADED.get_or_init(|| {
        let loaded = Library::load();
        if let Err(reason) = &loaded {
            crate::server::log(reason);
        }
        loaded
    })
}

/// Why panes cannot be drawn, when they cannot.
pub fn unavailable() -> Option<&'static str> {
    library().as_ref().err().map(String::as_str)
}

/// `wmux-panes.dll`, loaded for the life of the process.
pub(crate) struct Module {
    handle: windows_sys::Win32::Foundation::HMODULE,
    path: std::path::PathBuf,
}

// SAFETY: a module handle is a process-wide value, usable from any thread.
unsafe impl Send for Module {}
unsafe impl Sync for Module {}

impl Module {
    /// The library, loaded once, or why it could not be.
    pub(crate) fn loaded() -> Result<&'static Module, &'static str> {
        static LOADED: OnceLock<Result<Module, String>> = OnceLock::new();
        LOADED
            .get_or_init(Module::load)
            .as_ref()
            .map_err(String::as_str)
    }

    fn load() -> Result<Module, String> {
        let path = Library::path()?;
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

    /// An export, to be transmuted to its signature by the caller.
    pub(crate) fn export(&self, name: &str) -> Result<Export, String> {
        let symbol = format!("{name}\0");
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe {
            windows_sys::Win32::System::LibraryLoader::GetProcAddress(self.handle, symbol.as_ptr())
        }
        .ok_or_else(|| format!("{} has no export {name}", self.path.display()))
    }
}

impl Library {
    fn load() -> Result<Library, String> {
        let module = Module::loaded()?;
        let export = |name: &'static str| module.export(name);
        // SAFETY: each export has the signature its field declares
        // (panes/PaneExports.cs).
        unsafe {
            Ok(Library {
                new: std::mem::transmute::<Export, New>(export("wmux_pane_new")?),
                free: std::mem::transmute::<Export, Free>(export("wmux_pane_free")?),
                place: std::mem::transmute::<Export, Place>(export("wmux_pane_move")?),
                output: std::mem::transmute::<Export, Output>(export("wmux_pane_output")?),
                redraw: std::mem::transmute::<Export, Redraw>(export("wmux_pane_redraw")?),
                cursor: std::mem::transmute::<Export, Cursor>(export("wmux_pane_cursor")?),
                pending: std::mem::transmute::<Export, Pending>(export("wmux_pane_pending")?),
                take: std::mem::transmute::<Export, Take>(export("wmux_pane_take")?),
            })
        }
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
}

/// One pane's viewport on the attached terminal.
pub struct Viewport {
    handle: Handle,
    library: &'static Library,
}

// SAFETY: the handle is a GCHandle to an object nothing else refers to; it
// is used by one thread at a time, as `&mut self` guarantees.
unsafe impl Send for Viewport {}

impl Viewport {
    /// A viewport at `rect`, or `None` when the library is not there.
    pub fn new(rect: Rect) -> Option<Viewport> {
        let library = library().as_ref().ok()?;
        let (top, left, rows, cols) = numbers(rect);
        // SAFETY: the export takes four integers and returns a handle or null.
        let handle = unsafe { (library.new)(top, left, rows, cols) };
        (!handle.is_null()).then_some(Viewport { handle, library })
    }

    /// Moves the viewport: the pane was resized or its window laid out anew.
    pub fn place(&mut self, rect: Rect) {
        let (top, left, rows, cols) = numbers(rect);
        // SAFETY: a live handle.
        unsafe { (self.library.place)(self.handle, top, left, rows, cols) };
    }

    /// Follows what the program wrote, and draws it when the pane is shown.
    pub fn output(&mut self, bytes: &[u8], showing: Showing) -> Drawn {
        // SAFETY: a live handle and a buffer of the length given.
        unsafe {
            (self.library.output)(
                self.handle,
                bytes.as_ptr(),
                bytes.len() as i32,
                showing as i32,
            )
        };
        Drawn {
            terminal: self.take(false),
            replies: self.take(true),
        }
    }

    /// Draws a remembered screen, given as the escape sequences that
    /// reproduce it, without touching what is known of the program's state.
    pub fn redraw(&mut self, screen: &[u8]) -> Vec<u8> {
        // SAFETY: a live handle and a buffer of the length given.
        unsafe { (self.library.redraw)(self.handle, screen.as_ptr(), screen.len() as i32) };
        self.take(false)
    }

    /// The escape sequences that leave the terminal's cursor and input modes
    /// as the pane's program has them.
    pub fn cursor(&mut self) -> Vec<u8> {
        // SAFETY: a live handle.
        unsafe { (self.library.cursor)(self.handle) };
        self.take(false)
    }

    /// What the last call left for the terminal, or for the program.
    fn take(&mut self, replies: bool) -> Vec<u8> {
        let which = i32::from(replies);
        // SAFETY: a live handle.
        let length = unsafe { (self.library.pending)(self.handle, which) }.max(0) as usize;
        let mut bytes = vec![0u8; length];
        // SAFETY: the buffer holds `length` bytes, which is the most written.
        let taken =
            unsafe { (self.library.take)(self.handle, which, bytes.as_mut_ptr(), length as i32) };
        bytes.truncate(taken.max(0) as usize);
        bytes
    }
}

impl Drop for Viewport {
    fn drop(&mut self) {
        // SAFETY: the handle is live and not used again.
        unsafe { (self.library.free)(self.handle) };
    }
}

/// `(top, left, rows, cols)`, the order the library takes.
fn numbers(rect: Rect) -> (i32, i32, i32, i32) {
    (
        i32::from(rect.top),
        i32::from(rect.left),
        i32::from(rect.rows.max(1)),
        i32::from(rect.cols.max(1)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the pane is and what its program writes: text at its own top
    /// left corner.
    const PANE: Rect = Rect {
        left: 41,
        top: 13,
        cols: 39,
        rows: 11,
    };
    const SAID: &str = "inside";

    fn viewport() -> Viewport {
        Viewport::new(PANE).unwrap_or_else(|| panic!("{}", unavailable().unwrap_or("no pane")))
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    #[test]
    fn a_shown_pane_draws_inside_its_rectangle() {
        let home_then_text = format!("\x1b[H{SAID}");
        let drawn = viewport().output(home_then_text.as_bytes(), Showing::Focused);
        let terminal = text(&drawn.terminal);
        let top_left = format!("\x1b[{};{}H", PANE.top + 1, PANE.left + 1);
        assert!(terminal.contains(&top_left), "{terminal:?}");
        assert!(terminal.contains(SAID), "{terminal:?}");
    }

    #[test]
    fn a_hidden_pane_is_followed_but_not_drawn() {
        let mut pane = viewport();
        let hidden = pane.output(format!("\x1b[H{SAID}").as_bytes(), Showing::Hidden);
        assert!(hidden.terminal.is_empty());

        let after_text = format!(
            "\x1b[{};{}H",
            PANE.top + 1,
            usize::from(PANE.left) + 1 + SAID.len()
        );
        let cursor = text(&pane.cursor());
        assert!(cursor.contains(&after_text), "{cursor:?}");
    }

    #[test]
    fn a_question_to_the_terminal_is_answered_for_the_pane() {
        const WHERE_IS_THE_CURSOR: &[u8] = b"\x1b[3;5H\x1b[6n";
        let drawn = viewport().output(WHERE_IS_THE_CURSOR, Showing::Hidden);
        assert_eq!(text(&drawn.replies), "\x1b[3;5R");
    }

    #[test]
    fn a_remembered_screen_is_redrawn_in_place() {
        let mut pane = viewport();
        let redrawn = text(&pane.redraw(format!("\x1b[H\x1b[J{SAID}").as_bytes()));
        assert!(redrawn.contains(SAID), "{redrawn:?}");
        assert!(
            !redrawn.contains("\x1b[2J"),
            "only the pane is erased: {redrawn:?}"
        );
    }
}
