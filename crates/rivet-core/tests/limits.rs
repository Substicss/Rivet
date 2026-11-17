//! Milestone (e): resource limits hold within about 10% and change live.

mod common;
use common::*;
use rivet_core::Control;
use rivet_core::limits::{LimitSettings, Limits, MIB};
use rivet_core::progress::Progress;
use rivet_testserver::{Content, Resource};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

fn limits(f: impl FnOnce(&mut LimitSettings)) -> Arc<Limits> {
    let mut s = LimitSettings::default();
    f(&mut s);
    // Only throughput/RAM settings here: OS-level controls (CPU cap, priority)
    // would affect the whole test process, so they are tested via the CLI.
    Arc::new(Limits::new(&s))
}

fn assert_near(what: &str, measured: f64, target: f64, tol: f64) {
    let ratio = measured / target;
    assert!(
        (1.0 - tol..=1.0 + tol).contains(&ratio),
        "{what}: measured {:.2} MiB/s vs cap {:.2} MiB/s ({:+.1}%)",
        measured / MIB as f64,
        target / MIB as f64,
        (ratio - 1.0) * 100.0
    );
}

#[test]
fn download_cap_holds_across_parallel_connections() {
    let content = generated(12 * MIB, 1);
    let (_srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    let dest = tmpdir("lim-down");
    let mut s = spec(&url, &dest);
    s.initial_connections = 4;
    s.max_connections = 4;
    s.limits = limits(|l| l.download_bps = 4 * MIB);
    let r = run(&s);
    let o = r.result.unwrap();
    assert!(read_matches(&o.path, &content));
    assert!(o.peak_connections >= 2);
    assert_near(
        "download cap",
        (12 * MIB) as f64 / r.elapsed.as_secs_f64(),
        (4 * MIB) as f64,
        0.10,
    );
}

#[test]
fn per_connection_cap() {
    let content = generated(8 * MIB, 2);
    let (_srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    let dest = tmpdir("lim-conn");
    let mut s = spec(&url, &dest);
    s.initial_connections = 1;
    s.max_connections = 1;
    s.limits = limits(|l| l.per_connection_bps = 2 * MIB);
    let r = run(&s);
    assert!(read_matches(&r.result.unwrap().path, &content));
    assert_near(
        "per-connection cap",
        (8 * MIB) as f64 / r.elapsed.as_secs_f64(),
        (2 * MIB) as f64,
        0.10,
    );
}

#[test]
fn changing_a_cap_mid_job_takes_effect_within_a_second() {
    let content = generated(28 * MIB, 3);
    let (_srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    let dest = tmpdir("lim-live");
    let mut s = spec(&url, &dest);
    s.initial_connections = 4;
    s.max_connections = 4;
    s.limits = limits(|l| l.download_bps = 2 * MIB);
    let lim = s.limits.clone();
    let progress = Arc::new(Progress::default());
    let p2 = progress.clone();
    let job = std::thread::spawn(move || run_with(&s, &Control::new(), &p2));
    let t0 = Instant::now();
    let at = |secs: f64| {
        while t0.elapsed() < Duration::from_secs_f64(secs) {
            std::thread::sleep(Duration::from_millis(5));
        }
        progress.received.load(Relaxed) as f64
    };
    let a = at(1.0);
    let b = at(2.5);
    lim.download.set_rate(8 * MIB); // raise the cap live
    let c = at(3.5); // one second to take effect
    let d = at(5.0);
    let r = job.join().unwrap();
    assert!(read_matches(&r.result.unwrap().path, &content));
    assert_near("before the change", (b - a) / 1.5, (2 * MIB) as f64, 0.12);
    assert_near("after the change", (d - c) / 1.5, (8 * MIB) as f64, 0.12);
}

#[test]
fn disk_cap_on_a_download() {
    let content = generated(10 * MIB, 4);
    let (_srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    let dest = tmpdir("lim-disk-dl");
    let mut s = spec(&url, &dest);
    s.limits = limits(|l| l.disk_bps = 4 * MIB);
    let r = run(&s);
    assert!(read_matches(&r.result.unwrap().path, &content));
    assert_near(
        "disk cap (download)",
        (10 * MIB) as f64 / r.elapsed.as_secs_f64(),
        (4 * MIB) as f64,
        0.10,
    );
}

#[test]
fn disk_cap_on_extraction() {
    let mut b = tar::Builder::new(Vec::new());
    let files: Vec<(String, Vec<u8>)> = (0..16)
        .map(|i| {
            (
                format!("d/f{i}.bin"),
                generated(512 * 1024, 10 + i).to_vec(),
            )
        })
        .collect();
    for (n, d) in &files {
        let mut h = tar::Header::new_gnu();
        h.set_size(d.len() as u64);
        h.set_mode(0o644);
        b.append_data(&mut h, n, &d[..]).unwrap();
    }
    let src = tmpdir("lim-disk-src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.tar"), b.into_inner().unwrap()).unwrap();
    let dest = tmpdir("lim-disk-x");
    let o = rivet_core::extract::ExtractOptions {
        limits: limits(|l| l.disk_bps = 2 * MIB),
        ..Default::default()
    };
    let t = Instant::now();
    rivet_core::extract::extract_file(
        &src.join("a.tar"),
        &dest,
        &o,
        &Progress::default(),
        &Control::new(),
    )
    .unwrap();
    assert_near(
        "disk cap (extraction)",
        (8 * MIB) as f64 / t.elapsed().as_secs_f64(),
        (2 * MIB) as f64,
        0.10,
    );
    for (n, d) in &files {
        assert!(std::fs::read(dest.join(n)).unwrap() == *d);
    }
}

fn tar_gz(files: usize, size: usize) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for i in 0..files {
        let d = generated(size as u64, 50 + i as u64).to_vec();
        let mut h = tar::Header::new_gnu();
        h.set_size(d.len() as u64);
        h.set_mode(0o644);
        b.append_data(&mut h, format!("p/f{i}.bin"), &d[..])
            .unwrap();
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&b.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

#[test]
fn ram_cap_bounds_buffers_while_streaming_with_many_connections() {
    let archive = tar_gz(40, 400_000);
    let (srv, url) = server_with(
        "/r.tar.gz",
        Resource::new(Content::Bytes(Arc::new(archive))),
    );
    srv.with(|c| c.faults.throttle_bps = Some(3 * MIB));
    let dest = tmpdir("lim-ram-stream");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.initial_connections = 8;
    s.max_connections = 8;
    s.limits = limits(|l| l.ram_bytes = 2 * MIB);
    let o = run(&s).result.unwrap();
    assert_eq!(o.extracted.as_ref().unwrap().stats.files, 40);
    // At most the cap, plus the few "urgent" buffers allowed over it.
    assert!(
        o.peak_buffer_bytes <= 2 * MIB + 4 * 64 * 1024,
        "buffers peaked at {} KiB",
        o.peak_buffer_bytes / 1024
    );
}

#[test]
fn ram_cap_on_a_plain_download() {
    let content = generated(12 * MIB, 5);
    let (_srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    let dest = tmpdir("lim-ram-file");
    let mut s = spec(&url, &dest);
    s.buffer_size = 1 << 20;
    s.buffers = 16;
    s.limits = limits(|l| l.ram_bytes = 2 * MIB);
    let o = run(&s).result.unwrap();
    assert!(read_matches(&o.path, &content));
    assert!(
        o.peak_buffer_bytes <= 2 * MIB,
        "buffers peaked at {} KiB",
        o.peak_buffer_bytes / 1024
    );
}

#[test]
fn lowering_ram_mid_stream_never_deadlocks() {
    let archive = tar_gz(60, 300_000);
    let (srv, url) = server_with(
        "/l.tar.gz",
        Resource::new(Content::Bytes(Arc::new(archive))),
    );
    srv.with(|c| c.faults.throttle_bps = Some(4 * MIB));
    let dest = tmpdir("lim-ram-live");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.initial_connections = 6;
    s.max_connections = 6;
    let lim = s.limits.clone();
    let r = run_and_then(&s, 0, move |_| {
        std::thread::sleep(Duration::from_millis(800));
        lim.ram_bytes.store(MIB, Relaxed); // squeeze hard, mid-flight
    });
    let o = r.result.unwrap();
    assert_eq!(o.extracted.unwrap().stats.files, 60);
}

#[test]
fn connection_cap_is_respected_live() {
    let content = generated(16 * MIB, 6);
    let (srv, url) = server_with("/f.bin", Resource::new(content.clone()));
    srv.with(|c| c.faults.throttle_bps = Some(2 * MIB)); // would normally ramp up
    let dest = tmpdir("lim-conns");
    let mut s = spec(&url, &dest);
    s.initial_connections = 6;
    s.max_connections = 8;
    s.limits = limits(|l| l.max_connections = 2);
    let o = run(&s).result.unwrap();
    assert!(read_matches(&o.path, &content));
    assert!(o.peak_connections <= 2, "peak {}", o.peak_connections);
    assert!(srv.peak_active() <= 2);
}
