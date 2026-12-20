//! The exports called as a host calls them: C types, raw pointers and
//! callbacks with a state of the host's own.

use std::ffi::{c_void, CStr};
use std::time::{Duration, Instant};

use wmuxcore::*;

/// What the callbacks received.
#[derive(Debug, Default)]
struct Received {
    text: String,
    rows: Vec<String>,
    errors: Vec<String>,
}

unsafe fn owned(text: WmuxString) -> String {
    String::from_utf8_lossy(std::slice::from_raw_parts(text.ptr, text.len)).into_owned()
}

unsafe extern "C" fn text_received(state: *mut c_void, text: WmuxString) {
    (*(state as *mut Received)).text.push_str(&owned(text));
}

unsafe extern "C" fn row_received(
    state: *mut c_void,
    line: WmuxString,
    _names: *const WmuxString,
    _values: *const WmuxString,
    _count: usize,
) {
    (*(state as *mut Received)).rows.push(owned(line));
}

unsafe extern "C" fn error_received(state: *mut c_void, message: WmuxString) {
    (*(state as *mut Received)).errors.push(owned(message));
}

const SINK: WmuxSink = WmuxSink {
    text: Some(text_received),
    row: Some(row_received),
    error: Some(error_received),
};

const NONE: WmuxString = WmuxString {
    ptr: std::ptr::null(),
    len: 0,
};

/// No server, session or pane: what a command needs it reports missing.
const NOWHERE: WmuxContext = WmuxContext {
    socket: NONE,
    session: NONE,
    pane: -1,
    directory: NONE,
    program: NONE,
};

/// Runs `words` with `call` and what the callbacks received.
fn execute_with(call: *mut WmuxCall, words: &[&[u8]]) -> (i32, Received) {
    let words: Vec<WmuxString> = words
        .iter()
        .map(|word| WmuxString {
            ptr: word.as_ptr(),
            len: word.len(),
        })
        .collect();
    let mut received = Received::default();
    // SAFETY: every pointer is live for the call.
    let result = unsafe {
        wmux_execute(
            call,
            &NOWHERE,
            words.as_ptr(),
            words.len(),
            &SINK,
            &mut received as *mut Received as *mut c_void,
        )
    };
    (result, received)
}

fn execute(words: &[&str]) -> (i32, Received) {
    let call = wmux_call_new();
    let words: Vec<&[u8]> = words.iter().map(|word| word.as_bytes()).collect();
    let executed = execute_with(call, &words);
    // SAFETY: from wmux_call_new, freed once.
    unsafe { wmux_call_free(call) };
    executed
}

#[test]
fn the_library_names_its_abi_wmuxs_version_and_its_protocol() {
    const ABI: u32 = 1;
    assert_eq!(wmux_abi_version(), ABI);
    // SAFETY: a NUL-terminated string that is never freed.
    let version = unsafe { CStr::from_ptr(wmux_version()) };
    assert_eq!(version.to_str().unwrap(), wmux::VERSION);
    assert_eq!(wmux_protocol_version(), wmux::protocol::PROTOCOL);
}

#[test]
fn a_command_s_output_comes_back_as_text() {
    // One word: pwsh's echo prints each word on a line of its own.
    let said = "said-in-process";
    let (result, received) = execute(&["run-shell", &format!("echo {said}")]);
    assert_eq!(result, DONE, "{received:?}");
    assert!(received.text.contains(said), "{received:?}");
    assert!(received.errors.is_empty(), "{received:?}");
}

#[test]
fn help_is_text_and_needs_no_server() {
    let command = "display-message";
    let (result, received) = execute(&[command, "--help"]);
    assert_eq!(result, DONE, "{received:?}");
    assert!(received.text.contains(command), "{received:?}");
}

#[test]
fn a_failure_reports_its_reason_once() {
    let unknown = "no-such-command";
    let (result, received) = execute(&[unknown]);
    assert_eq!(result, FAILED, "{received:?}");
    assert_eq!(received.errors.len(), 1, "{received:?}");
    assert!(received.errors[0].contains(unknown), "{received:?}");
}

