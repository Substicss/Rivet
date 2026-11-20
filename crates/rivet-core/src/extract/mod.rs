//! Streaming extraction. Every format reads its input strictly front to
//! back from a `BufRead`, so the same code extracts from a local file, from a
//! download as it arrives (the reassembler), or from a file still being
//! downloaded.
//!
//! Formats: zip (stored / deflate / zstd / xz entries), tar, tar.gz, tar.xz,
//! tar.zst, single .gz / .xz / .zst files, and disc images (.iso, read
//! front to back too: see [`iso`]). 7z needs random access and is handled
//! separately.

pub mod cp437;
pub mod folder;
pub mod iso;
pub mod list;
pub mod out;
pub mod path;
pub mod sevenz;
mod tar;
mod zip;

pub use crate::route::layout::EntryInfo;
pub use list::{from_central_directory, list_file};
pub use zip::{CdEntry, read_central_directory, read_central_directory_at};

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
    /// A disc image (ISO 9660 / UDF). Needs [`iso::SNIFF_LEN`] bytes to tell.
    Iso,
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
    } else if iso::is_iso(head) {
        Format::Iso
    } else {
        Format::Raw
    }
}

/// Install normally, or check an existing install against the archive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Check {
    #[default]
    Off,
    /// Report missing and changed files; write nothing.
    Verify,
    /// Rewrite missing and changed files only.
    Repair,
}

#[derive(Clone, Debug)]
pub struct ExtractOptions {
    pub overwrite: Overwrite,
    /// Verify or repair an existing install instead of installing.
    pub check: Check,
    /// Parallel output writers (file create/close dominate small files).
    pub writers: usize,
    /// Append-only log of finished files, for resuming an interrupted job.
    pub log_path: Option<PathBuf>,
    /// Identifies the archive version (size + ETag). A log written for a
    /// different version is not trusted for skipping.
    pub tag: Option<String>,
    /// Routing rules (`--route`), in order; first match wins.
    pub rules: Vec<crate::route::Rule>,
    /// Component picker (`--include` / `--exclude`).
    pub select: crate::route::Selection,
    /// Junctions for whole-folder rules (`--link`).
    pub link: bool,
    /// Live resource limits (disk write cap, threads, I/O priority).
    pub limits: std::sync::Arc<crate::limits::Limits>,
}

impl ExtractOptions {
    pub fn router(&self, dest: &Path) -> crate::route::Router {
        crate::route::Router {
            dest: dest.to_path_buf(),
            rules: self.rules.clone(),
            select: self.select.clone(),
            link: self.link,
        }
    }
}

pub fn slash(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            overwrite: Overwrite::Fail,
            check: Check::Off,
            writers: 4,
            log_path: None,
            tag: None,
            rules: Vec::new(),
            select: Default::default(),
            link: false,
            limits: Default::default(),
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

/// Read and discard `n` bytes.
pub(crate) fn discard<R: BufRead + ?Sized>(r: &mut R, mut n: u64) -> io::Result<()> {
    while n > 0 {
        let avail = r.fill_buf()?.len();
        if avail == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the archive ends early",
            ));
        }
        let k = (avail as u64).min(n) as usize;
        r.consume(k);
        n -= k as u64;
    }
    Ok(())
}

/// An in-order byte source that may be able to skip forward without reading
/// (e.g. the download reassembler jumps over ranges it never fetched).
pub trait Source: BufRead {
    fn skip_forward(&mut self, n: u64) -> io::Result<()> {
        discard(self, n)
    }
    /// Consume everything that is left.
    fn skip_to_end(&mut self) -> io::Result<()> {
        loop {
            let n = self.fill_buf()?.len();
            if n == 0 {
                return Ok(());
            }
            self.consume(n);
        }
    }
}

impl<R: Read> Source for BufReader<R> {}
impl<T: AsRef<[u8]>> Source for Cursor<T> {}

