//! The worker thread: plans and runs jobs off the UI thread. Results go into
//! a queue and the window is poked with a message; progress is read straight
//! from the shared [`Progress`] at the UI's own pace.

use rivet_core::download::{self, DownloadSpec, human};
use rivet_core::extract::{self, EntryInfo};
use rivet_core::progress::Progress;
use rivet_core::{Control, Error, ErrorKind};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Http,
    Local,
    Torrent,
}

pub fn kind_of(source: &str) -> Option<Kind> {
    let s = source.trim();
    if s.is_empty() {
        return None;
    }
    if rivet_core::url::is_torrent_source(s) {
        return Some(Kind::Torrent);
    }
    let l = s.to_ascii_lowercase();
    if l.starts_with("http://") || l.starts_with("https://") {
        return Some(Kind::Http);
    }
    Some(Kind::Local)
}

/// Torrent-only settings from the options row.
#[derive(Clone, Debug, Default)]
#[cfg_attr(not(feature = "torrent"), allow(dead_code))]
pub struct TorrentOpts {
    pub dht: bool,
    pub seed: bool,
    pub seed_ratio: Option<f64>,
}

#[derive(Clone)]
#[cfg_attr(not(feature = "torrent"), allow(dead_code))]
pub struct Request {
    /// Increases with every new plan; stale results are ignored.
    pub generation: u64,
    pub spec: DownloadSpec,
    pub torrent: TorrentOpts,
    /// Shortcuts, PATH, Apps & Features... after a successful install.
    pub post: rivet_core::install::PostInstall,
    /// Automatic rules (handed to the elevated helper when one runs the job).
    pub auto: rivet_core::auto::AutoRules,
    /// Exclude the destination from Defender scanning during the install.
    pub defender: bool,
    /// The main window (owns the UAC prompt).
    pub owner: isize,
}

/// Does this job run in the elevated helper (a destination this user
/// can't write to, or the opt-in Defender exclusion)?
pub fn needs_helper(r: &Request) -> bool {
    if rivet_platform::storage::is_elevated() {
        return false;
    }
    if r.defender || std::env::var_os("RIVET_FORCE_HELPER").is_some() {
        return true;
    }
    let dest = std::path::absolute(&r.spec.dest_dir).unwrap_or_else(|_| r.spec.dest_dir.clone());
    !rivet_platform::elevate::can_write(&dest)
        || r.spec.rules.iter().any(|x| !rivet_platform::elevate::can_write(&x.target))
}

/// Run the job in the elevated helper; its progress lands in `progress`.
fn run_helper(r: &Request, progress: &Progress, control: &Control) -> Result<Outcome, Error> {
    let tf = rivet_core::helper::TorrentFlags {
        no_dht: !r.torrent.dht,
        seed: r.torrent.seed,
        seed_ratio: r.torrent.seed_ratio,
        ..Default::default()
    };
    let args = rivet_core::helper::job_args(&r.spec, &tf, &r.auto, &r.post)
        .map_err(|m| Error::new(ErrorKind::Usage, m))?;
    // Whole lines of the helper's output: (stdout, stderr).
    let text = Mutex::new((String::new(), String::new()));
    let on_text = |err: bool, t: &str| {
        let mut g = text.lock().unwrap();
        if err { g.1.push_str(t) } else { g.0.push_str(t) }
    };
    let dest = std::path::absolute(&r.spec.dest_dir).unwrap_or_else(|_| r.spec.dest_dir.clone());
    let d = rivet_core::helper::run_elevated(
        args,
        r.defender.then_some(dest),
        Vec::new(),
        progress,
        control,
        &r.spec.limits,
        &on_text,
        Some(r.owner),
    )?;
    let (out, err) = text.into_inner().unwrap();
    let lines = |s: &str| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect::<Vec<_>>();
    let (out, err) = (lines(&out), lines(&err));
    let warnings: Vec<String> = out
        .iter()
        .chain(err.iter())
        .filter_map(|l| l.strip_prefix("warning: ").map(String::from))
        .collect();
    let checking = r.spec.check != extract::Check::Off;
    if d.code == 0 || (checking && d.code == 5) {
        let summary = out
            .iter()
            .rev()
            .find(|l| !l.starts_with("warning:") && !l.starts_with("note:"))
            .cloned()
            .unwrap_or_else(|| "Done.".into());
        return Ok(Outcome {
            summary,
            warnings,
            problems: d.code == 5,
            installed: None, // the helper did any post-install steps
        });
    }
    let kind = match d.code {
        2 => ErrorKind::Usage,
        3 => ErrorKind::Network,
        4 => ErrorKind::Disk,
        5 => ErrorKind::Integrity,
        6 => ErrorKind::Exists,
        130 if matches!(control.stopped(), Some(rivet_core::control::StopReason::Cancel)) => ErrorKind::Cancelled,
        130 => ErrorKind::Interrupted,
        _ => ErrorKind::Other,
    };
    let msg = err
        .iter()
        .rev()
        .find_map(|l| l.strip_prefix("error: "))
        .map(String::from)
        .unwrap_or_else(|| format!("The installer helper stopped (exit code {})", d.code));
    Err(Error::new(kind, msg))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Normal,
    Strong,
    Warn,
}

