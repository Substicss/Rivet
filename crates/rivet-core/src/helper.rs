//! The elevated helper (DESIGN.md 0.4): when a job writes where this user
//! can't (e.g. under Program Files), the job runs in `rivet-cli --worker`,
//! started through UAC at that moment and never at launch.
//!
//! * The job is the command line Rivet would run, written by the
//!   unelevated parent to a file in the user's own folder. Its SHA-256 goes
//!   on the helper's command line; the helper reads the file once, checks
//!   the hash, and refuses anything else. Only an allowlist of options is
//!   accepted ([`check_args`]): nothing that runs a command or reads another
//!   file (`--run`, `--preset`, `--queue`...).
//! * Two one-way pipes with an unguessable name, open to the current user
//!   only, created first by the helper (a squatter makes it refuse). The
//!   helper checks the client's process ID against the parent named in the
//!   job; the parent checks the server's against the helper it started.
//! * Helper -> parent: progress snapshots, output text, the exit code.
//!   Parent -> helper: stop, cancel, or numeric limits. Nothing else: an
//!   unknown message ends the connection.

use crate::control::Control;
use crate::error::{Error, ErrorKind, Result};
use crate::hash::{HashAlgo, Hasher, to_hex};
use crate::items::MAP_BLOCKS;
use crate::limits::{LimitSettings, Limits, Usage};
use crate::progress::{Progress, Stage, UNKNOWN};
use rivet_platform::elevate::{self, Pipe};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

/// Options the helper accepts: (flag, takes a value).
const ALLOWED: &[(&str, bool)] = &[
    ("--url", true),
    ("-u", true),
    ("--dest", true),
    ("-d", true),
    ("--out", true),
    ("-o", true),
    ("--mirror", true),
    ("-m", true),
    ("--connections", true),
    ("-c", true),
    ("--min-split", true),
    ("--extract", false),
    ("-x", false),
    ("--no-extract", false),
    ("--keep-archive", false),
    ("--route", true),
    ("-r", true),
    ("--include", true),
    ("-i", true),
    ("--exclude", true),
    ("-e", true),
    ("--link", false),
    ("--overwrite", true),
    ("--verify", false),
    ("--repair", false),
    ("--sha256", true),
    ("--blake3", true),
    ("--crc32", true),
    ("--no-resume", false),
    ("--stats", false),
    ("--retries", true),
    ("--connect-timeout", true),
    ("--read-timeout", true),
    ("--buffers", true),
    ("--buffer-size", true),
    ("--recv-buffer", true),
    ("--http2", false),
    ("--window", true),
    ("--profile", true),
    ("-p", true),
    ("--limit-down", true),
    ("--limit-conn", true),
    ("--limit-disk", true),
    ("--limit-up", true),
    ("--cpu", true),
    ("--threads", true),
    ("--ram", true),
    ("--cores", true),
    ("--priority", true),
    ("--background", false),
    ("--eco", false),
    ("--io-low", false),
    ("--auto", true),
    ("--game-apps", true),
    ("--busy-cpu", true),
    ("--busy-disk", true),
    ("--cpu-target", true),
    ("--schedule", true),
    ("--no-dht", false),
    ("--no-trackers", false),
    ("--no-web-seeds", false),
    ("--peer", true),
    ("--listen-port", true),
    ("--seed", false),
    ("--seed-ratio", true),
    ("--seed-time", true),
    ("--name", true),
    ("--start-menu", false),
    ("--desktop", false),
    ("--shortcut-target", true),
    ("--add-to-path", true),
    ("--uninstall-entry", false),
    ("--install-record", false),
    ("--portable", false),
    // Written by Rivet itself: exact picks, and every limit as numbers.
    ("--skip", true),
    ("--limits", true),
];

/// Refuse anything the helper must not do with administrator rights.
pub fn check_args(args: &[String]) -> std::result::Result<(), String> {
    let mut sources = 0;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a.contains(['\n', '\r', '\0']) {
            return Err("a line break in an option".into());
        }
        if a.starts_with('-') && a.len() > 1 {
            let flag = a.split('=').next().unwrap_or(a);
            match ALLOWED.iter().find(|(f, _)| *f == flag) {
                Some((_, true)) if !a.contains('=') => {
                    let v = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
                    if v.contains(['\n', '\r', '\0']) {
                        return Err("a line break in an option".into());
                    }
                }
                Some(_) => {}
                None => {
                    return Err(match flag {
                        "--run" => "Rivet won't run a command with administrator rights".to_string(),
                        _ => format!("{flag} can't be used when installing with administrator rights"),
                    });
                }
            }
        } else {
            sources += 1;
        }
    }
    if sources > 1 {
        return Err("one source per elevated job".into());
    }
    Ok(())
}

// ---- a job as a command line --------------------------------------------------

