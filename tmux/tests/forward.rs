//! tmux.exe starts the wmux.exe beside it: arguments in, exit code out.
//! A copy of cmd.exe stands in for wmux.exe, as a program whose exit code
//! and output follow its arguments.

use std::path::PathBuf;
use std::process::Command;

/// A directory holding this build's tmux.exe and, if asked, cmd.exe named wmux.exe.
fn beside(name: &str, with_wmux: bool) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("wmux-tmux-test-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_tmux"), directory.join("tmux.exe")).unwrap();
    if with_wmux {
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        std::fs::copy(
            PathBuf::from(system).join(r"System32\cmd.exe"),
            directory.join("wmux.exe"),
        )
        .unwrap();
    }
    directory
}

#[test]
fn the_arguments_reach_wmux_and_its_exit_code_comes_back() {
    const EXIT_CODE: i32 = 7;
    let directory = beside("exit", true);

    let status = Command::new(directory.join("tmux.exe"))
        .args(["/d", "/c", &format!("exit {EXIT_CODE}")])
        .status()
        .unwrap();

    assert_eq!(Some(EXIT_CODE), status.code());
    std::fs::remove_dir_all(directory).ok();
}

#[test]
fn wmux_writes_to_the_same_output() {
    const WORD: &str = "forwarded";
    let directory = beside("output", true);

    let output = Command::new(directory.join("tmux.exe"))
        .args(["/d", "/c", "echo", WORD])
        .output()
        .unwrap();

    assert_eq!(WORD, String::from_utf8_lossy(&output.stdout).trim());
    std::fs::remove_dir_all(directory).ok();
}

#[test]
fn without_wmux_beside_it_it_says_so_and_fails() {
    const FAILURE: i32 = 1;
    let directory = beside("missing", false);

    let output = Command::new(directory.join("tmux.exe")).output().unwrap();

    assert_eq!(Some(FAILURE), output.status.code());
    assert!(String::from_utf8_lossy(&output.stderr).contains("wmux.exe"));
    std::fs::remove_dir_all(directory).ok();
}
