//! Download one file from one or more HTTP(S) sources straight to its final
//! location, with resume.
//!
//! Pipeline: network (one or more connection threads) -> writer thread ->
//! verifier thread, linked by bounded channels carrying pooled buffers. When
//! the pool runs dry the network side stops reading its sockets, which is TCP
//! backpressure, so memory never exceeds `buffers * buffer_size`.
//!
//! Servers that support byte ranges get the segmented engine
//! ([`crate::segmented`]): parallel connections, mirrors and work stealing.
//! Everything else uses one sequential stream.
//!
//! On-disk layout while running:
//!   <dest>/<name>.rivet-part     the data, preallocated to full size, written in place
//!   <dest>/.rivet/<key>.state    resume state (which byte ranges are on disk)
//! On success the part file is renamed to <dest>/<name> (same volume, no copy).

use crate::control::{Control, SockGuard, StopReason};
use crate::error::{Error, ErrorKind, Result};
use crate::hash::{Expected, HashAlgo, Hasher, to_hex};
use crate::http::{BodyKind, Conn, Response, parse_content_range};
use crate::limits::Limits;
use crate::names::{content_disposition_filename, sanitize_file_name};
use crate::pool::{AlignedBuf, BufferPool};
use crate::progress::{Event, Progress, Stage};
use crate::rangeset::RangeSet;
use crate::state::{ResumeState, Validator};
use crate::url::{Scheme, Url};
use crossbeam_channel::{Receiver, Sender, bounded};
use rivet_platform::net::{self, ConnectError, NetOptions, Transport};
use sha2::Digest;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const STATE_DIR: &str = ".rivet";
pub const PART_SUFFIX: &str = ".rivet-part";
pub const MAX_CONNECTIONS: u32 = 16;
const MAX_REDIRECTS: usize = 10;
const USER_AGENT: &str = concat!("Rivet/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overwrite {
    Fail,
    Skip,
    Replace,
    /// Replace only when the source is newer than the file on disk (archive
    /// entry times, or the server's Last-Modified); otherwise skip. Torrents
    /// carry no times, so existing files are kept.
    Newer,
}

/// Is `source` meaningfully newer than the file at `path`? Times within 2 s
/// count as equal (zip stores times with 2 s precision).
pub(crate) fn source_newer(source: Option<std::time::SystemTime>, path: &Path) -> bool {
    let (Some(src), Ok(on_disk)) = (source, fs::metadata(path).and_then(|m| m.modified())) else {
        return false;
    };
    src.duration_since(on_disk)
        .is_ok_and(|d| d > std::time::Duration::from_secs(2))
}

#[derive(Clone, Debug)]
pub struct DownloadSpec {
    pub url: String,
    /// Other URLs serving the identical file. Each is probed and used only if
    /// it reports the same size and supports byte ranges.
    pub mirrors: Vec<String>,
    pub dest_dir: PathBuf,
    /// Output file name. Default: Content-Disposition, then the URL's last segment.
    pub file_name: Option<String>,
    pub expected: Option<Expected>,
    pub overwrite: Overwrite,
    /// Resume from existing partial data when possible (default true).
    pub resume: bool,
    pub net: NetOptions,
    pub buffer_size: usize,
    pub buffers: usize,
    /// Upper bound on parallel connections (1 = a single stream). Max 16.
    pub max_connections: u32,
    /// Connections to start with; more are added while throughput keeps rising.
    pub initial_connections: u32,
    /// Never split a remaining range into pieces smaller than this.
    pub min_split: u64,
    /// A connection that receives nothing for this long hands its range to another.
    pub stall_timeout: Duration,
    /// Consecutive failed attempts (with no progress in between) before giving up.
    pub max_retries: u32,
    pub retry_base_delay: Duration,
    /// How often written data is flushed and the resume state saved.
    pub checkpoint_interval: Duration,
    /// Extract the archive into `dest_dir` while it downloads.
    pub extract: bool,
    /// When extracting, also keep the archive file (and resume it byte-exactly).
    pub keep_archive: bool,
    /// Parallel output writers for extraction.
    pub extract_writers: usize,
    /// Streaming extraction: how far (bytes) connections may run ahead of the
    /// extractor. Bounds the RAM used to reorder out-of-order data.
    pub stream_window: u64,
    /// Routing rules for extracted files (first match wins).
    pub rules: Vec<crate::route::Rule>,
    /// Which archive entries to install. For zips on servers with byte
    /// ranges, unselected entries aren't downloaded at all.
    pub select: crate::route::Selection,
    /// Junctions in `dest_dir` for whole-folder rules.
    pub link: bool,
    /// Live resource limits (shared: change them while the job runs).
    pub limits: Arc<Limits>,
    /// Verify or repair an existing install instead of installing.
    pub check: crate::extract::Check,
}

/// RAM budget for I/O buffers when no limit is set.
pub const DEFAULT_RAM: u64 = 64 << 20;

impl DownloadSpec {
    pub fn new(url: impl Into<String>, dest_dir: impl Into<PathBuf>) -> Self {
        Self {
            url: url.into(),
            mirrors: Vec::new(),
            dest_dir: dest_dir.into(),
            file_name: None,
            expected: None,
            overwrite: Overwrite::Fail,
            resume: true,
            net: NetOptions::default(),
            buffer_size: 1 << 20,
            buffers: 16,
            max_connections: 8,
            initial_connections: 4,
            min_split: 1 << 20,
            stall_timeout: Duration::from_secs(10),
            max_retries: 8,
            retry_base_delay: Duration::from_millis(500),
            checkpoint_interval: Duration::from_secs(3),
            extract: false,
            keep_archive: false,
            extract_writers: 4,
            stream_window: 16 << 20,
            rules: Vec::new(),
            select: Default::default(),
            link: false,
            limits: Arc::new(Limits::default()),
            check: crate::extract::Check::Off,
        }
    }
}

/// Buffer pool shape for the streaming (extract-while-downloading) path,
/// derived from the RAM budget: buffer size, buffer count, read-ahead
/// window, connections and minimum split. Keeps the invariant that the
/// connection holding the next needed byte can always get a buffer.
pub(crate) struct StreamPlan {
    pub bs: usize,
    pub buffers: usize,
    pub window: u64,
    pub conns: usize,
    pub min_split: u64,
}

pub(crate) fn stream_plan(
    budget: u64,
    max_conns: usize,
    window_pref: u64,
    min_split: u64,
) -> StreamPlan {
    let bs = ((budget / 32) as usize).clamp(64 * 1024, 256 * 1024) / 4096 * 4096;
    let count = ((budget / bs as u64) as usize).max(12);
    let mut conns = max_conns.max(1);
    while conns > 1 && count < 2 * conns + 8 {
        conns -= 1;
    }
    let avail = (count - 2 * conns - 4).max(4) as u64 * bs as u64;
    let fit = |ms: u64| (avail * ms / (ms + bs as u64)).min(window_pref);
    let mut ms = min_split.max(64 * 1024);
    let mut window = fit(ms);
    if window < 4 * ms {
        ms = (window / 4).max(64 * 1024) / 65536 * 65536;
        window = fit(ms.max(65536)).max(2 * bs as u64);
    }
    StreamPlan {
        bs,
        buffers: count,
        window,
        conns,
        min_split: ms.max(65536),
    }
}

/// Buffer size and count for the part-file path within `budget`.
pub(crate) fn file_plan(
    budget: u64,
    pref_bs: usize,
    pref_count: usize,
    min_count: usize,
) -> (usize, usize) {
    let bs = pref_bs
        .min((budget / min_count.max(1) as u64) as usize)
        .max(64 * 1024)
        / 4096
        * 4096;
    let count = pref_count
        .max(min_count)
        .min(((budget / bs as u64) as usize).max(min_count));
    (bs, count)
}

/// Hosts that turned HTTP/1.1 down (asked for HTTP/2) during this run.
static H2_ONLY: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn h2_only(host: &str) -> bool {
    H2_ONLY.lock().unwrap().iter().any(|h| h == host)
}

/// Archives that need random access (index at the end) can't be extracted
/// from a pure stream: they are downloaded to disk first.
fn needs_random_access(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".7z")
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub path: PathBuf,
    pub bytes: u64,
    pub elapsed: Duration,
    /// Bytes that were already on disk from an earlier session.
    pub resumed_from: u64,
    pub digest: Option<(HashAlgo, Vec<u8>)>,
    pub final_url: String,
    /// The target existed and the overwrite policy was `Skip`.
    pub skipped: bool,
    /// Most parallel connections used at once.
    pub peak_connections: u32,
    /// Extraction result, when extracting.
    pub extracted: Option<crate::extract::ExtractReport>,
    /// Most RAM the I/O buffers held at once.
    pub peak_buffer_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct MirrorPlan {
    pub url: String,
    pub usable: bool,
    pub note: String,
}

/// What a dry run would do. Built from tiny ranged requests; nothing is written.
#[derive(Clone, Debug)]
pub struct Plan {
    pub url: String,
    pub hosts: Vec<String>,
    pub final_url: String,
    pub tls: bool,
    pub total: Option<u64>,
    pub ranges: bool,
    pub resumable: bool,
    pub file_name: String,
    pub dest_path: PathBuf,
    pub exists: bool,
    pub free_space: Option<u64>,
    pub resume_from: u64,
    pub mirrors: Vec<MirrorPlan>,
    /// Parallel connections the real run may use.
    pub max_connections: u32,
    /// Archive entries, when they can be listed before downloading (zips on
    /// servers with byte ranges).
    pub entries: Option<Vec<crate::extract::EntryInfo>>,
}

impl Plan {
    pub fn fits(&self) -> Option<bool> {
        Some(self.free_space? >= self.total?.saturating_sub(self.resume_from))
    }
}

// ---------------------------------------------------------------------------

pub fn url_key(url: &str) -> String {
    to_hex(&sha2::Sha256::digest(url.as_bytes())[..8])
}

pub fn state_path(dest_dir: &Path, url: &str) -> PathBuf {
    dest_dir
        .join(STATE_DIR)
        .join(format!("{}.state", url_key(url)))
}

pub(crate) fn part_path(dest_dir: &Path, name: &str) -> PathBuf {
    dest_dir.join(format!("{name}{PART_SUFFIX}"))
}

/// A connection plus its registration with [`Control`] (unregistered on drop).
pub(crate) struct Link<'a> {
    pub c: Conn<Transport>,
    pub guard: SockGuard<'a>,
}

/// Outcome of one failed request attempt.
pub(crate) enum Fail {
    Retry {
        err: Error,
        after: Option<Duration>,
        status: Option<u16>,
    },
    Fatal(Error),
    /// 401/403/404/410. If we reached the URL through a redirect, the
    /// redirect target may simply have expired (signed CDN links).
    Gone(Error),
    /// 416 when resuming: the stored offset is past the server's file.
    RangeNotSatisfiable,
}

pub(crate) fn fail_to_error(f: Fail) -> Error {
    match f {
        Fail::Retry { err, .. } | Fail::Fatal(err) | Fail::Gone(err) => err,
        Fail::RangeNotSatisfiable => Error::new(
            ErrorKind::Http,
            "The server rejected the requested byte range",
        ),
    }
}

pub(crate) struct Accepted {
    pub start: u64,
    pub total: Option<u64>,
    pub ranges: bool,
    pub validator: Validator,
    /// The server's Last-Modified, for `--overwrite newer`.
    pub last_modified: Option<std::time::SystemTime>,
    pub cd_name: Option<String>,
    pub final_url: Url,
}