/// What the plan step found, ready to show.
#[derive(Clone, Debug)]
pub struct PlanInfo {
    pub kind: Kind,
    pub name: String,
    /// Shown under the source: hosts, security, size...
    pub lines: Vec<(String, Tone)>,
    pub size: Option<u64>,
    /// Files, when known up front (zip index, local archive, torrent).
    pub entries: Option<Vec<EntryInfo>>,
    /// Where files go by default (dest, or dest\<torrent name>).
    pub root: PathBuf,
    /// Entries are routed and picked (an archive that gets extracted, or a
    /// multi-file torrent), as opposed to one file saved as-is.
    pub routed: bool,
    /// For a single raw file: where it is saved.
    pub save_as: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub summary: String,
    pub warnings: Vec<String>,
    /// Verify found missing or changed files.
    pub problems: bool,
    /// What the install wrote (for post-install steps).
    pub installed: Option<rivet_core::install::Installed>,
}

pub enum Event {
    Planned(u64, Result<PlanInfo, Error>),
    Finished(u64, Result<Outcome, Error>),
}

enum Cmd {
    Plan(Request, Arc<Control>),
    Run(Request, Arc<Progress>, Arc<Control>),
}

pub struct Worker {
    tx: Sender<Cmd>,
    pub events: Arc<Mutex<VecDeque<Event>>>,
}

impl Worker {
    /// `notify` is called (on the worker thread) after each event is queued.
    pub fn start(notify: impl Fn() + Send + 'static) -> Worker {
        let (tx, rx) = channel();
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let ev = events.clone();
        std::thread::Builder::new()
            .name("rivet-job".into())
            .spawn(move || run(rx, ev, notify))
            .expect("spawn worker");
        Worker { tx, events }
    }

    pub fn plan(&self, r: Request, control: Arc<Control>) {
        let _ = self.tx.send(Cmd::Plan(r, control));
    }

    pub fn run(&self, r: Request, progress: Arc<Progress>, control: Arc<Control>) {
        let _ = self.tx.send(Cmd::Run(r, progress, control));
    }
}

fn run(rx: Receiver<Cmd>, events: Arc<Mutex<VecDeque<Event>>>, notify: impl Fn()) {
    #[cfg(feature = "torrent")]
    let mut held: Option<(u64, rivet_core::torrent::Torrent)> = None;
    let push = |e: Event| {
        events.lock().unwrap().push_back(e);
        notify();
    };
    for cmd in rx {
        match cmd {
            Cmd::Plan(r, control) => {
                let generation = r.generation;
                let res = match kind_of(&r.spec.url) {
                    #[cfg(feature = "torrent")]
                    Some(Kind::Torrent) => {
                        held = None;
                        plan_torrent(&r, &control).map(|(info, t)| {
                            held = Some((generation, t));
                            info
                        })
                    }
                    #[cfg(not(feature = "torrent"))]
                    Some(Kind::Torrent) => Err(Error::new(
                        ErrorKind::Usage,
                        "Torrents and magnet links need the full build of Rivet (this is the lite build: HTTP and archives only)",
                    )),
                    Some(Kind::Http) => plan_http(&r.spec, &control),
                    Some(Kind::Local) => plan_local(&r.spec),
                    None => continue,
                };
                push(Event::Planned(generation, res));
            }
            Cmd::Run(r, progress, control) => {
                let generation = r.generation;
                let t0 = Instant::now();
                for w in r.spec.limits.apply_os() {
                    let _ = w; // shown by the CLI; the GUI shows limits live instead
                }
                let res = match kind_of(&r.spec.url) {
                    _ if needs_helper(&r) => {
                        #[cfg(feature = "torrent")]
                        {
                            held = None; // the helper plans its own
                        }
                        run_helper(&r, &progress, &control)
                    }
                    #[cfg(feature = "torrent")]
                    Some(Kind::Torrent) => {
                        let t = match held.take() {
                            Some((g, t)) if g == generation => Ok(t),
                            _ => plan_torrent(&r, &control).map(|(_, t)| t),
                        };
                        t.and_then(|t| run_torrent(t, &r, &progress, &control, t0))
                    }
                    Some(Kind::Http) => run_http(&r.spec, &progress, &control, t0),
                    Some(Kind::Local) => run_local(&r.spec, &progress, &control, t0),
                    _ => Err(Error::new(ErrorKind::Usage, "No source given")),
                };
                if res.is_err()
                    && let Some(items) = &progress.items
                {
                    items.fail_unfinished();
                }
                let res = res.map(|mut o| {
                    if !r.post.is_empty() && r.spec.check == extract::Check::Off {
                        post_install(&r.post, &mut o);
                    }
                    o
                });
                push(Event::Finished(generation, res));
            }
        }
    }
}

