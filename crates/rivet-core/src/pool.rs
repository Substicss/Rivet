//! Fixed-budget pool of 4 KiB-aligned I/O buffers.
//!
//! Buffers are allocated lazily up to `count` and then recycled forever, so the
//! hot loop never allocates and the pool size is a hard cap on in-flight data.
//! Alignment makes every buffer usable for unbuffered (`NO_BUFFERING`) writes.

use crate::control::Control;
use crossbeam_channel::{Receiver, Sender, bounded};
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
    count: usize,
    allocated: AtomicUsize,
    closed: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
pub struct BufferPool(Arc<Inner>);

impl BufferPool {
    /// `buf_size` is rounded up to a multiple of 4096; `count` is at least 2.
    pub fn new(buf_size: usize, count: usize) -> Self {
        let buf_size = buf_size.div_ceil(ALIGN).max(1) * ALIGN;
        let count = count.max(2);
        let (tx, rx) = bounded(count);
        Self(Arc::new(Inner {
            tx,
            rx,
            buf_size,
            count,
            allocated: AtomicUsize::new(0),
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

    /// Upper bound on memory this pool will ever hold.
    pub fn budget(&self) -> usize {
        self.0.buf_size * self.0.count
    }

    pub fn allocated(&self) -> usize {
        self.0.allocated.load(Ordering::Relaxed)
    }

    /// Get a buffer, blocking while all are in flight. Returns `None` if the job
    /// is stopped while waiting.
    pub fn get(&self, control: &Control) -> Option<AlignedBuf> {
        if self.0.closed.load(Ordering::Relaxed) {
            return None;
        }
        if let Ok(b) = self.0.rx.try_recv() {
            return Some(b);
        }
        let n = self.0.allocated.load(Ordering::Relaxed);
        if n < self.0.count
            && self
                .0
                .allocated
                .compare_exchange(n, n + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            return Some(AlignedBuf::new(self.0.buf_size));
        }
        loop {
            if control.stopped().is_some() || self.0.closed.load(Ordering::Relaxed) {
                return None;
            }
            match self.0.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(b) => return Some(b),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                Err(_) => return None,
            }
        }
    }

    pub fn put(&self, b: AlignedBuf) {
        debug_assert_eq!(b.len(), self.0.buf_size);
        // Capacity == count, so this never blocks.
        let _ = self.0.tx.try_send(b);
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
