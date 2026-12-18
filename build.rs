//! Embeds a Windows version resource and application manifest.
//!
//! An unsigned executable carrying no version information at all is a strong
//! signal to antivirus machine-learning classifiers. wmux additionally does
//! several things that look like a remote access trojan from the outside — it
//! spawns detached console-less processes, opens named pipes, manipulates
//! console handles, and writes keystrokes into a pseudo-terminal — so it needs
//! every legitimacy signal it can get. Version 0.3.1 was detected as
//! `Trojan:Win32/Wacatac.B!ml`, which blocked both Smart App Control and the
//! winget submission.
//!
//! This does not replace code signing, which is the real fix. It removes the
//! easiest thing to hold against the binary.

#[path = "build/commands.rs"]
mod commands;

fn main() {
    // tmux's commands, generated from their spec (src/commands.rs).
    println!("cargo:rerun-if-changed=src/commands.spec");
    println!("cargo:rerun-if-changed=build/commands.rs");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    if let Err(why) = commands::write(
        std::path::Path::new("src/commands.spec"),
        &out.join("commands.rs"),
    ) {
        panic!("{why}");
    }
    println!("cargo:rerun-if-changed=build.rs");

    // Only the release workflow sets this: it selects the released wmux's
    // terminal class (`src/handoff.rs`).
    println!("cargo:rustc-check-cfg=cfg(wmux_release)");
    println!("cargo:rerun-if-env-changed=WMUX_RELEASE_BUILD");
    if std::env::var_os("WMUX_RELEASE_BUILD").is_some() {
        println!("cargo:rustc-cfg=wmux_release");
    }

    // A build that installs like a release but is not one (a local build of
    // main, scripts/Install-WmuxHead.ps1) still says so in its version.
    println!("cargo:rustc-check-cfg=cfg(wmux_published)");
    println!("cargo:rerun-if-env-changed=GITHUB_ACTIONS");
    let in_ci = std::env::var("GITHUB_ACTIONS").is_ok_and(|value| value == "true");
    if std::env::var_os("WMUX_RELEASE_BUILD").is_some() && in_ci {
        println!("cargo:rustc-cfg=wmux_published");
    }
    println!("cargo:rustc-env=WMUX_BUILD_TAG={}", build_tag());

    // Only meaningful on Windows targets; the resource compiler does not exist
    // elsewhere.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_resources();
    }

    if let Err(error) = publish_panes() {
        // CI sets this: a release without the library cannot draw a terminal.
        if std::env::var_os("WMUX_REQUIRE_PANES").is_some() {
            panic!("could not build wmux-panes: {error}");
        }
        println!("cargo:warning=could not build wmux-panes: {error}");
        println!("cargo:warning=wmux will build, but cannot attach a terminal");
    }
}

/// The version resource and the application manifest, and the stack size
/// Windows gives the main thread.
fn embed_windows_resources() {
    // The command line parser builds every subcommand's arguments in one
    // frame, which unoptimised no longer fits the megabyte Windows gives a
    // main thread. Eight is what Linux gives one.
    println!("cargo:rustc-link-arg-bins=/STACK:8388608");

    let mut resource = winresource::WindowsResource::new();
    resource.set("ProductName", "wmux");
    resource.set(
        "FileDescription",
        "Terminal session persistence for Windows",
    );
    resource.set("CompanyName", "Shoji Labs");
    resource.set(
        "LegalCopyright",
        "Copyright (c) 2026 Shoji Labs. MIT licensed.",
    );
    resource.set("OriginalFilename", "wmux.exe");
    resource.set("InternalName", "wmux");
    resource.set("Comments", "https://github.com/shoji-labs/wmux");

    // Declaring asInvoker states plainly that wmux never wants elevation, and
    // marks it long-path aware so deep session paths behave.
    //
    // consoleAllocationPolicy=detached (Windows 11 24H2+): started without a
    // parent console, wmux gets none. COM starts `wmux com-server` exactly
    // that way, and with wmux as the default terminal a console of its own
    // would be handed off to wmux, which cannot answer until it has started:
    // a deadlock. Run from a terminal, wmux still inherits that console, and
    // CREATE_NEW_CONSOLE still gives the children that ask for one a console.
    resource.set_manifest(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
      <consoleAllocationPolicy xmlns="http://schemas.microsoft.com/SMI/2024/WindowsSettings">detached</consoleAllocationPolicy>
    </windowsSettings>
  </application>
</assembly>
"#,
    );

    // A missing resource compiler must not break the build for contributors
    // without the Windows SDK. CI has it, and the release binary is built
    // there, so a local build simply goes without the metadata.
    if let Err(error) = resource.compile() {
        println!("cargo:warning=could not embed the version resource: {error}");
        println!("cargo:warning=the binary will build, but without version metadata");
    }
}

