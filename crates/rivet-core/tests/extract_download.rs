//! Milestone (c): extracting while downloading, over parallel connections.

mod common;
use common::*;
use rivet_core::hash::{Expected, HashAlgo, Hasher};
use rivet_core::progress::{Event, Progress};
use rivet_core::{Control, ErrorKind};
use rivet_testserver::{Content, Resource};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

fn data(len: usize, seed: u8) -> Vec<u8> {
    let mut x = 0x1234_5678u32 ^ (seed as u32) << 8;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect()
}

fn files(n: usize, size: usize) -> Vec<(String, Vec<u8>)> {
    (0..n)
        .map(|i| {
            (
                format!("pkg/dir{}/file{i}.bin", i % 4),
                data(size + i * 13, i as u8),
            )
        })
        .collect()
}

fn tar_of(f: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (name, d) in f {
        let mut h = tar::Header::new_gnu();
        h.set_size(d.len() as u64);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, name, &d[..]).unwrap();
    }
    b.into_inner().unwrap()
}

fn gz(d: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(d).unwrap();
    e.finish().unwrap()
}

fn xz(d: &[u8]) -> Vec<u8> {
    let mut e = liblzma::write::XzEncoder::new(Vec::new(), 0);
    e.write_all(d).unwrap();
    e.finish().unwrap()
}

fn zip_of(f: &[(String, Vec<u8>)], method: zip::CompressionMethod, stream: bool) -> Vec<u8> {
    let o = zip::write::SimpleFileOptions::default().compression_method(method);
    if stream {
        let mut w = zip::ZipWriter::new_stream(Vec::new());
        for (n, d) in f {
            w.start_file(n.as_str(), o).unwrap();
            w.write_all(d).unwrap();
        }
        w.finish().unwrap().into_inner()
    } else {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (n, d) in f {
            w.start_file(n.as_str(), o).unwrap();
            w.write_all(d).unwrap();
        }
        w.finish().unwrap().into_inner()
    }
}

fn sevenz_of(f: &[(String, Vec<u8>)], tag: &str) -> Vec<u8> {
    let src = tmpdir(&format!("7zsrc-{tag}"));
    for (n, d) in f {
        let p = src.join(n);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, d).unwrap();
    }
    let out = src.with_extension("7z");
    sevenz_rust2::compress_to_path(&src, &out).unwrap();
    let bytes = std::fs::read(&out).unwrap();
    let _ = std::fs::remove_file(&out);
    bytes
}

fn serve(path: &str, bytes: Vec<u8>) -> (rivet_testserver::TestServer, String) {
    server_with(path, Resource::new(Content::Bytes(Arc::new(bytes))))
}

/// Files may sit under an extra top-level folder (7z keeps the source dir name).
fn find_root(dest: &Path) -> PathBuf {
    if dest.join("pkg").exists() {
        return dest.to_path_buf();
    }
    for e in std::fs::read_dir(dest).unwrap() {
        let p = e.unwrap().path();
        if p.join("pkg").exists() {
            return p;
        }
    }
    panic!("extracted tree not found under {}", dest.display());
}

fn check(dest: &Path, f: &[(String, Vec<u8>)]) {
    let root = find_root(dest);
    for (n, d) in f {
        let got = std::fs::read(root.join(n)).unwrap_or_else(|e| panic!("{n}: {e}"));
        assert!(got == *d, "content mismatch: {n}");
    }
}

fn no_leftovers(dest: &Path) {
    assert!(!dest.join(".rivet").exists(), ".rivet left behind");
    for e in std::fs::read_dir(dest).unwrap() {
        let n = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !n.ends_with(".rivet-part") && !n.ends_with(".rivet-new"),
            "leftover {n}"
        );
    }
}

fn sha(d: &[u8]) -> Expected {
    let mut h = Hasher::new(HashAlgo::Sha256);
    h.update(d);
    Expected {
        algo: HashAlgo::Sha256,
        digest: h.finalize(),
    }
}

#[test]
fn streams_tar_gz_through_a_small_window_with_parallel_connections() {
    let f = files(24, 150_000);
    let archive = gz(&tar_of(&f));
    let (srv, url) = serve("/pkg.tar.gz", archive.clone());
    srv.with(|c| c.faults.throttle_bps = Some(1_500_000));
    let dest = tmpdir("stream-targz");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.stream_window = 1 << 20; // tiny window: lots of pausing at the edge
    s.initial_connections = 4;
    s.expected = Some(sha(&archive));
    let r = run(&s);
    let o = r.result.unwrap();
    let rep = o.extracted.as_ref().unwrap();
    assert_eq!(rep.format, "tar.gz");
    assert_eq!(rep.stats.files, 24);
    assert!(o.peak_connections >= 2, "peak {}", o.peak_connections);
    check(&dest, &f);
    no_leftovers(&dest);
    assert!(
        !dest.join("pkg.tar.gz").exists(),
        "no archive kept by default"
    );
}

