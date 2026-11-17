//! ZIP: central-directory parsing (from the tail, with ZIP64 and
//! self-extractor prefixes) and streaming extraction through local headers.
//!
//! With the central directory known (local files, or servers with byte
//! ranges), sizes and CRCs come from it, so entries written with data
//! descriptors (sizes after the data) stream fine. Without it, deflate
//! entries still work because deflate is self-terminating, but *stored*
//! entries with data descriptors can't be streamed. That is reported clearly.

use super::out::OutputSink;
use super::path::safe_path;
use super::tar::skip;
use super::{Counted, Warnings, cp437, damaged, io_err};
use crate::error::{Error, ErrorKind, Result};
use std::io::{self, BufRead, Read};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const EOCD: u32 = 0x0605_4b50;
const EOCD64: u32 = 0x0606_4b50;
const EOCD64_LOC: u32 = 0x0706_4b50;
const DESCRIPTOR: u32 = 0x0807_4b50;

#[derive(Clone, Debug)]
pub struct CdEntry {
    pub name: String,
    /// Offset of the local header from the start of the stream.
    pub offset: u64,
    pub csize: u64,
    pub usize: u64,
    pub crc: u32,
    pub method: u16,
    pub flags: u16,
    pub dir: bool,
    pub symlink: bool,
}

fn le16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn le64(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

fn decode_name(raw: &[u8], flags: u16) -> String {
    if flags & 0x0800 != 0 {
        String::from_utf8_lossy(raw).into_owned()
    } else {
        cp437::decode(raw)
    }
}

/// Iterate (id, data) pairs of an extra field.
fn extras(x: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    let mut i = 0;
    std::iter::from_fn(move || {
        if i + 4 > x.len() {
            return None;
        }
        let id = le16(x, i);
        let n = le16(x, i + 2) as usize;
        let start = i + 4;
        let end = (start + n).min(x.len());
        i = start + n;
        Some((id, &x[start..end]))
    })
}

/// Apply the ZIP64 extra (0x0001): replaces each 0xFFFFFFFF field in order.
fn zip64(x: &[u8], usize: &mut u64, csize: &mut u64, offset: Option<&mut u64>) -> bool {
    for (id, d) in extras(x) {
        if id == 0x0001 {
            let mut p = 0;
            let mut take = |v: &mut u64| {
                if *v == 0xFFFF_FFFF && p + 8 <= d.len() {
                    *v = le64(d, p);
                    p += 8;
                }
            };
            take(usize);
            take(csize);
            if let Some(o) = offset {
                take(o);
            }
            return true;
        }
    }
    false
}

/// Locate and parse the central directory. `read_at(offset, len)` reads
/// bytes of the archive (a file seek, or an HTTP range request).
pub fn read_central_directory(
    total: u64,
    read_at: &mut dyn FnMut(u64, usize) -> io::Result<Vec<u8>>,
) -> std::result::Result<Vec<CdEntry>, String> {
    read_central_directory_at(total, read_at).map(|(cd, _)| cd)
}

/// Like [`read_central_directory`], also returning where the central
/// directory starts (the end of the last entry's data).
pub fn read_central_directory_at(
    total: u64,
    read_at: &mut dyn FnMut(u64, usize) -> io::Result<Vec<u8>>,
) -> std::result::Result<(Vec<CdEntry>, u64), String> {
    let tail_len = total.min(65_535 + 22 + 20) as usize;
    let tail_start = total - tail_len as u64;
    let tail = read_at(tail_start, tail_len).map_err(|e| e.to_string())?;
    let idx = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&i| le32(&tail, i) == EOCD)
        .ok_or("no end-of-central-directory record (not a zip, or truncated)")?;
    let e = &tail[idx..];
    let eocd_pos = tail_start + idx as u64;
    if le16(e, 4) != 0 || le16(e, 6) != 0 {
        return Err("split or spanned zip archives aren't supported".into());
    }
    let mut count = le16(e, 10) as u64;
    let mut cd_size = le32(e, 12) as u64;
    let mut cd_off = le32(e, 16) as u64;
    let mut end_of_cd = eocd_pos;
    if count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_off == 0xFFFF_FFFF {
        if idx < 20 || le32(&tail, idx - 20) != EOCD64_LOC {
            return Err("ZIP64 archive without a ZIP64 locator".into());
        }
        let z64_pos = le64(&tail, idx - 20 + 8);
        let z = read_at(z64_pos, 56).map_err(|e| e.to_string())?;
        if z.len() < 56 || le32(&z, 0) != EOCD64 {
            return Err("damaged ZIP64 end record".into());
        }
        count = le64(&z, 32);
        cd_size = le64(&z, 40);
        cd_off = le64(&z, 48);
        end_of_cd = z64_pos;
    }
    // Bytes in front of the archive (self-extractor stub) shift all offsets.
    let delta = end_of_cd
        .checked_sub(cd_off + cd_size)
        .ok_or("central directory offsets point past the end")?;
    if cd_size > total || count > cd_size / 46 + 1 {
        return Err("implausible central directory size".into());
    }
    let cd = read_at(cd_off + delta, cd_size as usize).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(count as usize);
    let mut i = 0usize;
    for _ in 0..count {
        if i + 46 > cd.len() || le32(&cd, i) != CENTRAL {
            return Err("damaged central directory".into());
        }
        let made_by = le16(&cd, i + 4);
        let flags = le16(&cd, i + 8);
        let method = le16(&cd, i + 10);
        let crc = le32(&cd, i + 16);
        let mut csize = le32(&cd, i + 20) as u64;
        let mut usize = le32(&cd, i + 24) as u64;
        let nlen = le16(&cd, i + 28) as usize;
        let xlen = le16(&cd, i + 30) as usize;
        let clen = le16(&cd, i + 32) as usize;
        let eattr = le32(&cd, i + 38);
        let mut offset = le32(&cd, i + 42) as u64;
        let end = i + 46 + nlen + xlen + clen;
        if end > cd.len() {
            return Err("damaged central directory entry".into());
        }
        let name = decode_name(&cd[i + 46..i + 46 + nlen], flags);
        zip64(
            &cd[i + 46 + nlen..i + 46 + nlen + xlen],
            &mut usize,
            &mut csize,
            Some(&mut offset),
        );
        let unix = made_by >> 8 == 3;
        let dir = name.ends_with('/') || name.ends_with('\\') || eattr & 0x10 != 0;
        let symlink = unix && (eattr >> 16) & 0o170000 == 0o120000;
        let offset = offset + delta;
        if offset >= total || csize > total {
            return Err(format!("entry \"{name}\" points outside the archive"));
        }
        out.push(CdEntry {
            name,
            offset,
            csize,
            usize,
            crc,
            method,
            flags,
            dir,
            symlink,
        });
        i = end;
    }
    out.sort_by_key(|e| e.offset);
    Ok((out, cd_off + delta))
}

