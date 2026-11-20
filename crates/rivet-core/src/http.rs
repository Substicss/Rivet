//! Minimal blocking HTTP client connection: HTTP/1.1, and HTTP/2 for servers
//! that require it (one request at a time per connection; parallel segments
//! use separate connections either way).
//!
//! The body is read straight into caller-provided buffers (pooled, aligned), so
//! the download hot loop does no allocation and no extra copy beyond what TLS
//! decryption needs. HTTP/1.1 header parsing uses `httparse`; HTTP/2 framing
//! and HPACK come from `rivet-h2`.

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
    /// HTTP/2: DATA frames until END_STREAM.
    H2,
    Done,
}

/// Per-stream receive window we grant (SETTINGS_INITIAL_WINDOW_SIZE).
const H2_STREAM_WINDOW: u32 = 8 << 20;
/// Connection receive window we grant.
const H2_CONN_WINDOW: u32 = 16 << 20;
/// Largest frame we accept (SETTINGS_MAX_FRAME_SIZE).
const H2_MAX_FRAME: u32 = 1 << 20;
/// Our HPACK table size (the default).
const H2_TABLE: usize = 4096;

/// HTTP/2 connection state.
struct H2 {
    dec: rivet_h2::hpack::Decoder,
    next_stream: u32,
    /// The stream of the current request (0 = none yet).
    stream: u32,
    /// DATA bytes left in the current frame, then padding to skip.
    data_left: u32,
    pad_left: u32,
    /// The current DATA frame ends the stream.
    end_after: bool,
    /// Bytes received since our last WINDOW_UPDATE (connection, stream).
    unacked_conn: u32,
    unacked_stream: u32,
    /// GOAWAY: the last stream the server will still answer.
    goaway: Option<u32>,
    /// Content-Length, to check the body against.
    expect: Option<u64>,
    got: u64,
}

