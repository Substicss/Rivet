//! Resource limits ("partitioning the machine"), shared by every stage and
//! adjustable while a job runs.
//!
//! * Throughput caps (download, per connection, upload, disk writes) are
//!   token buckets. With a cap of 0 (unlimited), `take` is one relaxed atomic
//!   load and a branch: the unlimited path does no other work.
//! * Process-level controls (CPU hard cap via a Job Object, priority class,
//!   background mode, EcoQoS, core selection) are applied to the OS by
//!   [`Limits::apply_os`] whenever settings change.
//! * RAM: a byte budget for the I/O buffer pool. The pipeline adapts
//!   (smaller read-ahead window, fewer buffers) instead of failing.
//!
//! Limits only slow a job down; they never change the bytes written.

use crate::control::Control;
use rivet_platform::limits::{self as os, Priority};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Token bucket in bytes per second. Rate 0 = unlimited.
pub struct Bucket {
    rate: AtomicU64,
    state: Mutex<(f64, Instant)>,
    /// Total time callers spent waiting (for "limited by ..." reporting).
    pub waited_ns: AtomicU64,
}

impl Default for Bucket {
    fn default() -> Self {
        Self::new(0)
    }
}

impl std::fmt::Debug for Bucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bucket({} B/s)", self.rate())
    }
}

impl Bucket {
    pub fn new(rate: u64) -> Self {
        Self {
            rate: AtomicU64::new(rate),
            state: Mutex::new((0.0, Instant::now())),
            waited_ns: AtomicU64::new(0),
        }
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Relaxed)
    }

    pub fn set_rate(&self, bps: u64) {
        if self.rate.swap(bps, Relaxed) != bps {
            let mut s = self.state.lock().unwrap();
            // Start the new rate fresh: no burst, no debt from the old rate.
            *s = (0.0, Instant::now());
        }
    }

    /// How many bytes to move per step so a capped stream stays smooth
    /// (about 50 ms worth), or `usize::MAX` when unlimited.
    #[inline]
    pub fn chunk(&self) -> usize {
        match self.rate.load(Relaxed) {
            0 => usize::MAX,
            r => ((r / 20) as usize).clamp(4096, 1 << 20),
        }
    }

    /// Account for `n` bytes, sleeping as needed to hold the rate.
    #[inline]
    pub fn take(&self, n: u64, control: &Control) {
        if self.rate.load(Relaxed) != 0 {
            self.take_slow(n, control);
        }
    }

    #[cold]
    fn take_slow(&self, n: u64, control: &Control) {
        let refill = |s: &mut (f64, Instant), rate: u64| {
            let now = Instant::now();
            let burst = (rate as f64 / 20.0).max(16_384.0);
            s.0 = (s.0 + now.duration_since(s.1).as_secs_f64() * rate as f64).min(burst);
            s.1 = now;
        };
        {
            let rate = self.rate.load(Relaxed);
            let mut s = self.state.lock().unwrap();
            refill(&mut s, rate);
            s.0 -= n as f64; // go into debt; repaid below
        }
        loop {
            let rate = self.rate.load(Relaxed);
            if rate == 0 || control.stopped().is_some() {
                return;
            }
            let wait = {
                let mut s = self.state.lock().unwrap();
                refill(&mut s, rate);
                if s.0 >= 0.0 {
                    return;
                }
                Duration::from_secs_f64(-s.0 / rate as f64)
            };
            let slice = wait.min(Duration::from_millis(25));
            std::thread::sleep(slice);
            self.waited_ns.fetch_add(slice.as_nanos() as u64, Relaxed);
        }
    }
}

/// Plain settings, e.g. from a profile, the CLI or the GUI. 0 = unlimited/auto.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitSettings {
    /// Total download, bytes/s.
    pub download_bps: u64,
    /// Per connection, bytes/s.
    pub per_connection_bps: u64,
    /// Upload (torrents), bytes/s.
    pub upload_bps: u64,
    /// Disk writes, bytes/s.
    pub disk_bps: u64,
    pub max_connections: u32,
    /// Buffer budget in bytes.
    pub ram_bytes: u64,
    /// Hard cap, percent of the whole machine.
    pub cpu_percent: u32,
    /// Worker threads (decoders, output writers).
    pub threads: u32,
    pub priority: Priority,
    /// Windows background mode: low CPU, I/O and memory priority together.
    pub background: bool,
    pub eco_qos: bool,
    /// Low I/O priority on every file the job writes.
    pub io_low: bool,
    /// Only run on these logical CPUs (Task Manager numbering).
    pub cores: Option<Vec<usize>>,
}