#[test]
fn zip_with_trailing_size_records_streams_via_prefetched_index() {
    let f = files(10, 100_000);
    let archive = zip_of(&f, zip::CompressionMethod::Stored, true);
    let (_srv, url) = serve("/a.zip", archive);
    let dest = tmpdir("zip-prefetch");
    let mut s = spec(&url, &dest);
    s.extract = true;
    let r = run(&s);
    assert!(
        r.infos().iter().any(|i| i.contains("zip index")),
        "{:?}",
        r.infos()
    );
    r.result.unwrap();
    check(&dest, &f);
    no_leftovers(&dest);
}

#[test]
fn zip_from_a_server_without_ranges_streams_deflate_entries() {
    let f = files(8, 80_000);
    let archive = zip_of(&f, zip::CompressionMethod::Deflated, true);
    let mut res = Resource::new(Content::Bytes(Arc::new(archive)));
    res.ranges = false;
    let (_srv, url) = server_with("/b.zip", res);
    let dest = tmpdir("zip-noranges");
    let mut s = spec(&url, &dest);
    s.extract = true;
    let o = run(&s).result.unwrap();
    assert_eq!(o.peak_connections, 1);
    check(&dest, &f);
}

#[test]
fn keep_archive_extracts_from_the_growing_file() {
    let f = files(12, 120_000);
    let archive = xz(&tar_of(&f));
    let (srv, url) = serve("/k.tar.xz", archive.clone());
    srv.with(|c| c.faults.throttle_bps = Some(2_000_000));
    let dest = tmpdir("keep");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.keep_archive = true;
    s.expected = Some(sha(&archive));
    let o = run(&s).result.unwrap();
    assert_eq!(o.extracted.as_ref().unwrap().format, "tar.xz");
    check(&dest, &f);
    assert_eq!(std::fs::read(dest.join("k.tar.xz")).unwrap(), archive);
    no_leftovers(&dest);
}

#[test]
fn sevenz_is_read_through_ranges_and_never_stored() {
    let f = files(6, 50_000);
    let archive = sevenz_of(&f, "dl");
    let (srv, url) = serve("/s.7z", archive.clone());
    let dest = tmpdir("7z");
    let mut s = spec(&url, &dest);
    s.extract = true;
    let r = run(&s);
    let infos = r.infos();
    let o = r.result.unwrap();
    assert_eq!(o.extracted.as_ref().unwrap().format, "7z");
    check(&dest, &f);
    assert!(!dest.join("s.7z").exists(), "the archive must not be stored");
    no_leftovers(&dest);
    assert!(infos.iter().any(|i| i.contains("nothing is stored")), "{infos:?}");
    // The index at the end was read with a range, not by downloading it all.
    let log = srv.log();
    assert!(
        log.iter().any(|l| l.range.as_deref().is_some_and(|x| {
            let start: u64 = x[6..].split('-').next().unwrap().parse().unwrap();
            start > archive.len() as u64 / 2
        })),
        "{log:?}"
    );
    // Not much more than the archive itself went over the wire.
    eprintln!("7z over ranges: {} bytes sent for a {}-byte archive", srv.bytes_sent(), archive.len());
    assert!(srv.bytes_sent() < archive.len() as u64 * 5 / 4, "{} sent", srv.bytes_sent());
}

#[test]
fn sevenz_without_ranges_is_downloaded_first() {
    let f = files(4, 30_000);
    let archive = sevenz_of(&f, "noranges");
    let mut res = Resource::new(Content::Bytes(Arc::new(archive.clone())));
    res.ranges = false;
    let (_srv, url) = server_with("/n.7z", res);
    let dest = tmpdir("7z-noranges");
    let mut s = spec(&url, &dest);
    s.extract = true;
    let r = run(&s);
    let infos = r.infos();
    r.result.unwrap();
    check(&dest, &f);
    assert!(infos.iter().any(|i| i.contains("can't send parts")), "{infos:?}");
}