pub(crate) enum Msg {
    Data {
        offset: u64,
        len: usize,
        buf: AlignedBuf,
    },
    /// Data restarts at offset 0 (server sent the whole file again).
    Reset,
}

pub(crate) struct Job<'a> {
    pub spec: &'a DownloadSpec,
    pub url: Url,
    pub progress: &'a Progress,
    pub control: &'a Control,
    pub events: &'a (dyn Fn(Event) + Sync),
}

impl<'a> Job<'a> {
    /// One request attempt starting at `url`, following redirects. `reuse` is
    /// tried first. If it turns out to be dead (closed keep-alive), a fresh
    /// connection is made.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request(
        &self,
        start_url: &Url,
        start: u64,
        range_end: Option<u64>,
        if_range: Option<&str>,
        send_range: bool,
        announce: bool,
        mut reuse: Option<Link<'a>>,
    ) -> std::result::Result<(Link<'a>, Response, Accepted), Fail> {
        let mut url = start_url.clone();
        let range = match range_end {
            Some(e) => format!("bytes={start}-{e}"),
            None => format!("bytes={start}-"),
        };
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", USER_AGENT),
            ("Accept", "*/*"),
            ("Accept-Encoding", "identity"),
        ];
        if send_range {
            headers.push(("Range", &range));
            if let Some(v) = if_range {
                headers.push(("If-Range", v));
            }
        }
        for hop in 0..=MAX_REDIRECTS {
            if let Some(r) = self.control.stopped() {
                return Err(Fail::Fatal(stopped_error(r)));
            }
            let tls = url.scheme == Scheme::Https;
            if announce {
                (self.events)(Event::Host {
                    host: url.host.clone(),
                    tls,
                    redirect: hop > 0,
                });
            }
            let mut sent = None;
            // A stale keep-alive connection fails here; reconnect below.
            if let Some(mut l) = reuse.take()
                && l.c.send_request("GET", &url, &headers).is_ok()
                && let Ok(r) = l.c.read_response(false)
            {
                sent = Some((l, r));
            }
            let (mut link, resp) = match sent {
                Some(x) => x,
                None => self.connect_and_ask(&url, tls, &headers)?,
            };

            if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                let loc = resp.header("location").ok_or_else(|| {
                    Fail::Fatal(Error::new(
                        ErrorKind::Http,
                        format!("{} sent a redirect without a target", url.host),
                    ))
                })?;
                let next = url.join(loc).map_err(|m| {
                    Fail::Fatal(Error::new(ErrorKind::Http, format!("Bad redirect: {m}")))
                })?;
                if url.scheme == Scheme::Https && next.scheme == Scheme::Http {
                    return Err(Fail::Fatal(Error::new(
                        ErrorKind::Http,
                        format!(
                            "{} redirected from HTTPS to insecure HTTP ({next}). Rivet refuses this downgrade; get an HTTPS link from the publisher.",
                            url.host
                        ),
                    )));
                }
                // Reuse the connection for a same-origin redirect if possible.
                let mut tmp = [0u8; 4096];
                while link.c.read_body(&mut tmp).map(|n| n > 0).unwrap_or(false) {}
                if link.c.reusable()
                    && next.host == url.host
                    && next.port == url.port
                    && next.scheme == url.scheme
                {
                    reuse = Some(link);
                }
                url = next;
                continue;
            }
            let acc = accept(&resp, start, send_range, if_range.is_some(), &url)?;
            return Ok((link, resp, acc));
        }
        Err(Fail::Fatal(Error::new(
            ErrorKind::Http,
            format!(
                "Too many redirects (more than {MAX_REDIRECTS}) starting from {}",
                start_url
            ),
        )))
    }

    /// Open a connection to `url` and send the request. HTTP/1.1 unless the
    /// user asked for HTTP/2 or the server turns HTTP/1.1 down; such hosts
    /// are remembered for the rest of the run.
    fn connect_and_ask(
        &self,
        url: &Url,
        tls: bool,
        headers: &[(&str, &str)],
    ) -> std::result::Result<(Link<'a>, Response), Fail> {
        let mut net = self.spec.net.clone();
        if h2_only(&url.host) {
            net.http2 = true;
        }
        loop {
            let (io, handle) = match net::connect(&url.host, url.port, tls, &net) {
                Err(e) if tls && !net.http2 && net::is_alpn_mismatch(&e) => {
                    self.needs_h2(&url.host);
                    net.http2 = true;
                    continue;
                }
                r => r.map_err(|e| connect_fail(url, e))?,
            };
            let guard = self.control.register(handle);
            let h2 = io.is_h2() || (!tls && net.h2c);
            let no_answer = |e| Fail::Retry {
                err: Error::io(
                    ErrorKind::Network,
                    format!("No usable response from {}", url.host),
                    e,
                ),
                after: None,
                status: None,
            };
            if h2 {
                self.note_h2(&url.host);
            }
            let c = if h2 { Conn::new_h2(io).map_err(no_answer)? } else { Conn::new(io) };
            let mut link = Link { c, guard };
            let resp = link
                .c
                .send_request("GET", url, headers)
                .and_then(|_| link.c.read_response(false))
                .map_err(no_answer)?;
            // HTTP/1.1 refused in favour of HTTP/2.
            let upgrade_h2 = resp
                .header("upgrade")
                .is_some_and(|u| u.split(',').any(|x| x.trim().eq_ignore_ascii_case("h2")));
            if tls && !h2 && !net.http2 && (resp.status == 505 || (resp.status == 426 && upgrade_h2)) {
                self.needs_h2(&url.host);
                net.http2 = true;
                continue;
            }
            return Ok((link, resp));
        }
    }

    /// Say once per host that HTTP/2 is in use.
    fn note_h2(&self, host: &str) {
        static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut v = SAID.lock().unwrap();
        if !v.iter().any(|h| h == host) {
            v.push(host.to_string());
            (self.events)(Event::Info(format!("HTTP/2 with {host}")));
        }
    }

    fn needs_h2(&self, host: &str) {
        let mut v = H2_ONLY.lock().unwrap();
        if !v.iter().any(|h| h == host) {
            v.push(host.to_string());
            (self.events)(Event::Info(format!("{host} only speaks HTTP/2: using it")));
        }
    }

    /// Request the primary URL with retry and backoff until it succeeds, fails
    /// fatally, or is stopped.
    fn request_retrying(
        &self,
        start: u64,
        if_range: Option<&str>,
        attempts: &mut u32,
    ) -> std::result::Result<(Link<'a>, Accepted), Fail> {
        self.request_retrying_to(start, None, if_range, attempts)
    }

    /// As [`Self::request_retrying`], optionally bounded to `..=range_end`.
    fn request_retrying_to(
        &self,
        start: u64,
        range_end: Option<u64>,
        if_range: Option<&str>,
        attempts: &mut u32,
    ) -> std::result::Result<(Link<'a>, Accepted), Fail> {
        let mut send_range = true;
        loop {
            match self.request(
                &self.url, start, range_end, if_range, send_range, true, None,
            ) {
                Ok((link, resp, acc)) => {
                    // 416 at offset 0 means an empty file: ask again without Range.
                    if resp.status == 416 {
                        if start == 0 && send_range {
                            send_range = false;
                            continue;
                        }
                        return Err(Fail::RangeNotSatisfiable);
                    }
                    return Ok((link, acc));
                }
                Err(Fail::Retry { err, after, .. }) => {
                    *attempts += 1;
                    if *attempts > self.spec.max_retries {
                        return Err(Fail::Fatal(Error {
                            message: format!(
                                "{} (gave up after {} attempts). Check your connection and run the same command again to resume",
                                err.message, attempts
                            ),
                            ..err
                        }));
                    }
                    self.backoff(*attempts, after, &err.to_string())?;
                }
                Err(f) => return Err(f),
            }
        }
    }

    pub(crate) fn backoff(
        &self,
        attempt: u32,
        after: Option<Duration>,
        reason: &str,
    ) -> std::result::Result<(), Fail> {
        let delay = self.retry_delay(attempt, after);
        self.progress.retries.fetch_add(1, Relaxed);
        self.progress.set_stage(Stage::Retrying);
        (self.events)(Event::Retry {
            attempt,
            delay_ms: delay.as_millis() as u64,
            reason: reason.to_string(),
        });
        self.sleep(delay)
    }

    pub(crate) fn retry_delay(&self, attempt: u32, after: Option<Duration>) -> Duration {
        let exp = self
            .spec
            .retry_base_delay
            .saturating_mul(1 << attempt.saturating_sub(1).min(5));
        // Retry-After is a lower bound, not a replacement for backing off:
        // a busy server saying "0" mustn't turn retries into hammering.
        exp.min(Duration::from_secs(15))
            .max(after.unwrap_or_default())
            .min(Duration::from_secs(60))
    }

    /// Sleep, waking early (with an error) if the job is stopped.
    pub(crate) fn sleep(&self, d: Duration) -> std::result::Result<(), Fail> {
        let until = Instant::now() + d;
        while Instant::now() < until {
            if let Some(r) = self.control.stopped() {
                return Err(Fail::Fatal(stopped_error(r)));
            }
            std::thread::sleep(
                Duration::from_millis(20).min(until.saturating_duration_since(Instant::now())),
            );
        }
        Ok(())
    }
}

pub(crate) fn stopped_error(r: StopReason) -> Error {
    match r {
        StopReason::Interrupt => Error::new(ErrorKind::Interrupted, "Stopped"),
        StopReason::Cancel => Error::new(ErrorKind::Cancelled, "Cancelled"),
    }
}

fn connect_fail(url: &Url, e: ConnectError) -> Fail {
    let retry = |err| Fail::Retry {
        err,
        after: None,
        status: None,
    };
    match e {
        ConnectError::Resolve(e) => retry(Error::io(
            ErrorKind::Network,
            format!(
                "Couldn't find the server \"{}\". Check the link and your internet connection",
                url.host
            ),
            e,
        )),
        ConnectError::Connect(e) => retry(Error::io(
            ErrorKind::Network,
            format!("Couldn't connect to {}:{}", url.host, url.port),
            e,
        )),
        // Certificate problems are not retried: they won't fix themselves, and
        // Rivet never offers to skip the check.
        ConnectError::Tls(e) => Fail::Fatal(Error::io(
            ErrorKind::Tls,
            format!(
                "Secure connection to {} failed: its certificate isn't trusted or TLS negotiation failed. Rivet never skips certificate checks",
                url.host
            ),
            e,
        )),
    }
}

