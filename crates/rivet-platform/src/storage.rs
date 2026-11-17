//! Storage queries: free space, file-flag hints.

use std::io;
use std::path::Path;

/// Bytes available to the current user on the volume holding `path`. `path`
/// need not exist yet: the nearest existing ancestor is queried.
pub fn free_space(path: &Path) -> io::Result<u64> {
    let mut p = path;
    loop {
        if p.exists() {
            return free_space_existing(p);
        }
        match p.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => p = parent,
            _ => return free_space_existing(Path::new(".")),
        }
    }
}

#[cfg(windows)]
fn free_space_existing(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut avail = 0u64;
    // SAFETY: NUL-terminated wide string; out-pointers are valid or null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut avail,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(avail)
    }
}

#[cfg(not(windows))]
fn free_space_existing(_path: &Path) -> io::Result<u64> {
    Ok(u64::MAX)
}

/// Extra `CreateFile` flags for a file that is written front to back.
#[cfg(windows)]
pub const SEQUENTIAL_WRITE_FLAGS: u32 =
    windows_sys::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN;
#[cfg(not(windows))]
pub const SEQUENTIAL_WRITE_FLAGS: u32 = 0;

/// True if the error means the volume is full.
pub fn is_disk_full(e: &io::Error) -> bool {
    if e.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_HANDLE_DISK_FULL = 39, ERROR_DISK_FULL = 112
        matches!(e.raw_os_error(), Some(39) | Some(112))
    }
    #[cfg(not(windows))]
    {
        false
    }
}
