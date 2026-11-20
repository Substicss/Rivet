//! BitTorrent and magnet downloads (the `full` build), on top of librqbit.
//!
//! The flow matches an HTTP job: fetch the metadata, show the plan (files,
//! where each one goes, which DHT hosts are contacted), then download only
//! the picked files, straight to their destinations. A torrent that is one
//! archive is extracted while it downloads.
//!
//! Privacy and footprint: no DHT or peer state is saved, local peer discovery
//! is off, UPnP is off, and nothing listens for incoming connections unless a
//! listen address is given (that would also make Windows ask about the
//! firewall).

mod bridge;
mod storage;

use crate::control::{Control, StopReason};
use crate::download::{DownloadSpec, Overwrite, PART_SUFFIX, STATE_DIR, stopped_error};
use crate::error::{Error, ErrorKind, Result};
use crate::extract::{self, ExtractOptions, ExtractReport};
use crate::limits::Limits;
use crate::progress::{Event, Progress, Stage};
use crate::route::layout::{EntryInfo, VolumeUse, volumes};
use crate::route::{Place, Router, Rule, Selection};
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerOptions,
    ManagedTorrent, Session, SessionOptions, TorrentStatsState,
};
use std::collections::HashMap;
use std::io::BufReader;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use storage::{Files, RoutedFactory, Slot};

const POLL: Duration = Duration::from_millis(200);

/// Hosts the DHT contacts first to find other nodes (shown before a job).
pub fn dht_bootstrap_hosts() -> &'static [&'static str] {
    librqbit::dht::DHT_BOOTSTRAP
}

pub use crate::url::is_torrent_source;

/// Keep uploading after the download completes.
#[derive(Clone, Debug, Default)]
pub struct Seed {
    /// Stop once uploaded / downloaded reaches this.
    pub ratio: Option<f64>,
    /// Stop after this long.
    pub time: Option<Duration>,
}

#[derive(Clone, Debug)]
pub struct TorrentSpec {
    /// Magnet link, http(s) URL of a .torrent, local .torrent path, or info hash.
    pub source: String,
    pub dest_dir: PathBuf,
    pub overwrite: Overwrite,
    pub rules: Vec<Rule>,
    pub select: Selection,
    pub link: bool,
    /// Extract a torrent that is a single archive.
    pub extract: bool,
    /// Also keep that archive.
    pub keep_archive: bool,
    pub extract_writers: usize,
    pub limits: Arc<Limits>,
    /// Find peers through the DHT (contacts the hosts in [`dht_bootstrap_hosts`]).
    pub dht: bool,
    /// Ask the torrent's trackers for peers.
    pub trackers: bool,
    /// Extra peers to connect to.
    pub peers: Vec<SocketAddr>,
    /// Accept incoming connections on this address.
    pub listen: Option<SocketAddr>,
    pub seed: Option<Seed>,
    /// Give up on a magnet link when no peer sent the metadata by then.
    pub metadata_timeout: Duration,
    /// Verify or repair an existing install (files are checked in place).
    pub check: crate::extract::Check,
    /// Fetch files from the torrent's web seeds (HTTP mirrors) first.
    pub web_seeds: bool,
}

impl TorrentSpec {
    pub fn new(source: impl Into<String>, dest_dir: impl Into<PathBuf>) -> Self {
        Self {
            source: source.into(),
            dest_dir: dest_dir.into(),
            overwrite: Overwrite::Fail,
            rules: Vec::new(),
            select: Selection::default(),
            link: false,
            extract: true,
            keep_archive: false,
            extract_writers: 4,
            limits: Default::default(),
            dht: true,
            trackers: true,
            peers: Vec::new(),
            listen: None,
            seed: None,
            metadata_timeout: Duration::from_secs(120),
            check: crate::extract::Check::Off,
            web_seeds: true,
        }
    }

