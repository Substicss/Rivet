//! Streaming extraction. Every format reads its input strictly front to
//! back from a `BufRead`, so the same code extracts from a local file, from a
//! download as it arrives (the reassembler), or from a file still being
//! downloaded.
//!
//! Formats: zip (stored / deflate / zstd / xz entries), tar, tar.gz, tar.xz,
//! tar.zst, and single .gz / .xz / .zst files. 7z needs random access and is
//! handled separately.

pub mod cp437;
pub mod out;
pub mod path;
pub mod sevenz;
mod tar;
mod zip;

pub use zip::{CdEntry, read_central_directory};

use crate::control::{Control, StopReason};
use crate::download::Overwrite;
use crate::error::{Error, ErrorKind, Result};
use crate::progress::{Progress, Stage};
use out::{OutputSink, SinkStats};
use std::io::{self, BufRead, BufReader, Cursor, Read};
use std::path::{Path, PathBuf};

pub type Warnings = Vec<String>;

/// Archive formats recognised by their first bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Zip,
    Tar,
    Gzip,
    Xz,
    Zstd,
    SevenZ,
    /// Not an archive: saved as one file.
    Raw,
}

pub fn sniff(head: &[u8]) -> Format {
    let starts = |m: &[u8]| head.len() >= m.len() && &head[..m.len()] == m;
    if starts(b"PK\x03\x04") || starts(b"PK\x05\x06") || starts(b"PK\x07\x08") {
        Format::Zip
    } else if starts(&[0x1f, 0x8b]) {
        Format::Gzip
    } else if starts(&[0xFD, b'7', b'z', b'X', b'Z', 0]) {
        Format::Xz
    } else if starts(&[0x28, 0xB5, 0x2F, 0xFD]) {
        Format::Zstd
    } else if starts(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C]) {
        Format::SevenZ
    } else if head.len() >= 263 && &head[257..262] == b"ustar" {
        Format::Tar
    } else {
        Format::Raw
    }
}

#[derive(Clone, Debug)]
pub struct ExtractOptions {
    pub overwrite: Overwrite,
    /// Parallel output writers (file create/close dominate small files).
    pub writers: usize,
    /// Append-only log of finished files, for resuming an interrupted job.
    pub log_path: Option<PathBuf>,
    /// Identifies the archive version (size + ETag). A log written for a
    /// different version is not trusted for skipping.
    pub tag: Option<String>,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            overwrite: Overwrite::Fail,
            writers: 4,
            log_path: None,
            tag: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExtractReport {
    /// e.g. "zip", "tar.xz".
    pub format: String,
    pub stats: SinkStats,
    pub warnings: Vec<String>,
}

/// Counts bytes consumed, so zip offsets can be checked against the stream.
pub(crate) struct Counted<'r> {
    inner: &'r mut dyn BufRead,
    pub pos: u64,
}

impl<'r> Counted<'r> {
    pub fn new(inner: &'r mut dyn BufRead) -> Self {
        Self { inner, pos: 0 }
    }
}

impl Read for Counted<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = {
            let b = self.inner.fill_buf()?;
            let n = b.len().min(out.len());
            out[..n].copy_from_slice(&b[..n]);
            n
        };
        self.inner.consume(n);
        self.pos += n as u64;
        Ok(n)
    }
}

impl BufRead for Counted<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }
    fn consume(&mut self, n: usize) {
        self.inner.consume(n);
        self.pos += n as u64;
    }
}

pub(crate) fn damaged(msg: &str) -> Error {
    Error::new(
        ErrorKind::Integrity,
        format!("The archive is damaged: {msg}"),
    )
}

/// Map an I/O error from reading/decoding the archive.
pub(crate) fn io_err(e: io::Error) -> Error {
    match e.kind() {
        // The source (download) failed: resumable, not the archive's fault.
        io::ErrorKind::NotConnected => Error::io(ErrorKind::Network, "The download stopped", e),
        io::ErrorKind::Interrupted => Error::new(ErrorKind::Interrupted, "Stopped"),
        io::ErrorKind::UnexpectedEof => Error::io(
            ErrorKind::Integrity,
            "The archive is damaged: it ends early (truncated)",
            e,
        ),
        _ => Error::io(
            ErrorKind::Integrity,
            "The archive is damaged or uses an unsupported feature",
            e,
        ),
    }
}

/// Read and consume up to `n` bytes (fewer only at EOF).
fn take_head(r: &mut dyn BufRead, n: usize) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(n);
    while head.len() < n {
        let b = r.fill_buf()?;
        if b.is_empty() {
            break;
        }
        let k = b.len().min(n - head.len());
        head.extend_from_slice(&b[..k]);
        r.consume(k);
    }
    Ok(head)
}