#[test]
fn sevenz_over_ranges_survives_drops_and_honours_picks() {
    let f = files(8, 120_000);
    let archive = sevenz_of(&f, "drops");
    let (srv, url) = serve("/d.7z", archive.clone());
    // Connections drop after 200 KB, three times.
    srv.with(|c| {
        c.faults.drop_after = Some(200_000);
        c.faults.drop_count = 3;
    });
    let dest = tmpdir("7z-drops");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.retry_base_delay = Duration::from_millis(10);
    let o = run(&s).result.unwrap();
    assert_eq!(o.extracted.unwrap().stats.files, f.len() as u64);
    check(&dest, &f);

    // Only some files, and the preview lists the archive before downloading.
    let picked = tmpdir("7z-picks");
    let mut s = spec(&url, &picked);
    s.extract = true;
    let plan = rivet_core::download::plan(&s, &Control::new()).unwrap();
    let entries = plan.entries.expect("a remote 7z is listed up front");
    assert_eq!(entries.iter().filter(|e| !e.dir).count(), f.len());
    s.select.include = rivet_core::route::glob::parse_list("**/dir1/**").unwrap();
    let o = run(&s).result.unwrap();
    let st = o.extracted.unwrap().stats;
    assert_eq!(st.files, f.iter().filter(|(n, _)| n.contains("dir1")).count() as u64);
}

#[test]
fn sevenz_with_a_whole_archive_hash_is_downloaded_first() {
    let f = files(3, 20_000);
    let archive = sevenz_of(&f, "hash");
    let mut h = Hasher::new(HashAlgo::Sha256);
    h.update(&archive);
    let (_srv, url) = serve("/h.7z", archive.clone());
    let dest = tmpdir("7z-hash");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.expected = Some(Expected {
        algo: HashAlgo::Sha256,
        digest: h.finalize(),
    });
    let r = run(&s);
    let infos = r.infos();
    r.result.unwrap();
    check(&dest, &f);
    assert!(!infos.iter().any(|i| i.contains("nothing is stored")));
}

#[test]
fn local_7z_file() {
    let f = files(5, 40_000);
    let archive = sevenz_of(&f, "local");
    let src = tmpdir("7zlocal-src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("x.7z"), &archive).unwrap();
    let dest = tmpdir("7zlocal");
    let r = rivet_core::extract::extract_file(
        &src.join("x.7z"),
        &dest,
        &Default::default(),
        &Progress::default(),
        &Control::new(),
    )
    .unwrap();
    assert_eq!(r.format, "7z");
    check(&dest, &f);
}

#[test]
fn wrong_archive_hash_rolls_back_the_extraction() {
    let f = files(6, 60_000);
    let archive = gz(&tar_of(&f));
    let (_srv, url) = serve("/h.tar.gz", archive);
    let dest = tmpdir("badhash-x");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.expected = Some(Expected {
        algo: HashAlgo::Sha256,
        digest: vec![7; 32],
    });
    let e = run(&s).result.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Integrity, "{e}");
    assert!(
        !dest.exists() || walk_files(&dest).is_empty(),
        "files left: {:?}",
        walk_files(&dest)
    );
}

#[test]
fn damaged_archive_stops_the_download_early() {
    let f = files(40, 250_000);
    let mut archive = gz(&tar_of(&f));
    let mid = archive.len() / 4;
    for b in &mut archive[mid..mid + 64] {
        *b ^= 0xA5;
    }
    let total = archive.len() as u64;
    let (srv, url) = serve("/d.tar.gz", archive);
    srv.with(|c| c.faults.throttle_bps = Some(2_000_000));
    let dest = tmpdir("damaged-x");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.stream_window = 2 << 20;
    let e = run(&s).result.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Integrity, "{e}");
    assert!(
        srv.bytes_sent() < total * 3 / 4,
        "kept downloading after the archive was found damaged: {} of {total}",
        srv.bytes_sent()
    );
    assert!(!dest.exists() || walk_files(&dest).is_empty());
}

fn walk_files(d: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd {
            let p = e.unwrap().path();
            if p.is_dir() {
                v.extend(walk_files(&p));
            } else {
                v.push(p);
            }
        }
    }
    v
}

/// Run until `n` files are extracted, then interrupt or cancel.
fn run_until_files(s: &rivet_core::download::DownloadSpec, n: u64, cancel: bool) -> Run {
    let control = Arc::new(Control::new());
    let progress = Arc::new(Progress::default());
    let (c2, p2) = (control.clone(), progress.clone());
    let w = std::thread::spawn(move || {
        while p2.extracted_files.load(Relaxed) < n {
            std::thread::sleep(Duration::from_millis(5));
        }
        if cancel { c2.cancel() } else { c2.interrupt() }
    });
    let r = run_with(s, &control, &progress);
    w.join().unwrap();
    r
}

#[test]
fn interrupted_streaming_extraction_resumes_skipping_finished_files() {
    let f = files(30, 200_000);
    let archive = tar_of(&f);
    let (srv, url) = serve("/r.tar", archive);
    srv.with(|c| c.faults.throttle_bps = Some(1_000_000));
    let dest = tmpdir("resume-x");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.max_connections = 2;
    let e = run_until_files(&s, 8, false).result.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Interrupted, "{e}");
    assert!(e.message.contains("resume"), "{e}");
    srv.with(|c| c.faults.throttle_bps = None);
    let r = run(&s);
    assert!(
        r.events
            .iter()
            .any(|e| matches!(e, Event::Info(i) if i.contains("skipped")))
    );
    let o = r.result.unwrap();
    let st = &o.extracted.as_ref().unwrap().stats;
    assert!(st.skipped_resumed >= 8, "{st:?}");
    assert_eq!(st.files + st.skipped_resumed, 30);
    check(&dest, &f);
    no_leftovers(&dest);
}