fn accept(
    resp: &Response,
    start: u64,
    sent_range: bool,
    sent_if_range: bool,
    url: &Url,
) -> std::result::Result<Accepted, Fail> {
    let validator = Validator::from_headers(resp.header("etag"), resp.header("last-modified"));
    let cd_name = resp
        .header("content-disposition")
        .and_then(content_disposition_filename);
    let accept_ranges = resp
        .header("accept-ranges")
        .is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
    let last_modified = resp
        .header("last-modified")
        .and_then(crate::names::parse_http_date);
    let mk = |start, total, ranges| Accepted {
        start,
        total,
        ranges,
        validator: validator.clone(),
        last_modified,
        cd_name: cd_name.clone(),
        final_url: url.clone(),
    };
    match resp.status {
        206 => {
            let (s, _e, total) = resp
                .header("content-range")
                .and_then(parse_content_range)
                .ok_or_else(|| {
                    Fail::Fatal(Error::new(
                        ErrorKind::Http,
                        format!(
                            "{} sent a partial response without a valid Content-Range",
                            url.host
                        ),
                    ))
                })?;
            if s != start {
                return Err(Fail::Fatal(Error::new(
                    ErrorKind::Http,
                    format!(
                        "{} returned bytes from {s} when {start} was requested",
                        url.host
                    ),
                )));
            }
            Ok(mk(start, total, true))
        }
        200 => {
            let total = match resp.body {
                BodyKind::Length(n) => Some(n),
                _ => None,
            };
            // A 200 to a plain Range request means no range support. A 200 to an
            // If-Range request means the file changed; ranges may still work.
            Ok(mk(
                0,
                total,
                (!sent_range || sent_if_range) && accept_ranges,
            ))
        }
        416 => Ok(mk(
            start,
            resp.header("content-range")
                .and_then(crate::http::parse_unsatisfied_range),
            true,
        )),
        s => {
            let host = &url.host;
            let retry_after = resp
                .header("retry-after")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            let msg = match s {
                404 | 410 => format!(
                    "The server says the file doesn't exist ({s} from {host}). Check the link"
                ),
                401 | 403 => format!(
                    "Access denied ({s} from {host}). The link may have expired or need a login"
                ),
                429 => format!("{host} is rate-limiting requests (429)"),
                500..=599 => format!("{host} had a server error ({s} {})", resp.reason),
                _ => format!("Unexpected response {s} {} from {host}", resp.reason),
            };
            let err = Error::new(ErrorKind::Http, msg);
            match s {
                408 | 429 | 500 | 502 | 503 | 504 => Err(Fail::Retry {
                    err,
                    after: retry_after,
                    status: Some(s),
                }),
                401 | 403 | 404 | 410 => Err(Fail::Gone(err)),
                _ => Err(Fail::Fatal(err)),
            }
        }
    }
}

// ---------------------------------------------------------------------------

/// Dry run: tiny ranged requests (`Range: bytes=0-0`), nothing written to disk.
pub fn plan(spec: &DownloadSpec, control: &Control) -> Result<Plan> {
    let url = Url::parse(&spec.url).map_err(|m| Error::new(ErrorKind::Usage, m))?;
    let hosts = Mutex::new(Vec::new());
    let on_event = |e: Event| {
        if let Event::Host { host, .. } = e {
            hosts.lock().unwrap().push(host);
        }
    };
    let progress = Progress::default();
    let job = Job {
        spec,
        url: url.clone(),
        progress: &progress,
        control,
        events: &on_event,
    };
    let (_link, resp, acc) = job
        .request(&url, 0, Some(0), None, true, true, None)
        .map_err(fail_to_error)?;
    // 206: total from Content-Range. 200: Content-Length. 416: empty file.
    let total = if resp.status == 416 {
        Some(0)
    } else {
        acc.total
    };
    let mut mirrors = Vec::new();
    for m in &spec.mirrors {
        let note = |usable, note: String| MirrorPlan {
            url: m.clone(),
            usable,
            note,
        };
        let mp = match Url::parse(m) {
            Err(e) => note(false, e),
            Ok(mu) => match job.request(&mu, 0, Some(0), None, true, false, None) {
                Ok((_, r, a)) if r.status == 206 && a.total == total => {
                    note(true, format!("same size, ranges supported ({})", mu.host))
                }
                Ok((_, r, a)) if r.status == 206 => note(
                    false,
                    format!(
                        "different size ({} vs {}): not the same file",
                        a.total.map(human).unwrap_or("?".into()),
                        total.map(human).unwrap_or("?".into())
                    ),
                ),
                Ok(_) => note(false, "doesn't support byte ranges".into()),
                Err(f) => note(false, fail_to_error(f).to_string()),
            },
        };
        mirrors.push(mp);
    }
    let prev =
        ResumeState::load(&state_path(&spec.dest_dir, &spec.url)).filter(|s| s.url == spec.url);
    let file_name = choose_name(spec, prev.as_ref(), &acc);
    let dest_path = spec.dest_dir.join(&file_name);
    let resume_from = prev
        .as_ref()
        .filter(|s| {
            spec.resume && s.ranges && s.validator != Validator::None && s.file_name == file_name
        })
        .map(|s| RangeSet::from_ranges(&s.done).len())
        .unwrap_or(0);
    let segmented = acc.ranges && total.is_some_and(|t| t >= 2 * spec.min_split);
    let entries = if spec.extract {
        prefetch_central_directory(&job, &acc, &file_name)
            .map(|(cd, _)| crate::extract::from_central_directory(&cd))
            .or_else(|| list_7z_ranged(&job, &acc, &file_name))
    } else {
        None
    };
    Ok(Plan {
        entries,
        url: spec.url.clone(),
        hosts: hosts.lock().unwrap().clone(),
        final_url: acc.final_url.to_string(),
        tls: acc.final_url.scheme == Scheme::Https,
        total,
        ranges: acc.ranges,
        resumable: acc.ranges && acc.validator != Validator::None,
        exists: dest_path.exists(),
        dest_path,
        file_name,
        free_space: rivet_platform::storage::free_space(&spec.dest_dir).ok(),
        resume_from,
        mirrors,
        max_connections: if segmented {
            spec.max_connections.clamp(1, MAX_CONNECTIONS)
        } else {
            1
        },
    })
}

fn choose_name(spec: &DownloadSpec, prev: Option<&ResumeState>, acc: &Accepted) -> String {
    if let Some(n) = &spec.file_name {
        return sanitize_file_name(n);
    }
    if let Some(p) = prev {
        return p.file_name.clone();
    }
    let raw = acc
        .cd_name
        .clone()
        .or_else(|| acc.final_url.file_name_hint())
        .or_else(|| Url::parse(&spec.url).ok().and_then(|u| u.file_name_hint()))
        .unwrap_or_default();
    sanitize_file_name(&raw)
}

/// Download one file. `events` gets infrequent notices (hosts, retries,
/// resume). Progress counters update live.
pub fn download(
    spec: &DownloadSpec,
    progress: &Progress,
    control: &Control,
    events: &(dyn Fn(Event) + Sync),
) -> Result<Outcome> {
    for w in spec.limits.apply_os() {
        events(Event::Info(w));
    }
    if spec.check != crate::extract::Check::Off && !spec.extract {
        return check_single_file(spec, progress, control, events);
    }
    let mut restarted = false;
    loop {
        match download_once(spec, progress, control, events) {
            Err(e) if e.kind == ErrorKind::Changed && !restarted => {
                restarted = true;
                events(Event::Restarted {
                    reason: "the file changed on the server during the download".into(),
                });
                let sp = state_path(&spec.dest_dir, &spec.url);
                if let Some(st) = ResumeState::load(&sp) {
                    let _ = fs::remove_file(part_path(&spec.dest_dir, &st.file_name));
                }
                let _ = fs::remove_file(&sp);
            }
            r => return r,
        }
    }
}

fn download_once(
    spec: &DownloadSpec,
    progress: &Progress,
    control: &Control,
    events: &(dyn Fn(Event) + Sync),
) -> Result<Outcome> {
    let started = Instant::now();
    let url = Url::parse(&spec.url).map_err(|m| Error::new(ErrorKind::Usage, m))?;
    for m in &spec.mirrors {
        Url::parse(m).map_err(|e| Error::new(ErrorKind::Usage, format!("mirror {m}: {e}")))?;
    }
    let dest = &spec.dest_dir;
    if dest.is_file() {
        return Err(Error::new(
            ErrorKind::Usage,
            format!("Destination {} is a file, not a folder", dest.display()),
        ));
    }
    let created_dest = !dest.exists();
    fs::create_dir_all(dest).map_err(|e| {
        Error::disk(
            format!("Couldn't create destination folder {}", dest.display()),
            e,
        )
    })?;
    let spath = state_path(dest, &spec.url);
    let job = Job {
        spec,
        url,
        progress,
        control,
        events,
    };
    progress.set_stage(Stage::Connecting);

    // Extract while downloading, with no archive on disk (unless the format
    // needs random access, or the user wants the archive kept).
    let name_hint = spec
        .file_name
        .clone()
        .or_else(|| job.url.file_name_hint())
        .unwrap_or_default();
    if spec.extract && !spec.keep_archive && !needs_random_access(&name_hint) {
        return download_streaming(job, created_dest, started);
    }
    // 7z without keeping it: read it through byte ranges (its index is at
    // the end), so the archive is never stored. A whole-archive hash needs
    // every byte in order: then it's downloaded first, as without ranges.
    if spec.extract
        && !spec.keep_archive
        && spec.expected.is_none()
        && needs_random_access(&name_hint)
        && let Some(o) = download_7z_ranged(&job, created_dest, started)?
    {
        return Ok(o);
    }

    // ---- Previous session? ------------------------------------------------
    let mut prev = ResumeState::load(&spath).filter(|s| s.url == spec.url);
    if let Some(p) = &prev {
        let forced_name = spec.file_name.as_deref().map(sanitize_file_name);
        if !spec.resume || forced_name.is_some_and(|n| n != p.file_name) {
            let _ = fs::remove_file(part_path(dest, &p.file_name));
            let _ = fs::remove_file(&spath);
            prev = None;
        }
    }
    let mut done = RangeSet::new();
    if let Some(p) = &prev {
        let part_len = fs::metadata(part_path(dest, &p.file_name))
            .map(|m| m.len())
            .ok();
        let stored = RangeSet::from_ranges(&p.done);
        let max_end = stored.ranges().last().map(|r| r.1).unwrap_or(0);
        match part_len {
            None => prev = None,
            Some(len) if !stored.is_empty() && len >= max_end && p.ranges && p.total.is_some() => {
                if p.validator != Validator::None {
                    done = stored;
                } else {
                    events(Event::Restarted {
                        reason: "the server gave no ETag or Last-Modified, so partial data can't be resumed safely".into(),
                    });
                }
            }
            Some(_) => {}
        }
    }

    // ---- First response ------------------------------------------------------
    let mut attempts = 0u32;
    let first_gap = prev
        .as_ref()
        .and_then(|p| p.total)
        .and_then(|t| done.gaps(t).first().map(|g| g.0));
    let complete_on_disk = !done.is_empty() && first_gap.is_none();
    let resume_at = first_gap.filter(|_| !done.is_empty()).unwrap_or(0);
    let (link, acc) = if complete_on_disk {
        let p = prev.as_ref().unwrap();
        let acc = Accepted {
            start: p.total.unwrap(),
            total: p.total,
            ranges: p.ranges,
            validator: p.validator.clone(),
            last_modified: None,
            cd_name: None,
            final_url: Url::parse(&p.final_url).unwrap_or_else(|_| job.url.clone()),
        };
        (None, acc)
    } else {
        let if_range = prev
            .as_ref()
            .and_then(|p| p.validator.header_value().map(str::to_string));
        let if_range = if_range.as_deref().filter(|_| !done.is_empty());
        match job.request_retrying(resume_at, if_range, &mut attempts) {
            Ok((l, a)) => (Some(l), a),
            Err(Fail::RangeNotSatisfiable) => {
                events(Event::Restarted {
                    reason: "the server's file is now smaller than the partial download".into(),
                });
                done.clear();
                let (l, a) = job
                    .request_retrying(0, None, &mut attempts)
                    .map_err(fail_to_error)?;
                (Some(l), a)
            }
            Err(f) => return Err(fail_to_error(f)),
        }
    };

    // Did the resume hold?
    if !done.is_empty() && !complete_on_disk {
        let p = prev.as_ref().unwrap();
        let same = acc.start == resume_at
            && acc.total == p.total
            && (acc.validator == Validator::None || acc.validator == p.validator);
        if same {
            events(Event::Resumed { from: done.len() });
        } else {
            events(Event::Restarted {
                reason: "the file on the server changed since the last attempt".into(),
            });
            done.clear();
            if acc.start != 0 {
                // Got 206 for the old offset of a changed file: re-request from 0.
                drop(link);
                let (l, a) = job
                    .request_retrying(0, None, &mut attempts)
                    .map_err(fail_to_error)?;
                return finish(job, prev, Some(l), a, done, created_dest, started, attempts);
            }
        }
    } else if complete_on_disk {
        events(Event::Resumed { from: done.len() });
    }
    finish(job, prev, link, acc, done, created_dest, started, attempts)
}

