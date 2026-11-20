//! Local HTTP/1.1 (and cleartext HTTP/2) server for tests and benchmarks.
//! Only uses std and Rivet's own HTTP/2 codec.
//!
//! Content is generated on the fly from a seed, so multi-GB files need no disk.
//! Each resource can turn Range support, chunked encoding, ETag and
//! Last-Modified on or off, and inject faults: drop the connection after N
//! bytes, stall, throttle, or return error statuses first. Settings can be
//! changed while the server runs.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const PERIOD: usize = 4_194_301; // prime, so offset bugs don't alias onto the pattern
static TABLES: OnceLock<Mutex<HashMap<u64, Arc<Vec<u8>>>>> = OnceLock::new();

fn table(seed: u64) -> Arc<Vec<u8>> {
    let m = TABLES.get_or_init(|| Mutex::new(HashMap::new()));
    m.lock()
        .unwrap()
        .entry(seed)
        .or_insert_with(|| {
            let mut v = vec![0u8; PERIOD];
            let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
            for chunk in v.chunks_mut(8) {
                x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = x;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                let b = z.to_le_bytes();
                chunk.copy_from_slice(&b[..chunk.len()]);
            }
            Arc::new(v)
        })
        .clone()
}

#[derive(Clone, Debug)]
pub enum Content {
    Bytes(Arc<Vec<u8>>),
    /// Deterministic pseudo-random bytes. `byte(i) = T[i % P] + (i / P)`.
    Generated {
        len: u64,
        seed: u64,
    },
}

