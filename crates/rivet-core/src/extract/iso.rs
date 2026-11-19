//! Disc images (.iso): ISO 9660 with Joliet names, and UDF (1.02 to 2.60,
//! including the metadata partition of 2.50+). Windows install ISOs are
//! "UDF bridge" images, where files over 4 GB (install.wim) exist only in
//! the UDF view, so UDF is preferred whenever it is present.
//!
//! Reading needs positioned reads ([`ReadAt`]). A local image is read in
//! any order. A download is read front to back by [`Forward`]: the index
//! sits at the start of an image, so the bytes read while parsing it are
//! kept (up to [`INDEX_MAX`]); files are then extracted in the order their
//! data lies on the disc, so nothing has to be stored first.
//!
//! The parser is defensive: descriptor tags are checksummed, directories
//! are visited once, and depth, entry count and directory size are capped.

use super::Warnings;
use super::out::OutputSink;
use super::path::safe_path;
use crate::error::{Error, ErrorKind, Result};
use std::collections::HashSet;
use std::io::{self, Read};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SECTOR: u64 = 2048;
/// Bytes kept from the start of a streamed image while reading its index.
pub const INDEX_MAX: u64 = 64 << 20;
const MAX_ENTRIES: usize = 1_000_000;
const MAX_DEPTH: usize = 64;
const MAX_DIR_BYTES: u64 = 64 << 20;

/// Bytes needed to recognise an image (the first volume descriptor).
pub const SNIFF_LEN: usize = 0x8006;

/// An ISO 9660 or UDF volume recognition sequence at sector 16.
pub fn is_iso(head: &[u8]) -> bool {
    head.len() >= SNIFF_LEN && matches!(&head[0x8001..0x8006], b"CD001" | b"BEA01")
}

/// Positioned reads; `buf` is filled completely or an error is returned.
pub trait ReadAt {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()>;
}

impl ReadAt for std::fs::File {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let n = super::read_at(self, buf, off)?;
        if n < buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the image is shorter than its index says",
            ));
        }
        Ok(())
    }
}

/// Where a file's bytes are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Extent {
    /// `len` bytes at byte offset `off` of the image.
    Data { off: u64, len: u64 },
    /// Allocated but never written: reads as zeros.
    Zero(u64),
    /// Small files stored inside their file entry (UDF).
    Inline(Vec<u8>),
}