#[allow(clippy::too_many_arguments)]
fn finish<'a>(
    job: Job<'a>,
    prev: Option<ResumeState>,
    link: Option<Link<'a>>,
    acc: Accepted,
    done: RangeSet,
    created_dest: bool,
    started: Instant,
    mut attempts: u32,
) -> Result<Outcome> {
    let spec = job.spec;
    let dest = &spec.dest_dir;
    let spath = state_path(dest, &spec.url);
    let progress = job.progress;
    let control = job.control;

    let file_name = choose_name(spec, prev.as_ref(), &acc);
    // A previous part under another name (e.g. Content-Disposition changed) is stale.
    if let Some(p) = &prev
        && p.file_name != file_name
    {
        let _ = fs::remove_file(part_path(dest, &p.file_name));
    }
    let final_path = dest.join(&file_name);
    let ppath = part_path(dest, &file_name);
    let rollback = |keep_state: bool| {
        let _ = fs::remove_file(&ppath);
        if !keep_state {
            let _ = fs::remove_file(&spath);
            let _ = fs::remove_file(spath.with_extension("state.tmp"));
            let _ = fs::remove_dir(dest.join(STATE_DIR));
            if created_dest {
                let _ = fs::remove_dir(dest);
            }
        }
    };

    // ---- Overwrite policy --------------------------------------------------
    if final_path.is_dir() {
        return Err(Error::new(
            ErrorKind::Exists,
            format!(
                "{} is a folder; choose another file name",
                final_path.display()
            ),
        ));
    }
    let mut replace_ok = spec.overwrite == Overwrite::Replace;
    if final_path.exists() {
        let policy = match spec.overwrite {
            Overwrite::Newer if source_newer(acc.last_modified, &final_path) => Overwrite::Replace,
            Overwrite::Newer => Overwrite::Skip,
            p => p,
        };
        replace_ok = policy == Overwrite::Replace;
        match policy {
            Overwrite::Fail => {
                return Err(Error::new(
                    ErrorKind::Exists,
                    format!(
                        "{} already exists. Use --overwrite replace or --overwrite skip",
                        final_path.display()
                    ),
                ));
            }
            Overwrite::Skip => {
                rollback(false);
                return Ok(Outcome {
                    path: final_path,
                    bytes: 0,
                    elapsed: started.elapsed(),
                    resumed_from: 0,
                    digest: None,
                    final_url: acc.final_url.to_string(),
                    skipped: true,
                    peak_connections: 0,
                    extracted: None,
                    peak_buffer_bytes: 0,
                });
            }
            Overwrite::Replace | Overwrite::Newer => {}
        }
    }

    // ---- Free space and file-size limits -------------------------------------
    let part_len = fs::metadata(&ppath).map(|m| m.len()).unwrap_or(0);
    if let Some(total) = acc.total {
        let vol = rivet_platform::storage::volume_info(dest);
        if vol.max_file_size().is_some_and(|m| total > m) {
            return Err(Error::new(
                ErrorKind::Disk,
                format!(
                    "{} is on a {} drive, which can't hold files over 4 GB, and this file is {}. Choose a folder on an NTFS or exFAT drive",
                    dest.display(),
                    vol.fs,
                    human(total)
                ),
            ));
        }
        let needed = total.saturating_sub(if done.is_empty() { 0 } else { part_len });
        if let Ok(free) = rivet_platform::storage::free_space(dest)
            && free < needed
        {
            return Err(Error::new(
                ErrorKind::DiskFull,
                format!(
                    "Not enough space in {}: need {}, only {} free. Free some space or choose another destination",
                    dest.display(),
                    human(needed),
                    human(free)
                ),
            ));
        }
    }

    // ---- Part file + initial state ----------------------------------------------
    let file = open_part(&ppath, !done.is_empty(), acc.total)
        .map_err(|e| Error::disk(format!("Couldn't create {}", ppath.display()), e))?;
    let mut state = ResumeState {
        url: spec.url.clone(),
        final_url: acc.final_url.to_string(),
        file_name: file_name.clone(),
        total: acc.total,
        validator: acc.validator.clone(),
        ranges: acc.ranges,
        done: done.ranges().to_vec(),
    };
    state.save_atomic(&spath).map_err(|e| {
        Error::disk(
            format!("Couldn't save resume state in {}", spath.display()),
            e,
        )
    })?;

    let resumed = done.len();
    progress
        .total
        .store(acc.total.unwrap_or(crate::progress::UNKNOWN), Relaxed);
    progress.resumed_from.store(resumed, Relaxed);
    progress.written.store(resumed, Relaxed);
    progress.verified.store(0, Relaxed);
    progress.map.clear();
    for &(a, b) in done.ranges() {
        progress.mark_received(a, b - a);
        progress.mark_written(a, b - a);
    }

    let max_conns = spec.max_connections.clamp(1, MAX_CONNECTIONS) as usize;
    let segmented = link.is_some()
        && acc.ranges
        && max_conns > 1
        && acc.total.is_some_and(|t| t >= 2 * spec.min_split);
    let min_bufs = if segmented { 2 * max_conns + 4 } else { 4 };
    let (bs, buffers) = file_plan(
        spec.limits.ram(DEFAULT_RAM),
        spec.buffer_size,
        spec.buffers,
        min_bufs,
    );
    let pool = BufferPool::new(bs, buffers);
    if spec.limits.io_low.load(Relaxed) {
        let _ = rivet_platform::limits::set_file_io_low(&file, true);
    }
    let (to_writer, writer_rx) = bounded::<Msg>(buffers);
    let (to_verifier, verifier_rx) = match &spec.expected {
        Some(_) => {
            let (t, r) = bounded::<Msg>(buffers);
            (Some(t), Some(r))
        }
        None => (None, None),
    };
    let written = Mutex::new(done.clone());

    // ---- Run the pipeline -----------------------------------------------------
    let mut total = acc.total;
    let mut ranges = acc.ranges;
    let mut validator = acc.validator.clone();
    let mut peak = 0u32;
    let archive_done = AtomicBool::new(false);
    let verdict_cell: Mutex<Option<Result<()>>> = Mutex::new(None);
    let cd = if spec.extract {
        prefetch_central_directory(&job, &acc, &file_name).map(|(cd, _)| cd)
    } else {
        None
    };
    let (net_result, writer_result, verify_result, extract_result) = std::thread::scope(|s| {
        // --keep-archive: extract from the part file while it downloads.
        let extractor = spec.extract.then(|| {
            let (written, archive_done, verdict_cell, ppath, file_name, cd) = (
                &written,
                &archive_done,
                &verdict_cell,
                &ppath,
                &file_name,
                &cd,
            );
            let total = acc.total;
            let tag = archive_tag(acc.total, &acc.validator);
            std::thread::Builder::new()
                .name("rivet-extract".into())
                .spawn_scoped(s, move || {
                    run_follow_extract(
                        spec,
                        ppath,
                        file_name,
                        cd.as_deref(),
                        written,
                        archive_done,
                        verdict_cell,
                        total,
                        &tag,
                        progress,
                        control,
                    )
                })
                .expect("spawn extractor")
        });
        let writer = {
            let pool = pool.clone();
            let (file, state, spath, written) = (&file, &mut state, &spath, &written);
            std::thread::Builder::new()
                .name("rivet-writer".into())
                .stack_size(256 * 1024)
                .spawn_scoped(s, move || {
                    let r = writer_loop(
                        file,
                        writer_rx,
                        to_verifier,
                        &pool,
                        progress,
                        state,
                        spath,
                        spec.checkpoint_interval,
                        written,
                        &spec.limits,
                        control,
                    );
                    if r.is_err() {
                        pool.close(); // unblock producers waiting for buffers
                    }
                    r
                })
                .expect("spawn writer")
        };
        let verifier = verifier_rx.map(|rx| {
            let algo = spec.expected.as_ref().unwrap().algo;
            let pool = pool.clone();
            let (ppath, written) = (&ppath, &written);
            std::thread::Builder::new()
                .name("rivet-verify".into())
                .stack_size(256 * 1024)
                .spawn_scoped(s, move || {
                    verifier_loop(algo, ppath, rx, &pool, progress, written)
                })
                .expect("spawn verifier")
        });

        progress.set_stage(Stage::Downloading);
        let net_result = if segmented {
            let ram_plan = |budget: u64| {
                let by_ram = (budget / bs as u64) as usize;
                (by_ram.min(buffers).max(min_bufs), 0)
            };
            let r = crate::segmented::run(
                &job,
                link,
                &acc,
                &to_writer,
                &pool,
                acc.total.unwrap(),
                &done,
                max_conns,
                None,
                spec.min_split,
                &ram_plan,
            );
            peak = r.1;
            r.0
        } else {
            peak = link.is_some() as u32;
            progress.connections.store(link.is_some() as u32, Relaxed);
            network_loop(
                &job,
                link,
                &to_writer,
                &pool,
                acc.start,
                &mut total,
                &mut ranges,
                &mut validator,
                &mut attempts,
                Some(&file),
            )
        };
        progress.connections.store(0, Relaxed);
        drop(to_writer);
        let w = writer.join().expect("writer panicked");
        archive_done.store(true, Relaxed);
        let v = verifier.map(|h| h.join().expect("verifier panicked"));
        // Tell the extractor whether the archive checked out.
        let verdict = match (&v, &spec.expected) {
            (Some(Ok((d, _))), Some(exp)) if *d != exp.digest => Err(hash_mismatch(exp, d)),
            (Some(Err(e)), _) => Err(Error::new(
                ErrorKind::Integrity,
                format!("Verification failed: {e}"),
            )),
            _ => Ok(()),
        };
        *verdict_cell.lock().unwrap() = Some(verdict);
        let x = extractor.map(|h| h.join().expect("extractor panicked"));
        (net_result, w, v, x)
    });
    let written = written.into_inner().unwrap();
    // An extraction failure is reported after the archive itself is finalized.
    let (extracted, extract_err) = match extract_result {
        Some(Ok(r)) => (Some(r), None),
        Some(Err(e)) => (None, Some(e)),
        None => (None, None),
    };

    // ---- Outcome ----------------------------------------------------------------
    if let Err(e) = writer_result {
        // Keep partial data: a disk error is often fixable (free space) and resumable.
        return Err(Error::disk(
            format!("Writing {} failed", ppath.display()),
            e,
        ));
    }
    if let Err(e) = net_result {
        match e.kind {
            ErrorKind::Cancelled => {
                drop(file);
                rollback(false);
                return Err(Error::new(
                    ErrorKind::Cancelled,
                    "Cancelled; the partial download was removed",
                ));
            }
            ErrorKind::Changed => {
                drop(file);
                rollback(true);
                return Err(e);
            }
            _ => {
                // Interrupt, or network failure after retries: checkpoint for resume.
                let _ = file.sync_data();
                state.total = total;
                state.ranges = ranges;
                state.validator = validator.clone();
                state.done = written.ranges().to_vec();
                let _ = state.save_atomic(&spath);
                let resumable = ranges && validator != Validator::None && total.is_some();
                let tail = if resumable {
                    "Run the same command again to resume."
                } else {
                    "This server doesn't support resuming, so the next run starts over."
                };
                let message = if e.kind == ErrorKind::Interrupted {
                    format!(
                        "Stopped at {} of {}. {tail}",
                        human(written.len()),
                        total.map(human).unwrap_or("?".into())
                    )
                } else {
                    format!("{}. {tail}", e.message)
                };
                return Err(Error { message, ..e });
            }
        }
    }

    let end = match total {
        Some(t) => {
            if !written.covers(0, t) {
                return Err(Error::new(
                    ErrorKind::Network,
                    format!(
                        "Download incomplete: {} of {} bytes on disk",
                        written.len(),
                        t
                    ),
                ));
            }
            t
        }
        None => written.ranges().last().map(|r| r.1).unwrap_or(0),
    };
    // Unknown size, or the size changed mid-download: trim to what was written.
    if file.metadata().map(|m| m.len()).unwrap_or(end) != end {
        file.set_len(end)
            .map_err(|e| Error::disk("Couldn't set final file size", e))?;
    }

    let digest = match (verify_result, &spec.expected) {
        (Some(Ok((d, hashed))), Some(exp)) => {
            if hashed != end {
                return Err(Error::new(
                    ErrorKind::Integrity,
                    format!("Verification covered {hashed} of {end} bytes"),
                ));
            }
            if d != exp.digest {
                drop(file);
                rollback(false);
                return Err(hash_mismatch(exp, &d));
            }
            Some((exp.algo, d))
        }
        (Some(Err(e)), _) => {
            return Err(Error::disk(
                "Verification couldn't read the downloaded data",
                e,
            ));
        }
        _ => None,
    };

    // ---- Finalize: one flush, then rename into place --------------------------------
    progress.set_stage(Stage::Finalizing);
    file.sync_all()
        .map_err(|e| Error::disk(format!("Flushing {} failed", ppath.display()), e))?;
    drop(file);
    if final_path.exists() && !replace_ok {
        return Err(Error::new(
            ErrorKind::Exists,
            format!(
                "{} appeared while downloading; not replacing it",
                final_path.display()
            ),
        ));
    }
    if rivet_platform::storage::is_elevated() {
        // Undo a lock-down from skipping the zero-fill (harmless otherwise).
        let _ = rivet_platform::storage::restore_inherited_access(&ppath);
    }
    fs::rename(&ppath, &final_path).map_err(|e| {
        Error::disk(
            format!(
                "Couldn't move the download into place as {}",
                final_path.display()
            ),
            e,
        )
    })?;
    let _ = fs::remove_file(&spath);
    let _ = fs::remove_dir(dest.join(STATE_DIR));
    if let Some(e) = extract_err {
        return Err(Error {
            message: format!(
                "{} (the archive itself was saved as {})",
                e.message,
                final_path.display()
            ),
            ..e
        });
    }
    progress.set_stage(Stage::Done);
    Ok(Outcome {
        path: final_path,
        bytes: end,
        elapsed: started.elapsed(),
        resumed_from: resumed,
        digest,
        final_url: acc.final_url.to_string(),
        skipped: false,
        peak_connections: peak,
        extracted,
        peak_buffer_bytes: pool.peak_bytes(),
    })
}