impl Default for LimitSettings {
    fn default() -> Self {
        Self {
            download_bps: 0,
            per_connection_bps: 0,
            upload_bps: 0,
            disk_bps: 0,
            max_connections: 0,
            ram_bytes: 0,
            cpu_percent: 0,
            threads: 0,
            priority: Priority::Normal,
            background: false,
            eco_qos: false,
            io_low: false,
            cores: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// No limits, all cores, high priority.
    MaxSpeed,
    /// The default: about 75% of cores, normal priority, a RAM budget.
    Balanced,
    /// Capped network, disk and CPU; below-normal priority; EcoQoS.
    Quiet,
    /// Minimal footprint, for running while gaming or working.
    Background,
}

pub const MIB: u64 = 1 << 20;

impl Profile {
    pub fn parse(s: &str) -> Option<Profile> {
        match s.to_ascii_lowercase().as_str() {
            "max" | "max-speed" | "maxspeed" | "fast" => Some(Profile::MaxSpeed),
            "balanced" | "default" => Some(Profile::Balanced),
            "quiet" => Some(Profile::Quiet),
            "background" | "bg" => Some(Profile::Background),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Profile::MaxSpeed => "max-speed",
            Profile::Balanced => "balanced",
            Profile::Quiet => "quiet",
            Profile::Background => "background",
        }
    }

    pub fn settings(self) -> LimitSettings {
        let n = os::logical_cpus() as u32;
        let base = LimitSettings::default();
        match self {
            Profile::MaxSpeed => LimitSettings {
                max_connections: 16,
                ram_bytes: 128 * MIB,
                threads: n,
                priority: Priority::High,
                ..base
            },
            Profile::Balanced => LimitSettings {
                max_connections: 8,
                ram_bytes: 64 * MIB,
                threads: (n * 3 / 4).max(1),
                ..base
            },
            Profile::Quiet => LimitSettings {
                download_bps: 25 * MIB,
                disk_bps: 50 * MIB,
                max_connections: 4,
                ram_bytes: 32 * MIB,
                cpu_percent: 25,
                threads: (n / 4).max(2),
                priority: Priority::BelowNormal,
                eco_qos: true,
                io_low: true,
                ..base
            },
            Profile::Background => LimitSettings {
                download_bps: 5 * MIB,
                disk_bps: 15 * MIB,
                max_connections: 2,
                ram_bytes: 16 * MIB,
                cpu_percent: 10,
                threads: 2,
                priority: Priority::Idle,
                background: true,
                eco_qos: true,
                io_low: true,
                ..base
            },
        }
    }
}

fn prio_to_u8(p: Priority) -> u8 {
    match p {
        Priority::Idle => 0,
        Priority::BelowNormal => 1,
        Priority::Normal => 2,
        Priority::AboveNormal => 3,
        Priority::High => 4,
    }
}

fn u8_to_prio(v: u8) -> Priority {
    match v {
        0 => Priority::Idle,
        1 => Priority::BelowNormal,
        3 => Priority::AboveNormal,
        4 => Priority::High,
        _ => Priority::Normal,
    }
}

/// Live limits for a job. Share it (`Arc`) between the job and whatever
/// adjusts it; every change takes effect within about a second.
#[derive(Debug)]
pub struct Limits {
    pub download: Bucket,
    pub upload: Bucket,
    pub disk: Bucket,
    pub per_connection_bps: AtomicU64,
    pub max_connections: AtomicU32,
    pub ram_bytes: AtomicU64,
    pub cpu_percent: AtomicU32,
    pub threads: AtomicU32,
    priority: AtomicU8,
    pub background: AtomicBool,
    pub eco_qos: AtomicBool,
    pub io_low: AtomicBool,
    cores: Mutex<Option<Vec<usize>>>,
    /// Time connections spent paused at the streaming window (extraction is
    /// the bottleneck), for reporting.
    pub window_wait_ns: AtomicU64,
    /// OS settings currently applied, to avoid redundant calls.
    applied: Mutex<Option<LimitSettings>>,
}

impl Limits {
    pub fn new(s: &LimitSettings) -> Self {
        let l = Self {
            download: Bucket::new(0),
            upload: Bucket::new(0),
            disk: Bucket::new(0),
            per_connection_bps: AtomicU64::new(0),
            max_connections: AtomicU32::new(0),
            ram_bytes: AtomicU64::new(0),
            cpu_percent: AtomicU32::new(0),
            threads: AtomicU32::new(0),
            priority: AtomicU8::new(prio_to_u8(Priority::Normal)),
            background: AtomicBool::new(false),
            eco_qos: AtomicBool::new(false),
            io_low: AtomicBool::new(false),
            cores: Mutex::new(None),
            window_wait_ns: AtomicU64::new(0),
            applied: Mutex::new(None),
        };
        l.store(s);
        l
    }

    /// True when every limit is off (nothing to apply).
    pub fn is_unlimited(&self) -> bool {
        self.settings() == LimitSettings::default()
    }

    fn store(&self, s: &LimitSettings) {
        self.download.set_rate(s.download_bps);
        self.upload.set_rate(s.upload_bps);
        self.disk.set_rate(s.disk_bps);
        self.per_connection_bps.store(s.per_connection_bps, Relaxed);
        self.max_connections.store(s.max_connections, Relaxed);
        self.ram_bytes.store(s.ram_bytes, Relaxed);
        self.cpu_percent.store(s.cpu_percent, Relaxed);
        self.threads.store(s.threads, Relaxed);
        self.priority.store(prio_to_u8(s.priority), Relaxed);
        self.background.store(s.background, Relaxed);
        self.eco_qos.store(s.eco_qos, Relaxed);
        self.io_low.store(s.io_low, Relaxed);
        *self.cores.lock().unwrap() = s.cores.clone();
    }

    pub fn settings(&self) -> LimitSettings {
        LimitSettings {
            download_bps: self.download.rate(),
            per_connection_bps: self.per_connection_bps.load(Relaxed),
            upload_bps: self.upload.rate(),
            disk_bps: self.disk.rate(),
            max_connections: self.max_connections.load(Relaxed),
            ram_bytes: self.ram_bytes.load(Relaxed),
            cpu_percent: self.cpu_percent.load(Relaxed),
            threads: self.threads.load(Relaxed),
            priority: u8_to_prio(self.priority.load(Relaxed)),
            background: self.background.load(Relaxed),
            eco_qos: self.eco_qos.load(Relaxed),
            io_low: self.io_low.load(Relaxed),
            cores: self.cores.lock().unwrap().clone(),
        }
    }

    /// Change limits while running. Throughput and pipeline limits take
    /// effect within about a second; OS controls immediately. Returns
    /// warnings for OS controls that couldn't be applied.
    pub fn set(&self, s: &LimitSettings) -> Vec<String> {
        self.store(s);
        self.apply_os()
    }

    /// Push the process-level controls to the OS (idempotent).
    pub fn apply_os(&self) -> Vec<String> {
        let want = self.settings();
        let mut applied = self.applied.lock().unwrap();
        let prev = applied.clone().unwrap_or_default();
        let mut warn = Vec::new();
        let mut note = |what: &str, r: std::io::Result<()>| {
            if let Err(e) = r {
                warn.push(format!("couldn't set {what}: {e}"));
            }
        };
        if applied.is_none() || want.cpu_percent != prev.cpu_percent {
            note(
                "the CPU cap",
                os::set_cpu_cap((want.cpu_percent > 0).then_some(want.cpu_percent)),
            );
        }
        // Background mode overrides the priority class, so order matters.
        if applied.is_none() || want.priority != prev.priority || want.background != prev.background
        {
            if !want.background {
                note("background mode", os::set_background_mode(false));
            }
            note("the process priority", os::set_priority(want.priority));
            if want.background {
                note("background mode", os::set_background_mode(true));
            }
        }
        if applied.is_none() || want.eco_qos != prev.eco_qos {
            note("EcoQoS", os::set_eco_qos(want.eco_qos));
        }
        if applied.is_none() || want.cores != prev.cores {
            note(
                "the CPU selection",
                os::set_cpu_selection(want.cores.as_deref()),
            );
        }
        *applied = Some(want);
        warn
    }

    /// Worker threads to use for CPU-bound work (0 setting = all cores).
    /// With a CPU cap, also no more threads than the cap can keep busy: the
    /// app backs off by itself instead of relying on the OS to throttle it
    /// (a hard cap alone lets many threads overshoot within each interval).
    pub fn thread_budget(&self) -> usize {
        let n = os::logical_cpus();
        let mut t = match self.threads.load(Relaxed) {
            0 => n,
            v => v as usize,
        };
        let cap = self.cpu_percent.load(Relaxed) as usize;
        if cap > 0 {
            t = t.min((cap * n).div_ceil(100).max(1));
        }
        if let Some(c) = self.cores.lock().unwrap().as_ref() {
            t = t.min(c.len().max(1));
        }
        t.max(1)
    }

    pub fn ram(&self, default: u64) -> u64 {
        match self.ram_bytes.load(Relaxed) {
            0 => default,
            r => r,
        }
    }
}

/// Live usage against the limits, sampled by UIs (about 1-10 times a
/// second): speeds, CPU, the app's RAM, and what is holding the job back.
#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub net_bps: f64,
    pub up_bps: f64,
    /// Bytes written to disk per second (download part files and extraction).
    pub disk_bps: f64,
    /// Percent of the whole machine.
    pub cpu_percent: f64,
    /// The app's private bytes.
    pub ram: u64,
    pub connections: u32,
    /// e.g. ["download cap", "disk cap"]; empty when nothing limits the job.
    pub limited_by: Vec<&'static str>,
}

/// Turns counters into rates between two samples.
pub struct Monitor {
    at: Instant,
    waits: [u64; 3],
    cpu: Duration,
    received: u64,
    uploaded: u64,
    disk: u64,
    smooth: [f64; 3],
}

fn disk_bytes(p: &crate::progress::Progress) -> u64 {
    p.written.load(Relaxed) + p.extracted_bytes.load(Relaxed)
}

impl Monitor {
    pub fn new(l: &Limits, p: &crate::progress::Progress) -> Self {
        Self {
            at: Instant::now(),
            waits: Self::waits(l),
            cpu: os::process_cpu_time(),
            received: p.received.load(Relaxed),
            uploaded: p.uploaded.load(Relaxed),
            disk: disk_bytes(p),
            smooth: [0.0; 3],
        }
    }