/// Torrent options both front ends can express.
#[derive(Clone, Debug, Default)]
pub struct TorrentFlags {
    pub no_dht: bool,
    pub no_trackers: bool,
    pub no_web_seeds: bool,
    pub peers: Vec<String>,
    pub listen_port: Option<u16>,
    pub seed: bool,
    pub seed_ratio: Option<f64>,
    pub seed_time: Option<Duration>,
}

/// Every limit as `key=number` pairs (what `--limits` reads).
pub fn limits_text(s: &LimitSettings) -> String {
    use rivet_platform::limits::Priority as P;
    let pr = match s.priority {
        P::Idle => 0,
        P::BelowNormal => 1,
        P::Normal => 2,
        P::AboveNormal => 3,
        P::High => 4,
    };
    let cores = match &s.cores {
        Some(c) => c.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(","),
        None => "all".into(),
    };
    format!(
        "down={};conn={};up={};disk={};connections={};ram={};cpu={};threads={};priority={pr};background={};eco={};iolow={};cores={cores}",
        s.download_bps,
        s.per_connection_bps,
        s.upload_bps,
        s.disk_bps,
        s.max_connections,
        s.ram_bytes,
        s.cpu_percent,
        s.threads,
        s.background as u8,
        s.eco_qos as u8,
        s.io_low as u8,
    )
}

pub fn parse_limits_text(t: &str) -> std::result::Result<LimitSettings, String> {
    use rivet_platform::limits::Priority as P;
    let mut s = LimitSettings::default();
    for kv in t.split(';').filter(|x| !x.is_empty()) {
        let (k, v) = kv.split_once('=').ok_or("--limits: expected key=value")?;
        let num = || v.parse::<u64>().map_err(|_| format!("--limits: {k} must be a number"));
        match k {
            "down" => s.download_bps = num()?,
            "conn" => s.per_connection_bps = num()?,
            "up" => s.upload_bps = num()?,
            "disk" => s.disk_bps = num()?,
            "connections" => s.max_connections = num()?.min(crate::download::MAX_CONNECTIONS as u64) as u32,
            "ram" => s.ram_bytes = num()?,
            "cpu" => s.cpu_percent = num()?.min(100) as u32,
            "threads" => s.threads = num()?.min(1024) as u32,
            "priority" => {
                s.priority = match num()? {
                    0 => P::Idle,
                    1 => P::BelowNormal,
                    3 => P::AboveNormal,
                    4 => P::High,
                    _ => P::Normal,
                }
            }
            "background" => s.background = num()? != 0,
            "eco" => s.eco_qos = num()? != 0,
            "iolow" => s.io_low = num()? != 0,
            "cores" => {
                s.cores = if v == "all" {
                    None
                } else {
                    Some(
                        v.split(',')
                            .map(|c| c.parse::<usize>().map_err(|_| "--limits: bad core list".to_string()))
                            .collect::<std::result::Result<_, _>>()?,
                    )
                }
            }
            _ => return Err(format!("--limits: unknown key \"{k}\"")),
        }
    }
    Ok(s)
}

