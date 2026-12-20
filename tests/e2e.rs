//! End-to-end tests for the thing wmux exists to do: keep a session alive
//! across a detach and give the next client the screen back.
//!
//! These drive the wire protocol directly rather than going through
//! `wmux attach`, because attaching needs a real console and CI does not have
//! one. Everything below the console layer is exercised for real: a detached
//! server process, a live ConPTY, pwsh, and the named pipe.

use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wmux::pipe::PipeConn;
use wmux::protocol::{ClientMsg, ServerMsg};
use wmux::session;

/// A client of the server this process's environment names.
fn client() -> wmux::client::Client {
    wmux::client::Client::from_environment()
}

/// The server this process's environment names.
fn server() -> session::Server {
    session::Server::from_environment()
}

/// How long to wait for the server process to publish its pipe.
const BOOT_TIMEOUT: Duration = Duration::from_secs(45);
/// How long to wait for a shell to start and echo something back.
const SHELL_TIMEOUT: Duration = Duration::from_secs(90);

const COLS: u16 = 80;
const ROWS: u16 = 24;

/// A terminal of the size every test attaches with, to render output on.
fn terminal_model() -> vt100::Parser {
    use std::num::NonZeroU16;
    vt100::Parser::new(
        NonZeroU16::new(ROWS).expect("a terminal has rows"),
        NonZeroU16::new(COLS).expect("a terminal has columns"),
        0,
    )
}

/// The `wmux` binary cargo built for this test run. Cargo sets the path;
/// deriving it from the test executable breaks whenever the target layout
/// changes.
fn wmux_exe() -> std::path::PathBuf {
    env!("CARGO_BIN_EXE_wmux").into()
}

/// A server process plus its session name, killed when the test ends.
struct TestSession {
    name: String,
    child: Child,
}

impl Drop for TestSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// The child is handed to `TestSession`, whose Drop kills and reaps it on every
// exit path. Clippy cannot see across the move.
fn start_session(tag: &str) -> TestSession {
    start_session_with(tag, &[], &["pwsh", "-NoLogo", "-NoProfile"])
}

/// Waits until the session's pwsh reads what is typed. Its prompt is not
/// enough on macOS and Linux: keys that arrive before PSReadLine puts the
/// terminal in raw mode have their Enter turned into a line feed, which
/// PSReadLine takes as a second line of the same command, so the command
/// never runs. tmux's sessions do the same. A probe that runs proves the
/// shell reads keys; one that does not is abandoned with Ctrl-C.
fn wait_for_pwsh(name: &str) {
    const PROBES: u32 = 5;
    const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
    client()
        .capture_wait(name, "PS ", SHELL_TIMEOUT)
        .expect("shell should start");
    if cfg!(windows) {
        return;
    }
    for probe in 0..PROBES {
        // Built at run time, so the echo of the probe never matches.
        client()
            .send_keys(name, &format!("'READ'+'Y{probe}'\r"))
            .unwrap();
        if client()
            .capture_wait(name, &format!("READY{probe}"), PROBE_TIMEOUT)
            .is_ok()
        {
            return;
        }
        client().send_keys(name, "\x03").unwrap();
    }
    panic!("pwsh in {name} never ran what was typed");
}

fn start_session_with(tag: &str, server_args: &[&str], command: &[&str]) -> TestSession {
    start_session_in(tag, &[], server_args, command)
}

#[allow(clippy::zombie_processes)]
fn start_session_in(
    tag: &str,
    environment: &[(&str, &str)],
    server_args: &[&str],
    command: &[&str],
) -> TestSession {
    // Unique per process so concurrent test binaries never collide.
    let name = format!("wmuxtest-{}-{}", tag, std::process::id());

    let child = Command::new(wmux_exe())
        .envs(environment.iter().copied())
        .args(["server", "--name", &name])
        .args(["--cols", &COLS.to_string(), "--rows", &ROWS.to_string()])
        .args(server_args)
        .arg("--")
        .args(command)
        // pwsh honours NO_COLOR by printing no colour at all, and some
        // environments (Claude Code among them) set it. The colour tests must
        // not depend on who runs them.
        .env_remove("NO_COLOR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn the wmux session server");

    let deadline = Instant::now() + BOOT_TIMEOUT;
    while Instant::now() < deadline {
        if server().session_exists(&name).unwrap_or(false) {
            return TestSession { name, child };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("session {name:?} never published its pipe within {BOOT_TIMEOUT:?}");
}

fn connect(name: &str) -> Arc<PipeConn> {
    let path = server().pipe_path(name).expect("pipe path");
    Arc::new(PipeConn::connect(&path).expect("connect to session pipe"))
}

/// Pumps server messages onto a channel so the test can apply a timeout.
fn spawn_reader(conn: Arc<PipeConn>) -> Receiver<ServerMsg> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(msg) = ServerMsg::read_from(&mut &*conn) {
            if tx.send(msg).is_err() {
                return;
            }
        }
    });
    rx
}

/// Feeds every byte the server sends into a terminal model and waits until the
/// rendered screen contains `needle`.
///
/// Matching on the rendered screen rather than the raw stream matters: ConPTY
/// interleaves cursor movement with the characters it echoes, so a substring
/// search over the raw bytes is unreliable.
fn wait_for_screen_text(rx: &Receiver<ServerMsg>, needle: &str, timeout: Duration) -> String {
    let mut parser = terminal_model();
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            panic!(
                "never saw {needle:?} on screen within {timeout:?}; screen was:\n{}",
                parser.screen().contents()
            );
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(ServerMsg::Repaint(bytes)) | Ok(ServerMsg::Output(bytes)) => {
                parser.process(&bytes);
                let contents = parser.screen().contents();
                if contents.contains(needle) {
                    return contents;
                }
            }
            Ok(ServerMsg::Exited(code)) => panic!("session exited early with code {code}"),
            Ok(ServerMsg::InfoReply { .. })
            | Ok(ServerMsg::CaptureReply(_))
            | Ok(ServerMsg::Snapshot(_))
            | Ok(ServerMsg::ClientsReply(_))
            | Ok(ServerMsg::Done)
            | Ok(ServerMsg::Adopted(_))
            | Ok(ServerMsg::Tree(_))
            | Ok(ServerMsg::Opened { .. })
            | Ok(ServerMsg::Buffers(_))
            | Ok(ServerMsg::Version(_))
            | Ok(ServerMsg::Detached) => {}
            Ok(ServerMsg::Error(msg)) => panic!("server refused: {msg}"),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!(
                    "server closed the connection before {needle:?} appeared; screen was:\n{}",
                    parser.screen().contents()
                )
            }
        }
    }
}

#[test]
fn session_survives_detach_and_replays_the_screen_on_reattach() {
    let session = start_session("reattach");
    let marker = format!("WMUXMARK{}", std::process::id());

    // --- first attach -------------------------------------------------
    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");

    // Wait for a prompt before typing, otherwise the keystrokes race pwsh's
    // startup and get swallowed.
    wait_for_screen_text(&rx, "PS ", SHELL_TIMEOUT);

    ClientMsg::Input(format!("echo {marker}\r").into_bytes())
        .write_to(&mut &*conn)
        .expect("send input");

    let screen = wait_for_screen_text(&rx, &marker, SHELL_TIMEOUT);
    assert!(
        screen.contains(&marker),
        "the marker should be on the live screen"
    );

    // --- detach -------------------------------------------------------
    ClientMsg::Detach
        .write_to(&mut &*conn)
        .expect("send detach");
    drop(rx);
    drop(conn);

    // The session must still be running with nobody attached.
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        server()
            .session_exists(&session.name)
            .expect("list sessions"),
        "the session should outlive its client"
    );

    // --- reattach -----------------------------------------------------
    let conn2 = connect(&session.name);
    let rx2 = spawn_reader(conn2.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn2)
    .expect("send second attach");

    // The very first thing a reattaching client gets must be the screen as it
    // stands, including output produced while nothing was attached.
    let replayed = wait_for_screen_text(&rx2, &marker, Duration::from_secs(20));
    assert!(
        replayed.contains(&marker),
        "reattach must replay the screen state from before the detach"
    );
}

#[test]
fn a_new_session_is_discoverable_and_reports_its_geometry() {
    let session = start_session("info");

    let names = server().list_sessions().expect("list sessions");
    assert!(
        names.contains(&session.name),
        "{:?} should appear in {names:?}",
        session.name
    );

    let conn = connect(&session.name);
    ClientMsg::Info.write_to(&mut &*conn).expect("send info");
    match ServerMsg::read_from(&mut &*conn).expect("read info reply") {
        ServerMsg::InfoReply {
            cols,
            rows,
            clients,
            exited,
            command,
            ..
        } => {
            assert_eq!((cols, rows), (COLS, ROWS));
            assert_eq!(clients, 0, "an info query should not count as an attach");
            assert_eq!(exited, None, "the shell is still running");
            assert!(command.contains("pwsh"), "unexpected command {command:?}");
        }
        other => panic!("expected an info reply, got {other:?}"),
    }
}

#[test]
fn output_produced_while_detached_is_still_there_on_reattach() {
    let session = start_session("offline");
    let marker = format!("OFFLINE{}", std::process::id());

    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    wait_for_screen_text(&rx, "PS ", SHELL_TIMEOUT);

    // Queue work that lands after we are gone, then leave immediately.
    ClientMsg::Input(format!("Start-Sleep -Milliseconds 1500; echo {marker}\r").into_bytes())
        .write_to(&mut &*conn)
        .expect("send input");
    ClientMsg::Detach
        .write_to(&mut &*conn)
        .expect("send detach");
    drop(rx);
    drop(conn);

    // The command runs with no client attached at all.
    std::thread::sleep(Duration::from_secs(4));

    let conn2 = connect(&session.name);
    let rx2 = spawn_reader(conn2.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn2)
    .expect("send second attach");

    let screen = wait_for_screen_text(&rx2, &marker, Duration::from_secs(30));
    assert!(
        screen.contains(&marker),
        "work done while detached must be visible on reattach"
    );
}

#[test]
fn shell_state_persists_across_separate_send_and_capture_calls() {
    // This is the automation path: no console, no attach. Each send/capture is
    // an independent connection, exactly as a script or another program would
    // do it, and the shell's variables have to survive between them.
    let session = start_session("state");

    wait_for_pwsh(&session.name);

    client()
        .send_keys(&session.name, "$demo = 6 * 7\r")
        .expect("assign a variable");
    // A fresh connection, as if from a completely separate invocation.
    client()
        .send_keys(&session.name, "Write-Output \"answer=$demo\"\r")
        .expect("read the variable back");

    let screen = client()
        .capture_wait(&session.name, "answer=42", Duration::from_secs(20))
        .expect("the variable should still be set");

    assert!(
        screen.contains("answer=42"),
        "state did not survive between calls; screen was:\n{screen}"
    );
}

#[test]
fn capture_does_not_register_as_an_attached_client() {
    let session = start_session("captureonly");
    wait_for_pwsh(&session.name);

    let conn = connect(&session.name);
    ClientMsg::Info.write_to(&mut &*conn).expect("send info");
    match ServerMsg::read_from(&mut &*conn).expect("read info reply") {
        ServerMsg::InfoReply { clients, .. } => assert_eq!(clients, 0),
        other => panic!("expected an info reply, got {other:?}"),
    }
}

#[test]
fn a_session_names_the_process_attached_to_it() {
    let session = start_session("clients");
    let attached = connect(&session.name);
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*attached)
    .expect("send attach");
    let rx = spawn_reader(attached.clone());
    wait_for_screen_text(&rx, "PS ", SHELL_TIMEOUT);

    let pids = client()
        .attached_pids(&session.name)
        .expect("list the clients");

    // This test is the attached client; the asking connection is not one.
    assert_eq!(pids, vec![std::process::id()]);
}

/// Runs a wmux command as a program outside any session would, and returns
/// whether it succeeded with what it printed to stdout and to stderr.
fn wmux_command(arguments: &[&str]) -> (bool, String, String) {
    let output = Command::new(wmux_exe())
        .args(arguments)
        .env_remove(session::SESSION_ENV)
        .env_remove(session::SOCKET_ENV)
        .stdin(Stdio::null())
        .output()
        .expect("failed to run wmux");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    )
}