impl Extent {
    fn len(&self) -> u64 {
        match self {
            Extent::Data { len, .. } | Extent::Zero(len) => *len,
            Extent::Inline(v) => v.len() as u64,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    /// `/`-separated, as stored (made safe when extracted).
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub extents: Vec<Extent>,
    pub mtime: Option<SystemTime>,
}

impl Entry {
    /// Where the data starts on the disc (for extracting in disc order).
    fn first_offset(&self) -> u64 {
        self.extents
            .iter()
            .find_map(|e| match e {
                Extent::Data { off, .. } => Some(*off),
                _ => None,
            })
            .unwrap_or(0)
    }
}

pub struct Index {
    pub entries: Vec<Entry>,
    /// "iso (UDF 2.01)", "iso (Joliet)" or "iso".
    pub kind: String,
    pub warnings: Warnings,
}

fn bad(m: impl Into<String>) -> String {
    m.into()
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn read_vec(r: &mut dyn ReadAt, off: u64, len: usize) -> std::result::Result<Vec<u8>, String> {
    let mut v = vec![0u8; len];
    r.read_at(off, &mut v)
        .map_err(|e| format!("couldn't read the image's index: {e}"))?;
    Ok(v)
}

/// Read the whole index. UDF first, then Joliet, then plain ISO 9660.
pub fn read_index(r: &mut dyn ReadAt) -> std::result::Result<Index, String> {
    let mut udf_err = None;
    if has_udf(r) {
        match udf::read(r) {
            Ok(i) => return Ok(i),
            Err(e) => udf_err = Some(e),
        }
    }
    match iso9660::read(r) {
        Ok(mut i) => {
            if let Some(e) = udf_err {
                i.warnings.push(format!(
                    "the image's UDF view couldn't be read ({e}); used the ISO 9660 view instead"
                ));
            }
            Ok(i)
        }
        Err(e) => Err(udf_err.unwrap_or(e)),
    }
}

/// The volume recognition sequence names a UDF ("NSR02"/"NSR03").
fn has_udf(r: &mut dyn ReadAt) -> bool {
    for s in 16..64u64 {
        let Ok(b) = read_vec(r, s * SECTOR, 8) else {
            return false;
        };
        match &b[1..6] {
            b"NSR02" | b"NSR03" => return true,
            b"BEA01" | b"CD001" | b"BOOT2" | b"CDW02" => {}
            _ => return false,
        }
    }
    false
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A date and time with an offset east of UTC in minutes.
fn time_of(y: i64, mo: u32, d: u32, h: u32, mi: u32, s: u32, tz_min: i64) -> Option<SystemTime> {
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 || y < 1970 {
        return None;
    }
    let secs = days_from_civil(y, mo, d) * 86_400 + (h * 3600 + mi * 60 + s) as i64 - tz_min * 60;
    (secs >= 0).then(|| UNIX_EPOCH + Duration::from_secs(secs as u64))
}

// ---- ISO 9660 / Joliet ------------------------------------------------------------

mod iso9660 {
    use super::*;

    struct Root {
        lba: u32,
        len: u32,
        joliet: bool,
    }

    pub fn read(r: &mut dyn ReadAt) -> std::result::Result<Index, String> {
        let mut primary = None;
        let mut joliet = None;
        let mut bs = SECTOR;
        for s in 16..256u64 {
            let d = read_vec(r, s * SECTOR, SECTOR as usize)?;
            if &d[1..6] != b"CD001" {
                break;
            }
            let root = |joliet| Root {
                lba: u32le(&d, 156 + 2),
                len: u32le(&d, 156 + 10),
                joliet,
            };
            match d[0] {
                1 if primary.is_none() => {
                    bs = u16le(&d, 128).max(512) as u64;
                    primary = Some(root(false));
                }
                2 if matches!(&d[88..91], b"%/@" | b"%/C" | b"%/E") => joliet = Some(root(true)),
                255 => break,
                _ => {}
            }
        }
        let root = joliet.or(primary).ok_or("no ISO 9660 volume descriptor")?;
        let kind = if root.joliet { "iso (Joliet)" } else { "iso" };
        let mut ix = Index {
            entries: Vec::new(),
            kind: kind.into(),
            warnings: Vec::new(),
        };
        let mut seen = HashSet::new();
        walk(r, bs, root.lba, root.len, root.joliet, "", 0, &mut seen, &mut ix)?;
        Ok(ix)
    }

    fn name(raw: &[u8], joliet: bool) -> String {
        let s = if joliet {
            let u: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
            String::from_utf16_lossy(&u)
        } else {
            raw.iter().map(|&c| c as char).collect()
        };
        // "NAME.EXT;1" -> "NAME.EXT"; "DIR." -> "DIR".
        let s = match s.rfind(';') {
            Some(i) if s[i + 1..].chars().all(|c| c.is_ascii_digit()) => s[..i].to_string(),
            _ => s,
        };
        s.strip_suffix('.').map(str::to_string).unwrap_or(s)
    }

    fn date(d: &[u8]) -> Option<SystemTime> {
        let tz = d[6] as i8 as i64 * 15;
        time_of(1900 + d[0] as i64, d[1] as u32, d[2] as u32, d[3] as u32, d[4] as u32, d[5] as u32, tz)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(
        r: &mut dyn ReadAt,
        bs: u64,
        lba: u32,
        len: u32,
        joliet: bool,
        prefix: &str,
        depth: usize,
        seen: &mut HashSet<u32>,
        ix: &mut Index,
    ) -> std::result::Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(bad("folders nested too deeply"));
        }
        if !seen.insert(lba) {
            return Ok(()); // a loop, or a folder listed twice
        }
        if len as u64 > MAX_DIR_BYTES {
            return Err(bad("a folder's listing is implausibly large"));
        }
        let data = read_vec(r, lba as u64 * bs, len as usize)?;
        let mut i = 0usize;
        // A multi-extent file in progress: (name, extents, size).
        let mut multi: Option<(String, Vec<Extent>, u64)> = None;
        let mut subdirs = Vec::new();
        while i < data.len() {
            let rl = data[i] as usize;
            if rl == 0 {
                // Records never cross a sector: continue at the next one.
                i = (i / bs as usize + 1) * bs as usize;
                continue;
            }
            if rl < 34 || i + rl > data.len() {
                return Err(bad("a directory record is damaged"));
            }
            let rec = &data[i..i + rl];
            i += rl;
            let nl = rec[32] as usize;
            if 33 + nl > rl {
                return Err(bad("a directory record is damaged"));
            }
            let raw = &rec[33..33 + nl];
            if nl == 1 && (raw[0] == 0 || raw[0] == 1) {
                continue; // "." and ".."
            }
            let flags = rec[25];
            if flags & 0x04 != 0 {
                continue; // associated file
            }
            let ext_lba = u32le(rec, 2);
            let size = u32le(rec, 10) as u64;
            let nm = name(raw, joliet);
            let path = if prefix.is_empty() { nm.clone() } else { format!("{prefix}/{nm}") };
            if flags & 0x02 != 0 {
                subdirs.push((path, ext_lba, size as u32, date(&rec[18..25])));
                continue;
            }
            let ext = Extent::Data {
                off: ext_lba as u64 * bs,
                len: size,
            };
            let (mut extents, mut total) = match multi.take() {
                Some((n, e, t)) if n == path => (e, t),
                Some((n, e, t)) => {
                    // A multi-extent file without its final record: keep it.
                    push(ix, Entry {
                        path: n,
                        dir: false,
                        size: t,
                        extents: e,
                        mtime: None,
                    })?;
                    (Vec::new(), 0)
                }
                None => (Vec::new(), 0),
            };
            if size > 0 {
                extents.push(ext);
            }
            total += size;
            if flags & 0x80 != 0 {
                multi = Some((path, extents, total)); // more extents follow
                continue;
            }
            push(ix, Entry {
                path,
                dir: false,
                size: total,
                extents,
                mtime: date(&rec[18..25]),
            })?;
        }
        for (path, l, s, mtime) in subdirs {
            push(ix, Entry {
                path: path.clone(),
                dir: true,
                size: 0,
                extents: Vec::new(),
                mtime,
            })?;
            walk(r, bs, l, s, joliet, &path, depth + 1, seen, ix)?;
        }
        Ok(())
    }
}

fn push(ix: &mut Index, e: Entry) -> std::result::Result<(), String> {
    if ix.entries.len() >= MAX_ENTRIES {
        return Err(bad("the image lists too many files"));
    }
    ix.entries.push(e);
    Ok(())
}

// ---- UDF --------------------------------------------------------------------------

mod udf {
    use super::*;

    /// A descriptor tag: identifier, checked by its checksum.
    fn tag(b: &[u8]) -> Option<u16> {
        if b.len() < 16 {
            return None;
        }
        let sum = b[..16]
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 4)
            .fold(0u8, |a, (_, &x)| a.wrapping_add(x));
        (sum == b[4]).then(|| u16le(b, 0))
    }

    enum Part {
        Physical { start: u64 },
        /// UDF 2.50+: blocks live inside the metadata file.
        Metadata { extents: Vec<(u64, u64)> },
    }

    struct Vol {
        bs: u64,
        parts: Vec<Part>,
    }

    impl Vol {
        /// Byte offset in the image of block `lbn` of partition `p`.
        fn off(&self, p: u16, lbn: u32) -> std::result::Result<u64, String> {
            match self.parts.get(p as usize) {
                Some(Part::Physical { start }) => Ok(start + lbn as u64 * self.bs),
                Some(Part::Metadata { extents }) => {
                    let mut want = lbn as u64 * self.bs;
                    for &(off, len) in extents {
                        if want < len {
                            return Ok(off + want);
                        }
                        want -= len;
                    }
                    Err(bad("a block is outside the metadata partition"))
                }
                None => Err(bad("unknown partition reference")),
            }
        }
    }

    struct Node {
        /// 4 = folder, 5 = file (0 = unspecified, read as a file).
        file_type: u8,
        dir: bool,
        size: u64,
        extents: Vec<Extent>,
        mtime: Option<SystemTime>,
    }

    fn timestamp(b: &[u8]) -> Option<SystemTime> {
        let tt = u16le(b, 0);
        let mut tz = (tt & 0x0FFF) as i64;
        if tz >= 0x800 {
            tz -= 0x1000;
        }
        if tt >> 12 != 1 || tz == -2047 {
            tz = 0;
        }
        let y = u16le(b, 2) as i16 as i64;
        time_of(y, b[4] as u32, b[5] as u32, b[6] as u32, b[7] as u32, b[8] as u32, tz)
    }

    fn dstring(b: &[u8]) -> String {
        match b.first() {
            Some(8) | Some(254) => b[1..].iter().map(|&c| c as char).collect(),
            Some(16) | Some(255) => {
                let u: Vec<u16> = b[1..].as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
                String::from_utf16_lossy(&u)
            }
            _ => String::new(),
        }
    }

    pub fn read(r: &mut dyn ReadAt) -> std::result::Result<Index, String> {
        // Anchor at sector 256 (images are written with it there).
        let a = read_vec(r, 256 * SECTOR, SECTOR as usize)?;
        if tag(&a) != Some(2) {
            return Err(bad("no UDF anchor"));
        }
        let (vds_len, vds_loc) = (u32le(&a, 16) as u64, u32le(&a, 20) as u64);
        let mut pds: Vec<(u16, u64)> = Vec::new(); // (partition number, start sector)
        let mut lvd: Option<Vec<u8>> = None;
        for s in 0..(vds_len / SECTOR).min(512) {
            let d = read_vec(r, (vds_loc + s) * SECTOR, SECTOR as usize)?;
            match tag(&d) {
                Some(5) => pds.push((u16le(&d, 22), u32le(&d, 188) as u64)),
                Some(6) => lvd = Some(d),
                Some(8) | None => break,
                _ => {}
            }
        }
        let lvd = lvd.ok_or("no UDF logical volume")?;
        let bs = u32le(&lvd, 212) as u64;
        if !(512..=65536).contains(&bs) || !bs.is_power_of_two() {
            return Err(bad("unsupported UDF block size"));
        }
        let rev = |d: &[u8]| -> String {
            // Domain identifier suffix: UDF revision as BCD (e.g. 0x0201).
            let v = u16le(d, 216 + 24);
            if v == 0 { String::new() } else { format!(" {}.{:02x}", v >> 8, v & 0xff) }
        };
        let kind = format!("iso (UDF{})", rev(&lvd));
        let start_of = |num: u16| {
            pds.iter()
                .find(|(n, _)| *n == num)
                .map(|(_, s)| s * SECTOR)
                .ok_or_else(|| bad("a partition map names a missing partition"))
        };
        let n_maps = u32le(&lvd, 268) as usize;
        let mut maps = &lvd[440..];
        let mut parts = Vec::new();
        let mut meta: Vec<(usize, u16, u32)> = Vec::new(); // (map index, phys part number, file lbn)
        for i in 0..n_maps.min(8) {
            if maps.len() < 2 {
                return Err(bad("partition maps are damaged"));
            }
            let (ty, len) = (maps[0], maps[1] as usize);
            if len < 6 || len > maps.len() {
                return Err(bad("partition maps are damaged"));
            }
            let m = &maps[..len];
            match ty {
                1 => parts.push(Part::Physical { start: start_of(u16le(m, 4))? }),
                2 if len >= 64 => {
                    let id = &m[5..28];
                    let num = u16le(m, 38);
                    if id.starts_with(b"*UDF Metadata Partition") {
                        meta.push((i, num, u32le(m, 40)));
                        parts.push(Part::Metadata { extents: Vec::new() });
                    } else if id.starts_with(b"*UDF Sparable Partition") {
                        parts.push(Part::Physical { start: start_of(num)? });
                    } else {
                        return Err(bad("unsupported UDF partition type (e.g. a packet-written disc)"));
                    }
                }
                _ => return Err(bad("unsupported UDF partition map")),
            }
            maps = &maps[len..];
        }
        let mut vol = Vol { bs, parts };
        // Resolve metadata partitions through their metadata file, which
        // lives in the physical partition with the same number.
        for (i, num, lbn) in meta {
            let phys = vol
                .parts
                .iter()
                .position(|p| matches!(p, Part::Physical { start } if Ok(*start) == start_of(num)))
                .ok_or("the metadata partition has no physical partition")? as u16;
            let n = node(r, &vol, phys, lbn)?;
            let mut ext = Vec::new();
            for e in n.extents {
                match e {
                    Extent::Data { off, len } => ext.push((off, len)),
                    _ => return Err(bad("the metadata file is damaged")),
                }
            }
            vol.parts[i] = Part::Metadata { extents: ext };
        }
        // File set descriptor -> root directory.
        let fsd_lbn = u32le(&lvd, 248 + 4);
        let fsd_part = u16le(&lvd, 248 + 8);
        let fsd = read_vec(r, vol.off(fsd_part, fsd_lbn)?, bs as usize)?;
        if tag(&fsd) != Some(256) {
            return Err(bad("no UDF file set"));
        }
        let (root_lbn, root_part) = (u32le(&fsd, 400 + 4), u16le(&fsd, 400 + 8));
        let mut ix = Index {
            entries: Vec::new(),
            kind,
            warnings: Vec::new(),
        };
        let mut seen = HashSet::new();
        walk(r, &vol, root_part, root_lbn, "", 0, &mut seen, &mut ix)?;
        Ok(ix)
    }

    /// A file entry (or extended file entry): type, size, data, time.
    fn node(r: &mut dyn ReadAt, vol: &Vol, part: u16, lbn: u32) -> std::result::Result<Node, String> {
        let b = read_vec(r, vol.off(part, lbn)?, vol.bs as usize)?;
        let (ea_at, ad_at, base, mt) = match tag(&b) {
            Some(261) => (168, 172, 176, 84),
            Some(266) => (208, 212, 216, 92),
            _ => return Err(bad("a UDF file entry is damaged")),
        };
        let file_type = b[16 + 11];
        let ad_type = u16le(&b, 16 + 18) & 7;
        let size = u64le(&b, 56);
        let (l_ea, l_ad) = (u32le(&b, ea_at) as usize, u32le(&b, ad_at) as usize);
        let start = base + l_ea;
        if start + l_ad > b.len() {
            return Err(bad("a UDF file entry is damaged"));
        }
        let mut extents = Vec::new();
        if ad_type == 3 {
            extents.push(Extent::Inline(b[start..start + l_ad].to_vec()));
        } else {
            let mut ads = b[start..start + l_ad].to_vec();
            let mut hops = 0;
            loop {
                let step = match ad_type {
                    0 => 8,
                    1 => 16,
                    _ => return Err(bad("unsupported UDF allocation descriptors")),
                };
                let mut next = None;
                for a in ads.chunks_exact(step) {
                    let raw = u32le(a, 0);
                    let (kind, len) = (raw >> 30, (raw & 0x3FFF_FFFF) as u64);
                    if len == 0 {
                        break;
                    }
                    let (lbn, p) = if step == 8 { (u32le(a, 4), part) } else { (u32le(a, 4), u16le(a, 8)) };
                    match kind {
                        0 => extents.push(Extent::Data {
                            off: vol.off(p, lbn)?,
                            len,
                        }),
                        3 => next = Some((p, lbn)),
                        _ => extents.push(Extent::Zero(len)),
                    }
                }
                // Continued in an allocation extent descriptor.
                let Some((p, l)) = next else { break };
                hops += 1;
                if hops > 4096 {
                    return Err(bad("a file's allocation chain doesn't end"));
                }
                let c = read_vec(r, vol.off(p, l)?, vol.bs as usize)?;
                if tag(&c) != Some(258) {
                    return Err(bad("a UDF allocation extent is damaged"));
                }
                let n = (u32le(&c, 20) as usize).min(c.len() - 24);
                ads = c[24..24 + n].to_vec();
            }
        }
        // Extents are whole blocks: clip to the file's real length.
        let mut left = size;
        for e in &mut extents {
            let take = e.len().min(left);
            match e {
                Extent::Data { len, .. } | Extent::Zero(len) => *len = take,
                Extent::Inline(v) => v.truncate(take as usize),
            }
            left -= take;
        }
        extents.retain(|e| e.len() > 0);
        if left > 0 {
            // Sparse tail not described: zeros.
            extents.push(Extent::Zero(left));
        }
        Ok(Node {
            file_type,
            dir: file_type == 4,
            size,
            extents,
            mtime: timestamp(&b[mt..mt + 12]),
        })
    }

    fn bytes_of(r: &mut dyn ReadAt, n: &Node) -> std::result::Result<Vec<u8>, String> {
        if n.size > MAX_DIR_BYTES {
            return Err(bad("a folder's listing is implausibly large"));
        }
        let mut out = Vec::with_capacity(n.size as usize);
        for e in &n.extents {
            match e {
                Extent::Data { off, len } => out.extend(read_vec(r, *off, *len as usize)?),
                Extent::Zero(len) => out.resize(out.len() + *len as usize, 0),
                Extent::Inline(v) => out.extend_from_slice(v),
            }
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(
        r: &mut dyn ReadAt,
        vol: &Vol,
        part: u16,
        lbn: u32,
        prefix: &str,
        depth: usize,
        seen: &mut HashSet<(u16, u32)>,
        ix: &mut Index,
    ) -> std::result::Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(bad("folders nested too deeply"));
        }
        if !seen.insert((part, lbn)) {
            return Ok(());
        }
        let dir = node(r, vol, part, lbn)?;
        if !dir.dir {
            return Err(bad("the root is not a folder"));
        }
        let data = bytes_of(r, &dir)?;
        let mut i = 0usize;
        let mut subdirs = Vec::new();
        while i + 38 <= data.len() {
            let f = &data[i..];
            if tag(f) != Some(257) {
                return Err(bad("a UDF folder listing is damaged"));
            }
            let chars = f[18];
            let l_fi = f[19] as usize;
            let (c_lbn, c_part) = (u32le(f, 20 + 4), u16le(f, 20 + 8));
            let l_iu = u16le(f, 36) as usize;
            let total = (38 + l_iu + l_fi).div_ceil(4) * 4;
            if 38 + l_iu + l_fi > f.len() {
                return Err(bad("a UDF folder listing is damaged"));
            }
            i += total;
            if chars & 0x08 != 0 || chars & 0x04 != 0 {
                continue; // parent, deleted
            }
            let nm = dstring(&f[38 + l_iu..38 + l_iu + l_fi]);
            if nm.is_empty() {
                continue;
            }
            let path = if prefix.is_empty() { nm } else { format!("{prefix}/{nm}") };
            let n = node(r, vol, c_part, c_lbn)?;
            if !matches!(n.file_type, 0 | 4 | 5) {
                let what = if n.file_type == 12 { "a symbolic link" } else { "not a file or folder" };
                ix.warnings.push(format!("skipped {path}: {what}"));
                continue;
            }
            if n.dir || chars & 0x02 != 0 {
                push(ix, Entry {
                    path: path.clone(),
                    dir: true,
                    size: 0,
                    extents: Vec::new(),
                    mtime: n.mtime,
                })?;
                subdirs.push((path, c_part, c_lbn));
            } else {
                push(ix, Entry {
                    path,
                    dir: false,
                    size: n.size,
                    extents: n.extents,
                    mtime: n.mtime,
                })?;
            }
        }
        for (path, p, l) in subdirs {
            walk(r, vol, p, l, &path, depth + 1, seen, ix)?;
        }
        Ok(())
    }
}

// ---- reading a stream front to back ------------------------------------------

/// Positioned reads over a forward-only stream. While the index is read
/// (`keep`), every byte read is kept so the parser can look back; after
/// that, reads must move forward (or fall within the kept start).
pub struct Forward<'a> {
    inner: &'a mut dyn Read,
    pos: u64,
    head: Vec<u8>,
    pub keep: bool,
}

impl<'a> Forward<'a> {
    /// `head`: bytes already taken from the start of the stream.
    pub fn new(inner: &'a mut dyn Read, head: Vec<u8>) -> Self {
        Forward {
            pos: head.len() as u64,
            inner,
            head,
            keep: true,
        }
    }

