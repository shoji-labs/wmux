//! Loading a shared library on Windows: `wmux-panes.dll`.

use std::ffi::c_void;
use std::ptr::NonNull;

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

/// The panes library's file name, as NativeAOT names a shared library here.
pub const PANES: &str = "wmux-panes.dll";

/// A library loaded for the life of the process.
pub struct Library(HMODULE);

// SAFETY: a module handle is valid on any thread, for the life of the process.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

impl Library {
    pub fn open(path: &std::path::Path) -> Result<Library, String> {
        let wide: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: a NUL-terminated path; the module stays loaded for the
        // life of the process, so the functions found in it stay valid.
        let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
        if handle.is_null() {
            return Err(format!(
                "{} could not be loaded: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Library(handle))
    }

    /// The address of an export, `None` when it has none of that name.
    pub fn symbol(&self, name: &str) -> Option<NonNull<c_void>> {
        let symbol = format!("{name}\0");
        // SAFETY: a loaded module and a NUL-terminated name.
        let address = unsafe { GetProcAddress(self.0, symbol.as_ptr()) }?;
        NonNull::new(address as *mut c_void)
    }
}