fn free_line(dir: &Path, need: Option<u64>) -> Option<(String, Tone)> {
    let root = rivet_platform::fs::volume_root(dir);
    let free = rivet_platform::storage::free_space(&root).ok()?;
    let fits = need.map(|n| free >= n);
    Some(match fits {
        Some(false) => (
            format!(
                "Drive {}: {} free, NOT ENOUGH for {}",
                root.display(),
                human(free),
                human(need.unwrap_or(0))
            ),
            Tone::Warn,
        ),
        _ => (
            format!("Drive {}: {} free", root.display(), human(free)),
            Tone::Normal,
        ),
    })
}

/// A destination this user can't write to: say so before Start.
fn admin_line(dest: &Path) -> Option<(String, Tone)> {
    let dest = std::path::absolute(dest).unwrap_or_else(|_| dest.to_path_buf());
    (!rivet_platform::storage::is_elevated() && !rivet_platform::elevate::can_write(&dest)).then(|| {
        (
            "Needs administrator rights here: Windows asks when you start".into(),
            Tone::Strong,
        )
    })
}

/// Installs with this many files get a note about Defender's scanning.
const DEFENDER_HINT_FILES: usize = 1000;

fn defender_note(files: usize) -> Option<&'static str> {
    (files >= DEFENDER_HINT_FILES && rivet_platform::defender::realtime_scanning() == Some(true))
        .then_some("Defender scans each new file (More can pause that for this folder)")
}

fn plan_http(spec: &DownloadSpec, control: &Control) -> Result<PlanInfo, Error> {
    let p = download::plan(spec, control)?;
    let mut lines = vec![(
        format!(
            "{}  ·  {}",
            p.hosts.join("  ->  "),
            if p.tls {
                "HTTPS, certificate verified by Windows"
            } else {
                "plain HTTP, NOT encrypted"
            }
        ),
        if p.tls { Tone::Strong } else { Tone::Warn },
    )];
    let mut facts = vec![match p.total {
        Some(t) => human(t),
        None => "size unknown".into(),
    }];
    facts.push(if p.resumable {
        "resumable".into()
    } else {
        "can't resume".into()
    });
    if p.max_connections > 1 {
        facts.push(format!("up to {} connections", p.max_connections));
    }
    let usable = p.mirrors.iter().filter(|m| m.usable).count();
    if !p.mirrors.is_empty() {
        facts.push(format!("{usable} of {} mirrors usable", p.mirrors.len()));
    }
    if p.resume_from > 0 {
        facts.push(format!("{} already downloaded", human(p.resume_from)));
    }
    if spec.extract
        && let Some(n) = p
            .entries
            .as_ref()
            .and_then(|e| defender_note(e.iter().filter(|e| !e.dir).count()))
    {
        facts.push(n.into());
    }
    lines.push((facts.join("  ·  "), Tone::Normal));
    if let Some(l) = admin_line(&spec.dest_dir) {
        lines.push(l);
    } else if let Some(l) = free_line(&spec.dest_dir, p.total) {
        lines.push(l);
    }
    let routed = spec.extract;
    if routed && p.entries.is_none() {
        lines.push((
            "The file list appears once the download starts (this archive type has no index up front)".into(),
            Tone::Normal,
        ));
    }
    Ok(PlanInfo {
        kind: Kind::Http,
        name: p.file_name.clone(),
        lines,
        size: p.total,
        entries: if routed { p.entries } else { None },
        root: spec.dest_dir.clone(),
        routed,
        save_as: (!routed).then_some(p.dest_path),
    })
}

