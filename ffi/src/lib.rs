//! wmuxcore: wmux's commands behind a C ABI, for a program that loads a
//! library instead of starting wmux (docs/in-process.md).
//!
//! Narrow on purpose: a command is its words, and what it prints comes back
//! through three callbacks, so a new command changes the spec, never the ABI.
//! `include/wmuxcore.h` declares the same types for C.
//!
//! Every export runs under `catch_unwind`: a panic in wmux must not take
//! the host down. It is reported as [`PANICKED`] with its message.

use std::ffi::{c_char, c_void, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::OnceLock;

use wmux::client::{Attachment, Outcome, Shown};
use wmux::commands::CommandError;
use wmux::exec::{self, Cancel, Context, Output};
use wmux::format::{self, Variables};
use wmux::target;

/// The version of this ABI, raised when a type or an export changes.
pub const ABI_VERSION: u32 = 1;

/// [`wmux_execute`]'s results.
pub const DONE: i32 = 0;
pub const FAILED: i32 = 1;
pub const UNSUPPORTED: i32 = 2;
pub const CANCELLED: i32 = 3;
pub const PANICKED: i32 = 4;

/// UTF-8 text and its length in bytes; not terminated. `ptr` may be null
/// when `len` is 0.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WmuxString {
    pub ptr: *const u8,
    pub len: usize,
}

impl WmuxString {
    /// Borrows `text`: valid for as long as it is.
    pub fn of(text: &str) -> WmuxString {
        WmuxString {
            ptr: text.as_ptr(),
            len: text.len(),
        }
    }

    /// # Safety
    /// `ptr` points at `len` readable bytes, unless `len` is 0.
    unsafe fn text<'a>(self) -> Result<&'a str, String> {
        if self.len == 0 {
            return Ok("");
        }
        if self.ptr.is_null() {
            return Err(format!("a string of {} bytes has no address", self.len));
        }
        std::str::from_utf8(std::slice::from_raw_parts(self.ptr, self.len))
            .map_err(|why| format!("a string is not UTF-8: {why}"))
    }

    /// # Safety
    /// As [`WmuxString::text`].
    unsafe fn optional(self) -> Result<Option<String>, String> {
        Ok(Some(self.text()?)
            .filter(|text| !text.is_empty())
            .map(str::to_owned))
    }
}

/// Who runs a command, as [`exec::Context`]. An empty string is not given.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WmuxContext {
    /// The server (`-L`); empty: the build's default.
    pub socket: WmuxString,
    /// The session a command with no target acts on.
    pub session: WmuxString,
    /// The pane the command runs in; negative: none.
    pub pane: i64,
    /// Where new programs start; empty: this process's current directory.
    pub directory: WmuxString,
    /// The wmux executable, which starts the server; empty: `wmux`, found
    /// on the PATH.
    pub program: WmuxString,
}

impl WmuxContext {
    /// # Safety
    /// Its strings are as [`WmuxString::text`] needs.
    unsafe fn context(&self, cancel: Cancel) -> Result<Context, String> {
        let pane = match self.pane {
            pane if pane < 0 => None,
            pane => Some(u32::try_from(pane).map_err(|_| format!("not a pane: {pane}"))?),
        };
        let directory = match self.directory.optional()? {
            Some(directory) => PathBuf::from(directory),
            None => {
                std::env::current_dir().map_err(|why| format!("no current directory: {why}"))?
            }
        };
        let program = self
            .program
            .optional()?
            .unwrap_or_else(|| "wmux".to_owned());
        Ok(Context {
            socket: self.socket.optional()?,
            session: self.session.optional()?,
            pane,
            directory,
            program: PathBuf::from(program),
            cancel,
        })
    }
}