    fn waits(l: &Limits) -> [u64; 3] {
        [
            l.download.waited_ns.load(Relaxed),
            l.disk.waited_ns.load(Relaxed),
            l.window_wait_ns.load(Relaxed),
        ]
    }

    pub fn sample(&mut self, l: &Limits, p: &crate::progress::Progress) -> Usage {
        let now = Instant::now();
        let dt = (now - self.at).as_secs_f64().max(1e-3);
        let w = Self::waits(l);
        let busy = |i: usize| w[i].saturating_sub(self.waits[i]) as f64 / 1e9 / dt > 0.3;
        let cpu = os::process_cpu_time();
        let cpu_percent =
            (cpu.saturating_sub(self.cpu)).as_secs_f64() / dt / os::logical_cpus() as f64 * 100.0;
        let cap = l.cpu_percent.load(Relaxed) as f64;
        let mut limited_by = Vec::new();
        if busy(0) {
            limited_by.push("download cap");
        }
        if busy(1) {
            limited_by.push("disk cap");
        }
        if cap > 0.0 && cpu_percent >= cap * 0.85 {
            limited_by.push("CPU cap");
        }
        if busy(2) && limited_by.is_empty() {
            limited_by.push("extraction speed");
        }
        let (r, u, d) = (
            p.received.load(Relaxed),
            p.uploaded.load(Relaxed),
            disk_bytes(p),
        );
        let inst = [
            r.saturating_sub(self.received) as f64 / dt,
            u.saturating_sub(self.uploaded) as f64 / dt,
            d.saturating_sub(self.disk) as f64 / dt,
        ];
        for (s, i) in self.smooth.iter_mut().zip(inst) {
            *s = if *s == 0.0 { i } else { *s * 0.7 + i * 0.3 };
        }
        *self = Self {
            at: now,
            waits: w,
            cpu,
            received: r,
            uploaded: u,
            disk: d,
            smooth: self.smooth,
        };
        Usage {
            net_bps: self.smooth[0],
            up_bps: self.smooth[1],
            disk_bps: self.smooth[2],
            cpu_percent,
            ram: rivet_platform::process::memory_stats().private_bytes,
            connections: p.connections.load(Relaxed),
            limited_by,
        }
    }
}

/// Parse `--cores` values: "8-15", "0,2,4-6", or "!0-3" (all except).
pub fn parse_cores(s: &str) -> Result<Vec<usize>, String> {
    let (neg, body) = match s.strip_prefix('!') {
        Some(b) => (true, b),
        None => (false, s),
    };
    let mut v = Vec::new();
    for part in body.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let bad = || format!("invalid CPU list \"{s}\" (use e.g. 8-15 or 0,2,4)");
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b): (usize, usize) = (
                    a.trim().parse().map_err(|_| bad())?,
                    b.trim().parse().map_err(|_| bad())?,
                );
                if b < a {
                    return Err(bad());
                }
                v.extend(a..=b);
            }
            None => v.push(part.parse().map_err(|_| bad())?),
        }
    }
    if neg {
        let all = os::logical_cpus();
        v = (0..all).filter(|c| !v.contains(c)).collect();
    }
    v.sort_unstable();
    v.dedup();
    if v.is_empty() {
        return Err(format!("\"{s}\" selects no CPUs"));
    }
    Ok(v)
}