/// mtime from the extra fields (NTFS, then Unix timestamp), else DOS local time.
fn entry_time(extra: &[u8], date: u16, time: u16) -> Option<SystemTime> {
    for (id, d) in extras(extra) {
        if id == 0x000a && d.len() >= 32 {
            // NTFS: reserved(4), tag 1, size 24, mtime FILETIME
            if le16(d, 4) == 1 {
                return rivet_platform::time::filetime_to_system_time(le64(d, 8));
            }
        }
    }
    for (id, d) in extras(extra) {
        if id == 0x5455 && d.len() >= 5 && d[0] & 1 != 0 {
            let t = le32(d, 1) as i32;
            if t >= 0 {
                return Some(UNIX_EPOCH + Duration::from_secs(t as u64));
            }
        }
    }
    rivet_platform::time::dos_local_to_system_time(date, time)
}

fn read_u32_opt(r: &mut Counted) -> Result<Option<u32>> {
    let mut b = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut b[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(damaged("the zip archive ends early")),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io_err(e)),
        }
    }
    Ok(Some(u32::from_le_bytes(b)))
}

fn unsupported(msg: String) -> Error {
    Error::new(ErrorKind::Usage, msg)
}

pub(super) fn extract_zip(
    r: &mut Counted,
    cd: Option<&[CdEntry]>,
    sink: &mut OutputSink,
    warn: &mut Warnings,
) -> Result<()> {
    if let Some(cd) = cd {
        let names: Vec<(String, u64)> = cd
            .iter()
            .filter(|e| !e.dir)
            .filter_map(|e| {
                safe_path(&e.name)
                    .ok()
                    .flatten()
                    .map(|p| (super::slash(&p.rel), e.usize))
            })
            .collect();
        sink.check_space(names.iter().map(|(n, s)| (n.as_str(), *s)))?;
    }
    let mut idx = 0usize;
    loop {
        let cde = match cd {
            Some(cd) => {
                let Some(e) = cd.get(idx) else { return Ok(()) };
                // Not selected: skip without even reading its header (the gap
                // is skipped before the next entry, possibly never downloaded).
                if let Ok(Some(sp)) = safe_path(&e.name)
                    && !sink.wants(&super::slash(&sp.rel))
                {
                    if !e.dir {
                        sink.stats.skipped_selection += 1;
                    }
                    idx += 1;
                    continue;
                }
                if e.offset < r.pos {
                    return Err(damaged("zip entries overlap"));
                }
                let gap = e.offset - r.pos;
                skip(r, gap)?;
                Some(e)
            }
            None => None,
        };
        idx += 1;
        let at = r.pos;
        let Some(sig) = read_u32_opt(r)? else {
            if cde.is_some() {
                return Err(damaged("the zip archive ends early"));
            }
            return Ok(());
        };
        match sig {
            LOCAL => {}
            CENTRAL | EOCD | EOCD64 | EOCD64_LOC if cde.is_none() => return Ok(()),
            DESCRIPTOR if at == 0 => {
                return Err(unsupported(
                    "split/spanned zip archives aren't supported".into(),
                ));
            }
            _ => {
                return Err(damaged(&format!(
                    "expected a zip entry at offset {at} (the file may be damaged or not a zip)"
                )));
            }
        }
        let mut h = [0u8; 26];
        r.read_exact(&mut h).map_err(io_err)?;
        let flags = le16(&h, 2);
        let method = le16(&h, 4);
        let (time, date) = (le16(&h, 6), le16(&h, 8));
        let mut crc = le32(&h, 10);
        let mut csize = le32(&h, 14) as u64;
        let mut usize = le32(&h, 18) as u64;
        let nlen = le16(&h, 22) as usize;
        let xlen = le16(&h, 24) as usize;
        let mut nx = vec![0u8; nlen + xlen];
        r.read_exact(&mut nx).map_err(io_err)?;
        let (raw_name, extra) = nx.split_at(nlen);
        let has_z64 = zip64(extra, &mut usize, &mut csize, None);
        let name = decode_name(raw_name, flags);
        let descriptor = flags & 0x0008 != 0;
        let mut method = method;
        let mut dir = name.ends_with('/') || name.ends_with('\\');
        let mut symlink = false;
        let mut sizes_known = !descriptor;
        if let Some(e) = cde {
            if e.name != name {
                return Err(damaged(&format!(
                    "local name \"{name}\" doesn't match the directory entry \"{}\"",
                    e.name
                )));
            }
            crc = e.crc;
            csize = e.csize;
            usize = e.usize;
            method = e.method;
            dir |= e.dir;
            symlink = e.symlink;
            sizes_known = true;
        }
        if flags & 0x0001 != 0 {
            return Err(unsupported(format!(
                "\"{name}\" is encrypted; password-protected zips aren't supported"
            )));
        }
        let sp = safe_path(&name).map_err(|m| {
            Error::new(
                ErrorKind::Integrity,
                format!("Refusing to extract: unsafe path in the archive: {m}"),
            )
        })?;
        if let Some(n) = sp.as_ref().and_then(|s| s.note.as_ref()) {
            warn.push(n.clone());
        }
        let mtime = entry_time(extra, date, time);

        if dir || symlink || sp.is_none() {
            if symlink {
                warn.push(format!("skipped symbolic link \"{name}\""));
            } else if let Some(sp) = &sp {
                sink.mkdir(&sp.rel, &sp.key)?;
            }
            if sizes_known {
                skip(r, csize)?;
            } else if descriptor {
                // Length unknown: deflate ends itself; stored folder entries are empty.
                match method {
                    8 => {
                        io::copy(
                            &mut flate2::bufread::DeflateDecoder::new(&mut *r),
                            &mut io::sink(),
                        )
                        .map_err(io_err)?;
                    }
                    0 => {}
                    m => {
                        return Err(unsupported(format!(
                            "\"{name}\" uses compression method {m} with a trailing size record; it can't be streamed"
                        )));
                    }
                }
                read_descriptor(r, has_z64)?;
            }
        } else {
            let Some(sp) = sp else {
                unreachable!("checked above")
            };
            let mut hasher = crc32fast::Hasher::new();
            sink.begin_file(&sp.rel, &sp.key, sizes_known.then_some(usize), mtime)?;
            let written = {
                let mut limited;
                let src: &mut dyn BufRead = if sizes_known {
                    limited = (&mut *r).take(csize);
                    &mut limited
                } else {
                    &mut *r
                };
                let mut dec: Box<dyn Read + '_> = match (method, sizes_known) {
                    (0, true) => Box::new(src),
                    (0, false) => {
                        return Err(unsupported(format!(
                            "\"{name}\" is stored with a trailing size record, which can't be streamed. Use a server with byte-range support or --keep-archive"
                        )));
                    }
                    (8, _) => Box::new(flate2::bufread::DeflateDecoder::new(src)),
                    (93, true) => {
                        Box::new(zstd::stream::read::Decoder::with_buffer(src).map_err(io_err)?)
                    }
                    (95, true) => Box::new(liblzma::bufread::XzDecoder::new(src)),
                    (m, _) => {
                        return Err(unsupported(format!(
                            "\"{name}\" uses zip compression method {m}, which isn't supported (supported: stored, deflate, zstd, xz)"
                        )));
                    }
                };
                let mut n = 0u64;
                loop {
                    let k = sink
                        .fill_from(&mut dec, u64::MAX, Some(&mut hasher))
                        .map_err(io_err)?;
                    if k == 0 {
                        break;
                    }
                    n += k as u64;
                }
                drop(dec);
                n
            };
            if sizes_known {
                // Anything the decoder left inside the compressed size is junk.
                let consumed_to = r.pos;
                let entry_end = at + 30 + (nlen + xlen) as u64 + csize;
                if consumed_to < entry_end {
                    skip(r, entry_end - consumed_to)?;
                }
                if written != usize {
                    return Err(damaged(&format!(
                        "\"{name}\" should be {usize} bytes but decompressed to {written}"
                    )));
                }
            }
            sink.end_file()?;
            if descriptor {
                let dcrc = read_descriptor(r, has_z64)?;
                if cde.is_none() {
                    crc = dcrc;
                }
            }
            let got = hasher.finalize();
            if got != crc {
                return Err(Error::new(
                    ErrorKind::Integrity,
                    format!("\"{name}\" is corrupt: CRC32 {got:08x}, expected {crc:08x}"),
                ));
            }
        }
    }
}

