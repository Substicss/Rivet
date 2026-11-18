//! Milestone (b): parallel segments, adaptive connection count, mirrors, stalls.

mod common;
use common::*;
use rivet_core::download;
use rivet_core::progress::{Event, Progress};
use rivet_core::{Control, ErrorKind};
use rivet_testserver::{Config, Resource, TestServer};
use std::sync::Arc;
use std::time::Duration;

#[test]
fn parallel_connections_beat_a_per_connection_throttle() {
    // 16 MB at 2 MB/s per connection: one connection would need 8 s.
    let content = generated(16_000_000, 1);
    let (srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    srv.with(|c| c.faults.throttle_bps = Some(2_000_000));
    let dir = tmpdir("parallel");
    let mut s = spec(&url, &dir);
    s.max_connections = 8;
    s.initial_connections = 8;
    s.expected = Some(sha256_of(&content));
    let r = run(&s);
    let o = r.result.unwrap();
    assert!(o.peak_connections >= 6, "peak {}", o.peak_connections);
    assert!(r.elapsed < Duration::from_secs(4), "took {:?}", r.elapsed);
    assert!(srv.peak_active() >= 6);
    assert!(read_matches(&o.path, &content));
}

#[test]
fn ramps_up_while_throughput_improves() {
    let content = generated(20_000_000, 2);
    let (srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    srv.with(|c| c.faults.throttle_bps = Some(1_500_000));
    let dir = tmpdir("ramp");
    let mut s = spec(&url, &dir);
    s.initial_connections = 1;
    s.max_connections = 6;
    let o = run(&s).result.unwrap();
    assert!(
        o.peak_connections >= 3,
        "should have added connections, peak {}",
        o.peak_connections
    );
    assert!(read_matches(&o.path, &content));
}

#[test]
fn respects_a_server_connection_limit() {
    let content = generated(6_000_000, 3);
    let (srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    srv.with(|c| {
        c.faults.throttle_bps = Some(3_000_000);
        c.faults.max_concurrent = Some(2);
    });
    let dir = tmpdir("limit");
    let mut s = spec(&url, &dir);
    s.initial_connections = 6;
    s.max_connections = 8;
    let r = run(&s);
    let o = r.result.as_ref().unwrap();
    assert!(read_matches(&o.path, &content));
    assert!(srv.peak_active() <= 2);
    // No retry storm: once the limit is known, stop opening connections it rejects.
    let rejected = srv.log().iter().filter(|l| l.status == 503).count();
    assert!(rejected <= 6, "{rejected} requests rejected with 503");
    assert!(
        r.infos().iter().any(|m| m.contains("limiting")),
        "{:?}",
        r.infos()
    );
}

#[test]
fn mirrors_share_the_work_and_the_fast_one_does_more() {
    let content = generated(16_000_000, 4);
    let (slow, slow_url) = server_with("/f.bin", Resource::new(content.clone()));
    let (fast, fast_url) = server_with("/mirror/f.bin", Resource::new(content.clone()));
    slow.with(|c| c.faults.throttle_bps = Some(500_000));
    fast.with(|c| c.faults.throttle_bps = Some(4_000_000));
    let dir = tmpdir("mirrors");
    let mut s = spec(&slow_url, &dir);
    s.mirrors = vec![fast_url];
    s.initial_connections = 4;
    s.expected = Some(sha256_of(&content));
    let r = run(&s);
    let o = r.result.unwrap();
    assert!(read_matches(&o.path, &content));
    let (sb, fb) = (slow.bytes_sent(), fast.bytes_sent());
    assert!(fb > 3 * sb, "fast mirror sent {fb}, slow primary {sb}");
    // The mirror host was announced before data flowed.
    assert!(
        r.events
            .iter()
            .filter(|e| matches!(e, Event::Host { .. }))
            .count()
            >= 2
    );
}

#[test]
fn mirror_with_different_size_is_not_used() {
    let content = generated(4_000_000, 5);
    let (_p, url) = server_with("/f.bin", Resource::new(content.clone()));
    let (m, murl) = server_with("/f.bin", Resource::new(generated(4_000_001, 5)));
    let dir = tmpdir("mirror-size");
    let mut s = spec(&url, &dir);
    s.mirrors = vec![murl];
    let r = run(&s);
    assert!(read_matches(&r.result.as_ref().unwrap().path, &content));
    assert!(
        r.infos().iter().any(|i| i.contains("different size")),
        "{:?}",
        r.infos()
    );
    assert!(m.bytes_sent() <= 1, "only the 1-byte probe may hit it");
}

#[test]
fn unreachable_mirror_is_not_used() {
    let content = generated(3_000_000, 6);
    let (_p, url) = server_with("/f.bin", Resource::new(content.clone()));
    let dir = tmpdir("mirror-dead");
    let mut s = spec(&url, &dir);
    s.mirrors = vec!["http://127.0.0.1:9/f.bin".into()];
    let r = run(&s);
    assert!(read_matches(&r.result.unwrap().path, &content));
}

#[test]
fn mirror_that_keeps_failing_is_dropped() {
    let content = generated(8_000_000, 7);
    let (p, url) = server_with("/f.bin", Resource::new(content.clone()));
    let (bad, burl) = server_with("/f.bin", Resource::new(content.clone()));
    p.with(|c| c.faults.throttle_bps = Some(4_000_000));
    bad.with(|c| {
        c.faults.drop_after = Some(100_000);
        c.faults.drop_count = 1000;
    });
    let dir = tmpdir("mirror-flaky");
    let mut s = spec(&url, &dir);
    s.mirrors = vec![burl];
    s.expected = Some(sha256_of(&content));
    let r = run(&s);
    assert!(read_matches(&r.result.as_ref().unwrap().path, &content));
    assert!(
        r.infos().iter().any(|i| i.contains("dropped")),
        "{:?}",
        r.infos()
    );
}

#[test]
fn flaky_connections_in_parallel_still_produce_the_exact_file() {
    let content = generated(10_000_000, 8);
    let (srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    srv.with(|c| {
        c.faults.drop_after = Some(400_000);
        c.faults.drop_count = 12;
    });
    let dir = tmpdir("flaky");
    let mut s = spec(&url, &dir);
    s.expected = Some(sha256_of(&content));
    let p = Progress::default();
    let r = run_with(&s, &Control::new(), &p);
    assert!(read_matches(&r.result.unwrap().path, &content));
    assert!(p.retries.load(std::sync::atomic::Ordering::Relaxed) >= 1);
}

#[test]
fn stalled_connection_hands_its_part_to_another() {
    let content = generated(6_000_000, 9);
    let (srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    srv.with(|c| {
        c.faults.stall_after = Some(300_000);
        c.faults.stall_for = Duration::from_secs(30);
        c.faults.stall_count = 1;
    });
    let dir = tmpdir("stall");
    let mut s = spec(&url, &dir);
    s.net.read_timeout = Duration::from_secs(60);
    s.stall_timeout = Duration::from_secs(1);
    let r = run(&s);
    assert!(read_matches(&r.result.as_ref().unwrap().path, &content));
    assert!(r.elapsed < Duration::from_secs(10), "took {:?}", r.elapsed);
    assert!(
        r.infos().iter().any(|i| i.contains("no data")),
        "{:?}",
        r.infos()
    );
}

#[test]
fn expired_redirect_target_is_resolved_again() {
    // Like a CDN's signed link that expires while the download runs.
    let content = generated(10_000_000, 10);
    let mut cfg = Config::default();
    cfg.resources
        .insert("/signed1".into(), Resource::new(content.clone()));
    cfg.redirects
        .insert("/start".into(), (302, "/signed1".into()));
    cfg.faults.throttle_bps = Some(2_000_000);
    let srv = Arc::new(TestServer::start(cfg).unwrap());
    let dir = tmpdir("expired");
    let mut s = spec(&srv.url("/start"), &dir);
    // Start with one connection so new ones open after the link expires.
    s.initial_connections = 1;
    s.max_connections = 4;
    let srv2 = srv.clone();
    let content2 = content.clone();
    let r = run_and_then(&s, 3_000_000, move |_| {
        srv2.with(|c| {
            c.resources.remove("/signed1");
            c.resources
                .insert("/signed2".into(), Resource::new(content2));
            c.redirects
                .insert("/start".into(), (302, "/signed2".into()));
        });
    });
    let o = r.result.unwrap();
    assert!(read_matches(&o.path, &content));
    assert!(
        srv.log()
            .iter()
            .any(|l| l.path == "/signed2" && l.status == 206)
    );
}

#[test]
fn file_replaced_mid_download_never_mixes_versions() {
    let v1 = generated(8_000_000, 11);
    let v2 = generated(8_000_000, 12);
    let (srv, url) = server_with("/f.bin", Resource::new(v1.clone()));
    srv.with(|c| c.faults.throttle_bps = Some(3_000_000));
    let srv = Arc::new(srv);
    let dir = tmpdir("replaced");
    let mut s = spec(&url, &dir);
    s.initial_connections = 2;
    let (srv2, v2c) = (srv.clone(), v2.clone());
    let r = run_and_then(&s, 2_000_000, move |_| {
        srv2.with(|c| {
            let r = c.resources.get_mut("/f.bin").unwrap();
            r.content = v2c;
            r.etag = Some("\"v2\"".into());
            r.last_modified = Some("Thu, 19 Nov 2026 00:00:00 GMT".into());
            c.faults.throttle_bps = None;
        })
    });
    let o = r.result.unwrap();
    let ok_v1 = read_matches(&o.path, &v1);
    let ok_v2 = read_matches(&o.path, &v2);
    assert!(ok_v1 || ok_v2, "file mixes two versions");
    if ok_v2 {
        assert!(
            r.events
                .iter()
                .any(|e| matches!(e, Event::Restarted { .. }))
        );
    }
}

#[test]
fn no_sockets_leak_after_a_parallel_download() {
    let content = generated(6_000_000, 13);
    let (_srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    let dir = tmpdir("leak");
    let control = Control::new();
    let r = run_with(&spec(&url, &dir), &control, &Progress::default());
    assert!(read_matches(&r.result.unwrap().path, &content));
    assert_eq!(control.live_sockets(), 0);
}

#[test]
fn cancel_during_parallel_download_rolls_back() {
    let (srv, url) = server_with("/f.bin", Resource::new(generated(20_000_000, 14)));
    srv.with(|c| c.faults.throttle_bps = Some(2_000_000));
    let dir_base = tmpdir("cancel");
    let dir = dir_base.join("sub");
    let r = run_and_then(&spec(&url, &dir), 1_000_000, |c| c.cancel());
    assert_eq!(r.result.unwrap_err().kind, ErrorKind::Cancelled);
    assert!(!dir.exists());
}

#[test]
fn dry_run_reports_mirrors() {
    let content = generated(3_000_000, 15);
    let (_p, url) = server_with("/f.bin", Resource::new(content.clone()));
    let (_m, murl) = server_with("/f.bin", Resource::new(content));
    let (_b, burl) = server_with("/f.bin", Resource::new(generated(5, 1)));
    let dir = tmpdir("plan");
    let mut s = spec(&url, &dir);
    s.mirrors = vec![murl, burl];
    let p = download::plan(&s, &Control::new()).unwrap();
    assert_eq!(p.mirrors.len(), 2);
    assert!(p.mirrors[0].usable);
    assert!(!p.mirrors[1].usable && p.mirrors[1].note.contains("different size"));
    assert_eq!(p.max_connections, 8);
    assert!(!dir.exists());
}
