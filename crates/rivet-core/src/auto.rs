//! Automatic rules, all opt-in: pause or slow down while a fullscreen app
//! or game is in front, on battery, on a metered connection or while other
//! programs keep the PC busy; different limits by time and day (schedules);
//! and an adaptive mode that keeps total system CPU under a target.
//!
//! A [`Governor`] thread reads the system once a second and hands the
//! result to [`Limits::set_overlay`]; the user's own limits stay as they
//! are and apply again when the rules let go. With every rule off there is
//! no thread and no cost.

use crate::limits::{Limits, MIB, Overlay, Profile, parse_size};
use crate::preset::{LimitOverrides, parse_priority};
use rivet_platform::signals;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// What a rule does when its condition holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reaction {
    #[default]
    Off,
    Pause,
    /// Never faster than this profile's limits.
    Slow(Profile),
}

impl Reaction {
    pub fn parse(s: &str) -> Result<Reaction, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "no" | "none" => Ok(Reaction::Off),
            "pause" | "on" | "yes" => Ok(Reaction::Pause),
            v => match Profile::parse(v) {
                Some(Profile::MaxSpeed) => {
                    Err("a rule can slow a job down, not speed it up: use quiet or background".into())
                }
                Some(p) => Ok(Reaction::Slow(p)),
                None => Err(format!(
                    "unknown reaction \"{s}\" (use pause, quiet, background, balanced or off)"
                )),
            },
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Reaction::Off => "off",
            Reaction::Pause => "pause",
            Reaction::Slow(p) => p.name(),
        }
    }
}

/// The conditions a rule can react to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// A fullscreen app or game (or a listed program) is in front.
    Game,
    Battery,
    Metered,
    /// Other programs keep the CPU or the destination disk busy.
    Busy,
}

impl Trigger {
    pub const ALL: [Trigger; 4] = [Trigger::Game, Trigger::Battery, Trigger::Metered, Trigger::Busy];

    pub fn name(self) -> &'static str {
        match self {
            Trigger::Game => "game",
            Trigger::Battery => "battery",
            Trigger::Metered => "metered",
            Trigger::Busy => "busy",
        }
    }

    pub fn parse(s: &str) -> Option<Trigger> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "game" | "games" | "fullscreen" => Trigger::Game,
            "battery" => Trigger::Battery,
            "metered" => Trigger::Metered,
            "busy" => Trigger::Busy,
            _ => return None,
        })
    }
}

pub const DEFAULT_BUSY_CPU: u32 = 80;
pub const DEFAULT_BUSY_DISK: u32 = 90;

/// Every automatic rule. The default is all off.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutoRules {
    pub game: Reaction,
    pub battery: Reaction,
    pub metered: Reaction,
    pub busy: Reaction,
    /// Programs that count as games while in front, even windowed
    /// ("game.exe"; ".exe" may be left out).
    pub game_apps: Vec<String>,
    /// Busy = other programs use at least this much CPU (percent of the
    /// machine; 0 = the default, 80)...
    pub busy_cpu: u32,
    /// ...or keep the destination disk at least this busy (0 = 90).
    pub busy_disk: u32,
    /// Adaptive mode: keep total system CPU under this percent (0 = off).
    pub cpu_target: u32,
    /// First matching entry wins.
    pub schedule: Vec<ScheduleEntry>,
}

impl AutoRules {
    pub fn is_off(&self) -> bool {
        Trigger::ALL.iter().all(|&t| self.reaction(t) == Reaction::Off)
            && self.cpu_target == 0
            && self.schedule.is_empty()
    }

    pub fn reaction(&self, t: Trigger) -> Reaction {
        match t {
            Trigger::Game => self.game,
            Trigger::Battery => self.battery,
            Trigger::Metered => self.metered,
            Trigger::Busy => self.busy,
        }
    }

    pub fn set(&mut self, t: Trigger, r: Reaction) {
        match t {
            Trigger::Game => self.game = r,
            Trigger::Battery => self.battery = r,
            Trigger::Metered => self.metered = r,
            Trigger::Busy => self.busy = r,
        }
    }

