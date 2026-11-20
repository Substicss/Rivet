//! Segmented download engine: parallel byte-range connections across one or
//! more sources (mirrors) that serve the identical file.
//!
//! * **Work stealing.** Every missing byte range is a segment owned by at most
//!   one connection. An idle connection takes an unowned segment, or else
//!   splits the largest remaining one in half and takes the back half. The
//!   owner sees its end move and stops there. Fast connections and fast mirrors
//!   therefore end up doing most of the work, and the tail never waits on one
//!   slow connection for long.
//! * **Adaptive connection count.** Start with `initial_connections` and add
//!   one every couple of seconds while total throughput keeps rising by at
//!   least 10%, up to `max_connections`. Stop on a plateau or when a server
//!   answers 429/503.
//! * **Mirrors** are probed first and used only if they report the same size
//!   and support ranges. New connections go to the source with the best
//!   measured throughput per connection (unmeasured sources first).
//! * **Stalls.** A connection that receives nothing for `stall_timeout` gets
//!   its socket closed and its segment handed to someone else.
//! * Bytes are committed under the scheduler lock, so a byte is written by
//!   exactly one connection even while ranges are being split.

use crate::download::{Accepted, Fail, Job, Link, Msg, fail_to_error, human, stopped_error};
use crate::error::{Error, ErrorKind, Result};
use crate::pool::BufferPool;
use crate::progress::Event;
use crate::rangeset::RangeSet;
use crate::state::Validator;
use crate::url::Url;
use crossbeam_channel::Sender;
use std::sync::Mutex;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize};
use std::time::{Duration, Instant};

const SPLIT_ALIGN: u64 = 64 * 1024;
const NONE: usize = usize::MAX;
const NO_SOCK: u64 = u64::MAX;
const TICK: Duration = Duration::from_millis(250);
const RAMP_INTERVAL: Duration = Duration::from_secs(2);
const RAMP_GAIN: f64 = 1.10;
/// Throughput below this fraction of the previous level undoes the last added connection.
const RAMP_LOSS: f64 = 0.90;
/// Minimum pause before opening new connections after a 429/503.
const LIMIT_COOLDOWN: Duration = Duration::from_secs(3);
/// Retrying a server that said it's busy (429/503): wait at least this
/// much per attempt, whatever its Retry-After says, so a slot it is about
/// to free isn't asked for again and again first.
const BUSY_RETRY_MIN: Duration = Duration::from_millis(250);

struct Mirror {
    orig: Url,
    /// Where requests go: the final URL after redirects. Re-resolved from
    /// `orig` if it stops working (expired signed link).
    url: Mutex<Url>,
    validator: Validator,
    primary: bool,
    disabled: AtomicBool,
    failures: AtomicU32,
    conns: AtomicU32,
    bytes: AtomicU64,
    /// Throughput per connection (bytes/s, EMA). Negative = not measured yet.
    rate: Mutex<f64>,
}

impl Mirror {
    fn new(orig: Url, url: Url, validator: Validator, primary: bool) -> Self {
        Self {
            orig,
            url: Mutex::new(url),
            validator,
            primary,
            disabled: AtomicBool::new(false),
            failures: AtomicU32::new(0),
            conns: AtomicU32::new(0),
            bytes: AtomicU64::new(0),
            rate: Mutex::new(-1.0),
        }
    }
    fn host(&self) -> &str {
        &self.orig.host
    }
}

#[derive(Debug)]
struct Seg {
    pos: u64,
    end: u64,
    owner: Option<usize>,
}

#[derive(Default)]
struct Sched {
    segs: Vec<Seg>,
    fail_streak: u32,
    fatal: Option<Error>,
    changed: bool,
    limit_hit: bool,
    halt: bool,
}

