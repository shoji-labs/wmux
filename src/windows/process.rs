//! Starting processes on Windows: the detached server, and the shells
//! commands run in.

use anyhow::{Context, Result};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

/// Creation flags for the detached server process.
///
/// `DETACHED_PROCESS` is the whole trick: the server gets no console at all,
/// so when the terminal window that launched it is closed, the `CTRL_CLOSE_EVENT`
/// conhost sends to that console never reaches the server.
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// Escapes a job object that would otherwise kill the server when the parent
/// terminal exits. Not every job permits breakaway, so this is best-effort.
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
/// A console program started with no console window of its own.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Starts `exe` with no console, so closing the window that started it
/// does not end it.
pub fn spawn_detached(exe: &std::path::Path, arguments: &[String]) -> Result<()> {
    let build = |flags: u32| {
        let mut c = Command::new(exe);
        c.args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
        c
    };

    let preferred = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB;
    match build(preferred).spawn() {
        Ok(_) => Ok(()),
        // A job object that forbids breakaway rejects the flag outright. Fall
        // back to a plain detached spawn: the session still survives its
        // window closing, but if the launching process really was in a
        // kill-on-close job the session dies with that job. Say so rather than
        // silently downgrading, because this is exactly the case that matters
        // when launching over SSH.
        Err(_) => {
            build(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                .spawn()
                .context("failed to start the wmux session server")?;
            eprintln!(
                "wmux: warning: could not break away from the parent job object; \
                 this session may not survive its parent process exiting"
            );
            Ok(())
        }
    }
}

/// The shell when the user names none (`WMUX_SHELL` is looked at first, by
/// the caller): PowerShell 7 when it is installed, else Windows PowerShell.
/// Not tmux's `SHELL`: on Windows Git Bash and Claude Code set it to bash.
pub fn default_shell() -> String {
    match which("pwsh.exe") {
        true => "pwsh.exe".to_string(),
        false => "powershell.exe".to_string(),
    }
}

/// Gives `command` to a shell that does not take it as `-c` does, and says
/// whether it did: cmd reads its own command line, not argv, so the command
/// is passed as it is.
pub fn pass_command(process: &mut Command, shell: &str, command: &str) -> bool {
    if shell != "cmd" {
        return false;
    }
    process.args(["/d", "/c"]).raw_arg(command);
    true
}

/// A command a key binding runs shows no console window.
pub fn without_window(process: &mut Command) {
    process.creation_flags(CREATE_NO_WINDOW);
}

/// Where the server's log goes: `%LOCALAPPDATA%\wmux`.
pub fn log_directory() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|dir| std::path::Path::new(&dir).join("wmux"))
}

/// Cheap PATH lookup; avoids pulling in a crate for one call.
fn which(exe: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(exe).is_file())
}

/// A program and the processes it starts, which end together when
/// [`Tree::kill`] is called: a job object the program joins before it runs.
pub struct Tree {
    /// None when the job could not be made or joined (a job that forbids
    /// nesting): then only the program itself is killed.
    job: Option<windows_sys::Win32::Foundation::HANDLE>,
}

// SAFETY: a job handle may be used and closed from any thread.
unsafe impl Send for Tree {}
unsafe impl Sync for Tree {}

impl Tree {
    /// Starts `command` suspended, puts it in a job of its own, and lets it
    /// run: nothing it starts can escape the job by starting first.
    pub fn spawn(command: &mut Command) -> std::io::Result<(std::process::Child, Tree)> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        let child = command.creation_flags(CREATE_SUSPENDED).spawn()?;
        // SAFETY: a new unnamed job with default security; the child's handle
        // is live for as long as `child` is.
        let job = unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            match !job.is_null() && AssignProcessToJobObject(job, child.as_raw_handle()) != 0 {
                true => Some(job),
                false => {
                    if !job.is_null() {
                        windows_sys::Win32::Foundation::CloseHandle(job);
                    }
                    None
                }
            }
        };
        resume(child.id());
        Ok((child, Tree { job }))
    }

    /// Ends every process in the tree.
    pub fn kill(&self, child: &mut std::process::Child) {
        // A packaged program (pwsh from the Microsoft Store) starts its own
        // children outside the job, so they are also found by their parent,
        // before anything ends.
        let descendants = descendants(child.id());
        if let Some(job) = self.job {
            // SAFETY: `job` is a live job handle owned by `self`.
            unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(job, 1) };
        }
        for process in descendants {
            terminate(process);
        }
        let _ = child.kill();
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            // SAFETY: closed once; without kill-on-close, what still runs in
            // the job (a program started in the background) runs on.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(job) };
        }
    }
}

/// Every process started by `root`, by its children, and so on. A process
/// counts only if it started after its parent: a parent's id can have been
/// reused since.
fn descendants(root: u32) -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut parents = Vec::new();
    // SAFETY: a process snapshot walked with a correctly sized entry, closed
    // after use.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            parents.push((entry.th32ProcessID, entry.th32ParentProcessID));
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        let parent_started = started(parent);
        for &(process, of) in &parents {
            let after_parent = matches!(
                (started(process), parent_started),
                (Some(child), Some(parent)) if child >= parent
            );
            if of == parent && process != 0 && !found.contains(&process) && after_parent {
                found.push(process);
            }
        }
        next += 1;
    }
    found.split_off(1)
}

/// When `process` started, in 100 ns ticks; None when it cannot be opened.
fn started(process: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the handle is checked, used for one query and closed.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process);
        if handle.is_null() {
            return None;
        }
        let mut times: [FILETIME; 4] = std::mem::zeroed();
        let [created, exited, kernel, user] = &mut times;
        let queried = GetProcessTimes(handle, created, exited, kernel, user) != 0;
        CloseHandle(handle);
        queried
            .then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }
}

/// Ends `process`; one that has already ended is left.
fn terminate(process: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    // SAFETY: the handle is checked, used once and closed.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, process);
        if !handle.is_null() {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

/// Resumes every thread of a process started suspended.
fn resume(process: u32) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
    // SAFETY: a thread snapshot walked with a correctly sized entry; each
    // thread handle is closed after use.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return;
        }
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == process {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    ResumeThread(thread);
                    CloseHandle(thread);
                }
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
}
