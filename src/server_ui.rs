//! The server's UI: one ShojiTty application in `wmux-panes.dll`
//! (`panes/ServerUi.cs`), on a thread of its own, that decides what every
//! attached client's terminal shows and what its keys do (#57).
//!
//! The server tells it what pane programs write and what clients type; it
//! answers through [`Server`], called on its own thread.

use std::sync::OnceLock;

use crate::viewport::{Export, Module};

/// What the UI asks of the server. Called on the UI's thread; an
/// implementation must not call back into [`Ui`] and wait for it.
pub trait Server: Send + Sync + 'static {
    /// Bytes for a client's terminal.
    fn to_client(&self, client: u32, bytes: &[u8]);
    /// The client is to be detached.
    fn detach_client(&self, client: u32);
    /// Bytes for a pane's program, as if typed.
    fn to_pane(&self, pane: u32, bytes: &[u8]);
    /// A pane's console is to take a size.
    fn resize_pane(&self, pane: u32, cols: u16, rows: u16);
    /// A pane's screen, as the escape sequences that reproduce it.
    fn pane_screen(&self, pane: u32) -> Vec<u8>;
}

/// What the library is given to reach the server (`UiCallbacks` in
/// `panes/ServerUi.cs`, field for field).
#[repr(C)]
struct Callbacks {
    to_client: extern "C" fn(u32, *const u8, i32),
    detach_client: extern "C" fn(u32),
    to_pane: extern "C" fn(u32, *const u8, i32),
    resize_pane: extern "C" fn(u32, i32, i32),
    pane_screen: extern "C" fn(u32, *mut u8, i32) -> i32,
}

type Start = unsafe extern "C" fn(*const Callbacks) -> i32;
type PaneNew = unsafe extern "C" fn(u32, i32, i32) -> i32;
type Bytes = unsafe extern "C" fn(u32, *const u8, i32) -> i32;
type One = unsafe extern "C" fn(u32) -> i32;
type ClientAttach = unsafe extern "C" fn(u32, u32, i32, i32) -> i32;
type Size = unsafe extern "C" fn(u32, i32, i32) -> i32;

/// The started UI: the library's exports (`panes/UiExports.cs`).
pub struct Ui {
    pane_new: PaneNew,
    pane_output: Bytes,
    pane_end: One,
    client_attach: ClientAttach,
    client_input: Bytes,
    client_resize: Size,
    client_leave: One,
}

static SERVER: OnceLock<Box<dyn Server>> = OnceLock::new();
static UI: OnceLock<Result<Ui, String>> = OnceLock::new();

/// Starts the UI once per process with `server` to answer it; later calls
/// return the same UI and drop their `server`.
pub fn start(server: impl Server) -> Result<&'static Ui, &'static str> {
    UI.get_or_init(|| {
        let _ = SERVER.set(Box::new(server));
        Ui::start()
    })
    .as_ref()
    .map_err(String::as_str)
}