    /// "game=pause,battery=quiet"; a bare name means pause.
    pub fn parse_reactions(&mut self, s: &str) -> Result<(), String> {
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (k, v) = part.split_once('=').unwrap_or((part, "pause"));
            let t = Trigger::parse(k).ok_or_else(|| {
                format!("unknown condition \"{k}\" (use game, battery, metered or busy)")
            })?;
            self.set(t, Reaction::parse(v)?);
        }
        Ok(())
    }

    /// The reactions that are on, as `parse_reactions` reads them.
    pub fn reactions_text(&self) -> String {
        Trigger::ALL
            .iter()
            .filter(|&&t| self.reaction(t) != Reaction::Off)
            .map(|&t| format!("{}={}", t.name(), self.reaction(t).name()))
            .collect::<Vec<_>>()
            .join(",")
    }

    fn busy_cpu(&self) -> f64 {
        match self.busy_cpu {
            0 => DEFAULT_BUSY_CPU as f64,
            v => v.min(100) as f64,
        }
    }

    fn busy_disk(&self) -> f64 {
        match self.busy_disk {
            0 => DEFAULT_BUSY_DISK as f64,
            v => v.min(100) as f64,
        }
    }
}

// ---- schedules -----------------------------------------------------------------

const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const ALL_DAYS: u8 = 0x7f;

#[derive(Clone, Debug, PartialEq)]
pub enum ScheduleAction {
    Pause,
    /// Start from the profile (or the user's limits), then the overrides.
    Limits {
        profile: Option<Profile>,
        overrides: LimitOverrides,
    },
}

/// One schedule line: `[days] HH:MM-HH:MM action`, e.g.
/// `mon-fri 09:00-17:00 download=5M` or `22:00-07:00 max-speed`. A range
/// that ends before it starts runs past midnight (into the next day).
#[derive(Clone, Debug, PartialEq)]
pub struct ScheduleEntry {
    /// Bit 0 = Monday ... bit 6 = Sunday.
    pub days: u8,
    /// Minutes since midnight; `to` may be 1440.
    pub from: u16,
    pub to: u16,
    pub action: ScheduleAction,
}

fn parse_day(s: &str) -> Option<u8> {
    const FULL: [&str; 7] = [
        "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday",
    ];
    let s = s.to_ascii_lowercase();
    if s.len() < 3 {
        return None;
    }
    FULL.iter().position(|d| d.starts_with(&s)).map(|i| i as u8)
}

fn parse_days(s: &str) -> Option<u8> {
    match s.to_ascii_lowercase().as_str() {
        "daily" | "everyday" | "all" => return Some(ALL_DAYS),
        "weekdays" => return Some(0x1f),
        "weekends" | "weekend" => return Some(0x60),
        _ => {}
    }
    let mut m = 0u8;
    for part in s.split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (parse_day(a)?, parse_day(b)?);
                let mut d = a;
                loop {
                    m |= 1 << d;
                    if d == b {
                        break;
                    }
                    d = (d + 1) % 7;
                }
            }
            None => m |= 1 << parse_day(part)?,
        }
    }
    (m != 0).then_some(m)
}

