//! Post-install changes outside the install folder: shortcuts, the user's
//! PATH, and the Apps & Features (uninstall) entry. Everything is per user
//! (HKCU, the user's Start Menu and desktop), so no admin rights are needed.
//!
//! `RIVET_POSTINSTALL_SANDBOX=<dir>` redirects all of it (shortcuts into
//! `<dir>`, registry values under `HKCU\Software\RivetSandbox`) so tests
//! never touch the real system.

use std::io;
use std::path::{Path, PathBuf};

/// Where a shortcut goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    StartMenu,
    Desktop,
}

fn sandbox() -> Option<PathBuf> {
    std::env::var_os("RIVET_POSTINSTALL_SANDBOX").map(PathBuf::from)
}

/// Registry path of the per-user uninstall entries.
pub fn uninstall_root() -> &'static str {
    if sandbox().is_some() {
        r"Software\RivetSandbox\Uninstall"
    } else {
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall"
    }
}

fn environment_key() -> &'static str {
    if sandbox().is_some() {
        r"Software\RivetSandbox\Environment"
    } else {
        "Environment"
    }
}

/// The folder for shortcuts: the user's Start Menu programs, or desktop.
pub fn folder(p: Place) -> io::Result<PathBuf> {
    if let Some(s) = sandbox() {
        let d = s.join(match p {
            Place::StartMenu => "StartMenu",
            Place::Desktop => "Desktop",
        });
        std::fs::create_dir_all(&d)?;
        return Ok(d);
    }
    imp::known_folder(p)
}

/// Create `link` (a .lnk) pointing to `target`, starting in `workdir`.
pub fn create_shortcut(
    link: &Path,
    target: &Path,
    workdir: &Path,
    description: &str,
) -> io::Result<()> {
    imp::create_shortcut(link, target, workdir, description)
}

/// Add `dir` to the user's PATH (no-op if it's already there).
pub fn path_add(dir: &Path) -> io::Result<()> {
    let mut parts = path_parts()?;
    let d = dir.to_string_lossy().to_string();
    if parts.iter().any(|p| p.eq_ignore_ascii_case(&d)) {
        return Ok(());
    }
    parts.push(d);
    imp::set_user_path(environment_key(), &parts.join(";"), sandbox().is_none())
}

/// Remove `dir` from the user's PATH.
pub fn path_remove(dir: &Path) -> io::Result<()> {
    let d = dir.to_string_lossy().to_string();
    let parts = path_parts()?;
    let keep: Vec<String> = parts
        .iter()
        .filter(|p| !p.eq_ignore_ascii_case(&d))
        .cloned()
        .collect();
    if keep.len() == parts.len() {
        return Ok(());
    }
    imp::set_user_path(environment_key(), &keep.join(";"), sandbox().is_none())
}

/// The user's PATH entries (the per-user value, not the merged one).
pub fn path_parts() -> io::Result<Vec<String>> {
    Ok(imp::get_string(environment_key(), "Path")?
        .unwrap_or_default()
        .split(';')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect())
}

/// An Apps & Features entry.
pub struct UninstallEntry<'a> {
    /// Subkey name (unique per install).
    pub key: &'a str,
    pub name: &'a str,
    pub location: &'a Path,
    pub uninstall: &'a str,
    pub quiet_uninstall: &'a str,
    pub icon: Option<&'a Path>,
    pub size_kib: u32,
}

pub fn register_uninstall(e: &UninstallEntry) -> io::Result<()> {
    let key = format!(r"{}\{}", uninstall_root(), e.key);
    let loc = e.location.to_string_lossy();
    let mut strings = vec![
        ("DisplayName", e.name.to_string()),
        ("Publisher", "Installed with Rivet".to_string()),
        ("InstallLocation", loc.to_string()),
        ("UninstallString", e.uninstall.to_string()),
        ("QuietUninstallString", e.quiet_uninstall.to_string()),
    ];
    if let Some(i) = e.icon {
        strings.push(("DisplayIcon", i.to_string_lossy().to_string()));
    }
    let dwords = [
        ("NoModify", 1u32),
        ("NoRepair", 1),
        ("EstimatedSize", e.size_kib),
    ];
    imp::write_key(&key, &strings, &dwords)
}

pub fn unregister_uninstall(key: &str) -> io::Result<()> {
    imp::delete_key(&format!(r"{}\{}", uninstall_root(), key))
}

/// A value of an uninstall entry (for checks and tests).
pub fn uninstall_value(key: &str, name: &str) -> io::Result<Option<String>> {
    imp::get_string(&format!(r"{}\{}", uninstall_root(), key), name)
}