impl Sched {
    /// Give worker `wid` a segment: an unowned one (lowest offset first, to keep
    /// writes roughly sequential), else the back half of the largest one.
    /// `limit`: only hand out bytes below it (the streaming window).
    fn assign(&mut self, wid: usize, min_split: u64, limit: u64) -> Option<usize> {
        if let Some((i, _)) = self
            .segs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.owner.is_none() && s.pos < s.end && s.pos < limit)
            .min_by_key(|(_, s)| s.pos)
        {
            self.segs[i].owner = Some(wid);
            return Some(i);
        }
        let (i, rem) = self
            .segs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.owner.is_some() && s.pos < s.end && s.pos < limit)
            .map(|(i, s)| (i, s.end.min(limit) - s.pos))
            .max_by_key(|&(_, r)| r)?;
        if rem < 2 * min_split {
            return None;
        }
        let s = &self.segs[i];
        let mut mid = s.pos + rem / 2;
        let aligned = mid / SPLIT_ALIGN * SPLIT_ALIGN;
        if aligned >= s.pos + min_split {
            mid = aligned;
        }
        let end = s.end;
        self.segs[i].end = mid;
        self.segs.push(Seg {
            pos: mid,
            end,
            owner: Some(wid),
        });
        Some(self.segs.len() - 1)
    }

    fn has_work(&self, min_split: u64, limit: u64) -> bool {
        self.segs.iter().any(|s| {
            s.pos < s.end
                && s.pos < limit
                && (s.owner.is_none() || s.end.min(limit) - s.pos >= 2 * min_split)
        })
    }

    fn done(&self) -> bool {
        self.segs.iter().all(|s| s.pos >= s.end)
    }

    /// Accept `n` bytes read by `wid` at `from`. Returns how many may be written:
    /// fewer if the segment's end moved (split), 0 if it was taken away.
    fn commit(&mut self, wid: usize, seg: usize, from: u64, n: u64) -> u64 {
        let s = &mut self.segs[seg];
        if s.owner != Some(wid) || s.pos != from {
            return 0;
        }
        let keep = n.min(s.end.saturating_sub(s.pos));
        s.pos += keep;
        if keep > 0 {
            self.fail_streak = 0;
        }
        keep
    }

    fn release(&mut self, wid: usize, seg: usize) {
        if let Some(s) = self.segs.get_mut(seg)
            && s.owner == Some(wid)
        {
            s.owner = None;
        }
    }
}

struct Slot {
    active: AtomicBool,
    last_read_ms: AtomicU64,
    sock: AtomicU64,
    seg: AtomicUsize,
    mirror: AtomicUsize,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            active: AtomicBool::new(false),
            last_read_ms: AtomicU64::new(0),
            sock: AtomicU64::new(NO_SOCK),
            seg: AtomicUsize::new(NONE),
            mirror: AtomicUsize::new(0),
        }
    }
}

struct Ctx<'j, 'a> {
    job: &'j Job<'a>,
    to_writer: &'j Sender<Msg>,
    pool: &'j BufferPool,
    mirrors: Vec<Mirror>,
    sched: Mutex<Sched>,
    slots: Vec<Slot>,
    total: u64,
    min_split: u64,
    t0: Instant,
    /// Connections we aim to run. Lowered when a server limits connections
    /// or more connections made things slower. Workers above it retire at
    /// their next segment boundary.
    target: AtomicUsize,
    /// No new connections before this time (after a 429/503).
    cooldown_until_ms: AtomicU64,
    /// Streaming extraction: connections stay within this many bytes ahead
    /// of what the extractor has consumed (`Progress::consumed`). 0 = off.
    /// Adjusted live when the RAM limit changes.
    window: AtomicU64,
    /// Connection ceiling when no live limit is set.
    max_conns: usize,
}

enum End {
    SegDone,
    /// The segment was taken away or shrank under us; connection is dirty.
    Lost,
    /// The server ended the body before our range end (connection may be reusable).
    BodyEnded,
    Stopped,
    WriterGone,
    Io(std::io::Error),
}

