//! Output side of extraction: a small pool of writer threads that create,
//! fill and close files in parallel. Windows Defender scans on close, so
//! many-small-file archives are dominated by `CloseHandle`, and parallel
//! closes matter more than raw write speed.
//!
//! The sink also owns the policies: overwrite (fail/skip/replace), case-only
//! collisions, resume (skip files a previous run finished), and rollback.
//! Replacements are written to `<name>.rivet-new` and renamed over the
//! original only when the whole job succeeds, so a failed or cancelled job
//! leaves existing files untouched.
//!
//! Storage-aware writing: big files (256 MiB and up) on SSDs are written
//! unbuffered (`FILE_FLAG_NO_BUFFERING`), so a large install doesn't push
//! other programs' data out of the OS file cache. Every chunk but a file's
//! last is a full, aligned buffer; the last is zero-padded to the sector
//! size and the file trimmed to its real length at close. On a spinning
//! disk, fewer writers run, so writes stay mostly sequential.

use crate::control::Control;
use crate::download::{Overwrite, STATE_DIR};
use crate::error::{Error, ErrorKind, Result};
use crate::items::{ItemStage, Items};
use crate::pool::{AlignedBuf, BufferPool};
use crate::progress::Progress;
use crate::route::{Place, Router};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::SystemTime;

const CHUNK: usize = 256 * 1024;
const PREALLOC_MIN: u64 = 1 << 20;
/// Files this big (and up) are written unbuffered on SSDs.
pub const UNBUFFERED_MIN: u64 = 256 << 20;
/// Writers on a spinning disk (closes still overlap antivirus scans).
const HDD_WRITERS: usize = 2;
pub const NEW_SUFFIX: &str = ".rivet-new";

enum WMsg {
    Open {
        id: u64,
        path: PathBuf,
        prealloc: Option<u64>,
    },
    Data {
        id: u64,
        buf: AlignedBuf,
        len: usize,
    },
    Close {
        id: u64,
        mtime: Option<SystemTime>,
        log_line: String,
        item: Option<u32>,
    },
}

struct Shared {
    err: Mutex<Option<(PathBuf, io::Error)>>,
    log: Mutex<Option<File>>,
    /// Set on rollback/suspend so writers stop pacing for a disk cap.
    stop: Control,
    /// Per-file table for UIs (stage Done once the file is closed).
    items: Option<Arc<Items>>,
    /// Files at least this big are written unbuffered on SSDs.
    unbuffered_min: u64,
    unbuffered: std::sync::atomic::AtomicU64,
}

/// Comparing an existing file with the archive (verify / repair).
struct Compare {
    file: File,
    path: PathBuf,
    len: u64,
    /// A difference was found.
    bad: bool,
    /// Repair: the file opened for writing once the first difference shows
    /// up (the bytes before it are identical, so the rest is written in place).
    write: Option<File>,
}

struct Cur {
    id: u64,
    item: Option<u32>,
    compare: Option<Compare>,
    w: usize,
    buf: Option<AlignedBuf>,
    fill: usize,
    written: u64,
    key: String,
    rel: PathBuf,
    mtime: Option<SystemTime>,
    discard: bool,
}

#[derive(Debug, Default, Clone)]
pub struct SinkStats {
    /// Verify / repair: files on disk identical to the archive.
    pub checked_ok: u64,
    /// Verify / repair: files that were missing (archive paths).
    pub missing: Vec<String>,
    /// Verify / repair: files that differ from the archive.
    pub changed: Vec<String>,
    /// Repair: files rewritten.
    pub repaired: u64,
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    /// Files left alone (overwrite policy `skip`).
    pub skipped_existing: u64,
    /// Files a previous run of this job already finished.
    pub skipped_resumed: u64,
    /// Files not selected (`--include` / `--exclude`).
    pub skipped_selection: u64,
    /// Every file now in place: (full destination path, size).
    pub entries: Vec<(PathBuf, u64)>,
    /// Directory junctions created (link, target).
    pub links: Vec<(PathBuf, PathBuf)>,
    /// Folders this job created (for an uninstall record).
    pub created_dirs: Vec<PathBuf>,
    /// Non-fatal problems (e.g. a junction that couldn't be created).
    pub warnings: Vec<String>,
    /// Big files written around the OS file cache.
    pub unbuffered: u64,
}