fn hash_mismatch(exp: &Expected, got: &[u8]) -> Error {
    Error::new(
        ErrorKind::Integrity,
        format!(
            "{} mismatch: expected {}, got {}. The download is corrupt or the hash you gave is wrong; nothing was kept",
            exp.algo.name(),
            to_hex(&exp.digest),
            to_hex(got)
        ),
    )
}

/// Identifies one version of the archive for the extraction resume log.
fn archive_tag(total: Option<u64>, v: &Validator) -> String {
    format!(
        "{}|{}",
        total.map(|t| t.to_string()).unwrap_or_default(),
        v.header_value().unwrap_or("")
    )
}

pub fn extract_log_path(dest: &Path, url: &str) -> PathBuf {
    dest.join(STATE_DIR).join(format!("{}.done", url_key(url)))
}

impl Job<'_> {
    /// Read `len` bytes at `start` with one range request.
    fn fetch_range(&self, url: &Url, start: u64, len: usize) -> std::result::Result<Vec<u8>, Fail> {
        let (mut link, resp, acc) = self.request(
            url,
            start,
            Some(start + len as u64 - 1),
            None,
            true,
            false,
            None,
        )?;
        if resp.status != 206 || acc.start != start {
            return Err(Fail::Fatal(Error::new(
                ErrorKind::Http,
                "the server didn't honour a byte-range request",
            )));
        }
        let mut out = Vec::with_capacity(len);
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = link.c.read_body(&mut buf).map_err(|e| Fail::Retry {
                err: Error::io(ErrorKind::Network, "Range request failed", e),
                after: None,
                status: None,
            })?;
            if n == 0 || out.len() + n > len {
                out.extend_from_slice(&buf[..n.min(len - out.len())]);
                return Ok(out);
            }
            out.extend_from_slice(&buf[..n]);
        }
    }
}

/// For zips on servers with byte ranges: read the central directory (at the
/// end of the file) before streaming, so every entry's size and CRC are known.
fn prefetch_central_directory(
    job: &Job<'_>,
    acc: &Accepted,
    name: &str,
) -> Option<(Vec<crate::extract::CdEntry>, u64)> {
    let total = acc.total?;
    if !acc.ranges || !name.to_ascii_lowercase().ends_with(".zip") {
        return None;
    }
    let mut ra = |off: u64, len: usize| -> io::Result<Vec<u8>> {
        job.fetch_range(&acc.final_url, off, len)
            .or_else(|f| match f {
                Fail::Gone(_) => job.fetch_range(&job.url, off, len),
                f => Err(f),
            })
            .map_err(|f| io::Error::other(fail_to_error(f).message))
    };
    match crate::extract::read_central_directory_at(total, &mut ra) {
        Ok((cd, cd_start)) => {
            (job.events)(Event::Info(format!(
                "read the zip index up front ({} entries)",
                cd.len()
            )));
            Some((cd, cd_start))
        }
        Err(e) => {
            (job.events)(Event::Info(format!(
                "couldn't read the zip index up front ({e}); extracting without it"
            )));
            None
        }
    }
}

/// Bytes worth reading through (instead of opening a new range) to reach a
/// position a little ahead.
const SKIP_AHEAD: u64 = 1 << 20;
/// Ranges start this small after a jump (a jump abandons what the server
/// already sent) and grow while reading carries on in order.
const RANGE_FIRST: u64 = 64 << 10;
const RANGE_MAX: u64 = 64 << 20;
/// Recently read bytes kept in memory: archive libraries step back a
/// little (and buffered readers drop what they held on every seek), which
/// would otherwise mean asking the server again.
const RANGE_CACHE: usize = 2 << 20;

/// A download read like a file: positioned reads over byte ranges. One
/// connection streams forward from where reading is; jumping elsewhere (the
/// index at the end of a 7z) opens another range. Retries with backoff,
/// honours the download cap and stop requests, and refuses a file that
/// changed on the server (If-Range).
struct RangedReader<'j, 'a> {
    job: &'j Job<'a>,
    url: Url,
    validator: Option<String>,
    total: u64,
    pos: u64,
    /// The open range: connection, its position, its end (exclusive).
    link: Option<(Link<'a>, u64, u64)>,
    /// Size of the next range.
    window: u64,
    /// Recently read pieces: (offset, bytes), oldest first.
    cache: std::collections::VecDeque<(u64, Vec<u8>)>,
    cached: usize,
    attempts: u32,
    /// Why reading failed, when it did (the archive library only sees an
    /// I/O error).
    failed: Option<Error>,
}

impl<'j, 'a> RangedReader<'j, 'a> {
    fn new(job: &'j Job<'a>, acc: &Accepted, total: u64) -> Self {
        RangedReader {
            job,
            url: acc.final_url.clone(),
            validator: acc.validator.header_value().map(str::to_string),
            total,
            pos: 0,
            link: None,
            window: RANGE_FIRST,
            cache: Default::default(),
            cached: 0,
            attempts: 0,
            failed: None,
        }
    }

    fn cached_bytes(&self, buf: &mut [u8]) -> usize {
        for (start, b) in &self.cache {
            if self.pos >= *start && self.pos < start + b.len() as u64 {
                let at = (self.pos - start) as usize;
                let n = buf.len().min(b.len() - at);
                buf[..n].copy_from_slice(&b[at..at + n]);
                return n;
            }
        }
        0
    }

    fn remember(&mut self, start: u64, data: &[u8]) {
        match self.cache.back_mut() {
            Some((s, b)) if *s + b.len() as u64 == start => b.extend_from_slice(data),
            _ => self.cache.push_back((start, data.to_vec())),
        }
        self.cached += data.len();
        while self.cached > RANGE_CACHE {
            let pieces = self.cache.len();
            let (s, b) = self.cache.front_mut().unwrap();
            let over = self.cached - RANGE_CACHE;
            if b.len() <= over || pieces > 1 && b.len() <= RANGE_CACHE / 2 {
                self.cached -= b.len();
                self.cache.pop_front();
            } else {
                // One long piece: drop its oldest part.
                b.drain(..over);
                *s += over as u64;
                self.cached -= over;
            }
        }
    }

    fn fail(&mut self, e: Error) -> io::Error {
        let m = e.message.clone();
        self.failed = Some(e);
        io::Error::other(m)
    }