fn drain(r: &mut dyn BufRead) -> Result<()> {
    loop {
        let n = r.fill_buf().map_err(io_err)?.len();
        if n == 0 {
            return Ok(());
        }
        r.consume(n);
    }
}

/// Extract everything readable from `input` into `dest`.
///
/// `cd` is the zip central directory when known (lets entries with
/// trailing size records stream and checks overwrite/space up front).
/// On a damaged archive or cancel, everything this job wrote is removed.
/// On pause or a download failure, finished files are kept and recorded
/// in the resume log. `before_commit` runs after the last byte is read and
/// before replacements are moved into place (e.g. the archive hash check);
/// an error there rolls everything back.
#[allow(clippy::too_many_arguments)]
pub fn extract_from(
    input: &mut dyn BufRead,
    name_hint: &str,
    cd: Option<&[CdEntry]>,
    dest: &Path,
    opts: &ExtractOptions,
    progress: &Progress,
    control: &Control,
    before_commit: &dyn Fn() -> Result<()>,
) -> Result<ExtractReport> {
    progress.set_stage(Stage::Extracting);
    let mut sink = OutputSink::new(
        dest,
        opts.overwrite,
        opts.writers,
        opts.log_path.clone(),
        opts.tag.clone(),
        control,
        progress,
    )?;
    let mut warn = Vec::new();
    match run(input, name_hint, cd, &mut sink, &mut warn)
        .and_then(|f| sink.wait_written().map(|_| f))
        .and_then(|f| before_commit().map(|_| f))
    {
        Ok(format) => {
            let stats = sink.finish()?;
            Ok(ExtractReport {
                format,
                stats,
                warnings: warn,
            })
        }
        Err(e) => {
            let keep = match control.stopped() {
                Some(StopReason::Interrupt) => true,
                Some(StopReason::Cancel) => false,
                None => matches!(
                    e.kind,
                    ErrorKind::Network | ErrorKind::Http | ErrorKind::Tls | ErrorKind::Interrupted
                ),
            };
            if keep {
                sink.suspend();
            } else {
                sink.rollback();
            }
            match control.stopped() {
                Some(r) => Err(crate::download::stopped_error(r)),
                None => Err(e),
            }
        }
    }
}

fn run(
    input: &mut dyn BufRead,
    name_hint: &str,
    cd: Option<&[CdEntry]>,
    sink: &mut OutputSink,
    warn: &mut Warnings,
) -> Result<String> {
    let head = take_head(input, 512).map_err(io_err)?;
    // A known central directory means zip, even if something (a
    // self-extractor stub) precedes the first entry.
    let format = if cd.is_some() {
        Format::Zip
    } else {
        sniff(&head)
    };
    let mut chained = Cursor::new(head).chain(input);
    let mut c = Counted::new(&mut chained);
    let desc = match format {
        Format::Zip => {
            zip::extract_zip(&mut c, cd, sink, warn)?;
            "zip".to_string()
        }
        Format::Tar => {
            tar::extract_tar(&mut c, sink, warn)?;
            "tar".to_string()
        }
        Format::Gzip => {
            let d = flate2::bufread::MultiGzDecoder::new(&mut c);
            unwrap_compressed(d, "gz", name_hint, sink, warn)?
        }
        Format::Xz => {
            let stream = liblzma::stream::MtStreamBuilder::new()
                .threads(
                    std::thread::available_parallelism()
                        .map_or(1, |n| n.get())
                        .min(8) as u32,
                )
                .memlimit_threading(256 << 20)
                .memlimit_stop(u64::MAX)
                .decoder()
                .map_err(|e| damaged(&e.to_string()))?;
            let d = liblzma::bufread::XzDecoder::new_stream(&mut c, stream);
            unwrap_compressed(d, "xz", name_hint, sink, warn)?
        }
        Format::Zstd => {
            let d = zstd::stream::read::Decoder::with_buffer(&mut c).map_err(io_err)?;
            unwrap_compressed(d, "zst", name_hint, sink, warn)?
        }
        Format::SevenZ => {
            return Err(Error::new(
                ErrorKind::Usage,
                "7z archives can't be extracted from a stream (their index is at the end); use --keep-archive",
            ));
        }
        Format::Raw => {
            single_file(&mut c, name_hint, sink)?;
            "file".to_string()
        }
    };
    drain(&mut c)?;
    Ok(desc)
}

