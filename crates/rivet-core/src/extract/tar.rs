//! Streaming tar reader: ustar, GNU long names (`L`/`K`), pax headers (`x`),
//! base-256 sizes. Header checksums are verified. Symlinks, hard links and
//! device nodes are skipped with a warning (links could point outside the
//! destination).

use super::out::OutputSink;
use super::path::safe_path;
use super::{Counted, Warnings, damaged, io_err};
use crate::error::{Error, ErrorKind, Result};
use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BLOCK: usize = 512;
const MAX_META: u64 = 1 << 20;

fn octal(field: &[u8]) -> Option<u64> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        // GNU base-256: big-endian, top bit of the first byte is the marker.
        let mut v: u64 = (field[0] & 0x7f) as u64;
        for &b in &field[1..] {
            v = v.checked_mul(256)?.checked_add(b as u64)?;
        }
        return Some(v);
    }
    let s: Vec<u8> = field
        .iter()
        .copied()
        .take_while(|&b| b != 0)
        .filter(|&b| b != b' ')
        .collect();
    if s.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(std::str::from_utf8(&s).ok()?, 8).ok()
}

fn cstr(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn checksum_ok(h: &[u8; BLOCK]) -> bool {
    let Some(stored) = octal(&h[148..156]) else {
        return false;
    };
    let sum: u64 = h
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                b' ' as u64
            } else {
                b as u64
            }
        })
        .sum();
    sum == stored
}

/// Read one 512-byte block. `Ok(false)` on a clean EOF at a block boundary.
fn read_block(r: &mut Counted, buf: &mut [u8; BLOCK]) -> Result<bool> {
    let mut got = 0;
    while got < BLOCK {
        match r.read(&mut buf[got..]) {
            Ok(0) if got == 0 => return Ok(false),
            Ok(0) => return Err(damaged("the tar archive ends in the middle of a header")),
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io_err(e)),
        }
    }
    Ok(true)
}

fn read_data(r: &mut Counted, size: u64) -> Result<Vec<u8>> {
    if size > MAX_META {
        return Err(damaged("a tar metadata record is implausibly large"));
    }
    let mut v = vec![0u8; size as usize];
    r.read_exact(&mut v).map_err(io_err)?;
    skip(r, pad(size))?;
    Ok(v)
}