impl Ui {
    fn start() -> Result<Ui, String> {
        let module = Module::loaded()?;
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
                },
            )
        };
        let callbacks = Callbacks {
            to_client,
            detach_client,
            to_pane,
            resize_pane,
            pane_screen,
        };
        // SAFETY: the library copies the callbacks before returning.
        match unsafe { start(&callbacks) } {
            0 => Ok(ui),
            _ => Err("the UI in wmux-panes.dll did not start".to_string()),
        }
    }

    /// A pane's program started, `cols` by `rows`.
    pub fn pane_new(&self, pane: u32, cols: u16, rows: u16) {
        // SAFETY: integers only.
        unsafe { (self.pane_new)(pane, i32::from(cols), i32::from(rows)) };
    }

    /// A pane's program wrote `bytes`.
    pub fn pane_output(&self, pane: u32, bytes: &[u8]) {
        // SAFETY: a buffer of the length given, copied before the call returns.
        unsafe { (self.pane_output)(pane, bytes.as_ptr(), len(bytes)) };
    }

    /// A pane is gone.
    pub fn pane_end(&self, pane: u32) {
        // SAFETY: an integer only.
        unsafe { (self.pane_end)(pane) };
    }

    /// A client attached with a terminal of `cols` by `rows`, to be shown `pane`.
    pub fn client_attach(&self, client: u32, pane: u32, cols: u16, rows: u16) {
        // SAFETY: integers only.
        unsafe { (self.client_attach)(client, pane, i32::from(cols), i32::from(rows)) };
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

/// # Safety (for each callback)
/// The library passes a buffer of the length it gives, live for the call.
fn bytes<'a>(start: *const u8, length: i32) -> &'a [u8] {
    match usize::try_from(length) {
        Ok(length) if !start.is_null() && length > 0 => {
            // SAFETY: see above.
            unsafe { std::slice::from_raw_parts(start, length) }
        }
        _ => &[],
    }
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
    let size = |n: i32| u16::try_from(n.max(1)).unwrap_or(u16::MAX);
    server().resize_pane(pane, size(cols), size(rows));
}

/// Copies as much of the screen as fits and returns its whole length; the
/// library asks again with room for it when it did not fit.
extern "C" fn pane_screen(pane: u32, destination: *mut u8, capacity: i32) -> i32 {
    let screen = server().pane_screen(pane);
    let fits = screen.len().min(usize::try_from(capacity).unwrap_or(0));
    if fits > 0 && !destination.is_null() {
        // SAFETY: the library's buffer holds `capacity` bytes.
        unsafe { std::ptr::copy_nonoverlapping(screen.as_ptr(), destination, fits) };
    }
    len(&screen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// What the UI asked of the test server, in order.
    #[derive(Debug, Clone, PartialEq)]
    enum Asked {
        ToClient(u32, Vec<u8>),
        Detach(u32),
        ToPane(u32, Vec<u8>),
        Resize(u32, u16, u16),
    }

    static ASKED: Mutex<Vec<Asked>> = Mutex::new(Vec::new());

    struct Recorder;

    impl Server for Recorder {
        fn to_client(&self, client: u32, bytes: &[u8]) {
            ASKED
                .lock()
                .unwrap()
                .push(Asked::ToClient(client, bytes.to_vec()));
        }
        fn detach_client(&self, client: u32) {
            ASKED.lock().unwrap().push(Asked::Detach(client));
        }
        fn to_pane(&self, pane: u32, bytes: &[u8]) {
            ASKED
                .lock()
                .unwrap()
                .push(Asked::ToPane(pane, bytes.to_vec()));
        }
        fn resize_pane(&self, pane: u32, cols: u16, rows: u16) {
            ASKED.lock().unwrap().push(Asked::Resize(pane, cols, rows));
        }
        fn pane_screen(&self, _pane: u32) -> Vec<u8> {
            REMEMBERED.as_bytes().to_vec()
        }
    }

    /// What the server remembers of every pane's screen.
    const REMEMBERED: &str = "\x1b[H\x1b[Jremembered";
    const COLS: u16 = 80;
    const ROWS: u16 = 24;
    /// Long enough for the UI thread on a loaded CI machine.
    const PATIENCE: Duration = Duration::from_secs(20);

    fn ui() -> &'static Ui {
        start(Recorder).unwrap_or_else(|reason| panic!("{reason}"))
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

    /// Each test its own pane and client, since they share one UI.
    fn attached(pane: u32, client: u32) -> &'static Ui {
        let ui = ui();
        ui.pane_new(pane, COLS, ROWS);
        ui.client_attach(client, pane, COLS, ROWS);
        until(shown(client, "remembered"), "drew the remembered screen");
        ui
    }

    #[test]
    fn a_pane_s_output_reaches_the_client_showing_it() {
        const PANE: u32 = 101;
        const CLIENT: u32 = 201;
        const SAID: &str = "from the program";
        let ui = attached(PANE, CLIENT);
        ui.pane_output(PANE, SAID.as_bytes());
        until(shown(CLIENT, SAID), "showed the output");
    }

    #[test]
    fn a_key_reaches_the_pane() {
        const PANE: u32 = 102;
        const CLIENT: u32 = 202;
        let ui = attached(PANE, CLIENT);
        ui.client_input(CLIENT, b"x");
        until(
            |asked| matches!(asked, Asked::ToPane(p, bytes) if *p == PANE && bytes == b"x"),
            "typed the key",
        );
    }

    #[test]
    fn prefix_then_d_detaches() {
        const PANE: u32 = 103;
        const CLIENT: u32 = 203;
        const CTRL_B: u8 = 0x02;
        let ui = attached(PANE, CLIENT);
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
    fn the_program_takes_the_client_s_size() {
        const PANE: u32 = 104;
        const CLIENT: u32 = 204;
        const WIDER: u16 = 120;
        const TALLER: u16 = 40;
        let ui = attached(PANE, CLIENT);
        ui.client_resize(CLIENT, WIDER, TALLER);
        until(
            |asked| *asked == Asked::Resize(PANE, WIDER, TALLER),
            "resized the pane",
        );
    }
}
