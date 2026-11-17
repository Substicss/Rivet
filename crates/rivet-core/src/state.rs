//! On-disk resume state. Small, versioned, CRC-protected, and written
//! atomically (write temp, flush, rename) so a crash or power loss leaves
//! either the old or the new state, never a torn one. A corrupt or unknown
//! state file is ignored and the download starts over. It never causes a wrong
//! resume.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

const MAGIC: &[u8; 4] = b"RVTS";
const VERSION: u16 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Validator {
    None,
    /// Strong ETag, sent back verbatim in `If-Range`.
    ETag(String),
    LastModified(String),
}

impl Validator {
    pub fn header_value(&self) -> Option<&str> {
        match self {
            Validator::None => None,
            Validator::ETag(s) | Validator::LastModified(s) => Some(s),
        }
    }

    /// Pick a validator usable with `If-Range`. Weak ETags (`W/`) are not.
    pub fn from_headers(etag: Option<&str>, last_modified: Option<&str>) -> Self {
        match (etag, last_modified) {
            (Some(e), _) if !e.starts_with("W/") && !e.is_empty() => Validator::ETag(e.to_string()),
            (_, Some(l)) if !l.is_empty() => Validator::LastModified(l.to_string()),
            _ => Validator::None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeState {
    pub url: String,
    pub final_url: String,
    pub file_name: String,
    pub total: Option<u64>,
    pub validator: Validator,
    pub ranges: bool,
    /// Byte ranges `[start, end)` known to be on disk (flushed), sorted, disjoint.
    pub done: Vec<(u64, u64)>,
}

impl ResumeState {
    /// Bytes contiguous from offset 0.
    pub fn done_prefix(&self) -> u64 {
        match self.done.first() {
            Some(&(0, end)) => end,
            _ => 0,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(256);
        b.extend_from_slice(MAGIC);
        b.extend_from_slice(&VERSION.to_le_bytes());
        put_str(&mut b, &self.url);
        put_str(&mut b, &self.final_url);
        put_str(&mut b, &self.file_name);
        b.extend_from_slice(&self.total.unwrap_or(u64::MAX).to_le_bytes());
        let (kind, v) = match &self.validator {
            Validator::None => (0u8, ""),
            Validator::ETag(s) => (1, s.as_str()),
            Validator::LastModified(s) => (2, s.as_str()),
        };
        b.push(kind);
        put_str(&mut b, v);
        b.push(self.ranges as u8);
        b.extend_from_slice(&(self.done.len() as u32).to_le_bytes());
        for &(s, e) in &self.done {
            b.extend_from_slice(&s.to_le_bytes());
            b.extend_from_slice(&e.to_le_bytes());
        }
        let crc = crc32fast::hash(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        b
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 10 {
            return None;
        }
        let (body, crc) = data.split_at(data.len() - 4);
        if crc32fast::hash(body).to_le_bytes() != crc {
            return None;
        }
        let mut r = Reader(body);
        if r.take(4)? != MAGIC || u16::from_le_bytes(r.take(2)?.try_into().ok()?) != VERSION {
            return None;
        }
        let url = r.str()?;
        let final_url = r.str()?;
        let file_name = r.str()?;
        let total = match r.u64()? {
            u64::MAX => None,
            t => Some(t),
        };
        let kind = r.take(1)?[0];
        let v = r.str()?;
        let validator = match kind {
            0 => Validator::None,
            1 => Validator::ETag(v),
            2 => Validator::LastModified(v),
            _ => return None,
        };
        let ranges = r.take(1)?[0] != 0;
        let n = u32::from_le_bytes(r.take(4)?.try_into().ok()?) as usize;
        if n > 1_000_000 {
            return None;
        }
        let mut done = Vec::with_capacity(n);
        let mut prev_end = 0u64;
        for i in 0..n {
            let s = r.u64()?;
            let e = r.u64()?;
            // Must be sorted, disjoint, non-empty, and within total.
            if e <= s || (i > 0 && s < prev_end) || total.is_some_and(|t| e > t) {
                return None;
            }
            prev_end = e;
            done.push((s, e));
        }
        if !r.0.is_empty() {
            return None;
        }
        Some(Self {
            url,
            final_url,
            file_name,
            total,
            validator,
            ranges,
            done,
        })
    }

    pub fn load(path: &Path) -> Option<Self> {
        Self::decode(&fs::read(path).ok()?)
    }

    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("state.tmp");
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&self.encode())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)
    }
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    b.extend_from_slice(&(s.len() as u32).to_le_bytes());
    b.extend_from_slice(s.as_bytes());
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn str(&mut self) -> Option<String> {
        let n = u32::from_le_bytes(self.take(4)?.try_into().ok()?) as usize;
        if n > 64 * 1024 {
            return None;
        }
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ResumeState {
        ResumeState {
            url: "https://h/f.zip".into(),
            final_url: "https://cdn/f.zip".into(),
            file_name: "f.zip".into(),
            total: Some(1000),
            validator: Validator::ETag("\"abc\"".into()),
            ranges: true,
            done: vec![(0, 400), (500, 600)],
        }
    }

    #[test]
    fn roundtrip() {
        let s = sample();
        assert_eq!(ResumeState::decode(&s.encode()), Some(s.clone()));
        let mut u = s;
        u.total = None;
        u.validator = Validator::None;
        u.done.clear();
        assert_eq!(ResumeState::decode(&u.encode()), Some(u));
    }

    #[test]
    fn rejects_every_single_bit_flip() {
        let enc = sample().encode();
        for i in 0..enc.len() {
            for bit in 0..8 {
                let mut c = enc.clone();
                c[i] ^= 1 << bit;
                assert_eq!(ResumeState::decode(&c), None, "flip byte {i} bit {bit}");
            }
        }
    }

    #[test]
    fn rejects_truncation_and_garbage() {
        let enc = sample().encode();
        for n in 0..enc.len() {
            assert_eq!(ResumeState::decode(&enc[..n]), None);
        }
        assert_eq!(ResumeState::decode(b"not a state file at all"), None);
    }

    #[test]
    fn rejects_inconsistent_ranges() {
        for done in [vec![(0, 2000)], vec![(5, 5)], vec![(0, 10), (5, 20)]] {
            let mut s = sample();
            s.done = done;
            assert_eq!(ResumeState::decode(&s.encode()), None);
        }
    }

    #[test]
    fn prefix_and_validators() {
        assert_eq!(sample().done_prefix(), 400);
        assert_eq!(
            Validator::from_headers(Some("W/\"x\""), None),
            Validator::None
        );
        assert_eq!(
            Validator::from_headers(Some("W/\"x\""), Some("Tue, 1 Jan")),
            Validator::LastModified("Tue, 1 Jan".into())
        );
        assert_eq!(
            Validator::from_headers(Some("\"x\""), Some("d")),
            Validator::ETag("\"x\"".into())
        );
    }

    #[test]
    fn atomic_save_and_load() {
        let dir = std::env::temp_dir().join(format!("rivet-state-{}", std::process::id()));
        let p = dir.join("a.state");
        let s = sample();
        s.save_atomic(&p).unwrap();
        assert_eq!(ResumeState::load(&p), Some(s));
        fs::write(&p, b"corrupt").unwrap();
        assert_eq!(ResumeState::load(&p), None);
        let _ = fs::remove_dir_all(dir);
    }
}
