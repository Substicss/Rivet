//! Process-level helpers: own memory usage, Ctrl+C.

#[derive(Clone, Copy, Debug, Default)]
pub struct MemStats {
    pub working_set: u64,
    pub peak_working_set: u64,
    /// Private committed bytes (what the app itself holds, excluding file cache).
    pub private_bytes: u64,
    pub peak_private_bytes: u64,
}

#[cfg(windows)]
pub fn memory_stats() -> MemStats {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain struct out-parameter with correct size.
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ok = GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            c.cb,
        );
        if ok == 0 {
            return MemStats::default();
        }
        MemStats {
            working_set: c.WorkingSetSize as u64,
            peak_working_set: c.PeakWorkingSetSize as u64,
            private_bytes: c.PrivateUsage as u64,
            peak_private_bytes: c.PeakPagefileUsage as u64,
        }
    }
}

#[cfg(not(windows))]
pub fn memory_stats() -> MemStats {
    MemStats::default()
}

/// Install a Ctrl+C / Ctrl+Break / console-close handler. The callback runs on a
/// system thread; it must be quick. Returns false if installation failed.
pub fn on_console_interrupt(cb: fn()) -> bool {
    imp::install(cb)
}

#[cfg(windows)]
mod imp {
    use std::sync::OnceLock;
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    static CB: OnceLock<fn()> = OnceLock::new();

    unsafe extern "system" fn handler(_ctrl: u32) -> i32 {
        if let Some(cb) = CB.get() {
            cb();
        }
        1 // handled: don't kill the process; the app shuts down cleanly
    }

    pub fn install(cb: fn()) -> bool {
        if CB.set(cb).is_err() {
            return false;
        }
        // SAFETY: handler is a valid `extern "system"` fn for the process lifetime.
        unsafe { SetConsoleCtrlHandler(Some(handler), 1) != 0 }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn install(_cb: fn()) -> bool {
        false
    }
}
