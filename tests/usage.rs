//! wmux run with no command, the way winget's validation runs an installed
//! command-line tool: it explains itself and succeeds.

use std::process::{Command, Stdio};

#[test]
fn bare_wmux_prints_its_usage_and_succeeds() {
    let usage_heading = "Usage:";
    let output = Command::new(env!("CARGO_BIN_EXE_wmux"))
        .stdin(Stdio::null())
        .output()
        .expect("failed to run wmux");

    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "exit status {}", output.status);
    assert!(printed.contains(usage_heading), "stdout: {printed}");
}
