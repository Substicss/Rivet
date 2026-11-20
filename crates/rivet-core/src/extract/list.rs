//! List an archive's entries without extracting (for the layout preview).

use super::path::safe_path;
use super::{CdEntry, Counted, Format, read_central_directory, slash, sniff, tar};
use crate::error::{Error, ErrorKind, Result};
use crate::route::layout::EntryInfo;
use std::io::{BufReader, Read};
use std::path::Path;

fn norm(name: &str) -> Option<String> {
    safe_path(name).ok().flatten().map(|p| slash(&p.rel))
}

pub fn from_central_directory(cd: &[CdEntry]) -> Vec<EntryInfo> {
    cd.iter()
        .filter(|e| !e.symlink)
        .filter_map(|e| {
            norm(&e.name).map(|path| EntryInfo {
                path,
                size: e.usize,
                dir: e.dir,
            })
        })
        .collect()
}

/// Entries of a local archive. Compressed tars are decompressed to read their
/// headers (data is skipped, nothing is written). Not an archive: one entry.
pub fn list_file(archive: &Path) -> Result<Vec<EntryInfo>> {
    if archive.is_dir() {
        return super::folder::list(archive);
    }
    let open_err = |e| Error::disk(format!("Couldn't open {}", archive.display()), e);
    let f = std::fs::File::open(archive).map_err(open_err)?;
    let total = f.metadata().map_err(open_err)?.len();
    let mut head = vec![0u8; super::iso::SNIFF_LEN];
    let n = super::read_at(&f, &mut head, 0).unwrap_or(0);
    let mut ra = |off: u64, len: usize| {
        let mut v = vec![0u8; len];
        let k = super::read_at(&f, &mut v, off)?;
        v.truncate(k);
        Ok(v)
    };
    let fmt = sniff(&head[..n]);
    if fmt == Format::Zip || fmt == Format::Raw {
        if let Ok(cd) = read_central_directory(total, &mut ra) {
            return Ok(from_central_directory(&cd));
        }
        if fmt == Format::Zip {
            return Err(super::damaged("couldn't read the zip's central directory"));
        }
    }
    if fmt == Format::Iso {
        let mut f = f;
        return super::iso::list(&mut f);
    }
    if fmt == Format::SevenZ {
        let ar = sevenz_rust2::ArchiveReader::new(
            std::io::BufReader::new(f),
            sevenz_rust2::Password::empty(),
        )
        .map_err(|e| {
            Error::new(
                ErrorKind::Integrity,
                format!("Couldn't read the 7z index: {e}"),
            )
        })?;
        return Ok(ar
            .archive()
            .files
            .iter()
            .filter(|e| !e.is_anti_item)
            .filter_map(|e| {
                norm(&e.name).map(|path| EntryInfo {
                    path,
                    size: e.size,
                    dir: e.is_directory,
                })
            })
            .collect());
    }
    let mut f = f;
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(0)).map_err(open_err)?;
    let name = archive
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut br = BufReader::with_capacity(1 << 20, f);
    match fmt {
        Format::Tar => list_tar(&mut br),
        Format::Gzip => inner(flate2::bufread::MultiGzDecoder::new(br), &name, total),
        Format::Xz => inner(liblzma::bufread::XzDecoder::new(br), &name, total),
        Format::Zstd => inner(
            zstd::stream::read::Decoder::with_buffer(br).map_err(super::io_err)?,
            &name,
            total,
        ),
        _ => Ok(vec![EntryInfo {
            path: crate::names::sanitize_file_name(&name),
            size: total,
            dir: false,
        }]),
    }
}

fn inner(dec: impl Read, name: &str, _total: u64) -> Result<Vec<EntryInfo>> {
    let mut br = BufReader::with_capacity(256 * 1024, dec);
    let head = super::take_head(&mut br, 512).map_err(super::io_err)?;
    if sniff(&head) == Format::Tar {
        return list_tar(&mut super::Peeked {
            head,
            pos: 0,
            inner: &mut br,
        });
    }
    // A single compressed file: its size is only known by decompressing.
    let mut size = head.len() as u64;
    size += std::io::copy(&mut br, &mut std::io::sink()).map_err(super::io_err)?;
    let lower = name.to_ascii_lowercase();
    let stem = [".gz", ".xz", ".zst", ".zstd"]
        .iter()
        .find_map(|e| lower.strip_suffix(e).map(|s| name[..s.len()].to_string()))
        .unwrap_or_else(|| format!("{name}.out"));
    Ok(vec![EntryInfo {
        path: crate::names::sanitize_file_name(&stem),
        size,
        dir: false,
    }])
}

fn list_tar(r: &mut dyn super::Source) -> Result<Vec<EntryInfo>> {
    let mut c = Counted::new(r);
    tar::list(&mut c)
}