    fn open(&mut self) -> std::result::Result<(), Fail> {
        let end = (self.pos + self.window).min(self.total);
        let (link, resp, acc) = self.job.request(
            &self.url,
            self.pos,
            Some(end - 1),
            self.validator.as_deref(),
            true,
            false,
            None,
        )?;
        if resp.status != 206 || acc.start != self.pos {
            return Err(Fail::Fatal(Error::new(
                ErrorKind::Changed,
                "The archive changed on the server while it was being read. Run again",
            )));
        }
        self.link = Some((link, self.pos, end));
        Ok(())
    }
}

impl io::Read for RangedReader<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.total || buf.is_empty() {
            return Ok(0);
        }
        let n = self.cached_bytes(buf);
        if n > 0 {
            self.pos += n as u64;
            return Ok(n);
        }
        // The open range is used up: carry on with a bigger one.
        if let Some((_, lp, end)) = &self.link
            && *lp == *end
        {
            if self.pos == *end {
                self.window = (self.window * 4).min(RANGE_MAX);
            }
            self.link = None;
        }
        // A little ahead of the open connection: read through the gap.
        if let Some((_, lp, end)) = &self.link
            && *lp != self.pos
        {
            let (lp, end) = (*lp, *end);
            if self.pos > lp && self.pos < end && self.pos - lp <= SKIP_AHEAD {
                let mut gap = self.pos - lp;
                let mut tmp = [0u8; 16 * 1024];
                let mut ok = true;
                while gap > 0 {
                    let (link, p, _) = self.link.as_mut().unwrap();
                    let k = (gap as usize).min(tmp.len());
                    match link.c.read_body(&mut tmp[..k]) {
                        Ok(n) if n > 0 => {
                            gap -= n as u64;
                            *p += n as u64;
                            self.job.progress.received.fetch_add(n as u64, Relaxed);
                        }
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    self.link = None;
                }
            } else {
                // A jump: what the server sends next is unknown, start small.
                self.link = None;
                self.window = RANGE_FIRST;
            }
        }
        loop {
            if let Some(r) = self.job.control.stopped() {
                return Err(self.fail(stopped_error(r)));
            }
            if self.link.is_none() {
                match self.open() {
                    Ok(()) => {}
                    Err(Fail::Retry { err, after, .. }) => {
                        self.attempts += 1;
                        if self.attempts > self.job.spec.max_retries {
                            return Err(self.fail(err));
                        }
                        if let Err(f) = self.job.backoff(self.attempts, after, &err.to_string()) {
                            return Err(self.fail(fail_to_error(f)));
                        }
                        continue;
                    }
                    Err(f) => return Err(self.fail(fail_to_error(f))),
                }
            }
            let (_, lp0, end0) = self.link.as_ref().unwrap();
            let want = buf.len().min((end0 - lp0) as usize).min(256 * 1024);
            self.job.spec.limits.download.take(want as u64, self.job.control);
            let (link, lp, _) = self.link.as_mut().unwrap();
            match link.c.read_body(&mut buf[..want]) {
                Ok(n) if n > 0 => {
                    *lp += n as u64;
                    let at = self.pos;
                    self.pos += n as u64;
                    self.remember(at, &buf[..n]);
                    self.attempts = 0;
                    self.job.progress.received.fetch_add(n as u64, Relaxed);
                    self.job.progress.consumed.fetch_max(self.pos, Relaxed);
                    return Ok(n);
                }
                // Cut off early or broken: reconnect where we are.
                r => {
                    self.link = None;
                    self.attempts += 1;
                    let why = match r {
                        Err(e) => e.to_string(),
                        _ => "the connection closed early".into(),
                    };
                    if self.attempts > self.job.spec.max_retries {
                        return Err(self.fail(Error::new(
                            ErrorKind::Network,
                            format!("Reading the archive failed ({why}); gave up after {} attempts. Run again to resume", self.attempts),
                        )));
                    }
                    if let Err(f) = self.job.backoff(self.attempts, None, &why) {
                        return Err(self.fail(fail_to_error(f)));
                    }
                }
            }
        }
    }
}