fn days_text(m: u8) -> String {
    match m {
        ALL_DAYS => return String::new(),
        0x1f => return "mon-fri".into(),
        0x60 => return "sat-sun".into(),
        _ => {}
    }
    DAYS.iter()
        .enumerate()
        .filter(|(i, _)| m & (1 << i) != 0)
        .map(|(_, d)| *d)
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_clock(s: &str) -> Option<u16> {
    let (h, m) = s.split_once(':').unwrap_or((s, "0"));
    let (h, m): (u16, u16) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
    let v = h * 60 + m;
    (m < 60 && v <= 1440).then_some(v)
}

fn clock_text(v: u16) -> String {
    format!("{:02}:{:02}", v / 60, v % 60)
}

fn size_text(v: u64) -> String {
    for (d, suf) in [(1u64 << 30, "G"), (MIB, "M"), (1 << 10, "K")] {
        if v != 0 && v.is_multiple_of(d) {
            return format!("{}{suf}", v / d);
        }
    }
    v.to_string()
}

impl ScheduleEntry {
    pub fn parse(line: &str) -> Result<ScheduleEntry, String> {
        let bad = |why: &str| format!("schedule \"{}\": {why}", line.trim());
        let mut words = line.split_whitespace().peekable();
        let first = words.next().ok_or_else(|| bad("empty"))?;
        let (days, range) = if first.contains(':') {
            (ALL_DAYS, first)
        } else {
            let d = parse_days(first)
                .ok_or_else(|| bad("unknown days (use e.g. mon-fri, sat,sun, weekends or daily)"))?;
            (d, words.next().ok_or_else(|| bad("missing the time range (e.g. 09:00-17:00)"))?)
        };
        let (a, b) = range
            .split_once('-')
            .ok_or_else(|| bad("the time range needs a start and an end, e.g. 09:00-17:00"))?;
        let (from, to) = (
            parse_clock(a).ok_or_else(|| bad("invalid start time"))?,
            parse_clock(b).ok_or_else(|| bad("invalid end time"))?,
        );
        if from == to || from >= 1440 {
            return Err(bad("the time range is empty"));
        }
        let mut profile = None;
        let mut o = LimitOverrides::default();
        let mut pause = false;
        let mut any = false;
        for w in words {
            any = true;
            if w.eq_ignore_ascii_case("pause") {
                pause = true;
                continue;
            }
            let Some((k, v)) = w.split_once('=') else {
                profile = Some(Profile::parse(w).ok_or_else(|| {
                    bad(&format!("\"{w}\" is not pause, a profile or a limit like download=5M"))
                })?);
                continue;
            };
            let num = |v: &str| v.trim_end_matches('%').parse::<u32>().map_err(|_| bad(&format!("invalid number in {w}")));
            match k.to_ascii_lowercase().as_str() {
                "download" | "down" => o.download_bps = Some(parse_size(v).map_err(|e| bad(&e))?),
                "upload" | "up" => o.upload_bps = Some(parse_size(v).map_err(|e| bad(&e))?),
                "per-connection" | "conn" => {
                    o.per_connection_bps = Some(parse_size(v).map_err(|e| bad(&e))?)
                }
                "disk" => o.disk_bps = Some(parse_size(v).map_err(|e| bad(&e))?),
                "ram" => o.ram_bytes = Some(parse_size(v).map_err(|e| bad(&e))?),
                "cpu" => o.cpu_percent = Some(num(v)?.min(100)),
                "threads" => o.threads = Some(num(v)?),
                "connections" => o.max_connections = Some(num(v)?),
                "priority" => {
                    o.priority = Some(parse_priority(v).ok_or_else(|| bad(&format!("unknown priority \"{v}\"")))?)
                }
                _ => {
                    return Err(bad(&format!(
                        "unknown limit \"{k}\" (use download, upload, per-connection, disk, ram, cpu, threads, connections or priority)"
                    )));
                }
            }
        }
        if !any {
            return Err(bad("say what to do: pause, a profile, or limits like download=5M"));
        }
        if pause && (profile.is_some() || o != LimitOverrides::default()) {
            return Err(bad("pause can't be combined with limits"));
        }
        Ok(ScheduleEntry {
            days,
            from,
            to,
            action: if pause {
                ScheduleAction::Pause
            } else {
                ScheduleAction::Limits { profile, overrides: o }
            },
        })
    }

    /// When it applies, e.g. "mon-fri 09:00-17:00".
    pub fn when_text(&self) -> String {
        let d = days_text(self.days);
        let r = format!("{}-{}", clock_text(self.from), clock_text(self.to));
        if d.is_empty() { r } else { format!("{d} {r}") }
    }

    pub fn to_text(&self) -> String {
        let mut s = self.when_text();
        match &self.action {
            ScheduleAction::Pause => s.push_str(" pause"),
            ScheduleAction::Limits { profile, overrides: o } => {
                if let Some(p) = profile {
                    s.push(' ');
                    s.push_str(p.name());
                }
                let mut kv = |k: &str, v: String| s.push_str(&format!(" {k}={v}"));
                if let Some(v) = o.download_bps {
                    kv("download", size_text(v));
                }
                if let Some(v) = o.upload_bps {
                    kv("upload", size_text(v));
                }
                if let Some(v) = o.per_connection_bps {
                    kv("per-connection", size_text(v));
                }
                if let Some(v) = o.disk_bps {
                    kv("disk", size_text(v));
                }
                if let Some(v) = o.ram_bytes {
                    kv("ram", size_text(v));
                }
                if let Some(v) = o.cpu_percent {
                    kv("cpu", v.to_string());
                }
                if let Some(v) = o.threads {
                    kv("threads", v.to_string());
                }
                if let Some(v) = o.max_connections {
                    kv("connections", v.to_string());
                }
                if let Some(v) = o.priority {
                    kv("priority", crate::preset::priority_name(v).into());
                }
            }
        }
        s
    }

    /// Does it apply on `weekday` (0 = Monday) at `minute` of the day?
    pub fn matches(&self, weekday: u8, minute: u16) -> bool {
        let on = |d: u8| self.days & (1 << (d % 7)) != 0;
        if self.from < self.to {
            on(weekday) && (self.from..self.to).contains(&minute)
        } else {
            // Past midnight: the evening part on the listed days, the
            // morning part on the day after.
            (on(weekday) && minute >= self.from) || (on(weekday + 6) && minute < self.to)
        }
    }
}

// ---- deciding --------------------------------------------------------------------

/// One reading of the system.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Readings {
    /// Set when a fullscreen app or listed program is in front: what it is.
    pub game: Option<String>,
    pub battery: bool,
    pub metered: bool,
    /// CPU used by other programs, percent of the machine.
    pub others_cpu: f64,
    /// Destination disk active time, percent, when mostly other programs'.
    pub others_disk: f64,
    pub weekday: u8,
    pub minute: u16,
}