fn pad(size: u64) -> u64 {
    (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64
}

pub(super) fn skip(r: &mut Counted, n: u64) -> Result<()> {
    r.skip(n)
}

fn parse_pax(
    data: &[u8],
    path: &mut Option<String>,
    size: &mut Option<u64>,
    mtime: &mut Option<f64>,
) {
    let mut rest = data;
    while !rest.is_empty() {
        let Some(sp) = rest.iter().position(|&b| b == b' ') else {
            break;
        };
        let Some(len) = std::str::from_utf8(&rest[..sp])
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        else {
            break;
        };
        if len <= sp + 1 || len > rest.len() {
            break;
        }
        let rec = &rest[sp + 1..len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(eq) = rec.iter().position(|&b| b == b'=') {
            let (k, v) = (
                &rec[..eq],
                String::from_utf8_lossy(&rec[eq + 1..]).into_owned(),
            );
            match k {
                b"path" => *path = Some(v),
                b"size" => *size = v.parse().ok(),
                b"mtime" => *mtime = v.parse().ok(),
                _ => {}
            }
        }
        rest = &rest[len..];
    }
}

pub(super) fn extract_tar(
    r: &mut Counted,
    sink: &mut OutputSink,
    warn: &mut Warnings,
) -> Result<()> {
    let mut h = [0u8; BLOCK];
    let mut long_name: Option<String> = None;
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut pax_mtime: Option<f64> = None;
    let mut entries = 0u64;
    loop {
        if !read_block(r, &mut h)? {
            if entries == 0 {
                return Err(damaged("the tar archive is empty or truncated"));
            }
            warn.push("the tar archive has no end marker (it may be truncated)".into());
            return Ok(());
        }
        if h.iter().all(|&b| b == 0) {
            // End of archive: one or two zero blocks. Drain any padding.
            let mut rest = [0u8; 512];
            while read_block(r, &mut rest)? {}
            return Ok(());
        }
        if !checksum_ok(&h) {
            return Err(damaged(&format!(
                "tar header checksum mismatch at offset {}",
                r.pos - BLOCK as u64
            )));
        }
        let typeflag = h[156];
        let size = pax_size
            .take()
            .unwrap_or(octal(&h[124..136]).ok_or_else(|| damaged("invalid size in a tar header"))?);
        let mut name = cstr(&h[0..100]);
        if &h[257..262] == b"ustar" {
            let prefix = cstr(&h[345..500]);
            if !prefix.is_empty() {
                name = format!("{prefix}/{name}");
            }
        }
        if let Some(n) = long_name.take() {
            name = n;
        }
        if let Some(p) = pax_path.take() {
            name = p;
        }
        let mtime = pax_mtime
            .take()
            .map(|t| UNIX_EPOCH + Duration::from_secs_f64(t.max(0.0)))
            .or_else(|| octal(&h[136..148]).map(|t| UNIX_EPOCH + Duration::from_secs(t)));
        entries += 1;
        match typeflag {
            b'L' => {
                let d = read_data(r, size)?;
                long_name = Some(cstr(&d));
            }
            b'K' => {
                read_data(r, size)?;
            }
            b'x' => {
                let d = read_data(r, size)?;
                parse_pax(&d, &mut pax_path, &mut pax_size, &mut pax_mtime);
            }
            b'g' => {
                read_data(r, size)?;
            }
            b'5' => {
                if let Some(sp) = checked_path(&name)? {
                    if let Some(n) = &sp.note {
                        warn.push(n.clone());
                    }
                    sink.mkdir(&sp.rel, &sp.key)?;
                }
                skip(r, size + pad(size))?;
            }
            b'0' | 0 | b'7' => {
                let Some(sp) = checked_path(&name)? else {
                    skip(r, size + pad(size))?;
                    continue;
                };
                if let Some(n) = &sp.note {
                    warn.push(n.clone());
                }
                if name.ends_with('/') {
                    // Old tars mark directories only by a trailing slash.
                    sink.mkdir(&sp.rel, &sp.key)?;
                    skip(r, size + pad(size))?;
                    continue;
                }
                sink.begin_file(&sp.rel, &sp.key, Some(size), mtime.map(clamp_time))?;
                let mut left = size;
                while left > 0 {
                    let n = sink.fill_from(r, left, None).map_err(io_err)?;
                    if n == 0 {
                        return Err(damaged(&format!("the tar archive ends inside \"{name}\"")));
                    }
                    left -= n as u64;
                }
                sink.end_file()?;
                skip(r, pad(size))?;
            }
            b'1' | b'2' => {
                warn.push(format!(
                    "skipped {} \"{name}\"",
                    if typeflag == b'1' {
                        "hard link"
                    } else {
                        "symbolic link"
                    }
                ));
                skip(r, size + pad(size))?;
            }
            b'S' => {
                return Err(Error::new(
                    ErrorKind::Usage,
                    format!("\"{name}\" is a GNU sparse file, which isn't supported yet"),
                ));
            }
            _ => {
                warn.push(format!("skipped special entry \"{name}\""));
                skip(r, size + pad(size))?;
            }
        }
    }
}

/// Read only the headers (skipping data) and list regular files and folders.
pub(super) fn list(r: &mut Counted) -> Result<Vec<crate::route::layout::EntryInfo>> {
    use crate::route::layout::EntryInfo;
    let mut out = Vec::new();
    let mut h = [0u8; BLOCK];
    let (mut long_name, mut pax_path, mut pax_size) = (None, None, None);
    let mut pax_mtime: Option<f64>;
    while read_block(r, &mut h)? {
        if h.iter().all(|&b| b == 0) {
            break;
        }
        if !checksum_ok(&h) {
            return Err(damaged("tar header checksum mismatch"));
        }
        let size = pax_size
            .take()
            .unwrap_or(octal(&h[124..136]).ok_or_else(|| damaged("invalid size in a tar header"))?);
        let mut name = cstr(&h[0..100]);
        if &h[257..262] == b"ustar" {
            let prefix = cstr(&h[345..500]);
            if !prefix.is_empty() {
                name = format!("{prefix}/{name}");
            }
        }
        if let Some(n) = long_name.take() {
            name = n;
        }
        if let Some(p) = pax_path.take() {
            name = p;
        }
        pax_mtime = None; // listing ignores timestamps
        match h[156] {
            b'L' => long_name = Some(cstr(&read_data(r, size)?)),
            b'x' => {
                let d = read_data(r, size)?;
                parse_pax(&d, &mut pax_path, &mut pax_size, &mut pax_mtime);
            }
            b'K' | b'g' => {
                read_data(r, size)?;
            }
            t => {
                let is_dir = t == b'5' || (matches!(t, b'0' | 0 | b'7') && name.ends_with('/'));
                let is_file = matches!(t, b'0' | 0 | b'7') && !is_dir;
                if (is_dir || is_file)
                    && let Ok(Some(sp)) = safe_path(&name)
                {
                    out.push(EntryInfo {
                        path: super::slash(&sp.rel),
                        size: if is_file { size } else { 0 },
                        dir: is_dir,
                    });
                }
                skip(r, size + pad(size))?;
            }
        }
    }
    Ok(out)
}

fn clamp_time(t: SystemTime) -> SystemTime {
    t.max(UNIX_EPOCH)
}

fn checked_path(name: &str) -> Result<Option<super::path::SafePath>> {
    safe_path(name).map_err(|m| {
        Error::new(
            ErrorKind::Integrity,
            format!("Refusing to extract: unsafe path in the archive: {m}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn octal_and_base256() {
        assert_eq!(octal(b"0000644\0"), Some(0o644));
        assert_eq!(octal(b"   12 \0"), Some(0o12));
        assert_eq!(octal(b"\0\0\0"), Some(0));
        assert_eq!(
            octal(&[0x80, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]),
            Some(1 << 32)
        );
        assert_eq!(octal(b"9"), None);
    }

    #[test]
    fn pax_records() {
        // Each record's length prefix counts the whole record, prefix and newline included.
        let data = b"32 path=very/long/name/here.txt\n15 size=123456\n20 mtime=1700000000\n";
        let (mut p, mut s, mut m) = (None, None, None);
        parse_pax(data, &mut p, &mut s, &mut m);
        assert_eq!(p.as_deref(), Some("very/long/name/here.txt"));
        assert_eq!(s, Some(123456));
        assert_eq!(m, Some(1_700_000_000.0));
    }
}
