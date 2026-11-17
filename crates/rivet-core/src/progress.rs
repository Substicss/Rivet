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
    pub stage: Stage,
}

impl Progress {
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