    /// Torrent job with the shared settings of an HTTP job spec.
    pub fn from_download(spec: &DownloadSpec) -> Self {
        Self {
            overwrite: spec.overwrite,
            rules: spec.rules.clone(),
            select: spec.select.clone(),
            link: spec.link,
            extract: spec.extract,
            keep_archive: spec.keep_archive,
            extract_writers: spec.extract_writers,
            limits: spec.limits.clone(),
            check: spec.check,
            ..Self::new(spec.url.clone(), spec.dest_dir.clone())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    /// Central directory read first (from the end), then streamed.
    Zip,
    /// tar, tar.gz/xz/zst, .gz/.xz/.zst: streamed front to back.
    Stream,
    /// Extracted once complete (its index is at the end).
    SevenZ,
}

fn archive_kind(name: &str) -> Option<ArchiveKind> {
    let l = name.to_ascii_lowercase();
    if l.ends_with(".zip") {
        Some(ArchiveKind::Zip)
    } else if l.ends_with(".7z") {
        Some(ArchiveKind::SevenZ)
    } else if [".tar", ".tgz", ".txz", ".tzst", ".gz", ".xz", ".zst"]
        .iter()
        .any(|e| l.ends_with(e))
    {
        Some(ArchiveKind::Stream)
    } else {
        None
    }
}

#[derive(Clone, Debug)]
pub struct TorrentFile {
    /// Path inside the torrent, `/`-separated (made safe for Windows).
    pub path: String,
    pub len: u64,
    /// Downloaded in this job.
    pub selected: bool,
    /// Where it is installed (None: not installed).
    pub dest: Option<PathBuf>,
    /// BEP 47 alignment padding (never stored).
    pub padding: bool,
    /// Not downloaded because the destination already exists (`Skip`).
    pub exists: bool,
}

#[derive(Clone, Debug)]
pub struct TorrentPlan {
    pub name: String,
    pub info_hash: String,
    pub piece_length: u32,
    /// Whole torrent.
    pub total: u64,
    /// Bytes this job downloads.
    pub selected_bytes: u64,
    pub files: Vec<TorrentFile>,
    /// Where files go by default (`dest`, or `dest\<name>` for a multi-file torrent).
    pub root: PathBuf,
    /// Set when the torrent is one archive that gets extracted into `dest`.
    pub archive: Option<ArchiveKind>,
    /// Routing for the installed files (or for the archive's entries).
    pub router: Router,
    pub dht_hosts: Vec<String>,
    /// Tracker hosts that will be asked for peers.
    pub trackers: Vec<String>,
    /// Peers the metadata lookup already found.
    pub peers_seen: usize,
    pub listen: Option<SocketAddr>,
    /// Hosts of the web seeds (HTTP mirrors) files are fetched from first.
    pub web_seeds: Vec<String>,
}

impl TorrentPlan {
    /// The torrent's files as entries for the layout preview (`--plan`).
    pub fn entries(&self) -> Vec<EntryInfo> {
        self.files
            .iter()
            .filter(|f| !f.padding)
            .map(|f| EntryInfo {
                path: f.path.clone(),
                size: f.len,
                dir: false,
            })
            .collect()
    }

    /// Space needed per drive, with free space.
    pub fn volumes(&self) -> Vec<VolumeUse> {
        match self.archive {
            // The archive is stored under dest while it is extracted; its
            // contents are checked against free space once its index is in.
            Some(_) => volumes(
                &Router::new(&self.root),
                self.files
                    .iter()
                    .filter(|f| f.selected)
                    .map(|f| (f.path.as_str(), f.len)),
            ),
            None => volumes(
                &self.router,
                self.files
                    .iter()
                    .filter(|f| f.selected)
                    .map(|f| (f.path.as_str(), f.len)),
            ),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TorrentOutcome {
    pub name: String,
    pub info_hash: String,
    /// Bytes of the selected files.
    pub bytes: u64,
    /// Bytes received from peers in this session.
    pub downloaded: u64,
    pub uploaded: u64,
    /// Bytes already on disk (verified) when the job started.
    pub resumed_from: u64,
    pub elapsed: Duration,
    /// Files installed (not counting an extracted archive's contents).
    pub files: usize,
    pub peak_peers: u32,
    pub seeded: Option<Duration>,
    pub extracted: Option<ExtractReport>,
    pub warnings: Vec<String>,
    /// Files now in place (path, size) and folders created, for an
    /// uninstall record.
    pub installed: Vec<(PathBuf, u64)>,
    pub created_dirs: Vec<PathBuf>,
}

/// Where each torrent file goes, for a spec's picks, routes and overwrite
/// policy. No network: used when opening and when the picks change.
fn place_files(
    spec: &TorrentSpec,
    raw: &[(String, u64, bool)],
    name: &str,
    multi: bool,
) -> Result<Placed> {
    let real: Vec<usize> = (0..raw.len()).filter(|&i| !raw[i].2).collect();
    let archive = if spec.extract && real.len() == 1 {
        archive_kind(&raw[real[0]].0)
    } else {
        None
    };
    let root = if multi && archive.is_none() {
        spec.dest_dir.join(name)
    } else {
        spec.dest_dir.clone()
    };
    let router = Router {
        dest: root.clone(),
        rules: spec.rules.clone(),
        select: spec.select.clone(),
        link: spec.link,
    };

    let mut files = Vec::with_capacity(raw.len());
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut existing = Vec::new();
    for (path, len, padding) in raw.iter().cloned() {
        let mut f = TorrentFile {
            path,
            len,
            selected: false,
            dest: None,
            padding,
            exists: false,
        };
        if !padding {
            let place = match archive {
                // The archive itself is always fetched; the picker and
                // routes apply to what is inside it.
                Some(_) => Place::At {
                    root: spec.dest_dir.clone(),
                    rel: PathBuf::from(&f.path),
                    rule: None,
                },
                None => router.place(&f.path),
            };
            if let Some(full) = place.full() {
                f.selected = true;
                let keep = archive.is_none() || spec.keep_archive;
                if keep {
                    let key = full.to_string_lossy().to_lowercase();
                    if let Some(other) = seen.insert(key, f.path.clone()) {
                        return Err(Error::new(
                            ErrorKind::Usage,
                            format!(
                                "\"{other}\" and \"{}\" would both be installed as {}. Route one of them elsewhere",
                                f.path,
                                full.display()
                            ),
                        ));
                    }
                    if full.exists() && spec.check == crate::extract::Check::Off {
                        match spec.overwrite {
                            Overwrite::Replace => {}
                            Overwrite::Skip | Overwrite::Newer => {
                                f.exists = true;
                                f.selected = false;
                            }
                            Overwrite::Fail => existing.push(full.clone()),
                        }
                    }
                    if !f.exists {
                        f.dest = Some(full);
                    }
                }
            }
        }
        files.push(f);
    }
    if let Some(first) = existing.first() {
        return Err(Error::new(
            ErrorKind::Exists,
            format!(
                "{} already exists{}. Use --overwrite to replace, or --skip-existing to keep what is there",
                first.display(),
                match existing.len() {
                    1 => String::new(),
                    n => format!(" (and {} more files)", n - 1),
                }
            ),
        ));
    }
    let selected_bytes = files.iter().filter(|f| f.selected).map(|f| f.len).sum();
    if !files.iter().any(|f| f.selected) {
        let why = if files.iter().any(|f| f.exists) {
            "every selected file already exists"
        } else {
            "the include/exclude patterns match none of its files"
        };
        return Err(Error::new(
            ErrorKind::Usage,
            format!("Nothing to download from this torrent: {why}"),
        ));
    }
    Ok(Placed {
        files,
        root,
        archive,
        router,
        selected_bytes,
    })
}

struct Placed {
    files: Vec<TorrentFile>,
    root: PathBuf,
    archive: Option<ArchiveKind>,
    router: Router,
    selected_bytes: u64,
}

/// A torrent whose metadata is in, ready to download.
pub struct Torrent {
    rt: tokio::runtime::Runtime,
    session: Arc<Session>,
    spec: TorrentSpec,
    pub plan: TorrentPlan,
    torrent_bytes: Vec<u8>,
    trackers: Vec<String>,
    seen_peers: Vec<SocketAddr>,
    /// (path, length, padding) per torrent file, for re-planning.
    raw: Vec<(String, u64, bool)>,
    multi: bool,
    /// Web seed URLs (BEP 19), and the torrent's name as the mirrors use it.
    web_seed_urls: Vec<String>,
    raw_name: String,
}

fn bps(v: u64) -> Option<NonZeroU32> {
    NonZeroU32::new(v.min(u32::MAX as u64) as u32)
}

/// Peers per torrent: the connection limit is sized for HTTP servers; a
/// swarm needs more, slower connections.
fn peer_limit(l: &Limits) -> Option<usize> {
    match l.max_connections.load(Relaxed) {
        0 => None,
        n => Some(n as usize * 10),
    }
}

fn engine_error(what: &str, e: anyhow::Error) -> Error {
    Error::new(ErrorKind::Network, format!("{what}: {e:#}"))
}

/// Run `fut`, polling `control` so a stop request ends the wait.
fn wait<T>(
    rt: &tokio::runtime::Runtime,
    fut: impl Future<Output = anyhow::Result<T>>,
    control: &Control,
    limit: Option<Duration>,
    what: &str,
) -> Result<T> {
    rt.block_on(async {
        tokio::pin!(fut);
        let t0 = Instant::now();
        loop {
            if let Some(r) = control.stopped() {
                return Err(stopped_error(r));
            }
            if let Some(l) = limit
                && t0.elapsed() > l
            {
                return Err(Error::new(
                    ErrorKind::Network,
                    format!(
                        "{what}: no peer sent the torrent's metadata within {} s. Check the link, try again later, or add a peer with --peer",
                        l.as_secs()
                    ),
                ));
            }
            match tokio::time::timeout(Duration::from_millis(250), &mut fut).await {
                Ok(Ok(v)) => return Ok(v),
                Ok(Err(e)) => return Err(engine_error(what, e)),
                Err(_) => {}
            }
        }
    })
}

fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let host = rest.split(['/', '?']).next()?;
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    (!host.is_empty()).then(|| host.to_string())
}

impl Torrent {
    /// Start the engine and fetch the torrent's metadata (from the file, the
    /// URL, or for a magnet link from peers).
    pub fn open(spec: TorrentSpec, control: &Control) -> Result<Torrent> {
        let threads = spec.limits.thread_budget();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads.clamp(1, 4))
            .max_blocking_threads(threads.clamp(2, 16))
            .thread_name("rivet-torrent")
            .enable_all()
            .build()
            .map_err(|e| Error::io(ErrorKind::Network, "Couldn't start the torrent engine", e))?;

        let mut so = SessionOptions {
            dht: spec.dht.then_some(DhtSessionConfig {
                bootstrap_addrs: None,
                port: None,
                persistence: None,
            }),
            disable_trackers: !spec.trackers,
            fastresume: false,
            persistence: None,
            listen: spec.listen.map(|a| ListenerOptions {
                listen_addr: a,
                ipv4_only: a.is_ipv4(),
                ..Default::default()
            }),
            disable_local_service_discovery: true,
            client_name_and_version: Some(format!("Rivet {}", env!("CARGO_PKG_VERSION"))),
            ratelimits: LimitsConfig {
                download_bps: bps(spec.limits.download.rate()),
                upload_bps: bps(spec.limits.upload.rate()),
            },
            peer_limit: peer_limit(&spec.limits),
            runtime_worker_threads: Some(threads.clamp(2, 16)),
            ..Default::default()
        };
        so.ipv4_only = spec.listen.is_some_and(|a| a.is_ipv4());
        let state = spec.dest_dir.join(STATE_DIR);
        let session = wait(
            &rt,
            Session::new_with_opts(state, so),
            control,
            None,
            "Couldn't start the torrent engine",
        )?;

        let src = spec.source.trim().to_string();
        let local = Path::new(&src);
        let (add, magnet) =
            if !src.contains("://") && !src.starts_with("magnet:") && local.is_file() {
                let bytes = std::fs::read(local)
                    .map_err(|e| Error::disk(format!("Couldn't read {}", local.display()), e))?;
                (AddTorrent::from_bytes(bytes), None)
            } else if src.to_ascii_lowercase().starts_with("magnet:") || !src.contains("://") {
                (
                    AddTorrent::from_url(src.clone()),
                    librqbit::Magnet::parse(&src).ok(),
                )
            } else {
                (AddTorrent::from_url(src.clone()), None)
            };
        let opts = AddTorrentOptions {
            list_only: true,
            initial_peers: (!spec.peers.is_empty()).then(|| spec.peers.clone()),
            disable_trackers: !spec.trackers,
            ..Default::default()
        };
        let resp = wait(
            &rt,
            session.add_torrent(add, Some(opts)),
            control,
            magnet.as_ref().map(|_| spec.metadata_timeout),
            "Couldn't load the torrent",
        )?;
        let AddTorrentResponse::ListOnly(lo) = resp else {
            return Err(Error::new(
                ErrorKind::Network,
                "The torrent engine didn't return the file list",
            ));
        };

        let info_hash = lo.info_hash.as_string();
        let torrent_bytes = lo.torrent_bytes.to_vec();
        let mut trackers: Vec<String> = magnet.map(|m| m.trackers).unwrap_or_default();
        if let Ok(t) = librqbit::torrent_from_bytes(&torrent_bytes) {
            let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
            if let Some(a) = &t.announce {
                trackers.push(s(a.as_ref()));
            }
            for tier in &t.announce_list {
                trackers.extend(tier.iter().map(|a| s(a.as_ref())));
            }
        }
        trackers.dedup();
        let mut tracker_hosts: Vec<String> = Vec::new();
        if spec.trackers {
            for h in trackers.iter().filter_map(|t| host_of(t)) {
                if !tracker_hosts.contains(&h) {
                    tracker_hosts.push(h);
                }
            }
        }

        let raw_name = lo
            .info
            .name()
            .map(|n| n.into_owned())
            .unwrap_or_else(|| info_hash.clone());
        let name = crate::names::sanitize_file_name(&raw_name);
        let multi = lo.info.info().files.is_some();
        let mut raw = Vec::new();
        for fd in lo.info.iter_file_details() {
            let padding = fd.attrs().padding;
            let path = if multi {
                let joined: Vec<String> = fd
                    .filename
                    .iter_components()
                    .map(|c| c.into_owned())
                    .collect();
                let joined = joined.join("/");
                if padding {
                    joined
                } else {
                    match extract::path::safe_path(&joined) {
                        Ok(Some(sp)) => extract::slash(&sp.rel),
                        Ok(None) => {
                            return Err(Error::new(
                                ErrorKind::Usage,
                                format!("The torrent has a file without a name (\"{joined}\")"),
                            ));
                        }
                        Err(m) => {
                            return Err(Error::new(
                                ErrorKind::Usage,
                                format!("The torrent has an unsafe file name: {m}"),
                            ));
                        }
                    }
                }
            } else {
                name.clone()
            };
            raw.push((path, fd.len, padding));
        }

        let Placed {
            files,
            root,
            archive,
            router,
            selected_bytes,
        } = place_files(&spec, &raw, &name, multi)?;
        let plan = TorrentPlan {
            name,
            info_hash,
            piece_length: lo.info.lengths().default_piece_length(),
            total: lo.info.lengths().total_length(),
            selected_bytes,
            files,
            root,
            archive,
            router,
            dht_hosts: if spec.dht {
                dht_bootstrap_hosts()
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            } else {
                Vec::new()
            },
            trackers: tracker_hosts,
            peers_seen: lo.seen_peers.len(),
            listen: spec.listen,
            web_seeds: Vec::new(),
        };
        let mut web_seed_urls = Vec::new();
        if spec.web_seeds {
            web_seed_urls.extend(url_list(&torrent_bytes));
            web_seed_urls.extend(magnet_web_seeds(&spec.source));
            web_seed_urls.dedup();
        }
        let mut plan = plan;
        for h in web_seed_urls.iter().filter_map(|u| host_of(u)) {
            if !plan.web_seeds.contains(&h) {
                plan.web_seeds.push(h);
            }
        }
        Ok(Torrent {
            raw,
            multi,
            web_seed_urls,
            raw_name,
            rt,
            session,
            seen_peers: lo.seen_peers,
            spec,
            plan,
            torrent_bytes,
            trackers,
        })
    }

    /// Change picks, routes, overwrite or extraction settings after the
    /// metadata is in, without fetching it again. On error the plan is
    /// unchanged.
    pub fn reselect(&mut self, change: impl FnOnce(&mut TorrentSpec)) -> Result<()> {
        let mut spec = self.spec.clone();
        change(&mut spec);
        let p = place_files(&spec, &self.raw, &self.plan.name, self.multi)?;
        self.plan.files = p.files;
        self.plan.root = p.root;
        self.plan.archive = p.archive;
        self.plan.router = p.router;
        self.plan.selected_bytes = p.selected_bytes;
        self.spec = spec;
        Ok(())
    }

    /// Download the picked files (and extract, and seed, as asked).
    pub fn download(
        self,
        progress: &Progress,
        control: &Control,
        events: &(dyn Fn(Event) + Sync),
    ) -> Result<TorrentOutcome> {
        let t0 = Instant::now();
        let Torrent {
            rt,
            session,
            spec,
            plan,
            torrent_bytes,
            trackers,
            seen_peers,
            raw,
            multi,
            web_seed_urls,
            raw_name,
        } = self;
        let state_dir = spec.dest_dir.join(STATE_DIR);
        let scratch = state_dir.join(format!(
            "t-{}",
            &plan.info_hash[..16.min(plan.info_hash.len())]
        ));

        for v in plan.volumes() {
            if let Some(e) = v.error("this torrent") {
                return Err(e);
            }
        }

        // Where each file's bytes live while the torrent runs.
        let slot_paths: Vec<(PathBuf, Option<PathBuf>)> = plan
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| match &f.dest {
                // Checking an install: read (and fix) the files in place.
                Some(d) if spec.check != crate::extract::Check::Off => (d.clone(), Some(d.clone())),
                Some(d) => {
                    let mut p = d.clone().into_os_string();
                    p.push(PART_SUFFIX);
                    (PathBuf::from(p), Some(d.clone()))
                }
                None if f.selected => (scratch.join(&f.path), None),
                None => (scratch.join(format!("{i}.part")), None),
            })
            .collect();

        // Web seeds first: the torrent engine then checks every piece and
        // fetches only what's missing or wrong from peers.
        let mut seeded = WebSeeded::default();
        if spec.check == crate::extract::Check::Off && !web_seed_urls.is_empty() {
            seeded = web_seed(
                &spec,
                &plan,
                &raw,
                &raw_name,
                multi,
                &web_seed_urls,
                &slot_paths,
                progress,
                control,
                events,
            );
            if let Some(r) = control.stopped() {
                for i in &seeded.files {
                    let _ = std::fs::remove_file(&slot_paths[*i].0);
                }
                for d in seeded.dirs.iter().rev() {
                    let _ = std::fs::remove_dir(d);
                }
                return Err(stopped_error(r));
            }
        }

        let slots: Vec<Slot> = slot_paths
            .iter()
            .zip(&plan.files)
            .map(|((at, dest), f)| Slot::new(at.clone(), dest.clone(), f.padding))
            .collect();
        for i in &seeded.files {
            // Ours: removed again if the job is cancelled.
            slots[*i].created.store(true, Relaxed);
        }
        let stop = Arc::new(Control::new());
        let files = Arc::new(Files {
            slots,
            limits: spec.limits.clone(),
            stop: stop.clone(),
            dirs: Mutex::new(seeded.dirs),
            error: Mutex::new(None),
        });

        let ctx = Ctx {
            rt: &rt,
            session: &session,
            spec: &spec,
            plan: &plan,
            files: &files,
            stop: &stop,
            scratch: &scratch,
            progress,
            control,
            events,
        };
        let r = ctx.run(torrent_bytes, trackers, seen_peers, t0);

        // Mirror a stop that came in late, then shut the engine down so no
        // handle stays open while cleaning up.
        match control.stopped() {
            Some(StopReason::Cancel) => stop.cancel(),
            Some(StopReason::Interrupt) => stop.interrupt(),
            None if r.is_err() => stop.interrupt(),
            None => {}
        }
        rt.block_on(session.stop());
        drop(session);
        for s in &files.slots {
            s.close();
        }
        rt.shutdown_timeout(Duration::from_secs(2));

        let rollback = match &r {
            Ok(_) => false,
            Err(e) => {
                control.stopped() == Some(StopReason::Cancel)
                    || matches!(
                        e.kind,
                        ErrorKind::Integrity | ErrorKind::Usage | ErrorKind::Cancelled
                    )
            }
        };
        if r.is_ok() {
            let _ = std::fs::remove_dir_all(&scratch);
            let _ = std::fs::remove_dir(&state_dir);
        } else if rollback {
            for s in &files.slots {
                if s.created.load(Relaxed) {
                    let _ = std::fs::remove_file(s.path());
                }
            }
            let _ = std::fs::remove_dir_all(&scratch);
            for d in files.dirs.lock().unwrap().iter().rev() {
                let _ = std::fs::remove_dir(d);
            }
            let _ = std::fs::remove_dir(&state_dir);
        }
        r
    }
}

/// The `url-list` of a .torrent file (BEP 19): a string or a list of
/// strings in the top-level dictionary. Only http(s) URLs.
fn url_list(torrent: &[u8]) -> Vec<String> {
    // A minimal bencode walk: skip values, read the one key we want.
    fn skip(b: &[u8], i: usize, depth: usize) -> Option<usize> {
        if depth > 64 {
            return None;
        }
        match *b.get(i)? {
            b'i' => Some(i + b[i..].iter().position(|&c| c == b'e')? + 1),
            b'l' | b'd' => {
                let mut j = i + 1;
                while *b.get(j)? != b'e' {
                    j = skip(b, j, depth + 1)?;
                }
                Some(j + 1)
            }
            b'0'..=b'9' => {
                let colon = i + b[i..].iter().position(|&c| c == b':')?;
                let n: usize = std::str::from_utf8(&b[i..colon]).ok()?.parse().ok()?;
                let end = colon + 1 + n;
                (end <= b.len()).then_some(end)
            }
            _ => None,
        }
    }
    fn string(b: &[u8], i: usize) -> Option<(&[u8], usize)> {
        let colon = i + b.get(i..)?.iter().position(|&c| c == b':')?;
        let n: usize = std::str::from_utf8(&b[i..colon]).ok()?.parse().ok()?;
        let s = b.get(colon + 1..colon + 1 + n)?;
        Some((s, colon + 1 + n))
    }
    let mut out = Vec::new();
    if torrent.first() != Some(&b'd') {
        return out;
    }
    let mut i = 1;
    while torrent.get(i).is_some_and(|&c| c != b'e') {
        let Some((key, v)) = string(torrent, i) else { break };
        if key == b"url-list" {
            match torrent.get(v) {
                Some(b'l') => {
                    let mut j = v + 1;
                    while torrent.get(j).is_some_and(|&c| c != b'e') {
                        let Some((s, next)) = string(torrent, j) else { break };
                        out.push(String::from_utf8_lossy(s).into_owned());
                        j = next;
                    }
                }
                Some(b'0'..=b'9') => {
                    if let Some((s, _)) = string(torrent, v) {
                        out.push(String::from_utf8_lossy(s).into_owned());
                    }
                }
                _ => {}
            }
            break;
        }
        let Some(next) = skip(torrent, v, 0) else { break };
        i = next;
    }
    out.retain(|u| {
        let l = u.to_ascii_lowercase();
        l.starts_with("http://") || l.starts_with("https://")
    });
    out
}

/// Web seeds in a magnet link (`ws=` parameters).
fn magnet_web_seeds(source: &str) -> Vec<String> {
    let Some(q) = source.strip_prefix("magnet:?") else {
        return Vec::new();
    };
    q.split('&')
        .filter_map(|kv| kv.strip_prefix("ws="))
        .map(percent_decode)
        .filter(|u| {
            let l = u.to_ascii_lowercase();
            l.starts_with("http://") || l.starts_with("https://")
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
        } else {
            out.push(if b[i] == b'+' { b' ' } else { b[i] });
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-encode one path segment for a URL.
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &c in s.as_bytes() {
        if c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'~') {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

/// The URL of one file on a web seed (BEP 19): a URL ending in `/` names a
/// folder holding the torrent (by its name); for a single-file torrent a
/// URL without it names the file itself.
fn web_seed_url(base: &str, name: &str, path: &str, multi: bool) -> String {
    if !multi && !base.ends_with('/') {
        return base.to_string();
    }
    let mut u = base.to_string();
    if !u.ends_with('/') {
        u.push('/');
    }
    u.push_str(&encode_segment(name));
    if multi {
        for seg in path.split('/') {
            u.push('/');
            u.push_str(&encode_segment(seg));
        }
    }
    u
}

#[derive(Default)]
struct WebSeeded {
    /// Files now complete from a web seed (indexes).
    files: Vec<usize>,
    /// Folders created for them.
    dirs: Vec<PathBuf>,
}

/// Fetch the selected files from the web seeds into the paths the torrent
/// engine will check. A seed that fails (or sends the wrong size) is
/// dropped; files it didn't deliver are left to the peers.
#[allow(clippy::too_many_arguments)]
fn web_seed(
    spec: &TorrentSpec,
    plan: &TorrentPlan,
    raw: &[(String, u64, bool)],
    raw_name: &str,
    multi: bool,
    urls: &[String],
    slot_paths: &[(PathBuf, Option<PathBuf>)],
    progress: &Progress,
    control: &Control,
    events: &(dyn Fn(Event) + Sync),
) -> WebSeeded {
    let mut out = WebSeeded::default();
    let mut todo: Vec<usize> = plan
        .files
        .iter()
        .enumerate()
        .filter(|(i, f)| f.selected && !f.padding && f.len > 0 && !slot_paths[*i].0.exists())
        .map(|(i, _)| i)
        .collect();
    if todo.is_empty() {
        return out;
    }
    let total: u64 = todo.iter().map(|&i| plan.files[i].len).sum();
    progress.total.store(total, Relaxed);
    progress.written.store(0, Relaxed);
    progress.set_stage(Stage::Downloading);
    let mut done_bytes = 0u64;
    for base in urls {
        if todo.is_empty() || control.stopped().is_some() {
            break;
        }
        let host = host_of(base).unwrap_or_else(|| base.clone());
        (events)(Event::Info(format!(
            "web seed {host}: fetching {} file{} ({}) over HTTP; peers fill in anything missing or wrong",
            todo.len(),
            if todo.len() == 1 { "" } else { "s" },
            crate::download::human(todo.iter().map(|&i| plan.files[i].len).sum())
        )));
        let mut left = Vec::new();
        let mut failed = None;
        for &i in &todo {
            if failed.is_some() || control.stopped().is_some() {
                left.push(i);
                continue;
            }
            let f = &plan.files[i];
            let target = &slot_paths[i].0;
            let (Some(dir), Some(fname)) = (target.parent(), target.file_name()) else {
                left.push(i);
                continue;
            };
            // Folders this creates (removed again on cancel).
            let mut missing = Vec::new();
            let mut a = Some(dir);
            while let Some(d) = a {
                if d.exists() {
                    break;
                }
                missing.push(d.to_path_buf());
                a = d.parent();
            }
            let url = web_seed_url(base, raw_name, &raw[i].0, multi);
            let mut ds = DownloadSpec::new(url.clone(), dir);
            ds.file_name = Some(fname.to_string_lossy().into_owned());
            ds.overwrite = Overwrite::Replace;
            ds.limits = spec.limits.clone();
            let sub = Progress::default();
            let fwd = |e: Event| {
                if matches!(e, Event::Retry { .. }) {
                    (events)(e)
                }
            };
            let finished = std::sync::atomic::AtomicBool::new(false);
            let r = std::thread::scope(|s| {
                s.spawn(|| {
                    while !finished.load(Relaxed) {
                        std::thread::sleep(Duration::from_millis(100));
                        progress.written.store(done_bytes + sub.written.load(Relaxed), Relaxed);
                        progress.received.store(done_bytes + sub.received.load(Relaxed), Relaxed);
                    }
                });
                let r = crate::download::download(&ds, &sub, control, &fwd);
                finished.store(true, Relaxed);
                r
            });
            out.dirs.extend(missing.into_iter().rev());
            let size = std::fs::metadata(target).map(|m| m.len()).ok();
            match r {
                Ok(_) if size == Some(f.len) => {
                    done_bytes += f.len;
                    out.files.push(i);
                }
                other => {
                    let why = match other {
                        Ok(_) => format!("it sent {} instead of {}", size.map(crate::download::human).unwrap_or("?".into()), crate::download::human(f.len)),
                        Err(e) => e.to_string(),
                    };
                    let _ = std::fs::remove_file(target);
                    let _ = std::fs::remove_file(crate::download::part_path(dir, &fname.to_string_lossy()));
                    let _ = std::fs::remove_file(crate::download::state_path(dir, &url));
                    if control.stopped().is_none() {
                        (events)(Event::Info(format!(
                            "web seed {host} didn't work for {} ({why}); using peers for the rest",
                            f.path
                        )));
                    }
                    failed = Some(());
                    left.push(i);
                }
            }
            progress.written.store(done_bytes, Relaxed);
        }
        todo = left;
    }
    // The download state folder in a destination may now be empty.
    for (at, _) in slot_paths {
        if let Some(d) = at.parent() {
            let _ = std::fs::remove_dir(d.join(STATE_DIR));
        }
    }
    out
}

fn join<T>(h: std::thread::ScopedJoinHandle<'_, Result<T>>) -> Result<T> {
    h.join()
        .unwrap_or_else(|_| Err(Error::new(ErrorKind::Disk, "the extractor crashed")))
}

struct Ctx<'a> {
    rt: &'a tokio::runtime::Runtime,
    session: &'a Arc<Session>,
    spec: &'a TorrentSpec,
    plan: &'a TorrentPlan,
    files: &'a Arc<Files>,
    stop: &'a Arc<Control>,
    scratch: &'a Path,
    progress: &'a Progress,
    control: &'a Control,
    events: &'a (dyn Fn(Event) + Sync),
}

#[derive(Default)]
struct Rates {
    down: Option<u64>,
    up: Option<u64>,
    /// Paused by an automatic rule (the torrent itself is paused).
    paused: bool,
}

impl Ctx<'_> {
    fn apply_rates(&self, last: &mut Rates) {
        let d = self.spec.limits.download.rate();
        let u = self.spec.limits.upload.rate();
        if last.down != Some(d) {
            self.session.ratelimits.set_download_bps(bps(d));
            last.down = Some(d);
        }
        if last.up != Some(u) {
            self.session.ratelimits.set_upload_bps(bps(u));
            last.up = Some(u);
        }
    }

    /// Pause or resume the torrent when an automatic rule says so.
    fn apply_pause(&self, handle: &std::sync::Arc<ManagedTorrent>, last: &mut Rates) -> Result<()> {
        let want = self.spec.limits.is_paused();
        if want == last.paused {
            return Ok(());
        }
        last.paused = want;
        if want {
            wait(self.rt, async { self.session.pause(handle).await }, self.control, None, "Couldn't pause the torrent")
        } else {
            wait(self.rt, self.session.unpause(handle), self.control, None, "Couldn't resume the torrent")
        }
    }

    /// Mirror the user's stop request to the job's own control.
    fn check_stop(&self) -> Result<()> {
        if let Some(r) = self.control.stopped() {
            match r {
                StopReason::Cancel => self.stop.cancel(),
                StopReason::Interrupt => self.stop.interrupt(),
            }
            return Err(stopped_error(r));
        }
        if let Some(e) = self.files.error.lock().unwrap().take() {
            return Err(Error::disk("Writing the torrent's files failed", e));
        }
        Ok(())
    }

    fn xopts(&self) -> ExtractOptions {
        ExtractOptions {
            overwrite: self.spec.overwrite,
            check: crate::extract::Check::Off,
            writers: self.spec.extract_writers,
            log_path: Some(self.scratch.join("extract.log")),
            tag: Some(self.plan.info_hash.clone()),
            rules: self.spec.rules.clone(),
            select: self.spec.select.clone(),
            link: self.spec.link,
            limits: self.spec.limits.clone(),
        }
    }

    fn run(
        &self,
        torrent_bytes: Vec<u8>,
        trackers: Vec<String>,
        seen_peers: Vec<SocketAddr>,
        t0: Instant,
    ) -> Result<TorrentOutcome> {
        let (spec, plan, progress) = (self.spec, self.plan, self.progress);
        let mut peers = spec.peers.clone();
        for p in seen_peers {
            if !peers.contains(&p) {
                peers.push(p);
            }
        }
        let only: Vec<usize> = (0..plan.files.len())
            .filter(|&i| plan.files[i].selected)
            .collect();
        let opts = AddTorrentOptions {
            only_files: Some(only),
            overwrite: true,
            output_folder: Some(self.scratch.to_string_lossy().into_owned()),
            storage_factory: Some(librqbit::storage::StorageFactoryExt::boxed(RoutedFactory(
                self.files.clone(),
            ))),
            initial_peers: (!peers.is_empty()).then_some(peers),
            trackers: (!trackers.is_empty()).then_some(trackers),
            disable_trackers: !spec.trackers,
            peer_limit: peer_limit(&spec.limits),
            // Checking: start paused, so the report reflects what was on disk
            // before anything is downloaded (repair unpauses right after).
            // Also start paused while an automatic rule pauses the job.
            paused: spec.check != crate::extract::Check::Off || spec.limits.is_paused(),
            ..Default::default()
        };
        if spec.check != crate::extract::Check::Off && plan.archive.is_some() {
            return Err(Error::new(
                ErrorKind::Usage,
                "Checking an install from a single-archive torrent isn't supported yet: keep the archive (--keep-archive) and verify against it",
            ));
        }
        // Which files exist before the job (missing vs changed in a report).
        let existed: Vec<bool> = plan
            .files
            .iter()
            .map(|f| f.dest.as_ref().is_some_and(|d| d.exists()))
            .collect();
        progress.total.store(plan.selected_bytes, Relaxed);
        progress.set_stage(Stage::Connecting);
        let resp = wait(
            self.rt,
            self.session
                .add_torrent(AddTorrent::from_bytes(torrent_bytes), Some(opts)),
            self.control,
            None,
            "Couldn't start the torrent",
        )?;
        let handle = resp.into_handle().ok_or_else(|| {
            Error::new(
                ErrorKind::Network,
                "The torrent engine didn't start the torrent",
            )
        })?;

        let archive_id = plan
            .archive
            .and_then(|_| plan.files.iter().position(|f| f.selected));
        let streaming = matches!(plan.archive, Some(ArchiveKind::Zip | ArchiveKind::Stream));
        // Per-file rows for UIs: the torrent's files (an archive torrent's
        // rows come from the extractor instead).
        let rows: Vec<Option<u32>> = match (&progress.items, plan.archive) {
            (Some(items), None) => plan
                .files
                .iter()
                .map(|f| {
                    (!f.padding).then(|| {
                        let i = items.find_or_push(&f.path, f.len);
                        if !f.selected {
                            items.set_stage(i, crate::items::ItemStage::Skipped);
                        }
                        i
                    })
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut rates = Rates {
            paused: spec.check == crate::extract::Check::Off && spec.limits.is_paused(),
            ..Default::default()
        };
        let mut live_seen = false;
        // Verify / repair: what the start-up check found, per file.
        let mut check_report: Option<crate::extract::out::SinkStats> = None;
        let mut peak_peers = 0u32;
        let mut resumed_from = 0u64;
        let mut downloaded = 0u64;

        let extracted = std::thread::scope(|sc| -> Result<Option<ExtractReport>> {
            let mut ex = match (streaming, archive_id) {
                (true, Some(id)) => {
                    let h = handle.clone();
                    let rt = self.rt.handle().clone();
                    Some(sc.spawn(move || self.extract_streaming(rt, h, id)))
                }
                _ => None,
            };
            let mut report = None;
            let res = loop {
                if let Err(e) = self.check_stop() {
                    break Err(e);
                }
                if ex.as_ref().is_some_and(|h| h.is_finished()) {
                    match join(ex.take().unwrap()) {
                        Ok(r) => report = Some(r),
                        Err(e) => break Err(e),
                    }
                }
                self.apply_rates(&mut rates);
                // While checking, the torrent stays paused until the report.
                let running = spec.check == crate::extract::Check::Off
                    || (spec.check == crate::extract::Check::Repair && check_report.is_some());
                if running && let Err(e) = self.apply_pause(&handle, &mut rates) {
                    break Err(e);
                }
                let st = handle.stats();
                if let Some(e) = &st.error {
                    break Err(Error::new(
                        ErrorKind::Network,
                        format!("The torrent stopped: {e}"),
                    ));
                }
                progress.written.store(st.progress_bytes, Relaxed);
                if let Some(items) = &progress.items {
                    for (fi, row) in rows.iter().enumerate() {
                        let (Some(row), Some(&done)) = (row, st.file_progress.get(fi)) else {
                            continue;
                        };
                        let f = &plan.files[fi];
                        if !f.selected {
                            continue;
                        }
                        items.set_done(*row, done);
                        if done >= f.len {
                            items.set_stage(*row, crate::items::ItemStage::Done);
                        } else if done > 0 {
                            items.set_stage(*row, crate::items::ItemStage::Download);
                        }
                    }
                }
                progress.uploaded.store(st.uploaded_bytes, Relaxed);
                match st.state {
                    TorrentStatsState::Initializing { .. } => {
                        if !streaming {
                            progress.set_stage(Stage::Verifying);
                        }
                    }
                    TorrentStatsState::Live => {
                        if !live_seen {
                            live_seen = true;
                            resumed_from = st.progress_bytes;
                            progress.resumed_from.store(resumed_from, Relaxed);
                            if resumed_from > 0 {
                                (self.events)(Event::Resumed { from: resumed_from });
                            }
                        }
                        if !streaming {
                            progress.set_stage(Stage::Downloading);
                        }
                    }
                    TorrentStatsState::Paused | TorrentStatsState::Error => {}
                }
                if spec.check != crate::extract::Check::Off
                    && check_report.is_none()
                    && matches!(
                        st.state,
                        TorrentStatsState::Live | TorrentStatsState::Paused
                    )
                {
                    let mut r = crate::extract::out::SinkStats::default();
                    for (i, f) in plan.files.iter().enumerate() {
                        if !f.selected {
                            continue;
                        }
                        let have = st.file_progress.get(i).copied().unwrap_or(0);
                        if have >= f.len {
                            r.checked_ok += 1;
                            if let Some(d) = &f.dest {
                                r.entries.push((d.clone(), f.len));
                            }
                        } else if existed[i] {
                            r.changed.push(f.path.clone());
                        } else {
                            r.missing.push(f.path.clone());
                        }
                    }
                    if spec.check == crate::extract::Check::Repair {
                        r.repaired = (r.changed.len() + r.missing.len()) as u64;
                    }
                    check_report = Some(r);
                    if spec.check == crate::extract::Check::Verify {
                        break Ok(());
                    }
                    if let Err(e) = wait(
                        self.rt,
                        self.session.unpause(&handle),
                        self.control,
                        None,
                        "Couldn't start the repair",
                    ) {
                        break Err(e);
                    }
                }
                if let Some(l) = &st.live {
                    downloaded = l.snapshot.fetched_bytes;
                    progress.received.store(downloaded, Relaxed);
                    let p = l.snapshot.peer_stats.live;
                    progress.connections.store(p, Relaxed);
                    peak_peers = peak_peers.max(p);
                }
                if st.finished && ex.is_none() {
                    break Ok(());
                }
                std::thread::sleep(POLL);
            };
            if let Some(h) = ex {
                // Unblock the extractor: it waits for data that won't come.
                if self.stop.stopped().is_none() {
                    self.stop.interrupt();
                }
                let _ = join(h);
            }
            res.map(|_| report)
        })?;

        if spec.check == crate::extract::Check::Verify {
            return Ok(TorrentOutcome {
                name: plan.name.clone(),
                info_hash: plan.info_hash.clone(),
                bytes: plan.selected_bytes,
                downloaded: 0,
                uploaded: 0,
                resumed_from,
                elapsed: t0.elapsed(),
                files: 0,
                peak_peers: 0,
                seeded: None,
                extracted: Some(ExtractReport {
                    format: "torrent".into(),
                    stats: check_report.unwrap_or_default(),
                    warnings: Vec::new(),
                }),
                warnings: Vec::new(),
                installed: Vec::new(),
                created_dirs: Vec::new(),
            });
        }
        let extracted = match (plan.archive, archive_id, extracted) {
            (Some(ArchiveKind::SevenZ), Some(id), _) => {
                let path = self.files.slots[id].path();
                Some(extract::extract_file(
                    &path,
                    &spec.dest_dir,
                    &self.xopts(),
                    progress,
                    self.stop,
                )?)
            }
            (_, _, x) => x,
        };

        // Commit: move every finished file into place.
        progress.set_stage(Stage::Finalizing);
        let mut installed = 0usize;
        for s in &self.files.slots {
            let Some(dest) = &s.dest else { continue };
            let at = s.path();
            if &at != dest {
                std::fs::rename(&at, dest).map_err(|e| {
                    Error::disk(format!("Couldn't move {} into place", dest.display()), e)
                })?;
                *s.at.lock().unwrap() = dest.clone();
            }
            installed += 1;
        }
        let mut warnings = Vec::new();
        if plan.archive.is_none() {
            for (link, target) in plan.router.links() {
                if link.exists() {
                    continue;
                }
                if let Err(e) = rivet_platform::fs::create_junction(&link, &target) {
                    warnings.push(format!(
                        "couldn't link {} to {}: {e}",
                        link.display(),
                        target.display()
                    ));
                }
            }
        }

        let mut seeded = None;
        if let Some(seed) = &spec.seed {
            progress.set_stage(Stage::Seeding);
            let s0 = Instant::now();
            let target = seed.ratio.map(|r| (r * plan.selected_bytes as f64) as u64);
            loop {
                if self.control.stopped().is_some() {
                    break;
                }
                if seed.time.is_some_and(|t| s0.elapsed() >= t) {
                    break;
                }
                self.apply_rates(&mut rates);
                if self.apply_pause(&handle, &mut rates).is_err() {
                    break;
                }
                let st = handle.stats();
                progress.uploaded.store(st.uploaded_bytes, Relaxed);
                if let Some(l) = &st.live {
                    progress
                        .connections
                        .store(l.snapshot.peer_stats.live, Relaxed);
                }
                if target.is_some_and(|t| st.uploaded_bytes >= t) {
                    break;
                }
                std::thread::sleep(POLL);
            }
            seeded = Some(s0.elapsed());
        }

        let st = handle.stats();
        progress.set_stage(Stage::Done);
        Ok(TorrentOutcome {
            name: plan.name.clone(),
            info_hash: plan.info_hash.clone(),
            bytes: plan.selected_bytes,
            downloaded,
            uploaded: st.uploaded_bytes,
            resumed_from,
            elapsed: t0.elapsed(),
            files: installed,
            peak_peers,
            seeded,
            extracted: extracted.or_else(|| {
                check_report.map(|stats| ExtractReport {
                    format: "torrent".into(),
                    stats,
                    warnings: Vec::new(),
                })
            }),
            warnings,
            installed: plan
                .files
                .iter()
                .filter_map(|f| f.dest.clone().map(|d| (d, f.len)))
                .collect(),
            created_dirs: self.files.dirs.lock().unwrap().clone(),
        })
    }

    /// Extract the archive while it downloads (runs on its own thread).
    fn extract_streaming(
        &self,
        rt: tokio::runtime::Handle,
        torrent: Arc<ManagedTorrent>,
        id: usize,
    ) -> Result<ExtractReport> {
        let f = &self.plan.files[id];
        let stop: &Control = self.stop;
        let io = |e: std::io::Error| match stop.stopped() {
            Some(r) => stopped_error(r),
            None => Error::io(ErrorKind::Network, "Reading the torrent failed", e),
        };
        let mut r = bridge::StreamReader::open(rt, torrent, id, f.len, stop).map_err(io)?;
        let cd = match self.plan.archive {
            Some(ArchiveKind::Zip) => {
                let total = r.len();
                let cd =
                    extract::read_central_directory(total, &mut |off, len| r.read_at(off, len))
                        .map_err(|m| match stop.stopped() {
                            Some(s) => stopped_error(s),
                            None => Error::new(
                                ErrorKind::Integrity,
                                format!("The archive is damaged: {m}"),
                            ),
                        })?;
                std::io::Seek::seek(&mut r, std::io::SeekFrom::Start(0)).map_err(io)?;
                Some(cd)
            }
            _ => None,
        };
        let mut src = bridge::StreamSource {
            inner: BufReader::with_capacity(1 << 20, r),
            progress: self.progress,
            pos: 0,
        };
        extract::extract_from(
            &mut src,
            &f.path,
            cd.as_deref(),
            &self.spec.dest_dir,
            &self.xopts(),
            self.progress,
            stop,
            &|| Ok(()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_kinds() {
        assert_eq!(archive_kind("Game.ZIP"), Some(ArchiveKind::Zip));
        assert_eq!(archive_kind("a.tar.zst"), Some(ArchiveKind::Stream));
        assert_eq!(archive_kind("a.7z"), Some(ArchiveKind::SevenZ));
        assert_eq!(archive_kind("movie.mkv"), None);
    }

    #[test]
    fn tracker_hosts() {
        assert_eq!(
            host_of("udp://tracker.example.org:1337/announce").as_deref(),
            Some("tracker.example.org:1337")
        );
        assert_eq!(
            host_of("https://u:p@t.example/a").as_deref(),
            Some("t.example")
        );
        assert_eq!(host_of("nonsense"), None);
    }

    #[test]
    fn web_seeds_are_read_and_mapped() {
        // url-list as a list (after other keys, skipping nested values).
        let t = b"d8:announce3:abc4:infod4:name1:x6:lengthi5ee8:url-listl20:http://a.example/ws/9:ftp://x/ye4:zzzzi1ee";
        assert_eq!(url_list(t), vec!["http://a.example/ws/".to_string()]);
        // ...or a single string.
        assert_eq!(url_list(b"d4:infod1:ai1ee8:url-list18:https://b.example/e"), vec!["https://b.example/"]);
        assert!(url_list(b"d4:infod1:ai1eee").is_empty());
        assert!(url_list(b"garbage").is_empty());
        assert!(url_list(b"d8:url-listl999:xee").is_empty());
        // Magnet ws= parameters, percent-decoded.
        assert_eq!(
            magnet_web_seeds("magnet:?xt=urn:btih:00&ws=https%3A%2F%2Fm.example%2Fa%20b%2F&dn=x"),
            vec!["https://m.example/a b/"]
        );
        // BEP 19 mapping.
        assert_eq!(web_seed_url("http://h/f.iso", "f.iso", "f.iso", false), "http://h/f.iso");
        assert_eq!(web_seed_url("http://h/pub/", "f.iso", "f.iso", false), "http://h/pub/f.iso");
        assert_eq!(
            web_seed_url("http://h/pub", "My Game", "data/level 1.pak", true),
            "http://h/pub/My%20Game/data/level%201.pak"
        );
    }
}
