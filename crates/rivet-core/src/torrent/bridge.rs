//! A blocking reader over a torrent file that is still downloading, so the
//! normal (synchronous) extractors can consume it in place. librqbit fetches
//! the pieces just ahead of the read position first.

use crate::control::Control;
use crate::extract::Source;
use crate::progress::Progress;
use librqbit::ManagedTorrent;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// How often a blocked read checks whether the job was stopped.
const POLL: Duration = Duration::from_millis(250);

/// librqbit's file stream (its type isn't exported by name).
trait FileStream: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin + Send {}

impl<T: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin + Send> FileStream for T {}

pub(crate) struct StreamReader<'c> {
    rt: tokio::runtime::Handle,
    s: Box<dyn FileStream>,
    len: u64,
    control: &'c Control,
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "stopped")
}

impl<'c> StreamReader<'c> {
    pub fn open(
        rt: tokio::runtime::Handle,
        torrent: Arc<ManagedTorrent>,
        file_id: usize,
        len: u64,
        control: &'c Control,
    ) -> io::Result<Self> {
        let s = rt
            .block_on(torrent.stream(file_id))
            .map_err(|e| io::Error::other(format!("{e:#}")))?;
        Ok(Self {
            rt,
            s: Box::new(s),
            len,
            control,
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    /// Read up to `len` bytes at `off` (for the zip central directory).
    pub fn read_at(&mut self, off: u64, len: usize) -> io::Result<Vec<u8>> {
        self.seek(SeekFrom::Start(off))?;
        let mut v = vec![0u8; len];
        let mut got = 0;
        while got < len {
            let n = self.read(&mut v[got..])?;
            if n == 0 {
                break;
            }
            got += n;
        }
        v.truncate(got);
        Ok(v)
    }
}

impl Read for StreamReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Self { rt, s, control, .. } = self;
        loop {
            if control.stopped().is_some() {
                return Err(stopped());
            }
            // Reading a FileStream is cancel safe: a timed-out attempt
            // loses nothing.
            if let Ok(r) = rt.block_on(async { tokio::time::timeout(POLL, s.read(buf)).await }) {
                return r;
            }
        }
    }
}

impl Seek for StreamReader<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        // Seeking only moves the position; it never waits for data.
        self.rt.block_on(self.s.seek(pos))
    }
}

/// Buffered, counting [`Source`] over a [`StreamReader`].
pub(crate) struct StreamSource<'c, 'p> {
    pub inner: BufReader<StreamReader<'c>>,
    pub progress: &'p Progress,
    pub pos: u64,
}

impl Read for StreamSource<'_, '_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(out)?;
        self.pos += n as u64;
        self.progress.consumed.store(self.pos, Relaxed);
        Ok(n)
    }
}

impl BufRead for StreamSource<'_, '_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }
    fn consume(&mut self, n: usize) {
        self.inner.consume(n);
        self.pos += n as u64;
        self.progress.consumed.store(self.pos, Relaxed);
    }
}

impl Source for StreamSource<'_, '_> {}