fn plan_local(spec: &DownloadSpec) -> Result<PlanInfo, Error> {
    let path = Path::new(spec.url.trim());
    let folder = path.is_dir();
    if !folder && !path.is_file() {
        return Err(Error::new(
            ErrorKind::Usage,
            format!(
                "{} doesn't exist. Give a link (https://...), a magnet link, a .torrent, an archive or a folder",
                path.display()
            ),
        ));
    }
    let entries = extract::list_file(path)?;
    let bytes: u64 = entries.iter().filter(|e| !e.dir).map(|e| e.size).sum();
    let size = if folder { Some(bytes) } else { std::fs::metadata(path).map(|m| m.len()).ok() };
    let files = entries.iter().filter(|e| !e.dir).count();
    let mut lines = vec![(
        format!(
            "{}  ·  {} files, {}  ·  nothing is downloaded{}",
            if folder { "Local folder" } else { "Local archive" },
            files,
            if folder { human(bytes) } else { format!("{} unpacked", human(bytes)) },
            defender_note(files).map(|n| format!("  ·  {n}")).unwrap_or_default()
        ),
        Tone::Strong,
    )];
    if let Some(l) = admin_line(&spec.dest_dir) {
        lines.push(l);
    } else if let Some(l) = free_line(&spec.dest_dir, Some(bytes)) {
        lines.push(l);
    }
    Ok(PlanInfo {
        kind: Kind::Local,
        name: path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        lines,
        size,
        entries: Some(entries),
        root: spec.dest_dir.clone(),
        routed: true,
        save_as: None,
    })
}

#[cfg(feature = "torrent")]
fn torrent_spec(r: &Request) -> rivet_core::torrent::TorrentSpec {
    let mut s = rivet_core::torrent::TorrentSpec::from_download(&r.spec);
    s.dht = r.torrent.dht;
    s.seed = r.torrent.seed.then_some(rivet_core::torrent::Seed {
        ratio: r.torrent.seed_ratio,
        time: None,
    });
    s
}

#[cfg(feature = "torrent")]
fn torrent_info(p: &rivet_core::torrent::TorrentPlan) -> PlanInfo {
    let mut lines = Vec::new();
    let mut peers = Vec::new();
    if p.dht_hosts.is_empty() {
        peers.push("DHT off".to_string());
    } else {
        peers.push(format!("DHT via {}", p.dht_hosts.join(", ")));
    }
    if !p.trackers.is_empty() {
        peers.push(format!("trackers: {}", p.trackers.join(", ")));
    }
    if !p.web_seeds.is_empty() {
        peers.push(format!("web seeds: {}", p.web_seeds.join(", ")));
    }
    lines.push((peers.join("  ·  "), Tone::Strong));
    let picked = p.files.iter().filter(|f| f.selected).count();
    let real = p.files.iter().filter(|f| !f.padding).count();
    lines.push((
        format!(
            "Torrent \"{}\"  ·  {} total, downloading {} ({picked} of {real} files)  ·  {}",
            p.name,
            human(p.total),
            human(p.selected_bytes),
            match p.listen {
                Some(a) => format!("accepting peers on {a}"),
                None => "outgoing connections only".into(),
            }
        ),
        Tone::Normal,
    ));
    for v in p.volumes() {
        lines.push(if v.fits() {
            (
                format!(
                    "Drive {}: {} free",
                    v.root.display(),
                    human(v.free.unwrap_or(0))
                ),
                Tone::Normal,
            )
        } else if v.too_big() {
            (
                format!("Drive {}: {}", v.root.display(), v.problem().unwrap_or_default()),
                Tone::Warn,
            )
        } else {
            (
                format!(
                    "Drive {}: {} free, NOT ENOUGH for {}",
                    v.root.display(),
                    human(v.free.unwrap_or(0)),
                    human(v.bytes)
                ),
                Tone::Warn,
            )
        });
    }
    let routed = p.archive.is_none();
    PlanInfo {
        kind: Kind::Torrent,
        name: p.name.clone(),
        lines,
        size: Some(p.selected_bytes),
        entries: routed.then(|| p.entries()),
        root: p.root.clone(),
        routed,
        save_as: None,
    }
}