/// What an unpublished build adds to its version: the commit, the machine
/// and the profile, as in `f9029b-x64rel`.
fn build_tag() -> String {
    // Six hex digits name a commit of this repository unambiguously.
    const COMMIT_DIGITS: &str = "--short=6";
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    // A commit moves HEAD, or the branch HEAD names.
    if let Some(watched) = git(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo:rerun-if-changed={watched}");
    }
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        if let Some(watched) = git(&["rev-parse", "--git-path", &branch]) {
            println!("cargo:rerun-if-changed={watched}");
        }
    }
    let commit = git(&["rev-parse", COMMIT_DIGITS, "HEAD"]).unwrap_or_else(|| "nogit".into());
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => "x64".to_string(),
        Ok("aarch64") => "arm64".to_string(),
        Ok(other) => other.to_string(),
        Err(_) => "unknown".to_string(),
    };
    let profile = match std::env::var("PROFILE").as_deref() {
        Ok("release") => "rel",
        _ => "dbg",
    };
    format!("{commit}-{arch}{profile}")
}

/// Compiles `panes/` (the server's ShojiTty UI, .NET) ahead of time into a
/// shared library (`wmux-panes.dll`, `.dylib` or `.so`) and puts it beside
/// the executable, where the server looks for it (`src/server_ui.rs`).
fn publish_panes() -> Result<(), String> {
    use std::path::{Path, PathBuf};

    let variable = |name: &str| std::env::var(name).map_err(|_| format!("{name} is not set"));
    // .NET's name for the system, and NativeAOT's suffix for a shared
    // library there (it adds no `lib` prefix).
    let (system, suffix) = match variable("CARGO_CFG_TARGET_OS")?.as_str() {
        "windows" => ("win", "dll"),
        "macos" => ("osx", "dylib"),
        "linux" => ("linux", "so"),
        other => return Err(format!("no .NET runtime is named for {other}")),
    };
    let library = format!("wmux-panes.{suffix}");
    // The project's own files, not its bin and obj, which every publish
    // changes.
    let sources = std::fs::read_dir("panes")
        .map_err(|e| format!("panes/ could not be listed: {e}"))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file());
    for source in sources {
        println!("cargo:rerun-if-changed={}", source.display());
    }
    println!("cargo:rerun-if-env-changed=WMUX_REQUIRE_PANES");

    let runtime = match variable("CARGO_CFG_TARGET_ARCH")?.as_str() {
        "x86_64" => format!("{system}-x64"),
        "aarch64" => format!("{system}-arm64"),
        other => return Err(format!("no .NET runtime is named for {other}")),
    };
    let out = PathBuf::from(variable("OUT_DIR")?);
    let published = out.join("panes-published");

    let mut dotnet = std::process::Command::new("dotnet");
    dotnet
        // No build node is kept: one would hold the environment, and the
        // files, of the build before.
        .args([
            "publish",
            "panes/Wmux.Panes.csproj",
            "--nologo",
            "-nr:false",
        ])
        .args(["-c", "Release", "-r", &runtime])
        .arg("--artifacts-path")
        .arg(out.join("panes-artifacts"))
        .arg("-o")
        .arg(&published);
    // MSBuild reads environment variables as properties, and cargo's are
    // not meant for it.
    for cargos in ["TARGET", "HOST", "PROFILE", "DEBUG", "OPT_LEVEL", "OUT_DIR"] {
        dotnet.env_remove(cargos);
    }
    // The ahead-of-time compiler finds the linker through vcvarsall.bat,
    // which in some Visual Studio versions expects vswhere.exe on PATH.
    if let Some(programs) = std::env::var_os("ProgramFiles(x86)") {
        let installer = Path::new(&programs).join(r"Microsoft Visual Studio\Installer");
        let mut path = vec![installer];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        if let Ok(path) = std::env::join_paths(path) {
            dotnet.env("PATH", path);
        }
    }
    let output = dotnet
        .output()
        .map_err(|e| format!("dotnet could not be run: {e}"))?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stdout);
        let last: Vec<&str> = said.lines().rev().take(8).collect();
        return Err(last.into_iter().rev().collect::<Vec<_>>().join(" | "));
    }

    // OUT_DIR is under target/[<triple>/]<profile>/build; how far under
    // depends on cargo's version.
    let beside_the_exe = out
        .ancestors()
        .find(|above| above.file_name().is_some_and(|name| name == "build"))
        .and_then(std::path::Path::parent)
        .ok_or("OUT_DIR is not where cargo puts it")?;
    std::fs::copy(published.join(&library), beside_the_exe.join(&library))
        .map_err(|e| format!("{library} could not be copied: {e}"))?;
    // A test binary is not beside the executable; where, again, depends on
    // cargo's version. The unit tests load the library from here.
    println!(
        "cargo:rustc-env=WMUX_PANES_BUILT={}",
        published.join(&library).display()
    );
    Ok(())
}
