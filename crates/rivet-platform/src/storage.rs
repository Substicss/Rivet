//! Storage queries: free space, the volume's file system, sector size and
//! drive type (HDD or SSD), file-flag hints, and fast preallocation.

use std::io;
use std::path::Path;

/// What kind of storage holds a path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Volume {
    /// "NTFS", "ReFS", "exFAT", "FAT32"... (empty if unknown).
    pub fs: String,
    /// Logical sector size: unbuffered I/O must be aligned to it.
    pub sector: u32,
    /// Some(true) on a spinning disk, Some(false) on SSD/NVMe, None if the
    /// drive doesn't say (network shares, some RAID and USB bridges).
    pub seek_penalty: Option<bool>,
}

impl Volume {
    /// The largest file the file system can hold, if limited.
    pub fn max_file_size(&self) -> Option<u64> {
        match self.fs.to_ascii_uppercase().as_str() {
            "FAT32" | "FAT" | "FAT16" | "FAT12" => Some(u32::MAX as u64),
            _ => None,
        }
    }
}

/// The volume holding `path` (or its nearest existing ancestor).
pub fn volume_info(path: &Path) -> Volume {
    let mut p = path;
    while !p.exists() {
        match p.parent() {
            Some(q) if !q.as_os_str().is_empty() => p = q,
            _ => break,
        }
    }
    imp::volume_info(p)
}

/// True when this process runs elevated (as administrator).
pub fn is_elevated() -> bool {
    imp::is_elevated()
}

/// Skip the zero-filling Windows does when a file is written far ahead of
/// its end (`SetFileValidData`), for a file written in ranges. Only
/// possible elevated (it needs the "perform volume maintenance tasks"
/// privilege); returns false otherwise and nothing changes.
///
/// Until written, those bytes hold whatever was on the disk before. So the
/// caller must track which ranges it wrote and never trust the rest, and
/// the file (at `path`) is first locked down to its owner, SYSTEM and
/// administrators, so an interrupted job can't show old disk contents to
/// other users. Call [`restore_inherited_access`] once every byte is
/// written.
pub fn skip_zero_fill(path: &Path, f: &std::fs::File, len: u64) -> bool {
    imp::skip_zero_fill(path, f, len)
}