/// The first bytes of a stream (already read for format detection) followed
/// by the rest of it.
pub(crate) struct Peeked<'a> {
    pub head: Vec<u8>,
    pub pos: usize,
    pub inner: &'a mut dyn Source,
}

impl Read for Peeked<'_> {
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

impl BufRead for Peeked<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos < self.head.len() {
            return Ok(&self.head[self.pos..]);
        }
        self.inner.fill_buf()
    }
    fn consume(&mut self, n: usize) {
        if self.pos < self.head.len() {
            self.pos += n;
        } else {
            self.inner.consume(n);
        }
    }
}

impl Source for Peeked<'_> {
    fn skip_forward(&mut self, n: u64) -> io::Result<()> {
        let h = ((self.head.len() - self.pos) as u64).min(n);
        self.pos += h as usize;
        self.inner.skip_forward(n - h)
    }
    fn skip_to_end(&mut self) -> io::Result<()> {
        self.pos = self.head.len();
        self.inner.skip_to_end()
    }
}

/// Counts bytes consumed, so zip offsets can be checked against the stream.
pub(crate) struct Counted<'r> {
    inner: &'r mut dyn Source,
    pub pos: u64,
}

impl<'r> Counted<'r> {
    pub fn new(inner: &'r mut dyn Source) -> Self {
        Self { inner, pos: 0 }
    }

    /// Skip `n` bytes (without reading them if the source can).
    pub fn skip(&mut self, n: u64) -> Result<()> {
        self.inner.skip_forward(n).map_err(io_err)?;
        self.pos += n;
        Ok(())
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

fn drain(r: &mut Counted) -> Result<()> {
    r.inner.skip_to_end().map_err(io_err)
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
    input: &mut dyn Source,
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
        opts.router(dest),
        opts.overwrite,
        opts.writers.min(opts.limits.thread_budget()),
        opts.log_path.clone(),
        opts.tag.clone(),
        opts.limits.clone(),
        control,
        progress,
    )?;
    sink.set_check(opts.check);
    if let Some(cd) = cd {
        let names: Vec<(String, u64)> = cd
            .iter()
            .filter(|e| !e.dir)
            .filter_map(|e| {
                path::safe_path(&e.name)
                    .ok()
                    .flatten()
                    .map(|p| (slash(&p.rel), e.usize))
            })
            .collect();
        sink.prefill(names.iter().map(|(n, s)| (n.as_str(), *s)));
    }
    let mut warn = Vec::new();
    match run(
        input,
        name_hint,
        cd,
        &mut sink,
        &mut warn,
        opts.limits.thread_budget(),
    )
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
    input: &mut dyn Source,
    name_hint: &str,
    cd: Option<&[CdEntry]>,
    sink: &mut OutputSink,
    warn: &mut Warnings,
    threads: usize,
) -> Result<String> {
    // A known central directory means zip, even if something (a
    // self-extractor stub) precedes the first entry. Don't read ahead then:
    // when files are picked, the first bytes may never be downloaded.
    let head = if cd.is_some() {
        Vec::new()
    } else {
        let mut h = take_head(input, 512).map_err(io_err)?;
        if h.len() == 512 && sniff(&h) == Format::Raw {
            // A disc image is only recognisable 32 KiB in.
            h.extend(take_head(input, iso::SNIFF_LEN - 512).map_err(io_err)?);
        }
        h
    };
    let format = if cd.is_some() {
        Format::Zip
    } else {
        sniff(&head)
    };
    let mut peeked = Peeked {
        head,
        pos: 0,
        inner: input,
    };
    let mut c = Counted::new(&mut peeked);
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
                .threads(threads.clamp(1, 8) as u32)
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
        Format::Iso => iso::extract_stream(&mut c, Vec::new(), sink, warn)?,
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
    let mut peeked = Peeked {
        head,
        pos: 0,
        inner: &mut br,
    };
    let mut c = Counted::new(&mut peeked);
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

/// Check an install against a zip's central directory: every selected
/// file's size and CRC-32. Returns the paths that are fine (lower-case, as
/// [`crate::route::Selection::skip`] wants them) and the report.
pub fn zip_check(
    cd: &[CdEntry],
    router: &crate::route::Router,
    progress: &Progress,
) -> (std::collections::HashSet<String>, out::SinkStats) {
    let mut ok = std::collections::HashSet::new();
    let mut st = out::SinkStats::default();
    progress.set_stage(Stage::Verifying);
    let mut buf = vec![0u8; 1 << 20];
    for e in cd.iter().filter(|e| !e.dir && !e.symlink) {
        let Some(sp) = path::safe_path(&e.name).ok().flatten() else {
            continue;
        };
        let name = slash(&sp.rel);
        let Some(full) = router.place(&name).full() else {
            continue; // not selected
        };
        let good = match std::fs::File::open(&full) {
            Err(_) => {
                st.missing.push(name);
                continue;
            }
            Ok(mut f) => {
                let same_len = f.metadata().is_ok_and(|m| m.len() == e.usize);
                same_len && {
                    let mut h = crc32fast::Hasher::new();
                    let mut read_ok = true;
                    loop {
                        match f.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                h.update(&buf[..n]);
                                progress
                                    .verified
                                    .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                            }
                            Err(_) => {
                                read_ok = false;
                                break;
                            }
                        }
                    }
                    read_ok && h.finalize() == e.crc
                }
            }
        };
        if good {
            st.checked_ok += 1;
            st.entries.push((full, e.usize));
            ok.insert(name.to_lowercase());
        } else {
            st.changed.push(name);
        }
    }
    (ok, st)
}