/// What a command prints, passed to the host. `state` is the host's own,
/// given to [`wmux_execute`]; a null callback drops what it would receive.
/// The strings are valid only during the call.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmuxSink {
    /// Text as it is: a buffer, a captured pane, a usage line.
    pub text: Option<unsafe extern "C" fn(state: *mut c_void, text: WmuxString)>,
    /// One listed session, window, pane or buffer: the line its format
    /// makes, and the variables the format was expanded with, as `count`
    /// names and values.
    pub row: Option<
        unsafe extern "C" fn(
            state: *mut c_void,
            line: WmuxString,
            names: *const WmuxString,
            values: *const WmuxString,
            count: usize,
        ),
    >,
    /// Why the command did not finish, once, before it returns.
    pub error: Option<unsafe extern "C" fn(state: *mut c_void, message: WmuxString)>,
}

/// The host's sink as an [`Output`].
struct Sink {
    sink: WmuxSink,
    state: *mut c_void,
}

impl Output for Sink {
    fn text(&mut self, text: &str) {
        if let Some(text_received) = self.sink.text {
            // SAFETY: the host's callback, with the state it gave.
            unsafe { text_received(self.state, WmuxString::of(text)) };
        }
    }

    fn row(&mut self, format: &str, variables: &Variables) {
        let Some(row_received) = self.sink.row else {
            return;
        };
        let line = format::expand(format, variables);
        let names: Vec<WmuxString> = variables.keys().map(|name| WmuxString::of(name)).collect();
        let values: Vec<WmuxString> = variables
            .values()
            .map(|value| WmuxString::of(value))
            .collect();
        // SAFETY: the host's callback; the arrays outlive the call.
        unsafe {
            row_received(
                self.state,
                WmuxString::of(&line),
                names.as_ptr(),
                values.as_ptr(),
                names.len(),
            )
        };
    }
}

impl Sink {
    fn error(&self, message: &str) {
        if let Some(error_received) = self.sink.error {
            // SAFETY: the host's callback, with the state it gave.
            unsafe { error_received(self.state, WmuxString::of(message)) };
        }
    }
}

/// One command's run: what cancels it.
#[derive(Debug, Default)]
pub struct WmuxCall {
    cancel: Cancel,
}

/// [`ABI_VERSION`]: a host checks it before calling anything else.
#[no_mangle]
pub extern "C" fn wmux_abi_version() -> u32 {
    ABI_VERSION
}

/// wmux's version, as `wmux -V` reports it: NUL-terminated, never freed.
#[no_mangle]
pub extern "C" fn wmux_version() -> *const c_char {
    static VERSION: OnceLock<CString> = OnceLock::new();
    VERSION
        .get_or_init(|| CString::new(wmux::VERSION).expect("a version has no NUL"))
        .as_ptr()
}

/// The protocol this library speaks to a wmux server.
#[no_mangle]
pub extern "C" fn wmux_protocol_version() -> u32 {
    wmux::protocol::PROTOCOL
}

/// A call to run one command with, freed by [`wmux_call_free`].
#[no_mangle]
pub extern "C" fn wmux_call_new() -> *mut WmuxCall {
    Box::into_raw(Box::default())
}

/// Stops the command running with `call`, from any thread; a command not
/// started yet stops at once. A call stays cancelled.
///
/// # Safety
/// `call` is null or from [`wmux_call_new`], not freed.
#[no_mangle]
pub unsafe extern "C" fn wmux_call_cancel(call: *const WmuxCall) {
    if let Some(call) = call.as_ref() {
        let _ = catch_unwind(AssertUnwindSafe(|| call.cancel.cancel()));
    }
}

/// # Safety
/// `call` is null or from [`wmux_call_new`], freed once, and no command
/// is running with it.
#[no_mangle]
pub unsafe extern "C" fn wmux_call_free(call: *mut WmuxCall) {
    if !call.is_null() {
        drop(Box::from_raw(call));
    }
}

