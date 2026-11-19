//! Plumbing for the elevated helper that installs into protected folders
//! (see DESIGN.md 0.4): starting it through UAC, a pair of one-way named
//! pipes that only the current user can open (each side checks the other's
//! process ID), unguessable names, and a write-access probe.
//!
//! One pipe per direction, because a blocked read on a synchronous pipe
//! handle holds up writes on the same handle.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// `n` random bytes as hex (from the system's cryptographic generator).
pub fn random_hex(n: usize) -> String {
    imp::random(n).iter().map(|b| format!("{b:02x}")).collect()
}

/// Can this process create files in `dir` (or its nearest existing
/// ancestor)? Probes by creating and deleting a temporary file.
pub fn can_write(dir: &Path) -> bool {
    let mut p = dir;
    while !p.exists() {
        match p.parent() {
            Some(q) => p = q,
            None => return false,
        }
    }
    let probe = p.join(format!(".rivet-probe-{}", random_hex(8)));
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Test hook: start the helper without UAC (it then runs unelevated, which
/// exercises everything but the prompt).
pub const NO_UAC_ENV: &str = "RIVET_ELEVATE_NO_UAC";

pub use imp::{Capture, Pipe, PipeServer, Process, capture_std, connect, current_user_sid, run_elevated};

/// The two pipe names for a base name.
pub fn pipe_names(base: &str) -> (String, String) {
    (format!(r"\\.\pipe\{base}-up"), format!(r"\\.\pipe\{base}-down"))
}

/// Wait up to `timeout` for `f` to succeed, giving up early if `alive`
/// says the other side is gone.
fn retry<T>(timeout: Duration, alive: &dyn Fn() -> bool, mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let t0 = Instant::now();
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                if t0.elapsed() > timeout || !alive() {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, HWND,
        INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        OPEN_EXISTING, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
        GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetExitCodeProcess, GetProcessId, OpenProcessToken,
        WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    pub fn random(n: usize) -> Vec<u8> {
        let mut b = vec![0u8; n];
        // SAFETY: buffer with its length; system RNG, no algorithm handle.
        let st = unsafe {
            BCryptGenRandom(std::ptr::null_mut(), b.as_mut_ptr(), n as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
        };
        assert!(st >= 0, "the system random generator failed");
        b
    }

    /// The current user's SID as a string ("S-1-5-21-...").
    pub fn current_user_sid() -> io::Result<String> {
        // SAFETY: token handle closed below; buffer sized by the first call.
        unsafe {
            let mut t: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut need = 0u32;
            GetTokenInformation(t, TokenUser, std::ptr::null_mut(), 0, &mut need);
            let mut buf = vec![0u64; (need as usize).div_ceil(8)];
            let ok = GetTokenInformation(t, TokenUser, buf.as_mut_ptr().cast(), need, &mut need);
            CloseHandle(t);
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let tu = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut s: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(tu.User.Sid, &mut s) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut n = 0;
            while *s.add(n) != 0 {
                n += 1;
            }
            let r = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
            LocalFree(s.cast());
            Ok(r)
        }
    }

    /// A process handle (from UAC, or a plain start in tests).
    pub struct Process {
        pub(crate) h: HANDLE,
        pub pid: u32,
    }

    // SAFETY: a process handle can be used from any thread.
    unsafe impl Send for Process {}
    unsafe impl Sync for Process {}

    impl Process {
        pub fn running(&self) -> bool {
            // SAFETY: valid handle.
            unsafe { WaitForSingleObject(self.h, 0) != WAIT_OBJECT_0 }
        }

        /// Wait for exit (up to `timeout`); the exit code if it ended.
        pub fn wait(&self, timeout: Duration) -> Option<u32> {
            // SAFETY: valid handle; out-parameter.
            unsafe {
                if WaitForSingleObject(self.h, timeout.as_millis().min(u32::MAX as u128) as u32) != WAIT_OBJECT_0 {
                    return None;
                }
                let mut code = 0u32;
                GetExitCodeProcess(self.h, &mut code);
                Some(code)
            }
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: handle owned by this value.
            unsafe { CloseHandle(self.h) };
        }
    }

    /// Start `exe` with `params` as administrator: Windows shows the UAC
    /// prompt (owned by `owner`, if given). ERROR_CANCELLED if declined.
    pub fn run_elevated(exe: &Path, params: &str, owner: Option<isize>) -> io::Result<Process> {
        if std::env::var_os(super::NO_UAC_ENV).is_some() {
            return start_plain(exe, params);
        }
        let file: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        let (verb, p) = (w("runas"), w(params));
        // SAFETY: strings outlive the call; the process handle is owned below.
        unsafe {
            let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
            sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
            sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
            sei.hwnd = owner.unwrap_or(0) as HWND;
            sei.lpVerb = verb.as_ptr();
            sei.lpFile = file.as_ptr();
            sei.lpParameters = p.as_ptr();
            sei.nShow = 0; // SW_HIDE: the helper has no window of its own
            if ShellExecuteExW(&mut sei) == 0 {
                let e = GetLastError();
                return Err(if e == ERROR_CANCELLED {
                    io::Error::new(io::ErrorKind::PermissionDenied, "administrator rights were declined")
                } else {
                    io::Error::from_raw_os_error(e as i32)
                });
            }
            if sei.hProcess.is_null() {
                return Err(io::Error::other("Windows didn't start the helper"));
            }
            Ok(Process {
                pid: GetProcessId(sei.hProcess),
                h: sei.hProcess,
            })
        }
    }

    fn start_plain(exe: &Path, params: &str) -> io::Result<Process> {
        use std::os::windows::io::IntoRawHandle;
        use std::os::windows::process::CommandExt;
        let child = std::process::Command::new(exe)
            .raw_arg(params)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()?;
        let pid = child.id();
        Ok(Process {
            h: child.into_raw_handle() as HANDLE,
            pid,
        })
    }

    /// One end of a pipe (one direction).
    pub struct Pipe {
        h: HANDLE,
    }

    // SAFETY: a pipe handle can be used from any thread (one at a time here).
    unsafe impl Send for Pipe {}

    impl io::Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut got = 0u32;
            // SAFETY: valid handle and buffer.
            let ok = unsafe {
                ReadFile(self.h, buf.as_mut_ptr(), buf.len().min(u32::MAX as usize) as u32, &mut got, std::ptr::null_mut())
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                // The other side closed: end of stream.
                if matches!(e.raw_os_error(), Some(109) | Some(232)) {
                    return Ok(0);
                }
                return Err(e);
            }
            Ok(got as usize)
        }
    }

    impl io::Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut put = 0u32;
            // SAFETY: valid handle and buffer.
            let ok = unsafe {
                WriteFile(self.h, buf.as_ptr(), buf.len().min(u32::MAX as usize) as u32, &mut put, std::ptr::null_mut())
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(put as usize)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for Pipe {
        fn drop(&mut self) {
            if self.h != INVALID_HANDLE_VALUE {
                // SAFETY: handle owned by this value.
                unsafe { CloseHandle(self.h) };
            }
        }
    }

    /// This process's stdout and stderr, redirected into pipes (the helper
    /// forwards what it prints to its parent).
    pub struct Capture {
        pub out: Pipe,
        pub err: Pipe,
        writers: [HANDLE; 2],
    }

    // SAFETY: handles moved between threads only as a whole.
    unsafe impl Send for Capture {}

    pub fn capture_std() -> io::Result<Capture> {
        use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
        use windows_sys::Win32::System::Pipes::CreatePipe;
        let mut ends = [[std::ptr::null_mut(); 2]; 2];
        // SAFETY: out-parameters; handles owned by the returned value.
        unsafe {
            for e in &mut ends {
                if CreatePipe(&mut e[0], &mut e[1], std::ptr::null(), 0) == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            SetStdHandle(STD_OUTPUT_HANDLE, ends[0][1]);
            SetStdHandle(STD_ERROR_HANDLE, ends[1][1]);
        }
        Ok(Capture {
            out: Pipe { h: ends[0][0] },
            err: Pipe { h: ends[1][0] },
            writers: [ends[0][1], ends[1][1]],
        })
    }

    impl Capture {
        /// Split off the readers; call [`Capture::close`] (after flushing)
        /// so they reach the end.
        pub fn readers(&mut self) -> (Pipe, Pipe) {
            let none = || Pipe { h: INVALID_HANDLE_VALUE };
            (std::mem::replace(&mut self.out, none()), std::mem::replace(&mut self.err, none()))
        }

        pub fn close(&mut self) {
            use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
            // SAFETY: the writers are ours; std handles are pointed away first.
            unsafe {
                SetStdHandle(STD_OUTPUT_HANDLE, std::ptr::null_mut());
                SetStdHandle(STD_ERROR_HANDLE, std::ptr::null_mut());
                for h in &mut self.writers {
                    if !h.is_null() {
                        CloseHandle(*h);
                        *h = std::ptr::null_mut();
                    }
                }
            }
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            self.close();
        }
    }

    /// The helper's side: both pipes, created first (refusing names that
    /// already exist), open to the current user only, local clients only.
    pub struct PipeServer {
        up: HANDLE,
        down: HANDLE,
    }

    // SAFETY: handles moved between threads only as a whole.
    unsafe impl Send for PipeServer {}

    impl PipeServer {
        pub fn create(base: &str) -> io::Result<PipeServer> {
            let sid = current_user_sid()?;
            let sddl = w(&format!("D:P(A;;GA;;;{sid})"));
            let (up_name, down_name) = super::pipe_names(base);
            // SAFETY: the descriptor is freed after both pipes are created.
            unsafe {
                let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                let sa = SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd,
                    bInheritHandle: 0,
                };
                let make = |name: &str, access| {
                    let n = w(name);
                    let h = CreateNamedPipeW(
                        n.as_ptr(),
                        access | FILE_FLAG_FIRST_PIPE_INSTANCE,
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                        1,
                        64 * 1024,
                        64 * 1024,
                        0,
                        &sa,
                    );
                    if h == INVALID_HANDLE_VALUE {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(h)
                    }
                };
                let up = make(&up_name, PIPE_ACCESS_OUTBOUND);
                let down = make(&down_name, PIPE_ACCESS_INBOUND);
                LocalFree(sd);
                match (up, down) {
                    (Ok(up), Ok(down)) => Ok(PipeServer { up, down }),
                    (Ok(h), Err(e)) | (Err(e), Ok(h)) => {
                        CloseHandle(h);
                        Err(e)
                    }
                    (Err(e), Err(_)) => Err(e),
                }
            }
        }

        /// Wait for the client on both pipes (blocks: the caller arranges a
        /// time limit). Returns (to client, from client, client PID).
        pub fn accept(self) -> io::Result<(Pipe, Pipe, u32)> {
            let (up, down) = (self.up, self.down);
            std::mem::forget(self);
            let (up, down) = (Pipe { h: up }, Pipe { h: down });
            // SAFETY: valid server handles; out-parameters.
            unsafe {
                for p in [&up, &down] {
                    if ConnectNamedPipe(p.h, std::ptr::null_mut()) == 0 && GetLastError() != ERROR_PIPE_CONNECTED {
                        return Err(io::Error::last_os_error());
                    }
                }
                let (mut a, mut b) = (0u32, 0u32);
                if GetNamedPipeClientProcessId(up.h, &mut a) == 0 || GetNamedPipeClientProcessId(down.h, &mut b) == 0 {
                    return Err(io::Error::last_os_error());
                }
                if a != b {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "two different processes connected"));
                }
                Ok((up, down, a))
            }
        }
    }

    impl Drop for PipeServer {
        fn drop(&mut self) {
            // SAFETY: handles owned by this value.
            unsafe {
                CloseHandle(self.up);
                CloseHandle(self.down);
            }
        }
    }

    /// The parent's side: connect to both pipes of the helper with process
    /// ID `server_pid`, retrying until it has created them. Returns (from
    /// helper, to helper).
    pub fn connect(base: &str, server: &Process, timeout: Duration) -> io::Result<(Pipe, Pipe)> {
        let (up_name, down_name) = super::pipe_names(base);
        let open = |name: &str, access: u32| -> io::Result<Pipe> {
            let n = w(name);
            // SAFETY: valid name; the handle is owned by the returned Pipe.
            let h = unsafe {
                CreateFileW(n.as_ptr(), access, 0, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut())
            };
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let p = Pipe { h };
            let mut pid = 0u32;
            // SAFETY: valid handle.
            if unsafe { GetNamedPipeServerProcessId(p.h, &mut pid) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if pid != server.pid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "another program holds the helper's pipe",
                ));
            }
            Ok(p)
        };
        let alive = || server.running();
        let from = super::retry(timeout, &alive, || open(&up_name, FILE_GENERIC_READ))?;
        let to = super::retry(timeout, &alive, || open(&down_name, FILE_GENERIC_WRITE))?;
        Ok((from, to))
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn random(n: usize) -> Vec<u8> {
        use std::hash::{BuildHasher, Hasher};
        (0..n)
            .map(|i| {
                let mut h = std::collections::hash_map::RandomState::new().build_hasher();
                h.write_usize(i);
                h.finish() as u8
            })
            .collect()
    }
    pub fn current_user_sid() -> io::Result<String> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    pub struct Process {
        pub pid: u32,
    }
    impl Process {
        pub fn running(&self) -> bool {
            false
        }
        pub fn wait(&self, _: Duration) -> Option<u32> {
            None
        }
    }
    pub fn run_elevated(_: &Path, _: &str, _: Option<isize>) -> io::Result<Process> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    pub struct Pipe;
    impl io::Read for Pipe {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Ok(0)
        }
    }
    impl io::Write for Pipe {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    pub struct PipeServer;
    impl PipeServer {
        pub fn create(_: &str) -> io::Result<PipeServer> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        pub fn accept(self) -> io::Result<(Pipe, Pipe, u32)> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }
    pub fn connect(_: &str, _: &Process, _: Duration) -> io::Result<(Pipe, Pipe)> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    pub struct Capture;
    impl Capture {
        pub fn readers(&mut self) -> (Pipe, Pipe) {
            (Pipe, Pipe)
        }
        pub fn close(&mut self) {}
    }
    pub fn capture_std() -> io::Result<Capture> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn random_names_differ() {
        let (a, b) = (random_hex(16), random_hex(16));
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }

    #[test]
    fn write_probe() {
        assert!(can_write(&std::env::temp_dir().join("not/yet/there")));
        let sys = std::path::PathBuf::from(std::env::var("SystemRoot").unwrap()).join("System32");
        if !crate::storage::is_elevated() {
            assert!(!can_write(&sys));
        }
    }

    #[test]
    fn pipes_carry_bytes_and_refuse_a_second_server() {
        let base = format!("rivet-test-{}", random_hex(8));
        let server = PipeServer::create(&base).unwrap();
        // The name is taken: a squatter (or a second helper) can't create it.
        assert!(PipeServer::create(&base).is_err());
        let me = Process {
            pid: std::process::id(),
            // A handle to this process, for `running()`.
            h: unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() },
        };
        let t = std::thread::spawn(move || {
            let (mut up, mut down, pid) = server.accept().unwrap();
            assert_eq!(pid, std::process::id());
            up.write_all(b"hello parent").unwrap();
            let mut b = [0u8; 5];
            down.read_exact(&mut b).unwrap();
            assert_eq!(&b, b"hi ok");
        });
        let (mut from, mut to) = connect(&base, &me, Duration::from_secs(5)).unwrap();
        std::mem::forget(me); // pseudo-handle: nothing to close
        let mut b = [0u8; 12];
        from.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"hello parent");
        to.write_all(b"hi ok").unwrap();
        t.join().unwrap();
        // After the server is gone, reads end cleanly.
        assert_eq!(from.read(&mut b).unwrap(), 0);
    }
}
