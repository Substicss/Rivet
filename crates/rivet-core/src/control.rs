//! Pause / cancel signalling shared between the UI thread and the pipeline.

use rivet_platform::net::ShutdownHandle;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

const RUN: u8 = 0;
const INTERRUPT: u8 = 1;
const CANCEL: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Keep partial data and resume state.
    Interrupt,
    /// Roll back partial data.
    Cancel,
}

#[derive(Default)]
pub struct Control {
    state: AtomicU8,
    next_id: AtomicU64,
    /// Live sockets, so a stop request can unblock reads. Entries are removed
    /// when their connection is dropped (see [`SockGuard`]).
    sockets: Mutex<Vec<(u64, ShutdownHandle)>>,
}

impl Control {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stop and keep partial data so the job can resume later.
    pub fn interrupt(&self) {
        let _ = self
            .state
            .compare_exchange(RUN, INTERRUPT, Ordering::SeqCst, Ordering::SeqCst);
        self.wake();
    }

    /// Stop and roll back everything this job wrote. Overrides an interrupt.
    pub fn cancel(&self) {
        self.state.store(CANCEL, Ordering::SeqCst);
        self.wake();
    }

    #[inline]
    pub fn stopped(&self) -> Option<StopReason> {
        match self.state.load(Ordering::Relaxed) {
            RUN => None,
            INTERRUPT => Some(StopReason::Interrupt),
            _ => Some(StopReason::Cancel),
        }
    }

    /// Register a socket so a stop request unblocks a pending read on it.
    pub(crate) fn register(&self, h: ShutdownHandle) -> SockGuard<'_> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut s = self.sockets.lock().unwrap();
        if self.stopped().is_some() {
            h.shutdown();
        }
        s.push((id, h));
        SockGuard { control: self, id }
    }

    /// Abort one connection (stall handling) without stopping the job.
    pub(crate) fn shutdown_one(&self, id: u64) {
        if let Some((_, h)) = self.sockets.lock().unwrap().iter().find(|(i, _)| *i == id) {
            h.shutdown();
        }
    }

    /// Connections currently open for this job (for leak checks).
    pub fn live_sockets(&self) -> usize {
        self.sockets.lock().unwrap().len()
    }

    fn wake(&self) {
        for (_, h) in self.sockets.lock().unwrap().iter() {
            h.shutdown();
        }
    }
}

/// Unregisters (and so closes our duplicate of) a socket when dropped.
pub(crate) struct SockGuard<'a> {
    control: &'a Control,
    pub id: u64,
}

impl Drop for SockGuard<'_> {
    fn drop(&mut self) {
        self.control
            .sockets
            .lock()
            .unwrap()
            .retain(|(i, _)| *i != self.id);
    }
}
