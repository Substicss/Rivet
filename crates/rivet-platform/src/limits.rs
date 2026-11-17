//! OS-level resource controls for the current process: CPU hard cap (Job
//! Object), priority class, background mode, EcoQoS, CPU-set (core)
//! selection, I/O priority per file, CPU time and working-set trimming.
//! Every setter can be called again at any time to change or undo it.

use std::fs::File;
use std::io;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Idle,
    BelowNormal,
    Normal,
    AboveNormal,
    High,
}

/// One logical processor as Windows schedules it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuSet {
    pub id: u32,
    pub group: u16,
    pub logical_index: u8,
    pub core_index: u8,
    /// Higher = faster core (P-core on hybrid CPUs); all equal otherwise.
    pub efficiency_class: u8,
}

pub fn logical_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::Foundation::{FILETIME, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_IO_PRIORITY_HINT_INFO, FileIoPriorityHintInfo, IoPriorityHintLow,
        IoPriorityHintNormal, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
        JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
        JobObjectCpuRateControlInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows_sys::Win32::System::SystemInformation::GetSystemCpuSetInformation;
    use windows_sys::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess,
        GetCurrentProcessorNumber, GetProcessDefaultCpuSets, GetProcessTimes, HIGH_PRIORITY_CLASS,
        IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, PROCESS_MODE_BACKGROUND_BEGIN,
        PROCESS_MODE_BACKGROUND_END, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
        ProcessPowerThrottling, SetPriorityClass, SetProcessDefaultCpuSets, SetProcessInformation,
    };

    fn check(ok: i32) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn set_priority(p: Priority) -> io::Result<()> {
        let class = match p {
            Priority::Idle => IDLE_PRIORITY_CLASS,
            Priority::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
            Priority::Normal => NORMAL_PRIORITY_CLASS,
            Priority::AboveNormal => ABOVE_NORMAL_PRIORITY_CLASS,
            Priority::High => HIGH_PRIORITY_CLASS,
        };
        // SAFETY: pseudo-handle of the current process.
        check(unsafe { SetPriorityClass(GetCurrentProcess(), class) })
    }

    static BACKGROUND: AtomicBool = AtomicBool::new(false);

    /// Background mode lowers CPU, I/O *and* memory priority together.
    pub fn set_background_mode(on: bool) -> io::Result<()> {
        if BACKGROUND.swap(on, Ordering::SeqCst) == on {
            return Ok(()); // already in that mode
        }
        let mode = if on {
            PROCESS_MODE_BACKGROUND_BEGIN
        } else {
            PROCESS_MODE_BACKGROUND_END
        };
        // SAFETY: as above.
        check(unsafe { SetPriorityClass(GetCurrentProcess(), mode) })
    }

    /// EcoQoS: lets Windows run the process on efficient cores / low clocks.
    pub fn set_eco_qos(on: bool) -> io::Result<()> {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: if on {
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            } else {
                0
            },
        };
        // SAFETY: valid struct with its size.
        check(unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        })
    }

    struct Job(HANDLE);
    // SAFETY: a job handle may be used from any thread.
    unsafe impl Send for Job {}
    static JOB: Mutex<Option<Job>> = Mutex::new(None);

    /// Hard cap on this process's CPU use, as a percentage of the whole
    /// machine (100 = every logical CPU busy). `None` removes the cap. The
    /// process is put into a Job Object the first time; it stays in it.
    pub fn set_cpu_cap(percent: Option<u32>) -> io::Result<()> {
        let mut g = JOB.lock().unwrap();
        if g.is_none() {
            if percent.is_none() {
                return Ok(());
            }
            // SAFETY: anonymous job, then assign the current process to it.
            let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if h.is_null() {
                return Err(io::Error::last_os_error());
            }
            check(unsafe { AssignProcessToJobObject(h, GetCurrentProcess()) })?;
            *g = Some(Job(h));
        }
        let mut info: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION = unsafe { std::mem::zeroed() };
        match percent {
            Some(p) => {
                info.ControlFlags =
                    JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
                // Units of 1/100 percent; at least 1% so the process can run.
                info.Anonymous.CpuRate = p.clamp(1, 100) * 100;
            }
            None => info.ControlFlags = 0,
        }
        // SAFETY: valid job handle and struct.
        check(unsafe {
            SetInformationJobObject(
                g.as_ref().unwrap().0,
                JobObjectCpuRateControlInformation,
                (&info as *const JOBOBJECT_CPU_RATE_CONTROL_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
            )
        })
    }

    /// All logical processors, from `GetSystemCpuSetInformation`.
    pub fn cpu_sets() -> Vec<CpuSet> {
        let mut len = 0u32;
        // SAFETY: size query, then fill a buffer of that size.
        unsafe {
            GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, GetCurrentProcess(), 0)
        };
        if len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; len as usize];
        let ok = unsafe {
            GetSystemCpuSetInformation(
                buf.as_mut_ptr().cast(),
                len,
                &mut len,
                GetCurrentProcess(),
                0,
            )
        };
        if ok == 0 {
            return Vec::new();
        }
        // Variable-size records: Size(u32) Type(u32) Id(u32) Group(u16)
        // LogicalProcessorIndex(u8) CoreIndex(u8) LLC(u8) Numa(u8) EfficiencyClass(u8) ...
        let mut out = Vec::new();
        let mut i = 0usize;
        while i + 19 <= len as usize {
            let size = u32::from_le_bytes(buf[i..i + 4].try_into().unwrap()) as usize;
            if size == 0 {
                break;
            }
            let ty = u32::from_le_bytes(buf[i + 4..i + 8].try_into().unwrap());
            if ty == 0 {
                out.push(CpuSet {
                    id: u32::from_le_bytes(buf[i + 8..i + 12].try_into().unwrap()),
                    group: u16::from_le_bytes(buf[i + 12..i + 14].try_into().unwrap()),
                    logical_index: buf[i + 14],
                    core_index: buf[i + 15],
                    efficiency_class: buf[i + 18],
                });
            }
            i += size;
        }
        out
    }

    /// Restrict the process's threads to these logical processors (indices
    /// within group 0, as Task Manager numbers them). `None` lifts it.
    pub fn set_cpu_selection(logical: Option<&[usize]>) -> io::Result<()> {
        let ids: Vec<u32> = match logical {
            None => Vec::new(),
            Some(sel) => {
                let ids: Vec<u32> = cpu_sets()
                    .into_iter()
                    .filter(|c| c.group == 0 && sel.contains(&(c.logical_index as usize)))
                    .map(|c| c.id)
                    .collect();
                if ids.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "none of those CPUs exist",
                    ));
                }
                ids
            }
        };
        // SAFETY: valid id array (or null/0 to clear).
        check(unsafe {
            SetProcessDefaultCpuSets(
                GetCurrentProcess(),
                if ids.is_empty() {
                    std::ptr::null()
                } else {
                    ids.as_ptr()
                },
                ids.len() as u32,
            )
        })
    }

    /// Logical processor indices currently selected (empty = all).
    pub fn cpu_selection() -> Vec<usize> {
        let mut ids = vec![0u32; 256];
        let mut n = 0u32;
        // SAFETY: buffer of 256 ids.
        let ok =
            unsafe { GetProcessDefaultCpuSets(GetCurrentProcess(), ids.as_mut_ptr(), 256, &mut n) };
        if ok == 0 || n == 0 {
            return Vec::new();
        }
        ids.truncate(n as usize);
        let sets = cpu_sets();
        let mut v: Vec<usize> = ids
            .iter()
            .filter_map(|id| {
                sets.iter()
                    .find(|c| c.id == *id)
                    .map(|c| c.logical_index as usize)
            })
            .collect();
        v.sort_unstable();
        v
    }

    pub fn current_processor() -> u32 {
        // SAFETY: no arguments.
        unsafe { GetCurrentProcessorNumber() }
    }

    /// User + kernel CPU time used by this process so far.
    pub fn process_cpu_time() -> Duration {
        let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        // SAFETY: four FILETIME out-parameters.
        unsafe {
            let (mut a, mut b, mut k, mut u): (FILETIME, FILETIME, FILETIME, FILETIME) = (
                std::mem::zeroed(),
                std::mem::zeroed(),
                std::mem::zeroed(),
                std::mem::zeroed(),
            );
            if GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u) == 0 {
                return Duration::ZERO;
            }
            Duration::from_nanos((ft(k) + ft(u)) * 100)
        }
    }

    /// Give unused pages back to the OS (after a job, when idle).
    pub fn trim_working_set() {
        // SAFETY: current process.
        unsafe { K32EmptyWorkingSet(GetCurrentProcess()) };
    }

    /// Low (or normal) I/O priority for this file's reads and writes.
    pub fn set_file_io_low(f: &File, low: bool) -> io::Result<()> {
        let info = FILE_IO_PRIORITY_HINT_INFO {
            PriorityHint: if low {
                IoPriorityHintLow
            } else {
                IoPriorityHintNormal
            },
        };
        // SAFETY: valid handle owned by `f`; struct with its size.
        check(unsafe {
            SetFileInformationByHandle(
                f.as_raw_handle(),
                FileIoPriorityHintInfo,
                (&info as *const FILE_IO_PRIORITY_HINT_INFO).cast(),
                std::mem::size_of::<FILE_IO_PRIORITY_HINT_INFO>() as u32,
            )
        })
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn set_priority(_p: Priority) -> io::Result<()> {
        Ok(())
    }
    pub fn set_background_mode(_on: bool) -> io::Result<()> {
        Ok(())
    }
    pub fn set_eco_qos(_on: bool) -> io::Result<()> {
        Ok(())
    }
    pub fn set_cpu_cap(_p: Option<u32>) -> io::Result<()> {
        Ok(())
    }
    pub fn cpu_sets() -> Vec<CpuSet> {
        Vec::new()
    }
    pub fn set_cpu_selection(_l: Option<&[usize]>) -> io::Result<()> {
        Ok(())
    }
    pub fn cpu_selection() -> Vec<usize> {
        Vec::new()
    }
    pub fn current_processor() -> u32 {
        0
    }
    pub fn process_cpu_time() -> Duration {
        Duration::ZERO
    }
    pub fn trim_working_set() {}
    pub fn set_file_io_low(_f: &File, _low: bool) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_sets_match_logical_count() {
        let sets = cpu_sets();
        assert!(!sets.is_empty());
        assert!(sets.len() >= logical_cpus().min(64));
    }

    #[test]
    fn cpu_time_advances() {
        let t0 = process_cpu_time();
        let mut x = 0u64;
        for i in 0..30_000_000u64 {
            x = x.wrapping_mul(31).wrapping_add(i);
        }
        std::hint::black_box(x);
        assert!(process_cpu_time() > t0);
    }

    #[test]
    fn file_io_priority() {
        let p = std::env::temp_dir().join(format!("rivet-io-{}", std::process::id()));
        let f = File::create(&p).unwrap();
        set_file_io_low(&f, true).unwrap();
        set_file_io_low(&f, false).unwrap();
        drop(f);
        let _ = std::fs::remove_file(p);
    }
}