/// The rivet-cli command line that runs `spec` the same way (for the
/// elevated helper). Refuses what the helper must never do.
pub fn job_args(
    spec: &crate::download::DownloadSpec,
    torrent: &TorrentFlags,
    auto: &crate::auto::AutoRules,
    post: &crate::install::PostInstall,
) -> std::result::Result<Vec<String>, String> {
    if post.run.is_some() {
        return Err(
            "Rivet won't run a command with administrator rights: drop the command, or install into a folder you can write to".into(),
        );
    }
    let mut a: Vec<String> = Vec::new();
    let mut flag = |f: &str, v: Option<String>| {
        a.push(f.to_string());
        if let Some(v) = v {
            a.push(v);
        }
    };
    let dest = std::path::absolute(&spec.dest_dir).unwrap_or_else(|_| spec.dest_dir.clone());
    flag("--dest", Some(dest.display().to_string()));
    if let Some(n) = &spec.file_name {
        flag("--out", Some(n.clone()));
    }
    for m in &spec.mirrors {
        flag("--mirror", Some(m.clone()));
    }
    if let Some(e) = &spec.expected {
        let f = match e.algo {
            HashAlgo::Sha256 => "--sha256",
            HashAlgo::Blake3 => "--blake3",
            HashAlgo::Crc32 => "--crc32",
        };
        flag(f, Some(to_hex(&e.digest)));
    }
    use crate::download::Overwrite as O;
    let ow = match spec.overwrite {
        O::Fail => "fail",
        O::Skip => "skip",
        O::Replace => "replace",
        O::Newer => "newer",
    };
    flag("--overwrite", Some(ow.into()));
    if !spec.resume {
        flag("--no-resume", None);
    }
    flag(if spec.extract { "--extract" } else { "--no-extract" }, None);
    if spec.keep_archive {
        flag("--keep-archive", None);
    }
    if spec.link {
        flag("--link", None);
    }
    for r in &spec.rules {
        flag("--route", Some(r.text.clone()));
    }
    for g in &spec.select.include {
        flag("--include", Some(g.as_str().to_string()));
    }
    for g in &spec.select.exclude {
        flag("--exclude", Some(g.as_str().to_string()));
    }
    let mut skip: Vec<&String> = spec.select.skip.iter().collect();
    skip.sort();
    for s in skip {
        flag("--skip", Some(s.clone()));
    }
    match spec.check {
        crate::extract::Check::Verify => flag("--verify", None),
        crate::extract::Check::Repair => flag("--repair", None),
        crate::extract::Check::Off => {}
    }
    flag("--retries", Some(spec.max_retries.to_string()));
    flag("--connect-timeout", Some(spec.net.connect_timeout.as_secs_f64().to_string()));
    flag("--read-timeout", Some(spec.net.read_timeout.as_secs_f64().to_string()));
    if let Some(r) = spec.net.recv_buffer {
        flag("--recv-buffer", Some((r / 1024).max(1).to_string()));
    }
    if spec.net.http2 {
        flag("--http2", None);
    }
    flag("--buffers", Some(spec.buffers.to_string()));
    flag("--buffer-size", Some((spec.buffer_size / 1024).max(4).to_string()));
    flag("--min-split", Some((spec.min_split / 1024).max(1).to_string()));
    flag("--window", Some((spec.stream_window >> 20).max(1).to_string()));
    flag("--limits", Some(limits_text(&spec.limits.settings())));
    let r = auto.reactions_text();
    if !r.is_empty() {
        flag("--auto", Some(r));
    }
    if !auto.game_apps.is_empty() {
        flag("--game-apps", Some(auto.game_apps.join(",")));
    }
    for (f, v) in [("--busy-cpu", auto.busy_cpu), ("--busy-disk", auto.busy_disk), ("--cpu-target", auto.cpu_target)] {
        if v > 0 {
            flag(f, Some(v.to_string()));
        }
    }
    for e in &auto.schedule {
        flag("--schedule", Some(e.to_text()));
    }
    if torrent.no_dht {
        flag("--no-dht", None);
    }
    if torrent.no_trackers {
        flag("--no-trackers", None);
    }
    if torrent.no_web_seeds {
        flag("--no-web-seeds", None);
    }
    for p in &torrent.peers {
        flag("--peer", Some(p.clone()));
    }
    if let Some(p) = torrent.listen_port {
        flag("--listen-port", Some(p.to_string()));
    }
    if torrent.seed {
        flag("--seed", None);
    }
    if let Some(r) = torrent.seed_ratio {
        flag("--seed-ratio", Some(r.to_string()));
    }
    if let Some(t) = torrent.seed_time {
        flag("--seed-time", Some((t.as_secs_f64() / 60.0).to_string()));
    }
    if let Some(n) = &post.name {
        flag("--name", Some(n.clone()));
    }
    if post.start_menu {
        flag("--start-menu", None);
    }
    if post.desktop {
        flag("--desktop", None);
    }
    if let Some(t) = &post.shortcut_target {
        flag("--shortcut-target", Some(t.clone()));
    }
    for d in &post.path_dirs {
        flag("--add-to-path", Some(d.clone()));
    }
    if post.uninstall_entry {
        flag("--uninstall-entry", None);
    }
    if post.record {
        flag("--install-record", None);
    }
    if post.portable {
        flag("--portable", None);
    }
    a.push(spec.url.clone());
    check_args(&a)?;
    Ok(a)
}

// ---- the job file -----------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobFile {
    /// The unelevated process that may connect.
    pub parent: u32,
    /// Base name of the pipes.
    pub pipe: String,
    /// Temporarily exclude the destination from Defender scanning.
    pub defender: Option<PathBuf>,
    /// Instead of a job: remove these leftover Defender exclusions.
    pub undo: Vec<PathBuf>,
    pub args: Vec<String>,
}

const MAGIC: &str = "rivet-job 1";

impl JobFile {
    pub fn to_text(&self) -> String {
        let mut s = format!("{MAGIC}\nparent {}\npipe {}\n", self.parent, self.pipe);
        if let Some(d) = &self.defender {
            s.push_str(&format!("defender {}\n", d.display()));
        }
        for u in &self.undo {
            s.push_str(&format!("undo {}\n", u.display()));
        }
        for a in &self.args {
            s.push_str(&format!("arg {a}\n"));
        }
        s
    }

