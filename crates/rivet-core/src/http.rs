//! Minimal blocking HTTP/1.1 client connection.
//!
//! The body is read straight into caller-provided buffers (pooled, aligned), so
//! the download hot loop does no allocation and no extra copy beyond what TLS
//! decryption needs. Header parsing uses `httparse`.

use crate::url::Url;
use std::io::{self, Read, Write};

const RBUF: usize = 16 * 1024;
const MAX_HEADERS: usize = 96;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyKind {
    Empty,
    Length(u64),
    Chunked,
    UntilClose,
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    /// Header names lower-cased.
    pub headers: Vec<(String, String)>,
    pub body: BodyKind,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Chunk {
    Size,
    Data(u64),
    DataEnd,
    Trailer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Body {
    None,
    Length(u64),
    UntilClose,
    Chunked(Chunk),
    Done,
}

pub struct Conn<S> {
    io: S,
    rbuf: Box<[u8]>,
    rpos: usize,
    rlen: usize,
    body: Body,
    wbuf: Vec<u8>,
    keep_alive: bool,
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

impl<S: Read + Write> Conn<S> {
    pub fn new(io: S) -> Self {
        Self {
            io,
            rbuf: vec![0u8; RBUF].into_boxed_slice(),
            rpos: 0,
            rlen: 0,
            body: Body::None,
            wbuf: Vec::with_capacity(512),
            keep_alive: false,
        }
    }

    /// True if the last response was fully read and the server allows another
    /// request on this connection.
    pub fn reusable(&self) -> bool {
        self.keep_alive && matches!(self.body, Body::Done)
    }

    pub fn send_request(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
    ) -> io::Result<()> {
        self.wbuf.clear();
        let w = &mut self.wbuf;
        w.extend_from_slice(method.as_bytes());
        w.push(b' ');
        w.extend_from_slice(url.path_and_query.as_bytes());
        w.extend_from_slice(b" HTTP/1.1\r\nHost: ");
        w.extend_from_slice(url.host_header().as_bytes());
        w.extend_from_slice(b"\r\n");
        for (k, v) in headers {
            if v.contains(['\r', '\n']) {
                return Err(bad("header value contains a line break"));
            }
            w.extend_from_slice(k.as_bytes());
            w.extend_from_slice(b": ");
            w.extend_from_slice(v.as_bytes());
            w.extend_from_slice(b"\r\n");
        }
        w.extend_from_slice(b"\r\n");
        self.io.write_all(&self.wbuf)?;
        self.io.flush()
    }

    /// Read the response head (skipping 1xx interim responses) and set up body framing.
    pub fn read_response(&mut self, is_head: bool) -> io::Result<Response> {
        loop {
            if self.rlen > self.rpos {
                let mut hdrs = [httparse::EMPTY_HEADER; MAX_HEADERS];
                let mut r = httparse::Response::new(&mut hdrs);
                match r.parse(&self.rbuf[self.rpos..self.rlen]) {
                    Ok(httparse::Status::Complete(n)) => {
                        let status = r.code.unwrap_or(0);
                        let http11 = r.version == Some(1);
                        let reason = r.reason.unwrap_or("").to_string();
                        let headers: Vec<(String, String)> = r
                            .headers
                            .iter()
                            .map(|h| {
                                (
                                    h.name.to_ascii_lowercase(),
                                    String::from_utf8_lossy(h.value).trim().to_string(),
                                )
                            })
                            .collect();
                        self.rpos += n;
                        if (100..200).contains(&status) && status != 101 {
                            continue;
                        }
                        let mut resp = Response {
                            status,
                            reason,
                            headers,
                            body: BodyKind::Empty,
                        };
                        resp.body = body_kind(&resp, is_head)?;
                        let conn_hdr = resp.header("connection").unwrap_or("");
                        let has = |t: &str| {
                            conn_hdr
                                .split(',')
                                .any(|x| x.trim().eq_ignore_ascii_case(t))
                        };
                        self.keep_alive = resp.body != BodyKind::UntilClose
                            && if http11 {
                                !has("close")
                            } else {
                                has("keep-alive")
                            };
                        self.body = match resp.body {
                            BodyKind::Empty => Body::Done,
                            BodyKind::Length(0) => Body::Done,
                            BodyKind::Length(n) => Body::Length(n),
                            BodyKind::Chunked => Body::Chunked(Chunk::Size),
                            BodyKind::UntilClose => Body::UntilClose,
                        };
                        return Ok(resp);
                    }
                    Ok(httparse::Status::Partial) => {}
                    Err(e) => return Err(bad(&format!("malformed HTTP response: {e}"))),
                }
            }
            if self.fill()? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the server closed the connection before sending a response",
                ));
            }
        }
    }

    /// Read body bytes into `out`. Returns 0 at the end of the body. A body that
    /// ends early fails with `UnexpectedEof`.
    pub fn read_body(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            match self.body {
                Body::None | Body::Done => return Ok(0),
                Body::Length(rem) => {
                    let max = (out.len() as u64).min(rem) as usize;
                    let n = self.read_raw(&mut out[..max])?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!(
                                "connection closed with {rem} bytes of the response still missing"
                            ),
                        ));
                    }
                    let rem = rem - n as u64;
                    self.body = if rem == 0 {
                        Body::Done
                    } else {
                        Body::Length(rem)
                    };
                    return Ok(n);
                }
                Body::UntilClose => {
                    let n = self.read_raw(out)?;
                    if n == 0 {
                        self.body = Body::Done;
                    }
                    return Ok(n);
                }
                Body::Chunked(Chunk::Size) => {
                    let (s, e) = self.read_line()?;
                    let size = parse_chunk_size(&self.rbuf[s..e])?;
                    self.body = Body::Chunked(if size == 0 {
                        Chunk::Trailer
                    } else {
                        Chunk::Data(size)
                    });
                }
                Body::Chunked(Chunk::Data(rem)) => {
                    let max = (out.len() as u64).min(rem) as usize;
                    let n = self.read_raw(&mut out[..max])?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "connection closed inside a chunk",
                        ));
                    }
                    let rem = rem - n as u64;
                    self.body = Body::Chunked(if rem == 0 {
                        Chunk::DataEnd
                    } else {
                        Chunk::Data(rem)
                    });
                    return Ok(n);
                }
                Body::Chunked(Chunk::DataEnd) => {
                    let (s, e) = self.read_line()?;
                    if s != e {
                        return Err(bad("chunk data not followed by CRLF"));
                    }
                    self.body = Body::Chunked(Chunk::Size);
                }
                Body::Chunked(Chunk::Trailer) => {
                    let (s, e) = self.read_line()?;
                    if s == e {
                        self.body = Body::Done;
                        return Ok(0);
                    }
                }
            }
        }
    }

    pub fn body_done(&self) -> bool {
        matches!(self.body, Body::Done | Body::None)
    }

    fn read_raw(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.rpos < self.rlen {
            let n = out.len().min(self.rlen - self.rpos);
            out[..n].copy_from_slice(&self.rbuf[self.rpos..self.rpos + n]);
            self.rpos += n;
            return Ok(n);
        }
        loop {
            match self.io.read(out) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => return r,
            }
        }
    }

    /// Compact and read more into `rbuf`. Returns bytes read (0 = EOF).
    fn fill(&mut self) -> io::Result<usize> {
        if self.rpos > 0 {
            self.rbuf.copy_within(self.rpos..self.rlen, 0);
            self.rlen -= self.rpos;
            self.rpos = 0;
        }
        if self.rlen == self.rbuf.len() {
            return Err(bad("response header or chunk line too large"));
        }
        loop {
            match self.io.read(&mut self.rbuf[self.rlen..]) {
                Ok(n) => {
                    self.rlen += n;
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Return the index range of the next line (without CR/LF) in `rbuf` and
    /// consume it.
    fn read_line(&mut self) -> io::Result<(usize, usize)> {
        let mut scanned = 0;
        loop {
            if let Some(i) = self.rbuf[self.rpos + scanned..self.rlen]
                .iter()
                .position(|&b| b == b'\n')
            {
                let lf = self.rpos + scanned + i;
                let start = self.rpos;
                let end = if lf > start && self.rbuf[lf - 1] == b'\r' {
                    lf - 1
                } else {
                    lf
                };
                self.rpos = lf + 1;
                return Ok((start, end));
            }
            // `scanned` is relative to rpos, so it stays valid when fill() compacts.
            scanned = self.rlen - self.rpos;
            if self.fill()? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed in chunk framing",
                ));
            }
        }
    }
}