#[derive(Clone, Copy, Debug)]
struct Debounce {
    on: bool,
    raw: bool,
    since: Option<Instant>,
}

impl Debounce {
    const fn new() -> Self {
        Debounce {
            on: false,
            raw: false,
            since: None,
        }
    }

    /// Turns on after the condition held `on_after`, off after it was gone
    /// for `off_after`, so a flicker doesn't toggle the job.
    fn update(&mut self, raw: bool, now: Instant, on_after: Duration, off_after: Duration) -> bool {
        if raw != self.raw || self.since.is_none() {
            self.raw = raw;
            self.since = Some(now);
        }
        let held = now - self.since.unwrap();
        if raw && !self.on && held >= on_after {
            self.on = true;
        }
        if !raw && self.on && held >= off_after {
            self.on = false;
        }
        self.on
    }
}

/// The decision state across readings (debouncing, smoothing).
#[derive(Debug)]
pub struct Decider {
    deb: [Debounce; 4],
    cpu_ema: Option<f64>,
    cpu_allow: u32,
    /// Debounce delays (zero in tests).
    pub quick: bool,
}

impl Default for Decider {
    fn default() -> Self {
        Decider {
            deb: [Debounce::new(); 4],
            cpu_ema: None,
            cpu_allow: 0,
            quick: false,
        }
    }
}

/// Lowest CPU cap the adaptive mode sets: the job slows, never stops.
const MIN_CPU_ALLOW: u32 = 2;

impl Decider {
    pub fn decide(&mut self, rules: &AutoRules, r: &Readings, now: Instant) -> Overlay {
        let s = |v: u64| {
            if self.quick {
                Duration::ZERO
            } else {
                Duration::from_secs(v)
            }
        };
        let (busy_cpu, busy_disk) = (rules.busy_cpu(), rules.busy_disk());
        let busy_raw = r.others_cpu >= busy_cpu || r.others_disk >= busy_disk;
        let raws = [r.game.is_some(), r.battery, r.metered, busy_raw];
        // (on after, off after) in seconds per trigger.
        let delays = [(2, 5), (0, 3), (0, 3), (5, 10)];
        let mut active = [false; 4];
        for i in 0..4 {
            active[i] = self.deb[i].update(raws[i], now, s(delays[i].0), s(delays[i].1));
        }

        let mut o = Overlay::default();
        let mut why: Vec<String> = Vec::new();
        if let Some(e) = rules.schedule.iter().find(|e| e.matches(r.weekday, r.minute)) {
            match &e.action {
                ScheduleAction::Pause => {
                    o.paused = true;
                    why.push(format!("paused by the schedule ({})", e.when_text()));
                }
                ScheduleAction::Limits { profile, overrides } => {
                    o.profile = *profile;
                    o.overrides = overrides.clone();
                    why.push(format!("schedule {}", e.when_text()));
                }
            }
        }
        for (i, t) in Trigger::ALL.into_iter().enumerate() {
            if !active[i] {
                continue;
            }
            let what = match t {
                Trigger::Game => r.game.clone().unwrap_or_else(|| "fullscreen app".into()),
                Trigger::Battery => "on battery".into(),
                Trigger::Metered => "metered connection".into(),
                Trigger::Busy => {
                    if r.others_cpu >= busy_cpu {
                        format!("PC busy (CPU {:.0}%)", r.others_cpu)
                    } else if r.others_disk >= busy_disk {
                        format!("disk busy ({:.0}%)", r.others_disk)
                    } else {
                        "PC busy".into()
                    }
                }
            };
            match rules.reaction(t) {
                Reaction::Off => {}
                Reaction::Pause => {
                    o.paused = true;
                    why.push(format!("paused: {what}"));
                }
                Reaction::Slow(p) => {
                    o.tighten.push(p.settings());
                    why.push(format!("{}: {what}", p.name()));
                }
            }
        }
        if rules.cpu_target > 0 {
            let ema = match self.cpu_ema {
                None => r.others_cpu,
                Some(e) => e * 0.5 + r.others_cpu * 0.5,
            };
            self.cpu_ema = Some(ema);
            let want = (rules.cpu_target as f64 - ema).clamp(MIN_CPU_ALLOW as f64, 100.0) as u32;
            // Move in steps of 3 points or more, so the cap doesn't jitter.
            if self.cpu_allow == 0
                || want.abs_diff(self.cpu_allow) >= 3
                || (want == MIN_CPU_ALLOW) != (self.cpu_allow == MIN_CPU_ALLOW)
            {
                self.cpu_allow = want;
            }
            if self.cpu_allow < 100 {
                o.cpu_allow = self.cpu_allow;
            }
            why.push(format!("keeping system CPU under {}%", rules.cpu_target));
        }
        o.reason = (!why.is_empty()).then(|| why.join("; "));
        o
    }
}