#[cfg(feature = "torrent")]
fn plan_torrent(
    r: &Request,
    control: &Control,
) -> Result<(PlanInfo, rivet_core::torrent::Torrent), Error> {
    // Open with everything picked; the UI's picks are applied with
    // `reselect` (no second metadata fetch).
    let mut spec = torrent_spec(r);
    let (select, rules) = (spec.select.clone(), spec.rules.clone());
    spec.select = Default::default();
    spec.rules = Vec::new();
    let mut t = rivet_core::torrent::Torrent::open(spec, control)?;
    let _ = t.reselect(|s| {
        s.select = select;
        s.rules = rules;
    });
    Ok((torrent_info(&t.plan), t))
}

fn outcome(summary: String, warnings: Vec<String>) -> Outcome {
    Outcome {
        summary,
        warnings,
        problems: false,
        installed: None,
    }
}

fn installed(
    spec: &DownloadSpec,
    files: Vec<(PathBuf, u64)>,
    dirs: Vec<PathBuf>,
) -> rivet_core::install::Installed {
    rivet_core::install::Installed {
        source: spec.url.clone(),
        root: spec.dest_dir.clone(),
        files,
        dirs,
    }
}

/// Run the post-install steps and add what they did to the outcome.
fn post_install(post: &rivet_core::install::PostInstall, o: &mut Outcome) {
    let Some(inst) = o.installed.take() else {
        return;
    };
    let exe = std::env::current_exe().unwrap_or_default();
    match rivet_core::install::finish(post, &inst, &exe) {
        Ok(f) => {
            let mut notes = Vec::new();
            if !f.shortcuts.is_empty() {
                notes.push(format!("{} shortcut(s)", f.shortcuts.len()));
            }
            if !f.path_added.is_empty() {
                notes.push("added to PATH".to_string());
            }
            if f.entry.is_some() {
                notes.push("in Apps & Features".to_string());
            }
            if let Some(c) = &f.ran {
                notes.push(format!("started \"{c}\""));
            }
            if !notes.is_empty() {
                o.summary.push_str(&format!("; {}", notes.join(", ")));
            }
            o.warnings.extend(f.warnings);
        }
        Err(e) => o
            .warnings
            .insert(0, format!("installed, but a post-install step failed: {e}")),
    }
}

/// The result of verify / repair, from the report's lists.
fn check_outcome(rep: Option<&extract::ExtractReport>, check: extract::Check) -> Outcome {
    let Some(rep) = rep else {
        return outcome("Checked: nothing to compare".into(), Vec::new());
    };
    let s = &rep.stats;
    let bad = s.missing.len() + s.changed.len();
    let mut summary = format!(
        "Checked {} files: {} ok, {} missing, {} changed",
        s.checked_ok as usize + bad,
        s.checked_ok,
        s.missing.len(),
        s.changed.len()
    );
    if check == extract::Check::Repair && bad > 0 {
        summary.push_str(&format!("; repaired {}", s.repaired));
    } else if check == extract::Check::Verify && bad > 0 {
        summary.push_str(". More > Repair install fixes them");
    }
    let warnings = s
        .missing
        .iter()
        .map(|p| format!("missing: {p}"))
        .chain(s.changed.iter().map(|p| format!("changed: {p}")))
        .take(50)
        .collect();
    Outcome {
        summary,
        warnings,
        problems: check == extract::Check::Verify && bad > 0,
        installed: None,
    }
}

fn speed(bytes: u64, t0: Instant) -> String {
    format!(
        "{}/s",
        human((bytes as f64 / t0.elapsed().as_secs_f64().max(1e-3)) as u64)
    )
}