fn body_kind(r: &Response, is_head: bool) -> io::Result<BodyKind> {
    if is_head || r.status == 204 || r.status == 304 || (100..200).contains(&r.status) {
        return Ok(BodyKind::Empty);
    }
    if let Some(te) = r.header("transfer-encoding") {
        let last = te.rsplit(',').next().unwrap_or("").trim();
        if last.eq_ignore_ascii_case("chunked") {
            return Ok(BodyKind::Chunked);
        }
        return Ok(BodyKind::UntilClose);
    }
    let mut len: Option<u64> = None;
    for (k, v) in &r.headers {
        if k == "content-length" {
            for part in v.split(',') {
                let n: u64 = part
                    .trim()
                    .parse()
                    .map_err(|_| bad("invalid Content-Length"))?;
                if len.is_some_and(|l| l != n) {
                    return Err(bad("conflicting Content-Length headers"));
                }
                len = Some(n);
            }
        }
    }
    Ok(match len {
        Some(n) => BodyKind::Length(n),
        None => BodyKind::UntilClose,
    })
}

fn parse_chunk_size(line: &[u8]) -> io::Result<u64> {
    let mut v: u64 = 0;
    let mut digits = 0;
    for &c in line {
        let d = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            b';' | b' ' | b'\t' => break,
            _ => return Err(bad("invalid chunk size")),
        };
        v = v
            .checked_mul(16)
            .and_then(|v| v.checked_add(d as u64))
            .ok_or_else(|| bad("chunk size overflow"))?;
        digits += 1;
    }
    if digits == 0 {
        return Err(bad("empty chunk size"));
    }
    Ok(v)
}