    pub fn parse(text: &str) -> std::result::Result<JobFile, String> {
        let mut lines = text.lines();
        if lines.next() != Some(MAGIC) {
            return Err("not a Rivet job".into());
        }
        let mut j = JobFile {
            parent: 0,
            pipe: String::new(),
            defender: None,
            undo: Vec::new(),
            args: Vec::new(),
        };
        for l in lines {
            let (k, v) = l.split_once(' ').unwrap_or((l, ""));
            match k {
                "parent" => j.parent = v.parse().map_err(|_| "bad parent")?,
                "pipe" => {
                    if !v.starts_with("rivet-") || !v[6..].chars().all(|c| c.is_ascii_hexdigit()) {
                        return Err("bad pipe name".into());
                    }
                    j.pipe = v.into();
                }
                "defender" => j.defender = Some(PathBuf::from(v)),
                "undo" => j.undo.push(PathBuf::from(v)),
                "arg" => j.args.push(v.into()),
                _ => return Err(format!("unknown line \"{k}\"")),
            }
        }
        if j.parent == 0 || j.pipe.is_empty() {
            return Err("incomplete job".into());
        }
        check_args(&j.args)?;
        if let Some(d) = &j.defender {
            // Only the job's own destination, and never a whole drive.
            let dest = j
                .args
                .windows(2)
                .find(|w| w[0] == "--dest" || w[0] == "-d")
                .map(|w| PathBuf::from(&w[1]));
            if dest.as_deref() != Some(d.as_path()) || !d.is_absolute() || d.parent().and_then(Path::parent).is_none() {
                return Err("the Defender exclusion must be the job's own destination folder".into());
            }
        }
        Ok(j)
    }
}

/// Destinations whose Defender exclusion is (or may still be) on: written
/// before an exclusion is added, cleared after it's removed, so one left
/// behind by a crash is noticed on the next start.
pub fn defender_marker() -> PathBuf {
    jobs_dir().with_file_name("defender-exclusions.txt")
}

/// Exclusions that may have been left on.
pub fn pending_exclusions() -> Vec<PathBuf> {
    std::fs::read_to_string(defender_marker())
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect()
}

pub fn mark_exclusion(dir: &Path, on: bool) {
    let mut v = pending_exclusions();
    v.retain(|p| p != dir);
    if on {
        v.push(dir.to_path_buf());
    }
    let m = defender_marker();
    if v.is_empty() {
        let _ = std::fs::remove_file(m);
    } else {
        if let Some(d) = m.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let text: String = v.iter().map(|p| format!("{}\n", p.display())).collect();
        let _ = std::fs::write(m, text);
    }
}

fn sha256(b: &[u8]) -> String {
    let mut h = Hasher::new(HashAlgo::Sha256);
    h.update(b);
    to_hex(&h.finalize())
}

/// The user's own folder for job files (tests point it elsewhere).
fn jobs_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("RIVET_JOBS_DIR") {
        return PathBuf::from(d);
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Rivet")
        .join("jobs")
}

/// Write a job file; returns its path and SHA-256.
pub fn write_job(job: &JobFile) -> io::Result<(PathBuf, String)> {
    let dir = jobs_dir();
    std::fs::create_dir_all(&dir)?;
    let p = dir.join(format!("{}.job", elevate::random_hex(12)));
    let text = job.to_text();
    std::fs::write(&p, &text)?;
    Ok((p, sha256(text.as_bytes())))
}

/// Read a job file once, check it against `sha` and parse it.
pub fn read_verified(path: &Path, sha: &str) -> std::result::Result<JobFile, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("can't read the job: {e}"))?;
    if !sha256(&bytes).eq_ignore_ascii_case(sha) {
        return Err("the job file doesn't match the one Rivet wrote".into());
    }
    JobFile::parse(std::str::from_utf8(&bytes).map_err(|_| "not text")?)
}

// ---- messages -----------------------------------------------------------------------

const UP_PROGRESS: u8 = 1;
const UP_TEXT: u8 = 2;
const UP_DONE: u8 = 3;
const DOWN_INTERRUPT: u8 = 1;
const DOWN_CANCEL: u8 = 2;
const DOWN_LIMITS: u8 = 3;
const MAX_FRAME: usize = 1 << 20;

fn frame(w: &mut dyn Write, kind: u8, body: &[u8]) -> io::Result<()> {
    let mut b = Vec::with_capacity(5 + body.len());
    b.push(kind);
    b.extend_from_slice(&(body.len() as u32).to_le_bytes());
    b.extend_from_slice(body);
    w.write_all(&b)
}

fn read_frame(r: &mut dyn Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut h = [0u8; 5];
    match r.read_exact(&mut h) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(h[1..5].try_into().unwrap()) as usize;
    if n > MAX_FRAME {
        return Err(io::Error::other("message too large"));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body)?;
    Ok(Some((h[0], body)))
}

struct Cur<'a>(&'a [u8]);

