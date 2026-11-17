//! Fixed-budget pool of 4 KiB-aligned I/O buffers.
//!
//! Buffers are allocated lazily up to `count` and then recycled forever, so the
//! hot loop never allocates and the pool size is a hard cap on in-flight data.
//! Alignment makes every buffer usable for unbuffered (`NO_BUFFERING`) writes.

use crate::control::Control;
use crossbeam_channel::{Receiver, Sender, unbounded};
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub const ALIGN: usize = 4096;

pub struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the buffer is uniquely owned heap memory.
unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub fn new(len: usize) -> Self {
        assert!(
            len > 0 && len.is_multiple_of(ALIGN),
            "buffer size must be a positive multiple of 4096"
        );
        let layout = Layout::from_size_align(len, ALIGN).unwrap();
        // SAFETY: layout has non-zero size. Zeroed so the slice is always
        // initialised memory (happens once per buffer, never in the hot loop).
        let ptr = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(ptr).unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        Self { ptr, len }
    }
}

impl std::ops::Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: ptr is valid, initialised memory of len bytes owned by self.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl std::ops::DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, unique access.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with the same layout.
        unsafe {
            dealloc(
                self.ptr.as_ptr(),
                Layout::from_size_align_unchecked(self.len, ALIGN),
            )
        }
    }
}

struct Inner {
    tx: Sender<AlignedBuf>,
    rx: Receiver<AlignedBuf>,
    buf_size: usize,
    /// Most buffers that may exist (the RAM cap); adjustable live.
    limit: AtomicUsize,
    /// The count asked for at creation; a RAM budget only ever lowers it.
    preferred: usize,
    allocated: AtomicUsize,
    peak: AtomicUsize,
    closed: std::sync::atomic::AtomicBool,
}

/// Extra buffers `get_urgent` may create beyond the limit (so the stream
/// position everyone waits for can always advance after the cap shrinks).
const URGENT_EXTRA: usize = 4;

#[derive(Clone)]
pub struct BufferPool(Arc<Inner>);

impl BufferPool {
    /// `buf_size` is rounded up to a multiple of 4096; `count` is at least 2.
    pub fn new(buf_size: usize, count: usize) -> Self {
        let buf_size = buf_size.div_ceil(ALIGN).max(1) * ALIGN;
        let (tx, rx) = unbounded();
        Self(Arc::new(Inner {
            tx,
            rx,
            buf_size,
            limit: AtomicUsize::new(count.max(2)),
            preferred: count.max(2),
            allocated: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            closed: Default::default(),
        }))
    }

    /// Make every current and future `get` return `None` (e.g. the writer
    /// died, so buffers in flight will never come back).
    pub fn close(&self) {
        self.0.closed.store(true, Ordering::SeqCst);
    }

    pub fn is_closed(&self) -> bool {
        self.0.closed.load(Ordering::Relaxed)
    }

    pub fn buf_size(&self) -> usize {
        self.0.buf_size
    }

    /// Change the number of buffers allowed. Shrinking frees buffers as they
    /// come back; nothing in flight is touched.
    pub fn set_limit(&self, count: usize) {
        self.0.limit.store(count.max(2), Ordering::SeqCst);
        // Free idle buffers above the new limit right away.
        while self.0.allocated.load(Ordering::SeqCst) > self.0.limit.load(Ordering::SeqCst) {
            match self.0.rx.try_recv() {
                Ok(b) => {
                    drop(b);
                    self.0.allocated.fetch_sub(1, Ordering::SeqCst);
                }
                Err(_) => break,
            }
        }
    }

    /// Fit the pool to a RAM budget: at most the preferred count, at least `min`.
    pub fn fit_ram(&self, budget: u64, min: usize) {
        let by_ram = (budget / self.0.buf_size as u64) as usize;
        self.set_limit(by_ram.min(self.0.preferred).max(min));
    }

    pub fn limit(&self) -> usize {
        self.0.limit.load(Ordering::Relaxed)
    }

    /// Upper bound on memory this pool will hold at the current limit.
    pub fn budget(&self) -> usize {
        self.0.buf_size * self.limit()
    }

