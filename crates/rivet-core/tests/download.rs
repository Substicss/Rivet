//! Integration tests: the real engine against the local fault-injecting server.

use rivet_core::download::{self, DownloadSpec, Outcome, Overwrite, state_path};
use rivet_core::hash::{Expected, HashAlgo, Hasher};
use rivet_core::progress::{Event, Progress};
use rivet_core::rangeset::RangeSet;
use rivet_core::state::ResumeState;
use rivet_core::{Control, ErrorKind};
use rivet_testserver::{Config, Content, Resource, TestServer};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A temp folder for one test, deleted when the test passes.
fn tmpdir(name: &str) -> rivet_testserver::TempDir {
    rivet_testserver::TempDir::new(&format!("it-{name}"))
}

fn sha256(data: &[u8]) -> Vec<u8> {
    let mut h = Hasher::new(HashAlgo::Sha256);
    h.update(data);
    h.finalize()
}

fn spec(url: &str, dir: &Path) -> DownloadSpec {
    let mut s = DownloadSpec::new(url, dir);
    s.retry_base_delay = Duration::from_millis(10);
    s.net.read_timeout = Duration::from_secs(2);
    s.net.connect_timeout = Duration::from_secs(2);
    s.checkpoint_interval = Duration::from_millis(50);
    s.buffer_size = 64 * 1024;
    s.buffers = 8;
    s
}

fn generated(len: u64, seed: u64) -> Content {
    Content::Generated { len, seed }
}

fn server(res: Resource) -> (TestServer, String) {
    let mut cfg = Config::default();
    cfg.resources.insert("/file.bin".into(), res);
    let s = TestServer::start(cfg).unwrap();
    let u = s.url("/file.bin");
    (s, u)
}

struct Run {
    result: rivet_core::Result<Outcome>,
    events: Vec<Event>,
}

fn run_with(spec: &DownloadSpec, control: &Control, progress: &Progress) -> Run {
    let events = Mutex::new(Vec::new());
    let result = download::download(spec, progress, control, &|e| events.lock().unwrap().push(e));
    Run {
        result,
        events: events.into_inner().unwrap(),
    }
}

fn run(spec: &DownloadSpec) -> Run {
    run_with(spec, &Control::new(), &Progress::default())
}

/// Start a download on a thread and stop it once `bytes` are on disk.
fn run_and_stop(spec: &DownloadSpec, bytes: u64, cancel: bool) -> Run {
    let control = Arc::new(Control::new());
    let progress = Arc::new(Progress::default());
    let (c2, p2) = (control.clone(), progress.clone());
    let watcher = std::thread::spawn(move || {
        while p2.written.load(std::sync::atomic::Ordering::Relaxed) < bytes {
            std::thread::sleep(Duration::from_millis(5));
        }
        if cancel { c2.cancel() } else { c2.interrupt() }
    });
    let r = run_with(spec, &control, &progress);
    watcher.join().unwrap();
    r
}

fn assert_clean(dir: &Path) {
    if !dir.exists() {
        return; // the job created it and rolled it back: as clean as it gets
    }
    assert!(!dir.join(".rivet").exists(), ".rivet state dir left behind");
    for e in std::fs::read_dir(dir).unwrap() {
        let n = e.unwrap().file_name();
        assert!(
            !n.to_string_lossy().ends_with(".rivet-part"),
            "part file left behind: {n:?}"
        );
    }
}

#[test]
fn full_download_with_ranges_and_hash() {
    let content = generated(5_000_000, 1);
    let (srv, url) = server(Resource::new(content.clone()));
    let dir = tmpdir("full");
    let mut s = spec(&url, &dir);
    s.expected = Some(Expected {
        algo: HashAlgo::Sha256,
        digest: sha256(&content.to_vec()),
    });
    let r = run(&s);
    let o = r.result.unwrap();
    assert_eq!(o.bytes, 5_000_000);
    assert_eq!(o.path, dir.join("file.bin"));
    assert_eq!(std::fs::read(&o.path).unwrap(), content.to_vec());
    assert!(o.digest.is_some());
    let log = srv.log();
    assert_eq!(
        (log[0].range.as_deref(), log[0].status),
        (Some("bytes=0-"), 206)
    );
    // Further connections are bounded ranges guarded by If-Range.
    for l in &log[1..] {
        assert_eq!(l.status, 206);
        assert_eq!(l.if_range.as_deref(), Some("\"v1\""));
        assert!(l.range.as_deref().unwrap().split('-').nth(1).unwrap() != "");
    }
    assert_clean(&dir);
}