/// A compressed stream holds either a tar or a single file.
fn unwrap_compressed(
    dec: impl Read,
    outer: &str,
    name_hint: &str,
    sink: &mut OutputSink,
    warn: &mut Warnings,
) -> Result<String> {
    let mut br = BufReader::with_capacity(256 * 1024, dec);
    let head = take_head(&mut br, 512).map_err(io_err)?;
    let is_tar = sniff(&head) == Format::Tar;
    let mut chained = Cursor::new(head).chain(&mut br);
    let mut c = Counted::new(&mut chained);
    if is_tar {
        tar::extract_tar(&mut c, sink, warn)?;
        drain(&mut c)?;
        Ok(format!("tar.{outer}"))
    } else {
        let lower = name_hint.to_ascii_lowercase();
        let stem = [".gz", ".xz", ".zst", ".zstd"]
            .iter()
            .find_map(|e| {
                lower
                    .strip_suffix(e)
                    .map(|s| name_hint[..s.len()].to_string())
            })
            .unwrap_or_else(|| format!("{name_hint}.out"));
        single_file(&mut c, &stem, sink)?;
        Ok(outer.to_string())
    }
}

fn single_file(r: &mut Counted, name: &str, sink: &mut OutputSink) -> Result<()> {
    let name = crate::names::sanitize_file_name(name);
    let rel = PathBuf::from(&name);
    sink.begin_file(&rel, &name.to_lowercase(), None, None)?;
    while sink.fill_from(r, u64::MAX, None).map_err(io_err)? > 0 {}
    sink.end_file()?;
    Ok(())
}

/// Extract a local archive file. Zips get their central directory read
/// first (random access is free locally). 7z goes through [`sevenz`].
pub fn extract_file(
    archive: &Path,
    dest: &Path,
    opts: &ExtractOptions,
    progress: &Progress,
    control: &Control,
) -> Result<ExtractReport> {
    let open_err = |e| Error::disk(format!("Couldn't open {}", archive.display()), e);
    let f = std::fs::File::open(archive).map_err(open_err)?;
    let total = f.metadata().map_err(open_err)?.len();
    let mut head = [0u8; 8];
    let n = read_at(&f, &mut head, 0).unwrap_or(0);
    let name = archive
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut ra = |off: u64, len: usize| {
        let mut v = vec![0u8; len];
        let k = read_at(&f, &mut v, off)?;
        v.truncate(k);
        Ok(v)
    };
    if sniff(&head[..n]) == Format::SevenZ {
        progress
            .total
            .store(total, std::sync::atomic::Ordering::Relaxed);
        return sevenz::extract_7z(archive, dest, opts, progress, control);
    }
    let cd = match sniff(&head[..n]) {
        Format::Zip => Some(read_central_directory(total, &mut ra).map_err(|m| damaged(&m))?),
        // Unrecognised start: maybe a zip behind a self-extractor stub.
        Format::Raw => read_central_directory(total, &mut ra).ok(),
        _ => None,
    };
    progress
        .total
        .store(total, std::sync::atomic::Ordering::Relaxed);
    // Positioned reads move the file cursor on Windows: rewind before streaming.
    let mut f = f;
    io::Seek::seek(&mut f, io::SeekFrom::Start(0)).map_err(open_err)?;
    let mut br = ProgressBuf {
        inner: BufReader::with_capacity(1 << 20, f),
        progress,
        pos: 0,
    };
    extract_from(
        &mut br,
        &name,
        cd.as_deref(),
        dest,
        opts,
        progress,
        control,
        &|| Ok(()),
    )
}

/// Reports how far into a local archive extraction has read.
struct ProgressBuf<'p, R> {
    inner: R,
    progress: &'p Progress,
    pos: u64,
}

impl<R: BufRead> Read for ProgressBuf<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(out)?;
        self.pos += n as u64;
        self.progress
            .consumed
            .store(self.pos, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

impl<R: BufRead> BufRead for ProgressBuf<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }
    fn consume(&mut self, n: usize) {
        self.inner.consume(n);
        self.pos += n as u64;
        self.progress
            .consumed
            .store(self.pos, std::sync::atomic::Ordering::Relaxed);
    }
}

fn read_at(f: &std::fs::File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(f, &mut buf[got..], off + got as u64)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(f, &mut buf[got..], off + got as u64)?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_formats() {
        assert_eq!(sniff(b"PK\x03\x04rest"), Format::Zip);
        assert_eq!(sniff(&[0x1f, 0x8b, 8]), Format::Gzip);
        assert_eq!(sniff(&[0xFD, b'7', b'z', b'X', b'Z', 0, 0]), Format::Xz);
        assert_eq!(sniff(&[0x28, 0xB5, 0x2F, 0xFD]), Format::Zstd);
        assert_eq!(sniff(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C]), Format::SevenZ);
        let mut tar = vec![0u8; 512];
        tar[257..262].copy_from_slice(b"ustar");
        assert_eq!(sniff(&tar), Format::Tar);
        assert_eq!(sniff(b"hello"), Format::Raw);
        assert_eq!(sniff(b""), Format::Raw);
    }
}