#[test]
fn resume_against_a_changed_archive_rewrites_instead_of_skipping() {
    let f1 = files(20, 150_000);
    let (srv, url) = serve("/v.tar", tar_of(&f1));
    srv.with(|c| c.faults.throttle_bps = Some(1_000_000));
    let dest = tmpdir("resume-changed");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.max_connections = 2;
    let _ = run_until_files(&s, 5, false).result.unwrap_err();
    // Same names and sizes, different bytes and ETag.
    let f2: Vec<_> = f1
        .iter()
        .map(|(n, d)| (n.clone(), d.iter().map(|b| b ^ 0xFF).collect::<Vec<u8>>()))
        .collect();
    srv.with(|c| {
        c.faults.throttle_bps = None;
        let r = c.resources.get_mut("/v.tar").unwrap();
        r.content = Content::Bytes(Arc::new(tar_of(&f2)));
        r.etag = Some("\"v2\"".into());
    });
    let o = run(&s).result.unwrap();
    assert_eq!(o.extracted.as_ref().unwrap().stats.skipped_resumed, 0);
    check(&dest, &f2);
}

#[test]
fn cancelled_streaming_extraction_removes_everything() {
    let f = files(30, 200_000);
    let (srv, url) = serve("/c.tar", tar_of(&f));
    srv.with(|c| c.faults.throttle_bps = Some(1_000_000));
    let dest_base = tmpdir("cancel-x");
    let dest = dest_base.join("sub");
    let mut s = spec(&url, &dest);
    s.extract = true;
    let e = run_until_files(&s, 5, true).result.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Cancelled);
    assert!(!dest.exists(), "{:?}", walk_files(&dest));
}

#[test]
fn verify_a_remote_zip_without_downloading_it_and_repair_only_what_broke() {
    let f = files(12, 200_000);
    let archive = zip_of(&f, zip::CompressionMethod::Stored, false);
    let total = archive.len() as u64;
    let (srv, url) = serve("/v.zip", archive);
    let dest = tmpdir("verify-remote");
    let mut s = spec(&url, &dest);
    s.extract = true;
    run(&s).result.unwrap();
    let before = srv.bytes_sent();

    // Break two files.
    let p = dest.join(&f[3].0);
    let mut b = std::fs::read(&p).unwrap();
    b[10] ^= 1;
    std::fs::write(&p, b).unwrap();
    std::fs::remove_file(dest.join(&f[7].0)).unwrap();

    s.check = rivet_core::extract::Check::Verify;
    let o = run(&s).result.unwrap();
    let st = &o.extracted.as_ref().unwrap().stats;
    assert_eq!(st.changed, [f[3].0.clone()]);
    assert_eq!(st.missing, [f[7].0.clone()]);
    let verify_cost = srv.bytes_sent() - before;
    assert!(
        verify_cost < total / 10,
        "verify fetched {verify_cost} of {total} bytes"
    );

    s.check = rivet_core::extract::Check::Repair;
    let mid = srv.bytes_sent();
    let o = run(&s).result.unwrap();
    assert_eq!(o.extracted.as_ref().unwrap().stats.repaired, 2);
    let repair_cost = srv.bytes_sent() - mid;
    assert!(
        repair_cost < total / 2,
        "repair fetched {repair_cost} of {total} bytes for 2 of 12 files"
    );
    check(&dest, &f);
    no_leftovers(&dest);
}

#[test]
fn picking_one_file_from_the_middle_of_a_remote_zip() {
    // Regression: the extractor used to read the archive's first bytes to
    // sniff the format, which are never downloaded when the first entry
    // isn't picked.
    let f = files(12, 200_000);
    let archive = zip_of(&f, zip::CompressionMethod::Stored, false);
    let total = archive.len() as u64;
    let (srv, url) = serve("/w2.zip", archive);
    let dest = tmpdir("pick-middle");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.select.include = rivet_core::route::glob::parse_list(&f[7].0).unwrap();
    run(&s).result.unwrap();
    assert_eq!(std::fs::read(dest.join(&f[7].0)).unwrap(), f[7].1);
    assert!(!dest.join(&f[0].0).exists());
    assert!(
        srv.bytes_sent() < total / 2,
        "fetched {} of {total}",
        srv.bytes_sent()
    );
}