// ---- reading the system ------------------------------------------------------------

/// Reads what the rules need, and nothing else (no COM or disk handle
/// unless a rule uses them).
struct Sensors {
    dest: PathBuf,
    fake: Option<PathBuf>,
    cost: Option<Option<signals::CostMonitor>>,
    metered: (bool, Option<Instant>),
    disk: Option<Option<signals::DiskMeter>>,
    last: Option<Sample>,
}

#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    cpu: signals::CpuTimes,
    own_cpu: Duration,
    disk: Option<signals::DiskCounters>,
    own_io: u64,
}

fn is_listed(exe: &str, apps: &[String]) -> bool {
    let e = exe.to_ascii_lowercase();
    apps.iter().any(|a| {
        let a = a.trim().to_ascii_lowercase();
        !a.is_empty() && (e == a || e.strip_suffix(".exe") == Some(a.as_str()))
    })
}

impl Sensors {
    fn read(&mut self, rules: &AutoRules) -> Readings {
        let (weekday, minute) = rivet_platform::time::local_week_minute();
        let mut r = Readings {
            weekday,
            minute,
            ..Default::default()
        };
        if let Some(f) = &self.fake {
            // Test hook: "game=..., battery=1, metered=1, cpu=N, disk=N, now=mon 09:30".
            for line in std::fs::read_to_string(f).unwrap_or_default().lines() {
                let Some((k, v)) = line.split_once('=') else { continue };
                let (k, v) = (k.trim(), v.trim());
                match k {
                    "game" if !v.is_empty() => r.game = Some(v.to_string()),
                    "battery" => r.battery = v == "1",
                    "metered" => r.metered = v == "1",
                    "cpu" => r.others_cpu = v.parse().unwrap_or(0.0),
                    "disk" => r.others_disk = v.parse().unwrap_or(0.0),
                    "now" => {
                        if let Some((d, t)) = v.split_once(' ')
                            && let (Some(d), Some(t)) = (parse_day(d), parse_clock(t))
                        {
                            (r.weekday, r.minute) = (d, t);
                        }
                    }
                    _ => {}
                }
            }
            return r;
        }
        if rules.game != Reaction::Off {
            let fg = signals::foreground();
            if !fg.own {
                let listed = fg.exe.as_deref().is_some_and(|e| is_listed(e, &rules.game_apps));
                if fg.fullscreen || listed {
                    r.game = Some(match (&fg.exe, fg.fullscreen) {
                        (Some(e), true) => format!("fullscreen app ({e})"),
                        (Some(e), false) => format!("{e} in front"),
                        (None, _) => "fullscreen app".into(),
                    });
                }
            }
        }
        if rules.battery != Reaction::Off {
            r.battery = signals::on_battery() == Some(true);
        }
        if rules.metered != Reaction::Off {
            // Every 5 s is plenty for a setting that rarely changes.
            if self.metered.1.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                let m = self.cost.get_or_insert_with(signals::CostMonitor::new);
                self.metered = (
                    m.as_ref().and_then(|m| m.metered()).unwrap_or(false),
                    Some(Instant::now()),
                );
            }
            r.metered = self.metered.0;
        }
        let need_load = rules.busy != Reaction::Off || rules.cpu_target > 0;
        if need_load {
            let want_disk = rules.busy != Reaction::Off;
            if want_disk && self.disk.is_none() {
                self.disk = Some(signals::DiskMeter::new(&self.dest));
            }
            let now = Sample {
                at: Instant::now(),
                cpu: signals::system_cpu_times(),
                own_cpu: rivet_platform::limits::process_cpu_time(),
                disk: self.disk.as_ref().and_then(|d| d.as_ref()).and_then(|d| d.sample()),
                own_io: signals::process_io_bytes(),
            };
            if let Some(prev) = self.last {
                let wall = (now.at - prev.at).as_secs_f64().max(1e-3);
                let own = now.own_cpu.saturating_sub(prev.own_cpu).as_secs_f64() / wall
                    / rivet_platform::limits::logical_cpus() as f64
                    * 100.0;
                r.others_cpu = (prev.cpu.busy_percent(&now.cpu) - own).clamp(0.0, 100.0);
                if let (Some(a), Some(b)) = (prev.disk, now.disk) {
                    let total = b.bytes.saturating_sub(a.bytes);
                    let ours = now.own_io.saturating_sub(prev.own_io);
                    // Only when other programs move most of the bytes: never
                    // pause because of this job's own writes.
                    if total > 0 && total.saturating_sub(ours) * 2 >= total {
                        r.others_disk = a.busy_percent(&b);
                    }
                }
            }
            self.last = Some(now);
        }
        r
    }
}

