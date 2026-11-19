//! Fine-grained progress for UIs: a byte map of the source (which parts have
//! arrived and which are on disk) and a per-file table (each file's stage and
//! bytes). The pipeline only does relaxed atomic adds; UIs read at their own
//! pace.
//!
//! The byte map is always on (512 blocks, about 8 KB). The file table is
//! opt-in ([`crate::progress::Progress::with_items`]), because it costs
//! roughly 80 bytes per file, which matters for archives with 500k entries
//! and is wasted in the CLI.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, RwLock, RwLockReadGuard};
use std::time::Instant;

/// Blocks in the byte map.
pub const MAP_BLOCKS: usize = 512;

/// How much of each block of the source has arrived and has been written.
pub struct ByteMap {
    received: [AtomicU64; MAP_BLOCKS],
    written: [AtomicU64; MAP_BLOCKS],
}

impl Default for ByteMap {
    fn default() -> Self {
        Self {
            received: std::array::from_fn(|_| AtomicU64::new(0)),
            written: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

impl std::fmt::Debug for ByteMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ByteMap")
    }
}

/// Bytes per block for a source of `total` bytes (at least 1).
pub fn block_size(total: u64) -> u64 {
    total.div_ceil(MAP_BLOCKS as u64).max(1)
}

fn spread(arr: &[AtomicU64; MAP_BLOCKS], total: u64, off: u64, len: u64) {
    if total == 0 || total == u64::MAX || len == 0 {
        return;
    }
    let bs = block_size(total);
    let (mut a, end) = (off.min(total), (off + len).min(total));
    while a < end {
        let b = (a / bs) as usize;
        let block_end = ((b as u64 + 1) * bs).min(end);
        if let Some(slot) = arr.get(b) {
            slot.fetch_add(block_end - a, Relaxed);
        }
        a = block_end;
    }
}

impl ByteMap {
    pub fn received(&self, total: u64, off: u64, len: u64) {
        spread(&self.received, total, off, len);
    }
    pub fn written(&self, total: u64, off: u64, len: u64) {
        spread(&self.written, total, off, len);
    }
    pub fn clear(&self) {
        for a in self.received.iter().chain(self.written.iter()) {
            a.store(0, Relaxed);
        }
    }
    /// Set block `b` (mirroring another process's map).
    pub fn set_block(&self, b: usize, received: u64, written: u64) {
        if b < MAP_BLOCKS {
            self.received[b].store(received, Relaxed);
            self.written[b].store(written, Relaxed);
        }
    }

    /// (received, written) bytes of block `b`.
    pub fn block(&self, b: usize) -> (u64, u64) {
        (
            self.received[b].load(Relaxed),
            self.written[b].load(Relaxed),
        )
    }
}

/// Where a file is in the pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ItemStage {
    Pending = 0,
    /// Its bytes are arriving (raw files, torrent files).
    Download = 1,
    /// Being decoded from the archive.
    Extract = 2,
    /// Decoded; the last writes are on their way to disk.
    Write = 3,
    /// On disk, and checked where the format has a checksum.
    Done = 4,
    /// Not installed (not selected, or left alone by the overwrite policy).
    Skipped = 5,
    Failed = 6,
}

impl ItemStage {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Download,
            2 => Self::Extract,
            3 => Self::Write,
            4 => Self::Done,
            5 => Self::Skipped,
            6 => Self::Failed,
            _ => Self::Pending,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "waiting",
            Self::Download => "downloading",
            Self::Extract => "extracting",
            Self::Write => "writing",
            Self::Done => "done",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

struct Rec {
    name_off: u32,
    name_len: u32,
    size: AtomicU64,
    done: AtomicU64,
    stage: AtomicU8,
    /// Milliseconds since the table was created; 0 = not yet.
    start_ms: AtomicU32,
    end_ms: AtomicU32,
}

#[derive(Default)]
struct Inner {
    names: String,
    recs: Vec<Rec>,
}

/// The per-file table. Append-only; indexes are stable.
pub struct Items {
    t0: Instant,
    inner: RwLock<Inner>,
    /// Name hash -> index, for files listed before they are reached.
    index: Mutex<HashMap<u64, u32>>,
    /// Bumped on every append (UIs rebuild their layout when it changes).
    version: AtomicU64,
}

impl std::fmt::Debug for Items {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Items({})", self.len())
    }
}