impl<'a> Ctx<'_, 'a> {
    fn now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    /// Highest offset (exclusive) connections may download right now.
    fn limit(&self) -> u64 {
        match self.window.load(Relaxed) {
            0 => u64::MAX,
            w => self.job.progress.consumed.load(Relaxed).saturating_add(w),
        }
    }

    fn streaming(&self) -> bool {
        self.window.load(Relaxed) != 0
    }

    /// Connection ceiling: the live limit if set, else the job's.
    fn ceiling(&self) -> usize {
        match self.job.spec.limits.max_connections.load(Relaxed) {
            0 => self.max_conns,
            n => (n as usize).clamp(1, self.slots.len()),
        }
    }

    fn active(&self) -> usize {
        self.slots.iter().filter(|s| s.active.load(SeqCst)).count()
    }

    /// Connections currently open and being served.
    fn connected(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.active.load(SeqCst) && s.sock.load(SeqCst) != NO_SOCK)
            .count()
    }

    fn enabled(&self) -> usize {
        self.mirrors
            .iter()
            .filter(|m| !m.disabled.load(Relaxed))
            .count()
    }

    fn set_fatal(&self, e: Error) {
        let mut s = self.sched.lock().unwrap();
        if s.fatal.is_none() {
            s.fatal = Some(e);
        }
        s.halt = true;
    }

    fn release(&self, wid: usize, seg: usize) {
        self.sched.lock().unwrap().release(wid, seg);
    }

    fn disable(&self, mi: usize, why: &Error) {
        let m = &self.mirrors[mi];
        if !m.disabled.swap(true, SeqCst) {
            (self.job.events)(Event::Info(format!(
                "source {} dropped: {}",
                m.host(),
                why.message
            )));
        }
        if self.enabled() == 0 {
            self.set_fatal(Error::new(
                why.kind,
                format!(
                    "Every source failed. Last error: {}. Run the same command again to resume",
                    why.message
                ),
            ));
        }
    }

    /// Source for a new connection: the best measured throughput per
    /// connection, with unmeasured sources tried first.
    fn pick_mirror(&self) -> Option<usize> {
        let mut best: Option<(usize, f64, u32)> = None;
        for (i, m) in self.mirrors.iter().enumerate() {
            if m.disabled.load(Relaxed) {
                continue;
            }
            let r = *m.rate.lock().unwrap();
            let score = if r < 0.0 { f64::INFINITY } else { r };
            let conns = m.conns.load(Relaxed);
            let better = match best {
                None => true,
                Some((_, bs, bc)) => score > bs || (score == bs && conns < bc),
            };
            if better {
                best = Some((i, score, conns));
            }
        }
        best.map(|b| b.0)
    }

    /// Open a ranged response for `[pos, end)` on mirror `m`.
    fn open(
        &self,
        m: &Mirror,
        reuse: Option<Link<'a>>,
        pos: u64,
        end: u64,
    ) -> std::result::Result<Link<'a>, Fail> {
        let url = m.url.lock().unwrap().clone();
        let ifr = m.validator.header_value();
        let r = match self
            .job
            .request(&url, pos, Some(end - 1), ifr, true, false, reuse)
        {
            // The redirect target may be an expired signed link: resolve again.
            Err(Fail::Gone(_)) if url != m.orig => {
                let r = self
                    .job
                    .request(&m.orig, pos, Some(end - 1), ifr, true, false, None);
                if let Ok((_, _, a)) = &r {
                    *m.url.lock().unwrap() = a.final_url.clone();
                }
                r
            }
            r => r,
        };
        let (link, resp, acc) = r?;
        if resp.status == 206 && acc.start == pos && acc.total == Some(self.total) {
            return Ok(link);
        }
        if m.primary && (resp.status == 200 || acc.total != Some(self.total)) {
            self.sched.lock().unwrap().changed = true;
            return Err(Fail::Fatal(Error::new(
                ErrorKind::Changed,
                "The file changed on the server during the download",
            )));
        }
        Err(Fail::Fatal(Error::new(
            ErrorKind::Http,
            format!(
                "{} answered a range request with {} (size {}): not usable as a source",
                m.host(),
                resp.status,
                acc.total.map(human).unwrap_or("?".into())
            ),
        )))
    }

    /// Returns true if the worker should exit.
    fn handle_fail(&self, mi: usize, f: Fail, my_fails: &mut u32) -> bool {
        let m = &self.mirrors[mi];
        let job = self.job;
        match f {
            Fail::Fatal(e) if matches!(e.kind, ErrorKind::Interrupted | ErrorKind::Cancelled) => {
                true
            }
            Fail::Fatal(e) if e.kind == ErrorKind::Changed => {
                let mut s = self.sched.lock().unwrap();
                s.changed = true;
                s.halt = true;
                true
            }
            Fail::Retry { err, after, status } => {
                if matches!(status, Some(429 | 503)) {
                    // The server is limiting connections: cap at what it is
                    // serving right now, pause new connections for a while,
                    // and give this slot back if others are still downloading.
                    let serving = self.connected().max(1);
                    self.target.fetch_min(serving, SeqCst);
                    let pause = after.unwrap_or_default().max(LIMIT_COOLDOWN);
                    self.cooldown_until_ms
                        .fetch_max(self.now_ms() + pause.as_millis() as u64, SeqCst);
                    self.sched.lock().unwrap().limit_hit = true;
                    if self.active() > 1 {
                        return true;
                    }
                }
                let n = m.failures.fetch_add(1, Relaxed) + 1;
                *my_fails += 1;
                let streak = {
                    let mut s = self.sched.lock().unwrap();
                    s.fail_streak += 1;
                    s.fail_streak
                };
                let budget = job.spec.max_retries * self.active().max(1) as u32;
                if streak > budget {
                    self.set_fatal(Error::new(
                        err.kind,
                        format!(
                            "{} (gave up after {streak} failed attempts in a row). Check your connection and run the same command again to resume",
                            err.message
                        ),
                    ));
                    return true;
                }
                if n >= 5 && self.enabled() > 1 {
                    self.disable(mi, &err);
                }
                let mut delay = job.retry_delay(*my_fails, after);
                if matches!(status, Some(429 | 503)) {
                    delay = delay.max(BUSY_RETRY_MIN * *my_fails);
                }
                job.progress.retries.fetch_add(1, Relaxed);
                (job.events)(Event::Retry {
                    attempt: *my_fails,
                    delay_ms: delay.as_millis() as u64,
                    reason: err.to_string(),
                });
                job.sleep(delay).is_err() || self.sched.lock().unwrap().halt
            }
            other => {
                let e = fail_to_error(other);
                self.disable(mi, &e);
                self.sched.lock().unwrap().halt
            }
        }
    }

    fn worker(&self, wid: usize, mut initial: Option<(Link<'a>, usize)>) {
        let slot = &self.slots[wid];
        let control = self.job.control;
        let mut keep: Option<(Link<'a>, usize)> = None;
        let mut my_fails = 0u32;
        let per_conn = crate::limits::Bucket::new(0);
        loop {
            if control.stopped().is_some() || self.sched.lock().unwrap().halt {
                break;
            }
            // Retire if we are above the target (server limit, or more
            // connections were slower).
            if initial.is_none() && self.active() > self.target.load(SeqCst) {
                break;
            }
            let (seg, mi, pre) = match initial.take() {
                Some((link, seg)) => (seg, 0, Some(link)),
                None => {
                    let lim = self.limit();
                    let Some(seg) = self.sched.lock().unwrap().assign(wid, self.min_split, lim)
                    else {
                        break;
                    };
                    let Some(mi) = self.pick_mirror() else {
                        self.release(wid, seg);
                        break;
                    };
                    (seg, mi, None)
                }
            };
            slot.seg.store(seg, SeqCst);
            slot.mirror.store(mi, SeqCst);
            slot.last_read_ms.store(self.now_ms(), SeqCst);
            let m = &self.mirrors[mi];
            let (mut pos, end) = {
                let s = self.sched.lock().unwrap();
                (s.segs[seg].pos, s.segs[seg].end)
            };
            let mut link = match pre {
                Some(l) => l,
                None => {
                    let reuse = keep.take().filter(|(_, km)| *km == mi).map(|(l, _)| l);
                    match self.open(m, reuse, pos, end) {
                        Ok(l) => l,
                        Err(f) => {
                            slot.seg.store(NONE, SeqCst);
                            self.release(wid, seg);
                            if self.handle_fail(mi, f, &mut my_fails) {
                                break;
                            }
                            continue;
                        }
                    }
                }
            };
            slot.sock.store(link.guard.id, SeqCst);
            m.conns.fetch_add(1, Relaxed);
            let r = self.stream(wid, seg, mi, &mut link, &mut pos, &mut my_fails, &per_conn);
            m.conns.fetch_sub(1, Relaxed);
            slot.sock.store(NO_SOCK, SeqCst);
            slot.seg.store(NONE, SeqCst);
            self.release(wid, seg);
            match r {
                End::SegDone | End::BodyEnded => {
                    // A source is "healthy" again only after a clean finish, so
                    // one that always breaks mid-stream gets dropped.
                    if matches!(r, End::SegDone) {
                        m.failures.store(0, Relaxed);
                    }
                    if link.c.reusable() {
                        keep = Some((link, mi));
                    }
                }
                End::Lost => {}
                End::Stopped | End::WriterGone => break,
                End::Io(e) => {
                    if control.stopped().is_some() {
                        break;
                    }
                    let f = Fail::Retry {
                        err: Error::io(
                            ErrorKind::Network,
                            format!("Connection to {} broke", m.host()),
                            e,
                        ),
                        after: None,
                        status: None,
                    };
                    if self.handle_fail(mi, f, &mut my_fails) {
                        break;
                    }
                }
            }
        }
        slot.seg.store(NONE, SeqCst);
        slot.active.store(false, SeqCst);
    }

    #[allow(clippy::too_many_arguments)]
    fn stream(
        &self,
        wid: usize,
        seg: usize,
        mi: usize,
        link: &mut Link<'a>,
        pos: &mut u64,
        my_fails: &mut u32,
        per_conn: &crate::limits::Bucket,
    ) -> End {
        let limits = &self.job.spec.limits;
        let m = &self.mirrors[mi];
        let slot = &self.slots[wid];
        let control = self.job.control;
        let progress = self.job.progress;
        let mut got_any = false;
        loop {
            let end = {
                let s = self.sched.lock().unwrap();
                let sg = &s.segs[seg];
                if s.halt || sg.owner != Some(wid) || sg.pos != *pos {
                    return End::Lost;
                }
                sg.end
            };
            if *pos >= end {
                return End::SegDone;
            }
            if control.stopped().is_some() {
                return End::Stopped;
            }
            // Streaming window: wait while we are too far ahead of the extractor.
            let lim = loop {
                let lim = self.limit();
                if *pos < lim {
                    break lim;
                }
                if control.stopped().is_some() {
                    return End::Stopped;
                }
                if self.sched.lock().unwrap().halt {
                    return End::Lost;
                }
                if self.pool.is_closed() {
                    return End::WriterGone; // the consumer has finished or failed
                }
                slot.last_read_ms.store(self.now_ms(), Relaxed); // paused, not stalled
                std::thread::sleep(Duration::from_millis(2));
                limits.window_wait_ns.fetch_add(2_000_000, Relaxed);
            };
            per_conn.set_rate(limits.per_connection_bps.load(Relaxed));
            // The connection holding the next byte the extractor needs may
            // go over a (just lowered) RAM limit, so it can never be starved.
            let near_front = self.streaming()
                && *pos < progress.consumed.load(Relaxed) + 2 * self.pool.buf_size() as u64;
            let got = if near_front {
                self.pool.get_urgent(control)
            } else {
                self.pool.get(control)
            };
            let Some(mut buf) = got else {
                return if control.stopped().is_some() {
                    End::Stopped
                } else {
                    End::WriterGone
                };
            };
            let want = (buf.len() as u64).min(end - *pos).min(lim - *pos) as usize;
            let (mut fill, mut eof, mut err) = (0, false, None);
            while fill < want {
                let step = limits
                    .download
                    .chunk()
                    .min(per_conn.chunk())
                    .min(want - fill);
                match link.c.read_body(&mut buf[fill..fill + step]) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => {
                        progress.mark_received(*pos + fill as u64, n as u64);
                        fill += n;
                        progress.received.fetch_add(n as u64, Relaxed);
                        slot.last_read_ms.store(self.now_ms(), Relaxed);
                        limits.download.take(n as u64, control);
                        per_conn.take(n as u64, control);
                        slot.last_read_ms.store(self.now_ms(), Relaxed); // throttled, not stalled
                    }
                    Err(e) => {
                        err = Some(e);
                        break;
                    }
                }
            }
            let keep = self
                .sched
                .lock()
                .unwrap()
                .commit(wid, seg, *pos, fill as u64);
            if keep > 0 {
                let msg = Msg::Data {
                    offset: *pos,
                    len: keep as usize,
                    buf,
                };
                if self.to_writer.send(msg).is_err() {
                    return End::WriterGone;
                }
                *pos += keep;
                got_any = true;
                m.bytes.fetch_add(keep, Relaxed);
                *my_fails = 0;
            } else {
                self.pool.put(buf);
            }
            if let Some(e) = err {
                return End::Io(e);
            }
            if (keep as usize) < fill {
                return End::Lost;
            }
            if eof {
                if *pos >= end {
                    return End::SegDone;
                }
                if !got_any {
                    return End::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "the server ended the response without sending data",
                    ));
                }
                return End::BodyEnded;
            }
        }
    }
}

