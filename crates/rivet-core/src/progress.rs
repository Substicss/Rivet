//! Compact progress model. The pipeline only does relaxed atomic adds. UIs poll
//! at their own rate (at most about 10 Hz), so progress reporting never slows
//! the job down.

use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};

pub const UNKNOWN: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    Connecting = 0,
    Downloading = 1,
    Verifying = 2,
    Finalizing = 3,
    Done = 4,
    Failed = 5,
    Retrying = 6,
    Extracting = 7,
    /// Download complete; uploading to other peers (torrents).
    Seeding = 8,
}

impl Stage {
    fn from_u8(v: u8) -> Stage {
        match v {
            1 => Stage::Downloading,
            2 => Stage::Verifying,
            3 => Stage::Finalizing,
            4 => Stage::Done,
            5 => Stage::Failed,
            6 => Stage::Retrying,
            7 => Stage::Extracting,
            8 => Stage::Seeding,
            _ => Stage::Connecting,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Stage::Connecting => "connecting",
            Stage::Downloading => "downloading",
            Stage::Verifying => "verifying",
            Stage::Finalizing => "finalizing",
            Stage::Done => "done",
            Stage::Failed => "failed",
            Stage::Retrying => "retrying",
            Stage::Extracting => "extracting",
            Stage::Seeding => "seeding",
        }
    }
}

#[derive(Debug)]
pub struct Progress {
    pub total: AtomicU64,
    /// Bytes on disk, counting resumed bytes. Used for percent and ETA.
    pub written: AtomicU64,
    /// Bytes received from the network in this session (for speed).
    pub received: AtomicU64,
    /// Bytes hashed so far.
    pub verified: AtomicU64,
    /// Bytes that were already on disk when this session started.
    pub resumed_from: AtomicU64,
    pub retries: AtomicU32,
    pub connections: AtomicU32,
    /// Archive bytes handed to the extractor so far (in order).
    pub consumed: AtomicU64,
    /// Files and bytes written by extraction.
    pub extracted_files: AtomicU64,
    pub extracted_bytes: AtomicU64,
    /// Bytes sent to other peers (torrents).
    pub uploaded: AtomicU64,
    /// Which parts of the source have arrived / are on disk.
    pub map: crate::items::ByteMap,
    /// Per-file table, when a UI asked for it ([`Progress::with_items`]).
    pub items: Option<std::sync::Arc<crate::items::Items>>,
    /// Usage measured by the elevated helper doing the job, if one does
    /// (its speeds, CPU and RAM, not this process's).
    pub remote_usage: std::sync::Mutex<Option<crate::limits::Usage>>,
    stage: AtomicU8,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            total: AtomicU64::new(UNKNOWN),
            written: AtomicU64::new(0),
            received: AtomicU64::new(0),
            verified: AtomicU64::new(0),
            resumed_from: AtomicU64::new(0),
            retries: AtomicU32::new(0),
            connections: AtomicU32::new(0),
            consumed: AtomicU64::new(0),
            extracted_files: AtomicU64::new(0),
            extracted_bytes: AtomicU64::new(0),
            uploaded: AtomicU64::new(0),
            map: Default::default(),
            items: None,
            remote_usage: Default::default(),
            stage: AtomicU8::new(0),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Snapshot {
    pub total: Option<u64>,
    pub written: u64,
    pub received: u64,
    pub verified: u64,
    pub resumed_from: u64,
    pub retries: u32,
    pub connections: u32,
    pub consumed: u64,
    pub extracted_files: u64,
    pub extracted_bytes: u64,
    pub uploaded: u64,
    pub stage: Stage,
}

impl Progress {
    /// Progress that also keeps the per-file table (for UIs).
    pub fn with_items() -> Self {
        Self {
            items: Some(Default::default()),
            ..Default::default()
        }
    }
    /// Source bytes `[off, off + len)` arrived.
    #[inline]
    pub fn mark_received(&self, off: u64, len: u64) {
        self.map.received(self.total.load(Relaxed), off, len);
    }
    /// Source bytes `[off, off + len)` are on disk.
    #[inline]
    pub fn mark_written(&self, off: u64, len: u64) {
        self.map.written(self.total.load(Relaxed), off, len);
    }
    pub fn set_stage(&self, s: Stage) {
        self.stage.store(s as u8, Relaxed);
    }
    pub fn stage(&self) -> Stage {
        Stage::from_u8(self.stage.load(Relaxed))
    }
    pub fn snapshot(&self) -> Snapshot {
        let total = self.total.load(Relaxed);
        Snapshot {
            total: (total != UNKNOWN).then_some(total),
            written: self.written.load(Relaxed),
            received: self.received.load(Relaxed),
            verified: self.verified.load(Relaxed),
            resumed_from: self.resumed_from.load(Relaxed),
            retries: self.retries.load(Relaxed),
            connections: self.connections.load(Relaxed),
            consumed: self.consumed.load(Relaxed),
            extracted_files: self.extracted_files.load(Relaxed),
            extracted_bytes: self.extracted_bytes.load(Relaxed),
            uploaded: self.uploaded.load(Relaxed),
            stage: self.stage(),
        }
    }
}

/// Infrequent, human-readable events (redirects, retries, resume decisions).
#[derive(Clone, Debug)]
pub enum Event {
    /// Connecting to a host: the first one, or a redirect target.
    Host {
        host: String,
        tls: bool,
        redirect: bool,
    },
    Resumed {
        from: u64,
    },
    /// Resume was not possible and the download restarted from zero.
    Restarted {
        reason: String,
    },
    Retry {
        attempt: u32,
        delay_ms: u64,
        reason: String,
    },
    Info(String),
}