    pub fn allocated(&self) -> usize {
        self.0.allocated.load(Ordering::Relaxed)
    }

    /// Most bytes ever held at once.
    pub fn peak_bytes(&self) -> u64 {
        (self.0.peak.load(Ordering::Relaxed) * self.0.buf_size) as u64
    }

    fn try_alloc(&self, max: usize) -> Option<AlignedBuf> {
        loop {
            let n = self.0.allocated.load(Ordering::Relaxed);
            if n >= max {
                return None;
            }
            if self
                .0
                .allocated
                .compare_exchange(n, n + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                self.0.peak.fetch_max(n + 1, Ordering::Relaxed);
                return Some(AlignedBuf::new(self.0.buf_size));
            }
        }
    }

    /// Get a buffer, blocking while all are in flight. Returns `None` if the job
    /// is stopped (or the pool closed) while waiting.
    pub fn get(&self, control: &Control) -> Option<AlignedBuf> {
        self.get_with(control, 0)
    }

    /// Like `get`, but may exceed the limit by a few buffers. For whoever
    /// holds the byte the rest of the pipeline is waiting for.
    pub fn get_urgent(&self, control: &Control) -> Option<AlignedBuf> {
        self.get_with(control, URGENT_EXTRA)
    }

    fn get_with(&self, control: &Control, extra: usize) -> Option<AlignedBuf> {
        loop {
            if control.stopped().is_some() || self.0.closed.load(Ordering::Relaxed) {
                return None;
            }
            if let Ok(b) = self.0.rx.try_recv() {
                return Some(b);
            }
            if let Some(b) = self.try_alloc(self.limit() + extra) {
                return Some(b);
            }
            match self.0.rx.recv_timeout(Duration::from_millis(20)) {
                Ok(b) => return Some(b),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                Err(_) => return None,
            }
        }
    }

    pub fn put(&self, b: AlignedBuf) {
        debug_assert_eq!(b.len(), self.0.buf_size);
        if self.0.allocated.load(Ordering::SeqCst) > self.limit() {
            drop(b); // over the (lowered) limit: give the memory back
            self.0.allocated.fetch_sub(1, Ordering::SeqCst);
        } else {
            let _ = self.0.tx.send(b);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_and_capped() {
        let p = BufferPool::new(5000, 2);
        assert_eq!(p.buf_size(), 8192);
        let c = Control::new();
        let a = p.get(&c).unwrap();
        let b = p.get(&c).unwrap();
        assert_eq!(a.as_ptr() as usize % ALIGN, 0);
        assert_eq!(p.allocated(), 2);
        // Third get would block; a stopped job returns None instead.
        c.interrupt();
        assert!(p.get(&c).is_none());
        p.put(a);
        p.put(b);
        assert_eq!(p.allocated(), 2);
    }

    #[test]
    fn limit_can_shrink_and_grow_live() {
        let p = BufferPool::new(4096, 8);
        let c = Control::new();
        let held: Vec<_> = (0..8).map(|_| p.get(&c).unwrap()).collect();
        assert_eq!(p.allocated(), 8);
        p.set_limit(3);
        for b in held {
            p.put(b); // freed down to the new limit
        }
        assert_eq!(p.allocated(), 3);
        let a: Vec<_> = (0..3).map(|_| p.get(&c).unwrap()).collect();
        // At the limit: a normal get would wait, an urgent one may go over.
        let u = p.get_urgent(&c).unwrap();
        assert_eq!(p.allocated(), 4);
        p.set_limit(10);
        let more: Vec<_> = (0..6).map(|_| p.get(&c).unwrap()).collect();
        assert_eq!(p.allocated(), 10);
        assert_eq!(p.peak_bytes(), 10 * 4096);
        drop((a, u, more));
    }

    #[test]
    fn recycles() {
        let p = BufferPool::new(4096, 2);
        let c = Control::new();
        for _ in 0..100 {
            let x = p.get(&c).unwrap();
            p.put(x);
        }
        assert_eq!(p.allocated(), 1);
    }
}
