//! In-order byte streams for extracting while downloading.
//!
//! * [`Reassembler`]: no archive on disk. Network buffers arrive out of order
//!   (parallel segments) and are held in a RAM window until the bytes before
//!   them have arrived. The segmented scheduler keeps every connection inside
//!   `[consumed, consumed + window)`, so the window, not the file size,
//!   bounds memory.
//! * [`FollowReader`]: `--keep-archive`. The archive is written to its part
//!   file as usual, and the extractor reads that file up to the contiguous
//!   downloaded prefix, waiting at the edge.
//!
//! Both report the extractor's position in `Progress::consumed`.

use crate::control::Control;
use crate::download::Msg;
use crate::hash::{HashAlgo, Hasher};
use crate::pool::{AlignedBuf, BufferPool};
use crate::progress::Progress;
use crate::rangeset::RangeSet;
use crossbeam_channel::{Receiver, RecvTimeoutError};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, Read};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

fn source_failed(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, msg.to_string())
}

pub(crate) struct Reassembler<'a> {
    rx: Receiver<Msg>,
    pool: BufferPool,
    pending: BTreeMap<u64, (AlignedBuf, usize)>,
    cur: Option<(AlignedBuf, usize, usize)>, // (buf, len, read position)
    next: u64,
    total: Option<u64>,
    hasher: Option<Hasher>,
    /// Receives the digest once the last byte has been consumed.
    digest: Option<&'a Mutex<Option<Vec<u8>>>>,
    progress: &'a Progress,
    control: &'a Control,
}

impl<'a> Reassembler<'a> {
    pub fn new(
        rx: Receiver<Msg>,
        pool: BufferPool,
        total: Option<u64>,
        hash: Option<HashAlgo>,
        progress: &'a Progress,
        control: &'a Control,
    ) -> Self {
        progress.consumed.store(0, Relaxed);
        Self {
            rx,
            pool,
            pending: BTreeMap::new(),
            cur: None,
            next: 0,
            total,
            hasher: hash.map(Hasher::new),
            digest: None,
            progress,
            control,
        }
    }

    /// Publish the digest into `cell` when the stream ends.
    pub fn digest_into(mut self, cell: &'a Mutex<Option<Vec<u8>>>) -> Self {
        self.digest = Some(cell);
        self
    }

    /// Digest of everything consumed, and the byte count.
    #[cfg(test)]
    pub fn finish(mut self) -> (Option<Vec<u8>>, u64) {
        (self.hasher.take().map(|h| h.finalize()), self.next)
    }

    fn at_eof(&mut self) {
        if let Some(cell) = self.digest
            && let Some(h) = self.hasher.take()
        {
            *cell.lock().unwrap() = Some(h.finalize());
        }
    }

    fn take_pending(&mut self) -> bool {
        if let Some((buf, len)) = self.pending.remove(&self.next) {
            self.cur = Some((buf, len, 0));
            return true;
        }
        false
    }
}

impl BufRead for Reassembler<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.cur.as_ref().is_some_and(|(_, len, pos)| pos >= len) {
            let (buf, _, _) = self.cur.take().unwrap();
            self.pool.put(buf);
        }
        while self.cur.is_none() {
            if self.take_pending() {
                break;
            }
            if self.total.is_some_and(|t| self.next >= t) {
                self.at_eof();
                return Ok(&[]);
            }
            match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Msg::Data { offset, len, buf }) => {
                    if offset == self.next {
                        self.cur = Some((buf, len, 0));
                    } else if offset > self.next {
                        self.pending.insert(offset, (buf, len));
                    } else {
                        self.pool.put(buf); // already delivered (can't happen normally)
                    }
                }
                Ok(Msg::Reset) => {
                    if self.next > 0 {
                        return Err(source_failed(
                            "the server restarted the download from the beginning, which a streaming extraction can't follow",
                        ));
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.control.stopped().is_some() {
                        return Err(source_failed("stopped"));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // Download finished (or failed). Unknown size: EOF here.
                    if self.total.is_some_and(|t| self.next < t) {
                        return Err(source_failed("the download stopped before the end"));
                    }
                    self.at_eof();
                    return Ok(&[]);
                }
            }
        }
        let (buf, len, pos) = self.cur.as_ref().unwrap();
        Ok(&buf[*pos..*len])
    }

    fn consume(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        let (buf, _, pos) = self.cur.as_mut().expect("consume without fill_buf");
        if let Some(h) = &mut self.hasher {
            h.update(&buf[*pos..*pos + n]);
        }
        *pos += n;
        self.next += n as u64;
        self.progress.consumed.store(self.next, Relaxed);
    }
}