/// Runs the tmux command `words` (`["list-sessions", "-F", "#S"]`) and
/// returns [`DONE`], [`FAILED`], [`UNSUPPORTED`], [`CANCELLED`] or
/// [`PANICKED`]; what it prints goes to `sink`, which may be null.
///
/// # Safety
/// `call` and `context` are valid; `words` points at `count` strings;
/// every string is as [`WmuxString`] says; `sink`'s callbacks take `state`.
#[no_mangle]
pub unsafe extern "C" fn wmux_execute(
    call: *const WmuxCall,
    context: *const WmuxContext,
    words: *const WmuxString,
    count: usize,
    sink: *const WmuxSink,
    state: *mut c_void,
) -> i32 {
    let mut output = Sink {
        sink: sink.as_ref().copied().unwrap_or_default(),
        state,
    };
    let run = AssertUnwindSafe(|| -> Result<(), (i32, String)> {
        let failed = |why: String| (FAILED, why);
        let call = call.as_ref().ok_or_else(|| failed("no call".into()))?;
        let context = context
            .as_ref()
            .ok_or_else(|| failed("no context".into()))?;
        let context = context.context(call.cancel.clone()).map_err(failed)?;
        let words = match count {
            0 => Vec::new(),
            _ if words.is_null() => return Err(failed(format!("{count} words with no address"))),
            _ => std::slice::from_raw_parts(words, count)
                .iter()
                .map(|word| word.text().map(str::to_owned))
                .collect::<Result<Vec<String>, String>>()
                .map_err(failed)?,
        };
        exec::execute(&words, &context, &mut output).map_err(|error| {
            let result = match error {
                CommandError::Unsupported(_) => UNSUPPORTED,
                CommandError::Failed(_) => FAILED,
                CommandError::Cancelled => CANCELLED,
            };
            (result, error.to_string())
        })
    });
    let (result, message) = match catch_unwind(run) {
        Ok(Ok(())) => return DONE,
        Ok(Err(failure)) => failure,
        Err(panic) => (PANICKED, panic_message(panic.as_ref())),
    };
    output.error(&message);
    result
}

/// How an attachment ended, as [`WmuxAttachSink`]'s `ended` reports it.
pub const DETACHED: i32 = 0;
/// The session's program exited, with the code given.
pub const EXITED: i32 = 1;
/// It could not attach, or the session refused it, for the reason given.
pub const REFUSED: i32 = 2;

/// What an attached session shows, passed to the host on a thread of the
/// attachment's. `state` is the host's own; a null callback drops what it
/// would receive. The bytes are valid only during the call.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmuxAttachSink {
    /// Terminal output to draw: the whole screen first, then what changes.
    pub output: Option<unsafe extern "C" fn(state: *mut c_void, bytes: *const u8, len: usize)>,
    /// The end, once: [`DETACHED`], [`EXITED`] with `code`, or [`REFUSED`]
    /// with `message`. Nothing is shown after it.
    pub ended:
        Option<unsafe extern "C" fn(state: *mut c_void, how: i32, code: i32, message: WmuxString)>,
}

/// The host's attach sink and state, taken to the attachment's thread.
struct AttachHost {
    sink: WmuxAttachSink,
    state: *mut c_void,
}

// SAFETY: the host's contract (wmuxcore.h): its callbacks take their state
// on the attachment's thread.
unsafe impl Send for AttachHost {}

impl AttachHost {
    fn output(&self, bytes: &[u8]) {
        if let Some(output) = self.sink.output {
            // SAFETY: the host's callback, with the state it gave.
            unsafe { output(self.state, bytes.as_ptr(), bytes.len()) };
        }
    }

    fn ended(&self, how: i32, code: i32, message: &str) {
        if let Some(ended) = self.sink.ended {
            // SAFETY: the host's callback, with the state it gave.
            unsafe { ended(self.state, how, code, WmuxString::of(message)) };
        }
    }

    fn shown(&self, shown: Shown) {
        match shown {
            Shown::Output(bytes) => self.output(bytes),
            Shown::Ended(Ok(Outcome::Detached)) => self.ended(DETACHED, 0, ""),
            Shown::Ended(Ok(Outcome::Exited(code))) => self.ended(EXITED, code, ""),
            Shown::Ended(Err(refused)) => self.ended(REFUSED, 0, &refused),
        }
    }
}