/// Give a file the permissions of its folder again (undoes the lock-down
/// of [`skip_zero_fill`]).
pub fn restore_inherited_access(path: &Path) -> io::Result<()> {
    imp::restore_inherited_access(path)
}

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
mod imp {
    use super::Volume;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LUID, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
        SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACL, ACL_REVISION, AdjustTokenPrivileges, DACL_SECURITY_INFORMATION,
        GetSecurityDescriptorDacl, GetTokenInformation, InitializeAcl, LUID_AND_ATTRIBUTES,
        LookupPrivilegeValueW, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        SE_MANAGE_VOLUME_NAME, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION,
        TOKEN_PRIVILEGES, TOKEN_QUERY, TokenElevation, UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDiskFreeSpaceW,
        GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
        OPEN_EXISTING, SetFileValidData,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY,
        StorageDeviceSeekPenaltyProperty,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn until_nul(b: &[u16]) -> &[u16] {
        &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]
    }

    pub fn volume_info(p: &Path) -> Volume {
        let mut v = Volume::default();
        let w = wide(p);
        let mut root = [0u16; 512];
        // SAFETY: NUL-terminated input, buffers with their lengths.
        unsafe {
            if GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) == 0 {
                return v;
            }
            let mut fs = [0u16; 64];
            if GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            ) != 0
            {
                v.fs = String::from_utf16_lossy(until_nul(&fs));
            }
            let (mut spc, mut bps, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
            if GetDiskFreeSpaceW(root.as_ptr(), &mut spc, &mut bps, &mut free, &mut total) != 0 {
                v.sector = bps;
            }
            // The volume device: "\\?\Volume{...}" without the trailing slash.
            let mut vol = [0u16; 64];
            if GetVolumeNameForVolumeMountPointW(root.as_ptr(), vol.as_mut_ptr(), vol.len() as u32)
                == 0
            {
                return v;
            }
            let n = until_nul(&vol).len();
            if n > 0 && vol[n - 1] == b'\\' as u16 {
                vol[n - 1] = 0;
            }
            // No access rights needed for a property query.
            let h = CreateFileW(
                vol.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if h == INVALID_HANDLE_VALUE {
                return v;
            }
            let q = STORAGE_PROPERTY_QUERY {
                PropertyId: StorageDeviceSeekPenaltyProperty,
                QueryType: PropertyStandardQuery,
                AdditionalParameters: [0],
            };
            // DEVICE_SEEK_PENALTY_DESCRIPTOR: Version, Size, then a BOOLEAN.
            let mut out = [0u8; 12];
            let mut got = 0u32;
            if DeviceIoControl(
                h,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&q as *const STORAGE_PROPERTY_QUERY).cast(),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                out.as_mut_ptr().cast(),
                out.len() as u32,
                &mut got,
                std::ptr::null_mut(),
            ) != 0
                && got >= 9
            {
                v.seek_penalty = Some(out[8] != 0);
            }
            CloseHandle(h);
        }
        v
    }

    fn token(access: u32) -> Option<HANDLE> {
        let mut t: HANDLE = std::ptr::null_mut();
        // SAFETY: pseudo-handle of this process; out-pointer valid.
        (unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut t) } != 0).then_some(t)
    }

    pub fn is_elevated() -> bool {
        let Some(t) = token(TOKEN_QUERY) else {
            return false;
        };
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut got = 0u32;
        // SAFETY: valid token, struct out-parameter with its size; closed below.
        unsafe {
            let ok = GetTokenInformation(
                t,
                TokenElevation,
                (&mut e as *mut TOKEN_ELEVATION).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut got,
            );
            CloseHandle(t);
            ok != 0 && e.TokenIsElevated != 0
        }
    }

    /// Enable the volume-maintenance privilege once (elevated only).
    fn manage_volume_privilege() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            if !is_elevated() {
                return false;
            }
            let Some(t) = token(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY) else {
                return false;
            };
            // SAFETY: valid token and structs; closed below.
            unsafe {
                let mut luid = LUID {
                    LowPart: 0,
                    HighPart: 0,
                };
                let mut ok = LookupPrivilegeValueW(std::ptr::null(), SE_MANAGE_VOLUME_NAME, &mut luid) != 0;
                if ok {
                    let tp = TOKEN_PRIVILEGES {
                        PrivilegeCount: 1,
                        Privileges: [LUID_AND_ATTRIBUTES {
                            Luid: luid,
                            Attributes: SE_PRIVILEGE_ENABLED,
                        }],
                    };
                    ok = AdjustTokenPrivileges(t, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut()) != 0
                        // "Succeeded" also when the privilege wasn't held.
                        && std::io::Error::last_os_error().raw_os_error() != Some(1300);
                }
                CloseHandle(t);
                ok
            }
        })
    }

    /// Set `path`'s DACL from an SDDL string (protected: no inheritance).
    fn set_dacl(path: &Path, sddl: &str) -> std::io::Result<()> {
        let s: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let w = wide(path);
        // SAFETY: valid strings; the descriptor is freed with LocalFree.
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                s.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let (mut present, mut defaulted) = (0, 0);
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let r = if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                match SetNamedSecurityInfoW(
                    w.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    dacl,
                    std::ptr::null(),
                ) {
                    0 => Ok(()),
                    e => Err(std::io::Error::from_raw_os_error(e as i32)),
                }
            };
            LocalFree(sd);
            r
        }
    }

    pub fn skip_zero_fill(path: &Path, f: &std::fs::File, len: u64) -> bool {
        if !manage_volume_privilege() {
            return false;
        }
        // Owner, SYSTEM and administrators only, while the file may hold
        // old disk contents.
        if set_dacl(path, "D:P(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)").is_err() {
            return false;
        }
        // SAFETY: valid handle owned by `f`.
        if unsafe { SetFileValidData(f.as_raw_handle(), len as i64) } != 0 {
            true
        } else {
            let _ = restore_inherited_access(path);
            false
        }
    }

    pub fn restore_inherited_access(path: &Path) -> std::io::Result<()> {
        let w = wide(path);
        // An empty, unprotected DACL: only what the folder passes down.
        // SAFETY: the ACL lives on the stack for the call.
        unsafe {
            let mut acl: ACL = std::mem::zeroed();
            if InitializeAcl(&mut acl, std::mem::size_of::<ACL>() as u32, ACL_REVISION) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            match SetNamedSecurityInfoW(
                w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &acl,
                std::ptr::null(),
            ) {
                0 => Ok(()),
                e => Err(std::io::Error::from_raw_os_error(e as i32)),
            }
        }
    }

    #[cfg(test)]
    pub fn lock_down_for_test(path: &Path) -> std::io::Result<()> {
        set_dacl(path, "D:P(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)")
    }
}

#[cfg(not(windows))]
mod imp {
    use super::Volume;
    pub fn volume_info(_: &std::path::Path) -> Volume {
        Volume::default()
    }
    pub fn is_elevated() -> bool {
        false
    }
    pub fn skip_zero_fill(_: &std::path::Path, _: &std::fs::File, _: u64) -> bool {
        false
    }
    pub fn restore_inherited_access(_: &std::path::Path) -> std::io::Result<()> {
        Ok(())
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

/// `CreateFile` flags for writing around the OS file cache (offsets,
/// lengths and buffer addresses must be sector-aligned).
#[cfg(windows)]
pub const UNBUFFERED_FLAGS: u32 = windows_sys::Win32::Storage::FileSystem::FILE_FLAG_NO_BUFFERING;
#[cfg(not(windows))]
pub const UNBUFFERED_FLAGS: u32 = 0;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_the_temp_volume() {
        let v = volume_info(&std::env::temp_dir().join("not/yet"));
        assert!(!v.fs.is_empty(), "{v:?}");
        assert!(v.sector >= 512 && v.sector.is_power_of_two(), "{v:?}");
        eprintln!("temp volume: {v:?}");
        assert_eq!(
            Volume {
                fs: "FAT32".into(),
                ..Default::default()
            }
            .max_file_size(),
            Some(u32::MAX as u64)
        );
        assert_eq!(v.max_file_size().is_some(), v.fs.starts_with("FAT"));
    }

    #[test]
    fn skipping_zero_fill_needs_elevation_and_access_comes_back() {
        let p = std::env::temp_dir().join(format!("rivet-vdl-{}", std::process::id()));
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(1 << 20).unwrap();
        // As a normal user: refused, nothing changes.
        if !is_elevated() {
            assert!(!skip_zero_fill(&p, &f, 1 << 20));
        }
        drop(f);
        // Lock-down and restore round trip (the folder's access comes back).
        #[cfg(windows)]
        {
            imp::lock_down_for_test(&p).unwrap();
            restore_inherited_access(&p).unwrap();
            std::fs::write(&p, b"still mine").unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), b"still mine");
        }
        let _ = std::fs::remove_file(&p);
    }
}