impl Content {
    pub fn len(&self) -> u64 {
        match self {
            Content::Bytes(b) => b.len() as u64,
            Content::Generated { len, .. } => *len,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Fill `out` with content bytes starting at `offset`.
    pub fn fill(&self, offset: u64, out: &mut [u8]) {
        match self {
            Content::Bytes(b) => {
                out.copy_from_slice(&b[offset as usize..offset as usize + out.len()])
            }
            Content::Generated { seed, .. } => {
                let t = table(*seed);
                let mut pos = 0;
                let mut off = offset;
                while pos < out.len() {
                    let i = (off % PERIOD as u64) as usize;
                    let add = (off / PERIOD as u64) as u8;
                    let n = (PERIOD - i).min(out.len() - pos);
                    let dst = &mut out[pos..pos + n];
                    dst.copy_from_slice(&t[i..i + n]);
                    if add != 0 {
                        for b in dst.iter_mut() {
                            *b = b.wrapping_add(add);
                        }
                    }
                    pos += n;
                    off += n as u64;
                }
            }
        }
    }
    pub fn to_vec(&self) -> Vec<u8> {
        let mut v = vec![0u8; self.len() as usize];
        self.fill(0, &mut v);
        v
    }
}

#[derive(Clone, Debug)]
pub struct Resource {
    pub content: Content,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub ranges: bool,
    pub chunked: bool,
    pub content_disposition: Option<String>,
    /// Only honour ranges for requests that also send a matching `If-Range`
    /// (tests a server that requires validators). Off by default.
    pub require_if_range: bool,
}

impl Resource {
    pub fn new(content: Content) -> Self {
        Self {
            content,
            etag: Some("\"v1\"".into()),
            last_modified: Some("Tue, 17 Nov 2026 12:00:00 GMT".into()),
            ranges: true,
            chunked: false,
            content_disposition: None,
            require_if_range: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Faults {
    /// Close the connection abruptly after this many body bytes, `drop_count` times.
    pub drop_after: Option<u64>,
    pub drop_count: u32,
    /// Stop sending (without closing) after this many body bytes for `stall_for`, `stall_count` times.
    pub stall_after: Option<u64>,
    pub stall_for: Duration,
    pub stall_count: u32,
    /// Throttle each response body to this many bytes per second.
    pub throttle_bps: Option<u64>,
    /// Statuses to return (with `Retry-After: 0`) before serving normally.
    pub statuses: VecDeque<u16>,
    /// Answer 503 when this many bodies are already being sent (connection limit).
    pub max_concurrent: Option<usize>,
}

/// Live counters, readable while the server runs.
#[derive(Default)]
pub struct Stats {
    pub bytes_sent: AtomicU64,
    pub active: AtomicUsize,
    pub peak_active: AtomicUsize,
}

struct ActiveGuard<'a>(&'a Stats);
impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug)]
pub struct LoggedRequest {
    pub path: String,
    pub range: Option<String>,
    pub if_range: Option<String>,
    pub status: u16,
}

#[derive(Default)]
pub struct Config {
    pub resources: HashMap<String, Resource>,
    /// path -> (status, Location)
    pub redirects: HashMap<String, (u16, String)>,
    pub faults: Faults,
    pub log: Vec<LoggedRequest>,
    /// Speak HTTP/2 (cleartext, "prior knowledge") instead of HTTP/1.1.
    pub h2: bool,
}

pub struct TestServer {
    pub addr: SocketAddr,
    cfg: Arc<Mutex<Config>>,
    stop: Arc<AtomicBool>,
    stats: Arc<Stats>,
}

impl TestServer {
    pub fn start(cfg: Config) -> io::Result<Self> {
        Self::start_on("127.0.0.1:0", cfg)
    }

    pub fn start_on(bind: &str, cfg: Config) -> io::Result<Self> {
        let listener = TcpListener::bind(bind)?;
        let addr = listener.local_addr()?;
        let cfg = Arc::new(Mutex::new(cfg));
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Stats::default());
        {
            let cfg = cfg.clone();
            let stop = stop.clone();
            let stats = stats.clone();
            thread::spawn(move || {
                for s in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(s) = s {
                        let cfg = cfg.clone();
                        let stop = stop.clone();
                        let stats = stats.clone();
                        thread::spawn(move || {
                            let _ = serve(s, &cfg, &stop, &stats);
                        });
                    }
                }
            });
        }
        Ok(Self {
            addr,
            cfg,
            stop,
            stats,
        })
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    /// Mutate the configuration while running.
    pub fn with<R>(&self, f: impl FnOnce(&mut Config) -> R) -> R {
        f(&mut self.cfg.lock().unwrap())
    }

    /// Total body bytes sent so far.
    pub fn bytes_sent(&self) -> u64 {
        self.stats.bytes_sent.load(Ordering::SeqCst)
    }

    /// Most response bodies sent at the same time.
    pub fn peak_active(&self) -> usize {
        self.stats.peak_active.load(Ordering::SeqCst)
    }

    pub fn log(&self) -> Vec<LoggedRequest> {
        self.cfg.lock().unwrap().log.clone()
    }

    /// Block forever (for the standalone binary).
    pub fn wait(&self) {
        while !self.stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
    }
}

/// What to answer one request with (shared by HTTP/1.1 and HTTP/2).
struct Reply<'s> {
    status: u16,
    reason: &'static str,
    /// Canonical-case names (HTTP/2 lower-cases them).
    headers: Vec<(&'static str, String)>,
    /// The body: (resource, start, end) of the bytes to send.
    body: Option<(Resource, u64, u64)>,
    /// No Content-Length: chunked (HTTP/1.1) or until END_STREAM (HTTP/2).
    chunked: bool,
    drop_after: Option<u64>,
    stall: Option<(u64, Duration)>,
    throttle: Option<u64>,
    _active: Option<ActiveGuard<'s>>,
}

fn reply<'s>(
    cfg: &Mutex<Config>,
    stats: &'s Stats,
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
) -> Reply<'s> {
    let range = headers.get("range").cloned();
    let if_range = headers.get("if-range").cloned();
    let head = method == "HEAD";
    let mut c = cfg.lock().unwrap();
    let log = |status| LoggedRequest {
        path: path.to_string(),
        range: range.clone(),
        if_range: if_range.clone(),
        status,
    };
    let empty = |status, reason, headers| Reply {
        status,
        reason,
        headers,
        body: None,
        chunked: false,
        drop_after: None,
        stall: None,
        throttle: None,
        _active: None,
    };
    if let Some(status) = c.faults.statuses.pop_front() {
        c.log.push(log(status));
        return empty(status, "Injected", vec![("Retry-After", "0".into()), ("Content-Length", "0".into())]);
    }
    if let Some((status, loc)) = c.redirects.get(path).cloned() {
        c.log.push(log(status));
        return empty(status, "Redirect", vec![("Location", loc), ("Content-Length", "0".into())]);
    }
    let Some(res) = c.resources.get(path).cloned() else {
        c.log.push(log(404));
        return empty(404, "Not Found", vec![("Content-Length", "0".into())]);
    };
    let len = res.content.len();

    // ---- range decision
    let validator_ok = match &if_range {
        None => !res.require_if_range,
        Some(v) => Some(v) == res.etag.as_ref() || Some(v) == res.last_modified.as_ref(),
    };
    let mut span = (0u64, len); // [start, end)
    let mut status = 200;
    if let (true, true, Some(r)) = (res.ranges, validator_ok, &range) {
        match parse_range(r, len) {
            Some(Ok(s)) => {
                span = s;
                status = 206;
            }
            Some(Err(())) => {
                c.log.push(log(416));
                return empty(
                    416,
                    "Range Not Satisfiable",
                    vec![("Content-Range", format!("bytes */{len}")), ("Content-Length", "0".into())],
                );
            }
            None => {}
        }
    }
    if let Some(max) = c.faults.max_concurrent
        && stats.active.load(Ordering::SeqCst) >= max
    {
        c.log.push(log(503));
        return empty(503, "Busy", vec![("Retry-After", "0".into()), ("Content-Length", "0".into())]);
    }
    c.log.push(log(status));
    let n_active = stats.active.fetch_add(1, Ordering::SeqCst) + 1;
    stats.peak_active.fetch_max(n_active, Ordering::SeqCst);
    let active = ActiveGuard(stats);

    // ---- faults for this response
    let mut drop_after = None;
    if c.faults.drop_count > 0 && c.faults.drop_after.is_some() {
        c.faults.drop_count -= 1;
        drop_after = c.faults.drop_after;
    }
    let mut stall = None;
    if c.faults.stall_count > 0 && c.faults.stall_after.is_some() {
        c.faults.stall_count -= 1;
        stall = c.faults.stall_after.map(|a| (a, c.faults.stall_for));
    }
    let throttle = c.faults.throttle_bps;
    drop(c);

    let mut h: Vec<(&'static str, String)> = Vec::new();
    if res.ranges {
        h.push(("Accept-Ranges", "bytes".into()));
    }
    if let Some(e) = &res.etag {
        h.push(("ETag", e.clone()));
    }
    if let Some(l) = &res.last_modified {
        h.push(("Last-Modified", l.clone()));
    }
    if let Some(cd) = &res.content_disposition {
        h.push(("Content-Disposition", cd.clone()));
    }
    if status == 206 {
        h.push(("Content-Range", format!("bytes {}-{}/{len}", span.0, span.1.saturating_sub(1))));
    }
    let chunked = res.chunked;
    if !chunked {
        h.push(("Content-Length", (span.1 - span.0).to_string()));
    }
    Reply {
        status,
        reason: if status == 206 { "Partial Content" } else { "OK" },
        headers: h,
        body: (!head).then_some((res, span.0, span.1)),
        chunked,
        drop_after,
        stall,
        throttle,
        _active: Some(active),
    }
}