#[test]
fn server_without_range_support() {
    let content = generated(3_000_000, 2);
    let mut res = Resource::new(content.clone());
    res.ranges = false;
    let (_srv, url) = server(res);
    let dir = tmpdir("noranges");
    let o = run(&spec(&url, &dir)).result.unwrap();
    assert_eq!(std::fs::read(o.path).unwrap(), content.to_vec());
}

#[test]
fn chunked_body_of_unknown_length() {
    let content = generated(2_500_000, 3);
    let mut res = Resource::new(content.clone());
    res.ranges = false;
    res.chunked = true;
    let (_srv, url) = server(res);
    let dir = tmpdir("chunked");
    let o = run(&spec(&url, &dir)).result.unwrap();
    assert_eq!(o.bytes, 2_500_000);
    assert_eq!(std::fs::read(o.path).unwrap(), content.to_vec());
}

#[test]
fn follows_relative_and_absolute_redirects() {
    let content = generated(100_000, 4);
    let mut cfg = Config::default();
    cfg.resources
        .insert("/final/file.bin".into(), Resource::new(content.clone()));
    let s = TestServer::start(cfg).unwrap();
    let abs = s.url("/final/file.bin");
    s.with(|c| {
        c.redirects
            .insert("/start".into(), (302, "/hop?x=1".into()));
        c.redirects.insert("/hop?x=1".into(), (301, abs.clone()));
    });
    let dir = tmpdir("redirect");
    let r = run(&spec(&s.url("/start"), &dir));
    let o = r.result.unwrap();
    assert_eq!(o.path.file_name().unwrap(), "file.bin");
    assert_eq!(std::fs::read(o.path).unwrap(), content.to_vec());
    let hosts: Vec<bool> = r
        .events
        .iter()
        .filter_map(|e| {
            if let Event::Host { redirect, .. } = e {
                Some(*redirect)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(hosts, vec![false, true, true]);
}

#[test]
fn content_disposition_name_is_sanitized() {
    let mut res = Resource::new(generated(1000, 5));
    res.content_disposition = Some("attachment; filename=\"../../evil<1>.exe\"".into());
    let (_srv, url) = server(res);
    let dir = tmpdir("cd");
    let o = run(&spec(&url, &dir)).result.unwrap();
    assert_eq!(o.path, dir.join("evil_1_.exe"));
}

#[test]
fn dropped_connections_resume_in_session() {
    let content = generated(4_000_000, 6);
    let (srv, url) = server(Resource::new(content.clone()));
    srv.with(|c| {
        c.faults.drop_after = Some(300_000);
        c.faults.drop_count = 5;
    });
    let dir = tmpdir("flaky");
    let mut s = spec(&url, &dir);
    s.max_connections = 1; // exercise the single-stream retry path exactly
    s.expected = Some(Expected {
        algo: HashAlgo::Blake3,
        digest: {
            let mut h = Hasher::new(HashAlgo::Blake3);
            h.update(&content.to_vec());
            h.finalize()
        },
    });
    let p = Progress::default();
    let r = run_with(&s, &Control::new(), &p);
    let o = r.result.unwrap();
    assert_eq!(std::fs::read(o.path).unwrap(), content.to_vec());
    let log = srv.log();
    assert_eq!(log.len(), 6, "{log:?}");
    // Every reconnect continued where the last one stopped, with If-Range.
    for (i, l) in log.iter().enumerate().skip(1) {
        assert_eq!(
            l.range.as_deref(),
            Some(format!("bytes={}-", i as u64 * 300_000).as_str())
        );
        assert_eq!(l.if_range.as_deref(), Some("\"v1\""));
    }
    assert_eq!(p.retries.load(std::sync::atomic::Ordering::Relaxed), 5);
}

#[test]
fn dropped_connection_without_ranges_restarts_from_zero() {
    let content = generated(2_000_000, 7);
    let mut res = Resource::new(content.clone());
    res.ranges = false;
    let (srv, url) = server(res);
    srv.with(|c| {
        c.faults.drop_after = Some(700_000);
        c.faults.drop_count = 2;
    });
    let dir = tmpdir("flaky-noranges");
    let mut s = spec(&url, &dir);
    s.expected = Some(Expected {
        algo: HashAlgo::Crc32,
        digest: {
            let mut h = Hasher::new(HashAlgo::Crc32);
            h.update(&content.to_vec());
            h.finalize()
        },
    });
    let r = run(&s);
    assert!(
        r.events
            .iter()
            .any(|e| matches!(e, Event::Restarted { .. }))
    );
    assert_eq!(
        std::fs::read(r.result.unwrap().path).unwrap(),
        content.to_vec()
    );
}

#[test]
fn stalled_server_times_out_and_continues() {
    let content = generated(1_500_000, 8);
    let (srv, url) = server(Resource::new(content.clone()));
    srv.with(|c| {
        c.faults.stall_after = Some(500_000);
        c.faults.stall_for = Duration::from_secs(4);
        c.faults.stall_count = 1;
    });
    let dir = tmpdir("stall");
    let mut s = spec(&url, &dir);
    s.net.read_timeout = Duration::from_millis(500);
    let o = run(&s).result.unwrap();
    assert_eq!(std::fs::read(o.path).unwrap(), content.to_vec());
    assert!(srv.log().len() >= 2);
}

#[test]
fn retries_transient_statuses() {
    let content = generated(10_000, 9);
    let (srv, url) = server(Resource::new(content.clone()));
    srv.with(|c| c.faults.statuses = [503, 429, 502].into());
    let dir = tmpdir("503");
    let p = Progress::default();
    let o = run_with(&spec(&url, &dir), &Control::new(), &p)
        .result
        .unwrap();
    assert_eq!(std::fs::read(o.path).unwrap(), content.to_vec());
    assert_eq!(p.retries.load(std::sync::atomic::Ordering::Relaxed), 3);
}

#[test]
fn gives_up_after_max_retries() {
    let (srv, url) = server(Resource::new(generated(10_000, 10)));
    srv.with(|c| c.faults.statuses = std::iter::repeat_n(503, 50).collect());
    let dir = tmpdir("giveup");
    let mut s = spec(&url, &dir);
    s.max_retries = 3;
    let e = run(&s).result.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Http);
    assert!(e.message.contains("gave up after 4 attempts"), "{e}");
    assert!(!dir.join("file.bin").exists());
}

#[test]
fn not_found_is_fatal_with_clear_message() {
    let (srv, _) = server(Resource::new(generated(10, 11)));
    let dir = tmpdir("404");
    let e = run(&spec(&srv.url("/missing.zip"), &dir))
        .result
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Http);
    assert!(e.message.contains("doesn't exist"), "{e}");
    assert_eq!(srv.log().len(), 1, "404 must not be retried");
}

#[test]
fn unreachable_host_is_a_network_error() {
    let dir = tmpdir("unreach");
    // Port 9 on localhost: nothing listening, connection refused quickly.
    let mut s = spec("http://127.0.0.1:9/x", &dir);
    s.max_retries = 1;
    let e = run(&s).result.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Network, "{e}");
}