pub struct Conn<S> {
    io: S,
    rbuf: Box<[u8]>,
    rpos: usize,
    rlen: usize,
    body: Body,
    wbuf: Vec<u8>,
    keep_alive: bool,
    h2: Option<Box<H2>>,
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
            h2: None,
        }
    }

    /// An HTTP/2 connection (negotiated with ALPN, or known in advance):
    /// sends the preface and our settings.
    pub fn new_h2(io: S) -> io::Result<Self> {
        use rivet_h2 as h;
        let mut c = Self::new(io);
        c.h2 = Some(Box::new(H2 {
            dec: h::hpack::Decoder::new(H2_TABLE),
            next_stream: 1,
            stream: 0,
            data_left: 0,
            pad_left: 0,
            end_after: false,
            unacked_conn: 0,
            unacked_stream: 0,
            goaway: None,
            expect: None,
            got: 0,
        }));
        let mut w = h::PREFACE.to_vec();
        w.extend(h::frame(
            h::SETTINGS,
            0,
            0,
            &h::settings(&[
                (h::SETTINGS_ENABLE_PUSH, 0),
                (h::SETTINGS_INITIAL_WINDOW_SIZE, H2_STREAM_WINDOW),
                (h::SETTINGS_MAX_FRAME_SIZE, H2_MAX_FRAME),
            ]),
        ));
        w.extend(h::window_update(0, H2_CONN_WINDOW - 65_535));
        c.io.write_all(&w)?;
        c.io.flush()?;
        Ok(c)
    }

    pub fn is_h2(&self) -> bool {
        self.h2.is_some()
    }

    /// True if the last response was fully read and the server allows another
    /// request on this connection.
    pub fn reusable(&self) -> bool {
        if let Some(h) = &self.h2 {
            return h.goaway.is_none() && matches!(self.body, Body::Done);
        }
        self.keep_alive && matches!(self.body, Body::Done)
    }

    pub fn send_request(
        &mut self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
    ) -> io::Result<()> {
        if self.h2.is_some() {
            return self.h2_send(method, url, headers);
        }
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
        if self.h2.is_some() {
            return self.h2_response(is_head);
        }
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
        if self.body == Body::H2 {
            return self.h2_body(out);
        }
        loop {
            match self.body {
                Body::H2 => unreachable!(),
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

    // ---- HTTP/2 ------------------------------------------------------------

    fn read_exact_raw(&mut self, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.read_raw(buf)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the server closed the HTTP/2 connection",
                ));
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }

    fn h2_head(&mut self) -> io::Result<rivet_h2::Head> {
        let mut b = [0u8; 9];
        self.read_exact_raw(&mut b)?;
        let h = rivet_h2::Head::parse(&b);
        if h.len > H2_MAX_FRAME {
            return Err(bad("HTTP/2 frame larger than allowed"));
        }
        Ok(h)
    }

    fn h2_payload(&mut self, len: u32) -> io::Result<Vec<u8>> {
        let mut v = vec![0u8; len as usize];
        self.read_exact_raw(&mut v)?;
        Ok(v)
    }

    fn h2_skip(&mut self, mut len: u32) -> io::Result<()> {
        let mut tmp = [0u8; 4096];
        while len > 0 {
            let n = (len as usize).min(tmp.len());
            self.read_exact_raw(&mut tmp[..n])?;
            len -= n as u32;
        }
        Ok(())
    }

    fn h2_write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.io.write_all(bytes)?;
        self.io.flush()
    }

    fn h2_send(&mut self, method: &str, url: &Url, headers: &[(&str, &str)]) -> io::Result<()> {
        let h = self.h2.as_mut().unwrap();
        if h.goaway.is_some() {
            return Err(bad("the server is closing this HTTP/2 connection"));
        }
        if h.stream != 0 && self.body != Body::Done {
            return Err(bad("the previous HTTP/2 response isn't finished"));
        }
        let stream = h.next_stream;
        h.next_stream += 2;
        h.stream = stream;
        (h.data_left, h.pad_left, h.end_after, h.unacked_stream, h.expect, h.got) = (0, 0, false, 0, None, 0);
        let scheme = if url.scheme == crate::url::Scheme::Https { "https" } else { "http" };
        let authority = url.host_header();
        let names: Vec<String> = headers.iter().map(|(k, _)| k.to_ascii_lowercase()).collect();
        let mut list: Vec<(&str, &str)> = vec![
            (":method", method),
            (":scheme", scheme),
            (":authority", &authority),
            (":path", &url.path_and_query),
        ];
        for ((_, v), n) in headers.iter().zip(&names) {
            if v.contains(['\r', '\n']) {
                return Err(bad("header value contains a line break"));
            }
            // Connection-specific headers don't exist in HTTP/2.
            if matches!(
                n.as_str(),
                "host" | "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade" | "te"
            ) {
                continue;
            }
            list.push((n, v));
        }
        let block = rivet_h2::hpack::encode(&list);
        if block.len() > 16_384 {
            return Err(bad("request headers too large"));
        }
        let f = rivet_h2::frame(
            rivet_h2::HEADERS,
            rivet_h2::END_HEADERS | rivet_h2::END_STREAM,
            stream,
            &block,
        );
        self.body = Body::None;
        self.h2_write(&f)
    }

    /// Frames that aren't about our stream's headers or data. Returns an
    /// error for what ends our stream or connection.
    fn h2_other(&mut self, head: rivet_h2::Head) -> io::Result<()> {
        use rivet_h2 as h;
        let ours = self.h2.as_ref().unwrap().stream;
        match head.kind {
            h::SETTINGS => {
                let p = self.h2_payload(head.len)?;
                if head.flags & h::ACK == 0 {
                    if p.len() % 6 != 0 {
                        return Err(bad("malformed HTTP/2 SETTINGS"));
                    }
                    self.h2_write(&h::frame(h::SETTINGS, h::ACK, 0, &[]))?;
                }
            }
            h::PING => {
                let p = self.h2_payload(head.len)?;
                if head.flags & h::ACK == 0 {
                    self.h2_write(&h::frame(h::PING, h::ACK, 0, &p))?;
                }
            }
            h::GOAWAY => {
                let p = self.h2_payload(head.len)?;
                if p.len() < 8 {
                    return Err(bad("malformed HTTP/2 GOAWAY"));
                }
                let last = u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & 0x7fff_ffff;
                let code = u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
                self.h2.as_mut().unwrap().goaway = Some(last);
                if last < ours {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("the server closed the HTTP/2 connection ({})", h::error_name(code)),
                    ));
                }
            }
            h::RST_STREAM => {
                let p = self.h2_payload(head.len)?;
                if head.stream == ours && p.len() >= 4 {
                    let code = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        format!("the server reset the HTTP/2 stream ({})", h::error_name(code)),
                    ));
                }
            }
            h::PUSH_PROMISE => return Err(bad("HTTP/2 server push, which Rivet turned off")),
            h::DATA => {
                // Another (abandoned) stream's data still counts for the
                // connection's window.
                self.h2_skip(head.len)?;
                self.h2.as_mut().unwrap().unacked_conn += head.len;
                self.h2_window()?;
            }
            h::HEADERS => {
                // Decode anyway: the compression state is shared.
                let block = self.h2_block(head)?;
                self.h2.as_mut().unwrap().dec.decode(&block).map_err(|e| bad(&format!("HTTP/2 headers: {e}")))?;
            }
            _ => self.h2_skip(head.len)?, // WINDOW_UPDATE, PRIORITY, unknown
        }
        Ok(())
    }

    /// A HEADERS frame's whole header block (with any CONTINUATION frames).
    fn h2_block(&mut self, head: rivet_h2::Head) -> io::Result<Vec<u8>> {
        use rivet_h2 as h;
        let p = self.h2_payload(head.len)?;
        let mut s = &p[..];
        let mut pad = 0usize;
        if head.flags & h::PADDED != 0 {
            pad = *s.first().ok_or_else(|| bad("malformed HTTP/2 HEADERS"))? as usize;
            s = &s[1..];
        }
        if head.flags & h::PRIORITY_FLAG != 0 {
            s = s.get(5..).ok_or_else(|| bad("malformed HTTP/2 HEADERS"))?;
        }
        let mut block = s.get(..s.len().checked_sub(pad).ok_or_else(|| bad("bad HTTP/2 padding"))?)
            .ok_or_else(|| bad("bad HTTP/2 padding"))?
            .to_vec();
        let mut flags = head.flags;
        while flags & h::END_HEADERS == 0 {
            let c = self.h2_head()?;
            if c.kind != h::CONTINUATION || c.stream != head.stream {
                return Err(bad("HTTP/2 headers interrupted"));
            }
            block.extend(self.h2_payload(c.len)?);
            if block.len() > 256 << 10 {
                return Err(bad("HTTP/2 headers too large"));
            }
            flags = c.flags;
        }
        Ok(block)
    }

    fn h2_response(&mut self, is_head: bool) -> io::Result<Response> {
        use rivet_h2 as h;
        loop {
            let head = self.h2_head()?;
            let ours = self.h2.as_ref().unwrap().stream;
            if head.stream != ours || head.kind != h::HEADERS {
                if head.kind == h::DATA && head.stream == ours {
                    return Err(bad("HTTP/2 data before the response headers"));
                }
                self.h2_other(head)?;
                continue;
            }
            let block = self.h2_block(head)?;
            let st = self.h2.as_mut().unwrap();
            let fields = st.dec.decode(&block).map_err(|e| bad(&format!("HTTP/2 headers: {e}")))?;
            let status: u16 = fields
                .iter()
                .find(|(n, _)| n == ":status")
                .and_then(|(_, v)| v.parse().ok())
                .ok_or_else(|| bad("HTTP/2 response without a status"))?;
            let ended = head.flags & h::END_STREAM != 0;
            if (100..200).contains(&status) && !ended {
                continue;
            }
            let headers: Vec<(String, String)> = fields
                .into_iter()
                .filter(|(n, _)| !n.starts_with(':'))
                .map(|(n, v)| (n.to_ascii_lowercase(), v.trim().to_string()))
                .collect();
            let mut resp = Response {
                status,
                reason: String::new(),
                headers,
                body: BodyKind::Empty,
            };
            let len = resp.header("content-length").and_then(|v| v.parse::<u64>().ok());
            st.expect = len.filter(|_| !is_head);
            st.got = 0;
            resp.body = if ended || is_head || status == 204 || status == 304 {
                BodyKind::Empty
            } else {
                match len {
                    Some(n) => BodyKind::Length(n),
                    None => BodyKind::UntilClose,
                }
            };
            self.body = if ended { Body::Done } else { Body::H2 };
            if ended {
                self.h2_finish()?;
            }
            return Ok(resp);
        }
    }

    /// Give the server more window once half of it is used.
    fn h2_window(&mut self) -> io::Result<()> {
        let h = self.h2.as_mut().unwrap();
        let mut w = Vec::new();
        if h.unacked_conn >= H2_CONN_WINDOW / 2 {
            w.extend(rivet_h2::window_update(0, h.unacked_conn));
            h.unacked_conn = 0;
        }
        if h.unacked_stream >= H2_STREAM_WINDOW / 2 && self.body == Body::H2 {
            w.extend(rivet_h2::window_update(h.stream, h.unacked_stream));
            h.unacked_stream = 0;
        }
        if w.is_empty() { Ok(()) } else { self.h2_write(&w) }
    }

    fn h2_finish(&mut self) -> io::Result<()> {
        self.body = Body::Done;
        let h = self.h2.as_ref().unwrap();
        if let Some(n) = h.expect
            && n != h.got
        {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("HTTP/2 body was {} bytes, not the {n} announced", h.got),
            ));
        }
        Ok(())
    }

    fn h2_body(&mut self, out: &mut [u8]) -> io::Result<usize> {
        use rivet_h2 as h;
        loop {
            let st = self.h2.as_ref().unwrap();
            if st.data_left > 0 {
                let want = out.len().min(st.data_left as usize);
                let n = self.read_raw(&mut out[..want])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the HTTP/2 connection closed inside a response",
                    ));
                }
                let st = self.h2.as_mut().unwrap();
                st.data_left -= n as u32;
                st.got += n as u64;
                if st.data_left == 0 {
                    let (pad, end) = (st.pad_left, st.end_after);
                    st.pad_left = 0;
                    self.h2_skip(pad)?;
                    if end {
                        self.h2_finish()?;
                    }
                }
                self.h2_window()?;
                return Ok(n);
            }
            let head = self.h2_head()?;
            let ours = self.h2.as_ref().unwrap().stream;
            match head.kind {
                h::DATA if head.stream == ours => {
                    let st = self.h2.as_mut().unwrap();
                    st.unacked_conn += head.len;
                    st.unacked_stream += head.len;
                    let mut len = head.len;
                    let mut pad = 0u32;
                    if head.flags & h::PADDED != 0 {
                        let mut b = [0u8; 1];
                        self.read_exact_raw(&mut b)?;
                        pad = b[0] as u32;
                        len = len.checked_sub(1 + pad).ok_or_else(|| bad("bad HTTP/2 padding"))?;
                    }
                    let st = self.h2.as_mut().unwrap();
                    st.data_left = len;
                    st.pad_left = pad;
                    st.end_after = head.flags & h::END_STREAM != 0;
                    if len == 0 {
                        self.h2_skip(pad)?;
                        if head.flags & h::END_STREAM != 0 {
                            self.h2_finish()?;
                            return Ok(0);
                        }
                    }
                    self.h2_window()?;
                }
                h::HEADERS if head.stream == ours => {
                    // Trailers: they end the stream.
                    let block = self.h2_block(head)?;
                    self.h2.as_mut().unwrap().dec.decode(&block).map_err(|e| bad(&format!("HTTP/2 headers: {e}")))?;
                    if head.flags & h::END_STREAM == 0 {
                        return Err(bad("HTTP/2 trailers without END_STREAM"));
                    }
                    self.h2_finish()?;
                    return Ok(0);
                }
                _ => self.h2_other(head)?,
            }
        }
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