impl Default for Items {
    fn default() -> Self {
        Self {
            t0: Instant::now(),
            inner: RwLock::default(),
            index: Mutex::default(),
            version: AtomicU64::new(0),
        }
    }
}

fn key(name: &str) -> u64 {
    // FNV-1a over the case-folded name: cheap, and collisions only cost a
    // second row for the same file.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.bytes() {
        h ^= b.to_ascii_lowercase() as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

impl Items {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.inner.read().unwrap().recs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn version(&self) -> u64 {
        self.version.load(Relaxed)
    }

    fn now_ms(&self) -> u32 {
        (self.t0.elapsed().as_millis() as u32).max(1)
    }

    fn push_locked(inner: &mut Inner, name: &str, size: u64, stage: ItemStage) -> u32 {
        let name_off = inner.names.len() as u32;
        inner.names.push_str(name);
        inner.recs.push(Rec {
            name_off,
            name_len: name.len() as u32,
            size: AtomicU64::new(size),
            done: AtomicU64::new(0),
            stage: AtomicU8::new(stage as u8),
            start_ms: AtomicU32::new(0),
            end_ms: AtomicU32::new(0),
        });
        (inner.recs.len() - 1) as u32
    }

    /// List files up front (from a zip index, a torrent, a local listing).
    pub fn prefill<'a>(&self, files: impl IntoIterator<Item = (&'a str, u64)>) {
        let mut inner = self.inner.write().unwrap();
        let mut index = self.index.lock().unwrap();
        for (name, size) in files {
            let i = Self::push_locked(&mut inner, name, size, ItemStage::Pending);
            index.entry(key(name)).or_insert(i);
        }
        self.version.fetch_add(1, Relaxed);
    }

    /// The row for `name`, added if it wasn't listed up front.
    pub fn find_or_push(&self, name: &str, size: u64) -> u32 {
        let k = key(name);
        if let Some(&i) = self.index.lock().unwrap().get(&k) {
            let inner = self.inner.read().unwrap();
            let r = &inner.recs[i as usize];
            if inner.names[r.name_off as usize..(r.name_off + r.name_len) as usize]
                .eq_ignore_ascii_case(name)
            {
                if size > 0 {
                    r.size.store(size, Relaxed);
                }
                return i;
            }
        }
        let i = {
            let mut inner = self.inner.write().unwrap();
            Self::push_locked(&mut inner, name, size, ItemStage::Pending)
        };
        self.index.lock().unwrap().insert(k, i);
        self.version.fetch_add(1, Relaxed);
        i
    }

    pub fn set_stage(&self, i: u32, s: ItemStage) {
        let inner = self.inner.read().unwrap();
        let Some(r) = inner.recs.get(i as usize) else {
            return;
        };
        if r.stage.load(Relaxed) == s as u8 {
            return;
        }
        let now = self.now_ms();
        if matches!(s, ItemStage::Download | ItemStage::Extract) {
            let _ = r.start_ms.compare_exchange(0, now, Relaxed, Relaxed);
        }
        if matches!(s, ItemStage::Done | ItemStage::Failed) {
            let _ = r.start_ms.compare_exchange(0, now, Relaxed, Relaxed);
            r.end_ms.store(now, Relaxed);
        }
        r.stage.store(s as u8, Relaxed);
    }

    pub fn add_done(&self, i: u32, n: u64) {
        if let Some(r) = self.inner.read().unwrap().recs.get(i as usize) {
            r.done.fetch_add(n, Relaxed);
        }
    }

    pub fn set_done(&self, i: u32, n: u64) {
        if let Some(r) = self.inner.read().unwrap().recs.get(i as usize) {
            r.done.store(n, Relaxed);
        }
    }

    /// Mark every unfinished file as failed (the job stopped with an error).
    pub fn fail_unfinished(&self) {
        let n = self.len() as u32;
        for i in 0..n {
            let s = self.view().stage(i as usize);
            if matches!(
                s,
                ItemStage::Download | ItemStage::Extract | ItemStage::Write
            ) {
                self.set_stage(i, ItemStage::Failed);
            }
        }
    }

    /// Read access for drawing. Hold it briefly: appends wait for it.
    pub fn view(&self) -> ItemsView<'_> {
        ItemsView {
            g: self.inner.read().unwrap(),
            now: self.now_ms(),
        }
    }
}