#[test]
fn tmux_targets_and_formats_describe_a_session_its_window_and_its_pane() {
    let session = start_session("formats");
    wait_for_pwsh(&session.name);
    let name = session.name.as_str();
    let pane = format!("{name}:0.0");
    let size = format!("{COLS}x{ROWS}");

    let (_, described, _) = wmux_command(&[
        "display-message",
        "-p",
        "-t",
        &pane,
        "#{session_name} #{window_index}.#{pane_index} #{pane_id} #{pane_width}x#{pane_height} #{?pane_dead,dead,alive}",
    ]);
    assert_eq!(described, format!("{name} 0.0 %0 {size} alive"));

    let (_, windows, _) = wmux_command(&["list-windows", "-t", name]);
    assert_eq!(windows, format!("0: pwsh* (1 panes) [{size}] @0 (active)"));

    let (_, panes, _) =
        wmux_command(&["list-panes", "-t", name, "-F", "#{pane_id} #{pane_active}"]);
    assert_eq!(panes, "%0 1");

    let (_, listed, _) = wmux_command(&["list-sessions", "-F", "#{session_name}"]);
    assert!(
        listed.lines().any(|line| line == name),
        "not listed: {listed}"
    );

    let exact = format!("={name}");
    assert!(wmux_command(&["has-session", "-t", &exact]).0);

    let missing_window = format!("{name}:7");
    let (found, _, error) = wmux_command(&["display-message", "-p", "-t", &missing_window, "#S"]);
    assert!(!found);
    assert!(
        error.contains("can't find window: 7"),
        "unexpected error: {error}"
    );
}

#[test]
fn a_session_tells_its_program_it_runs_under_tmux() {
    let session = start_session("tmuxenv");
    wait_for_pwsh(&session.name);
    let marker = "under-tmux";
    let command = format!(
        "if ($env:TMUX -and $env:TMUX_PANE -and $env:TERM_PROGRAM -eq 'tmux' -and $env:TERM_PROGRAM_VERSION) {{ '{marker}' }}"
    );

    let text = wmux::run::run(
        &session.name,
        &command,
        wmux::run::Format::Text,
        4,
        Duration::from_secs(60),
    )
    .expect("run should return");

    assert!(text.contains(marker), "TMUX was not set; got: {text}");
}

#[test]
fn run_returns_the_pipeline_as_json_not_a_screen_scrape() {
    use wmux::run::{self, Format};

    let session = start_session("runjson");
    wait_for_pwsh(&session.name);

    let json = run::run(
        &session.name,
        "1..4 | ForEach-Object { $_ * $_ }",
        Format::Json,
        4,
        Duration::from_secs(60),
    )
    .expect("run should return");

    assert!(
        json.contains("\"Output\":[1,4,9,16]"),
        "expected the real pipeline values, got: {json}"
    );
    assert!(json.contains("\"Success\":true"), "got: {json}");
}

#[test]
fn run_survives_output_far_wider_than_the_terminal() {
    use wmux::run::{self, Format};

    // 4000 characters on an 80-column screen. A screen scrape would return
    // this wrapped across 50 rows, and most of it would have scrolled away.
    let session = start_session("runwide");
    wait_for_pwsh(&session.name);

    let text = run::run(
        &session.name,
        "-join ('x' * 4000)",
        Format::Text,
        4,
        Duration::from_secs(60),
    )
    .expect("run should return");

    let xs = text.chars().filter(|c| *c == 'x').count();
    assert_eq!(
        xs, 4000,
        "payload was truncated or wrapped; got {xs} characters"
    );
}

#[test]
fn run_reports_a_failing_command_without_killing_the_session() {
    use wmux::run::{self, Format};

    let session = start_session("runerr");
    wait_for_pwsh(&session.name);

    let json = run::run(
        &session.name,
        "throw 'deliberate failure'",
        Format::Json,
        4,
        Duration::from_secs(60),
    )
    .expect("run should still return a result");

    assert!(json.contains("\"Success\":false"), "got: {json}");
    assert!(json.contains("deliberate failure"), "got: {json}");

    // The session must still be usable afterwards.
    let after = run::run(
        &session.name,
        "2 + 2",
        Format::Json,
        4,
        Duration::from_secs(60),
    )
    .expect("the session should survive a failing command");
    assert!(after.contains("\"Output\":[4]"), "got: {after}");
}

#[test]
fn ctrl_b_then_d_is_intercepted_by_the_client_not_the_session() {
    // A session's ConPTY *is* a real console, so wmux can host its own client
    // and exercise the whole key path: input bytes -> conhost key records ->
    // ENABLE_VIRTUAL_TERMINAL_INPUT translation -> the client's read.
    //
    // This regression exists because the client originally read through
    // `std::io::stdin()`, which on Windows goes via `ReadConsoleW` — the
    // legacy console path that does not deliver VT input. The prefix fell
    // straight through to the session, where PSReadLine treated Ctrl-B as
    // backward-char, and detaching was impossible.
    let inner = start_session("kbinner");
    let outer = start_session("kbouter");

    wait_for_pwsh(&inner.name);
    wait_for_pwsh(&outer.name);

    // Split at the source so the marker only ever appears in *output*, never
    // in the echoed command.
    let marker = format!("KBMARK{}", std::process::id());
    let (head, tail) = marker.split_at(6);
    client()
        .send_keys(
            &inner.name,
            &format!("Write-Output ('{head}' + '{tail}')\r"),
        )
        .expect("mark inner");
    client()
        .capture_wait(&inner.name, &marker, Duration::from_secs(30))
        .expect("inner should show its marker");

    // Attach to inner from inside outer.
    let exe = wmux_exe();
    client()
        .send_keys(
            &outer.name,
            &format!("& '{}' attach {}\r", exe.display(), inner.name),
        )
        .expect("start attach inside outer");

    // Outer's screen is now inner's screen, which proves the repaint landed.
    client()
        .capture_wait(&outer.name, &marker, Duration::from_secs(45))
        .expect("attaching should repaint inner's screen onto outer");

    // The actual test: Ctrl-B, then d.
    client()
        .send_keys(&outer.name, "\u{2}d")
        .expect("send the detach sequence");

    let screen = client()
        .capture_wait(&outer.name, "[detached from", Duration::from_secs(45))
        .expect("the prefix must be intercepted by the client, not forwarded to the session");
    assert!(
        screen.contains("[detached from"),
        "expected a detach notice, got:\n{screen}"
    );

    assert!(
        server().session_exists(&inner.name).expect("list sessions"),
        "detaching must leave the session running"
    );
}

#[test]
fn a_lone_prefix_is_swallowed_rather_than_reaching_the_shell() {
    // If the prefix leaked through, PSReadLine would act on it. Sending the
    // prefix followed by Enter must leave the command line untouched, so the
    // shell just sees a bare Enter and redraws its prompt.
    let inner = start_session("kbsolo");
    let outer = start_session("kbsoloout");

    wait_for_pwsh(&inner.name);
    wait_for_pwsh(&outer.name);

    // Mark inner so we can tell its screen from outer's. Waiting on "PS "
    // would match outer's *own* prompt and race ahead of the attach.
    let marker = format!("SOLOMARK{}", std::process::id());
    let (head, tail) = marker.split_at(8);
    client()
        .send_keys(
            &inner.name,
            &format!("Write-Output ('{head}' + '{tail}')\r"),
        )
        .expect("mark inner");
    client()
        .capture_wait(&inner.name, &marker, Duration::from_secs(30))
        .expect("inner should show its marker");

    let exe = wmux_exe();
    client()
        .send_keys(
            &outer.name,
            &format!("& '{}' attach {}\r", exe.display(), inner.name),
        )
        .expect("start attach inside outer");
    client()
        .capture_wait(&outer.name, &marker, Duration::from_secs(45))
        .expect("attach should repaint inner's screen onto outer");

    // A lone prefix arms the detector and forwards nothing.
    client()
        .send_keys(&outer.name, "\u{2}")
        .expect("send a bare prefix");
    std::thread::sleep(Duration::from_secs(2));

    // Then 'd' completes the sequence even though it arrived in a later read.
    client()
        .send_keys(&outer.name, "d")
        .expect("complete the sequence");
    client()
        .capture_wait(&outer.name, "[detached from", Duration::from_secs(45))
        .expect("a prefix split across reads must still detach");
}

#[test]
fn detach_from_outside_works_without_any_keyboard() {
    // The escape hatch: if the prefix key cannot be delivered at all, a second
    // terminal can still free the attached client.
    let inner = start_session("extinner");
    let outer = start_session("extouter");

    wait_for_pwsh(&inner.name);
    wait_for_pwsh(&outer.name);

    let marker = format!("EXTMARK{}", std::process::id());
    let (head, tail) = marker.split_at(7);
    client()
        .send_keys(
            &inner.name,
            &format!("Write-Output ('{head}' + '{tail}')\r"),
        )
        .expect("mark inner");
    client()
        .capture_wait(&inner.name, &marker, Duration::from_secs(30))
        .expect("marked");

    let exe = wmux_exe();
    client()
        .send_keys(
            &outer.name,
            &format!("& '{}' attach {}\r", exe.display(), inner.name),
        )
        .expect("attach from outer");
    client()
        .capture_wait(&outer.name, &marker, Duration::from_secs(45))
        .expect("attached");

    // No keystrokes involved at all.
    client()
        .detach_clients(&inner.name)
        .expect("detach from outside");

    client()
        .capture_wait(&outer.name, "[detached from", Duration::from_secs(45))
        .expect("the attached client should have returned to its shell");
    assert!(
        server().session_exists(&inner.name).expect("list sessions"),
        "an external detach must leave the session running"
    );
}

#[test]
fn bare_wmux_detach_inside_a_session_detaches_it() {
    // Typing `wmux detach` at a session's own prompt should do what the prefix
    // key does. The session server exports WMUX_SESSION, so the command can
    // work out which session it is inside without being told.
    let inner = start_session("selfinner");
    let outer = start_session("selfouter");

    wait_for_pwsh(&inner.name);
    wait_for_pwsh(&outer.name);

    let marker = format!("SELFMARK{}", std::process::id());
    let (head, tail) = marker.split_at(8);
    client()
        .send_keys(
            &inner.name,
            &format!("Write-Output ('{head}' + '{tail}')\r"),
        )
        .expect("mark inner");
    client()
        .capture_wait(&inner.name, &marker, Duration::from_secs(30))
        .expect("marked");

    let exe = wmux_exe();
    client()
        .send_keys(
            &outer.name,
            &format!("& '{}' attach {}\r", exe.display(), inner.name),
        )
        .expect("attach from outer");
    client()
        .capture_wait(&outer.name, &marker, Duration::from_secs(45))
        .expect("attached");

    // Typed *into the session*, with no session name given.
    client()
        .send_keys(&inner.name, &format!("& '{}' detach\r", exe.display()))
        .expect("run bare detach inside the session");

    client()
        .capture_wait(&outer.name, "[detached from", Duration::from_secs(45))
        .expect("a bare `wmux detach` inside a session should detach its viewer");
    assert!(
        server().session_exists(&inner.name).expect("list sessions"),
        "the session must keep running"
    );
}

#[test]
fn killing_a_session_removes_it() {
    let session = start_session("kill");
    assert!(server().session_exists(&session.name).unwrap());

    let conn = connect(&session.name);
    ClientMsg::Kill.write_to(&mut &*conn).expect("send kill");
    drop(conn);

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if !server().session_exists(&session.name).unwrap_or(true) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("session {:?} was still listed after kill", session.name);
}

// --- named keys, snapshots, resize ----------------------------------------

fn keys(specs: &[&str]) -> Vec<wmux::keys::Key> {
    specs
        .iter()
        .map(|s| wmux::keys::Key::parse(s).unwrap())
        .collect()
}

#[test]
fn named_keys_reach_a_conpty_session_as_vt() {
    let session = start_session("ptykeys");
    wait_for_pwsh(&session.name);

    // Type a command, then take it apart with editing keys: Home and Delete
    // only work if they arrive as the escape sequences PSReadLine expects.
    client()
        .send_keys(&session.name, "XWrite-Output ('KEY'+'OK')")
        .unwrap();
    client()
        .send_key_events(&session.name, &keys(&["Home", "Delete", "End", "Enter"]))
        .unwrap();
    let screen = client()
        .capture_wait(&session.name, "KEYOK", SHELL_TIMEOUT)
        .expect("the edited command should run");
    assert!(
        !screen.contains("XWrite"),
        "Home/Delete should have removed the X; screen was:\n{screen}"
    );
}