/// Data descriptor after an entry: optional signature, CRC, then sizes
/// (8-byte sizes when the entry used ZIP64). Returns the CRC.
fn read_descriptor(r: &mut Counted, zip64: bool) -> Result<u32> {
    let peek = r.fill_buf().map_err(io_err)?;
    if peek.len() >= 4 && le32(peek, 0) == DESCRIPTOR {
        r.consume(4);
    }
    let mut d = [0u8; 20];
    let n = if zip64 { 20 } else { 12 };
    r.read_exact(&mut d[..n]).map_err(io_err)?;
    Ok(le32(&d, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extras_and_zip64() {
        // ZIP64 extra with usize, csize
        let mut x = vec![0x01, 0x00, 16, 0];
        x.extend_from_slice(&5_000_000_000u64.to_le_bytes());
        x.extend_from_slice(&4_000_000_000u64.to_le_bytes());
        let (mut u, mut c) = (0xFFFF_FFFFu64, 0xFFFF_FFFFu64);
        assert!(zip64(&x, &mut u, &mut c, None));
        assert_eq!((u, c), (5_000_000_000, 4_000_000_000));
        // Only fields that are 0xFFFFFFFF are taken from the extra.
        let (mut u, mut c) = (10u64, 0xFFFF_FFFFu64);
        zip64(&x, &mut u, &mut c, None);
        assert_eq!((u, c), (10, 5_000_000_000));
    }

    #[test]
    fn eocd_missing_is_an_error() {
        let data = [0u8; 100];
        let mut ra = |o: u64, n: usize| Ok(data[o as usize..o as usize + n].to_vec());
        assert!(read_central_directory(100, &mut ra).is_err());
    }
}
