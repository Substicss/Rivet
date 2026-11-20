//! 7z extraction. A 7z archive keeps its index at the end, so it needs random
//! access: a local file, the downloaded part file, or a download read through
//! byte ranges (see `RangedReader` in `download.rs`). Entries go through the
//! same output sink as every other format, with the same path safety,
//! overwrite policy, rollback and resume log. CRCs are verified by the decoder.

use super::out::OutputSink;
use super::path::safe_path;
use super::{ExtractOptions, ExtractReport, Warnings};
use crate::control::{Control, StopReason};
use crate::error::{Error, ErrorKind, Result};
use crate::progress::{Progress, Stage};
use sevenz_rust2::{ArchiveEntry, ArchiveReader, Password};
use std::io::{BufReader, Read, Seek};
use std::path::Path;

fn seven_err(e: sevenz_rust2::Error) -> Error {
    use sevenz_rust2::Error as E;
    match e {
        E::PasswordRequired | E::MaybeBadPassword(_) => Error::new(
            ErrorKind::Usage,
            "This 7z archive is encrypted; password-protected archives aren't supported",
        ),
        E::UnsupportedCompressionMethod(m) => Error::new(
            ErrorKind::Usage,
            format!("This 7z archive uses an unsupported compression method ({m})"),
        ),
        E::Unsupported(m) => Error::new(ErrorKind::Usage, format!("Unsupported 7z feature: {m}")),
        E::ChecksumVerificationFailed | E::NextHeaderCrcMismatch => Error::new(
            ErrorKind::Integrity,
            "The archive is damaged: a 7z checksum doesn't match",
        ),
        other => Error::new(
            ErrorKind::Integrity,
            format!("The archive is damaged or unreadable: {other}"),
        ),
    }
}

fn entry(
    e: &ArchiveEntry,
    r: &mut dyn Read,
    sink: &mut OutputSink,
    warn: &mut Warnings,
) -> Result<()> {
    if e.is_anti_item {
        return Ok(());
    }
    let sp = safe_path(&e.name).map_err(|m| {
        Error::new(
            ErrorKind::Integrity,
            format!("Refusing to extract: unsafe path in the archive: {m}"),
        )
    })?;
    let Some(sp) = sp else { return Ok(()) };
    if let Some(n) = &sp.note {
        warn.push(n.clone());
    }
    if e.is_directory {
        return sink.mkdir(&sp.rel, &sp.key);
    }
    let mtime = e
        .has_last_modified_date
        .then(|| std::time::SystemTime::from(e.last_modified_date));
    sink.begin_file(&sp.rel, &sp.key, Some(e.size), mtime)?;
    while sink.fill_from(r, u64::MAX, None).map_err(super::io_err)? > 0 {}
    sink.end_file()?;
    Ok(())
}

pub fn extract_7z(
    archive: &Path,
    dest: &Path,
    opts: &ExtractOptions,
    progress: &Progress,
    control: &Control,
) -> Result<ExtractReport> {
    let f = std::fs::File::open(archive)
        .map_err(|e| Error::disk(format!("Couldn't open {}", archive.display()), e))?;
    extract_7z_from(BufReader::with_capacity(1 << 20, f), dest, opts, progress, control)
}

/// Entries of a 7z archive (reads only its index).
pub fn list_from<R: Read + Seek>(r: R) -> Result<Vec<super::EntryInfo>> {
    let ar = ArchiveReader::new(r, Password::empty()).map_err(seven_err)?;
    Ok(ar
        .archive()
        .files
        .iter()
        .filter(|e| !e.is_anti_item)
        .filter_map(|e| {
            safe_path(&e.name).ok().flatten().map(|p| super::EntryInfo {
                path: super::slash(&p.rel),
                size: e.size,
                dir: e.is_directory,
            })
        })
        .collect())
}

/// Extract a 7z archive from any seekable reader.
pub fn extract_7z_from<R: Read + Seek>(
    reader: R,
    dest: &Path,
    opts: &ExtractOptions,
    progress: &Progress,
    control: &Control,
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
    let mut warn = Vec::new();
    let result = (|| -> Result<()> {
        let mut ar = ArchiveReader::new(reader, Password::empty()).map_err(seven_err)?;
        let names: Vec<(String, u64)> = ar
            .archive()
            .files
            .iter()
            .filter(|e| !e.is_directory)
            .filter_map(|e| {
                safe_path(&e.name)
                    .ok()
                    .flatten()
                    .map(|p| (super::slash(&p.rel), e.size))
            })
            .collect();
        sink.check_space(names.iter().map(|(n, s)| (n.as_str(), *s)))?;
        sink.prefill(names.iter().map(|(n, s)| (n.as_str(), *s)));
        let mut failure: Option<Error> = None;
        let r = ar.for_each_entries(|e, r| match entry(e, r, &mut sink, &mut warn) {
            Ok(()) => Ok(true),
            Err(err) => {
                failure = Some(err);
                Err(sevenz_rust2::Error::Other("stopped".into()))
            }
        });
        if let Some(e) = failure {
            return Err(e);
        }
        r.map_err(seven_err)?;
        sink.wait_written()
    })();
    match result {
        Ok(()) => Ok(ExtractReport {
            format: "7z".into(),
            stats: sink.finish()?,
            warnings: warn,
        }),
        Err(e) => {
            match control.stopped() {
                Some(StopReason::Interrupt) => sink.suspend(),
                _ => sink.rollback(),
            }
            match control.stopped() {
                Some(r) => Err(crate::download::stopped_error(r)),
                None => Err(e),
            }
        }
    }
}