impl io::Seek for RangedReader<'_, '_> {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        let p = match to {
            io::SeekFrom::Start(p) => p as i128,
            io::SeekFrom::End(d) => self.total as i128 + d as i128,
            io::SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if p < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

/// A 7z on a server with byte ranges: its entries, from its index alone.
fn list_7z_ranged(job: &Job<'_>, acc: &Accepted, name: &str) -> Option<Vec<crate::extract::EntryInfo>> {
    let total = acc.total?;
    if !acc.ranges || !needs_random_access(name) {
        return None;
    }
    let mut rr = RangedReader::new(job, acc, total);
    crate::extract::sevenz::list_from(io::BufReader::with_capacity(64 * 1024, &mut rr)).ok()
}

/// Extract a 7z straight from the server through byte ranges. Ok(None):
/// the server can't do that (no ranges or no size), so download it first.
fn download_7z_ranged(job: &Job<'_>, created_dest: bool, started: Instant) -> Result<Option<Outcome>> {
    let spec = job.spec;
    let progress = job.progress;
    let mut attempts = 0u32;
    // A one-byte probe: size, ranges and validator.
    let (_probe, acc) = job
        .request_retrying_to(0, Some(0), None, &mut attempts)
        .map_err(fail_to_error)?;
    let (Some(total), true) = (acc.total, acc.ranges) else {
        (job.events)(Event::Info(
            "the server can't send parts of the file, so the 7z archive is downloaded before extracting".into(),
        ));
        return Ok(None);
    };
    drop(_probe);
    progress.total.store(total, Relaxed);
    progress.resumed_from.store(0, Relaxed);
    progress.written.store(0, Relaxed);
    progress.map.clear();
    let log_path = extract_log_path(&spec.dest_dir, &spec.url);
    if log_path.exists() {
        (job.events)(Event::Info(
            "resuming: files the previous attempt finished will be skipped".into(),
        ));
    }
    (job.events)(Event::Info(
        "7z: reading the index from the end, then the data in order (nothing is stored)".into(),
    ));
    let tag = archive_tag(Some(total), &acc.validator);
    let opts = extract_opts(spec, &tag);
    let mut rr = RangedReader::new(job, &acc, total);
    let r = crate::extract::sevenz::extract_7z_from(
        io::BufReader::with_capacity(1 << 20, &mut rr),
        &spec.dest_dir,
        &opts,
        progress,
        job.control,
    );
    let failed = rr.failed.take();
    let rep = match (r, failed) {
        (Ok(rep), _) => rep,
        // The network (or a stop) is the cause, not a damaged archive.
        (Err(e), Some(why)) if e.kind != ErrorKind::Interrupted && e.kind != ErrorKind::Cancelled => {
            if created_dest {
                let _ = fs::remove_dir(&spec.dest_dir);
            }
            return Err(why);
        }
        (Err(e), _) => {
            if created_dest {
                let _ = fs::remove_dir(&spec.dest_dir);
            }
            return Err(e);
        }
    };
    if spec.check == crate::extract::Check::Off {
        let _ = fs::remove_file(&log_path);
        let _ = fs::remove_dir(spec.dest_dir.join(STATE_DIR));
    }
    Ok(Some(Outcome {
        path: spec.dest_dir.clone(),
        bytes: progress.received.load(Relaxed),
        elapsed: started.elapsed(),
        resumed_from: 0,
        digest: None,
        final_url: acc.final_url.to_string(),
        skipped: false,
        peak_connections: 1,
        extracted: Some(rep),
        peak_buffer_bytes: 1 << 20,
    }))
}

fn extract_opts(spec: &DownloadSpec, tag: &str) -> crate::extract::ExtractOptions {
    crate::extract::ExtractOptions {
        overwrite: spec.overwrite,
        check: spec.check,
        writers: spec.extract_writers,
        // Checking an install keeps no resume log.
        log_path: (spec.check == crate::extract::Check::Off)
            .then(|| extract_log_path(&spec.dest_dir, &spec.url)),
        tag: Some(tag.to_string()),
        rules: spec.rules.clone(),
        select: spec.select.clone(),
        link: spec.link,
        limits: spec.limits.clone(),
    }
}

/// `--keep-archive`: extract from the part file while it downloads. Waits for
/// the archive checksum verdict before committing.
#[allow(clippy::too_many_arguments)]
fn run_follow_extract(
    spec: &DownloadSpec,
    ppath: &Path,
    name: &str,
    cd: Option<&[crate::extract::CdEntry]>,
    written: &Mutex<RangeSet>,
    done: &AtomicBool,
    verdict: &Mutex<Option<Result<()>>>,
    total: Option<u64>,
    tag: &str,
    progress: &Progress,
    control: &Control,
) -> Result<crate::extract::ExtractReport> {
    let wait_verdict = || -> Result<()> {
        loop {
            if let Some(v) = verdict.lock().unwrap().take() {
                return v;
            }
            if let Some(r) = control.stopped() {
                return Err(stopped_error(r));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let opts = extract_opts(spec, tag);
    if needs_random_access(name) {
        // 7z keeps its index at the end: wait for the whole archive.
        while !done.load(Relaxed) {
            if let Some(r) = control.stopped() {
                return Err(stopped_error(r));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        wait_verdict()?;
        return crate::extract::sevenz::extract_7z(ppath, &spec.dest_dir, &opts, progress, control);
    }
    let f = File::open(ppath)
        .map_err(|e| Error::disk(format!("Couldn't read {}", ppath.display()), e))?;
    let mut fr = crate::stream::FollowReader::new(f, written, done, total, progress, control);
    crate::extract::extract_from(
        &mut fr,
        name,
        cd,
        &spec.dest_dir,
        &opts,
        progress,
        control,
        &wait_verdict,
    )
}

/// The outcome of a check that needed no download.
fn check_outcome(
    spec: &DownloadSpec,
    acc: &Accepted,
    started: Instant,
    stats: crate::extract::out::SinkStats,
) -> Outcome {
    Outcome {
        path: spec.dest_dir.clone(),
        bytes: 0,
        elapsed: started.elapsed(),
        resumed_from: 0,
        digest: None,
        final_url: acc.final_url.to_string(),
        skipped: false,
        peak_connections: 0,
        extracted: Some(crate::extract::ExtractReport {
            format: "zip".into(),
            stats,
            warnings: Vec::new(),
        }),
        peak_buffer_bytes: 0,
    }
}

/// Verify or repair one plain file against the hash the user gave.
fn check_single_file(
    spec: &DownloadSpec,
    progress: &Progress,
    control: &Control,
    events: &(dyn Fn(Event) + Sync),
) -> Result<Outcome> {
    let started = Instant::now();
    let Some(exp) = &spec.expected else {
        return Err(Error::new(
            ErrorKind::Usage,
            "To verify a single file, give its hash (--sha256, --blake3 or --crc32); archives and torrents are checked file by file",
        ));
    };
    let name = spec.file_name.clone().unwrap_or_else(|| {
        crate::names::sanitize_file_name(
            spec.url
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .rsplit('/')
                .next()
                .unwrap_or(""),
        )
    });
    let path = spec.dest_dir.join(&name);
    let mut stats = crate::extract::out::SinkStats::default();
    match fs::File::open(&path) {
        Ok(mut f) => {
            let mut h = crate::hash::Hasher::new(exp.algo);
            let mut buf = vec![0u8; 1 << 20];
            loop {
                if let Some(r) = control.stopped() {
                    return Err(stopped_error(r));
                }
                let n = std::io::Read::read(&mut f, &mut buf)
                    .map_err(|e| Error::disk(format!("Couldn't read {}", path.display()), e))?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                progress.verified.fetch_add(n as u64, Relaxed);
            }
            if h.finalize() == exp.digest {
                stats.checked_ok = 1;
            } else {
                stats.changed.push(name.clone());
            }
        }
        Err(_) => stats.missing.push(name.clone()),
    }
    if stats.checked_ok == 1 || spec.check == crate::extract::Check::Verify {
        return Ok(Outcome {
            path,
            bytes: 0,
            elapsed: started.elapsed(),
            resumed_from: 0,
            digest: None,
            final_url: spec.url.clone(),
            skipped: false,
            peak_connections: 0,
            extracted: Some(crate::extract::ExtractReport {
                format: "file".into(),
                stats,
                warnings: Vec::new(),
            }),
            peak_buffer_bytes: 0,
        });
    }
    let mut fix = spec.clone();
    fix.check = crate::extract::Check::Off;
    fix.overwrite = Overwrite::Replace;
    fix.file_name = Some(name);
    let mut o = download(&fix, progress, control, events)?;
    stats.repaired = 1;
    o.extracted = Some(crate::extract::ExtractReport {
        format: "file".into(),
        stats,
        warnings: Vec::new(),
    });
    Ok(o)
}

/// Extract while downloading, with no archive on disk: network buffers go
/// through the reassembler straight into the extractor.
fn download_streaming(job: Job<'_>, created_dest: bool, started: Instant) -> Result<Outcome> {
    let spec = job.spec;
    let progress = job.progress;
    let control = job.control;
    let dest = &spec.dest_dir;
    let mut attempts = 0u32;
    // Picking components from a zip: probe with one byte instead of opening
    // the whole file, since most of it may never be needed.
    let picking = (!spec.select.is_all() || spec.check != crate::extract::Check::Off)
        && spec
            .file_name
            .clone()
            .or_else(|| job.url.file_name_hint())
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".zip"));
    let (link, acc) = job
        .request_retrying_to(0, picking.then_some(0), None, &mut attempts)
        .map_err(fail_to_error)?;
    // A 206 probe body is useless for streaming; a 200 is the whole file.
    let link = if picking && acc.ranges {
        None
    } else {
        Some(link)
    };
    let name = choose_name(spec, None, &acc);
    let total = acc.total;
    progress
        .total
        .store(total.unwrap_or(crate::progress::UNKNOWN), Relaxed);
    progress.resumed_from.store(0, Relaxed);
    progress.written.store(0, Relaxed);
    progress.map.clear();
    let log_path = extract_log_path(dest, &spec.url);
    if log_path.exists() {
        (job.events)(Event::Info(
            "resuming: files the previous attempt finished will be skipped".into(),
        ));
    }
    let tag = archive_tag(total, &acc.validator);
    let index = prefetch_central_directory(&job, &acc, &name);
    if spec.check != crate::extract::Check::Off
        && let Some((cd, _)) = &index
    {
        // The zip's index has every file's size and CRC: check the install
        // against it without downloading anything.
        let router = extract_opts(spec, "").router(dest);
        let (ok, pre) = crate::extract::zip_check(cd, &router, progress);
        let bad = pre.missing.len() + pre.changed.len();
        if spec.check == crate::extract::Check::Verify || bad == 0 {
            if created_dest {
                let _ = fs::remove_dir(dest);
            }
            return Ok(check_outcome(spec, &acc, started, pre));
        }
        // Repair: download and rewrite only the bad files.
        let mut fix = spec.clone();
        fix.check = crate::extract::Check::Off;
        fix.overwrite = Overwrite::Replace;
        let mut skip = (*fix.select.skip).clone();
        skip.extend(ok);
        fix.select.skip = Arc::new(skip);
        let job2 = Job {
            spec: &fix,
            url: job.url.clone(),
            progress,
            control,
            events: job.events,
        };
        let mut o = download_streaming(job2, created_dest, started)?;
        if let Some(rep) = o.extracted.as_mut() {
            rep.stats.repaired = rep.stats.files;
            rep.stats.checked_ok = pre.checked_ok;
            rep.stats.missing = pre.missing;
            rep.stats.changed = pre.changed;
        }
        return Ok(o);
    }

    let max_conns = spec.max_connections.clamp(1, MAX_CONNECTIONS) as usize;
    let segmented = acc.ranges && max_conns > 1 && total.is_some_and(|t| t >= 2 * spec.min_split);

    // Component picker on a zip with a known index: never download the byte
    // ranges of unselected entries (mark them done). Not when hashing the
    // whole archive, which needs every byte.
    let mut skip_ranges = RangeSet::new();
    if let (Some((cd, cd_start)), Some(t)) = (&index, total)
        && !spec.select.is_all()
        && spec.expected.is_none()
        && acc.ranges
    {
        let mut needed = RangeSet::new();
        for (i, e) in cd.iter().enumerate() {
            let end = cd.get(i + 1).map(|n| n.offset).unwrap_or(*cd_start);
            let wanted = crate::extract::path::safe_path(&e.name)
                .ok()
                .flatten()
                .is_some_and(|p| spec.select.wants(&crate::extract::slash(&p.rel)));
            if wanted {
                needed.insert(e.offset, end);
            }
        }
        skip_ranges = RangeSet::from_ranges(&needed.gaps(t));
        (job.events)(Event::Info(format!(
            "downloading only the selected files: {} of {}",
            human(needed.len()),
            human(t)
        )));
    }
    let cd = index.map(|(cd, _)| cd);
    let first_needed = total.and_then(|t| skip_ranges.gaps(t).first().map(|g| g.0));
    let plan = stream_plan(
        spec.limits.ram(DEFAULT_RAM),
        max_conns,
        spec.stream_window,
        spec.min_split,
    );
    let max_conns = plan.conns;
    let window = plan.window;
    let pool = BufferPool::new(plan.bs, plan.buffers);
    // Room for every buffer the pool may hand out, even after a RAM raise.
    let (tx, rx) = bounded::<Msg>(4096);
    let digest_cell: Mutex<Option<Vec<u8>>> = Mutex::new(None);
    let opts = extract_opts(spec, &tag);
    let verify = || -> Result<()> {
        match &spec.expected {
            None => Ok(()),
            Some(exp) => match digest_cell.lock().unwrap().take() {
                Some(d) if d == exp.digest => Ok(()),
                Some(d) => Err(hash_mismatch(exp, &d)),
                None => Err(Error::new(
                    ErrorKind::Integrity,
                    "The archive hash couldn't be computed",
                )),
            },
        }
    };
    let mut peak = 1u32;
    let (mut t2, mut r2, mut v2) = (total, acc.ranges, acc.validator.clone());
    let (net, ext) = std::thread::scope(|s| {
        let (pool2, name, cd, opts, verify, digest_cell) =
            (pool.clone(), &name, &cd, &opts, &verify, &digest_cell);
        let ext = std::thread::Builder::new()
            .name("rivet-extract".into())
            .spawn_scoped(s, move || {
                let mut re = crate::stream::Reassembler::new(
                    rx,
                    pool2.clone(),
                    total,
                    spec.expected.as_ref().map(|e| e.algo),
                    progress,
                    control,
                )
                .digest_into(digest_cell);
                let r = crate::extract::extract_from(
                    &mut re,
                    name,
                    cd.as_deref(),
                    dest,
                    opts,
                    progress,
                    control,
                    verify,
                );
                drop(re);
                pool2.close(); // wake any connection waiting on the window or a buffer
                r
            })
            .expect("spawn extractor");
        let net = if total.is_some_and(|t| skip_ranges.covers(0, t)) {
            Ok(()) // nothing selected: nothing to download
        } else if segmented {
            // The first response starts at 0; use it only if byte 0 is needed.
            let first = link.filter(|_| first_needed == Some(0));
            let (pbs, ms) = (plan.bs as u64, plan.min_split);
            let ram_plan = |budget: u64| {
                let count = ((budget / pbs) as usize).max(12);
                let avail = count.saturating_sub(2 * max_conns + 4).max(4) as u64 * pbs;
                let w = (avail * ms / (ms + pbs))
                    .min(spec.stream_window)
                    .max(2 * pbs);
                (count, w)
            };
            let r = crate::segmented::run(
                &job,
                first,
                &acc,
                &tx,
                &pool,
                total.unwrap(),
                &skip_ranges,
                max_conns,
                Some(window),
                plan.min_split,
                &ram_plan,
            );
            peak = r.1;
            r.0
        } else {
            progress.connections.store(1, Relaxed);
            network_loop(
                &job,
                link,
                &tx,
                &pool,
                0,
                &mut t2,
                &mut r2,
                &mut v2,
                &mut attempts,
                None,
            )
        };
        progress.connections.store(0, Relaxed);
        drop(tx);
        (net, ext.join().expect("extractor panicked"))
    });

    match (ext, net) {
        (Ok(rep), _) => {
            let _ = fs::remove_dir(dest.join(STATE_DIR));
            progress.set_stage(Stage::Done);
            Ok(Outcome {
                path: dest.clone(),
                bytes: progress.received.load(Relaxed),
                elapsed: started.elapsed(),
                resumed_from: 0,
                digest: spec.expected.as_ref().map(|e| (e.algo, e.digest.clone())),
                final_url: acc.final_url.to_string(),
                skipped: false,
                peak_connections: peak,
                extracted: Some(rep),
                peak_buffer_bytes: pool.peak_bytes(),
            })
        }
        (Err(xe), Err(ne))
            if matches!(
                xe.kind,
                ErrorKind::Network | ErrorKind::Interrupted | ErrorKind::Cancelled
            ) =>
        {
            let files = progress.extracted_files.load(Relaxed);
            if ne.kind == ErrorKind::Cancelled && created_dest {
                let _ = fs::remove_dir(dest.join(STATE_DIR));
                let _ = fs::remove_dir(dest);
            }
            Err(match ne.kind {
                ErrorKind::Cancelled => Error::new(
                    ErrorKind::Cancelled,
                    "Cancelled; everything extracted so far was removed",
                ),
                ErrorKind::Interrupted => Error::new(
                    ErrorKind::Interrupted,
                    format!(
                        "Stopped after extracting {files} files. Run the same command again to resume: finished files are skipped"
                    ),
                ),
                _ => Error {
                    message: format!(
                        "{}. The {files} files extracted so far were kept; run the same command again to resume",
                        ne.message
                    ),
                    ..ne
                },
            })
        }
        (Err(xe), _) => {
            if created_dest {
                let _ = fs::remove_dir(dest.join(STATE_DIR));
                let _ = fs::remove_dir(dest);
            }
            Err(xe)
        }
    }
}

/// Part files this big (and up) skip Windows' zero-filling when elevated.
const SKIP_ZERO_FILL_MIN: u64 = 256 << 20;

fn open_part(path: &Path, resuming: bool, total: Option<u64>) -> io::Result<File> {
    let mut oo = OpenOptions::new();
    oo.read(true).write(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        oo.custom_flags(rivet_platform::storage::SEQUENTIAL_WRITE_FLAGS);
    }
    let f = oo.open(path)?;
    if !resuming {
        f.set_len(0)?;
    }
    if let Some(t) = total
        && f.metadata()?.len() != t
    {
        // Allocates the clusters now: fails early if the disk is full and
        // keeps the file contiguous.
        f.set_len(t)?;
        // Elevated: parallel segments write far ahead; skip zero-filling
        // the gaps. Safe because the resume log tracks every written range
        // and the file isn't finished until all of them are covered.
        if t >= SKIP_ZERO_FILL_MIN {
            rivet_platform::storage::skip_zero_fill(path, &f, t);
        }
    }
    Ok(f)
}

/// Single sequential stream (no range support, unknown size, or one connection).
#[allow(clippy::too_many_arguments)]
fn network_loop<'a>(
    job: &Job<'a>,
    mut link: Option<Link<'a>>,
    to_writer: &Sender<Msg>,
    pool: &BufferPool,
    start: u64,
    total: &mut Option<u64>,
    ranges: &mut bool,
    validator: &mut Validator,
    attempts: &mut u32,
    file: Option<&File>,
) -> Result<()> {
    let progress = job.progress;
    let control = job.control;
    let per_conn = crate::limits::Bucket::new(0);
    let mut offset = start;
    let mut offset_at_failure = u64::MAX;
    loop {
        if total.is_some_and(|t| offset >= t) {
            return Ok(());
        }
        let mut l = match link.take() {
            Some(l) => l,
            None => {
                // (Re)connect. Ranged continuation when the server allows it,
                // otherwise start over at 0.
                let resumable = *ranges && total.is_some();
                let from = if resumable { offset } else { 0 };
                let if_range = validator.header_value().map(str::to_string);
                match job.request_retrying(from, if_range.as_deref().filter(|_| from > 0), attempts)
                {
                    Ok((l, acc)) => {
                        progress.set_stage(Stage::Downloading);
                        if acc.start != offset
                            || acc.total != *total
                            || (from > 0
                                && acc.validator != *validator
                                && acc.validator != Validator::None)
                        {
                            if offset > 0 {
                                (job.events)(Event::Restarted {
                                    reason: if resumable {
                                        "the file on the server changed during the download".into()
                                    } else {
                                        "the server doesn't support resuming".into()
                                    },
                                });
                            }
                            if acc.start != 0 {
                                return Err(Error::new(
                                    ErrorKind::Http,
                                    "Server resumed at an unexpected offset",
                                ));
                            }
                            offset = 0;
                            to_writer.send(Msg::Reset).map_err(|_| writer_gone())?;
                            if acc.total != *total
                                && let (Some(t), Some(file)) = (acc.total, file)
                            {
                                file.set_len(t).map_err(|e| {
                                    Error::disk("Couldn't resize the partial file", e)
                                })?;
                            }
                            *total = acc.total;
                            progress
                                .total
                                .store(total.unwrap_or(crate::progress::UNKNOWN), Relaxed);
                        }
                        *ranges = acc.ranges;
                        *validator = acc.validator;
                        l
                    }
                    Err(Fail::RangeNotSatisfiable) => {
                        return Err(Error::new(
                            ErrorKind::Http,
                            "The server rejected the byte range it previously accepted",
                        ));
                    }
                    Err(f) => return Err(fail_to_error(f)),
                }
            }
        };
        progress.connections.store(1, Relaxed);
        let before = offset;
        let pumped = match pump(
            &mut l.c,
            &mut offset,
            to_writer,
            pool,
            progress,
            control,
            &job.spec.limits,
            &per_conn,
        ) {
            Ok(false) if total.is_some_and(|t| offset < t) && offset == before => {
                Err(PumpError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the server ended the response without sending data",
                )))
            }
            r => r,
        };
        match pumped {
            Ok(true) => {
                return Err(stopped_error(
                    control.stopped().unwrap_or(StopReason::Interrupt),
                ));
            }
            Ok(false) => {
                // Body ended. Done if size unknown, else loop (a server may send
                // a shorter range than requested).
                if total.is_none() {
                    return Ok(());
                }
                if total.is_some_and(|t| offset < t) {
                    *attempts = 0;
                }
            }
            Err(PumpError::WriterGone) => return Err(writer_gone()),
            Err(PumpError::Io(e)) => {
                if let Some(r) = control.stopped() {
                    return Err(stopped_error(r));
                }
                progress.connections.store(0, Relaxed);
                if offset != offset_at_failure {
                    *attempts = 0;
                }
                offset_at_failure = offset;
                *attempts += 1;
                let err = Error::io(
                    ErrorKind::Network,
                    format!(
                        "Connection to {} broke after {}",
                        job.url.host,
                        human(offset)
                    ),
                    e,
                );
                if *attempts > job.spec.max_retries {
                    return Err(Error {
                        message: format!(
                            "{} (gave up after {} attempts). Check your connection",
                            err.message, attempts
                        ),
                        ..err
                    });
                }
                job.backoff(*attempts, None, &err.to_string())
                    .map_err(fail_to_error)?;
            }
        }
    }
}

enum PumpError {
    Io(io::Error),
    WriterGone,
}

pub(crate) fn writer_gone() -> Error {
    Error::new(ErrorKind::Disk, "Writer stopped")
}

/// Move body bytes into pooled buffers and hand them to the writer. Returns
/// `Ok(true)` if stopped, `Ok(false)` at end of body.
#[allow(clippy::too_many_arguments)]
fn pump<S: io::Read + io::Write>(
    conn: &mut Conn<S>,
    offset: &mut u64,
    to_writer: &Sender<Msg>,
    pool: &BufferPool,
    progress: &Progress,
    control: &Control,
    limits: &Limits,
    per_conn: &crate::limits::Bucket,
) -> std::result::Result<bool, PumpError> {
    loop {
        // Live limits: RAM budget and per-connection cap.
        pool.fit_ram(limits.ram(DEFAULT_RAM), 4);
        per_conn.set_rate(limits.per_connection_bps.load(Relaxed));
        let Some(mut buf) = pool.get(control) else {
            return if control.stopped().is_some() {
                Ok(true)
            } else {
                Err(PumpError::WriterGone)
            };
        };
        let mut fill = 0;
        let mut end = false;
        let mut err = None;
        while fill < buf.len() {
            let step = limits
                .download
                .chunk()
                .min(per_conn.chunk())
                .min(buf.len() - fill);
            match conn.read_body(&mut buf[fill..fill + step]) {
                Ok(0) => {
                    end = true;
                    break;
                }
                Ok(n) => {
                    progress.mark_received(*offset + fill as u64, n as u64);
                    fill += n;
                    progress.received.fetch_add(n as u64, Relaxed);
                    limits.download.take(n as u64, control);
                    per_conn.take(n as u64, control);
                }
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
        if fill > 0 {
            to_writer
                .send(Msg::Data {
                    offset: *offset,
                    len: fill,
                    buf,
                })
                .map_err(|_| PumpError::WriterGone)?;
            *offset += fill as u64;
        } else {
            pool.put(buf);
        }
        if let Some(e) = err {
            return Err(PumpError::Io(e));
        }
        if end {
            return Ok(false);
        }
        if control.stopped().is_some() {
            return Ok(true);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn writer_loop(
    file: &File,
    rx: Receiver<Msg>,
    to_verifier: Option<Sender<Msg>>,
    pool: &BufferPool,
    progress: &Progress,
    state: &mut ResumeState,
    spath: &Path,
    interval: Duration,
    written: &Mutex<RangeSet>,
    limits: &Limits,
    control: &Control,
) -> io::Result<()> {
    let mut last_ckpt = Instant::now();
    for msg in rx {
        match msg {
            Msg::Data { offset, len, buf } => {
                limits.disk.take(len as u64, control);
                write_all_at(file, &buf[..len], offset)?;
                written.lock().unwrap().insert(offset, offset + len as u64);
                progress.written.fetch_add(len as u64, Relaxed);
                progress.mark_written(offset, len as u64);
                match &to_verifier {
                    Some(v) => {
                        if v.send(Msg::Data { offset, len, buf }).is_err() {
                            return Err(io::Error::other("verifier stopped"));
                        }
                    }
                    None => pool.put(buf),
                }
                if last_ckpt.elapsed() >= interval {
                    // Flush first, then record: the state never claims data that
                    // isn't durable.
                    file.sync_data()?;
                    state.done = written.lock().unwrap().ranges().to_vec();
                    state.save_atomic(spath)?;
                    last_ckpt = Instant::now();
                }
            }
            Msg::Reset => {
                written.lock().unwrap().clear();
                progress.written.store(0, Relaxed);
                progress.map.clear();
                state.done.clear();
                state.save_atomic(spath)?;
                if let Some(v) = &to_verifier {
                    let _ = v.send(Msg::Reset);
                }
            }
        }
    }
    Ok(())
}

fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(file, buf, offset)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(file, buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "write returned 0"));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, offset)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Hash the file strictly in order. In-order data is hashed straight from the
/// buffer it arrived in. Data that arrived out of order (parallel segments,
/// resumed ranges) is re-read from the file once the contiguous on-disk prefix
/// reaches it. That read usually comes from the OS cache, so verification needs
/// no extra RAM however the segments arrive. Returns (digest, bytes hashed).
fn verifier_loop(
    algo: HashAlgo,
    part: &Path,
    rx: Receiver<Msg>,
    pool: &BufferPool,
    progress: &Progress,
    written: &Mutex<RangeSet>,
) -> io::Result<(Vec<u8>, u64)> {
    let mut h = Hasher::new(algo);
    let mut next = 0u64;
    let mut file: Option<File> = None;
    let mut rbuf: Vec<u8> = Vec::new();
    let mut catch_up = |h: &mut Hasher, next: &mut u64| -> io::Result<()> {
        let frontier = written.lock().unwrap().contiguous_end(*next);
        while *next < frontier {
            if file.is_none() {
                file = Some(File::open(part)?);
                rbuf = vec![0u8; 1 << 20];
            }
            let n = (rbuf.len() as u64).min(frontier - *next) as usize;
            read_exact_at(file.as_ref().unwrap(), &mut rbuf[..n], *next)?;
            h.update(&rbuf[..n]);
            *next += n as u64;
            progress.verified.store(*next, Relaxed);
        }
        Ok(())
    };
    catch_up(&mut h, &mut next)?;
    for msg in rx {
        match msg {
            Msg::Data { offset, len, buf } => {
                if offset == next {
                    h.update(&buf[..len]);
                    next += len as u64;
                    progress.verified.store(next, Relaxed);
                }
                pool.put(buf);
                catch_up(&mut h, &mut next)?;
            }
            Msg::Reset => {
                h = Hasher::new(algo);
                next = 0;
                progress.verified.store(0, Relaxed);
            }
        }
    }
    catch_up(&mut h, &mut next)?;
    Ok((h.finalize(), next))
}

/// Human-readable size: binary units, 1 decimal.
pub fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::tests::Mock;

    #[test]
    fn human_sizes() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1023), "1023 B");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(human(3 << 30), "3.0 GiB");
    }

