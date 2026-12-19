//! A console handed over by Windows ends up in the server, with every other
//! session. OpenConsole is stood in for by a program whose input and output
//! are pipes, which is all a handed-off pseudoconsole is to wmux.
//!
//! In a test binary of its own: the handoff reaches the server this process
//! is pointed at, and that is set for the whole process.
#![cfg(windows)]

use std::os::windows::io::OwnedHandle;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use wmux::handoff::Handoff;
use wmux::session;

/// Runs a wmux command against the server this test uses.
fn wmux_command(arguments: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_wmux"))
        .args(arguments)
        .env_remove(session::SESSION_ENV)
        .stdin(Stdio::null())
        .output()
        .expect("failed to run wmux");
    let text = if output.status.success() {
        &output.stdout
    } else {
        &output.stderr
    };
    (
        output.status.success(),
        String::from_utf8_lossy(text).trim().to_string(),
    )
}

/// The server, ended with the test however the test ends.
struct ServerProcess(std::process::Child);

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Keeps a stand-in program from getting a console of its own, which Windows
/// would hand to whatever the default terminal is on the machine.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn pipe() -> (OwnedHandle, OwnedHandle) {
    wmux::handoff::anonymous_pipe().expect("create a pipe")
}

#[test]
fn a_handed_off_console_becomes_a_session_of_the_server() {
    let socket = format!("e2e-adopt-{}", std::process::id());
    std::env::set_var(session::SOCKET_ENV, &socket);
    // Started here, as the process Windows hands a console to would: asking
    // the library to start it would run this test binary as the server.
    let _server = ServerProcess(
        Command::new(env!("CARGO_BIN_EXE_wmux"))
            .arg("server")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the server"),
    );
    let listening = Instant::now() + Duration::from_secs(30);
    while !session::Server::from_environment()
        .running()
        .expect("list the pipes")
    {
        assert!(Instant::now() < listening, "the server never listened");
        std::thread::sleep(Duration::from_millis(25));
    }
    let exit_code = 3;
    let marker = format!("ADOPTED-{}", std::process::id());
    let (their_input, our_input) = pipe();
    let (our_output, their_output) = pipe();
    let (_signal_reader, signal) = pipe();
    let (reference, _reference_peer) = pipe();

    let mut program = Command::new("cmd.exe");
    program
        .args(["/d", "/c", &format!("echo {marker}& exit {exit_code}")])
        .stdin(Stdio::from(their_input))
        .stdout(Stdio::from(their_output))
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let child = program.spawn().expect("start the program");
    // The program holds the only other ends of its pipes from here on.
    drop(program);
    let server_stand_in = Command::new("cmd.exe")
        .args(["/d", "/c", "exit 0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .expect("start a process to stand in for the console host");

    let handoff = Handoff {
        input: our_input,
        output: our_output,
        signal,
        reference,
        server: server_stand_in.into(),
        client: child.into(),
        image: r"C:\Windows\System32\cmd.exe".to_string(),
        title: String::new(),
    };
    let name = handoff
        .lend_to_server()
        .expect("the server takes the console");
    drop(handoff);

    // The program failed, so its session is kept, with what it printed.
    let state_format = "#{pane_dead} #{pane_dead_status}";
    let kept = format!("1 {exit_code}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (found, state) = wmux_command(&["display-message", "-p", "-t", &name, state_format]);
        if found && state == kept {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "session {name} never reported the exit: {state}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let (_, screen) = wmux_command(&["capture-pane", "-p", "-t", &name]);
    assert!(screen.contains(&marker), "the screen was:\n{screen}");
    let (_, ids) = wmux_command(&["display-message", "-p", "-t", &name, "#{session_id} #{pid}"]);
    assert!(
        ids.starts_with("$0 ") && !ids.ends_with(&format!(" {}", std::process::id())),
        "the session should be the first of a server that is another process: {ids}"
    );

    assert!(wmux_command(&["kill-server"]).0);
}