    fn pull(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact(buf)?;
        self.pos += buf.len() as u64;
        if self.keep {
            if self.head.len() as u64 + buf.len() as u64 > INDEX_MAX {
                return Err(io::Error::other(
                    "this image's index is spread over more than 64 MiB; download it first (--keep-archive) and extract the local file",
                ));
            }
            self.head.extend_from_slice(buf);
        }
        Ok(())
    }

    /// Skip to `off` (reading and, while keeping, storing the bytes).
    fn skip_to(&mut self, off: u64) -> io::Result<()> {
        let mut tmp = vec![0u8; 64 * 1024];
        while self.pos < off {
            let n = ((off - self.pos) as usize).min(tmp.len());
            self.pull(&mut tmp[..n])?;
        }
        Ok(())
    }

}

impl ReadAt for Forward<'_> {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = off + buf.len() as u64;
        let h = self.head.len() as u64;
        let mut done = 0usize;
        if off < h {
            let n = (h.min(end) - off) as usize;
            buf[..n].copy_from_slice(&self.head[off as usize..off as usize + n]);
            done = n;
        }
        if done == buf.len() {
            return Ok(());
        }
        let from = off + done as u64;
        if from < self.pos {
            return Err(io::Error::other(
                "this image's files aren't stored in order; download it first (--keep-archive) and extract the local file",
            ));
        }
        self.skip_to(from)?;
        self.pull(&mut buf[done..])
    }
}