/// Parse a byte size or rate: "500K", "20M", "1.5G", plain bytes.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s
        .trim()
        .trim_end_matches("/s")
        .trim_end_matches(['B', 'b'])
        .trim_end_matches('i');
    let (num, mul) = match t.chars().last() {
        Some('K' | 'k') => (&t[..t.len() - 1], 1u64 << 10),
        Some('M' | 'm') => (&t[..t.len() - 1], 1 << 20),
        Some('G' | 'g') => (&t[..t.len() - 1], 1 << 30),
        _ => (t, 1),
    };
    let v: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("invalid size \"{s}\" (use e.g. 500K, 20M, 1.5G)"))?;
    if v < 0.0 {
        return Err(format!("invalid size \"{s}\""));
    }
    Ok((v * mul as f64) as u64)
}

impl Default for Limits {
    fn default() -> Self {
        Self::new(&LimitSettings::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn unlimited_take_is_nearly_free() {
        let b = Bucket::new(0);
        let c = Control::new();
        let t = Instant::now();
        for _ in 0..10_000_000 {
            b.take(std::hint::black_box(65536), &c);
        }
        let per = t.elapsed().as_nanos() as f64 / 1e7;
        eprintln!("unlimited take: {per:.2} ns");
        assert!(per < 20.0, "{per:.1} ns per unlimited take");
    }

    #[test]
    fn bucket_holds_its_rate_across_threads() {
        let b = Arc::new(Bucket::new(4 * MIB));
        let c = Arc::new(Control::new());
        let t = Instant::now();
        let hs: Vec<_> = (0..4)
            .map(|_| {
                let (b, c) = (b.clone(), c.clone());
                std::thread::spawn(move || {
                    for _ in 0..32 {
                        b.take(64 * 1024, &c); // 2 MiB per thread, 8 MiB total
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        let rate = 8.0 * MIB as f64 / t.elapsed().as_secs_f64();
        assert!(
            (rate / (4 * MIB) as f64 - 1.0).abs() < 0.08,
            "rate {:.2} MiB/s",
            rate / MIB as f64
        );
        assert!(b.waited_ns.load(Relaxed) > 0);
    }

    #[test]
    fn rate_change_takes_effect_fast() {
        let b = Arc::new(Bucket::new(64 * 1024)); // 1 MiB would take 16 s...
        let c = Control::new();
        let b2 = b.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            b2.set_rate(0); // ...but the cap is lifted after 0.2 s
        });
        let t = Instant::now();
        b.take(1024 * 1024, &c);
        h.join().unwrap();
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }

    #[test]
    fn stop_wakes_a_waiter() {
        let b = Bucket::new(1024);
        let c = Control::new();
        c.interrupt();
        let t = Instant::now();
        b.take(10 * MIB, &c);
        assert!(t.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn profiles_and_parsing() {
        assert_eq!(Profile::parse("Quiet"), Some(Profile::Quiet));
        assert!(Profile::Background.settings().background);
        assert_eq!(Profile::MaxSpeed.settings().download_bps, 0);
        assert!(Profile::Quiet.settings().cpu_percent > 0);
        assert_eq!(parse_size("20M").unwrap(), 20 * MIB);
        assert_eq!(parse_size("1.5G").unwrap(), 3 * (1 << 29));
        assert_eq!(parse_size("500KB/s").unwrap(), 500 * 1024);
        assert_eq!(parse_size("5MiB").unwrap(), 5 * MIB);
        assert!(parse_size("fast").is_err());
        assert_eq!(parse_cores("2-4,7").unwrap(), vec![2, 3, 4, 7]);
        assert!(parse_cores("5-2").is_err());
        let all = os::logical_cpus();
        assert_eq!(parse_cores("!0").unwrap().len(), all - 1);
    }

    #[test]
    fn cpu_cap_shrinks_the_thread_budget() {
        let n = os::logical_cpus();
        let l = Limits::new(&LimitSettings {
            cpu_percent: 10,
            ..Default::default()
        });
        assert_eq!(l.thread_budget(), (10 * n).div_ceil(100).max(1));
        let l = Limits::new(&LimitSettings {
            cores: Some(vec![0]),
            ..Default::default()
        });
        assert_eq!(l.thread_budget(), 1);
        assert_eq!(Limits::default().thread_budget(), n);
    }

    #[test]
    fn settings_roundtrip() {
        let s = Profile::Quiet.settings();
        let l = Limits::new(&s);
        assert_eq!(l.settings(), s);
    }
}
