//! Streaming integrity check. SHA-256 uses SHA-NI and BLAKE3 uses AVX2/AVX-512
//! when the CPU has them (both detected at runtime by the crates), CRC32 uses
//! PCLMULQDQ.

use sha2::Digest;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashAlgo {
    Sha256,
    Blake3,
    Crc32,
}

impl HashAlgo {
    pub fn name(self) -> &'static str {
        match self {
            HashAlgo::Sha256 => "SHA-256",
            HashAlgo::Blake3 => "BLAKE3",
            HashAlgo::Crc32 => "CRC32",
        }
    }
    fn digest_len(self) -> usize {
        match self {
            HashAlgo::Sha256 | HashAlgo::Blake3 => 32,
            HashAlgo::Crc32 => 4,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected {
    pub algo: HashAlgo,
    pub digest: Vec<u8>,
}

impl Expected {
    pub fn parse(algo: HashAlgo, hex_str: &str) -> Result<Self, String> {
        let digest = from_hex(hex_str.trim())
            .ok_or_else(|| format!("{} hash is not valid hex", algo.name()))?;
        if digest.len() != algo.digest_len() {
            return Err(format!(
                "{} hash must be {} hex characters, got {}",
                algo.name(),
                algo.digest_len() * 2,
                hex_str.trim().len()
            ));
        }
        Ok(Self { algo, digest })
    }
}

pub enum Hasher {
    Sha256(sha2::Sha256),
    Blake3(Box<blake3::Hasher>),
    Crc32(crc32fast::Hasher),
}

impl Hasher {
    pub fn new(algo: HashAlgo) -> Self {
        match algo {
            HashAlgo::Sha256 => Hasher::Sha256(sha2::Sha256::new()),
            HashAlgo::Blake3 => Hasher::Blake3(Box::new(blake3::Hasher::new())),
            HashAlgo::Crc32 => Hasher::Crc32(crc32fast::Hasher::new()),
        }
    }

    #[inline]
    pub fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Sha256(h) => h.update(data),
            Hasher::Blake3(h) => {
                h.update(data);
            }
            Hasher::Crc32(h) => h.update(data),
        }
    }

    pub fn finalize(self) -> Vec<u8> {
        match self {
            Hasher::Sha256(h) => h.finalize().to_vec(),
            Hasher::Blake3(h) => h.finalize().as_bytes().to_vec(),
            Hasher::Crc32(h) => h.finalize().to_be_bytes().to_vec(),
        }
    }
}

pub struct Hex<'a>(pub &'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

pub fn to_hex(b: &[u8]) -> String {
    Hex(b).to_string()
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    s.as_bytes()
        .chunks(2)
        .map(|p| {
            let h = (p[0] as char).to_digit(16)?;
            let l = (p[1] as char).to_digit(16)?;
            Some((h * 16 + l) as u8)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(a: HashAlgo, data: &[u8]) -> String {
        let mut h = Hasher::new(a);
        // feed in odd pieces to exercise streaming
        for c in data.chunks(3) {
            h.update(c);
        }
        to_hex(&h.finalize())
    }

    #[test]
    fn known_vectors() {
        assert_eq!(
            hash(HashAlgo::Sha256, b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hash(HashAlgo::Blake3, b"abc"),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        assert_eq!(hash(HashAlgo::Crc32, b"123456789"), "cbf43926");
        assert_eq!(
            hash(HashAlgo::Sha256, b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn parse_expected() {
        assert!(Expected::parse(HashAlgo::Crc32, "CBF43926").is_ok());
        assert!(Expected::parse(HashAlgo::Crc32, "cbf4392").is_err());
        assert!(Expected::parse(HashAlgo::Sha256, "zz").is_err());
        assert!(Expected::parse(HashAlgo::Sha256, "abcd").is_err());
    }
}
