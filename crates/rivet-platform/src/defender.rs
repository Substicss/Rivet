//! Microsoft Defender: is real-time scanning on (it scans every file an
//! install creates, which dominates many-small-file installs), and a
//! temporary exclusion for a destination folder. Adding or removing an
//! exclusion needs administrator rights; Rivet only does it when the user
//! opted in for one job, from its elevated helper.

use std::io;
use std::path::Path;

/// Some(true) if Defender's real-time protection is running, Some(false)
/// if it's off (or another antivirus replaced it), None if unknown.
pub fn realtime_scanning() -> Option<bool> {
    imp::realtime_scanning()
}

/// Exclude `dir` from real-time scanning (elevated only).
pub fn add_exclusion(dir: &Path) -> io::Result<()> {
    preference("Add-MpPreference", dir)
}

/// Remove an exclusion added by [`add_exclusion`] (elevated only).
pub fn remove_exclusion(dir: &Path) -> io::Result<()> {
    preference("Remove-MpPreference", dir)
}

fn preference(cmdlet: &str, dir: &Path) -> io::Result<()> {
    let p = dir.to_string_lossy();
    // Only plain absolute folder paths: no wildcards, quotes or newlines.
    if !dir.is_absolute() || p.contains(['*', '?', '\'', '"', '\n', '\r', '`', '$']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the folder's path can't be used for an exclusion",
        ));
    }
    let script = format!("$ErrorActionPreference='Stop'; {cmdlet} -ExclusionPath '{p}'");
    let utf16: Vec<u8> = script.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
    let o = std::process::Command::new(system_powershell())
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &base64(&utf16)])
        .output()?;
    if o.status.success() {
        Ok(())
    } else {
        let e = String::from_utf8_lossy(&o.stderr);
        Err(io::Error::other(format!(
            "Defender refused ({})",
            e.lines().next().unwrap_or("no details").trim()
        )))
    }
}

/// PowerShell from the system folder (never one found on PATH).
fn system_powershell() -> std::path::PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    Path::new(&root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}

fn base64(b: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            s.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
    };

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn dword(key: &str, value: &str) -> Option<u32> {
        let (k, v) = (w(key), w(value));
        let mut d = 0u32;
        let mut n = 4u32;
        // SAFETY: valid strings and a DWORD out-buffer with its size.
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                k.as_ptr(),
                v.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut d as *mut u32).cast(),
                &mut n,
            )
        };
        (r == 0).then_some(d)
    }

    fn service_running(name: &str) -> Option<bool> {
        let n = w(name);
        // SAFETY: handles are checked and closed.
        unsafe {
            let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return None;
            }
            let svc = OpenServiceW(scm, n.as_ptr(), SERVICE_QUERY_STATUS);
            let r = if svc.is_null() {
                Some(false) // not installed
            } else {
                let mut st: SERVICE_STATUS = std::mem::zeroed();
                let ok = QueryServiceStatus(svc, &mut st) != 0;
                CloseServiceHandle(svc);
                ok.then_some(st.dwCurrentState == SERVICE_RUNNING)
            };
            CloseServiceHandle(scm);
            r
        }
    }

    pub fn realtime_scanning() -> Option<bool> {
        if !service_running("WinDefend")? {
            return Some(false);
        }
        let off = |k| dword(k, "DisableRealtimeMonitoring") == Some(1);
        Some(
            !(off(r"SOFTWARE\Microsoft\Windows Defender\Real-Time Protection")
                || off(r"SOFTWARE\Policies\Microsoft\Windows Defender\Real-Time Protection")
                || dword(r"SOFTWARE\Microsoft\Windows Defender", "PassiveMode") == Some(1)),
        )
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn realtime_scanning() -> Option<bool> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_state_and_refuses_odd_paths() {
        // Machine-dependent: just a sane answer, quickly.
        let t = std::time::Instant::now();
        eprintln!("real-time scanning: {:?}", realtime_scanning());
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
        for p in ["relative\\dir", "C:\\a*b", "C:\\it's", "C:\\x$y"] {
            assert_eq!(
                add_exclusion(Path::new(p)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{p}"
            );
        }
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
    }
}