fn probe<'a>(job: &Job<'a>, url: &str, total: u64) -> std::result::Result<Mirror, String> {
    let u = Url::parse(url)?;
    match job.request(&u, 0, Some(0), None, true, true, None) {
        Ok((_, r, a)) if r.status == 206 && a.total == Some(total) => {
            Ok(Mirror::new(u, a.final_url, a.validator, false))
        }
        Ok((_, r, a)) if r.status == 206 => Err(format!(
            "different size ({} instead of {}), so not the same file",
            a.total.map(human).unwrap_or("?".into()),
            human(total)
        )),
        Ok(_) => Err("it doesn't support byte ranges".into()),
        Err(f) => Err(fail_to_error(f).message),
    }
}

/// Run the segmented download of the gaps in `done`. `first` is the already
/// open response from the primary, starting at the first gap. Returns the
/// result and the peak number of parallel connections.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run<'a>(
    job: &Job<'a>,
    first: Option<Link<'a>>,
    acc: &Accepted,
    to_writer: &Sender<Msg>,
    pool: &BufferPool,
    total: u64,
    done: &RangeSet,
    max_conns: usize,
    window: Option<u64>,
    min_split: u64,
    ram_plan: &dyn Fn(u64) -> (usize, u64),
) -> (Result<()>, u32) {
    let spec = job.spec;
    let control = job.control;
    let progress = job.progress;

    let mut mirrors = vec![Mirror::new(
        job.url.clone(),
        acc.final_url.clone(),
        acc.validator.clone(),
        true,
    )];
    if !spec.mirrors.is_empty() {
        let results: Vec<_> = std::thread::scope(|s| {
            let hs: Vec<_> = spec
                .mirrors
                .iter()
                .map(|m| s.spawn(move || probe(job, m, total)))
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (u, r) in spec.mirrors.iter().zip(results) {
            match r {
                Ok(m) => mirrors.push(m),
                Err(why) => (job.events)(Event::Info(format!("mirror {u} not used: {why}"))),
            }
        }
    }

    let segs = done
        .gaps(total)
        .into_iter()
        .enumerate()
        .map(|(i, (a, b))| Seg {
            pos: a,
            end: b,
            owner: (i == 0 && first.is_some()).then_some(0),
        })
        .collect();
    let ctx = Ctx {
        job,
        to_writer,
        pool,
        mirrors,
        sched: Mutex::new(Sched {
            segs,
            ..Default::default()
        }),
        slots: (0..crate::download::MAX_CONNECTIONS as usize)
            .map(|_| Slot::default())
            .collect(),
        total,
        min_split: min_split.max(SPLIT_ALIGN),
        t0: Instant::now(),
        target: AtomicUsize::new((spec.initial_connections as usize).clamp(1, max_conns)),
        cooldown_until_ms: AtomicU64::new(0),
        window: AtomicU64::new(window.unwrap_or(0)),
        max_conns,
    };
    let mut ram_seen = spec.limits.ram_bytes.load(Relaxed);
    let mut ceiling_seen = ctx.ceiling();
    // Start within the live connection cap too.
    ctx.target
        .store(ctx.target.load(SeqCst).min(ceiling_seen), SeqCst);
    let stall_ms = spec.stall_timeout.as_millis() as u64;
    let mut peak = 1u32;

    std::thread::scope(|s| {
        let spawn = |wid: usize, init: Option<(Link<'a>, usize)>| {
            ctx.slots[wid].active.store(true, SeqCst);
            let ctx = &ctx;
            std::thread::Builder::new()
                .name(format!("rivet-conn-{wid}"))
                .stack_size(256 * 1024)
                .spawn_scoped(s, move || ctx.worker(wid, init))
                .expect("spawn connection thread");
        };
        spawn(0, first.map(|l| (l, 0)));

        let mut ramp = ctx.target.load(SeqCst) < ctx.ceiling();
        let mut limit_reported = false;
        let mut rate_before = 0.0f64;
        let mut last_change = Instant::now();
        let mut ema = 0.0f64;
        let mut last_tick = Instant::now();
        let mut last_rx = progress.received.load(Relaxed);
        let mut mirror_last: Vec<u64> = ctx.mirrors.iter().map(|m| m.bytes.load(Relaxed)).collect();

        loop {
            std::thread::sleep(Duration::from_millis(40));
            if control.stopped().is_some() || pool.is_closed() {
                break;
            }
            let active = ctx.active();
            {
                let sc = ctx.sched.lock().unwrap();
                if sc.halt || (sc.done() && active == 0) {
                    break;
                }
            }

            if last_tick.elapsed() >= TICK && spec.limits.is_paused() {
                // Paused by an automatic rule: no connection is stalled, and
                // nothing ramps up; the clocks restart on resume.
                let now = ctx.now_ms();
                for slot in &ctx.slots {
                    slot.last_read_ms.store(now, SeqCst);
                }
                last_tick = Instant::now();
                last_change = Instant::now();
                last_rx = progress.received.load(Relaxed);
                continue;
            }
            if last_tick.elapsed() >= TICK {
                let dt = last_tick.elapsed().as_secs_f64();
                last_tick = Instant::now();
                let rx = progress.received.load(Relaxed);
                let inst = (rx - last_rx) as f64 / dt;
                last_rx = rx;
                ema = if ema == 0.0 {
                    inst
                } else {
                    ema * 0.7 + inst * 0.3
                };
                for (i, m) in ctx.mirrors.iter().enumerate() {
                    let b = m.bytes.load(Relaxed);
                    let conns = m.conns.load(Relaxed);
                    if conns > 0 {
                        let per = (b - mirror_last[i]) as f64 / dt / conns as f64;
                        let mut r = m.rate.lock().unwrap();
                        *r = if *r < 0.0 { per } else { *r * 0.7 + per * 0.3 };
                    }
                    mirror_last[i] = b;
                }

                // Stalled connections: hand their segment to someone else.
                let now = ctx.now_ms();
                for (wid, slot) in ctx.slots.iter().enumerate() {
                    let seg = slot.seg.load(SeqCst);
                    if !slot.active.load(SeqCst) || seg == NONE {
                        continue;
                    }
                    if now.saturating_sub(slot.last_read_ms.load(SeqCst)) > stall_ms {
                        slot.last_read_ms.store(now, SeqCst);
                        ctx.release(wid, seg);
                        let sock = slot.sock.load(SeqCst);
                        if sock != NO_SOCK {
                            control.shutdown_one(sock);
                        }
                        let m = &ctx.mirrors[slot.mirror.load(SeqCst)];
                        m.failures.fetch_add(1, Relaxed);
                        (job.events)(Event::Info(format!(
                            "{}: no data for {}s, moving that part to another connection",
                            m.host(),
                            stall_ms / 1000
                        )));
                    }
                }

                // Live limits: RAM budget (buffers, read-ahead window) and
                // the connection ceiling.
                let ram = spec.limits.ram_bytes.load(Relaxed);
                if ram != ram_seen {
                    ram_seen = ram;
                    let (buffers, w) = ram_plan(spec.limits.ram(crate::download::DEFAULT_RAM));
                    pool.set_limit(buffers);
                    if ctx.streaming() {
                        ctx.window.store(w, SeqCst);
                    }
                }
                let ceiling = ctx.ceiling();
                if ceiling != ceiling_seen {
                    if ceiling > ceiling_seen {
                        ramp = true; // allowed more: try adding again
                    }
                    ceiling_seen = ceiling;
                }
                if ctx.target.load(SeqCst) > ceiling {
                    ctx.target.store(ceiling, SeqCst);
                }

                // Adaptive connection count.
                let target = ctx.target.load(SeqCst);
                let limited = std::mem::take(&mut ctx.sched.lock().unwrap().limit_hit);
                if limited {
                    ramp = false;
                    if !limit_reported {
                        limit_reported = true;
                        (job.events)(Event::Info(format!(
                            "{} is limiting connections; using {}",
                            ctx.mirrors[0].host(),
                            ctx.target.load(SeqCst)
                        )));
                    }
                } else if ramp && active >= target && last_change.elapsed() >= RAMP_INTERVAL {
                    if rate_before == 0.0 || ema >= rate_before * RAMP_GAIN {
                        // Faster than before (or first measurement): try one more.
                        rate_before = ema;
                        ctx.target.store((target + 1).min(ceiling), SeqCst);
                        last_change = Instant::now();
                        ramp = target + 1 < ceiling;
                    } else if ema < rate_before * RAMP_LOSS && target > 1 {
                        // The last connection made things slower: undo it.
                        ctx.target.store(target - 1, SeqCst);
                        ramp = false;
                        (job.events)(Event::Info(format!(
                            "more connections were slower; using {}",
                            target - 1
                        )));
                    } else {
                        ramp = false;
                    }
                }
            }

            // Fill free slots while there is work to hand out.
            while ctx.now_ms() >= ctx.cooldown_until_ms.load(SeqCst)
                && ctx.active() < ctx.target.load(SeqCst)
                && ctx
                    .sched
                    .lock()
                    .unwrap()
                    .has_work(ctx.min_split, ctx.limit())
            {
                let Some(wid) = ctx.slots.iter().position(|s| !s.active.load(SeqCst)) else {
                    break;
                };
                spawn(wid, None);
            }
            let a = ctx.active() as u32;
            peak = peak.max(a);
            progress.connections.store(a, Relaxed);
        }

        // Wind down: workers notice `halt`; unblock any in a socket read.
        ctx.sched.lock().unwrap().halt = true;
        for slot in &ctx.slots {
            let sock = slot.sock.load(SeqCst);
            if sock != NO_SOCK {
                control.shutdown_one(sock);
            }
        }
    });
    progress.connections.store(0, Relaxed);

    let sc = ctx.sched.into_inner().unwrap();
    let result = if let Some(r) = control.stopped() {
        Err(stopped_error(r))
    } else if sc.changed {
        Err(Error::new(
            ErrorKind::Changed,
            "The file changed on the server during the download",
        ))
    } else if let Some(e) = sc.fatal {
        Err(e)
    } else if !sc.done() {
        Err(crate::download::writer_gone())
    } else {
        Ok(())
    };
    (result, peak)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sched(segs: &[(u64, u64, Option<usize>)]) -> Sched {
        Sched {
            segs: segs
                .iter()
                .map(|&(pos, end, owner)| Seg { pos, end, owner })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn assigns_unowned_lowest_first_then_splits_largest() {
        let mut s = sched(&[(500, 600, None), (100, 200, None), (0, 10_000_000, Some(0))]);
        assert_eq!(s.assign(1, 1 << 20, u64::MAX), Some(1));
        assert_eq!(s.assign(2, 1 << 20, u64::MAX), Some(0));
        // Next: split the big owned one, aligned to 64 KiB.
        let i = s.assign(3, 1 << 20, u64::MAX).unwrap();
        let (a, b) = (s.segs[2].end, s.segs[i].pos);
        assert_eq!(a, b);
        assert_eq!(b % SPLIT_ALIGN, 0);
        assert_eq!(s.segs[i].end, 10_000_000);
        assert_eq!(s.segs[i].owner, Some(3));
        assert!(b > 4_000_000 && b < 6_000_000);
    }

    #[test]
    fn no_split_below_min() {
        let mut s = sched(&[(0, 3 << 20, Some(0))]);
        assert!(s.assign(1, 2 << 20, u64::MAX).is_none());
        assert!(!s.has_work(2 << 20, u64::MAX));
        assert!(s.has_work(1 << 20, u64::MAX));
    }

    #[test]
    fn commit_respects_ownership_and_shrunk_end() {
        let mut s = sched(&[(0, 1000, Some(0))]);
        assert_eq!(s.commit(0, 0, 0, 400), 400);
        assert_eq!(s.commit(1, 0, 400, 100), 0, "not the owner");
        assert_eq!(s.commit(0, 0, 0, 100), 0, "stale position");
        s.segs[0].end = 450; // split happened
        assert_eq!(s.commit(0, 0, 400, 100), 50);
        assert!(s.done());
    }

    #[test]
    fn splitting_never_loses_or_duplicates_bytes() {
        // Simulate random reads, splits and steals; the union of committed
        // bytes must be exactly [0, total) with no overlaps.
        let total = 50_000_000u64;
        let mut s = sched(&[(0, total, Some(0))]);
        let mut seed = 99u64;
        let mut rnd = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        let mut owned: Vec<Option<usize>> = vec![Some(0), None, None, None, None];
        let mut committed = RangeSet::new();
        let mut sum = 0;
        for _ in 0..100_000 {
            if s.done() {
                break;
            }
            let w = rnd(5) as usize;
            match owned[w] {
                None => owned[w] = s.assign(w, 256 * 1024, u64::MAX),
                Some(seg) => {
                    let from = s.segs[seg].pos;
                    let n = rnd(300_000) + 1;
                    let k = s.commit(w, seg, from, n);
                    if k > 0 {
                        assert!(
                            !committed.covers(from, from + 1),
                            "duplicate byte at {from}"
                        );
                        committed.insert(from, from + k);
                        sum += k;
                    }
                    if k < n || rnd(50) == 0 {
                        s.release(w, seg);
                        owned[w] = None;
                    }
                }
            }
        }
        assert!(s.done());
        assert_eq!(sum, total);
        assert!(committed.covers(0, total));
    }
}
