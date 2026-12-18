//! The user, and where their pipes are, on Windows.

use anyhow::{bail, Result};

/// The user's home directory: their profile.
pub fn home() -> Option<std::path::PathBuf> {
    std::env::var_os("USERPROFILE").map(std::path::PathBuf::from)
}

/// Directory that Windows exposes the named pipe filesystem under.
pub fn pipe_dir() -> String {
    r"\\.\pipe\".to_string()
}

/// Whether a server is behind this name. A named pipe exists only while its
/// server holds it, so on Windows every listed name has one; and asking
/// would take the instance the server waits on (see `session::session_exists`).
pub fn answers(_dir: &str, _leaf: &str) -> bool {
    true
}

/// The string form of the current process token's user SID, e.g. `S-1-5-21-...`.
pub fn current_user_sid() -> Result<String> {
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            bail!(
                "OpenProcessToken failed: {}",
                std::io::Error::last_os_error()
            );
        }

        // First call sizes the buffer, second call fills it.
        let mut needed: u32 = 0;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            bail!(
                "GetTokenInformation(TokenUser) failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut wide: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(token_user.User.Sid, &mut wide) == 0 {
            bail!(
                "ConvertSidToStringSidW failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let mut len = 0usize;
        while *wide.add(len) != 0 {
            len += 1;
        }
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(wide, len));
        LocalFree(wide.cast());
        Ok(sid)
    }
}
