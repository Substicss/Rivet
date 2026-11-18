//! "When done": sleep or shut down the PC after a successful job.
//!
//! Shut down goes through Windows' normal path with a warning and a grace
//! period, so it can be cancelled (`shutdown /a`) and apps can save their
//! work. Setting `RIVET_POWER_DRY_RUN` makes both actions only report what
//! they would do (used by the tests).

use std::io;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AfterJob {
    #[default]
    Nothing,
    Sleep,
    Shutdown,
}

impl AfterJob {
    pub fn parse(s: &str) -> Option<AfterJob> {
        Some(match s.to_ascii_lowercase().as_str() {
            "nothing" | "none" | "stay" => AfterJob::Nothing,
            "sleep" | "suspend" => AfterJob::Sleep,
            "shutdown" | "shut-down" | "poweroff" | "off" => AfterJob::Shutdown,
            _ => return None,
        })
    }
}

/// Seconds of warning before a shut down.
pub const SHUTDOWN_GRACE_SECS: u32 = 60;

/// Do it. Returns a sentence for the user (or what would have happened, in
/// dry-run mode).
pub fn perform(a: AfterJob) -> io::Result<String> {
    if std::env::var_os("RIVET_POWER_DRY_RUN").is_some() {
        return Ok(format!("dry run: would {}", describe(a)));
    }
    match a {
        AfterJob::Nothing => Ok(String::new()),
        AfterJob::Sleep => imp::sleep().map(|_| "Going to sleep.".into()),
        AfterJob::Shutdown => imp::shutdown()
            .map(|_| format!("Shutting down in {SHUTDOWN_GRACE_SECS} s (to cancel: shutdown /a).")),
    }
}

pub fn describe(a: AfterJob) -> &'static str {
    match a {
        AfterJob::Nothing => "do nothing",
        AfterJob::Sleep => "put the PC to sleep",
        AfterJob::Shutdown => "shut the PC down",
    }
}

#[cfg(windows)]
mod imp {
    use std::io;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Power::SetSuspendState;
    use windows_sys::Win32::System::Shutdown::{
        InitiateShutdownW, SHTDN_REASON_FLAG_PLANNED, SHTDN_REASON_MAJOR_OTHER, SHUTDOWN_POWEROFF,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Normal users hold the shutdown privilege, but it starts disabled.
    fn enable_shutdown_privilege() -> io::Result<()> {
        // SAFETY: token handle opened and closed here; plain structs.
        unsafe {
            let mut tok: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut tok,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let mut luid = LUID {
                LowPart: 0,
                HighPart: 0,
            };
            let ok = LookupPrivilegeValueW(std::ptr::null(), SE_SHUTDOWN_NAME, &mut luid) != 0 && {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                AdjustTokenPrivileges(tok, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut())
                    != 0
            };
            let err = io::Error::last_os_error();
            CloseHandle(tok);
            if ok { Ok(()) } else { Err(err) }
        }
    }

    pub fn shutdown() -> io::Result<()> {
        enable_shutdown_privilege()?;
        let msg: Vec<u16> = "Rivet finished its job and is shutting the PC down."
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // SAFETY: valid message string; local machine.
        let r = unsafe {
            InitiateShutdownW(
                std::ptr::null(),
                msg.as_ptr(),
                super::SHUTDOWN_GRACE_SECS,
                SHUTDOWN_POWEROFF,
                SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
            )
        };
        if r == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(r as i32))
        }
    }

    pub fn sleep() -> io::Result<()> {
        // SAFETY: plain call; FALSE, FALSE, FALSE = sleep (not hibernate),
        // let apps veto, don't disable wake events.
        if unsafe { SetSuspendState(false, false, false) } {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;
    pub fn shutdown() -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn sleep() -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_dry_run() {
        assert_eq!(AfterJob::parse("Shutdown"), Some(AfterJob::Shutdown));
        assert_eq!(AfterJob::parse("sleep"), Some(AfterJob::Sleep));
        assert_eq!(AfterJob::parse("reboot"), None);
        // SAFETY: set before any other test in this crate reads it.
        unsafe { std::env::set_var("RIVET_POWER_DRY_RUN", "1") };
        assert!(perform(AfterJob::Shutdown).unwrap().contains("dry run"));
    }
}