/// A session attached to, freed by [`wmux_attach_detach`].
pub struct WmuxAttach {
    attachment: Attachment,
}

/// Attaches to the session `target` names (empty: the context's session)
/// at `cols` by `rows`, without a terminal: the host draws what `sink`
/// receives and sends the keys with [`wmux_attach_input`]. Null when it
/// cannot, after `ended` has said why with [`REFUSED`].
///
/// # Safety
/// `context` and `target` are as [`wmux_execute`] needs; `sink`, if not
/// null, is valid for the call, and its callbacks take `state` from another
/// thread until [`wmux_attach_detach`] returns.
#[no_mangle]
pub unsafe extern "C" fn wmux_attach_open(
    context: *const WmuxContext,
    target: WmuxString,
    cols: u16,
    rows: u16,
    sink: *const WmuxAttachSink,
    state: *mut c_void,
) -> *mut WmuxAttach {
    let sink = sink.as_ref().copied().unwrap_or_default();
    let open = AssertUnwindSafe(|| -> Result<WmuxAttach, String> {
        let context = context.as_ref().ok_or("no context")?;
        let context = context.context(Cancel::default())?;
        let target = target.optional()?;
        let client = context.client();
        let name = exec::place(&client, target, target::Kind::Session)
            .map_err(|why| why.to_string())?
            .session;
        let host = AttachHost { sink, state };
        let attachment = client
            .attach_without_terminal(&name, cols, rows, move |shown| host.shown(shown))
            .map_err(|why| format!("{why:#}"))?;
        Ok(WmuxAttach { attachment })
    });
    let refused = match catch_unwind(open) {
        Ok(Ok(attach)) => return Box::into_raw(Box::new(attach)),
        Ok(Err(refused)) => refused,
        Err(panic) => panic_message(panic.as_ref()),
    };
    AttachHost { sink, state }.ended(REFUSED, 0, &refused);
    std::ptr::null_mut()
}

/// Sends what the host's terminal sends (VT input: keys, mouse, answers);
/// [`DONE`] or [`FAILED`].
///
/// # Safety
/// `attach` is from [`wmux_attach_open`], not detached; `bytes` points at
/// `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn wmux_attach_input(
    attach: *const WmuxAttach,
    bytes: *const u8,
    len: usize,
) -> i32 {
    let Some(attach) = attach.as_ref() else {
        return FAILED;
    };
    let bytes = match len {
        0 => &[][..],
        _ if bytes.is_null() => return FAILED,
        _ => std::slice::from_raw_parts(bytes, len),
    };
    match catch_unwind(AssertUnwindSafe(|| attach.attachment.input(bytes))) {
        Ok(Ok(())) => DONE,
        _ => FAILED,
    }
}

/// The host's terminal changed size; [`DONE`] or [`FAILED`].
///
/// # Safety
/// `attach` is from [`wmux_attach_open`], not detached.
#[no_mangle]
pub unsafe extern "C" fn wmux_attach_resize(
    attach: *const WmuxAttach,
    cols: u16,
    rows: u16,
) -> i32 {
    let Some(attach) = attach.as_ref() else {
        return FAILED;
    };
    match catch_unwind(AssertUnwindSafe(|| attach.attachment.resize(cols, rows))) {
        Ok(Ok(())) => DONE,
        _ => FAILED,
    }
}

/// Detaches, leaving the session running, and frees `attach`. Returns once
/// no callback will come; so never from one. Also after the session ended.
///
/// # Safety
/// `attach` is null or from [`wmux_attach_open`], detached once.
#[no_mangle]
pub unsafe extern "C" fn wmux_attach_detach(attach: *mut WmuxAttach) {
    if !attach.is_null() {
        let attach = Box::from_raw(attach);
        let _ = catch_unwind(AssertUnwindSafe(|| attach.attachment.detach()));
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    let why = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message");
    format!("wmux panicked: {why}")
}