// ---- extracting -------------------------------------------------------------------

/// Reads a file's bytes extent by extent.
struct FileData<'r> {
    r: &'r mut dyn ReadAt,
    extents: std::vec::IntoIter<Extent>,
    cur: Option<(Extent, u64)>,
}

impl Read for FileData<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.cur.is_none() {
                match self.extents.next() {
                    Some(e) => self.cur = Some((e, 0)),
                    None => return Ok(0),
                }
            }
            let (e, done) = self.cur.as_mut().unwrap();
            let left = e.len() - *done;
            if left == 0 {
                self.cur = None;
                continue;
            }
            let n = (left.min(out.len() as u64)) as usize;
            match e {
                Extent::Data { off, .. } => self.r.read_at(*off + *done, &mut out[..n])?,
                Extent::Zero(_) => out[..n].fill(0),
                Extent::Inline(v) => out[..n].copy_from_slice(&v[*done as usize..*done as usize + n]),
            }
            *done += n as u64;
            return Ok(n);
        }
    }
}

/// Extract every entry of `ix` (files in disc order). `skip_unselected`:
/// don't read files nobody wants (random access only).
pub fn extract(
    r: &mut dyn ReadAt,
    ix: Index,
    sink: &mut OutputSink,
    warn: &mut Warnings,
    skip_unselected: bool,
) -> Result<()> {
    warn.extend(ix.warnings);
    let mut files = Vec::new();
    for e in ix.entries {
        let sp = safe_path(&e.path).map_err(|m| {
            Error::new(
                ErrorKind::Integrity,
                format!("Refusing to extract: unsafe path in the image: {m}"),
            )
        })?;
        let Some(sp) = sp else { continue };
        if let Some(n) = &sp.note {
            warn.push(n.clone());
        }
        if e.dir {
            sink.mkdir(&sp.rel, &sp.key)?;
        } else {
            files.push((sp, e));
        }
    }
    let names: Vec<(String, u64)> = files.iter().map(|(sp, e)| (super::slash(&sp.rel), e.size)).collect();
    sink.check_space(names.iter().map(|(n, s)| (n.as_str(), *s)))?;
    sink.prefill(names.iter().map(|(n, s)| (n.as_str(), *s)));
    files.sort_by_key(|(_, e)| e.first_offset());
    for (sp, e) in files {
        let wanted = sink.begin_file(&sp.rel, &sp.key, Some(e.size), e.mtime)?;
        let extents = if wanted || !skip_unselected { e.extents } else { Vec::new() };
        let mut data = FileData {
            r: &mut *r,
            extents: extents.into_iter(),
            cur: None,
        };
        while sink
            .fill_from(&mut data, u64::MAX, None)
            .map_err(super::io_err)?
            > 0
        {}
        sink.end_file()?;
    }
    Ok(())
}