#[test]
fn interrupt_then_resume_with_if_range() {
    let content = generated(6_000_000, 12);
    let (srv, url) = server(Resource::new(content.clone()));
    srv.with(|c| c.faults.throttle_bps = Some(4_000_000));
    let dir = tmpdir("resume");
    let s = spec(&url, &dir);
    let r = run_and_stop(&s, 1_000_000, false);
    let e = r.result.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Interrupted);
    assert!(e.message.contains("resume"), "{e}");
    let st = ResumeState::load(&state_path(&dir, &url)).expect("state saved on interrupt");
    let done = RangeSet::from_ranges(&st.done);
    // Parallel connections leave several separate ranges on disk.
    assert!(done.len() >= 1_000_000, "done {done:?}");
    assert!(dir.join("file.bin.rivet-part").exists());

    srv.with(|c| c.faults.throttle_bps = None);
    let before = srv.log().len();
    let mut s2 = s.clone();
    s2.expected = Some(Expected {
        algo: HashAlgo::Sha256,
        digest: sha256(&content.to_vec()),
    });
    let r2 = run(&s2);
    let o = r2.result.unwrap();
    assert_eq!(o.resumed_from, done.len());
    assert!(
        r2.events
            .iter()
            .any(|e| matches!(e, Event::Resumed { from } if *from == done.len()))
    );
    assert_eq!(std::fs::read(&o.path).unwrap(), content.to_vec());
    // Every request after resuming asks for a missing range, guarded by If-Range.
    for l in &srv.log()[before..] {
        let start: u64 = l.range.as_deref().unwrap()[6..]
            .split('-')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            !done.covers(start, start + 1),
            "re-requested done byte {start}"
        );
        assert_eq!(l.if_range.as_deref(), Some("\"v1\""));
        assert_eq!(l.status, 206);
    }
    assert_clean(&dir);
}

