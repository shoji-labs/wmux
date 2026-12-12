//! Opening a session in a new view of the terminal the user is already in.
//!
//! wmux draws no windows of its own, so "a new window" is a new tab or window
//! of whatever terminal hosts the current session, running `wmux attach`.
//! That terminal is found among the ancestors of a process that runs in it:
//! the client attached to the session, since the session's own programs
//! descend from the detached server and not from any terminal.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Gives the new process a console window of its own, opened by whichever
/// terminal Windows is set to use for console programs.
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

/// A parent chain longer than this is a loop: process ids are reused, so a
/// dead parent's id can belong to a later descendant.
const MAX_ANCESTORS: usize = 32;

const WINDOWS_TERMINAL_IMAGE: &str = "WindowsTerminal.exe";

/// Where a session was opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Host {
    /// A new tab of the Windows Terminal window found, through this `wt.exe`.
    WindowsTerminal(PathBuf),
    /// A new console window.
    Console,
}

/// One row of the system's process list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent: u32,
    pub image: String,
}

/// Opens `session` in a new view of the terminal that `from_pid` runs in:
/// a tab when that is Windows Terminal, else a new console window.
pub fn open_session(session: &str, from_pid: u32) -> Result<Host> {
    let wmux = std::env::current_exe().context("could not locate the wmux executable")?;
    let processes = process_list()?;
    let terminal = ancestors(&processes, from_pid)
        .into_iter()
        .find(|p| p.image.eq_ignore_ascii_case(WINDOWS_TERMINAL_IMAGE))
        .and_then(|p| image_path(p.pid))
        .and_then(|image| windows_terminal_command(&image, &windows_apps_directory()?));

    if let Some(wt) = terminal {
        // `-w 0` is the window the command comes from.
        std::process::Command::new(&wt)
            .args(["-w", "0", "new-tab"])
            .arg(&wmux)
            .args(["attach", session])
            .spawn()
            .with_context(|| format!("failed to start {}", wt.display()))?;
        return Ok(Host::WindowsTerminal(wt));
    }

    std::process::Command::new(&wmux)
        .args(["attach", session])
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .context("failed to open a console window")?;
    Ok(Host::Console)
}

/// `pid`'s parent, its parent, and so on, nearest first.
pub fn ancestors(processes: &[ProcessEntry], pid: u32) -> Vec<&ProcessEntry> {
    let mut chain: Vec<&ProcessEntry> = Vec::new();
    let mut current = pid;
    while chain.len() < MAX_ANCESTORS {
        let Some(entry) = processes.iter().find(|p| p.pid == current) else {
            break;
        };
        let Some(parent) = processes.iter().find(|p| p.pid == entry.parent) else {
            break;
        };
        if parent.pid == pid || chain.iter().any(|seen| seen.pid == parent.pid) {
            break;
        }
        chain.push(parent);
        current = parent.pid;
    }
    chain
}

/// The `wt.exe` that belongs to the Windows Terminal at `image`.
///
/// Stable, Preview and Canary each install one, and the plain `wt` alias
/// reaches only one of them. A packaged terminal lives in
/// `<Name>_<Version>_<Architecture>__<PublisherId>`, and its own alias in
/// `<windows_apps>\<Name>_<PublisherId>`; an unpackaged one has `wt.exe`
/// beside it.
pub fn windows_terminal_command(image: &Path, windows_apps: &Path) -> Option<PathBuf> {
    let install = image.parent()?;
    let package: Vec<&str> = install.file_name()?.to_str()?.split('_').collect();
    if let [name, _version, _architecture, _resource, publisher] = package[..] {
        let alias = windows_apps
            .join(format!("{name}_{publisher}"))
            .join("wt.exe");
        if alias.is_file() {
            return Some(alias);
        }
    }
    let beside = install.join("wt.exe");
    beside.is_file().then_some(beside)
}

fn windows_apps_directory() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(Path::new(&local).join("Microsoft").join("WindowsApps"))
}

fn process_list() -> Result<Vec<ProcessEntry>> {
    // SAFETY: the snapshot handle is checked, used only here, and closed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error()).context("could not list processes");
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut processes = Vec::new();
        let mut more = Process32FirstW(snapshot, &mut entry);
        while more != 0 {
            let length = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            processes.push(ProcessEntry {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                image: String::from_utf16_lossy(&entry.szExeFile[..length]),
            });
            more = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        Ok(processes)
    }
}

fn image_path(pid: u32) -> Option<PathBuf> {
    // The longest path Windows gives without the \\?\ form, in UTF-16 units.
    const MAX_PATH_UNITS: usize = 32_768;
    // SAFETY: the process handle is checked, used only here, and closed; the
    // buffer outlives the call and its length is passed with it.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buffer = vec![0u16; MAX_PATH_UNITS];
        let mut length = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut length);
        CloseHandle(process);
        (ok != 0).then(|| PathBuf::from(String::from_utf16_lossy(&buffer[..length as usize])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: u32, parent: u32, image: &str) -> ProcessEntry {
        ProcessEntry {
            pid,
            parent,
            image: image.to_string(),
        }
    }

    #[test]
    fn ancestors_run_from_the_parent_up() {
        let terminal_pid = 100;
        let shell_pid = 200;
        let client_pid = 300;
        let processes = [
            process(terminal_pid, 1, "WindowsTerminal.exe"),
            process(shell_pid, terminal_pid, "pwsh.exe"),
            process(client_pid, shell_pid, "wmux.exe"),
        ];
        let chain: Vec<u32> = ancestors(&processes, client_pid)
            .iter()
            .map(|p| p.pid)
            .collect();
        assert_eq!(chain, vec![shell_pid, terminal_pid]);
    }

    #[test]
    fn a_reused_parent_id_does_not_loop() {
        let first_pid = 10;
        let second_pid = 20;
        let processes = [
            process(first_pid, second_pid, "a.exe"),
            process(second_pid, first_pid, "b.exe"),
        ];
        let chain: Vec<u32> = ancestors(&processes, first_pid)
            .iter()
            .map(|p| p.pid)
            .collect();
        assert_eq!(chain, vec![second_pid]);
    }

    #[test]
    fn a_packaged_terminal_is_reached_through_its_own_alias() {
        let root = std::env::temp_dir().join(format!("wmux-host-{}", std::process::id()));
        let package_name = "Microsoft.WindowsTerminalPreview";
        let publisher = "8wekyb3d8bbwe";
        let install = root
            .join("WindowsApps")
            .join(format!("{package_name}_1.0.0.0_x64__{publisher}"));
        let windows_apps = root.join("Aliases");
        let alias_directory = windows_apps.join(format!("{package_name}_{publisher}"));
        std::fs::create_dir_all(&install).unwrap();
        std::fs::create_dir_all(&alias_directory).unwrap();
        let alias = alias_directory.join("wt.exe");
        std::fs::write(&alias, b"").unwrap();

        let found = windows_terminal_command(&install.join(WINDOWS_TERMINAL_IMAGE), &windows_apps);

        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(found, Some(alias));
    }
}