fn read_exact_at(f: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(f, buf, off)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(f, buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}

fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(f, buf, off)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(f, buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

fn slash(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

pub struct OutputSink<'a> {
    root: PathBuf,
    router: Router,
    overwrite: Overwrite,
    check: super::Check,
    control: &'a Control,
    progress: &'a Progress,
    pool: BufferPool,
    txs: Vec<Sender<WMsg>>,
    handles: Vec<JoinHandle<()>>,
    shared: Arc<Shared>,
    next_id: u64,
    cur: Option<Cur>,
    /// Files this job created (to delete on rollback).
    created: Vec<PathBuf>,
    created_set: HashSet<PathBuf>,
    created_dirs: Vec<PathBuf>,
    known_dirs: HashSet<PathBuf>,
    replace: Vec<(PathBuf, PathBuf)>,
    keys: HashMap<String, PathBuf>,
    /// From the resume log: key -> size of files finished by an earlier run.
    prev_done: HashMap<String, (PathBuf, u64)>,
    log_path: Option<PathBuf>,
    /// The resume log belongs to this archive version: finished files may be skipped.
    trust_log: bool,
    /// The destination folder itself was created by this job.
    created_root: bool,
    pub stats: SinkStats,
}

impl<'a> OutputSink<'a> {
    /// `log_path`: append-only record of finished files, for resume. If it
    /// exists, files listed there (and still present with the right size)
    /// are skipped instead of rewritten.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        router: Router,
        overwrite: Overwrite,
        writers: usize,
        log_path: Option<PathBuf>,
        tag: Option<String>,
        limits: std::sync::Arc<crate::limits::Limits>,
        control: &'a Control,
        progress: &'a Progress,
    ) -> Result<Self> {
        let root = router.dest.clone();
        let root = root.as_path();
        let mut writers = writers.clamp(1, 16);
        if rivet_platform::storage::volume_info(root).seek_penalty == Some(true) {
            writers = writers.min(HDD_WRITERS);
        }
        let created_root = !root.exists();
        fs::create_dir_all(root).map_err(|e| {
            Error::disk(format!("Couldn't create destination {}", root.display()), e)
        })?;
        let header = format!("#{}\n", tag.as_deref().unwrap_or(""));
        let mut prev_done = HashMap::new();
        let mut trust_log = false;
        if let Some(lp) = &log_path
            && let Ok(text) = fs::read_to_string(lp)
        {
            trust_log = text.starts_with(&header);
            for line in text.lines().filter(|l| !l.starts_with('#')) {
                if let Some(rel) = line.strip_prefix('!') {
                    // Created by this job for an older archive version: ours, never skipped.
                    let rel = PathBuf::from(rel);
                    let key = rel.to_string_lossy().replace('\\', "/").to_lowercase();
                    prev_done.insert(key, (rel, u64::MAX));
                    continue;
                }
                if let Some((size, rel)) = line.split_once('\t')
                    && let Ok(size) = size.parse::<u64>()
                {
                    let rel = PathBuf::from(rel);
                    let key = rel.to_string_lossy().replace('\\', "/").to_lowercase();
                    prev_done.insert(key, (rel, size));
                }
            }
        }
        let log = match &log_path {
            Some(lp) => {
                if let Some(d) = lp.parent() {
                    let _ = fs::create_dir_all(d);
                }
                // Append to a log for this archive version; otherwise start a
                // new one (an append-only handle can't truncate on Windows).
                let mut oo = OpenOptions::new();
                oo.create(true);
                if trust_log {
                    oo.append(true);
                } else {
                    oo.write(true).truncate(true);
                }
                let mut f = oo
                    .open(lp)
                    .map_err(|e| Error::disk("Couldn't open the extraction log", e))?;
                if !trust_log {
                    // Files from another archive version still count as ours
                    // (so they may be rewritten), but are never skipped.
                    let mut text = header.clone();
                    for (rel, _) in prev_done.values() {
                        text.push_str(&format!("!{}\n", rel.to_string_lossy().replace('\\', "/")));
                    }
                    f.write_all(text.as_bytes())
                        .map_err(|e| Error::disk("Couldn't write the extraction log", e))?;
                }
                Some(f)
            }
            None => None,
        };
        let shared = Arc::new(Shared {
            err: Mutex::new(None),
            log: Mutex::new(log),
            stop: Control::new(),
            items: progress.items.clone(),
            // Tests lower the size to exercise this path with small files.
            unbuffered_min: std::env::var("RIVET_UNBUFFERED_MIN")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(UNBUFFERED_MIN),
            unbuffered: Default::default(),
        });
        let pool = BufferPool::new(CHUNK, writers * 4 + 4);
        let mut txs = Vec::new();
        let mut handles = Vec::new();
        for i in 0..writers {
            let (tx, rx) = bounded::<WMsg>(8);
            let pool = pool.clone();
            let shared = shared.clone();
            let limits = limits.clone();
            handles.push(
                std::thread::Builder::new()
                    .name(format!("rivet-out-{i}"))
                    .stack_size(256 * 1024)
                    .spawn(move || writer(rx, pool, shared, limits))
                    .expect("spawn output writer"),
            );
            txs.push(tx);
        }
        let mut known_dirs = HashSet::new();
        known_dirs.insert(root.to_path_buf());
        Ok(Self {
            root: root.to_path_buf(),
            router,
            overwrite,
            check: super::Check::Off,
            control,
            progress,
            pool,
            txs,
            handles,
            shared,
            next_id: 0,
            cur: None,
            created: Vec::new(),
            created_set: HashSet::new(),
            created_dirs: Vec::new(),
            known_dirs,
            replace: Vec::new(),
            keys: HashMap::new(),
            prev_done,
            log_path,
            trust_log,
            created_root,
            stats: SinkStats::default(),
        })
    }

    fn check_err(&self) -> Result<()> {
        if let Some((p, e)) = self.shared.err.lock().unwrap().take() {
            return Err(Error::disk(format!("Writing {} failed", p.display()), e));
        }
        if let Some(r) = self.control.stopped() {
            return Err(crate::download::stopped_error(r));
        }
        Ok(())
    }

    /// Create `dir` (relative) and any missing parents, remembering which
    /// ones we created so rollback can remove them.
    fn ensure_dir(&mut self, dir: &Path) -> Result<()> {
        if self.known_dirs.contains(dir) {
            return Ok(());
        }
        let mut missing = Vec::new();
        let mut p = dir.to_path_buf();
        while !self.known_dirs.contains(&p) && !p.exists() {
            missing.push(p.clone());
            match p.parent() {
                Some(q) => p = q.to_path_buf(),
                None => break,
            }
        }
        if p.is_file() {
            return Err(Error::new(
                ErrorKind::Exists,
                format!(
                    "{} is a file, but the archive needs a folder there",
                    p.display()
                ),
            ));
        }
        for d in missing.iter().rev() {
            match fs::create_dir(d) {
                Ok(()) => self.created_dirs.push(d.clone()),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(Error::disk(
                        format!("Couldn't create folder {}", d.display()),
                        e,
                    ));
                }
            }
            self.known_dirs.insert(d.clone());
        }
        self.known_dirs.insert(dir.to_path_buf());
        Ok(())
    }

    /// Is this archive path selected for installation?
    pub fn wants(&self, archive_path: &str) -> bool {
        self.router.select.wants(archive_path)
    }

    pub fn router(&self) -> &Router {
        &self.router
    }

    /// `key`: the archive path, case-folded. `full`: where it lands. Two
    /// entries that land on the same Windows path are an error.
    fn check_collision(&mut self, key: &str, rel: &Path, full: &Path) -> Result<()> {
        if key == STATE_DIR
            || key.starts_with(&format!("{STATE_DIR}/"))
            || full.starts_with(self.root.join(STATE_DIR))
        {
            return Err(Error::new(
                ErrorKind::Integrity,
                format!(
                    "Refusing to extract: \"{}\" would overwrite Rivet's own state folder",
                    rel.display()
                ),
            ));
        }
        let dkey = full.to_string_lossy().to_lowercase();
        match self.keys.get(&dkey) {
            Some(prev) if prev != rel => Err(Error::new(
                ErrorKind::Exists,
                format!(
                    "The archive entries \"{}\" and \"{}\" would both be written to {} (Windows names are case-insensitive)",
                    prev.display(),
                    rel.display(),
                    full.display()
                ),
            )),
            _ => {
                self.keys.insert(dkey, rel.to_path_buf());
                Ok(())
            }
        }
    }

    pub fn mkdir(&mut self, rel: &Path, key: &str) -> Result<()> {
        let Some(full) = self.router.place(&slash(rel)).full() else {
            return Ok(()); // not selected
        };
        self.check_collision(key, rel, &full)?;
        if full.is_file() {
            return Err(Error::new(
                ErrorKind::Exists,
                format!(
                    "{} is a file, but the archive needs a folder there",
                    full.display()
                ),
            ));
        }
        self.ensure_dir(&full)?;
        self.stats.dirs += 1;
        Ok(())
    }

    /// Start a file. Returns false if its data should be read and discarded
    /// (skip policy, or already finished by an earlier run).
    pub fn begin_file(
        &mut self,
        rel: &Path,
        key: &str,
        size: Option<u64>,
        mtime: Option<SystemTime>,
    ) -> Result<bool> {
        self.check_err()?;
        debug_assert!(self.cur.is_none(), "begin_file while a file is open");
        let full = match self.router.place(&slash(rel)) {
            Place::Skip => {
                self.stats.skipped_selection += 1;
                let item = self.item(rel, size, ItemStage::Skipped);
                self.cur = Some(Cur {
                    id: u64::MAX,
                    item,
                    compare: None,
                    w: 0,
                    buf: None,
                    fill: 0,
                    written: 0,
                    key: key.to_string(),
                    rel: rel.to_path_buf(),
                    mtime,
                    discard: true,
                });
                return Ok(false);
            }
            p => p.full().unwrap(),
        };
        self.check_collision(key, rel, &full)?;
        let mut force_replace = false;
        if self.check != super::Check::Off {
            let repair = self.check == super::Check::Repair;
            let name = slash(rel);
            match fs::metadata(&full) {
                Ok(m) if m.is_file() && size.is_none_or(|s| s == m.len()) => {
                    // Same size: compare byte for byte as the archive streams.
                    let file = File::open(&full)
                        .map_err(|e| Error::disk(format!("Couldn't read {}", full.display()), e))?;
                    let item = self.item(rel, size, ItemStage::Extract);
                    self.cur = Some(Cur {
                        id: u64::MAX,
                        item,
                        compare: Some(Compare {
                            file,
                            path: full,
                            len: m.len(),
                            bad: false,
                            write: None,
                        }),
                        w: 0,
                        buf: None,
                        fill: 0,
                        written: 0,
                        key: key.to_string(),
                        rel: rel.to_path_buf(),
                        mtime,
                        discard: true,
                    });
                    return Ok(true);
                }
                Ok(m) if m.is_file() => {
                    self.stats.changed.push(name);
                    force_replace = true;
                }
                Ok(_) => {
                    return Err(Error::new(
                        ErrorKind::Exists,
                        format!(
                            "{} is a folder, but the archive has a file there",
                            full.display()
                        ),
                    ));
                }
                Err(_) => self.stats.missing.push(name),
            }
            if !repair {
                // Verify only: note it and read past the data.
                let item = self.item(rel, size, ItemStage::Failed);
                self.cur = Some(Cur {
                    id: u64::MAX,
                    item,
                    compare: None,
                    w: 0,
                    buf: None,
                    fill: 0,
                    written: 0,
                    key: key.to_string(),
                    rel: rel.to_path_buf(),
                    mtime,
                    discard: true,
                });
                return Ok(false);
            }
            self.stats.repaired += 1;
        }
        if let Some(parent) = full.parent() {
            let parent = parent.to_path_buf();
            self.ensure_dir(&parent)?;
        }
        let mut discard = false;
        let resumed_before = self.stats.skipped_resumed;
        let mut target = full.clone();
        let ours_before = self.prev_done.get(key).map(|(_, s)| *s);
        let meta = fs::symlink_metadata(&full).ok();
        if let Some(m) = &meta {
            if m.is_dir() {
                return Err(Error::new(
                    ErrorKind::Exists,
                    format!(
                        "{} is a folder, but the archive has a file there",
                        full.display()
                    ),
                ));
            }
            if let Some(s) = ours_before
                && self.trust_log
                && Some(s) == size
                && m.len() == s
            {
                // Finished by an earlier run of this job.
                self.stats.skipped_resumed += 1;
                self.stats.entries.push((full.clone(), s));
                self.created.push(full.clone());
                self.created_set.insert(full.clone());
                discard = true;
            } else if self.created_set.contains(&full) || ours_before.is_some() {
                // Our own file (duplicate entry, or unfinished earlier): rewrite.
            } else {
                let policy = match self.overwrite {
                    _ if force_replace => Overwrite::Replace,
                    Overwrite::Newer if crate::download::source_newer(mtime, &full) => {
                        Overwrite::Replace
                    }
                    Overwrite::Newer => Overwrite::Skip,
                    p => p,
                };
                match policy {
                    Overwrite::Fail => {
                        return Err(Error::new(
                            ErrorKind::Exists,
                            format!(
                                "{} already exists. Use --overwrite replace or --overwrite skip",
                                full.display()
                            ),
                        ));
                    }
                    Overwrite::Skip => {
                        self.stats.skipped_existing += 1;
                        discard = true;
                    }
                    Overwrite::Replace | Overwrite::Newer => {
                        let mut t = full.clone().into_os_string();
                        t.push(NEW_SUFFIX);
                        target = PathBuf::from(t);
                        self.replace.push((target.clone(), full.clone()));
                    }
                }
            }
        }
        if !discard && target == full && !self.created_set.contains(&full) {
            self.created.push(full.clone());
            self.created_set.insert(full.clone());
        }
        let item = self.item(
            rel,
            size,
            match (discard, self.stats.skipped_resumed > resumed_before) {
                (false, _) => ItemStage::Extract,
                (true, true) => ItemStage::Done,
                (true, false) => ItemStage::Skipped,
            },
        );
        if let (Some(i), Some(items), true) = (item, &self.shared.items, discard) {
            items.set_done(i, size.unwrap_or(0));
        }
        let id = self.next_id;
        self.next_id += 1;
        let w = (id as usize) % self.txs.len();
        if !discard {
            // Record ownership before the first byte, so an interrupted run
            // knows this (possibly partial) file is ours to rewrite.
            if let Some(l) = self.shared.log.lock().unwrap().as_mut() {
                let _ = l.write_all(
                    format!("!{}\n", rel.to_string_lossy().replace('\\', "/")).as_bytes(),
                );
            }
            self.send(
                w,
                WMsg::Open {
                    id,
                    path: target,
                    prealloc: size.filter(|&s| s >= PREALLOC_MIN),
                },
            )?;
        }
        self.cur = Some(Cur {
            id,
            item,
            compare: None,
            w,
            buf: None,
            fill: 0,
            written: 0,
            key: full.to_string_lossy().into_owned(),
            rel: rel.to_path_buf(),
            mtime,
            discard,
        });
        Ok(!discard)
    }

    /// Verify or repair files that already exist instead of installing.
    pub fn set_check(&mut self, c: super::Check) {
        self.check = c;
    }

    /// The per-file row for `rel` (when a UI keeps the table).
    fn item(&self, rel: &Path, size: Option<u64>, stage: ItemStage) -> Option<u32> {
        let items = self.shared.items.as_ref()?;
        let i = items.find_or_push(&slash(rel), size.unwrap_or(0));
        items.set_stage(i, stage);
        Some(i)
    }

    /// List the archive's files up front (zip index, 7z header), unless the
    /// table already has rows.
    pub fn prefill<'e>(&self, files: impl IntoIterator<Item = (&'e str, u64)>) {
        if let Some(items) = &self.shared.items
            && items.is_empty()
        {
            items.prefill(files);
        }
    }

    fn send(&self, w: usize, m: WMsg) -> Result<()> {
        self.txs[w]
            .send(m)
            .map_err(|_| Error::new(ErrorKind::Disk, "Output writer stopped"))
    }

    /// Read up to `limit` bytes from `r` straight into the current file's
    /// buffer. Returns bytes read (0 = EOF). `crc` sees every byte.
    pub fn fill_from(
        &mut self,
        r: &mut dyn Read,
        limit: u64,
        crc: Option<&mut crc32fast::Hasher>,
    ) -> io::Result<usize> {
        let cur = self.cur.as_mut().expect("no open file");
        if cur.buf.is_none() {
            cur.buf = self.pool.get(self.control);
            cur.fill = 0;
            if cur.buf.is_none() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
            }
        }
        let buf = cur.buf.as_mut().unwrap();
        let room = ((buf.len() - cur.fill) as u64).min(limit) as usize;
        let n = loop {
            match r.read(&mut buf[cur.fill..cur.fill + room]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                x => break x?,
            }
        };
        if let Some(c) = crc {
            c.update(&buf[cur.fill..cur.fill + n]);
        }
        if let Some(cmp) = cur.compare.as_mut() {
            let data = &buf[cur.fill..cur.fill + n];
            let off = cur.written;
            if !cmp.bad {
                let mut on_disk = vec![0u8; n];
                let same = off + n as u64 <= cmp.len
                    && read_exact_at(&cmp.file, &mut on_disk, off).is_ok()
                    && on_disk == data;
                if !same {
                    cmp.bad = true;
                    self.stats.changed.push(slash(&cur.rel));
                    if self.check == super::Check::Repair {
                        cmp.write = Some(OpenOptions::new().write(true).open(&cmp.path)?);
                        self.stats.repaired += 1;
                    }
                }
            }
            if let Some(w) = &cmp.write {
                write_all_at(w, data, off)?;
            }
        }
        cur.fill += n;
        cur.written += n as u64;
        self.progress.extracted_bytes.fetch_add(n as u64, Relaxed);
        if let (Some(i), Some(items), false) = (cur.item, &self.shared.items, cur.discard) {
            items.add_done(i, n as u64);
        }
        if cur.fill == buf.len() {
            self.flush_buf()?;
        }
        Ok(n)
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        let cur = self.cur.as_mut().unwrap();
        if let Some(buf) = cur.buf.take() {
            if cur.discard || cur.fill == 0 {
                self.pool.put(buf);
            } else {
                let (id, w, len) = (cur.id, cur.w, cur.fill);
                self.txs[w]
                    .send(WMsg::Data { id, buf, len })
                    .map_err(|_| io::Error::other("output writer stopped"))?;
            }
        }
        Ok(())
    }

    /// Finish the current file.
    pub fn end_file(&mut self) -> Result<u64> {
        self.flush_buf()
            .map_err(|e| Error::disk("Writing extracted data failed", e))?;
        let mut cur = self.cur.take().expect("no open file");
        if let Some(mut cmp) = cur.compare.take() {
            let name = slash(&cur.rel);
            if !cmp.bad && cur.written != cmp.len {
                // The file on disk is longer than the archive's copy.
                cmp.bad = true;
                self.stats.changed.push(name.clone());
                if self.check == super::Check::Repair {
                    cmp.write = Some(OpenOptions::new().write(true).open(&cmp.path).map_err(
                        |e| Error::disk(format!("Couldn't repair {}", cmp.path.display()), e),
                    )?);
                    self.stats.repaired += 1;
                }
            }
            if let Some(w) = &cmp.write {
                w.set_len(cur.written).map_err(|e| {
                    Error::disk(format!("Couldn't repair {}", cmp.path.display()), e)
                })?;
            }
            if !cmp.bad {
                self.stats.checked_ok += 1;
            }
            if let (Some(i), Some(items)) = (cur.item, &self.shared.items) {
                let ok = !cmp.bad || cmp.write.is_some();
                items.set_done(i, cur.written);
                items.set_stage(
                    i,
                    if ok {
                        ItemStage::Done
                    } else {
                        ItemStage::Failed
                    },
                );
            }
            self.stats.entries.push((cmp.path.clone(), cur.written));
            return Ok(cur.written);
        }
        if !cur.discard {
            let line = format!(
                "{}\t{}\n",
                cur.written,
                cur.rel.to_string_lossy().replace('\\', "/")
            );
            if let (Some(i), Some(items)) = (cur.item, &self.shared.items) {
                items.set_stage(i, ItemStage::Write);
            }
            self.send(
                cur.w,
                WMsg::Close {
                    id: cur.id,
                    mtime: cur.mtime,
                    log_line: line,
                    item: cur.item,
                },
            )?;
            self.stats.files += 1;
            self.stats.bytes += cur.written;
            self.stats
                .entries
                .push((PathBuf::from(&cur.key), cur.written));
            self.progress.extracted_files.fetch_add(1, Relaxed);
        }
        self.check_err()?;
        Ok(cur.written)
    }

    fn join(&mut self) {
        self.txs.clear();
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
        self.stats.unbuffered = self.shared.unbuffered.load(Relaxed);
    }

    /// Wait until every queued write has reached the OS and report any
    /// write error. No more files may be started afterwards.
    pub fn wait_written(&mut self) -> Result<()> {
        if self.cur.is_some() {
            self.end_file()?;
        }
        self.join();
        let failed = self.shared.err.lock().unwrap().take();
        match failed {
            Some((p, e)) => {
                let err = Error::disk(format!("Writing {} failed", p.display()), e);
                *self.shared.err.lock().unwrap() = None;
                Err(err)
            }
            None => Ok(()),
        }
    }

    /// Wait for all writes, then move replacements into place.
    pub fn finish(mut self) -> Result<SinkStats> {
        if self.cur.is_some() {
            self.end_file()?;
        }
        self.join();
        let failed = self.shared.err.lock().unwrap().take();
        if let Some((p, e)) = failed {
            let err = Error::disk(format!("Writing {} failed", p.display()), e);
            self.rollback_inner();
            return Err(err);
        }
        for (tmp, fin) in std::mem::take(&mut self.replace) {
            fs::rename(&tmp, &fin)
                .map_err(|e| Error::disk(format!("Couldn't replace {}", fin.display()), e))?;
        }
        self.make_links();
        let mut dirs = Vec::new();
        if self.created_root {
            dirs.push(self.root.clone());
        }
        dirs.extend(self.created_dirs.iter().cloned());
        self.stats.created_dirs = dirs;
        *self.shared.log.lock().unwrap() = None;
        if let Some(lp) = &self.log_path {
            let _ = fs::remove_file(lp);
        }
        Ok(std::mem::take(&mut self.stats))
    }

    /// Stop and keep everything written so far plus the resume log, so a
    /// later run can skip finished files.
    pub fn suspend(mut self) {
        self.cur = None;
        self.shared.stop.interrupt();
        self.join();
        for (tmp, _) in std::mem::take(&mut self.replace) {
            let _ = fs::remove_file(tmp);
        }
    }

    /// Undo the job: delete every file and folder it created (including
    /// files from earlier runs of the same job) and pending replacements.
    pub fn rollback(mut self) {
        self.cur = None;
        self.shared.stop.cancel();
        self.join();
        self.rollback_inner();
    }

    fn rollback_inner(&mut self) {
        for (tmp, _) in self.replace.drain(..) {
            let _ = fs::remove_file(tmp);
        }
        for f in self.created.drain(..) {
            let _ = fs::remove_file(f);
        }
        for (_, (rel, _)) in self.prev_done.drain() {
            if let Some(full) = self.router.place(&slash(&rel)).full() {
                let _ = fs::remove_file(full);
            }
        }
        *self.shared.log.lock().unwrap() = None;
        if let Some(lp) = &self.log_path {
            let _ = fs::remove_file(lp);
        }
        for d in self.created_dirs.drain(..).rev() {
            let _ = fs::remove_dir(d);
        }
        if let Some(lp) = &self.log_path
            && let Some(state_dir) = lp.parent()
        {
            let _ = fs::remove_dir(state_dir);
        }
        if self.created_root {
            let _ = fs::remove_dir(&self.root);
        }
    }

    /// Before writing anything: will each drive have room for what is routed
    /// to it? `entries`: (archive path, size) of every file.
    pub fn check_space<'e>(&self, entries: impl Iterator<Item = (&'e str, u64)>) -> Result<()> {
        for v in crate::route::layout::volumes(&self.router, entries) {
            if let Some(e) = v.error("this install") {
                return Err(e);
            }
        }
        Ok(())
    }

    /// `--link`: junctions in the destination for whole-folder rules, so the
    /// application still sees one folder. Failures are warnings.
    fn make_links(&mut self) {
        for (link, target) in self.router.links() {
            if !target.is_dir() {
                continue; // nothing was routed there
            }
            if link.exists() {
                let empty = fs::read_dir(&link)
                    .map(|mut d| d.next().is_none())
                    .unwrap_or(false);
                if !(empty && fs::remove_dir(&link).is_ok()) {
                    self.stats.warnings.push(format!(
                        "didn't link {} -> {}: {} already exists and isn't empty",
                        link.display(),
                        target.display(),
                        link.display()
                    ));
                    continue;
                }
            }
            if let Some(parent) = link.parent() {
                let _ = fs::create_dir_all(parent);
            }
            match rivet_platform::fs::create_junction(&link, &target) {
                Ok(()) => self.stats.links.push((link, target)),
                Err(e) => self.stats.warnings.push(format!(
                    "couldn't link {} -> {}: {e}",
                    link.display(),
                    target.display()
                )),
            }
        }
    }
}