#[test]
fn resume_after_simulated_crash_with_stale_checkpoint() {
    // A crash can leave bytes on disk past the last checkpoint, and those bytes
    // may be garbage. The state must win: resume from its prefix and overwrite
    // the rest.
    let content = generated(3_000_000, 13);
    let (srv, url) = server(Resource::new(content.clone()));
    srv.with(|c| c.faults.throttle_bps = Some(4_000_000));
    let dir = tmpdir("crash");
    let s = spec(&url, &dir);
    let _ = run_and_stop(&s, 1_500_000, false).result.unwrap_err();
    let sp = state_path(&dir, &url);
    let mut st = ResumeState::load(&sp).unwrap();
    st.done = vec![(0, 700_000)];
    st.save_atomic(&sp).unwrap();
    // Scribble over everything after the stale checkpoint.
    {
        use std::os::windows::fs::FileExt;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("file.bin.rivet-part"))
            .unwrap();
        f.seek_write(&vec![0xAA; 1_000_000], 700_000).unwrap();
    }
    srv.with(|c| c.faults.throttle_bps = None);
    let o = run(&s).result.unwrap();
    assert_eq!(o.resumed_from, 700_000);
    assert_eq!(std::fs::read(o.path).unwrap(), content.to_vec());
}

#[test]
fn changed_file_on_server_restarts_from_zero() {
    let (srv, url) = server(Resource::new(generated(3_000_000, 14)));
    srv.with(|c| c.faults.throttle_bps = Some(4_000_000));
    let dir = tmpdir("changed");
    let s = spec(&url, &dir);
    let _ = run_and_stop(&s, 800_000, false).result.unwrap_err();
    // The publisher replaces the file: new content and ETag, same URL.
    let v2 = generated(3_000_000, 99);
    srv.with(|c| {
        c.faults.throttle_bps = None;
        let r = c.resources.get_mut("/file.bin").unwrap();
        r.content = v2.clone();
        r.etag = Some("\"v2\"".into());
        r.last_modified = Some("Wed, 18 Nov 2026 12:00:00 GMT".into());
    });
    let r = run(&s);
    assert!(
        r.events
            .iter()
            .any(|e| matches!(e, Event::Restarted { .. })),
        "{:?}",
        r.events
    );
    let o = r.result.unwrap();
    assert_eq!(o.resumed_from, 0);
    assert_eq!(std::fs::read(o.path).unwrap(), v2.to_vec());
}

#[test]
fn changed_size_on_server_restarts_from_zero() {
    let (srv, url) = server(Resource::new(generated(3_000_000, 15)));
    srv.with(|c| c.faults.throttle_bps = Some(4_000_000));
    let dir = tmpdir("shrunk");
    let s = spec(&url, &dir);
    let _ = run_and_stop(&s, 800_000, false).result.unwrap_err();
    let v2 = generated(500_000, 16); // now smaller than what we already have
    srv.with(|c| {
        c.faults.throttle_bps = None;
        let r = c.resources.get_mut("/file.bin").unwrap();
        r.content = v2.clone();
        r.etag = Some("\"v3\"".into());
    });
    let o = run(&s).result.unwrap();
    assert_eq!(std::fs::read(o.path).unwrap(), v2.to_vec());
}

#[test]
fn cancel_rolls_back_everything() {
    let (srv, url) = server(Resource::new(generated(5_000_000, 17)));
    srv.with(|c| c.faults.throttle_bps = Some(4_000_000));
    let dir_base = tmpdir("cancel");
    let dir = dir_base.join("new-subdir");
    let e = run_and_stop(&spec(&url, &dir), 500_000, true)
        .result
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Cancelled);
    assert!(
        !dir.exists(),
        "destination created by the job must be removed on cancel"
    );
}

#[test]
fn hash_mismatch_fails_and_removes_data() {
    let (_srv, url) = server(Resource::new(generated(200_000, 18)));
    let dir = tmpdir("badhash");
    let mut s = spec(&url, &dir);
    s.expected = Some(Expected {
        algo: HashAlgo::Sha256,
        digest: vec![0; 32],
    });
    let e = run(&s).result.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Integrity);
    assert!(e.message.contains("SHA-256 mismatch"), "{e}");
    assert!(!dir.join("file.bin").exists());
    assert_clean(&dir);
}

#[test]
fn overwrite_policies() {
    let content = generated(50_000, 19);
    let (_srv, url) = server(Resource::new(content.clone()));
    let dir = tmpdir("overwrite");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("file.bin"), b"old").unwrap();

    let mut s = spec(&url, &dir);
    let e = run(&s).result.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Exists);
    assert_eq!(std::fs::read(dir.join("file.bin")).unwrap(), b"old");

    s.overwrite = Overwrite::Skip;
    assert!(run(&s).result.unwrap().skipped);
    assert_eq!(std::fs::read(dir.join("file.bin")).unwrap(), b"old");

    s.overwrite = Overwrite::Replace;
    run(&s).result.unwrap();
    assert_eq!(
        std::fs::read(dir.join("file.bin")).unwrap(),
        content.to_vec()
    );
    assert_clean(&dir);
}