/// Extract a local archive file. Zips get their central directory read
/// first (random access is free locally). 7z goes through [`sevenz`]. A
/// folder is copied ([`folder`]).
pub fn extract_file(
    archive: &Path,
    dest: &Path,
    opts: &ExtractOptions,
    progress: &Progress,
    control: &Control,
) -> Result<ExtractReport> {
    if archive.is_dir() {
        return folder::extract_folder(archive, dest, opts, progress, control);
    }
    let open_err = |e| Error::disk(format!("Couldn't open {}", archive.display()), e);
    let f = std::fs::File::open(archive).map_err(open_err)?;
    let total = f.metadata().map_err(open_err)?.len();
    let mut head = vec![0u8; iso::SNIFF_LEN];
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
    if sniff(&head[..n]) == Format::Iso {
        return iso::extract_file(archive, dest, opts, progress, control);
    }
    let cd = match sniff(&head[..n]) {
        Format::Zip => Some(read_central_directory(total, &mut ra).map_err(|m| damaged(&m))?),
        // Unrecognised start: maybe a zip behind a self-extractor stub.
        Format::Raw => read_central_directory(total, &mut ra).ok(),
        _ => None,
    };
    if opts.check != Check::Off
        && let Some(cd) = &cd
    {
        // Check against the zip's index (sizes and CRCs): nothing to unpack
        // unless something is missing or changed.
        let (ok, pre) = zip_check(cd, &opts.router(dest), progress);
        let bad = pre.missing.len() + pre.changed.len();
        if opts.check == Check::Verify || bad == 0 {
            return Ok(ExtractReport {
                format: "zip".into(),
                stats: pre,
                warnings: Vec::new(),
            });
        }
        let mut fix = opts.clone();
        fix.check = Check::Off;
        fix.overwrite = Overwrite::Replace;
        let mut skip = (*fix.select.skip).clone();
        skip.extend(ok);
        fix.select.skip = std::sync::Arc::new(skip);
        let mut rep = extract_file(archive, dest, &fix, progress, control)?;
        rep.stats.repaired = rep.stats.files;
        rep.stats.checked_ok = pre.checked_ok;
        rep.stats.missing = pre.missing;
        rep.stats.changed = pre.changed;
        return Ok(rep);
    }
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

impl<R: BufRead> Source for ProgressBuf<'_, R> {}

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