fn run_http(
    spec: &DownloadSpec,
    progress: &Progress,
    control: &Control,
    t0: Instant,
) -> Result<Outcome, Error> {
    let o = download::download(spec, progress, control, &|_| {})?;
    if spec.check != extract::Check::Off {
        return Ok(check_outcome(o.extracted.as_ref(), spec.check));
    }
    if o.skipped {
        return Ok(outcome(
            format!("{} already exists; left alone", o.path.display()),
            Vec::new(),
        ));
    }
    let fresh = o.bytes - o.resumed_from;
    let (summary, warnings) = match &o.extracted {
        Some(rep) => (
            format!(
                "Installed {} files ({}) from {} in {:.1}s, downloaded at {}",
                rep.stats.files,
                human(rep.stats.bytes),
                rep.format,
                t0.elapsed().as_secs_f64(),
                speed(fresh, t0)
            ),
            rep.warnings
                .iter()
                .chain(&rep.stats.warnings)
                .cloned()
                .collect(),
        ),
        None => (
            format!(
                "Saved {} ({}) in {:.1}s at {}{}",
                o.path.display(),
                human(o.bytes),
                t0.elapsed().as_secs_f64(),
                speed(fresh, t0),
                o.digest
                    .as_ref()
                    .map(|(a, _)| format!(", {} verified", a.name()))
                    .unwrap_or_default()
            ),
            Vec::new(),
        ),
    };
    let mut out = outcome(summary, warnings);
    out.installed = Some(match &o.extracted {
        Some(rep) => installed(
            spec,
            rep.stats.entries.clone(),
            rep.stats.created_dirs.clone(),
        ),
        None => installed(spec, vec![(o.path.clone(), o.bytes)], Vec::new()),
    });
    Ok(out)
}

fn run_local(
    spec: &DownloadSpec,
    progress: &Progress,
    control: &Control,
    t0: Instant,
) -> Result<Outcome, Error> {
    let opts = extract::ExtractOptions {
        overwrite: spec.overwrite,
        check: spec.check,
        writers: spec.extract_writers,
        log_path: None,
        tag: None,
        rules: spec.rules.clone(),
        select: spec.select.clone(),
        link: spec.link,
        limits: spec.limits.clone(),
    };
    let rep = extract::extract_file(
        Path::new(spec.url.trim()),
        &spec.dest_dir,
        &opts,
        progress,
        control,
    )?;
    if spec.check != extract::Check::Off {
        return Ok(check_outcome(Some(&rep), spec.check));
    }
    let mut out = outcome(
        format!(
            "Installed {} files ({}) from {} in {:.1}s",
            rep.stats.files,
            human(rep.stats.bytes),
            rep.format,
            t0.elapsed().as_secs_f64()
        ),
        rep.warnings
            .iter()
            .chain(&rep.stats.warnings)
            .cloned()
            .collect(),
    );
    out.installed = Some(installed(
        spec,
        rep.stats.entries.clone(),
        rep.stats.created_dirs.clone(),
    ));
    Ok(out)
}

#[cfg(feature = "torrent")]
fn run_torrent(
    mut t: rivet_core::torrent::Torrent,
    r: &Request,
    progress: &Progress,
    control: &Control,
    t0: Instant,
) -> Result<Outcome, Error> {
    let spec = torrent_spec(r);
    t.reselect(|s| {
        s.select = spec.select.clone();
        s.rules = spec.rules.clone();
        s.link = spec.link;
        s.overwrite = spec.overwrite;
        s.keep_archive = spec.keep_archive;
        s.seed = spec.seed.clone();
        s.check = spec.check;
    })?;
    let o = t.download(progress, control, &|_| {})?;
    if spec.check != extract::Check::Off {
        return Ok(check_outcome(o.extracted.as_ref(), spec.check));
    }
    let mut summary = format!(
        "Downloaded {} ({}) in {:.1}s at {}, up to {} peers",
        o.name,
        human(o.bytes),
        t0.elapsed().as_secs_f64(),
        speed(o.downloaded, t0),
        o.peak_peers
    );
    if let Some(rep) = &o.extracted {
        summary.push_str(&format!(
            "; extracted {} files from {}",
            rep.stats.files, rep.format
        ));
    }
    if o.seeded.is_some() {
        summary.push_str(&format!("; seeded {}", human(o.uploaded)));
    }
    let mut out = outcome(summary, o.warnings.clone());
    out.installed = Some(match &o.extracted {
        Some(rep) => installed(
            &r.spec,
            rep.stats.entries.clone(),
            rep.stats.created_dirs.clone(),
        ),
        None => installed(&r.spec, o.installed.clone(), o.created_dirs.clone()),
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_kinds() {
        assert_eq!(kind_of("https://x.example/a.zip"), Some(Kind::Http));
        assert_eq!(kind_of(" HTTP://x/a "), Some(Kind::Http));
        assert_eq!(kind_of("magnet:?xt=urn:btih:abc"), Some(Kind::Torrent));
        assert_eq!(kind_of(r"C:\a\b.torrent"), Some(Kind::Torrent));
        assert_eq!(kind_of(r"C:\a\b.zip"), Some(Kind::Local));
        assert_eq!(kind_of("   "), None);
    }
}
