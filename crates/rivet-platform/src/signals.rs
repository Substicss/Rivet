//! System signals for auto-throttling: the foreground app (fullscreen or
//! not, and its program name), battery, metered network, and system-wide
//! CPU and disk load. All are local, read-only queries: nothing here touches
//! the network.

use std::path::Path;

/// The app the user is looking at.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Foreground {
    /// A fullscreen app (exclusive or borderless) or presentation mode.
    pub fullscreen: bool,
    /// Program file name of the foreground window, e.g. "game.exe".
    pub exe: Option<String>,
    /// The foreground window is this process's own.
    pub own: bool,
}

/// Raw CPU time counters of the whole machine, in 100 ns units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuTimes {
    pub idle: u64,
    /// Idle + kernel + user, across all CPUs.
    pub total: u64,
}

impl CpuTimes {
    /// Percent of the machine busy between two samples.
    pub fn busy_percent(&self, later: &CpuTimes) -> f64 {
        let total = later.total.saturating_sub(self.total);
        if total == 0 {
            return 0.0;
        }
        let idle = later.idle.saturating_sub(self.idle).min(total);
        (total - idle) as f64 / total as f64 * 100.0
    }
}

/// Disk counters of one volume.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskCounters {
    /// Bytes read + written since boot.
    pub bytes: u64,
    /// Time the disk was idle, 100 ns units.
    pub idle: u64,
    /// When the counters were read, 100 ns units.
    pub at: u64,
}

impl DiskCounters {
    /// Percent of the time the disk was busy between two samples (Task
    /// Manager's "active time").
    pub fn busy_percent(&self, later: &DiskCounters) -> f64 {
        let span = later.at.saturating_sub(self.at);
        if span == 0 {
            return 0.0;
        }
        let idle = later.idle.saturating_sub(self.idle).min(span);
        (span - idle) as f64 / span as f64 * 100.0
    }
}

pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetVolumeNameForVolumeMountPointW,
        GetVolumePathNameW, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{DISK_PERFORMANCE, IOCTL_DISK_PERFORMANCE};
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetProcessIoCounters, GetSystemTimes, IO_COUNTERS,
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::Shell::{
        QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
        SHQueryUserNotificationState,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
    };
    use windows_sys::core::GUID;

    fn ft(f: FILETIME) -> u64 {
        (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64
    }

    pub fn foreground() -> Foreground {
        let mut out = Foreground::default();
        // SAFETY: out-parameters and handles are used as documented; the
        // process handle is closed below.
        unsafe {
            let mut st = 0;
            if SHQueryUserNotificationState(&mut st) >= 0
                && matches!(st, QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
            {
                out.fullscreen = true;
            }
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() {
                return out;
            }
            let mut class = [0u16; 64];
            let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
            let class = String::from_utf16_lossy(&class[..n]);
            // The desktop and taskbar cover the screen too, but aren't apps.
            let shell = matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd");
            if !shell && !out.fullscreen {
                let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
                let mut r: RECT = std::mem::zeroed();
                let mut mi: MONITORINFO = std::mem::zeroed();
                mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if !mon.is_null()
                    && GetWindowRect(hwnd, &mut r) != 0
                    && GetMonitorInfoW(mon, &mut mi) != 0
                {
                    let m = mi.rcMonitor;
                    out.fullscreen =
                        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom;
                }
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            out.own = pid == GetCurrentProcessId();
            if shell {
                out.fullscreen = false;
            }
            if pid != 0 {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if !h.is_null() {
                    let mut buf = [0u16; 1024];
                    let mut len = buf.len() as u32;
                    if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
                        != 0
                    {
                        let path = String::from_utf16_lossy(&buf[..len as usize]);
                        out.exe = path.rsplit(['\\', '/']).next().map(str::to_string);
                    }
                    CloseHandle(h);
                }
            }
        }
        out
    }

    /// True on battery power, false on mains; None if Windows doesn't know.
    pub fn on_battery() -> Option<bool> {
        // SAFETY: plain struct out-parameter.
        unsafe {
            let mut s: SYSTEM_POWER_STATUS = std::mem::zeroed();
            if GetSystemPowerStatus(&mut s) == 0 {
                return None;
            }
            match s.ACLineStatus {
                0 => Some(true),
                1 => Some(false),
                _ => None,
            }
        }
    }

    pub fn system_cpu_times() -> CpuTimes {
        let z = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut idle, mut kernel, mut user) = (z, z, z);
        // SAFETY: valid out-pointers.
        if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
            return CpuTimes::default();
        }
        // Kernel time includes idle time.
        CpuTimes {
            idle: ft(idle),
            total: ft(kernel) + ft(user),
        }
    }

    /// Bytes this process has read and written (files, devices; may include
    /// some network I/O, so it errs on the side of "ours").
    pub fn process_io_bytes() -> u64 {
        // SAFETY: plain struct out-parameter, pseudo-handle.
        unsafe {
            let mut c: IO_COUNTERS = std::mem::zeroed();
            if GetProcessIoCounters(GetCurrentProcess(), &mut c) == 0 {
                return 0;
            }
            c.ReadTransferCount + c.WriteTransferCount
        }
    }

    /// Reads one volume's performance counters (no admin rights needed).
    pub struct DiskMeter(HANDLE);

    // SAFETY: the handle is only used for DeviceIoControl, which is thread-safe.
    unsafe impl Send for DiskMeter {}

    impl DiskMeter {
        /// The volume holding `path` (or its nearest existing ancestor).
        pub fn new(path: &Path) -> Option<Self> {
            let mut p = path;
            while !p.exists() {
                p = p.parent()?;
            }
            let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
            let mut root = [0u16; 512];
            let mut vol = [0u16; 64];
            // SAFETY: NUL-terminated input, buffers with their lengths.
            unsafe {
                if GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) == 0
                    || GetVolumeNameForVolumeMountPointW(root.as_ptr(), vol.as_mut_ptr(), vol.len() as u32)
                        == 0
                {
                    return None;
                }
                // "\\?\Volume{...}\" -> "\\?\Volume{...}" (the volume itself).
                let mut n = vol.iter().position(|&c| c == 0)?;
                if n > 0 && vol[n - 1] == b'\\' as u16 {
                    n -= 1;
                    vol[n] = 0;
                }
                // No access rights needed for the performance query.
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
                    return None;
                }
                let m = DiskMeter(h);
                m.sample()?;
                Some(m)
            }
        }

        pub fn sample(&self) -> Option<DiskCounters> {
            // SAFETY: valid handle, out-buffer with its size.
            unsafe {
                let mut d: DISK_PERFORMANCE = std::mem::zeroed();
                let mut got = 0u32;
                let ok = DeviceIoControl(
                    self.0,
                    IOCTL_DISK_PERFORMANCE,
                    std::ptr::null(),
                    0,
                    (&mut d as *mut DISK_PERFORMANCE).cast(),
                    std::mem::size_of::<DISK_PERFORMANCE>() as u32,
                    &mut got,
                    std::ptr::null_mut(),
                );
                if ok == 0 || d.QueryTime == 0 {
                    return None;
                }
                Some(DiskCounters {
                    bytes: (d.BytesRead + d.BytesWritten) as u64,
                    idle: d.IdleTime as u64,
                    at: d.QueryTime as u64,
                })
            }
        }
    }

    impl Drop for DiskMeter {
        fn drop(&mut self) {
            // SAFETY: handle owned by this value.
            unsafe { CloseHandle(self.0) };
        }
    }

    // ---- metered network through INetworkCostManager (raw vtable) ----------

    const CLSID_NETWORK_LIST_MANAGER: GUID = GUID::from_u128(0xdcb00c01_570f_4a9b_8d69_199fdba5723b);
    const IID_INETWORK_COST_MANAGER: GUID = GUID::from_u128(0xdcb00008_570f_4a9b_8d69_199fdba5723b);
    const NLM_CONNECTION_COST_FIXED: u32 = 0x2;
    const NLM_CONNECTION_COST_VARIABLE: u32 = 0x4;
    const NLM_CONNECTION_COST_OVERDATALIMIT: u32 = 0x10000;
    const NLM_CONNECTION_COST_ROAMING: u32 = 0x40000;

    type Raw = *mut core::ffi::c_void;

    #[repr(C)]
    struct CostManagerVtbl {
        query_interface: usize,
        add_ref: usize,
        release: unsafe extern "system" fn(Raw) -> u32,
        get_cost: unsafe extern "system" fn(Raw, *mut u32, *const core::ffi::c_void) -> i32,
    }

    /// Asks Windows whether the internet connection is metered (set as
    /// metered in Settings, a mobile data plan, roaming or over its limit).
    /// Create and use it on one thread.
    pub struct CostMonitor {
        obj: Raw,
        uninit: bool,
    }

    impl CostMonitor {
        pub fn new() -> Option<Self> {
            // SAFETY: COM is initialised for this thread (balanced in Drop),
            // and the interface pointer is released in Drop.
            unsafe {
                let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
                let uninit = hr >= 0;
                let mut obj: Raw = std::ptr::null_mut();
                let hr = CoCreateInstance(
                    &CLSID_NETWORK_LIST_MANAGER,
                    std::ptr::null_mut(),
                    CLSCTX_ALL,
                    &IID_INETWORK_COST_MANAGER,
                    &mut obj,
                );
                if hr < 0 || obj.is_null() {
                    if uninit {
                        CoUninitialize();
                    }
                    return None;
                }
                Some(CostMonitor { obj, uninit })
            }
        }

        pub fn metered(&self) -> Option<bool> {
            // SAFETY: live interface pointer; the vtable starts with the
            // slots declared above.
            unsafe {
                let vt = *(self.obj as *const *const CostManagerVtbl);
                let mut cost = 0u32;
                if ((*vt).get_cost)(self.obj, &mut cost, std::ptr::null()) < 0 {
                    return None;
                }
                Some(
                    cost & (NLM_CONNECTION_COST_FIXED
                        | NLM_CONNECTION_COST_VARIABLE
                        | NLM_CONNECTION_COST_OVERDATALIMIT
                        | NLM_CONNECTION_COST_ROAMING)
                        != 0,
                )
            }
        }
    }

    impl Drop for CostMonitor {
        fn drop(&mut self) {
            // SAFETY: as in `new`.
            unsafe {
                let vt = *(self.obj as *const *const CostManagerVtbl);
                ((*vt).release)(self.obj);
                if self.uninit {
                    CoUninitialize();
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn foreground() -> Foreground {
        Foreground::default()
    }
    pub fn on_battery() -> Option<bool> {
        None
    }
    pub fn system_cpu_times() -> CpuTimes {
        CpuTimes::default()
    }
    pub fn process_io_bytes() -> u64 {
        0
    }
    pub struct DiskMeter;
    impl DiskMeter {
        pub fn new(_: &Path) -> Option<Self> {
            None
        }
        pub fn sample(&self) -> Option<DiskCounters> {
            None
        }
    }
    pub struct CostMonitor;
    impl CostMonitor {
        pub fn new() -> Option<Self> {
            None
        }
        pub fn metered(&self) -> Option<bool> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_can_be_read() {
        // Values depend on the machine; the calls must work and be sane.
        let _ = foreground();
        let _ = on_battery();
        let a = system_cpu_times();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let b = system_cpu_times();
        assert!(b.total > a.total);
        let busy = a.busy_percent(&b);
        assert!((0.0..=100.0).contains(&busy), "{busy}");
        assert!(process_io_bytes() > 0);
        let m = CostMonitor::new().expect("network cost manager");
        assert!(m.metered().is_some());
    }

    #[test]
    fn disk_meter_reads_the_volume() {
        let dir = std::env::temp_dir();
        let Some(m) = DiskMeter::new(&dir) else {
            eprintln!("disk performance counters unavailable here");
            return;
        };
        let a = m.sample().unwrap();
        let f = dir.join(format!("rivet-diskmeter-{}", std::process::id()));
        std::fs::write(&f, vec![7u8; 4 << 20]).unwrap();
        std::fs::OpenOptions::new().write(true).open(&f).unwrap().sync_all().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let b = m.sample().unwrap();
        let _ = std::fs::remove_file(&f);
        let span = (b.at - a.at) as f64 / 1e7;
        assert!((0.2..5.0).contains(&span), "query time units: {span} s");
        assert!(b.bytes >= a.bytes);
        let busy = a.busy_percent(&b);
        assert!((0.0..=100.0).contains(&busy), "{busy}");
    }
}