impl Drop for OutputSink<'_> {
    fn drop(&mut self) {
        self.join();
    }
}

fn writer(
    rx: Receiver<WMsg>,
    pool: BufferPool,
    shared: Arc<Shared>,
    limits: Arc<crate::limits::Limits>,
) {
    struct Open {
        f: File,
        path: PathBuf,
        prealloc: Option<u64>,
        written: u64,
        /// Sector size when written unbuffered.
        sector: Option<usize>,
        /// An unbuffered file got its padded last chunk.
        tail: bool,
    }
    let mut open: HashMap<u64, Open> = HashMap::new();
    // Volume facts per drive root, looked up once per big file's drive.
    let mut volumes: HashMap<PathBuf, rivet_platform::storage::Volume> = HashMap::new();
    let mut failed: HashSet<u64> = HashSet::new();
    let fail = |path: &Path, e: io::Error| {
        let mut g = shared.err.lock().unwrap();
        if g.is_none() {
            *g = Some((path.to_path_buf(), e));
        }
    };
    for m in rx {
        match m {
            WMsg::Open { id, path, prealloc } => {
                let sector = prealloc.filter(|&n| n >= shared.unbuffered_min).and_then(|_| {
                    let root = rivet_platform::fs::volume_root(&path);
                    let v = volumes
                        .entry(root.clone())
                        .or_insert_with(|| rivet_platform::storage::volume_info(&root));
                    let s = v.sector as usize;
                    // Pool buffers are 4 KiB aligned and CHUNK long.
                    (v.seek_penalty == Some(false)
                        && s.is_power_of_two()
                        && s <= crate::pool::ALIGN)
                        .then_some(s)
                });
                let mut oo = OpenOptions::new();
                oo.write(true).create(true).truncate(true);
                #[cfg(windows)]
                if sector.is_some() {
                    use std::os::windows::fs::OpenOptionsExt;
                    oo.custom_flags(rivet_platform::storage::UNBUFFERED_FLAGS);
                }
                let r = oo
                    .open(&path)
                    .and_then(|f| {
                        if limits.io_low.load(Relaxed) {
                            let _ = rivet_platform::limits::set_file_io_low(&f, true);
                        }
                        if let Some(n) = prealloc {
                            f.set_len(n)?;
                        }
                        Ok(f)
                    });
                match r {
                    Ok(f) => {
                        open.insert(
                            id,
                            Open {
                                f,
                                path,
                                prealloc,
                                written: 0,
                                sector,
                                tail: false,
                            },
                        );
                    }
                    Err(e) => {
                        failed.insert(id);
                        fail(&path, e);
                    }
                }
            }
            WMsg::Data { id, mut buf, len } => {
                if let Some(o) = open.get_mut(&id) {
                    limits.disk.take(len as u64, &shared.stop);
                    let r = (|| {
                        if o.sector.is_some() && o.tail {
                            // More data after a padded chunk (not expected):
                            // carry on through a normal handle.
                            use std::io::{Seek, SeekFrom};
                            let mut f = OpenOptions::new().write(true).open(&o.path)?;
                            f.seek(SeekFrom::Start(o.written))?;
                            o.f = f;
                            o.sector = None;
                        }
                        match o.sector {
                            Some(s) if !len.is_multiple_of(s) => {
                                // The last chunk: pad to the sector size;
                                // the file is trimmed at close.
                                let padded = len.next_multiple_of(s);
                                buf[len..padded].fill(0);
                                o.tail = true;
                                o.f.write_all(&buf[..padded])
                            }
                            _ => o.f.write_all(&buf[..len]),
                        }
                    })();
                    match r {
                        Ok(()) => o.written += len as u64,
                        Err(e) => {
                            let o = open.remove(&id).unwrap();
                            failed.insert(id);
                            fail(&o.path, e);
                        }
                    }
                }
                pool.put(buf);
            }
            WMsg::Close {
                id,
                mtime,
                log_line,
                item,
            } => {
                if let Some(o) = open.remove(&id) {
                    let r = (|| {
                        if o.prealloc.is_some_and(|p| p != o.written) || o.tail {
                            o.f.set_len(o.written)?;
                        }
                        if let Some(t) = mtime {
                            let _ = o.f.set_modified(t);
                        }
                        Ok::<(), io::Error>(())
                    })();
                    drop(o.f); // CloseHandle: where AV scanning happens
                    match r {
                        Ok(()) => {
                            if o.sector.is_some() {
                                shared.unbuffered.fetch_add(1, Relaxed);
                            }
                            if let Some(l) = shared.log.lock().unwrap().as_mut() {
                                let _ = l.write_all(log_line.as_bytes());
                            }
                            if let (Some(i), Some(items)) = (item, &shared.items) {
                                items.set_stage(i, ItemStage::Done);
                            }
                        }
                        Err(e) => {
                            if let (Some(i), Some(items)) = (item, &shared.items) {
                                items.set_stage(i, ItemStage::Failed);
                            }
                            fail(&o.path, e)
                        }
                    }
                }
                failed.remove(&id);
            }
        }
    }
}
