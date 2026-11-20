//! HPACK (RFC 7541): decoding with the dynamic table and Huffman strings,
//! and a simple encoder (literals without indexing, raw strings) that never
//! changes the peer's table.

use crate::tables::{HUFFMAN, STATIC};
use std::collections::VecDeque;
use std::sync::OnceLock;

/// Decodes header blocks. One per connection direction (the dynamic table
/// carries over from block to block).
#[derive(Debug)]
pub struct Decoder {
    table: VecDeque<(String, String)>,
    size: usize,
    /// Current maximum (changed by the peer, up to `limit`).
    max: usize,
    /// What we allow (our SETTINGS_HEADER_TABLE_SIZE).
    limit: usize,
}

/// Header blocks larger than this are refused (a sane server sends a few KB).
const MAX_BLOCK_HEADERS: usize = 256 << 10;

impl Decoder {
    pub fn new(limit: usize) -> Self {
        Decoder {
            table: VecDeque::new(),
            size: 0,
            max: limit,
            limit,
        }
    }

    fn get(&self, index: usize) -> Result<(String, String), String> {
        match index {
            0 => Err("header index 0".into()),
            1..=61 => {
                let (n, v) = STATIC[index - 1];
                Ok((n.to_string(), v.to_string()))
            }
            _ => self
                .table
                .get(index - 62)
                .cloned()
                .ok_or_else(|| format!("header index {index} is beyond the table")),
        }
    }

    fn evict(&mut self) {
        while self.size > self.max {
            let (n, v) = self.table.pop_back().expect("size accounting");
            self.size -= n.len() + v.len() + 32;
        }
    }

    fn insert(&mut self, n: String, v: String) {
        let s = n.len() + v.len() + 32;
        if s > self.max {
            // Bigger than the whole table: it empties the table.
            self.table.clear();
            self.size = 0;
            return;
        }
        self.size += s;
        self.table.push_front((n, v));
        self.evict();
    }

    /// Decode one header block (names lower-case as sent).
    pub fn decode(&mut self, mut b: &[u8]) -> Result<Vec<(String, String)>, String> {
        let mut out = Vec::new();
        let mut total = 0usize;
        while let Some(&first) = b.first() {
            if first & 0x80 != 0 {
                let i = int(&mut b, 7)?;
                out.push(self.get(i)?);
            } else if first & 0x40 != 0 {
                let i = int(&mut b, 6)?;
                let name = if i == 0 { string(&mut b)? } else { self.get(i)?.0 };
                let value = string(&mut b)?;
                self.insert(name.clone(), value.clone());
                out.push((name, value));
            } else if first & 0x20 != 0 {
                let m = int(&mut b, 5)?;
                if m > self.limit {
                    return Err(format!("table size {m} above the {} allowed", self.limit));
                }
                self.max = m;
                self.evict();
                continue;
            } else {
                // Literal without indexing (0000) or never indexed (0001).
                let i = int(&mut b, 4)?;
                let name = if i == 0 { string(&mut b)? } else { self.get(i)?.0 };
                let value = string(&mut b)?;
                out.push((name, value));
            }
            let (n, v) = out.last().unwrap();
            total += n.len() + v.len() + 32;
            if total > MAX_BLOCK_HEADERS {
                return Err("headers too large".into());
            }
        }
        Ok(out)
    }
}

/// An integer with an `n`-bit prefix (RFC 7541 5.1).
fn int(b: &mut &[u8], n: u8) -> Result<usize, String> {
    let mask = (1u16 << n) as usize - 1;
    let (&first, rest) = b.split_first().ok_or("truncated integer")?;
    *b = rest;
    let mut v = first as usize & mask;
    if v < mask {
        return Ok(v);
    }
    let mut shift = 0;
    loop {
        let (&x, rest) = b.split_first().ok_or("truncated integer")?;
        *b = rest;
        if shift > 28 {
            return Err("integer too large".into());
        }
        v += ((x & 0x7f) as usize) << shift;
        shift += 7;
        if x & 0x80 == 0 {
            return Ok(v);
        }
    }
}

fn string(b: &mut &[u8]) -> Result<String, String> {
    let huff = b.first().ok_or("truncated string")? & 0x80 != 0;
    let len = int(b, 7)?;
    if b.len() < len {
        return Err("truncated string".into());
    }
    let (s, rest) = b.split_at(len);
    *b = rest;
    let bytes = if huff { huffman_decode(s)? } else { s.to_vec() };
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The Huffman code as a binary tree: node -> [child for 0, child for 1].
/// Leaves are `LEAF | symbol`.
const LEAF: u16 = 0x8000;

fn tree() -> &'static Vec<[u16; 2]> {
    static T: OnceLock<Vec<[u16; 2]>> = OnceLock::new();
    T.get_or_init(|| {
        let mut nodes: Vec<[u16; 2]> = vec![[0, 0]];
        for (sym, &(code, len)) in HUFFMAN.iter().enumerate() {
            let mut at = 0usize;
            for i in (0..len).rev() {
                let bit = ((code >> i) & 1) as usize;
                if i == 0 {
                    nodes[at][bit] = LEAF | sym as u16;
                } else {
                    if nodes[at][bit] == 0 {
                        nodes.push([0, 0]);
                        nodes[at][bit] = (nodes.len() - 1) as u16;
                    }
                    at = nodes[at][bit] as usize;
                }
            }
        }
        nodes
    })
}