// ---- the watcher thread -----------------------------------------------------------

struct Shared {
    rules: Mutex<AutoRules>,
    stop: Mutex<bool>,
    wake: Condvar,
}

/// Applies the rules to a job's limits until dropped; dropping it hands the
/// user's own limits back.
pub struct Governor {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Called when what the rules do changes: a description, or None when the
/// user's own limits apply again.
pub type OnChange = Box<dyn Fn(Option<&str>) + Send>;

impl Governor {
    /// Start watching. With every rule off nothing starts (None).
    /// `dest` picks the disk whose load the "busy" rule watches.
    pub fn start(
        limits: Arc<Limits>,
        rules: AutoRules,
        dest: &Path,
        on_change: Option<OnChange>,
    ) -> Option<Governor> {
        if rules.is_off() {
            return None;
        }
        let shared = Arc::new(Shared {
            rules: Mutex::new(rules),
            stop: Mutex::new(false),
            wake: Condvar::new(),
        });
        let sh = shared.clone();
        let dest = dest.to_path_buf();
        // The first reading is applied before returning, so a job that
        // starts on battery (say) never starts at full speed.
        let (ready, first) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("rivet-auto".into())
            .stack_size(256 * 1024)
            .spawn(move || run(limits, sh, dest, on_change, ready))
            .ok()?;
        let _ = first.recv_timeout(Duration::from_secs(5));
        Some(Governor {
            shared,
            thread: Some(thread),
        })
    }

