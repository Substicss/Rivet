//! Local HTTP/1.1 server for tests and benchmarks. Only uses std.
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

fn serve(
    stream: TcpStream,
    cfg: &Mutex<Config>,
    stop: &AtomicBool,
    stats: &Stats,
) -> io::Result<()> {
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
        let range = headers.get("range").cloned();
        let if_range = headers.get("if-range").cloned();
        let head = method == "HEAD";

        let mut c = cfg.lock().unwrap();
        let log = |status| LoggedRequest {
            path: path.clone(),
            range: range.clone(),
            if_range: if_range.clone(),
            status,
        };

        if let Some(status) = c.faults.statuses.pop_front() {
            c.log.push(log(status));
            drop(c);
            write!(
                w,
                "HTTP/1.1 {status} Injected\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n"
            )?;
            continue;
        }
        if let Some((status, loc)) = c.redirects.get(&path).cloned() {
            c.log.push(log(status));
            drop(c);
            write!(
                w,
                "HTTP/1.1 {status} Redirect\r\nLocation: {loc}\r\nContent-Length: 0\r\n\r\n"
            )?;
            continue;
        }
        let Some(res) = c.resources.get(&path).cloned() else {
            c.log.push(log(404));
            drop(c);
            write!(w, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
            continue;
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
                    drop(c);
                    write!(
                        w,
                        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\n\r\n"
                    )?;
                    continue;
                }
                None => {}
            }
        }
        if let Some(max) = c.faults.max_concurrent
            && stats.active.load(Ordering::SeqCst) >= max
        {
            c.log.push(log(503));
            drop(c);
            write!(
                w,
                "HTTP/1.1 503 Busy\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n"
            )?;
            continue;
        }
        c.log.push(log(status));
        let n_active = stats.active.fetch_add(1, Ordering::SeqCst) + 1;
        stats.peak_active.fetch_max(n_active, Ordering::SeqCst);
        let _active = ActiveGuard(stats);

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

        // ---- head
        let mut h = format!(
            "HTTP/1.1 {status} {}\r\n",
            if status == 206 {
                "Partial Content"
            } else {
                "OK"
            }
        );
        if res.ranges {
            h.push_str("Accept-Ranges: bytes\r\n");
        }
        if let Some(e) = &res.etag {
            h.push_str(&format!("ETag: {e}\r\n"));
        }
        if let Some(l) = &res.last_modified {
            h.push_str(&format!("Last-Modified: {l}\r\n"));
        }
        if let Some(cd) = &res.content_disposition {
            h.push_str(&format!("Content-Disposition: {cd}\r\n"));
        }
        if status == 206 {
            h.push_str(&format!(
                "Content-Range: bytes {}-{}/{len}\r\n",
                span.0,
                span.1.saturating_sub(1)
            ));
        }
        if res.chunked {
            h.push_str("Transfer-Encoding: chunked\r\n");
        } else {
            h.push_str(&format!("Content-Length: {}\r\n", span.1 - span.0));
        }
        h.push_str("\r\n");
        w.write_all(h.as_bytes())?;
        if head {
            continue;
        }

        // ---- body
        let mut buf = vec![0u8; 256 * 1024];
        let mut off = span.0;
        let mut sent = 0u64;
        let started = Instant::now();
        let mut stalled = false;
        let mut chunk_toggle = 0usize;
        while off < span.1 {
            let mut n = (buf.len() as u64).min(span.1 - off) as usize;
            if res.chunked {
                // vary chunk sizes to exercise the client's framing
                chunk_toggle = (chunk_toggle + 1) % 3;
                n = n.min([1000, 70_000, 256 * 1024][chunk_toggle]);
            }
            if let Some(limit) = drop_after {
                if sent >= limit {
                    let _ = w.shutdown(std::net::Shutdown::Both);
                    return Ok(());
                }
                n = n.min((limit - sent) as usize);
            }
            if let Some((after, dur)) = stall
                && !stalled
            {
                if sent >= after {
                    thread::sleep(dur);
                    stalled = true;
                } else {
                    n = n.min((after - sent) as usize);
                }
            }
            if let Some(bps) = throttle {
                n = n.min((bps / 20).max(1) as usize);
                let due = Duration::from_secs_f64(sent as f64 / bps as f64);
                let el = started.elapsed();
                if due > el {
                    thread::sleep(due - el);
                }
            }
            res.content.fill(off, &mut buf[..n]);
            if res.chunked {
                write!(w, "{n:x}\r\n")?;
                w.write_all(&buf[..n])?;
                w.write_all(b"\r\n")?;
            } else {
                w.write_all(&buf[..n])?;
            }
            off += n as u64;
            sent += n as u64;
            stats.bytes_sent.fetch_add(n as u64, Ordering::SeqCst);
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
        }
        if res.chunked {
            w.write_all(b"0\r\n\r\n")?;
        }
    }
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
