//! Torrent storage that writes every file straight to where it is installed.
//!
//! librqbit hands us positioned reads and writes per torrent file. Selected
//! files are written to `<destination>.rivet-part` and renamed into place when
//! the torrent completes; files the user didn't pick but that share a piece
//! with a picked one get a scratch file under `.rivet`, deleted at the end, so
//! no stray partial files ever show up in the install folder.

use crate::control::Control;
use crate::limits::Limits;
use librqbit::storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage};
use librqbit::{ManagedTorrentShared, TorrentMetadata};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// One torrent file.
pub(crate) struct Slot {
    /// Where the bytes live right now (part file, scratch file, or the final
    /// path once committed).
    pub at: Mutex<PathBuf>,
    /// Renamed to this when the torrent completes. None: scratch only.
    pub dest: Option<PathBuf>,
    pub padding: bool,
    file: Mutex<Option<Arc<File>>>,
    /// Didn't exist before this job and nothing is written yet. Reads fail,
    /// so librqbit's initial check skips the file instead of hashing zeros.
    fresh: AtomicBool,
    /// This job created the file (removed again on cancel).
    pub created: AtomicBool,
}

impl Slot {
    pub fn new(at: PathBuf, dest: Option<PathBuf>, padding: bool) -> Self {
        let fresh = !at.exists();
        Slot {
            at: Mutex::new(at),
            dest,
            padding,
            file: Mutex::new(None),
            fresh: AtomicBool::new(fresh),
            created: AtomicBool::new(false),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.at.lock().unwrap().clone()
    }

    /// Drop the open handle (before deleting or replacing the file).
    pub fn close(&self) {
        *self.file.lock().unwrap() = None;
    }
}

/// Shared between the storage librqbit holds and the job that commits or
/// rolls back.
pub(crate) struct Files {
    pub slots: Vec<Slot>,
    pub limits: Arc<Limits>,
    /// Stops disk-cap waits when the job stops.
    pub stop: Arc<Control>,
    /// Folders this job created, in creation order.
    pub dirs: Mutex<Vec<PathBuf>>,
    /// First write error, kept for a clear message (librqbit only logs it).
    pub error: Mutex<Option<io::Error>>,
}

impl Files {
    fn open(&self, id: usize, write: bool) -> io::Result<Arc<File>> {
        let s = self
            .slots
            .get(id)
            .ok_or_else(|| io::Error::other("no such file"))?;
        if let Some(f) = s.file.lock().unwrap().as_ref() {
            return Ok(f.clone());
        }
        if !write && s.fresh.load(Relaxed) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "not written yet"));
        }
        let mut guard = s.file.lock().unwrap();
        if let Some(f) = guard.as_ref() {
            return Ok(f.clone());
        }
        let path = s.path();
        if let Some(parent) = path.parent() {
            self.make_dirs(parent)?;
        }
        let existed = path.exists();
        let mut oo = std::fs::OpenOptions::new();
        oo.read(true).write(write || existed).create(write);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Shared delete: the part file can be renamed into place while
            // it is still open for seeding.
            oo.share_mode(1 | 2 | 4);
        }
        let f = oo.open(&path)?;
        if !existed {
            s.created.store(true, Relaxed);
            let _ = rivet_platform::fs::set_sparse(&f);
        }
        if self.limits.io_low.load(Relaxed) {
            let _ = rivet_platform::limits::set_file_io_low(&f, true);
        }
        let f = Arc::new(f);
        *guard = Some(f.clone());
        Ok(f)
    }

    fn make_dirs(&self, dir: &Path) -> io::Result<()> {
        if dir.is_dir() {
            return Ok(());
        }
        let mut missing = Vec::new();
        let mut d = Some(dir);
        while let Some(p) = d {
            if p.as_os_str().is_empty() || p.is_dir() {
                break;
            }
            missing.push(p.to_path_buf());
            d = p.parent();
        }
        let mut dirs = self.dirs.lock().unwrap();
        for p in missing.into_iter().rev() {
            match std::fs::create_dir(&p) {
                Ok(()) => dirs.push(p),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn note(&self, e: io::Error) -> anyhow::Error {
        let msg = e.to_string();
        let mut g = self.error.lock().unwrap();
        if g.is_none() {
            *g = Some(e);
        }
        anyhow::anyhow!(msg)
    }
}

fn read_at(f: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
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

fn write_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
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

#[derive(Clone)]
pub(crate) struct RoutedFactory(pub Arc<Files>);

impl StorageFactory for RoutedFactory {
    type Storage = RoutedStorage;

    fn create(
        &self,
        _shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<RoutedStorage> {
        if metadata.file_infos.len() != self.0.slots.len() {
            anyhow::bail!("torrent file list changed");
        }
        Ok(RoutedStorage(self.0.clone()))
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

pub(crate) struct RoutedStorage(Arc<Files>);

impl TorrentStorage for RoutedStorage {
    fn init(&mut self, _: &ManagedTorrentShared, _: &TorrentMetadata) -> anyhow::Result<()> {
        Ok(())
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        let f = self.0.open(file_id, false)?;
        Ok(read_at(&f, buf, offset)?)
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        if self.0.slots.get(file_id).is_some_and(|s| s.padding) {
            return Ok(());
        }
        // Never parked by a pause: this runs on the torrent library's
        // threads. Pausing pauses the torrent itself instead.
        self.0.limits.disk.take_unpaused(buf.len() as u64, &self.0.stop);
        let f = self.0.open(file_id, true).map_err(|e| self.0.note(e))?;
        write_at(&f, buf, offset).map_err(|e| self.0.note(e))?;
        self.0.slots[file_id].fresh.store(false, Relaxed);
        Ok(())
    }

    fn remove_file(&self, _file_id: usize, _filename: &Path) -> anyhow::Result<()> {
        // Cleanup is the job's business (it knows what it created).
        Ok(())
    }

    fn remove_directory_if_empty(&self, _path: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        let s = &self.0.slots[file_id];
        if s.padding {
            return Ok(());
        }
        let f = self.0.open(file_id, true).map_err(|e| self.0.note(e))?;
        if f.metadata()?.len() != length {
            f.set_len(length).map_err(|e| self.0.note(e))?;
        }
        Ok(())
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(RoutedStorage(self.0.clone())))
    }
}