#[test]
fn a_conpty_snapshot_carries_colours_and_scrollback() {
    let session = start_session("ptysnap");
    wait_for_pwsh(&session.name);

    // Enough lines to push the first ones into scrollback, then one coloured.
    client().send_keys(
        &session.name,
        "1..40 | % { \"line$_\" }; Write-Host ('CO'+'LOUR') -ForegroundColor Yellow -BackgroundColor DarkBlue\r",
    )
    .unwrap();
    client()
        .capture_wait(&session.name, "COLOUR", SHELL_TIMEOUT)
        .unwrap();

    let snap = client().snapshot(&session.name, 1000).unwrap();
    let lines = snap.lines();
    assert!(snap.history > 0, "there should be history above the screen");
    assert!(
        lines.iter().any(|l| l == "line1"),
        "line1 scrolled off and should be in the history:\n{}",
        lines.join("\n")
    );

    let y = lines
        .iter()
        .position(|l| l == "COLOUR")
        .expect("COLOUR row");
    assert_eq!(
        snap.row(y as u16)[0].attr,
        0x1E,
        "yellow on dark blue is console attribute 1E"
    );
}

#[test]
fn resizing_without_attaching_changes_the_reported_size() {
    let session = start_session("resize");
    let (cols, rows) = client().resize(&session.name, 132, 43).unwrap();
    assert_eq!((cols, rows), (132, 43));
}

// --- legacy console sessions ----------------------------------------------

#[cfg(windows)]
fn start_legacy(tag: &str, command: &[&str]) -> TestSession {
    start_session_with(tag, &["--legacy"], command)
}

#[cfg(windows)]
#[test]
fn a_legacy_session_runs_in_a_real_console_and_can_be_typed_into() {
    let session = start_legacy("legacytype", &["cmd.exe", "/k", "prompt", "LEGACY$G"]);
    client()
        .capture_wait(&session.name, "LEGACY>", SHELL_TIMEOUT)
        .expect("cmd should start");

    // Plain text arrives as one key record per character; every character
    // has to make it, not just the first.
    client()
        .send_keys(&session.name, "echo TYPED%PROMPT:~0,3%\r")
        .unwrap();
    let screen = client()
        .capture_wait(&session.name, "TYPEDLEG", SHELL_TIMEOUT)
        .expect("the echoed text should appear");
    assert!(screen.contains("echo TYPED"), "{screen}");

    // The console reports the size it was created with.
    let conn = connect(&session.name);
    ClientMsg::Info.write_to(&mut &*conn).unwrap();
    match ServerMsg::read_from(&mut &*conn).unwrap() {
        ServerMsg::InfoReply {
            cols,
            rows,
            command,
            ..
        } => {
            assert_eq!((cols, rows), (COLS, ROWS));
            assert!(command.starts_with("[legacy]"), "{command}");
        }
        other => panic!("expected an info reply, got {other:?}"),
    }
}

#[cfg(windows)]
#[test]
fn a_legacy_snapshot_reads_attributes_straight_from_the_console() {
    let session = start_legacy("legacysnap", &["cmd.exe", "/k", "prompt", "LEGACY$G"]);
    client()
        .capture_wait(&session.name, "LEGACY>", SHELL_TIMEOUT)
        .expect("cmd should start");

    // `color 1E` repaints the whole console yellow on blue.
    client().send_keys(&session.name, "color 1E\r").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let snap = client().snapshot(&session.name, 0).unwrap();
        assert_eq!((snap.cols, snap.rows), (COLS, ROWS));
        if snap.cells.iter().all(|c| c.attr == 0x1E) {
            break;
        }
        assert!(Instant::now() < deadline, "console never turned 1E");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
#[test]
fn named_keys_reach_a_legacy_console_as_key_records() {
    let session = start_legacy("legacykeys", &["cmd.exe", "/k", "prompt", "LEGACY$G"]);
    client()
        .capture_wait(&session.name, "LEGACY>", SHELL_TIMEOUT)
        .expect("cmd should start");

    // cmd's line editor: Esc clears the line, Left/Ins/Home move and edit.
    client().send_keys(&session.name, "garbage").unwrap();
    client()
        .send_key_events(&session.name, &keys(&["Esc"]))
        .unwrap();
    client().send_keys(&session.name, "echo KEYS-WORK").unwrap();
    client()
        .send_key_events(&session.name, &keys(&["Home", "Right", "Right"]))
        .unwrap();
    client().send_keys(&session.name, "\r").unwrap();
    let screen = client()
        .capture_wait(&session.name, "\nKEYS-WORK", SHELL_TIMEOUT)
        .expect("the command should run after Esc cleared the garbage");
    assert!(!screen.contains("garbageecho"), "{screen}");
}

#[cfg(windows)]
#[test]
fn a_legacy_session_can_be_resized_and_refuses_impossible_sizes() {
    let session = start_legacy("legacyresize", &["cmd.exe", "/k"]);
    client()
        .capture_wait(&session.name, ">", SHELL_TIMEOUT)
        .expect("cmd should start");

    assert_eq!(client().resize(&session.name, 100, 30).unwrap(), (100, 30));
    // No screen is this large; the console keeps its previous size.
    assert_eq!(
        client().resize(&session.name, 5000, 3000).unwrap(),
        (100, 30)
    );
}

#[cfg(windows)]
#[test]
fn attaching_to_a_legacy_session_is_refused_with_an_explanation() {
    let session = start_legacy("legacyattach", &["cmd.exe", "/k"]);
    let conn = connect(&session.name);
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .unwrap();
    match ServerMsg::read_from(&mut &*conn).unwrap() {
        ServerMsg::Error(msg) => assert!(msg.contains("--legacy"), "{msg}"),
        other => panic!("expected an error, got {other:?}"),
    }
}

#[cfg(windows)]
#[test]
fn killing_a_legacy_session_takes_the_program_with_it() {
    let marker = format!("wmuxkill{}", std::process::id());
    let session = start_legacy("legacykill", &["cmd.exe", "/k", "title", &marker]);
    client()
        .capture_wait(&session.name, ">", SHELL_TIMEOUT)
        .expect("cmd should start");

    let conn = connect(&session.name);
    ClientMsg::Kill.write_to(&mut &*conn).unwrap();
    drop(conn);

    let deadline = Instant::now() + Duration::from_secs(20);
    while server().session_exists(&session.name).unwrap_or(true) {
        assert!(Instant::now() < deadline, "session still listed after kill");
        std::thread::sleep(Duration::from_millis(100));
    }
    // The kill-on-close job must have taken cmd.exe down too.
    let out = Command::new("tasklist")
        .args(["/v", "/fi", "imagename eq cmd.exe", "/fo", "csv"])
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains(&marker),
        "cmd.exe outlived its session"
    );
}

