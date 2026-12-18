//! Loading a shared library on macOS and Linux: `wmux-panes.dylib` or
//! `wmux-panes.so`.

use std::ffi::{c_void, CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::ptr::NonNull;

/// The panes library's file name, as NativeAOT names a shared library here:
/// the assembly's name and the system's suffix, with no `lib` prefix.
#[cfg(target_os = "macos")]
pub const PANES: &str = "wmux-panes.dylib";
#[cfg(not(target_os = "macos"))]
pub const PANES: &str = "wmux-panes.so";

/// A library loaded for the life of the process.
pub struct Library(NonNull<c_void>);

// SAFETY: a dlopen handle is valid on any thread, for the life of the process.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

impl Library {
    pub fn open(path: &std::path::Path) -> Result<Library, String> {
        let name = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("{} has a NUL in its path", path.display()))?;
        // SAFETY: a NUL-terminated path; the library stays loaded for the
        // life of the process, so the functions found in it stay valid.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        NonNull::new(handle).map(Library).ok_or_else(|| {
            // SAFETY: dlerror returns a NUL-terminated message, or null.
            let reason = unsafe { libc::dlerror() };
            let reason = match reason.is_null() {
                true => "no reason given".into(),
                false => unsafe { CStr::from_ptr(reason) }.to_string_lossy(),
            };
            format!("{} could not be loaded: {reason}", path.display())
        })
    }

    /// The address of an export, `None` when it has none of that name.
    pub fn symbol(&self, name: &str) -> Option<NonNull<c_void>> {
        let symbol = CString::new(name).ok()?;
        // SAFETY: a loaded library and a NUL-terminated name.
        NonNull::new(unsafe { libc::dlsym(self.0.as_ptr(), symbol.as_ptr()) })
    }
}