#[cfg(windows)]
mod imp {
    use super::Place;
    use std::io;
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
        REG_SZ, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW,
        RegDeleteTreeW, RegGetValueW, RegSetValueExW,
    };
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Programs, SHGetKnownFolderPath,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };
    use windows_sys::core::GUID;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn wpath(p: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn check(r: u32) -> io::Result<()> {
        if r == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(r as i32))
        }
    }

    pub fn known_folder(p: Place) -> io::Result<PathBuf> {
        let id = match p {
            Place::StartMenu => FOLDERID_Programs,
            Place::Desktop => FOLDERID_Desktop,
        };
        let mut out: *mut u16 = std::ptr::null_mut();
        // SAFETY: documented call; the returned string is freed below.
        unsafe {
            let hr = SHGetKnownFolderPath(&id, 0, std::ptr::null_mut(), &mut out);
            if hr < 0 || out.is_null() {
                return Err(io::Error::other(format!(
                    "couldn't find the folder (0x{hr:08x})"
                )));
            }
            let mut n = 0;
            while *out.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(out, n));
            CoTaskMemFree(out as *const _);
            Ok(PathBuf::from(s))
        }
    }

    // ---- shortcuts through IShellLinkW / IPersistFile (raw vtables) -----------

    const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
    const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
    const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

    type Hr = i32;
    type Raw = *mut core::ffi::c_void;

    /// The first slots of the vtables used here (in declaration order).
    #[repr(C)]
    struct UnknownVtbl {
        query_interface: unsafe extern "system" fn(Raw, *const GUID, *mut Raw) -> Hr,
        add_ref: unsafe extern "system" fn(Raw) -> u32,
        release: unsafe extern "system" fn(Raw) -> u32,
    }

    /// IShellLinkW: IUnknown, then GetPath, GetIDList, SetIDList,
    /// GetDescription, SetDescription, GetWorkingDirectory,
    /// SetWorkingDirectory, GetArguments, SetArguments, GetHotkey, SetHotkey,
    /// GetShowCmd, SetShowCmd, GetIconLocation, SetIconLocation,
    /// SetRelativePath, Resolve, SetPath.
    #[repr(C)]
    struct ShellLinkVtbl {
        base: UnknownVtbl,
        get_path: usize,
        get_id_list: usize,
        set_id_list: usize,
        get_description: usize,
        set_description: unsafe extern "system" fn(Raw, *const u16) -> Hr,
        get_working_directory: usize,
        set_working_directory: unsafe extern "system" fn(Raw, *const u16) -> Hr,
        get_arguments: usize,
        set_arguments: usize,
        get_hotkey: usize,
        set_hotkey: usize,
        get_show_cmd: usize,
        set_show_cmd: usize,
        get_icon_location: usize,
        set_icon_location: usize,
        set_relative_path: usize,
        resolve: usize,
        set_path: unsafe extern "system" fn(Raw, *const u16) -> Hr,
    }

    /// IPersistFile: IUnknown, GetClassID (IPersist), IsDirty, Load, Save.
    #[repr(C)]
    struct PersistFileVtbl {
        base: UnknownVtbl,
        get_class_id: usize,
        is_dirty: usize,
        load: usize,
        save: unsafe extern "system" fn(Raw, *const u16, i32) -> Hr,
    }

    fn hr(r: Hr, what: &str) -> io::Result<()> {
        if r >= 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!("{what} failed (0x{r:08x})")))
        }
    }

    pub fn create_shortcut(
        link: &Path,
        target: &Path,
        workdir: &Path,
        description: &str,
    ) -> io::Result<()> {
        // SAFETY: COM is initialised for this call; the objects are
        // released before returning; vtables match the documented layouts.
        unsafe {
            let init = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            let res = (|| {
                let mut sl: Raw = std::ptr::null_mut();
                hr(
                    CoCreateInstance(
                        &CLSID_SHELL_LINK,
                        std::ptr::null_mut(),
                        CLSCTX_INPROC_SERVER,
                        &IID_ISHELL_LINK_W,
                        &mut sl,
                    ),
                    "creating a shortcut",
                )?;
                let vt = &**(sl as *mut *const ShellLinkVtbl);
                let r = (|| {
                    hr(
                        (vt.set_path)(sl, wpath(target).as_ptr()),
                        "setting the shortcut target",
                    )?;
                    hr(
                        (vt.set_working_directory)(sl, wpath(workdir).as_ptr()),
                        "setting the shortcut folder",
                    )?;
                    hr(
                        (vt.set_description)(sl, wide(description).as_ptr()),
                        "setting the shortcut description",
                    )?;
                    let mut pf: Raw = std::ptr::null_mut();
                    hr(
                        (vt.base.query_interface)(sl, &IID_IPERSIST_FILE, &mut pf),
                        "saving the shortcut",
                    )?;
                    let pvt = &**(pf as *mut *const PersistFileVtbl);
                    let r = hr(
                        (pvt.save)(pf, wpath(link).as_ptr(), 1),
                        "saving the shortcut",
                    );
                    (pvt.base.release)(pf);
                    r
                })();
                (vt.base.release)(sl);
                r
            })();
            if init >= 0 {
                CoUninitialize();
            }
            res
        }
    }

    // ---- registry -------------------------------------------------------------------

    fn open(key: &str) -> io::Result<HKEY> {
        let k = wide(key);
        let mut h: HKEY = std::ptr::null_mut();
        // SAFETY: valid strings; the handle is closed by the caller.
        check(unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                std::ptr::null(),
                &mut h,
                std::ptr::null_mut(),
            )
        })?;
        Ok(h)
    }

    fn set_string(h: HKEY, name: &str, value: &str, ty: u32) -> io::Result<()> {
        let n = wide(name);
        let v = wide(value);
        // SAFETY: the data is the NUL-terminated UTF-16 string, size in bytes.
        check(unsafe {
            RegSetValueExW(
                h,
                n.as_ptr(),
                0,
                ty,
                v.as_ptr().cast(),
                (v.len() * 2) as u32,
            )
        })
    }

    pub fn write_key(
        key: &str,
        strings: &[(&str, String)],
        dwords: &[(&str, u32)],
    ) -> io::Result<()> {
        let h = open(key)?;
        let r = (|| {
            for (n, v) in strings {
                set_string(h, n, v, REG_SZ)?;
            }
            for (n, v) in dwords {
                let w = wide(n);
                // SAFETY: a 4-byte DWORD value.
                check(unsafe {
                    RegSetValueExW(h, w.as_ptr(), 0, REG_DWORD, (v as *const u32).cast(), 4)
                })?;
            }
            Ok(())
        })();
        // SAFETY: handle from `open`.
        unsafe { RegCloseKey(h) };
        r
    }

    pub fn delete_key(key: &str) -> io::Result<()> {
        let k = wide(key);
        // SAFETY: valid string.
        match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, k.as_ptr()) } {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
            e => Err(io::Error::from_raw_os_error(e as i32)),
        }
    }

    pub fn get_string(key: &str, name: &str) -> io::Result<Option<String>> {
        let (k, n) = (wide(key), wide(name));
        let mut len = 0u32;
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
        // SAFETY: first call asks for the size, the second fills the buffer.
        unsafe {
            let r = RegGetValueW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                n.as_ptr(),
                flags,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut len,
            );
            if r == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            check(r)?;
            let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
            check(RegGetValueW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                n.as_ptr(),
                flags,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut len,
            ))?;
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Ok(Some(String::from_utf16_lossy(&buf[..end])))
        }
    }

    pub fn set_user_path(key: &str, value: &str, broadcast: bool) -> io::Result<()> {
        let h = open(key)?;
        // Keep %VARS% working: the user's Path is an expandable string.
        let r = set_string(h, "Path", value, REG_EXPAND_SZ);
        // SAFETY: handle from `open`.
        unsafe { RegCloseKey(h) };
        r?;
        if broadcast {
            // Tell Explorer and other programs that the environment changed.
            let env = wide("Environment");
            let mut res = 0usize;
            // SAFETY: documented broadcast with a timeout.
            unsafe {
                SendMessageTimeoutW(
                    HWND_BROADCAST,
                    WM_SETTINGCHANGE,
                    0,
                    env.as_ptr() as isize,
                    SMTO_ABORTIFHUNG,
                    2000,
                    &mut res,
                );
            }
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod imp {
    use super::Place;
    use std::io;
    use std::path::{Path, PathBuf};
    fn no() -> io::Error {
        io::ErrorKind::Unsupported.into()
    }
    pub fn known_folder(_p: Place) -> io::Result<PathBuf> {
        Err(no())
    }
    pub fn create_shortcut(_l: &Path, _t: &Path, _w: &Path, _d: &str) -> io::Result<()> {
        Err(no())
    }
    pub fn write_key(_k: &str, _s: &[(&str, String)], _d: &[(&str, u32)]) -> io::Result<()> {
        Err(no())
    }
    pub fn delete_key(_k: &str) -> io::Result<()> {
        Err(no())
    }
    pub fn get_string(_k: &str, _n: &str) -> io::Result<Option<String>> {
        Err(no())
    }
    pub fn set_user_path(_k: &str, _v: &str, _b: bool) -> io::Result<()> {
        Err(no())
    }
}