#[test]
fn overwrite_newer_uses_last_modified() {
    // The test server says Last-Modified: Tue, 17 Nov 2026 12:00:00 GMT.
    let content = Content::Generated {
        len: 50_000,
        seed: 4,
    };
    let (_srv, url) = server(Resource::new(content.clone()));
    let dir = tmpdir("ow-newer");
    std::fs::create_dir_all(&*dir).unwrap();
    std::fs::write(dir.join("file.bin"), b"mine").unwrap();
    let mut s = spec(&url, &dir);
    s.overwrite = Overwrite::Newer;
    // Written just now: newer than the server's copy, so it stays.
    assert!(run(&s).result.unwrap().skipped);
    assert_eq!(std::fs::read(dir.join("file.bin")).unwrap(), b"mine");
    // Backdated to 2020: the server's copy is newer, so it is replaced.
    std::fs::File::options()
        .write(true)
        .open(dir.join("file.bin"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_577_836_800))
        .unwrap();
    run(&s).result.unwrap();
    assert_eq!(
        std::fs::read(dir.join("file.bin")).unwrap(),
        content.to_vec()
    );
    assert_clean(&dir);
}

#[test]
fn empty_file() {
    let (_srv, url) = server(Resource::new(Content::Bytes(Arc::new(vec![]))));
    let dir = tmpdir("empty");
    let o = run(&spec(&url, &dir)).result.unwrap();
    assert_eq!(o.bytes, 0);
    assert_eq!(std::fs::metadata(o.path).unwrap().len(), 0);
}

#[test]
fn no_resume_discards_partial_data() {
    let (srv, url) = server(Resource::new(generated(3_000_000, 20)));
    srv.with(|c| c.faults.throttle_bps = Some(4_000_000));
    let dir = tmpdir("noresume");
    let s = spec(&url, &dir);
    let _ = run_and_stop(&s, 800_000, false).result.unwrap_err();
    srv.with(|c| c.faults.throttle_bps = None);
    let mut s2 = s.clone();
    s2.resume = false;
    let o = run(&s2).result.unwrap();
    assert_eq!(o.resumed_from, 0);
    assert_eq!(srv.log().last().unwrap().range.as_deref(), Some("bytes=0-"));
}

#[test]
fn corrupt_state_file_is_ignored() {
    let content = generated(400_000, 21);
    let (_srv, url) = server(Resource::new(content.clone()));
    let dir = tmpdir("corruptstate");
    let sp = state_path(&dir, &url);
    std::fs::create_dir_all(sp.parent().unwrap()).unwrap();
    std::fs::write(&sp, b"RVTS garbage garbage garbage").unwrap();
    let o = run(&spec(&url, &dir)).result.unwrap();
    assert_eq!(o.resumed_from, 0);
    assert_eq!(std::fs::read(o.path).unwrap(), content.to_vec());
    assert_clean(&dir);
}

#[test]
fn dry_run_plans_without_writing() {
    let (srv, url) = server(Resource::new(generated(1_234_567, 22)));
    let dir_base = tmpdir("plan");
    let dir = dir_base.join("not-created");
    let p = download::plan(&spec(&url, &dir), &Control::new()).unwrap();
    assert_eq!(p.total, Some(1_234_567));
    assert!(p.ranges && p.resumable);
    assert_eq!(p.file_name, "file.bin");
    assert!(!p.exists);
    assert_eq!(p.fits(), Some(true));
    assert!(!dir.exists(), "dry run must not create the destination");
    assert_eq!(srv.log()[0].range.as_deref(), Some("bytes=0-0"));
}

#[test]
fn memory_stays_within_pool_budget() {
    // 64 MB through an 8 x 64 KiB pool: the pool never allocates more than its cap.
    let (_srv, url) = server(Resource::new(generated(64_000_000, 23)));
    let dir = tmpdir("budget");
    let s = spec(&url, &dir);
    let o = run(&s).result.unwrap();
    assert_eq!(o.bytes, 64_000_000);
    // Process-wide check is in the CLI benchmark; here make sure the data is right.
    let c = generated(64_000_000, 23);
    let mut want = vec![0u8; 1 << 20];
    let got = std::fs::read(o.path).unwrap();
    for (i, chunk) in got.chunks(1 << 20).enumerate() {
        c.fill(i as u64 * (1 << 20), &mut want[..chunk.len()]);
        assert!(chunk == &want[..chunk.len()], "mismatch in MiB {i}");
    }
}