/// Parse `Content-Range: bytes START-END/TOTAL` (TOTAL may be `*`).
pub fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let (s, e) = range.trim().split_once('-')?;
    let s: u64 = s.trim().parse().ok()?;
    let e: u64 = e.trim().parse().ok()?;
    if e < s {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        t => {
            let t: u64 = t.parse().ok()?;
            if e >= t {
                return None;
            }
            Some(t)
        }
    };
    Some((s, e, total))
}

/// Parse `Content-Range: bytes */TOTAL` from a 416 response.
pub fn parse_unsatisfied_range(v: &str) -> Option<u64> {
    let rest = v.trim().strip_prefix("bytes")?.trim_start();
    rest.strip_prefix("*/")?.trim().parse().ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// In-memory stream that hands out at most `step` bytes per read.
    pub struct Mock {
        pub input: Vec<u8>,
        pub pos: usize,
        pub step: usize,
        pub written: Vec<u8>,
    }
    impl Mock {
        pub fn new(input: &[u8], step: usize) -> Self {
            Self {
                input: input.to_vec(),
                pos: 0,
                step,
                written: vec![],
            }
        }
    }
    impl Read for Mock {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.step).min(self.input.len() - self.pos);
            buf[..n].copy_from_slice(&self.input[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }
    impl Write for Mock {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn read_all(c: &mut Conn<Mock>, chunk: usize) -> io::Result<Vec<u8>> {
        let mut out = vec![];
        let mut buf = vec![0u8; chunk];
        loop {
            let n = c.read_body(&mut buf)?;
            if n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&buf[..n]);
        }
    }

    #[test]
    fn content_length_body() {
        for step in [1, 3, 7, 4096] {
            let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nETag: \"x\"\r\n\r\nhello world";
            let mut c = Conn::new(Mock::new(raw, step));
            let r = c.read_response(false).unwrap();
            assert_eq!(r.status, 200);
            assert_eq!(r.header("ETAG"), Some("\"x\""));
            assert_eq!(r.body, BodyKind::Length(11));
            assert_eq!(read_all(&mut c, 4).unwrap(), b"hello world");
        }
    }

    #[test]
    fn chunked_body_with_extensions_and_trailers() {
        for step in [1, 2, 5, 100] {
            let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n\
                        5;ext=1\r\nhello\r\n1\r\n \r\nA\r\n0123456789\r\n0\r\nX-T: y\r\n\r\n";
            let mut c = Conn::new(Mock::new(raw, step));
            let r = c.read_response(false).unwrap();
            assert_eq!(r.body, BodyKind::Chunked);
            assert_eq!(read_all(&mut c, 3).unwrap(), b"hello 0123456789");
            assert!(c.body_done());
        }
    }

    #[test]
    fn skips_100_continue_and_handles_head() {
        let raw = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n";
        let mut c = Conn::new(Mock::new(raw, 9));
        let r = c.read_response(true).unwrap();
        assert_eq!((r.status, r.body), (200, BodyKind::Empty));
        assert_eq!(read_all(&mut c, 8).unwrap(), b"");
    }

    #[test]
    fn truncated_bodies_fail() {
        let mut c = Conn::new(Mock::new(
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc",
            64,
        ));
        c.read_response(false).unwrap();
        let e = read_all(&mut c, 64).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);

        let mut c = Conn::new(Mock::new(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab",
            64,
        ));
        c.read_response(false).unwrap();
        assert!(read_all(&mut c, 64).is_err());
    }

    #[test]
    fn malformed_responses_fail() {
        for raw in [
            &b"garbage\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
        ] {
            let mut c = Conn::new(Mock::new(raw, 64));
            assert!(
                c.read_response(false).is_err(),
                "{:?}",
                String::from_utf8_lossy(raw)
            );
        }
        let mut c = Conn::new(Mock::new(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
            64,
        ));
        c.read_response(false).unwrap();
        assert!(read_all(&mut c, 8).is_err());
        let mut c = Conn::new(Mock::new(b"HTTP/1.1 200 OK", 64));
        assert_eq!(
            c.read_response(false).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn keep_alive_detection() {
        let cases: [(&[u8], bool); 4] = [
            (b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", true),
            (
                b"HTTP/1.1 200 OK\r\nConnection: Close\r\nContent-Length: 2\r\n\r\nok",
                false,
            ),
            (b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok", false),
            (
                b"HTTP/1.0 200 OK\r\nConnection: keep-alive\r\nContent-Length: 2\r\n\r\nok",
                true,
            ),
        ];
        for (raw, want) in cases {
            let mut c = Conn::new(Mock::new(raw, 64));
            c.read_response(false).unwrap();
            assert!(!c.reusable(), "not reusable before the body is read");
            read_all(&mut c, 8).unwrap();
            assert_eq!(c.reusable(), want, "{}", String::from_utf8_lossy(raw));
        }
    }

    #[test]
    fn until_close_body() {
        let mut c = Conn::new(Mock::new(b"HTTP/1.0 200 OK\r\n\r\nstream until close", 4));
        let r = c.read_response(false).unwrap();
        assert_eq!(r.body, BodyKind::UntilClose);
        assert_eq!(read_all(&mut c, 5).unwrap(), b"stream until close");
    }

    #[test]
    fn writes_request() {
        let mut c = Conn::new(Mock::new(b"", 1));
        let u = Url::parse("http://h:81/p?q").unwrap();
        c.send_request("GET", &u, &[("Range", "bytes=5-")]).unwrap();
        assert_eq!(
            c.io.written,
            b"GET /p?q HTTP/1.1\r\nHost: h:81\r\nRange: bytes=5-\r\n\r\n"
        );
        assert!(c.send_request("GET", &u, &[("X", "a\r\nb")]).is_err());
    }

    #[test]
    fn content_range_parsing() {
        assert_eq!(
            parse_content_range("bytes 0-99/1000"),
            Some((0, 99, Some(1000)))
        );
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((5, 9, None)));
        assert_eq!(parse_content_range("bytes 9-5/10"), None);
        assert_eq!(parse_content_range("bytes 0-10/10"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
        assert_eq!(parse_unsatisfied_range("bytes */0"), Some(0));
    }
}