/// Polls `Info` until the session reports that its program has exited.
fn wait_for_exit_code(name: &str, timeout: Duration) -> i32 {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let conn = connect(name);
        ClientMsg::Info.write_to(&mut &*conn).expect("send info");
        if let Ok(ServerMsg::InfoReply {
            exited: Some(code), ..
        }) = ServerMsg::read_from(&mut &*conn)
        {
            return code;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("session {name:?} never reported an exit within {timeout:?}");
}

fn wait_until_gone(name: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !server().session_exists(name).expect("list sessions") {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// What the default-terminal host relies on: nobody watches a handed-off
/// program, so when it fails its session must stay, with its last screen,
/// until someone attaches to read it or kills it.
#[test]
fn a_failed_program_is_kept_with_its_last_screen_until_killed() {
    let exit_code = 3;
    let script = format!(
        "Write-Output ('KEPT'+'MARK'+{}); exit {exit_code}",
        std::process::id()
    );
    let marker = format!("KEPTMARK{}", std::process::id());
    let session = start_session_with(
        "keepfail",
        &["--keep-failed"],
        &["pwsh", "-NoLogo", "-NoProfile", "-Command", &script],
    );

    assert_eq!(wait_for_exit_code(&session.name, SHELL_TIMEOUT), exit_code);

    let conn = connect(&session.name);
    ClientMsg::Capture
        .write_to(&mut &*conn)
        .expect("send capture");
    match ServerMsg::read_from(&mut &*conn).expect("read capture") {
        ServerMsg::CaptureReply(text) => assert!(
            text.contains(&marker),
            "the kept screen should hold the program's output; it was:\n{text}"
        ),
        other => panic!("expected a capture reply, got {other:?}"),
    }

    // Attaching shows the final screen, then says how the program ended.
    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut parser = terminal_model();
    let mut reported = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while reported.is_none() && Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(ServerMsg::Repaint(bytes)) | Ok(ServerMsg::Output(bytes)) => parser.process(&bytes),
            Ok(ServerMsg::Exited(code)) => reported = Some(code),
            Ok(other) => panic!("unexpected message on attach: {other:?}"),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    assert_eq!(reported, Some(exit_code));
    assert!(
        parser.screen().contents().contains(&marker),
        "attach should repaint the kept screen; it was:\n{}",
        parser.screen().contents()
    );

    // Still there after the attach; gone after a kill.
    assert!(server()
        .session_exists(&session.name)
        .expect("list sessions"));
    ClientMsg::Kill
        .write_to(&mut &*connect(&session.name))
        .expect("send kill");
    assert!(
        wait_until_gone(&session.name, Duration::from_secs(10)),
        "kill should remove a kept session"
    );
}

#[test]
fn a_program_that_succeeds_is_not_kept() {
    let session = start_session_with(
        "keepok",
        &["--keep-failed"],
        &["pwsh", "-NoLogo", "-NoProfile", "-Command", "exit 0"],
    );
    assert!(
        wait_until_gone(&session.name, SHELL_TIMEOUT),
        "a session whose program exited 0 should disappear"
    );
}

#[test]
fn killing_a_running_program_is_not_kept_as_a_failure() {
    // Killing ends the program with a non-zero code wmux chose itself; that
    // must remove the session, not keep it as a failure.
    let session = start_session_with(
        "keepkill",
        &["--keep-failed"],
        &["pwsh", "-NoLogo", "-NoProfile", "-NoExit"],
    );
    ClientMsg::Kill
        .write_to(&mut &*connect(&session.name))
        .expect("send kill");
    assert!(
        wait_until_gone(&session.name, Duration::from_secs(10)),
        "a killed session should disappear even when it keeps failures"
    );
}

// --- one server for every session ------------------------------------------

/// A server of its own for one test, ended with the test. tmux's `-L` keeps
/// it apart from the default server and from the other tests'.
struct TestServer {
    socket: String,
}

impl TestServer {
    fn named(tag: &str) -> TestServer {
        TestServer {
            socket: format!("e2e-{tag}-{}", std::process::id()),
        }
    }

    /// Runs a wmux command against this server.
    fn wmux(&self, arguments: &[&str]) -> (bool, String, String) {
        let mut all = vec!["-L", self.socket.as_str()];
        all.extend_from_slice(arguments);
        wmux_command(&all)
    }

    /// Starts a detached session running `command` and returns its name.
    fn start(&self, tag: &str, command: &[&str]) -> String {
        let name = format!("{tag}-{}", std::process::id());
        let mut arguments = vec!["new-session", "-d", "-s", name.as_str()];
        arguments.extend_from_slice(command);
        let (started, _, error) = self.wmux(&arguments);
        assert!(started, "could not start {name}: {error}");
        name
    }

    fn has_session(&self, name: &str) -> bool {
        self.wmux(&["has-session", "-t", &format!("={name}")]).0
    }

    /// What `format` expands to for the session.
    fn describe(&self, name: &str, format: &str) -> String {
        let (found, described, error) = self.wmux(&["display-message", "-p", "-t", name, format]);
        assert!(found, "could not describe {name}: {error}");
        described
    }

    fn wait_until_gone(&self, name: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.has_session(name) {
            assert!(
                Instant::now() < deadline,
                "session {name} never went away; wmux's processes:\n{}",
                wmux_processes()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// The wmux processes running, and what they started, as `ps` lists them:
/// what a session that outlives its kill left running.
#[cfg(unix)]
fn wmux_processes() -> String {
    let listed = std::process::Command::new("ps")
        .args(["-ax", "-o", "pid=,ppid=,stat=,command="])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    let rows: Vec<(&str, &str, &str)> = listed
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?;
            let ppid = fields.next()?;
            Some((pid, ppid, line))
        })
        .collect();
    let mut kept: Vec<&str> = rows
        .iter()
        .filter(|(_, _, line)| line.contains("wmux"))
        .map(|(pid, _, _)| *pid)
        .collect();
    // Two generations down: a session's program and what it started.
    for _ in 0..2 {
        let children: Vec<&str> = rows
            .iter()
            .filter(|(pid, ppid, _)| kept.contains(ppid) && !kept.contains(pid))
            .map(|(pid, _, _)| *pid)
            .collect();
        kept.extend(children);
    }
    rows.iter()
        .filter(|(pid, _, _)| kept.contains(pid))
        .map(|(_, _, line)| *line)
        .collect::<Vec<&str>>()
        .join("\n")
}

#[cfg(windows)]
fn wmux_processes() -> String {
    "(listed on macOS and Linux)".to_string()
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.wmux(&["kill-server"]);
    }
}

/// A program that sits at its prompt: the system's own small shell.
#[cfg(windows)]
const IDLE: &str = "cmd.exe";
#[cfg(not(windows))]
const IDLE: &str = "sh";
#[test]
fn every_test_server_has_a_name_of_its_own() {
    // Two tests that name the same server share it when they run at once:
    // one's session names collide with the other's, and the first to end
    // kills the other's server.
    const SOURCE: &str = include_str!("e2e.rs");
    const OPENING: &str = "TestServer::named(\"";
    let mut names: Vec<&str> = SOURCE
        .split(OPENING)
        .skip(1)
        .filter_map(|rest| rest.split_once('"').map(|(name, _)| name))
        .collect();
    names.sort_unstable();
    let shared: Vec<&str> = names
        .windows(2)
        .filter(|pair| pair[0] == pair[1])
        .map(|pair| pair[0])
        .collect();
    assert!(
        shared.is_empty(),
        "test servers named more than once: {shared:?}"
    );
}

const IDLE_PROGRAM: [&str; 1] = [IDLE];

/// What a command gives back to a program that runs it in process.
#[derive(Debug, Default)]
struct Collected {
    text: String,
    rows: Vec<wmux::format::Variables>,
}

impl wmux::exec::Output for Collected {
    fn text(&mut self, text: &str) {
        self.text.push_str(text);
    }

    fn row(&mut self, _format: &str, variables: &wmux::format::Variables) {
        self.rows.push(variables.clone());
    }
}

#[test]
fn the_server_reports_its_protocol_and_a_mismatch_explains_itself() {
    const OLDER: u32 = 0;
    const RESTART: &str = "kill-server";
    let server = TestServer::named("protocol");
    let name = server.start("protocol", &IDLE_PROGRAM);
    let client = wmux::client::Client::of(session::Server::named(Some(&server.socket)));
    let reported = client.server_protocol();
    assert_eq!(reported, Some(wmux::protocol::PROTOCOL));
    assert_eq!(wmux::client::protocol_mismatch(reported), None);
    assert_eq!(
        wmux::client::protocol_mismatch(None),
        None,
        "no server, nothing to explain"
    );
    let older =
        wmux::client::protocol_mismatch(Some(OLDER)).expect("an older server explains itself");
    assert!(older.contains(RESTART), "{older}");
    server.wmux(&["kill-session", "-t", &name]);
}

/// A command line that runs for longer than any test waits.
#[cfg(windows)]
const LONG_COMMAND: &str = "ping -n 60 127.0.0.1";
#[cfg(not(windows))]
const LONG_COMMAND: &str = "sleep 60";

/// Runs `words` in process on another thread, cancels it after a moment,
/// and returns what it ended with and how long the cancelling took.
fn cancelled(context: wmux::exec::Context, words: &[&str]) -> (wmux::commands::Handled, Duration) {
    const STARTED: Duration = Duration::from_millis(500);
    let words: Vec<String> = words.iter().map(|word| word.to_string()).collect();
    let cancel = context.cancel.clone();
    let running = std::thread::spawn(move || {
        wmux::exec::execute(&words, &context, &mut Collected::default())
    });
    std::thread::sleep(STARTED);
    let cancelled_at = Instant::now();
    cancel.cancel();
    let ended = running.join().expect("the command's thread");
    (ended, cancelled_at.elapsed())
}

#[test]
fn cancelling_stops_a_wait_and_a_shell_command() {
    // A cmdlet's Ctrl-C reaches a command the library runs through its
    // context's Cancel: a read waiting on the server ends, a child is killed.
    const PROMPTLY: Duration = Duration::from_secs(5);
    let server = TestServer::named("cancel");
    let name = server.start("cancel", &IDLE_PROGRAM);
    let context = || wmux::exec::Context {
        socket: Some(server.socket.clone()),
        session: None,
        pane: None,
        directory: std::env::temp_dir(),
        program: wmux_exe(),
        cancel: wmux::exec::Cancel::default(),
    };

    let (waited, took) = cancelled(context(), &["wait-for", "never-signalled"]);
    assert_eq!(waited, Err(wmux::commands::CommandError::Cancelled));
    assert!(took < PROMPTLY, "wait-for took {took:?} to stop");

    let (ran, took) = cancelled(context(), &["run-shell", LONG_COMMAND]);
    assert_eq!(ran, Err(wmux::commands::CommandError::Cancelled));
    assert!(took < PROMPTLY, "run-shell took {took:?} to stop");
    server.wmux(&["kill-session", "-t", &name]);
}

#[test]
fn cancelling_a_shell_command_ends_the_programs_it_started() {
    // The shell run-shell starts is not the only process to end: what that
    // shell started would otherwise run on after a cmdlet's Ctrl-C.
    const OUTLIVED: Duration = Duration::from_secs(5);
    let marker = std::env::temp_dir().join(format!("wmux-cancel-tree-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    #[cfg(windows)]
    let line = format!(
        "cmd /c \"ping -n 3 127.0.0.1 >nul & echo outlived > {}\"",
        marker.display()
    );
    #[cfg(not(windows))]
    // `; true`: with one command, sh replaces itself with it, and there is
    // no grandchild left to outlive the shell.
    let line = format!(
        "sh -c 'sleep 2; echo outlived > {}'; true",
        marker.display()
    );
    let context = wmux::exec::Context {
        socket: None,
        session: None,
        pane: None,
        directory: std::env::temp_dir(),
        program: wmux_exe(),
        cancel: wmux::exec::Cancel::default(),
    };

    let (ran, _) = cancelled(context, &["run-shell", &line]);
    assert_eq!(ran, Err(wmux::commands::CommandError::Cancelled));
    std::thread::sleep(OUTLIVED);
    assert!(
        !marker.exists(),
        "a program the cancelled shell started ran on and wrote {}",
        marker.display()
    );
}

#[test]
fn a_command_run_in_process_leaves_the_process_alone() {
    // Inside PowerShell, the current directory and the environment are the
    // whole process's: the library takes what it needs from its context.
    const SESSION_NAME: &str = "session_name";
    const NEEDS_A_TERMINAL: &str = "needs a terminal";
    let server = TestServer::named("in-process");
    let name = format!("in-process-{}", std::process::id());
    let before = std::env::current_dir().expect("a current directory");
    let context = wmux::exec::Context {
        socket: Some(server.socket.clone()),
        session: None,
        pane: None,
        directory: std::env::temp_dir(),
        program: wmux_exe(),
        cancel: wmux::exec::Cancel::default(),
    };
    let run = |words: &[&str]| {
        let words: Vec<String> = words.iter().map(|word| word.to_string()).collect();
        let mut collected = Collected::default();
        wmux::exec::execute(&words, &context, &mut collected).map(|()| collected)
    };

    let created = run(&["new-session", "-d", "-s", &name, IDLE]).expect("new-session");
    assert_eq!(created.rows.len(), 1, "one row for the new session");
    assert_eq!(created.rows[0][SESSION_NAME], name);
    assert!(
        server.has_session(&name),
        "the session runs in the test's server"
    );

    let panes = run(&["list-panes", "-t", &name]).expect("list-panes");
    assert_eq!(panes.rows.len(), 1, "one pane");
    assert_eq!(panes.rows[0][SESSION_NAME], name);

    let attach = run(&["attach-session", "-t", &name]).expect_err("no terminal to attach");
    assert!(attach.to_string().contains(NEEDS_A_TERMINAL), "{attach}");

    run(&["kill-session", "-t", &name]).expect("kill-session");
    server.wait_until_gone(&name);
    assert_eq!(
        std::env::current_dir().expect("a current directory"),
        before
    );
    assert_ne!(
        std::env::var(session::SOCKET_ENV).ok(),
        Some(server.socket.clone()),
        "the server is named in the context, not the environment"
    );
}
#[test]
fn a_host_attaches_without_a_terminal_and_detaches() {
    // What VTree and a cmdlet do: draw the session's bytes and send the keys.
    const MARKER: &str = "attached-without-a-terminal";
    const WIDER: u16 = COLS + 20;
    let server = TestServer::named("attachment");
    let name = format!("attachment-{}", std::process::id());
    let context = wmux::exec::Context {
        socket: Some(server.socket.clone()),
        session: None,
        pane: None,
        directory: std::env::temp_dir(),
        program: wmux_exe(),
        cancel: wmux::exec::Cancel::default(),
    };
    let words: Vec<String> = ["new-session", "-d", "-s", &name, IDLE]
        .iter()
        .map(|word| word.to_string())
        .collect();
    wmux::exec::execute(&words, &context, &mut Collected::default()).expect("new-session");

    type Event = std::result::Result<Vec<u8>, std::result::Result<wmux::client::Outcome, String>>;
    let (sender, events) = std::sync::mpsc::channel::<Event>();
    let client = wmux::client::Client::of(session::Server::named(Some(&server.socket)));
    let attachment = client
        .attach_without_terminal(&name, COLS, ROWS, move |shown| {
            let _ = sender.send(match shown {
                wmux::client::Shown::Output(bytes) => Ok(bytes.to_vec()),
                wmux::client::Shown::Ended(how) => Err(how),
            });
        })
        .expect("attach without a terminal");
    let mut terminal = terminal_model();
    let mut shows = |wanted: &dyn Fn(&str) -> bool| {
        let deadline = Instant::now() + SHELL_TIMEOUT;
        while !wanted(&terminal.screen().contents()) {
            let left = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(left) {
                Ok(Ok(bytes)) => terminal.process(&bytes),
                other => panic!(
                    "{other:?} before the screen showed it:\n{}",
                    terminal.screen().contents()
                ),
            }
        }
    };
    shows(&|screen| screen.contains(IDLE_PROMPT));
    attachment
        .input(format!("echo {MARKER}\r").as_bytes())
        .expect("input");
    shows(&|screen| screen.lines().any(|line| line.trim() == MARKER));
    attachment.resize(WIDER, ROWS).expect("resize");

    attachment.detach();
    let ended = events
        .iter()
        .find_map(|event| event.err())
        .expect("the attachment says it ended");
    assert!(
        matches!(ended, Ok(wmux::client::Outcome::Detached)),
        "{ended:?}"
    );
    assert!(
        server.has_session(&name),
        "detaching leaves the session running"
    );

    let words: Vec<String> = ["kill-session", "-t", &name]
        .iter()
        .map(|word| word.to_string())
        .collect();
    wmux::exec::execute(&words, &context, &mut Collected::default()).expect("kill-session");
    server.wait_until_gone(&name);
}

#[test]
fn a_session_killed_as_its_program_starts_goes_away() {
    // A shell that is still starting can miss the hangup kill-session sends.
    const ATTEMPTS: usize = 5;
    let server = TestServer::named("killed-starting");
    let context = wmux::exec::Context {
        socket: Some(server.socket.clone()),
        session: None,
        pane: None,
        directory: std::env::temp_dir(),
        program: wmux_exe(),
        cancel: wmux::exec::Cancel::default(),
    };
    let run = |words: &[&str]| {
        let words: Vec<String> = words.iter().map(|word| word.to_string()).collect();
        wmux::exec::execute(&words, &context, &mut Collected::default())
    };
    for attempt in 0..ATTEMPTS {
        let name = format!("killed-starting-{attempt}-{}", std::process::id());
        run(&["new-session", "-d", "-s", &name, IDLE]).expect("new-session");
        run(&["kill-session", "-t", &name]).expect("kill-session");
        server.wait_until_gone(&name);
    }
}

/// The name tmux gives IDLE's window, its program's.
#[cfg(windows)]
const IDLE_WINDOW: &str = "cmd";
#[cfg(not(windows))]
const IDLE_WINDOW: &str = "sh";
/// What IDLE's prompt ends with.
#[cfg(windows)]
const IDLE_PROMPT: &str = ">";
#[cfg(not(windows))]
const IDLE_PROMPT: &str = "$";

/// IDLE's command to print the pane it was told.
#[cfg(windows)]
const SHOW_PANE: &str = "echo PANE=%TMUX_PANE%";
#[cfg(not(windows))]
const SHOW_PANE: &str = "echo PANE=$TMUX_PANE";
/// SHOW_PANE, then the directory.
#[cfg(windows)]
const SHOW_PANE_AND_CD: &str = "echo PANE=%TMUX_PANE% & cd";
#[cfg(not(windows))]
const SHOW_PANE_AND_CD: &str = "echo PANE=$TMUX_PANE; pwd";

/// IDLE, printing `text` before its first prompt.
fn idle_after_echo(text: &str) -> [String; 3] {
    if cfg!(windows) {
        [IDLE.into(), "/k".into(), format!("echo {text}")]
    } else {
        [
            IDLE.into(),
            "-c".into(),
            format!("echo {text}; exec {IDLE}"),
        ]
    }
}

/// Window flags as `list-windows` gives them, with IDLE's window name for
/// `cmd`.
fn idle_named<const N: usize>(flags: [&str; N]) -> [String; N] {
    flags.map(|flags| flags.replace("cmd", IDLE_WINDOW))
}
const SERVER_AND_IDS: &str = "#{pid} #{session_id} #{window_id} #{pane_id}";

#[test]
fn sessions_share_one_server_that_ends_with_the_last_of_them() {
    let server = TestServer::named("shared");
    let first = server.start("first", &IDLE_PROGRAM);
    let second = server.start("second", &IDLE_PROGRAM);

    let first_ids = server.describe(&first, SERVER_AND_IDS);
    let second_ids = server.describe(&second, SERVER_AND_IDS);
    let (server_pid, first_numbers) = first_ids.split_once(' ').expect("pid, then ids");
    assert_ne!(server_pid, "0");
    assert_eq!(first_numbers, "$0 @0 %0");
    assert_eq!(second_ids, format!("{server_pid} $1 @1 %1"));

    // An id names its session wherever the command runs.
    assert_eq!(server.describe("%1", "#{session_name}"), second);
    assert_eq!(server.describe("$0", "#{session_name}"), first);

    // Another server does not see these sessions.
    let (_, elsewhere, _) = wmux_command(&["list-sessions", "-F", "#{session_name}"]);
    assert!(
        !elsewhere.lines().any(|line| line == first),
        "the default server lists {first}"
    );

    // Ending one session leaves the server to the other.
    assert!(server.wmux(&["kill-session", "-t", &first]).0);
    server.wait_until_gone(&first);
    assert_eq!(server.describe(&second, SERVER_AND_IDS), second_ids);

    // Ending the last ends the server: the next session is the first of a
    // new one.
    assert!(server.wmux(&["kill-session", "-t", &second]).0);
    server.wait_until_gone(&second);
    let third = server.start("third", &IDLE_PROGRAM);
    let third_ids = server.describe(&third, SERVER_AND_IDS);
    let (new_server_pid, third_numbers) = third_ids.split_once(' ').expect("pid, then ids");
    assert_eq!(third_numbers, "$0 @0 %0");
    assert_ne!(new_server_pid, server_pid);
}

/// IDLE's arguments to print the pane and the server it was told, then its
/// directory.
#[cfg(windows)]
const SHOW_PANE_AND_DIRECTORY: [&str; 2] = ["/k", "echo PANE=%TMUX_PANE% TMUX=%TMUX% & cd"];
#[cfg(not(windows))]
const SHOW_PANE_AND_DIRECTORY: [&str; 2] = ["-c", "echo PANE=$TMUX_PANE TMUX=$TMUX; pwd; exec sh"];

#[test]
fn a_program_starts_in_its_clients_directory_and_is_told_its_pane() {
    let server = TestServer::named("where");
    let directory = std::env::temp_dir().join(format!("wmux-e2e-where-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("create the start directory");
    let directory_name = directory
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // So that the session under test is not the server's first.
    server.start("filler", &IDLE_PROGRAM);
    let name = server.start(
        "where",
        &[
            "-c",
            &directory.to_string_lossy(),
            IDLE,
            SHOW_PANE_AND_DIRECTORY[0],
            SHOW_PANE_AND_DIRECTORY[1],
        ],
    );

    let ids = server.describe(&name, "#{pid} #{session_id} #{pane_id}");
    let mut ids = ids.split(' ');
    let (server_pid, session_id, pane_id) = (
        ids.next().unwrap(),
        ids.next().unwrap().trim_start_matches('$'),
        ids.next().unwrap(),
    );
    let told = format!("PANE={pane_id} TMUX=");
    let (appeared, screen, error) = server.wmux(&[
        "capture",
        "-t",
        &name,
        "--wait-for",
        &directory_name,
        "--timeout",
        "60",
    ]);
    assert!(appeared, "the directory never showed: {error}\n{screen}");
    let unwrapped = screen.replace('\n', "");
    assert!(
        unwrapped.contains(&told),
        "TMUX_PANE was not {pane_id}:\n{screen}"
    );
    assert!(
        unwrapped.contains(&format!(",{server_pid},{session_id}")),
        "TMUX does not name server {server_pid} and session {session_id}:\n{screen}"
    );

    drop(server);
    let _ = std::fs::remove_dir(&directory);
}

#[test]
fn kill_server_ends_every_session() {
    let server = TestServer::named("killall");
    let first = server.start("ka-first", &IDLE_PROGRAM);
    let second = server.start("ka-second", &IDLE_PROGRAM);

    assert!(server.wmux(&["kill-server"]).0);

    server.wait_until_gone(&first);
    server.wait_until_gone(&second);
}

#[test]
fn a_program_that_cannot_start_is_reported_by_the_command_that_asked() {
    let server = TestServer::named("refused");
    let name = format!("refused-{}", std::process::id());

    let (started, _, error) = server.wmux(&[
        "new-session",
        "-d",
        "-s",
        &name,
        "wmux-e2e-no-such-program.exe",
    ]);

    assert!(!started, "a missing program should fail the command");
    assert!(
        error.contains(&name),
        "the error should name the session: {error}"
    );
    assert!(!server.has_session(&name));
}

#[cfg(windows)]
#[test]
fn a_legacy_session_lives_in_the_server_with_ids_of_its_own() {
    let server = TestServer::named("legacy");
    let filler = server.start("filler", &IDLE_PROGRAM);
    // --legacy is wmux's own: `new` takes it, tmux's new-session does not.
    let name = format!("legacy-{}", std::process::id());
    let (started, _, error) = server.wmux(&[
        "new",
        "-d",
        "-s",
        &name,
        "--legacy",
        "cmd.exe",
        "/k",
        "prompt LEGACY$G",
    ]);
    assert!(started, "could not start {name}: {error}");
    let wait_for = |text: &str| {
        let (appeared, screen, error) = server.wmux(&[
            "capture",
            "-t",
            &name,
            "--wait-for",
            text,
            "--timeout",
            "60",
        ]);
        assert!(appeared, "{text:?} never showed: {error}\n{screen}");
    };
    wait_for("LEGACY>");

    let filler_ids = server.describe(&filler, SERVER_AND_IDS);
    let (server_pid, _) = filler_ids.split_once(' ').expect("pid, then ids");
    assert_eq!(
        server.describe(&name, SERVER_AND_IDS),
        format!("{server_pid} $1 @1 %1")
    );

    // The program was told which pane it is, and typing reaches it.
    assert!(
        server
            .wmux(&["send", "-t", &name, "echo PANE=%TMUX_PANE%"])
            .0
    );
    wait_for("PANE=%1");

    assert!(server.wmux(&["kill-session", "-t", &name]).0);
    server.wait_until_gone(&name);
    assert!(server.has_session(&filler));
}

#[test]
fn buffers_are_set_listed_shown_pasted_and_deleted_from_the_command_line() {
    const FIRST: &str = "first-zqwk";
    const SECOND: &str = "second-zqwk";
    const NAMED: &str = "mine";
    let server = TestServer::named("buffers");
    let name = server.start("buffers", &IDLE_PROGRAM);
    let wait_for = |text: &str| {
        let (appeared, screen, error) = server.wmux(&[
            "capture",
            "-t",
            &name,
            "--wait-for",
            text,
            "--timeout",
            "60",
        ]);
        assert!(appeared, "{text:?} never showed: {error}\n{screen}");
    };
    wait_for(IDLE_PROMPT);
    let ok = |args: &[&str]| {
        let (done, out, error) = server.wmux(args);
        assert!(done, "{args:?} failed: {error}");
        out
    };

    ok(&["set-buffer", FIRST]);
    ok(&["set-buffer", "-b", NAMED, SECOND]);
    assert_eq!(
        ok(&["list-buffers", "-F", "#{buffer_name}=#{buffer_sample}"])
            .lines()
            .collect::<Vec<_>>(),
        [format!("{NAMED}={SECOND}"), format!("buffer0={FIRST}")]
    );
    assert_eq!(ok(&["show-buffer", "-b", "buffer0"]), FIRST);

    let target = format!("{name}:0.0");
    ok(&["paste-buffer", "-t", &target, "-b", "buffer0", "-d"]);
    wait_for(FIRST);
    assert_eq!(ok(&["list-buffers", "-F", "#{buffer_name}"]).trim(), NAMED);

    ok(&["delete-buffer", "-b", NAMED]);
    assert!(
        !server.wmux(&["show-buffer"]).0,
        "no buffer is left to show"
    );
}

#[test]
fn run_shell_expands_formats_and_if_shell_picks_a_command_by_the_result() {
    const HOLDS: &str = "exit 0";
    const FAILS: &str = "exit 1";
    const THEN: &str = "set-buffer -b chosen then";
    const OTHERWISE: &str = "set-buffer -b chosen otherwise";
    let server = TestServer::named("run-shell");
    let name = server.start("run-shell", &IDLE_PROGRAM);
    let ok = |args: &[&str]| {
        let (done, out, error) = server.wmux(args);
        assert!(done, "{args:?} failed: {error}");
        out
    };

    let printed = ok(&["run-shell", "-t", &name, "echo #{session_name}"]);
    assert_eq!(
        printed.trim(),
        name,
        "the format was not expanded for the target"
    );
    assert!(
        !server.wmux(&["run-shell", FAILS]).0,
        "a failing command fails run-shell"
    );

    ok(&["if-shell", "-t", &name, HOLDS, THEN, OTHERWISE]);
    assert_eq!(ok(&["show-buffer", "-b", "chosen"]), "then");
    ok(&["if-shell", "-t", &name, FAILS, THEN, OTHERWISE]);
    assert_eq!(ok(&["show-buffer", "-b", "chosen"]), "otherwise");
    ok(&[
        "if-shell",
        "-F",
        "-t",
        &name,
        "#{==:#{session_name},nobody}",
        THEN,
        OTHERWISE,
    ]);
    assert_eq!(ok(&["show-buffer", "-b", "chosen"]), "otherwise");
}

#[cfg(not(windows))]
#[test]
fn a_new_session_runs_the_shell_shell_names() {
    // As tmux's do: WMUX_SHELL first, then SHELL.
    const SHELL: &str = "/bin/sh";
    let server = TestServer::named("shell");
    let name = format!("shell-{}", std::process::id());
    let started = Command::new(wmux_exe())
        .env("SHELL", SHELL)
        .env_remove("WMUX_SHELL")
        .args(["-L", &server.socket, "new-session", "-d", "-s", &name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run wmux new-session");
    assert!(started.success(), "could not start {name}");
    let program = server.describe(&name, "#{pane_start_command}");
    assert!(
        program.contains(SHELL),
        "the session runs {program:?}, not {SHELL}"
    );
}

#[cfg(windows)]
#[test]
fn a_new_session_runs_powershell_whatever_shell_names() {
    // Git Bash and Claude Code set SHELL to bash; wmux's sessions (and `run`)
    // are PowerShell's unless WMUX_SHELL says otherwise. The program is read
    // from the pane, not from a prompt a PowerShell profile may change.
    const POWERSHELLS: [&str; 2] = ["pwsh", "powershell"];
    let server = TestServer::named("noshell");
    let name = format!("noshell-{}", std::process::id());
    let cmd = std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into());
    let started = Command::new(wmux_exe())
        .env("SHELL", &cmd)
        .env_remove("WMUX_SHELL")
        .args(["-L", &server.socket, "new-session", "-d", "-s", &name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run wmux new-session");
    assert!(started.success(), "could not start {name}");
    let program = server
        .describe(&name, "#{pane_start_command}")
        .to_lowercase();
    assert!(
        POWERSHELLS.iter().any(|shell| program.contains(shell)),
        "the session runs {program:?}, not PowerShell"
    );
}

#[test]
fn wait_for_blocks_until_signalled_and_locks_take_turns() {
    const CHANNEL: &str = "built";
    const EARLY: &str = "early";
    const LOCK: &str = "turn";
    const STILL_WAITING: Duration = Duration::from_millis(700);
    const WOKEN_WITHIN: Duration = Duration::from_secs(15);
    let server = TestServer::named("waitfor");
    let _name = server.start("waitfor", &IDLE_PROGRAM);
    let ok = |args: &[&str]| {
        let (done, _, error) = server.wmux(args);
        assert!(done, "{args:?} failed: {error}");
    };
    let waiting = |args: &[&str]| {
        Command::new(wmux_exe())
            .args(["-L", &server.socket])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start wmux wait-for")
    };
    let ends = |child: &mut std::process::Child| {
        let deadline = Instant::now() + WOKEN_WITHIN;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().expect("poll the waiter") {
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        false
    };

    let mut waiter = waiting(&["wait-for", CHANNEL]);
    std::thread::sleep(STILL_WAITING);
    assert!(
        waiter.try_wait().unwrap().is_none(),
        "wait-for returned before the signal"
    );
    ok(&["wait-for", "-S", CHANNEL]);
    assert!(ends(&mut waiter), "the signal did not wake the waiter");

    // A signal no one waited for wakes the next wait at once.
    ok(&["wait-for", "-S", EARLY]);
    ok(&["wait-for", EARLY]);

    ok(&["wait-for", "-L", LOCK]);
    let mut next = waiting(&["wait-for", "-L", LOCK]);
    std::thread::sleep(STILL_WAITING);
    assert!(
        next.try_wait().unwrap().is_none(),
        "the lock was taken twice"
    );
    ok(&["wait-for", "-U", LOCK]);
    assert!(ends(&mut next), "unlocking did not hand the lock on");
    ok(&["wait-for", "-U", LOCK]);
    assert!(
        !server.wmux(&["wait-for", "-U", LOCK]).0,
        "a lock no one holds cannot be let go"
    );
}

/// What `format` expands to for each window of a session.
fn windows(server: &TestServer, name: &str, format: &str) -> Vec<String> {
    let (listed, windows, error) = server.wmux(&["list-windows", "-t", name, "-F", format]);
    assert!(listed, "could not list the windows of {name}: {error}");
    windows.lines().map(str::to_string).collect()
}

const WINDOW_AND_FLAGS: &str = "#{window_index}:#{window_name}#{window_flags}";

#[test]
fn a_session_holds_windows_that_are_opened_selected_renamed_and_killed() {
    let server = TestServer::named("windows");
    let name = server.start("many", &IDLE_PROGRAM);
    let at = |window: &str| format!("{name}:{window}");
    let flags = || windows(&server, &name, WINDOW_AND_FLAGS);

    let (opened, place, error) =
        server.wmux(&["new-window", "-t", &name, "-n", "logs", "-P", IDLE]);
    assert!(opened, "new-window failed: {error}");
    assert_eq!(place, at("1.0"));
    assert_eq!(flags(), idle_named(["0:cmd-", "1:logs*"]));

    // A window opened with -d at an index of its own leaves the current one.
    let (_, id, _) = server.wmux(&[
        "new-window",
        "-d",
        "-t",
        &at("5"),
        "-P",
        "-F",
        "#{window_id}",
        IDLE,
    ]);
    assert_eq!(id, "@2");
    assert_eq!(flags(), idle_named(["0:cmd-", "1:logs*", "5:cmd"]));
    let (opened, _, error) = server.wmux(&["new-window", "-t", &at("5"), IDLE]);
    assert!(!opened);
    assert!(
        error.contains("create window failed: index 5 in use"),
        "unexpected error: {error}"
    );

    assert!(server.wmux(&["select-window", "-t", &at("0")]).0);
    assert_eq!(flags(), idle_named(["0:cmd*", "1:logs-", "5:cmd"]));
    assert!(server.wmux(&["last-window", "-t", &name]).0);
    assert_eq!(flags(), idle_named(["0:cmd-", "1:logs*", "5:cmd"]));
    assert!(server.wmux(&["next-window", "-t", &name]).0);
    assert!(server.wmux(&["next-window", "-t", &name]).0);
    assert_eq!(flags(), idle_named(["0:cmd*", "1:logs", "5:cmd-"]));
    assert!(server.wmux(&["previous-window", "-t", &name]).0);
    assert!(server.wmux(&["rename-window", "-t", &at("5"), "editor"]).0);
    assert_eq!(flags(), idle_named(["0:cmd-", "1:logs", "5:editor*"]));

    // Keys and captures reach the window that is named, shown or not.
    let marker = format!("ONLY-IN-LOGS-{}", std::process::id());
    let typed = format!("echo {marker}");
    assert!(
        server
            .wmux(&["send-keys", "-t", &at("logs"), &typed, "Enter"])
            .0
    );
    let screen_of = |window: &str| server.wmux(&["capture-pane", "-p", "-t", &at(window)]).1;
    let deadline = Instant::now() + Duration::from_secs(20);
    while !screen_of("logs").contains(&marker) {
        assert!(Instant::now() < deadline, "the keys never reached logs");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!screen_of("0").contains(&marker));
    assert!(!screen_of("editor").contains(&marker));

    // The current window goes: the one before it becomes current.
    assert!(server.wmux(&["kill-window", "-t", &at("editor")]).0);
    let deadline = Instant::now() + Duration::from_secs(20);
    while flags().len() != 2 {
        assert!(Instant::now() < deadline, "the window never went away");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(flags(), idle_named(["0:cmd*", "1:logs"]));
    let (stepped, _, error) = server.wmux(&["last-window", "-t", &name]);
    assert!(!stepped);
    assert!(
        error.contains("no last window"),
        "unexpected error: {error}"
    );

    // A session ends with its last window.
    assert!(server.wmux(&["kill-window", "-t", &at("0")]).0);
    assert!(server.wmux(&["kill-window", "-t", &at("logs")]).0);
    server.wait_until_gone(&name);
}

#[test]
fn a_window_has_a_pane_of_its_own_and_goes_when_its_program_ends() {
    let server = TestServer::named("window-life");
    let name = server.start("life", &IDLE_PROGRAM);
    let directory = std::env::temp_dir();
    let directory = directory.to_string_lossy();
    let directory = directory.trim_end_matches(std::path::MAIN_SEPARATOR);

    let (opened, _, error) = server.wmux(&[
        "new-window",
        "-d",
        "-t",
        &name,
        "-n",
        "told",
        "-c",
        directory,
        IDLE,
    ]);
    assert!(opened, "new-window failed: {error}");
    let told = format!("{name}:told");
    let pane = server.describe(&told, "#{pane_id}");
    assert_ne!(pane, server.describe(&format!("{name}:0"), "#{pane_id}"));

    assert!(
        server
            .wmux(&["send-keys", "-t", &told, SHOW_PANE_AND_CD, "Enter"])
            .0
    );
    let expected = format!("PANE={pane}");
    let deadline = Instant::now() + Duration::from_secs(20);
    let screen = loop {
        let screen = server.wmux(&["capture-pane", "-p", "-t", &told]).1;
        if screen.contains(&expected) {
            break screen;
        }
        assert!(Instant::now() < deadline, "never saw {expected}: {screen}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        screen.to_lowercase().contains(&directory.to_lowercase()),
        "not started in {directory}: {screen}"
    );

    // A program that ends takes its window, and only its window.
    assert!(server.wmux(&["send-keys", "-t", &told, "exit", "Enter"]).0);
    let deadline = Instant::now() + Duration::from_secs(20);
    while server.describe(&name, "#{session_windows}") != "1" {
        assert!(Instant::now() < deadline, "the window never went away");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(server.has_session(&name));
}

#[test]
fn an_attached_client_is_shown_the_current_window_and_only_that() {
    let session = start_session_with("follow", &[], &IDLE_PROGRAM);
    let name = session.name.as_str();
    let first_marker = format!("FIRST-{}", std::process::id());
    let second_marker = format!("SECOND-{}", std::process::id());

    let conn = connect(name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    wait_for_screen_text(&rx, IDLE_PROMPT, SHELL_TIMEOUT);

    // A new window takes the client with it.
    let echo = idle_after_echo(&second_marker);
    let (opened, _, error) =
        wmux_command(&["new-window", "-t", name, &echo[0], &echo[1], &echo[2]]);
    assert!(opened, "new-window failed: {error}");
    wait_for_screen_text(&rx, &second_marker, SHELL_TIMEOUT);

    // What the hidden window prints stays out of the client's terminal.
    let first = format!("{name}:0");
    let typed = format!("echo {first_marker}");
    assert!(wmux_command(&["send-keys", "-t", &first, &typed, "Enter"]).0);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !wmux_command(&["capture-pane", "-p", "-t", &first])
        .1
        .contains(&first_marker)
    {
        assert!(Instant::now() < deadline, "the keys never reached {first}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut hidden = terminal_model();
    while let Ok(message) = rx.recv_timeout(Duration::from_millis(500)) {
        if let ServerMsg::Repaint(bytes) | ServerMsg::Output(bytes) = message {
            hidden.process(&bytes);
        }
    }
    assert!(!hidden.screen().contents().contains(&first_marker));

    // Selecting it repaints the client with its screen.
    assert!(wmux_command(&["select-window", "-t", &first]).0);
    let shown = wait_for_screen_text(&rx, &first_marker, SHELL_TIMEOUT);
    assert!(
        !shown.contains(&second_marker),
        "the old window is still shown: {shown}"
    );
}

/// Waits, as `wait_for_screen_text` does, with a terminal the caller keeps:
/// what was drawn before stays on it.
fn watch_until(
    terminal: &mut vt100::Parser,
    rx: &Receiver<ServerMsg>,
    seen: impl Fn(&str) -> bool,
    what: &str,
) -> String {
    let deadline = Instant::now() + SHELL_TIMEOUT;
    loop {
        let contents = terminal.screen().contents();
        if seen(&contents) {
            return contents;
        }
        assert!(
            Instant::now() < deadline,
            "never saw {what}; screen was:\n{contents}"
        );
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(ServerMsg::Repaint(bytes)) | Ok(ServerMsg::Output(bytes)) => {
                terminal.process(&bytes)
            }
            Ok(ServerMsg::Exited(code)) => panic!("session exited early with code {code}"),
            Ok(ServerMsg::Error(msg)) => panic!("server refused: {msg}"),
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!("server closed the connection before {what}; screen was:\n{contents}")
            }
        }
    }
}

/// Each pane of a session's current window, described by `format`.
fn panes(server: &TestServer, name: &str, format: &str) -> Vec<String> {
    let (listed, panes, error) = server.wmux(&["list-panes", "-t", name, "-F", format]);
    assert!(listed, "list-panes failed: {error}");
    panes.lines().map(str::to_string).collect()
}

const PANE_AND_PLACE: &str =
    "#{pane_index} #{pane_id} #{pane_width}x#{pane_height} at #{pane_left},#{pane_top}";
const PANE_AND_ACTIVE: &str = "#{pane_id}#{?pane_active,*,}";

#[test]
fn select_layout_lays_the_panes_out_as_tmux_s_presets() {
    const PANE_AND_SIZE: &str = "#{pane_width}x#{pane_height} at #{pane_left},#{pane_top}";
    let server = TestServer::named("layout");
    // tmux's own default size, so the panes are the sizes tmux gives them.
    let name = server.start("layout", &["-x", "80", "-y", "24", IDLE]);
    for _ in 0..2 {
        let (split, _, error) = server.wmux(&["split-window", "-h", "-d", "-t", &name, IDLE]);
        assert!(split, "split-window failed: {error}");
    }

    let (laid, _, error) = server.wmux(&["select-layout", "-t", &name, "even-vertical"]);
    assert!(laid, "select-layout failed: {error}");
    // 24 rows less two borders, 22, in three.
    assert_eq!(
        panes(&server, &name, PANE_AND_SIZE),
        ["80x8 at 0,0", "80x7 at 0,9", "80x7 at 0,17"]
    );

    // The preset after even-vertical is main-horizontal: the main pane's
    // 24 rows, less the border and the one row the others need at least.
    let (laid, _, error) = server.wmux(&["next-layout", "-t", &name]);
    assert!(laid, "next-layout failed: {error}");
    assert_eq!(
        panes(&server, &name, PANE_AND_SIZE),
        ["80x22 at 0,0", "40x1 at 0,23", "39x1 at 41,23"]
    );

    let (refused, _, _) = server.wmux(&["select-layout", "-t", &name, "sideways"]);
    assert!(!refused, "an unknown layout was accepted");

    assert!(server.wmux(&["kill-session", "-t", &name]).0);
    server.wait_until_gone(&name);
}

#[test]
fn panes_swap_rotate_and_zoom_from_the_command_line() {
    const PANE_ID: &str = "#{pane_id}";
    const WIDTH: &str = "#{pane_width}";
    let server = TestServer::named("swap");
    let name = server.start("swap", &["-x", "80", "-y", "24", IDLE]);
    let first = server.describe(&name, PANE_ID);
    let (split, second, error) = server.wmux(&[
        "split-window",
        "-h",
        "-d",
        "-t",
        &name,
        "-P",
        "-F",
        PANE_ID,
        IDLE,
    ]);
    assert!(split, "split-window failed: {error}");
    let second = second.trim().to_string();
    let order = |server: &TestServer| panes(server, &name, PANE_ID);
    assert_eq!(order(&server), [first.clone(), second.clone()]);

    // The first pane trades places with the one after it, and takes its size.
    let widths = panes(&server, &name, WIDTH);
    let (swapped, _, error) = server.wmux(&["swap-pane", "-D", "-t", &first]);
    assert!(swapped, "swap-pane failed: {error}");
    assert_eq!(order(&server), [second.clone(), first.clone()]);
    assert_eq!(panes(&server, &name, WIDTH), widths);

    // Rotating moves every pane a place, the first to the last.
    let (rotated, _, error) = server.wmux(&["rotate-window", "-t", &name]);
    assert!(rotated, "rotate-window failed: {error}");
    assert_eq!(order(&server), [first.clone(), second.clone()]);

    // Zoomed, the pane has every column; again, and it has its own.
    let whole = "80";
    let (zoomed, _, error) = server.wmux(&["resize-pane", "-Z", "-t", &first]);
    assert!(zoomed, "resize-pane -Z failed: {error}");
    assert_eq!(server.describe(&first, WIDTH), whole);
    let (unzoomed, _, error) = server.wmux(&["resize-pane", "-Z", "-t", &first]);
    assert!(unzoomed, "resize-pane -Z failed: {error}");
    assert_eq!(server.describe(&first, WIDTH), widths[0]);

    assert!(server.wmux(&["kill-session", "-t", &name]).0);
    server.wait_until_gone(&name);
}

#[test]
fn a_window_is_split_into_panes_that_are_selected_and_killed() {
    let server = TestServer::named("panes");
    // tmux's own default size, so the panes are the sizes tmux gives them.
    let name = server.start("split", &["-x", "80", "-y", "24", IDLE]);
    let first = server.describe(&name, "#{pane_id}");
    assert_eq!(
        server.describe(&name, "#{pane_width}x#{pane_height}"),
        "80x24"
    );

    // Beside the first: tmux's halves of 80 columns and the line between.
    let (split, second, error) = server.wmux(&[
        "split-window",
        "-h",
        "-t",
        &name,
        "-P",
        "-F",
        "#{pane_id}",
        IDLE,
    ]);
    assert!(split, "split-window failed: {error}");
    let second = second.trim().to_string();
    assert_eq!(
        panes(&server, &name, PANE_AND_PLACE),
        [
            format!("0 {first} 40x24 at 0,0"),
            format!("1 {second} 39x24 at 41,0")
        ]
    );

    // Below the second, which stays the active one.
    let (split, third, error) = server.wmux(&[
        "split-window",
        "-v",
        "-d",
        "-t",
        &second,
        "-P",
        "-F",
        "#{pane_id}",
        IDLE,
    ]);
    assert!(split, "split-window failed: {error}");
    let third = third.trim().to_string();
    assert_eq!(
        panes(&server, &name, PANE_AND_PLACE),
        [
            format!("0 {first} 40x24 at 0,0"),
            format!("1 {second} 39x12 at 41,0"),
            format!("2 {third} 39x11 at 41,13")
        ]
    );
    let active = || panes(&server, &name, PANE_AND_ACTIVE);
    let marked = |pane: &String| format!("{pane}*");
    assert_eq!(active(), [first.clone(), marked(&second), third.clone()]);

    // By direction, by index, and back to the one before.
    assert!(server.wmux(&["select-pane", "-L", "-t", &name]).0);
    assert_eq!(active(), [marked(&first), second.clone(), third.clone()]);
    assert!(server.wmux(&["select-pane", "-t", &format!("{name}:.2")]).0);
    assert_eq!(active(), [first.clone(), second.clone(), marked(&third)]);
    assert!(server.wmux(&["last-pane", "-t", &name]).0);
    assert_eq!(active(), [marked(&first), second.clone(), third.clone()]);
    // Of the two panes to the right, the one that was active last.
    assert!(server.wmux(&["select-pane", "-R", "-t", &name]).0);
    assert_eq!(active(), [first.clone(), second.clone(), marked(&third)]);

    // Each pane is a program of its own, told which pane it is.
    assert!(
        server
            .wmux(&["send-keys", "-t", &third, SHOW_PANE, "Enter"])
            .0
    );
    let expected = format!("PANE={third}");
    let screen_of = |pane: &str| server.wmux(&["capture-pane", "-p", "-t", pane]).1;
    let deadline = Instant::now() + Duration::from_secs(20);
    while !screen_of(&third).contains(&expected) {
        assert!(Instant::now() < deadline, "the keys never reached {third}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!screen_of(&first).contains(&expected));
    assert!(!screen_of(&second).contains(&expected));

    // A killed pane leaves its space to the one before it.
    assert!(server.wmux(&["kill-pane", "-t", &third]).0);
    let deadline = Instant::now() + Duration::from_secs(20);
    while panes(&server, &name, PANE_AND_PLACE).len() != 2 {
        assert!(Instant::now() < deadline, "the pane never went away");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        panes(&server, &name, PANE_AND_PLACE),
        [
            format!("0 {first} 40x24 at 0,0"),
            format!("1 {second} 39x24 at 41,0")
        ]
    );

    // So does one whose program ends; the window is the last pane's again.
    assert!(
        server
            .wmux(&["send-keys", "-t", &second, "exit", "Enter"])
            .0
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while panes(&server, &name, PANE_AND_PLACE).len() != 1 {
        assert!(Instant::now() < deadline, "the pane never went away");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        panes(&server, &name, PANE_AND_PLACE),
        [format!("0 {first} 80x24 at 0,0")]
    );
    let (stepped, _, error) = server.wmux(&["last-pane", "-t", &name]);
    assert!(!stepped);
    assert!(error.contains("no last pane"), "unexpected error: {error}");

    // A window ends with its last pane, and the session with its window.
    assert!(server.wmux(&["kill-pane", "-t", &first]).0);
    server.wait_until_gone(&name);
}

#[test]
fn an_attached_client_is_shown_every_pane_in_its_place() {
    const BORDER: char = '│';
    /// Where tmux puts the second of two panes side by side in 80 columns.
    const RIGHT_PANE_LEFT: usize = 41;
    let session = start_session_with("beside", &[], &IDLE_PROGRAM);
    let name = session.name.as_str();
    let left_marker = format!("LEFT-{}", std::process::id());
    let right_marker = format!("RIGHT-{}", std::process::id());
    let alone_marker = format!("ALONE-{}", std::process::id());
    // The column a line of the screen has `text` at, counted in characters.
    let column_of = |screen: &str, text: &str| {
        let line = screen
            .lines()
            .find(|line| line.contains(text))
            .unwrap_or_else(|| panic!("{text} is not on screen:\n{screen}"));
        line.chars()
            .count()
            .saturating_sub(line[line.find(text).unwrap()..].chars().count())
    };

    let conn = connect(name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut terminal = terminal_model();
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(IDLE_PROMPT),
        "a prompt",
    );

    // The new pane's program draws to the right of the line, the first
    // pane's to the left of it.
    let echo = idle_after_echo(&right_marker);
    let (split, _, error) = wmux_command(&[
        "split-window",
        "-h",
        "-t",
        name,
        &echo[0],
        &echo[1],
        &echo[2],
    ]);
    assert!(split, "split-window failed: {error}");
    let screen = watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(&right_marker) && screen.contains(BORDER),
        "the new pane",
    );
    assert!(
        column_of(&screen, &right_marker) >= RIGHT_PANE_LEFT,
        "{screen}"
    );

    let first = format!("{name}:.0");
    let typed = format!("echo {left_marker}");
    assert!(wmux_command(&["send-keys", "-t", &first, &typed, "Enter"]).0);
    let screen = watch_until(
        &mut terminal,
        &rx,
        |screen| screen.matches(&left_marker).count() == 2,
        "the first pane's output",
    );
    assert!(
        column_of(&screen, &left_marker) < RIGHT_PANE_LEFT - 1,
        "{screen}"
    );
    assert!(screen.contains(&right_marker), "{screen}");

    // What is typed goes to the active pane: the new one.
    ClientMsg::Input(b"echo TYPED-HERE\r".to_vec())
        .write_to(&mut &*conn)
        .expect("send input");
    let screen = watch_until(
        &mut terminal,
        &rx,
        // The echo and the output; keys that arrive before the shell reads
        // them are echoed once more, by the terminal.
        |screen| screen.matches("TYPED-HERE").count() >= 2,
        "what was typed",
    );
    assert!(
        column_of(&screen, "TYPED-HERE") >= RIGHT_PANE_LEFT,
        "{screen}"
    );

    // With the other pane gone the first has the terminal to itself.
    assert!(wmux_command(&["kill-pane", "-t", &format!("{name}:.1")]).0);
    let typed = format!("echo {alone_marker}");
    watch_until(
        &mut terminal,
        &rx,
        |screen| !screen.contains(BORDER),
        "the line to go",
    );
    assert!(wmux_command(&["send-keys", "-t", name, &typed, "Enter"]).0);
    let screen = watch_until(
        &mut terminal,
        &rx,
        |screen| screen.matches(&alone_marker).count() == 2,
        "the pane alone",
    );
    assert!(!screen.contains(BORDER), "{screen}");
    assert!(screen.contains(&left_marker), "{screen}");
}

#[test]
fn the_prefix_shows_what_the_next_key_does_and_esc_puts_it_away() {
    const PREFIX: u8 = 0x02;
    const ESCAPE: u8 = 0x1b;
    // Drawn with its key marked: the C of "&Create window" in another colour.
    const HINT: &str = "reate window";
    const SET_OF_KEYS: &str = "Preset layout";
    let session = start_session_with("hints", &[], &IDLE_PROGRAM);
    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut terminal = terminal_model();
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(IDLE_PROMPT),
        "a prompt",
    );

    ClientMsg::Input(vec![PREFIX])
        .write_to(&mut &*conn)
        .expect("send the prefix");
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(HINT) && screen.contains(SET_OF_KEYS),
        "the menu of what the prefix waits for",
    );

    ClientMsg::Input(vec![ESCAPE])
        .write_to(&mut &*conn)
        .expect("send Esc");
    watch_until(
        &mut terminal,
        &rx,
        |screen| !screen.contains(HINT),
        "the menu put away",
    );
}

#[test]
fn a_tmux_conf_moves_the_prefix_and_binds_keys_the_menu_shows() {
    const PREFIX: u8 = 0x01; // C-a, as the file sets it
    const BOUND_KEY: &[u8] = b"|";
    const BORDER: char = '│';
    // The file's binding, at the top of the menu: its key, then its command.
    const YOUR_BINDING: &str = "split-window -h";
    const SENT_PREFIX: &str = "C-a Send the prefix";
    let config = std::env::temp_dir().join(format!("wmux-e2e-{}.conf", std::process::id()));
    std::fs::write(
        &config,
        "# as a tmux user writes it\nset -g prefix C-a\nunbind C-b\nbind | split-window -h \\; select-pane -L\nunbind %\n",
    )
    .expect("write the configuration file");
    let config_path = config.display().to_string();
    let session = start_session_in("conf", &[("WMUX_CONFIG", &config_path)], &[], &IDLE_PROGRAM);
    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut terminal = terminal_model();
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(IDLE_PROMPT),
        "a prompt",
    );

    ClientMsg::Input(vec![PREFIX])
        .write_to(&mut &*conn)
        .expect("send the new prefix");
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(YOUR_BINDING) && screen.contains(SENT_PREFIX),
        "the menu with the file's binding and its prefix",
    );

    ClientMsg::Input(BOUND_KEY.to_vec())
        .write_to(&mut &*conn)
        .expect("send the bound key");
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(BORDER),
        "the window split side by side",
    );
    let _ = std::fs::remove_file(&config);
}

#[test]
fn status_options_move_the_status_line_to_the_top_and_turn_it_off() {
    let place = |options: &str, tag: &str, check: &dyn Fn(&str) -> bool, what: &str| {
        let config =
            std::env::temp_dir().join(format!("wmux-e2e-{tag}-{}.conf", std::process::id()));
        std::fs::write(&config, options).expect("write the configuration file");
        let config_path = config.display().to_string();
        let session = start_session_in(tag, &[("WMUX_CONFIG", &config_path)], &[], &IDLE_PROGRAM);
        let conn = connect(&session.name);
        let rx = spawn_reader(conn.clone());
        ClientMsg::Attach {
            cols: COLS,
            rows: ROWS,
        }
        .write_to(&mut &*conn)
        .expect("send attach");
        let mut terminal = terminal_model();
        let status = format!("[{}]", session.name);
        watch_until(
            &mut terminal,
            &rx,
            |screen| screen.contains(IDLE_PROMPT) && check_status(screen, &status, check),
            what,
        );
        let _ = std::fs::remove_file(&config);
    };
    fn check_status(screen: &str, status: &str, check: &dyn Fn(&str) -> bool) -> bool {
        check(&screen.replace(status, "STATUS"))
    }

    place(
        "set -g status-position top\n",
        "stop",
        &|screen| {
            screen
                .lines()
                .next()
                .is_some_and(|top| top.starts_with("STATUS"))
        },
        "the status line on the top row",
    );
    place(
        "set -g status-left '<#{session_id}:#{window_index}>'\nset -g status-right 'R=#{pane_index} %%'\n",
        "sfmt",
        &|screen| screen.contains("<$") && screen.contains(":0>") && screen.contains("R=0 %"),
        "status-left and status-right expanded",
    );
    place(
        "set -g status off\n",
        "soff",
        &|screen| !screen.contains("STATUS"),
        "no status line",
    );
}

#[test]
fn display_message_and_run_shell_output_show_on_the_status_line() {
    const PREFIX: u8 = 0x02;
    const RUN: u8 = b'M';
    const SHOWN_FOR_MILLISECONDS: &str = "60000";
    const GREETING: &str = "hello-";
    const RAN: &str = "ran-";
    let config = std::env::temp_dir().join(format!("wmux-e2e-dmsg-{}.conf", std::process::id()));
    std::fs::write(
        &config,
        // echo, which every default shell has: pwsh, cmd, sh.
        format!("bind-key M run-shell \"echo {RAN}#{{pane_id}}\"\n"),
    )
    .expect("write the configuration file");
    let config_path = config.display().to_string();
    let session = start_session_in("dmsg", &[("WMUX_CONFIG", &config_path)], &[], &IDLE_PROGRAM);
    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut terminal = terminal_model();
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(IDLE_PROMPT),
        "a prompt",
    );

    let greeting = format!("{GREETING}#{{session_id}}");
    let (shown, _, error) = wmux_command(&[
        "display-message",
        "-t",
        &session.name,
        "-d",
        SHOWN_FOR_MILLISECONDS,
        &greeting,
    ]);
    assert!(shown, "display-message failed: {error}");
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(&format!("{GREETING}$")),
        "the message on the status line",
    );

    ClientMsg::Input(vec![PREFIX, RUN])
        .write_to(&mut &*conn)
        .expect("type the binding");
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(&format!("{RAN}%")),
        "run-shell's output on the status line",
    );
    let _ = std::fs::remove_file(&config);
}

#[test]
fn prefix_x_asks_before_it_kills_the_pane() {
    const PREFIX: u8 = 0x02;
    const SPLIT: u8 = b'%';
    const KILL: u8 = b'x';
    const NO: u8 = b'n';
    const YES: u8 = b'y';
    const BORDER: char = '│';
    const QUESTION: &str = "Kill pane %";
    let session = start_session_with("confirm", &[], &IDLE_PROGRAM);
    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut terminal = terminal_model();
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(IDLE_PROMPT),
        "a prompt",
    );
    let typed = |bytes: &[u8]| {
        ClientMsg::Input(bytes.to_vec())
            .write_to(&mut &*conn)
            .expect("type");
    };

    typed(&[PREFIX]);
    typed(&[SPLIT]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(BORDER),
        "two panes",
    );

    typed(&[PREFIX]);
    typed(&[KILL]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(QUESTION),
        "the question",
    );
    typed(&[NO]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| !screen.contains(QUESTION) && screen.contains(BORDER),
        "no: both panes left",
    );

    typed(&[PREFIX]);
    typed(&[KILL]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(QUESTION),
        "the question again",
    );
    typed(&[YES]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| !screen.contains(QUESTION) && !screen.contains(BORDER),
        "yes: one pane left",
    );
}

#[test]
fn prefix_bracket_enters_copy_mode_and_q_leaves_it() {
    const PREFIX: u8 = 0x02;
    const COPY_MODE: u8 = b'[';
    const UP: u8 = b'k';
    const LEAVE: u8 = b'q';
    // Copy mode's position at the pane's top right: rows back / history rows.
    const POSITION_START: &str = "[0/";
    const TYPED: &str = "zqwk";
    let session = start_session_with("copy", &[], &IDLE_PROGRAM);
    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut terminal = terminal_model();
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(IDLE_PROMPT),
        "a prompt",
    );
    let typed = |bytes: &[u8]| {
        ClientMsg::Input(bytes.to_vec())
            .write_to(&mut &*conn)
            .expect("type");
    };

    typed(&[PREFIX]);
    typed(&[COPY_MODE]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(POSITION_START),
        "copy mode's position",
    );

    // Keys move the cursor; none of them reaches the program.
    typed(&[UP]);
    typed(&[LEAVE]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| !screen.contains(POSITION_START),
        "copy mode left",
    );
    typed(TYPED.as_bytes());
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(TYPED) && !screen.contains("kq"),
        "the typing reaches the program, and the copy-mode keys did not",
    );
}

#[test]
fn prefix_close_bracket_pastes_what_copy_mode_copied() {
    const PREFIX: u8 = 0x02;
    const COPY_MODE: u8 = b'[';
    const PASTE: u8 = b']';
    // Copy mode: the start of the line, select, the end of the line, copy.
    const COPY_THE_LINE: &str = "0v$y";
    const POSITION_START: &str = "[0/";
    const TYPED: &str = "zqwk";
    let session = start_session_with("paste", &[], &IDLE_PROGRAM);
    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut terminal = terminal_model();
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(IDLE_PROMPT),
        "a prompt",
    );
    let typed = |bytes: &[u8]| {
        ClientMsg::Input(bytes.to_vec())
            .write_to(&mut &*conn)
            .expect("type");
    };
    typed(TYPED.as_bytes());
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(TYPED),
        "the typing",
    );

    typed(&[PREFIX]);
    typed(&[COPY_MODE]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(POSITION_START),
        "copy mode's position",
    );
    typed(COPY_THE_LINE.as_bytes());
    watch_until(
        &mut terminal,
        &rx,
        |screen| !screen.contains(POSITION_START),
        "copy mode left by the copy",
    );
    typed(&[PREFIX]);
    typed(&[PASTE]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.matches(TYPED).count() > 1,
        "the copied line pasted after the typing",
    );
}

#[test]
fn prefix_q_numbers_the_panes_and_a_number_makes_its_pane_active() {
    const PREFIX: u8 = 0x02;
    const SPLIT: u8 = b'%';
    const NUMBERS: u8 = b'q';
    const FIRST_PANE: u8 = b'0';
    const BORDER: char = '│';
    // The large digits' block glyphs.
    const GLYPH: char = '█';
    const TYPED: &str = "zqwk";
    // Long enough that a busy machine still finds the numbers up when the key comes.
    const SHOWN_FOR: &str = "set -g display-panes-time 30000\n";
    let config = std::env::temp_dir().join(format!("wmux-e2e-numbers-{}.conf", std::process::id()));
    std::fs::write(&config, SHOWN_FOR).expect("write the configuration file");
    let config_path = config.display().to_string();
    let session = start_session_in(
        "numbers",
        &[("WMUX_CONFIG", &config_path)],
        &[],
        &IDLE_PROGRAM,
    );
    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut terminal = terminal_model();
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(IDLE_PROMPT),
        "a prompt",
    );
    let typed = |bytes: &[u8]| {
        ClientMsg::Input(bytes.to_vec())
            .write_to(&mut &*conn)
            .expect("type");
    };

    // The new pane, at the right, is active after the split.
    typed(&[PREFIX]);
    typed(&[SPLIT]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(BORDER),
        "two panes",
    );

    typed(&[PREFIX]);
    typed(&[NUMBERS]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(GLYPH),
        "the pane numbers",
    );
    typed(&[FIRST_PANE]);
    watch_until(
        &mut terminal,
        &rx,
        |screen| !screen.contains(GLYPH),
        "the numbers put away",
    );

    // What is typed now goes to the first pane: left of the border.
    typed(TYPED.as_bytes());
    watch_until(
        &mut terminal,
        &rx,
        |screen| {
            screen.lines().any(|line| {
                matches!((line.find(TYPED), line.find(BORDER)), (Some(text), Some(border)) if text < border)
            })
        },
        "the typing in the first pane",
    );
    let _ = std::fs::remove_file(&config);
}

#[test]
fn a_right_click_opens_tmux_s_pane_menu_whose_keys_run_it() {
    const BORDER: char = '│';
    const ENTRY: &str = "ertical split";
    // SGR mouse reports: the right button pressed and let go inside the pane.
    const RIGHT_PRESS: &[u8] = b"\x1b[<2;10;5M";
    const RIGHT_RELEASE: &[u8] = b"\x1b[<2;10;5m";
    let session = start_session_with("panemenu", &[], &IDLE_PROGRAM);
    let conn = connect(&session.name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut terminal = terminal_model();
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(IDLE_PROMPT),
        "a prompt",
    );

    // No terminal answers for the clipboard here: the menu comes without Paste.
    ClientMsg::Input([RIGHT_PRESS, RIGHT_RELEASE].concat())
        .write_to(&mut &*conn)
        .expect("send the right click");
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(ENTRY),
        "the pane menu",
    );

    ClientMsg::Input(b"v".to_vec())
        .write_to(&mut &*conn)
        .expect("send v");
    watch_until(
        &mut terminal,
        &rx,
        |screen| !screen.contains(ENTRY) && screen.contains('─') && !screen.contains(BORDER),
        "the pane split one above the other",
    );
}

#[test]
fn the_prefix_and_z_zoom_the_active_pane_to_the_whole_window_and_back() {
    const BORDER: char = '│';
    const PREFIX: u8 = 0x02;
    let session = start_session_with("zoom", &[], &IDLE_PROGRAM);
    let name = session.name.as_str();
    let conn = connect(name);
    let rx = spawn_reader(conn.clone());
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &*conn)
    .expect("send attach");
    let mut terminal = terminal_model();
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(IDLE_PROMPT),
        "a prompt",
    );
    let (split, _, error) = wmux_command(&["split-window", "-h", "-t", name]);
    assert!(split, "split-window failed: {error}");
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(BORDER),
        "the line between the panes",
    );
    let active_width = || {
        let (ok, width, error) =
            wmux_command(&["display-message", "-p", "-t", name, "#{pane_width}"]);
        assert!(ok, "display-message failed: {error}");
        width.trim().parse::<u16>().expect("a width")
    };
    let wait_until = |done: &dyn Fn() -> bool, what: &str| {
        let deadline = Instant::now() + SHELL_TIMEOUT;
        while !done() {
            assert!(Instant::now() < deadline, "never saw {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let split_width = active_width();
    assert!(split_width < COLS, "{split_width}");

    let zoom = [PREFIX, b'z'];
    ClientMsg::Input(zoom.to_vec())
        .write_to(&mut &*conn)
        .expect("send prefix z");
    watch_until(
        &mut terminal,
        &rx,
        |screen| !screen.contains(BORDER),
        "the zoomed pane alone",
    );
    wait_until(
        &|| active_width() == COLS,
        "the zoomed pane to have every column",
    );

    ClientMsg::Input(zoom.to_vec())
        .write_to(&mut &*conn)
        .expect("send prefix z again");
    watch_until(
        &mut terminal,
        &rx,
        |screen| screen.contains(BORDER),
        "the panes again",
    );
    wait_until(
        &|| active_width() == split_width,
        "the pane's own width back",
    );
}

/// winget validates an installed command-line tool by running it with no
/// arguments, and fails the package on a non-zero exit.
#[test]
fn bare_wmux_prints_its_usage_and_succeeds() {
    let usage_heading = "Usage:";
    let output = Command::new(wmux_exe())
        .stdin(Stdio::null())
        .output()
        .expect("failed to run wmux");

    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "exit status {}", output.status);
    assert!(printed.contains(usage_heading), "stdout: {printed}");
}