#[test]
fn a_word_that_is_not_utf8_fails_without_running() {
    const NOT_UTF8: &[u8] = &[0xff, 0xfe];
    let call = wmux_call_new();
    let (result, received) = execute_with(call, &[b"run-shell", NOT_UTF8]);
    // SAFETY: from wmux_call_new, freed once.
    unsafe { wmux_call_free(call) };
    assert_eq!(result, FAILED, "{received:?}");
    assert!(received.errors[0].contains("UTF-8"), "{received:?}");
}

#[test]
fn null_sink_and_null_call_are_safe() {
    let call = wmux_call_new();
    let word = "list-commands";
    let words = [WmuxString::of(word)];
    // SAFETY: a null sink drops the output; a null call is refused.
    let (silent, refused) = unsafe {
        (
            wmux_execute(
                call,
                &NOWHERE,
                words.as_ptr(),
                words.len(),
                std::ptr::null(),
                std::ptr::null_mut(),
            ),
            wmux_execute(
                std::ptr::null(),
                &NOWHERE,
                words.as_ptr(),
                words.len(),
                std::ptr::null(),
                std::ptr::null_mut(),
            ),
        )
    };
    unsafe { wmux_call_free(call) };
    assert_ne!(silent, PANICKED);
    assert_eq!(refused, FAILED);
}

#[test]
fn cancelling_from_another_thread_ends_a_running_command() {
    #[cfg(windows)]
    const LONG_COMMAND: &str = "ping -n 60 127.0.0.1";
    #[cfg(not(windows))]
    const LONG_COMMAND: &str = "sleep 60";
    const STARTED: Duration = Duration::from_millis(500);
    const PROMPTLY: Duration = Duration::from_secs(10);

    let call = wmux_call_new();
    // A pointer is not Send; its address is.
    let address = call as usize;
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(STARTED);
        // SAFETY: the call is freed only after this thread is joined.
        unsafe { wmux_call_cancel(address as *const WmuxCall) };
    });
    let started = Instant::now();
    let (result, received) = execute_with(call, &[b"run-shell", LONG_COMMAND.as_bytes()]);
    let took = started.elapsed();
    canceller.join().unwrap();
    // SAFETY: from wmux_call_new, freed once, nothing running with it.
    unsafe { wmux_call_free(call) };
    assert_eq!(result, CANCELLED, "{received:?}");
    assert!(took < PROMPTLY, "took {took:?}");
}

#[derive(Debug, Default)]
struct Ended {
    how: Option<i32>,
    message: String,
}

unsafe extern "C" fn attachment_ended(
    state: *mut c_void,
    how: i32,
    _code: i32,
    message: WmuxString,
) {
    let ended = &mut *(state as *mut Ended);
    ended.how = Some(how);
    ended.message = owned(message);
}

#[test]
fn attaching_to_no_session_says_why_and_gives_nothing_to_free() {
    // A server of its own, which no test starts: no session can be there.
    let socket = format!("wmuxcore-no-sessions-{}", std::process::id());
    let missing = "no-such-session";
    let context = WmuxContext {
        socket: WmuxString::of(&socket),
        ..NOWHERE
    };
    let sink = WmuxAttachSink {
        output: None,
        ended: Some(attachment_ended),
    };
    let mut ended = Ended::default();
    const COLS: u16 = 80;
    const ROWS: u16 = 24;
    // SAFETY: every pointer is live for the call.
    let attach = unsafe {
        wmux_attach_open(
            &context,
            WmuxString::of(missing),
            COLS,
            ROWS,
            &sink,
            &mut ended as *mut Ended as *mut c_void,
        )
    };
    assert!(attach.is_null());
    assert_eq!(ended.how, Some(REFUSED), "{ended:?}");
    assert!(!ended.message.is_empty(), "{ended:?}");
}

#[test]
fn a_null_attachment_is_refused_not_used() {
    const KEY: &[u8] = b"x";
    const COLS: u16 = 80;
    const ROWS: u16 = 24;
    // SAFETY: null is refused by each.
    unsafe {
        assert_eq!(
            wmux_attach_input(std::ptr::null(), KEY.as_ptr(), KEY.len()),
            FAILED
        );
        assert_eq!(wmux_attach_resize(std::ptr::null(), COLS, ROWS), FAILED);
        wmux_attach_detach(std::ptr::null_mut());
    }
}