/// Read an image's index from a stream, then extract it in one pass.
pub fn extract_stream(
    input: &mut dyn Read,
    head: Vec<u8>,
    sink: &mut OutputSink,
    warn: &mut Warnings,
) -> Result<String> {
    let mut f = Forward::new(input, head);
    let ix = read_index(&mut f).map_err(|m| damaged_or_layout(&m))?;
    f.keep = false;
    let kind = ix.kind.clone();
    extract(&mut f, ix, sink, warn, false)?;
    Ok(kind)
}

fn damaged_or_layout(m: &str) -> Error {
    if m.contains("--keep-archive") {
        Error::new(ErrorKind::Usage, m.to_string())
    } else {
        super::damaged(&format!("the disc image's index: {m}"))
    }
}

/// A local image file, reporting how far reading has got.
struct Tracked<'p> {
    f: std::fs::File,
    progress: &'p crate::progress::Progress,
}

impl ReadAt for Tracked<'_> {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.f.read_at(off, buf)?;
        self.progress
            .consumed
            .fetch_max(off + buf.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

/// Extract a local image (random access: files nobody picked aren't read).
pub fn extract_file(
    archive: &std::path::Path,
    dest: &std::path::Path,
    opts: &super::ExtractOptions,
    progress: &crate::progress::Progress,
    control: &crate::control::Control,
) -> Result<super::ExtractReport> {
    use crate::control::StopReason;
    progress.set_stage(crate::progress::Stage::Extracting);
    let f = std::fs::File::open(archive)
        .map_err(|e| Error::disk(format!("Couldn't open {}", archive.display()), e))?;
    progress.total.store(
        f.metadata().map(|m| m.len()).unwrap_or(0),
        std::sync::atomic::Ordering::Relaxed,
    );
    let mut r = Tracked { f, progress };
    let ix = read_index(&mut r).map_err(|m| damaged_or_layout(&m))?;
    let kind = ix.kind.clone();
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
    let result = extract(&mut r, ix, &mut sink, &mut warn, true).and_then(|()| sink.wait_written());
    match result {
        Ok(()) => Ok(super::ExtractReport {
            format: kind,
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

/// Entries of an image (for listings and previews).
pub fn list(r: &mut dyn ReadAt) -> Result<Vec<super::EntryInfo>> {
    let ix = read_index(r).map_err(|m| damaged_or_layout(&m))?;
    Ok(ix
        .entries
        .into_iter()
        .filter_map(|e| {
            safe_path(&e.path).ok().flatten().map(|p| super::EntryInfo {
                path: super::slash(&p.rel),
                size: e.size,
                dir: e.dir,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        let t = time_of(2024, 2, 29, 12, 0, 0, 60).unwrap();
        assert_eq!(t.duration_since(UNIX_EPOCH).unwrap().as_secs(), 1_709_204_400);
    }

    #[test]
    fn sniffs_images() {
        let mut h = vec![0u8; SNIFF_LEN];
        assert!(!is_iso(&h));
        h[0x8001..0x8006].copy_from_slice(b"CD001");
        assert!(is_iso(&h));
        h[0x8001..0x8006].copy_from_slice(b"BEA01");
        assert!(is_iso(&h));
        assert!(!is_iso(&h[..100]));
    }

    #[test]
    fn forward_reads_keep_the_start_then_move_on() {
        let data: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        let mut src = &data[10..];
        let mut f = Forward::new(&mut src, data[..10].to_vec());
        let mut b = [0u8; 4];
        f.read_at(5000, &mut b).unwrap();
        assert_eq!(b, [136, 137, 138, 139]);
        f.read_at(2, &mut b).unwrap(); // kept: look back
        assert_eq!(b, [2, 3, 4, 5]);
        f.keep = false;
        f.read_at(60_000, &mut b).unwrap();
        assert_eq!(b[0], (60_000u32 % 256) as u8);
        f.read_at(100, &mut b).unwrap(); // still kept from the index phase
        assert_eq!(b[0], 100);
        assert!(f.read_at(50_000, &mut b).is_err(), "behind, not kept");
    }
}