impl Cur<'_> {
    fn take(&mut self, n: usize) -> io::Result<&[u8]> {
        if self.0.len() < n {
            return Err(io::Error::other("short message"));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn f64(&mut self) -> io::Result<f64> {
        Ok(f64::from_bits(self.u64()?))
    }
}

const LIMITED: [&str; 4] = ["download cap", "disk cap", "CPU cap", "extraction speed"];

fn encode_progress(p: &Progress, u: &Usage) -> Vec<u8> {
    let mut b = Vec::with_capacity(2400);
    for v in [
        p.total.load(Relaxed),
        p.written.load(Relaxed),
        p.received.load(Relaxed),
        p.verified.load(Relaxed),
        p.resumed_from.load(Relaxed),
        p.consumed.load(Relaxed),
        p.extracted_files.load(Relaxed),
        p.extracted_bytes.load(Relaxed),
        p.uploaded.load(Relaxed),
        p.retries.load(Relaxed) as u64,
        p.connections.load(Relaxed) as u64,
    ] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.push(p.stage() as u8);
    for v in [u.net_bps, u.up_bps, u.disk_bps, u.cpu_percent] {
        b.extend_from_slice(&v.to_bits().to_le_bytes());
    }
    b.extend_from_slice(&u.ram.to_le_bytes());
    b.extend_from_slice(&u.connections.to_le_bytes());
    let bits = LIMITED
        .iter()
        .enumerate()
        .filter(|(_, n)| u.limited_by.contains(n))
        .fold(0u8, |a, (i, _)| a | 1 << i);
    b.push(bits);
    b.push(u.paused as u8);
    let auto = u.auto.as_deref().unwrap_or("").as_bytes();
    let auto = &auto[..auto.len().min(1000)];
    b.extend_from_slice(&(auto.len() as u16).to_le_bytes());
    b.extend_from_slice(auto);
    // The byte map, as fractions of each block.
    let total = p.total.load(Relaxed);
    let bs = crate::items::block_size(total) as f64;
    for i in 0..MAP_BLOCKS {
        let (r, w) = p.map.block(i);
        for v in [r, w] {
            b.extend_from_slice(&(((v as f64 / bs).min(1.0) * 65535.0).round() as u16).to_le_bytes());
        }
    }
    b
}

fn apply_progress(p: &Progress, body: &[u8]) -> io::Result<()> {
    let mut c = Cur(body);
    let total = c.u64()?;
    p.total.store(total, Relaxed);
    for a in [
        &p.written,
        &p.received,
        &p.verified,
        &p.resumed_from,
        &p.consumed,
        &p.extracted_files,
        &p.extracted_bytes,
        &p.uploaded,
    ] {
        a.store(c.u64()?, Relaxed);
    }
    p.retries.store(c.u64()? as u32, Relaxed);
    p.connections.store(c.u64()? as u32, Relaxed);
    let stage = c.u8()?;
    if stage <= Stage::Seeding as u8 {
        p.set_stage(stage_of(stage));
    }
    let (net, up, disk, cpu) = (c.f64()?, c.f64()?, c.f64()?, c.f64()?);
    let ram = c.u64()?;
    let connections = c.u32()?;
    let bits = c.u8()?;
    let paused = c.u8()? != 0;
    let n = c.u16()? as usize;
    let auto = String::from_utf8_lossy(c.take(n)?).into_owned();
    *p.remote_usage.lock().unwrap() = Some(Usage {
        net_bps: net,
        up_bps: up,
        disk_bps: disk,
        cpu_percent: cpu,
        ram,
        connections,
        limited_by: LIMITED
            .iter()
            .enumerate()
            .filter(|(i, _)| bits & 1 << i != 0)
            .map(|(_, n)| *n)
            .collect(),
        paused,
        auto: (!auto.is_empty()).then_some(auto),
    });
    if total != UNKNOWN {
        let bs = crate::items::block_size(total) as f64;
        for i in 0..MAP_BLOCKS {
            let (r, w) = (c.u16()?, c.u16()?);
            p.map
                .set_block(i, (r as f64 / 65535.0 * bs) as u64, (w as f64 / 65535.0 * bs) as u64);
        }
    }
    Ok(())
}

fn stage_of(v: u8) -> Stage {
    // Stage has no public constructor from u8; map through known values.
    [
        Stage::Connecting,
        Stage::Downloading,
        Stage::Verifying,
        Stage::Finalizing,
        Stage::Done,
        Stage::Failed,
        Stage::Retrying,
        Stage::Extracting,
        Stage::Seeding,
    ]
    .into_iter()
    .find(|s| *s as u8 == v)
    .unwrap_or(Stage::Connecting)
}

fn encode_limits(s: &LimitSettings) -> Vec<u8> {
    let mut b = Vec::new();
    for v in [s.download_bps, s.per_connection_bps, s.upload_bps, s.disk_bps, s.ram_bytes] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    for v in [s.max_connections, s.cpu_percent, s.threads] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    use rivet_platform::limits::Priority as P;
    b.push(match s.priority {
        P::Idle => 0,
        P::BelowNormal => 1,
        P::Normal => 2,
        P::AboveNormal => 3,
        P::High => 4,
    });
    b.extend_from_slice(&[s.background as u8, s.eco_qos as u8, s.io_low as u8]);
    let cores = s.cores.clone().unwrap_or_default();
    b.extend_from_slice(&(s.cores.as_ref().map_or(u16::MAX, |c| c.len() as u16)).to_le_bytes());
    for c in cores.iter().take(4096) {
        b.extend_from_slice(&(*c as u16).to_le_bytes());
    }
    b
}

fn decode_limits(body: &[u8]) -> io::Result<LimitSettings> {
    let mut c = Cur(body);
    let mut s = LimitSettings {
        download_bps: c.u64()?,
        per_connection_bps: c.u64()?,
        upload_bps: c.u64()?,
        disk_bps: c.u64()?,
        ram_bytes: c.u64()?,
        max_connections: c.u32()?,
        cpu_percent: c.u32()?.min(100),
        threads: c.u32()?,
        ..Default::default()
    };
    use rivet_platform::limits::Priority as P;
    s.priority = match c.u8()? {
        0 => P::Idle,
        1 => P::BelowNormal,
        3 => P::AboveNormal,
        4 => P::High,
        _ => P::Normal,
    };
    s.background = c.u8()? != 0;
    s.eco_qos = c.u8()? != 0;
    s.io_low = c.u8()? != 0;
    let n = c.u16()?;
    if n != u16::MAX {
        let mut v = Vec::new();
        for _ in 0..n.min(4096) {
            v.push(c.u16()? as usize);
        }
        s.cores = Some(v);
    }
    Ok(s)
}

// ---- the parent's side ---------------------------------------------------------

/// How a helper run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    /// rivet-cli's exit code.
    pub code: u8,
}

