//! The attach client's terminal: ShojiTty's `ConsoleRelay`, in
//! `wmux-panes.dll` (`panes/ClientExports.cs`), reads and writes the console
//! the client runs in: its modes, its keys and mouse (VT input, read the way
//! that delivers them whole), its size, the alternate screen, the clipboard
//! answers. The client only carries bytes between it and the session
//! ([`Peer`]).

use anyhow::{bail, Result};
use std::ffi::c_void;

use crate::platform::library::PANES;
use crate::server_ui::{library, Export};

/// What the relay does for the terminal besides relaying (`ClientExports`
/// in `panes/ClientExports.cs`, flag for flag).
pub mod options {
    /// Nothing besides relaying.
    pub const NONE: i32 = 0;
    /// Shown on the alternate screen, left at the end, as tmux does.
    pub const ALTERNATE_SCREEN: i32 = 1;
    /// A request for the clipboard's text answered from this desktop's
    /// clipboard: Windows Terminal answers no one.
    pub const ANSWERS_CLIPBOARD: i32 = 2;
    /// Mouse reports off, the cursor shown and colours reset at the end.
    pub const GIVES_BACK_MODES: i32 = 4;
    /// No line break of the console's own at the right margin.
    pub const WRAPS_WHERE_TOLD: i32 = 8;
    /// An attached session's terminal: all of the above.
    pub const ATTACHED: i32 =
        ALTERNATE_SCREEN | ANSWERS_CLIPBOARD | GIVES_BACK_MODES | WRAPS_WHERE_TOLD;
}

/// The relay's other side. `read` is called on the thread that called
/// [`relay`]; `typed` and `resized` on the relay's own threads, at the same
/// time.
pub trait Peer: Sync {
    /// Waits for what the terminal is to show next and puts it in `into`:
    /// its length, or 0 when there will be no more, which ends the relay.
    fn read(&self, into: &mut [u8]) -> usize;
    /// Bytes typed at the terminal (VT input), or the relay's answers for it.
    fn typed(&self, bytes: &[u8]);
    /// The terminal's size: once at the start, then each time it changes.
    fn resized(&self, cols: u16, rows: u16);
}

/// What the library is given to reach the peer (`RelayCallbacks` in
/// `panes/ClientExports.cs`, field for field).
#[repr(C)]
struct RelayCallbacks {
    context: *const c_void,
    read: extern "C" fn(*const c_void, *mut u8, i32) -> i32,
    typed: extern "C" fn(*const c_void, *const u8, i32),
    resized: extern "C" fn(*const c_void, i32, i32),
}

type Relay = unsafe extern "C" fn(*const RelayCallbacks, i32) -> i32;

/// Relays between the console this process is on and `peer` until the peer
/// has no more to show, then puts the console back as it was.
pub fn relay(peer: &dyn Peer, options: i32) -> Result<()> {
    let module = library().map_err(anyhow::Error::msg)?;
    let export = module
        .export("wmux_client_relay")
        .map_err(anyhow::Error::msg)?;
    // SAFETY: the export has this signature (panes/ClientExports.cs).
    let run = unsafe { std::mem::transmute::<Export, Relay>(export) };
    let peer: &dyn Peer = peer;
    let callbacks = RelayCallbacks {
        context: std::ptr::from_ref(&peer).cast(),
        read,
        typed,
        resized,
    };
    // SAFETY: the callbacks and the peer they point to outlive the call,
    // which returns only once the relay has ended.
    match unsafe { run(&callbacks, options) } {
        0 => Ok(()),
        _ => bail!("the terminal could not be relayed by {PANES}"),
    }
}

/// The peer behind a callback's context.
fn peer<'a>(context: *const c_void) -> &'a dyn Peer {
    // SAFETY: `relay` passes a pointer to a `&dyn Peer` that lives until
    // the relay ends, and the library calls back only while it runs.
    unsafe { *context.cast::<&dyn Peer>() }
}

extern "C" fn read(context: *const c_void, into: *mut u8, capacity: i32) -> i32 {
    let capacity = usize::try_from(capacity).unwrap_or(0);
    if into.is_null() || capacity == 0 {
        return 0;
    }
    // SAFETY: the library passes a buffer of `capacity` bytes, live for the call.
    let into = unsafe { std::slice::from_raw_parts_mut(into, capacity) };
    i32::try_from(peer(context).read(into)).unwrap_or(0)
}

extern "C" fn typed(context: *const c_void, start: *const u8, length: i32) {
    let length = usize::try_from(length).unwrap_or(0);
    if start.is_null() || length == 0 {
        return;
    }
    // SAFETY: the library passes a buffer of `length` bytes, live for the call.
    peer(context).typed(unsafe { std::slice::from_raw_parts(start, length) });
}

extern "C" fn resized(context: *const c_void, cols: i32, rows: i32) {
    let cell = |n: i32| u16::try_from(n.max(1)).unwrap_or(u16::MAX);
    peer(context).resized(cell(cols), cell(rows));
}