impl Read for Reassembler<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = {
            let b = self.fill_buf()?;
            let n = b.len().min(out.len());
            out[..n].copy_from_slice(&b[..n]);
            n
        };
        self.consume(n);
        Ok(n)
    }
}

impl Drop for Reassembler<'_> {
    fn drop(&mut self) {
        if let Some((b, _, _)) = self.cur.take() {
            self.pool.put(b);
        }
        for (_, (b, _)) in std::mem::take(&mut self.pending) {
            self.pool.put(b);
        }
    }
}

/// Reads the part file while it is being downloaded.
pub(crate) struct FollowReader<'a> {
    file: File,
    pos: u64,
    buf: Vec<u8>,
    start: usize,
    end: usize,
    written: &'a Mutex<RangeSet>,
    /// Set when the download side has finished (successfully or not).
    pub done: &'a AtomicBool,
    total: Option<u64>,
    progress: &'a Progress,
    control: &'a Control,
}

impl<'a> FollowReader<'a> {
    pub fn new(
        file: File,
        written: &'a Mutex<RangeSet>,
        done: &'a AtomicBool,
        total: Option<u64>,
        progress: &'a Progress,
        control: &'a Control,
    ) -> Self {
        progress.consumed.store(0, Relaxed);
        Self {
            file,
            pos: 0,
            buf: vec![0u8; 1 << 20],
            start: 0,
            end: 0,
            written,
            done,
            total,
            progress,
            control,
        }
    }
}

impl BufRead for FollowReader<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.start >= self.end {
            if self.total.is_some_and(|t| self.pos >= t) {
                return Ok(&[]);
            }
            let avail = self.written.lock().unwrap().contiguous_end(self.pos);
            if avail > self.pos {
                let n = ((avail - self.pos) as usize).min(self.buf.len());
                let k = read_at(&self.file, &mut self.buf[..n], self.pos)?;
                if k == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "part file shorter than recorded",
                    ));
                }
                self.start = 0;
                self.end = k;
                break;
            }
            if self.done.load(Relaxed) {
                // Re-check after `done` (the final write may have just landed).
                if self.written.lock().unwrap().contiguous_end(self.pos) > self.pos {
                    continue;
                }
                if self.total.is_none() {
                    return Ok(&[]);
                }
                return Err(source_failed("the download stopped before the end"));
            }
            if self.control.stopped().is_some() {
                return Err(source_failed("stopped"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(&self.buf[self.start..self.end])
    }

    fn consume(&mut self, n: usize) {
        self.start += n;
        self.pos += n as u64;
        self.progress.consumed.store(self.pos, Relaxed);
    }
}

impl Read for FollowReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = {
            let b = self.fill_buf()?;
            let n = b.len().min(out.len());
            out[..n].copy_from_slice(&b[..n]);
            n
        };
        self.consume(n);
        Ok(n)
    }
}

fn read_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(f, buf, off);
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(f, buf, off);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;

    #[test]
    fn reassembles_out_of_order_buffers_and_hashes_in_order() {
        let data: Vec<u8> = (0..40_000u32).map(|i| (i % 253) as u8).collect();
        let pool = BufferPool::new(4096, 32);
        let control = Control::new();
        let progress = Progress::default();
        let (tx, rx) = bounded(32);
        // Send 4 KiB pieces in a scrambled order from another thread.
        let mut order: Vec<usize> = (0..10).collect();
        order.swap(0, 7);
        order.swap(2, 9);
        let (pool2, data2) = (pool.clone(), data.clone());
        let sender = std::thread::spawn(move || {
            let c = Control::new();
            for i in order {
                let off = i * 4096;
                let len = (data2.len() - off).min(4096);
                let mut b = pool2.get(&c).unwrap();
                b[..len].copy_from_slice(&data2[off..off + len]);
                tx.send(Msg::Data {
                    offset: off as u64,
                    len,
                    buf: b,
                })
                .unwrap();
            }
        });
        let mut r = Reassembler::new(
            rx,
            pool,
            Some(data.len() as u64),
            Some(HashAlgo::Sha256),
            &progress,
            &control,
        );
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        sender.join().unwrap();
        assert_eq!(out, data);
        let (digest, n) = r.finish();
        let mut h = Hasher::new(HashAlgo::Sha256);
        h.update(&data);
        assert_eq!(digest.unwrap(), h.finalize());
        assert_eq!(n, data.len() as u64);
    }

    #[test]
    fn early_end_is_a_source_error() {
        let pool = BufferPool::new(4096, 4);
        let control = Control::new();
        let progress = Progress::default();
        let (tx, rx) = bounded(4);
        drop(tx);
        let mut r = Reassembler::new(rx, pool, Some(100), None, &progress, &control);
        let e = r.fill_buf().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    }
}
