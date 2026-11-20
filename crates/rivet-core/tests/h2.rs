//! HTTP/2: the client against the test server's HTTP/2 mode (cleartext,
//! prior knowledge, so no TLS is needed to exercise framing, HPACK, flow
//! control and stream reuse).

mod common;
use common::*;
use rivet_core::ErrorKind;
use rivet_testserver::{Config, Content, Resource, TestServer};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn h2_server(path: &str, res: Resource) -> (TestServer, String) {
    let mut cfg = Config {
        h2: true,
        ..Default::default()
    };
    cfg.resources.insert(path.into(), res);
    let s = TestServer::start(cfg).unwrap();
    let u = s.url(path);
    (s, u)
}

fn h2_spec(url: &str, dir: &std::path::Path) -> rivet_core::download::DownloadSpec {
    let mut s = spec(url, dir);
    s.net.h2c = true;
    s
}

/// Fail instead of hanging if flow control ever stalls.
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs))
        .expect("the HTTP/2 download stalled (flow control?)")
}

#[test]
fn parallel_segments_over_http2() {
    let content = generated(6_000_000, 31);
    let (srv, url) = h2_server("/f.bin", Resource::new(content.clone()));
    // Slow enough per connection that more connections get opened.
    srv.with(|c| c.faults.throttle_bps = Some(3_000_000));
    let dir = tmpdir("h2-segments");
    let s = h2_spec(&url, &dir);
    let o = run(&s).result.unwrap();
    assert!(read_matches(&o.path, &content));
    assert!(o.peak_connections >= 2, "peak {}", o.peak_connections);
    assert!(srv.log().iter().all(|l| l.status == 206 || l.status == 200));
}

#[test]
fn one_long_stream_needs_window_updates() {
    // 20 MB on one stream: more than both windows Rivet grants (8 MiB per
    // stream, 16 MiB per connection), so it only finishes if the client
    // keeps sending WINDOW_UPDATE.
    let content = generated(20_000_000, 32);
    let (_srv, url) = h2_server("/big.bin", Resource::new(content.clone()));
    let dir = tmpdir("h2-window");
    let mut s = h2_spec(&url, &dir);
    s.max_connections = 1;
    s.initial_connections = 1;
    let path = within(60, move || run(&s).result.map(|o| o.path));
    assert!(read_matches(&path.unwrap(), &content));
}

#[test]
fn drops_resume_and_streams_are_reused() {
    let content = generated(3_000_000, 33);
    let (srv, url) = h2_server("/d.bin", Resource::new(content.clone()));
    srv.with(|c| {
        c.faults.drop_after = Some(400_000);
        c.faults.drop_count = 2;
    });
    let dir = tmpdir("h2-drops");
    let mut s = h2_spec(&url, &dir);
    s.retry_base_delay = Duration::from_millis(10);
    let o = run(&s).result.unwrap();
    assert!(read_matches(&o.path, &content));

    // A same-origin redirect is followed on the same connection (a second
    // stream), and errors come through.
    let mut cfg = Config {
        h2: true,
        ..Default::default()
    };
    cfg.resources.insert("/real.bin".into(), Resource::new(content.clone()));
    cfg.redirects.insert("/go".into(), (302, "/real.bin".into()));
    let srv2 = TestServer::start(cfg).unwrap();
    let dir2 = tmpdir("h2-redirect");
    let o = run(&h2_spec(&srv2.url("/go"), &dir2)).result.unwrap();
    assert!(read_matches(&o.path, &content));
    let e = run(&h2_spec(&srv2.url("/missing"), &dir2)).result.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Http, "{e}");
}

#[test]
fn a_zip_streams_and_extracts_over_http2() {
    // Index read with range requests first, then the body: several
    // requests, some on the same connection.
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut files = Vec::new();
    for i in 0..20 {
        let d: Vec<u8> = (0..30_000u32).map(|x| (x * 7 + i) as u8).collect();
        w.start_file(format!("dir/f{i}.bin"), zip::write::SimpleFileOptions::default()).unwrap();
        w.write_all(&d).unwrap();
        files.push((format!("dir/f{i}.bin"), d));
    }
    let zip = w.finish().unwrap().into_inner();
    let (_srv, url) = h2_server("/a.zip", Resource::new(Content::Bytes(Arc::new(zip))));
    let dir = tmpdir("h2-zip");
    let mut s = h2_spec(&url, &dir);
    s.extract = true;
    let t0 = Instant::now();
    let o = run(&s).result.unwrap();
    assert_eq!(o.extracted.unwrap().stats.files, 20);
    for (n, d) in &files {
        assert_eq!(&std::fs::read(dir.join(n)).unwrap(), d, "{n}");
    }
    assert!(t0.elapsed() < Duration::from_secs(30));
}