/// Decode a Huffman-coded string (RFC 7541 5.2).
pub fn huffman_decode(src: &[u8]) -> Result<Vec<u8>, String> {
    let t = tree();
    let mut out = Vec::with_capacity(src.len() * 8 / 5);
    let (mut at, mut depth, mut all_ones) = (0usize, 0u32, true);
    for &byte in src {
        for i in (0..8).rev() {
            let bit = (byte >> i) & 1;
            let next = t[at][bit as usize];
            depth += 1;
            all_ones &= bit == 1;
            if next & LEAF != 0 {
                let sym = next & !LEAF;
                if sym == 256 {
                    return Err("EOS in a Huffman string".into());
                }
                out.push(sym as u8);
                (at, depth, all_ones) = (0, 0, true);
            } else if next == 0 {
                return Err("invalid Huffman code".into());
            } else {
                at = next as usize;
            }
        }
    }
    // Padding: at most 7 bits, all ones (a prefix of EOS).
    if depth > 7 || !all_ones {
        return Err("bad Huffman padding".into());
    }
    Ok(out)
}

fn put_int(out: &mut Vec<u8>, flags: u8, n: u8, mut v: usize) {
    let mask = (1usize << n) - 1;
    if v < mask {
        out.push(flags | v as u8);
        return;
    }
    out.push(flags | mask as u8);
    v -= mask;
    while v >= 128 {
        out.push((v % 128) as u8 | 0x80);
        v /= 128;
    }
    out.push(v as u8);
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_int(out, 0, 7, s.len());
    out.extend_from_slice(s.as_bytes());
}

/// Encode headers as literals without indexing (raw strings), naming them
/// by static-table index where one exists. Never touches the peer's dynamic
/// table, so it can't get out of step.
pub fn encode(headers: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (n, v) in headers {
        if let Some(i) = STATIC.iter().position(|(sn, sv)| sn == n && sv == v) {
            put_int(&mut out, 0x80, 7, i + 1);
            continue;
        }
        match STATIC.iter().position(|(sn, _)| sn == n) {
            Some(i) => put_int(&mut out, 0x00, 4, i + 1),
            None => {
                out.push(0x00);
                put_str(&mut out, n);
            }
        }
        put_str(&mut out, v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vectors::VECTORS;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn rfc_examples_decode() {
        for (group, size, seq) in VECTORS {
            let mut d = Decoder::new(*size);
            for (i, (h, want)) in seq.iter().enumerate() {
                let got = d.decode(&hex(h)).unwrap_or_else(|e| panic!("{group}.{}: {e}", i + 1));
                let want: Vec<(String, String)> = want.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
                assert_eq!(got, want, "{group}.{}", i + 1);
            }
            // Eviction happened as in the RFC for the 256-byte tables.
            assert!(d.size <= *size, "{group}");
        }
    }

    #[test]
    fn integers_and_huffman_edges() {
        // RFC 7541 C.1: 10 with a 5-bit prefix, 1337 with a 5-bit prefix, 42 with 8.
        let mut v = Vec::new();
        put_int(&mut v, 0, 5, 10);
        assert_eq!(v, [0x0a]);
        v.clear();
        put_int(&mut v, 0, 5, 1337);
        assert_eq!(v, [0x1f, 0x9a, 0x0a]);
        assert_eq!(int(&mut &v[..], 5).unwrap(), 1337);
        assert!(int(&mut &[0x1f, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01][..], 5).is_err());
        assert!(int(&mut &[0x1f, 0x80][..], 5).is_err());
        // "www.example.com" (C.4.1) and bad padding / EOS.
        assert_eq!(huffman_decode(&hex("f1e3c2e5f23a6ba0ab90f4ff")).unwrap(), b"www.example.com");
        assert!(huffman_decode(&[0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(huffman_decode(&hex("f1e3c2e5f23a6ba0ab90f4fe")).is_err());
    }

    #[test]
    fn encoder_output_decodes() {
        let h = [
            (":method", "GET"),
            (":scheme", "https"),
            (":authority", "example.org:8443"),
            (":path", "/files/a b.zip?x=1"),
            ("user-agent", "rivet/0.1"),
            ("range", "bytes=100-"),
            ("x-custom", "v".repeat(300).leak() as &str),
        ];
        let block = encode(&h);
        let got = Decoder::new(4096).decode(&block).unwrap();
        assert_eq!(got.len(), h.len());
        for ((n, v), (gn, gv)) in h.iter().zip(&got) {
            assert_eq!((*n, *v), (gn.as_str(), gv.as_str()));
        }
        // Indexed fields for exact static matches.
        assert_eq!(encode(&[(":method", "GET")]), [0x82]);
        // Garbage and out-of-range indexes fail cleanly.
        assert!(Decoder::new(4096).decode(&[0xff, 0x7f]).is_err());
        assert!(Decoder::new(4096).decode(&[0x80]).is_err());
        assert!(Decoder::new(4096).decode(&[0x3f, 0xe1, 0x1f]).is_ok()); // table size 4096: allowed
        assert!(Decoder::new(4096).decode(&[0x3f, 0xe2, 0x1f]).is_err()); // 4097: above the limit
    }
}