/// Output from the helper: (is stderr, text).
pub type OnText<'a> = &'a (dyn Fn(bool, &str) + Sync);

/// `rivet-cli.exe` next to this program.
pub fn cli_exe() -> Result<PathBuf> {
    let me = std::env::current_exe().map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
    let cli = me.with_file_name("rivet-cli.exe");
    if !cli.exists() {
        return Err(Error::new(
            ErrorKind::Usage,
            "Installing into a folder that needs administrator rights uses rivet-cli.exe, which must be next to rivet.exe",
        ));
    }
    Ok(cli)
}

/// Run `args` in an elevated helper (Windows asks the user first), showing
/// its progress in `progress` and forwarding stop requests from `control`
/// and limit changes from `limits`. `owner`: window that owns the prompt.
#[allow(clippy::too_many_arguments)]
pub fn run_elevated(
    args: Vec<String>,
    defender: Option<PathBuf>,
    undo: Vec<PathBuf>,
    progress: &Progress,
    control: &Control,
    limits: &Arc<Limits>,
    on_text: OnText,
    owner: Option<isize>,
) -> Result<Done> {
    check_args(&args).map_err(|m| Error::new(ErrorKind::Usage, m))?;
    let job = JobFile {
        parent: std::process::id(),
        pipe: format!("rivet-{}", elevate::random_hex(16)),
        defender,
        undo,
        args,
    };
    let (path, sha) = write_job(&job).map_err(|e| Error::disk("Couldn't write the job for the helper", e))?;
    struct Remove(PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = Remove(path.clone());
    let exe = cli_exe()?;
    let params = format!("--worker \"{}\" {sha}", path.display());
    let proc = elevate::run_elevated(&exe, &params, owner).map_err(|e| {
        if e.kind() == io::ErrorKind::PermissionDenied {
            Error::new(
                ErrorKind::Usage,
                "This folder needs administrator rights, and the request was declined. Choose a folder you can write to, or accept the prompt",
            )
        } else {
            Error::new(ErrorKind::Other, format!("Couldn't start the helper: {e}"))
        }
    })?;
    let (mut from, mut to) = elevate::connect(&job.pipe, &proc, Duration::from_secs(60)).map_err(|e| {
        Error::new(ErrorKind::Other, format!("Couldn't reach the helper: {e}"))
    })?;
    // Forward stop requests and limit changes.
    let stop = std::sync::atomic::AtomicBool::new(false);
    let result = std::thread::scope(|s| {
        s.spawn(|| {
            let mut sent_stop = None;
            let mut sent_limits = limits.effective();
            while !stop.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
                let st = control.stopped();
                if st.is_some() && st != sent_stop {
                    let op = match st {
                        Some(crate::control::StopReason::Cancel) => DOWN_CANCEL,
                        _ => DOWN_INTERRUPT,
                    };
                    if frame(&mut to, op, &[]).is_err() {
                        break;
                    }
                    sent_stop = st;
                }
                let now = limits.settings();
                if now != sent_limits {
                    if frame(&mut to, DOWN_LIMITS, &encode_limits(&now)).is_err() {
                        break;
                    }
                    sent_limits = now;
                }
            }
        });
        let r = (|| -> Result<Done> {
            let lost = |e: io::Error| Error::new(ErrorKind::Other, format!("Lost the helper: {e}"));
            loop {
                let Some((kind, body)) = read_frame(&mut from).map_err(lost)? else {
                    return Err(Error::new(ErrorKind::Other, "The helper ended without finishing the job"));
                };
                match kind {
                    UP_PROGRESS => apply_progress(progress, &body).map_err(lost)?,
                    UP_TEXT if !body.is_empty() => on_text(body[0] == 1, &String::from_utf8_lossy(&body[1..])),
                    UP_DONE if !body.is_empty() => return Ok(Done { code: body[0] }),
                    _ => return Err(Error::new(ErrorKind::Other, "The helper sent something unexpected")),
                }
            }
        })();
        stop.store(true, Relaxed);
        r
    });
    *progress.remote_usage.lock().unwrap() = None;
    let _ = proc.wait(Duration::from_secs(10));
    result
}

