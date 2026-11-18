//! File-system helpers: volume roots (for per-drive space checks) and
//! directory junctions (so a split install still looks like one folder).

use std::io;
use std::path::{Path, PathBuf};

/// The root of the volume holding `path` (e.g. `C:\`, or a mount folder).
/// `path` need not exist yet.
pub fn volume_root(path: &Path) -> PathBuf {
    let mut p = path;
    while !p.exists() {
        match p.parent() {
            Some(q) => p = q,
            None => break,
        }
    }
    imp::volume_root(p).unwrap_or_else(|| p.ancestors().last().unwrap_or(p).to_path_buf())
}

/// Mark a file sparse, so writing far ahead (torrent pieces arrive in any
/// order) doesn't make the file system zero-fill the gap first.
pub fn set_sparse(f: &std::fs::File) -> io::Result<()> {
    imp::set_sparse(f)
}

/// Create a directory junction at `link` pointing to the existing directory
/// `target`. `link` must not exist. Works without admin rights on NTFS, also
/// across local volumes (not to network shares).
pub fn create_junction(link: &Path, target: &Path) -> io::Result<()> {
    imp::create_junction(link, target)
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetVolumePathNameW, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;

    pub fn set_sparse(f: &std::fs::File) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        let mut returned = 0u32;
        // SAFETY: valid handle owned by `f`; no input buffer = "set sparse".
        let ok = unsafe {
            DeviceIoControl(
                f.as_raw_handle(),
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    pub fn volume_root(p: &Path) -> Option<PathBuf> {
        let w = wide(p);
        let mut buf = [0u16; 1024];
        // SAFETY: valid NUL-terminated input, output buffer with its length.
        let ok = unsafe { GetVolumePathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if ok == 0 {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        let s = String::from_utf16_lossy(&buf[..n]);
        Some(PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s)))
    }

    pub fn create_junction(link: &Path, target: &Path) -> io::Result<()> {
        let target = std::fs::canonicalize(target)?;
        let t = target.to_string_lossy();
        let t = t.strip_prefix(r"\\?\").unwrap_or(&t);
        if t.starts_with(r"UNC\") || t.starts_with(r"\\") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "junctions can't point to network shares",
            ));
        }
        let subst: Vec<u16> = format!(r"\??\{t}").encode_utf16().collect();
        let print: Vec<u16> = t.encode_utf16().collect();
        let path_bytes = (subst.len() + 1 + print.len() + 1) * 2;
        let data_len = 8 + path_bytes;
        let mut buf: Vec<u8> = Vec::with_capacity(8 + data_len);
        buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        buf.extend_from_slice(&(data_len as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // substitute name offset
        buf.extend_from_slice(&((subst.len() * 2) as u16).to_le_bytes());
        buf.extend_from_slice(&(((subst.len() + 1) * 2) as u16).to_le_bytes()); // print offset
        buf.extend_from_slice(&((print.len() * 2) as u16).to_le_bytes());
        for c in subst
            .iter()
            .chain([0u16].iter())
            .chain(print.iter())
            .chain([0u16].iter())
        {
            buf.extend_from_slice(&c.to_le_bytes());
        }
        if data_len > u16::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target path too long",
            ));
        }

        std::fs::create_dir(link)?;
        let w = wide(link);
        // SAFETY: valid path; flags open the directory itself (not a target).
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            let e = io::Error::last_os_error();
            let _ = std::fs::remove_dir(link);
            return Err(e);
        }
        let mut returned = 0u32;
        // SAFETY: buffer is a complete REPARSE_DATA_BUFFER of the stated size.
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_SET_REPARSE_POINT,
                buf.as_ptr().cast(),
                buf.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        let e = io::Error::last_os_error();
        // SAFETY: handle from CreateFileW above.
        unsafe { CloseHandle(h) };
        if ok == 0 {
            let _ = std::fs::remove_dir(link);
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;
    use std::path::{Path, PathBuf};
    pub fn volume_root(_p: &Path) -> Option<PathBuf> {
        None
    }
    pub fn set_sparse(_f: &std::fs::File) -> io::Result<()> {
        Ok(())
    }
    pub fn create_junction(link: &Path, target: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junction_points_at_target() {
        let base = std::env::temp_dir().join(format!("rivet-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("real");
        let link = base.join("link");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("f.txt"), b"through the link").unwrap();
        create_junction(&link, &target).unwrap();
        assert_eq!(
            std::fs::read(link.join("f.txt")).unwrap(),
            b"through the link"
        );
        // Removing the link leaves the target alone.
        std::fs::remove_dir(&link).unwrap();
        assert!(target.join("f.txt").exists());
        assert!(create_junction(&link, &base.join("missing")).is_err());
        assert!(!link.exists(), "failed junction must not leave a folder");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn volume_root_of_a_missing_path() {
        let r = volume_root(&std::env::temp_dir().join("does/not/exist/yet"));
        assert!(
            r.to_string_lossy().ends_with('\\') || r.to_string_lossy().ends_with('/'),
            "{r:?}"
        );
    }
}