pub struct ItemsView<'a> {
    g: RwLockReadGuard<'a, Inner>,
    now: u32,
}

impl ItemsView<'_> {
    pub fn len(&self) -> usize {
        self.g.recs.len()
    }
    pub fn is_empty(&self) -> bool {
        self.g.recs.is_empty()
    }
    pub fn name(&self, i: usize) -> &str {
        let r = &self.g.recs[i];
        &self.g.names[r.name_off as usize..(r.name_off + r.name_len) as usize]
    }
    pub fn size(&self, i: usize) -> u64 {
        self.g.recs[i].size.load(Relaxed)
    }
    pub fn done(&self, i: usize) -> u64 {
        self.g.recs[i].done.load(Relaxed)
    }
    pub fn stage(&self, i: usize) -> ItemStage {
        ItemStage::from_u8(self.g.recs[i].stage.load(Relaxed))
    }
    /// Average speed while the file was being processed, bytes/s.
    pub fn speed(&self, i: usize) -> Option<u64> {
        let r = &self.g.recs[i];
        let s = r.start_ms.load(Relaxed);
        if s == 0 {
            return None;
        }
        let e = match r.end_ms.load(Relaxed) {
            0 => self.now,
            e => e,
        };
        let ms = e.saturating_sub(s).max(1) as u64;
        Some(r.done.load(Relaxed) * 1000 / ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_map_spreads_across_blocks() {
        let m = ByteMap::default();
        let total = MAP_BLOCKS as u64 * 100;
        m.received(total, 50, 200); // blocks 0 (50), 1 (100), 2 (50)
        assert_eq!(m.block(0).0, 50);
        assert_eq!(m.block(1).0, 100);
        assert_eq!(m.block(2).0, 50);
        m.written(total, total - 10, 100); // clamped to the end
        assert_eq!(m.block(MAP_BLOCKS - 1).1, 10);
        m.received(u64::MAX, 0, 10); // unknown size: ignored
        m.clear();
        assert_eq!(m.block(1), (0, 0));
    }

    #[test]
    fn items_prefill_lookup_and_stages() {
        let it = Items::new();
        it.prefill([("a/x.bin", 10), ("b.txt", 5)]);
        assert_eq!(it.find_or_push("A/X.BIN", 10), 0, "case-insensitive");
        let c = it.find_or_push("new.dat", 3);
        assert_eq!(c, 2);
        it.set_stage(0, ItemStage::Extract);
        it.add_done(0, 4);
        it.set_stage(0, ItemStage::Done);
        let v = it.view();
        assert_eq!(v.len(), 3);
        assert_eq!(v.name(2), "new.dat");
        assert_eq!(v.stage(0), ItemStage::Done);
        assert_eq!(v.done(0), 4);
        assert!(v.speed(0).is_some());
        assert_eq!(v.speed(1), None);
        drop(v);
        it.set_stage(1, ItemStage::Extract);
        it.fail_unfinished();
        assert_eq!(it.view().stage(1), ItemStage::Failed);
    }
}