// ---- the helper's side ------------------------------------------------------------

/// The helper's connection to its parent.
pub struct Worker {
    up: std::sync::Mutex<Pipe>,
    down: std::sync::Mutex<Option<Pipe>>,
    pub job: JobFile,
}

impl Worker {
    /// Check the job and wait (at most a minute) for the parent named in it.
    pub fn connect(job_path: &Path, sha: &str) -> std::result::Result<Worker, String> {
        let job = read_verified(job_path, sha)?;
        let server = elevate::PipeServer::create(&job.pipe)
            .map_err(|e| format!("couldn't create the pipe (is another program using it?): {e}"))?;
        // Nobody connecting must not leave an elevated process behind.
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let c2 = connected.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(60));
            if !c2.load(Relaxed) {
                std::process::exit(3);
            }
        });
        let (up, down, pid) = server.accept().map_err(|e| format!("the parent didn't connect: {e}"))?;
        connected.store(true, Relaxed);
        if pid != job.parent {
            return Err("a different program connected to the helper".into());
        }
        Ok(Worker {
            up: std::sync::Mutex::new(up),
            down: std::sync::Mutex::new(Some(down)),
            job,
        })
    }

    fn send(&self, kind: u8, body: &[u8]) {
        let _ = frame(&mut *self.up.lock().unwrap(), kind, body);
    }

    pub fn text(&self, err: bool, s: &str) {
        for chunk in s.as_bytes().chunks(16 * 1024) {
            let mut b = vec![err as u8];
            b.extend_from_slice(chunk);
            self.send(UP_TEXT, &b);
        }
    }

    pub fn progress(&self, p: &Progress, u: &Usage) {
        self.send(UP_PROGRESS, &encode_progress(p, u));
    }

    pub fn done(&self, code: u8) {
        self.send(UP_DONE, &[code]);
    }

    /// Apply the parent's requests (stop, cancel, limits) until it closes.
    pub fn serve(&self, control: Arc<Control>, limits: Arc<Limits>) {
        let Some(mut down) = self.down.lock().unwrap().take() else {
            return;
        };
        std::thread::spawn(move || {
            loop {
                match read_frame(&mut down) {
                    Ok(Some((DOWN_INTERRUPT, _))) => control.interrupt(),
                    Ok(Some((DOWN_CANCEL, _))) => control.cancel(),
                    Ok(Some((DOWN_LIMITS, b))) => match decode_limits(&b) {
                        Ok(s) => {
                            let _ = limits.set(&s);
                        }
                        Err(_) => break,
                    },
                    // The parent went away: stop, keeping what's done.
                    Ok(None) | Err(_) => {
                        control.interrupt();
                        break;
                    }
                    // Anything else: not ours to do.
                    Ok(Some(_)) => {
                        control.interrupt();
                        break;
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_allowed_options_pass() {
        assert!(check_args(&a(&["https://x/y.zip", "--dest", "C:\\Program Files\\Y", "--cpu", "20", "-x", "--start-menu"])).is_ok());
        assert!(check_args(&a(&["--dest=C:\\A", "u"])).is_ok());
        for bad in [
            &["u", "--run", "calc"][..],
            &["u", "--preset", "p.toml"],
            &["u", "--queue", "q.txt"],
            &["u", "--uninstall", "r"],
            &["u", "--worker", "j", "h"],
            &["u", "--save-preset", "x"],
            &["u", "--then", "shutdown"],
            &["u", "v"],
            &["u", "--dest"],
            &["u\nx"],
        ] {
            assert!(check_args(&a(bad)).is_err(), "{bad:?}");
        }
        assert!(check_args(&a(&["u", "--run", "x"])).unwrap_err().contains("won't run a command"));
    }

    #[test]
    fn job_files_round_trip_and_are_pinned() {
        let j = JobFile {
            parent: 1234,
            pipe: "rivet-00ff".into(),
            defender: Some(PathBuf::from("C:\\Program Files\\X")),
            undo: vec![PathBuf::from("D:\\Old")],
            args: a(&["https://h/f.zip", "--dest", "C:\\Program Files\\X"]),
        };
        assert_eq!(JobFile::parse(&j.to_text()).unwrap(), j);
        let dir = std::env::temp_dir().join(format!("rivet-jobs-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("j.job");
        std::fs::write(&p, j.to_text()).unwrap();
        let sha = sha256(j.to_text().as_bytes());
        assert_eq!(read_verified(&p, &sha).unwrap(), j);
        // Any change to the file: refused.
        let mut t = std::fs::read_to_string(&p).unwrap();
        t = t.replace("f.zip", "g.zip");
        std::fs::write(&p, t).unwrap();
        assert!(read_verified(&p, &sha).is_err());
        let _ = std::fs::remove_dir_all(&dir);
        // Bad contents even with a matching hash.
        assert!(JobFile::parse("rivet-job 1\nparent 1\npipe rivet-zz\n").is_err());
        assert!(JobFile::parse("rivet-job 1\nparent 1\npipe rivet-ab\narg --run\narg x\n").is_err());
        assert!(JobFile::parse("rivet-job 1\nparent 1\npipe rivet-ab\nexec calc\n").is_err());
        // An exclusion only for the job's own destination, never a drive.
        let other = JobFile {
            defender: Some(PathBuf::from("C:\\Windows")),
            ..j.clone()
        };
        assert!(JobFile::parse(&other.to_text()).is_err());
        let root = JobFile {
            defender: Some(PathBuf::from("C:\\")),
            args: a(&["u", "--dest", "C:\\"]),
            ..j.clone()
        };
        assert!(JobFile::parse(&root.to_text()).is_err());
    }

    #[test]
    fn limits_text_round_trips() {
        let s = LimitSettings {
            download_bps: 5 << 20,
            per_connection_bps: 1 << 20,
            upload_bps: 7,
            disk_bps: 9,
            max_connections: 4,
            ram_bytes: 32 << 20,
            cpu_percent: 25,
            threads: 3,
            priority: rivet_platform::limits::Priority::BelowNormal,
            background: true,
            eco_qos: false,
            io_low: true,
            cores: Some(vec![0, 2]),
        };
        assert_eq!(parse_limits_text(&limits_text(&s)).unwrap(), s);
        assert_eq!(parse_limits_text(&limits_text(&LimitSettings::default())).unwrap(), LimitSettings::default());
        assert!(parse_limits_text("cpu=x").is_err());
        assert!(parse_limits_text("run=1").is_err());
    }

    #[test]
    fn job_args_refuse_commands_and_pass_the_checks() {
        let mut spec = crate::download::DownloadSpec::new("https://h/app.zip", "C:\\Program Files\\App");
        spec.extract = true;
        spec.select.skip = Arc::new(["docs".to_string(), "a b/c.txt".to_string()].into_iter().collect());
        let post = crate::install::PostInstall {
            start_menu: true,
            ..Default::default()
        };
        let a = job_args(&spec, &TorrentFlags::default(), &Default::default(), &post).unwrap();
        assert_eq!(a.last().unwrap(), "https://h/app.zip");
        assert!(a.windows(2).any(|w| w[0] == "--skip" && w[1] == "a b/c.txt"));
        assert!(a.contains(&"--start-menu".to_string()));
        let bad = crate::install::PostInstall {
            run: Some("calc".into()),
            ..Default::default()
        };
        assert!(job_args(&spec, &TorrentFlags::default(), &Default::default(), &bad).is_err());
    }

    #[test]
    fn messages_round_trip() {
        let p = Progress::default();
        p.total.store(10_000, Relaxed);
        p.written.store(4_000, Relaxed);
        p.set_stage(Stage::Extracting);
        p.map.written(10_000, 0, 4_000);
        let u = Usage {
            net_bps: 1.5e6,
            cpu_percent: 12.5,
            ram: 8 << 20,
            limited_by: vec!["disk cap"],
            paused: true,
            auto: Some("paused: on battery".into()),
            ..Default::default()
        };
        let q = Progress::default();
        apply_progress(&q, &encode_progress(&p, &u)).unwrap();
        assert_eq!(q.written.load(Relaxed), 4_000);
        assert_eq!(q.stage(), Stage::Extracting);
        let r = q.remote_usage.lock().unwrap().clone().unwrap();
        assert_eq!(r.limited_by, vec!["disk cap"]);
        assert!(r.paused);
        assert_eq!(r.auto.as_deref(), Some("paused: on battery"));
        let (_, w) = q.map.block(0);
        assert!(w > 0);
        let s = LimitSettings {
            download_bps: 5 << 20,
            cpu_percent: 30,
            cores: Some(vec![2, 3]),
            eco_qos: true,
            ..Default::default()
        };
        assert_eq!(decode_limits(&encode_limits(&s)).unwrap(), s);
        assert!(decode_limits(&[1, 2, 3]).is_err());
    }
}