    #[test]
    fn pump_moves_body_through_pool_in_order() {
        let body: Vec<u8> = (0..20_000u32).map(|i| (i * 7) as u8).collect();
        let mut raw =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        raw.extend_from_slice(&body);
        let mut c = Conn::new(Mock::new(&raw, 1000));
        c.read_response(false).unwrap();
        let pool = BufferPool::new(4096, 4);
        let (tx, rx) = bounded(4);
        let progress = Progress::default();
        let control = Control::new();
        let mut offset = 0;
        let collector = std::thread::spawn({
            let pool = pool.clone();
            move || {
                let mut out = vec![];
                for m in rx {
                    if let Msg::Data { offset, len, buf } = m {
                        assert_eq!(offset as usize, out.len());
                        out.extend_from_slice(&buf[..len]);
                        pool.put(buf);
                    }
                }
                out
            }
        });
        let limits = Limits::default();
        let pc = crate::limits::Bucket::new(0);
        let stopped = pump(
            &mut c,
            &mut offset,
            &tx,
            &pool,
            &progress,
            &control,
            &limits,
            &pc,
        )
        .ok()
        .unwrap();
        drop(tx);
        assert!(!stopped);
        assert_eq!(collector.join().unwrap(), body);
        assert_eq!(progress.received.load(Relaxed), 20_000);
        assert!(pool.allocated() <= 4);
    }

    #[test]
    fn verifier_handles_out_of_order_data() {
        // Write a file in shuffled 4 KiB blocks; the verifier must still hash
        // it in order and match a straight hash.
        let dir = std::env::temp_dir().join(format!("rivet-verify-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("f.bin");
        let data: Vec<u8> = (0..64 * 4096u32).map(|i| (i % 251) as u8).collect();
        let f = File::create(&path).unwrap();
        f.set_len(data.len() as u64).unwrap();
        let pool = BufferPool::new(4096, 64);
        let control = Control::new();
        let progress = Progress::default();
        let written = Mutex::new(RangeSet::new());
        let (tx, rx) = bounded(64);
        let mut order: Vec<usize> = (0..64).collect();
        order.reverse();
        order.swap(3, 40);
        for &i in &order {
            let off = (i * 4096) as u64;
            write_all_at(&f, &data[i * 4096..(i + 1) * 4096], off).unwrap();
            written.lock().unwrap().insert(off, off + 4096);
            let mut b = pool.get(&control).unwrap();
            b[..4096].copy_from_slice(&data[i * 4096..(i + 1) * 4096]);
            tx.send(Msg::Data {
                offset: off,
                len: 4096,
                buf: b,
            })
            .unwrap();
        }
        drop(tx);
        let (d, n) =
            verifier_loop(HashAlgo::Sha256, &path, rx, &pool, &progress, &written).unwrap();
        let mut h = Hasher::new(HashAlgo::Sha256);
        h.update(&data);
        assert_eq!(n, data.len() as u64);
        assert_eq!(d, h.finalize());
        drop(f);
        let _ = fs::remove_dir_all(dir);
    }
}