/// Why sending a body ended early.
enum Cut {
    /// The `drop_after` fault: close the connection.
    Drop,
    Io(io::Error),
}

/// Send a reply's body through `write` (in pieces), applying its faults.
/// `vary`: vary piece sizes (exercises chunked framing).
fn send_body(
    r: &Reply,
    stats: &Stats,
    stop: &AtomicBool,
    vary: bool,
    write: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<(), Cut> {
    let Some((res, start, end)) = &r.body else {
        return Ok(());
    };
    let mut buf = vec![0u8; 256 * 1024];
    let mut off = *start;
    let mut sent = 0u64;
    let started = Instant::now();
    let mut stalled = false;
    let mut toggle = 0usize;
    while off < *end {
        let mut n = (buf.len() as u64).min(end - off) as usize;
        if vary {
            toggle = (toggle + 1) % 3;
            n = n.min([1000, 70_000, 256 * 1024][toggle]);
        }
        if let Some(limit) = r.drop_after {
            if sent >= limit {
                return Err(Cut::Drop);
            }
            n = n.min((limit - sent) as usize);
        }
        if let Some((after, dur)) = r.stall
            && !stalled
        {
            if sent >= after {
                thread::sleep(dur);
                stalled = true;
            } else {
                n = n.min((after - sent) as usize);
            }
        }
        if let Some(bps) = r.throttle {
            n = n.min((bps / 20).max(1) as usize);
            let due = Duration::from_secs_f64(sent as f64 / bps as f64);
            let el = started.elapsed();
            if due > el {
                thread::sleep(due - el);
            }
        }
        res.content.fill(off, &mut buf[..n]);
        write(&buf[..n]).map_err(Cut::Io)?;
        off += n as u64;
        sent += n as u64;
        stats.bytes_sent.fetch_add(n as u64, Ordering::SeqCst);
        if stop.load(Ordering::SeqCst) {
            return Err(Cut::Io(io::Error::other("server stopping")));
        }
    }
    Ok(())
}

fn serve(
    stream: TcpStream,
    cfg: &Mutex<Config>,
    stop: &AtomicBool,
    stats: &Stats,
) -> io::Result<()> {
    if cfg.lock().unwrap().h2 {
        return serve_h2(stream, cfg, stop, stats);
    }
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut w = stream;
    loop {
        // ---- request head
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("/").to_string();
        let mut headers: HashMap<String, String> = HashMap::new();
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h)? == 0 {
                return Ok(());
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let r = reply(cfg, stats, &method, &path, &headers);
        let mut h = format!("HTTP/1.1 {} {}\r\n", r.status, r.reason);
        for (k, v) in &r.headers {
            h.push_str(&format!("{k}: {v}\r\n"));
        }
        if r.chunked && r.body.is_some() {
            h.push_str("Transfer-Encoding: chunked\r\n");
        }
        h.push_str("\r\n");
        w.write_all(h.as_bytes())?;
        if r.body.is_none() {
            continue;
        }
        let chunked = r.chunked;
        let res = send_body(&r, stats, stop, chunked, &mut |b: &[u8]| {
            if chunked {
                write!(w, "{:x}\r\n", b.len())?;
                w.write_all(b)?;
                w.write_all(b"\r\n")
            } else {
                w.write_all(b)
            }
        });
        match res {
            Ok(()) => {}
            Err(Cut::Drop) => {
                let _ = w.shutdown(std::net::Shutdown::Both);
                return Ok(());
            }
            Err(Cut::Io(e)) => return Err(e),
        }
        if chunked {
            w.write_all(b"0\r\n\r\n")?;
        }
    }
}

// ---- HTTP/2 (cleartext, prior knowledge) -------------------------------------

/// Flow-control windows the client granted: (connection, per stream).
struct Windows {
    conn: i64,
    initial: i64,
    streams: HashMap<u32, i64>,
    closed: bool,
}

fn read_exact_or_eof(r: &mut impl io::Read, b: &mut [u8]) -> io::Result<bool> {
    match r.read_exact(b) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

fn serve_h2(
    stream: TcpStream,
    cfg: &Mutex<Config>,
    stop: &AtomicBool,
    stats: &Stats,
) -> io::Result<()> {
    use rivet_h2 as h;
    stream.set_nodelay(true)?;
    let mut reader = stream.try_clone()?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let mut preface = [0u8; 24];
    if !read_exact_or_eof(&mut reader, &mut preface)? || preface != h::PREFACE {
        return Ok(());
    }
    writer.lock().unwrap().write_all(&h::frame(h::SETTINGS, 0, 0, &[]))?;
    let win = Arc::new((
        Mutex::new(Windows {
            conn: 65_535,
            initial: 65_535,
            streams: HashMap::new(),
            closed: false,
        }),
        std::sync::Condvar::new(),
    ));
    let (tx, rx) = std::sync::mpsc::channel::<(u32, HashMap<String, String>)>();
    // Reader: the client's frames (requests, settings, window updates, pings).
    let reader_thread = {
        let writer = writer.clone();
        let win = win.clone();
        thread::spawn(move || -> io::Result<()> {
            let mut dec = h::hpack::Decoder::new(4096);
            let done = |win: &(Mutex<Windows>, std::sync::Condvar)| {
                win.0.lock().unwrap().closed = true;
                win.1.notify_all();
            };
            loop {
                let mut hb = [0u8; 9];
                if !read_exact_or_eof(&mut reader, &mut hb).unwrap_or(false) {
                    done(&win);
                    return Ok(());
                }
                let head = h::Head::parse(&hb);
                let mut p = vec![0u8; head.len as usize];
                if !read_exact_or_eof(&mut reader, &mut p).unwrap_or(false) {
                    done(&win);
                    return Ok(());
                }
                match head.kind {
                    h::SETTINGS if head.flags & h::ACK == 0 => {
                        let mut w = win.0.lock().unwrap();
                        for s in p.as_chunks::<6>().0 {
                            let id = u16::from_be_bytes([s[0], s[1]]);
                            let v = u32::from_be_bytes([s[2], s[3], s[4], s[5]]) as i64;
                            if id == h::SETTINGS_INITIAL_WINDOW_SIZE {
                                let delta = v - w.initial;
                                w.initial = v;
                                for x in w.streams.values_mut() {
                                    *x += delta;
                                }
                            }
                        }
                        drop(w);
                        win.1.notify_all();
                        writer.lock().unwrap().write_all(&h::frame(h::SETTINGS, h::ACK, 0, &[]))?;
                    }
                    h::WINDOW_UPDATE if p.len() == 4 => {
                        let inc = (u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & 0x7fff_ffff) as i64;
                        let mut w = win.0.lock().unwrap();
                        if head.stream == 0 {
                            w.conn += inc;
                        } else {
                            let init = w.initial;
                            *w.streams.entry(head.stream).or_insert(init) += inc;
                        }
                        drop(w);
                        win.1.notify_all();
                    }
                    h::PING if head.flags & h::ACK == 0 => {
                        writer.lock().unwrap().write_all(&h::frame(h::PING, h::ACK, 0, &p))?;
                    }
                    h::HEADERS => {
                        // Requests are small: a single HEADERS frame.
                        let fields = match dec.decode(&p) {
                            Ok(f) => f,
                            Err(_) => {
                                done(&win);
                                return Ok(());
                            }
                        };
                        let map: HashMap<String, String> = fields.into_iter().collect();
                        let mut w = win.0.lock().unwrap();
                        let init = w.initial;
                        w.streams.entry(head.stream).or_insert(init);
                        drop(w);
                        if tx.send((head.stream, map)).is_err() {
                            return Ok(());
                        }
                    }
                    h::GOAWAY => {
                        done(&win);
                        return Ok(());
                    }
                    _ => {}
                }
            }
        })
    };
    let send = |b: &[u8]| -> io::Result<()> { writer.lock().unwrap().write_all(b) };
    for (sid, req) in rx {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let method = req.get(":method").cloned().unwrap_or_default();
        let path = req.get(":path").cloned().unwrap_or_else(|| "/".into());
        let r = reply(cfg, stats, &method, &path, &req);
        let status = r.status.to_string();
        let names: Vec<String> = r.headers.iter().map(|(k, _)| k.to_ascii_lowercase()).collect();
        let mut list: Vec<(&str, &str)> = vec![(":status", &status)];
        for ((_, v), n) in r.headers.iter().zip(&names) {
            list.push((n, v));
        }
        let block = h::hpack::encode(&list);
        let ends = r.body.is_none() || r.body.as_ref().is_some_and(|(_, s, e)| s == e);
        send(&h::frame(
            h::HEADERS,
            h::END_HEADERS | if ends { h::END_STREAM } else { 0 },
            sid,
            &block,
        ))?;
        if ends {
            continue;
        }
        let total = r.body.as_ref().map(|(_, s, e)| e - s).unwrap();
        let mut left = total;
        let res = send_body(&r, stats, stop, false, &mut |mut b: &[u8]| {
            while !b.is_empty() {
                // Wait for window on the connection and the stream.
                let n = {
                    let (m, cv) = &*win;
                    let mut w = m.lock().unwrap();
                    loop {
                        if w.closed {
                            return Err(io::Error::other("client went away"));
                        }
                        let sw = *w.streams.get(&sid).unwrap_or(&0);
                        let room = w.conn.min(sw).min(16_384);
                        if room > 0 {
                            let n = (room as usize).min(b.len());
                            w.conn -= n as i64;
                            *w.streams.get_mut(&sid).unwrap() -= n as i64;
                            break n;
                        }
                        w = cv.wait_timeout(w, Duration::from_millis(200)).unwrap().0;
                    }
                };
                left -= n as u64;
                let flags = if left == 0 { h::END_STREAM } else { 0 };
                send(&h::frame(h::DATA, flags, sid, &b[..n]))?;
                b = &b[n..];
            }
            Ok(())
        });
        match res {
            Ok(()) => {}
            Err(Cut::Drop) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                break;
            }
            Err(Cut::Io(_)) => break,
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = reader_thread.join();
    Ok(())
}

/// `Some(Ok(span))`, `Some(Err)` for unsatisfiable, `None` if not a simple single range.
fn parse_range(v: &str, len: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = v.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (s, e) = spec.split_once('-')?;
    if s.is_empty() {
        let n: u64 = e.parse().ok()?;
        if n == 0 || len == 0 {
            return Some(Err(()));
        }
        return Some(Ok((len.saturating_sub(n), len)));
    }
    let s: u64 = s.parse().ok()?;
    if s >= len {
        return Some(Err(()));
    }
    let end = if e.is_empty() {
        len
    } else {
        (e.parse::<u64>().ok()? + 1).min(len)
    };
    if end <= s {
        return None;
    }
    Some(Ok((s, end)))
}

/// Single-resource convenience: serves `content` at `/file.bin`.
pub fn simple(content: Content) -> (TestServer, String) {
    let mut cfg = Config::default();
    cfg.resources
        .insert("/file.bin".into(), Resource::new(content));
    let s = TestServer::start(cfg).expect("start test server");
    let url = s.url("/file.bin");
    (s, url)
}

/// A per-test folder under the system temp folder, deleted when the test
/// ends. Kept when the test fails (panics), so the files can be inspected.
/// Dereferences to its path.
pub struct TempDir(std::path::PathBuf);

impl TempDir {
    /// `%TEMP%\rivet-<name>-<pid>`, emptied if it already exists.
    pub fn new(name: &str) -> TempDir {
        let d = std::env::temp_dir().join(format!("rivet-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        TempDir(d)
    }

    pub fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl std::ops::Deref for TempDir {
    type Target = std::path::PathBuf;
    fn deref(&self) -> &std::path::PathBuf {
        &self.0
    }
}

impl AsRef<std::path::Path> for TempDir {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            // A file may still be closing (antivirus scans on close): retry briefly.
            for _ in 0..20 {
                match std::fs::remove_dir_all(&self.0) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => {
                        thread::sleep(Duration::from_millis(50))
                    }
                    _ => break,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_content_is_offset_consistent() {
        let c = Content::Generated {
            len: 10_000_000,
            seed: 7,
        };
        let all = c.to_vec();
        for &(o, n) in &[
            (0u64, 10usize),
            (4_194_300, 5),
            (8_388_000, 2000),
            (9_999_990, 10),
        ] {
            let mut b = vec![0; n];
            c.fill(o, &mut b);
            assert_eq!(&b[..], &all[o as usize..o as usize + n]);
        }
        // period wrap changes values, so a shift by PERIOD is detectable
        assert_ne!(&all[0..64], &all[PERIOD..PERIOD + 64]);
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 10), Some(Ok((0, 10))));
        assert_eq!(parse_range("bytes=2-4", 10), Some(Ok((2, 5))));
        assert_eq!(parse_range("bytes=-3", 10), Some(Ok((7, 10))));
        assert_eq!(parse_range("bytes=10-", 10), Some(Err(())));
        assert_eq!(parse_range("bytes=0-", 0), Some(Err(())));
        assert_eq!(parse_range("bytes=1-2,4-5", 10), None);
    }
}