    /// Change the rules while running (takes effect on the next reading).
    pub fn set_rules(&self, rules: AutoRules) {
        *self.shared.rules.lock().unwrap() = rules;
        self.shared.wake.notify_all();
    }
}

impl Drop for Governor {
    fn drop(&mut self) {
        *self.shared.stop.lock().unwrap() = true;
        self.shared.wake.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    limits: Arc<Limits>,
    shared: Arc<Shared>,
    dest: PathBuf,
    on_change: Option<OnChange>,
    ready: std::sync::mpsc::Sender<()>,
) {
    let fake = std::env::var_os("RIVET_AUTO_FAKE").map(PathBuf::from);
    let tick = if fake.is_some() {
        Duration::from_millis(100)
    } else {
        Duration::from_secs(1)
    };
    let mut decider = Decider {
        quick: fake.is_some(),
        ..Default::default()
    };
    let mut sensors = Sensors {
        dest,
        fake,
        cost: None,
        metered: (false, None),
        disk: None,
        last: None,
    };
    let mut said: Option<String> = None;
    loop {
        let rules = shared.rules.lock().unwrap().clone();
        let readings = sensors.read(&rules);
        let o = decider.decide(&rules, &readings, Instant::now());
        // Say what changes before it takes effect.
        if let Some(f) = &on_change
            && o.reason != said
        {
            f(o.reason.as_deref());
            said = o.reason.clone();
        }
        let warnings = limits.set_overlay(o);
        if let Some(f) = &on_change {
            for w in warnings {
                f(Some(&w));
            }
        }
        let _ = ready.send(());
        let stop = shared.stop.lock().unwrap();
        let (stop, _) = shared.wake.wait_timeout(stop, tick).unwrap();
        if *stop {
            break;
        }
    }
    limits.set_overlay(Overlay::default());
    if let (Some(f), Some(_)) = (&on_change, said) {
        f(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rules: &AutoRules, d: &mut Decider, r: Readings, secs: u64, t0: Instant) -> Overlay {
        d.decide(rules, &r, t0 + Duration::from_secs(secs))
    }

    #[test]
    fn reactions_parse_and_print() {
        let mut a = AutoRules::default();
        assert!(a.is_off());
        a.parse_reactions("game,battery=quiet,metered=pause").unwrap();
        assert_eq!(a.game, Reaction::Pause);
        assert_eq!(a.battery, Reaction::Slow(Profile::Quiet));
        assert_eq!(a.reactions_text(), "game=pause,battery=quiet,metered=pause");
        assert!(a.parse_reactions("busy=max").is_err());
        assert!(a.parse_reactions("lunch=pause").is_err());
        a.parse_reactions("game=off,battery=off,metered=off").unwrap();
        assert!(a.is_off());
    }

    #[test]
    fn schedules_parse_print_and_match() {
        let e = ScheduleEntry::parse("mon-fri 09:00-17:00 download=5M cpu=30%").unwrap();
        assert_eq!(e.days, 0x1f);
        assert_eq!((e.from, e.to), (540, 1020));
        assert_eq!(e.to_text(), "mon-fri 09:00-17:00 download=5M cpu=30");
        assert_eq!(ScheduleEntry::parse(&e.to_text()).unwrap(), e);
        assert!(e.matches(0, 540) && e.matches(4, 1019));
        assert!(!e.matches(0, 1020) && !e.matches(5, 600));

        // Past midnight: Friday night belongs to Friday's entry.
        let n = ScheduleEntry::parse("fri 22:00-07:00 max-speed").unwrap();
        assert!(n.matches(4, 23 * 60) && n.matches(5, 6 * 60));
        assert!(!n.matches(4, 6 * 60) && !n.matches(5, 23 * 60));
        assert_eq!(n.to_text(), "fri 22:00-07:00 max-speed");

        let all = ScheduleEntry::parse("00:00-24:00 pause").unwrap();
        assert!(all.matches(6, 1439));
        assert_eq!(all.to_text(), "00:00-24:00 pause");
        assert_eq!(ScheduleEntry::parse("sat,sun 8-20 quiet").unwrap().days, 0x60);
        assert_eq!(ScheduleEntry::parse("weekends 08:00-20:00 quiet").unwrap().to_text(), "sat-sun 08:00-20:00 quiet");
        assert_eq!(ScheduleEntry::parse("fri-mon 1:00-2:00 pause").unwrap().days, 0b111_0001);

        for bad in [
            "",
            "09:00-17:00",
            "lunch 12:00-13:00 pause",
            "09:00 pause",
            "09:00-09:00 pause",
            "25:00-26:00 pause",
            "09:00-17:00 speed=5M",
            "09:00-17:00 pause download=1M",
            "09:00-17:00 turbo",
        ] {
            assert!(ScheduleEntry::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rules_pause_slow_and_let_go_with_debouncing() {
        let rules = AutoRules {
            game: Reaction::Pause,
            battery: Reaction::Slow(Profile::Quiet),
            busy: Reaction::Slow(Profile::Background),
            ..Default::default()
        };
        let mut d = Decider::default();
        let t0 = Instant::now();
        let game = Readings {
            game: Some("fullscreen app (x.exe)".into()),
            ..Default::default()
        };
        // A game must hold 2 s before pausing...
        assert!(!at(&rules, &mut d, game.clone(), 0, t0).paused);
        let o = at(&rules, &mut d, game.clone(), 2, t0);
        assert!(o.paused);
        assert_eq!(o.reason.as_deref(), Some("paused: fullscreen app (x.exe)"));
        // ...and be gone 5 s before resuming.
        assert!(at(&rules, &mut d, Readings::default(), 3, t0).paused);
        assert!(at(&rules, &mut d, Readings::default(), 7, t0).paused);
        let o = at(&rules, &mut d, Readings::default(), 8, t0);
        assert!(!o.paused && o.reason.is_none());

        // Battery reacts at once and slows down rather than pausing.
        let bat = Readings {
            battery: true,
            ..Default::default()
        };
        let o = at(&rules, &mut d, bat, 9, t0);
        assert!(!o.paused);
        assert_eq!(o.tighten, vec![Profile::Quiet.settings()]);
        assert_eq!(o.reason.as_deref(), Some("quiet: on battery"));

        // Busy needs 5 s of other programs' load.
        let busy = Readings {
            battery: true,
            others_cpu: 95.0,
            ..Default::default()
        };
        assert_eq!(at(&rules, &mut d, busy.clone(), 10, t0).tighten.len(), 1);
        let o = at(&rules, &mut d, busy, 15, t0);
        assert_eq!(o.tighten.len(), 2);
        assert_eq!(o.reason.as_deref(), Some("quiet: on battery; background: PC busy (CPU 95%)"));
    }

    #[test]
    fn schedule_first_match_and_adaptive_cpu() {
        let rules = AutoRules {
            schedule: vec![
                ScheduleEntry::parse("mon-fri 09:00-17:00 download=5M").unwrap(),
                ScheduleEntry::parse("22:00-07:00 pause").unwrap(),
            ],
            cpu_target: 60,
            ..Default::default()
        };
        let mut d = Decider {
            quick: true,
            ..Default::default()
        };
        let t0 = Instant::now();
        let r = |wd, min, cpu| Readings {
            weekday: wd,
            minute: min,
            others_cpu: cpu,
            ..Default::default()
        };
        let o = at(&rules, &mut d, r(1, 600, 10.0), 0, t0);
        assert_eq!(o.overrides.download_bps, Some(5 * MIB));
        assert!(!o.paused);
        assert_eq!(o.cpu_allow, 50);
        assert_eq!(o.reason.as_deref(), Some("schedule mon-fri 09:00-17:00; keeping system CPU under 60%"));
        // Others at 70%: Rivet gets the minimum, never zero.
        let o = at(&rules, &mut d, r(1, 600, 130.0), 1, t0);
        assert_eq!(o.cpu_allow, MIN_CPU_ALLOW);
        // Small wobbles don't move the cap.
        let mut d = Decider::default();
        assert_eq!(at(&rules, &mut d, r(1, 600, 20.0), 0, t0).cpu_allow, 40);
        assert_eq!(at(&rules, &mut d, r(1, 600, 22.0), 1, t0).cpu_allow, 40);
        // Night: paused, from the second entry.
        let o = at(&rules, &mut d, r(2, 23 * 60, 0.0), 2, t0);
        assert!(o.paused);
        assert!(o.reason.unwrap().starts_with("paused by the schedule (22:00-07:00)"));
    }

    #[test]
    fn listed_programs_count_as_games() {
        let apps = vec!["Game".to_string(), "other.exe".into()];
        assert!(is_listed("game.exe", &apps));
        assert!(is_listed("OTHER.EXE", &apps));
        assert!(!is_listed("gamer.exe", &apps));
        assert!(!is_listed("x.exe", &[" ".into()]));
    }

    #[test]
    fn governor_applies_and_releases() {
        // Real sensors: an always-on schedule entry makes the outcome fixed.
        let l = Arc::new(Limits::default());
        let rules = AutoRules {
            schedule: vec![ScheduleEntry::parse("00:00-24:00 download=1M").unwrap()],
            ..Default::default()
        };
        assert!(Governor::start(l.clone(), AutoRules::default(), Path::new("."), None).is_none());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let g = Governor::start(
            l.clone(),
            rules,
            Path::new("."),
            Some(Box::new(move |r| s2.lock().unwrap().push(r.map(str::to_string)))),
        )
        .unwrap();
        let t = Instant::now();
        while l.effective().download_bps != MIB {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(l.settings().download_bps, 0, "the user's own limits stay");
        g.set_rules(AutoRules {
            schedule: vec![ScheduleEntry::parse("00:00-24:00 pause").unwrap()],
            ..Default::default()
        });
        let t = Instant::now();
        while !l.is_paused() {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(g);
        assert!(!l.is_paused());
        assert_eq!(l.effective().download_bps, 0);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.first().cloned().flatten().as_deref(), Some("schedule 00:00-24:00"));
        assert_eq!(seen.last().cloned(), Some(None));
    }
}
