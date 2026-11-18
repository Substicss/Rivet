//! Milestone (d): routing rules, component picker, links, per-drive checks.

mod common;
use common::*;
use rivet_core::extract::{self, ExtractOptions};
use rivet_core::progress::{Event, Progress};
use rivet_core::route::{Rule, Selection, glob::parse_list, layout};
use rivet_core::{Control, ErrorKind};
use rivet_testserver::{Content, Resource};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn data(len: usize, seed: u8) -> Vec<u8> {
    let mut x = 0xC0FF_EE00u32 ^ seed as u32;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect()
}

fn game_files() -> Vec<(String, Vec<u8>)> {
    let mut v = vec![
        ("bin/game.exe".to_string(), data(200_000, 1)),
        ("bin/core.dll".to_string(), data(150_000, 2)),
        ("bin/debug.pdb".to_string(), data(90_000, 3)),
        ("readme.txt".to_string(), b"read me".to_vec()),
    ];
    for i in 0..12 {
        v.push((
            format!("assets/tex/t{i}.dds"),
            data(120_000 + i * 7, 10 + i as u8),
        ));
    }
    for i in 0..6 {
        v.push((
            format!("data/level{i}.pak"),
            data(300_000 + i * 11, 40 + i as u8),
        ));
    }
    v
}

fn zip_of(f: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let o =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (n, d) in f {
        w.start_file(n.as_str(), o).unwrap();
        w.write_all(d).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// A local archive, with the temp folder that holds it (deleted when the
/// test ends).
struct Local {
    _dir: rivet_testserver::TempDir,
    path: PathBuf,
}

impl std::ops::Deref for Local {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.path
    }
}

fn write_local(bytes: &[u8], name: &str) -> Local {
    // Unique per call: tests run in parallel and share archive names.
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = tmpdir(&format!("src{n}-{name}"));
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join(name);
    std::fs::write(&p, bytes).unwrap();
    Local { _dir: d, path: p }
}

fn rules(dest: &Path, r: &[&str]) -> Vec<Rule> {
    r.iter().map(|s| Rule::parse(s, dest).unwrap()).collect()
}

fn extract_local(
    archive: &Path,
    dest: &Path,
    o: &ExtractOptions,
) -> rivet_core::Result<extract::ExtractReport> {
    extract::extract_file(archive, dest, o, &Progress::default(), &Control::new())
}

fn files_under(d: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd {
            let p = e.unwrap().path();
            if p.is_dir() {
                v.extend(files_under(&p));
            } else {
                v.push(p);
            }
        }
    }
    v
}

#[test]
fn routes_files_to_several_folders() {
    let f = game_files();
    let archive = write_local(&zip_of(&f), "game.zip");
    let base = tmpdir("route-split");
    let dest = base.join("Game");
    let assets = base.join("FastDrive").join("assets");
    let paks = base.join("BigDrive").join("data");
    let o = ExtractOptions {
        rules: rules(
            &dest,
            &[
                &format!("assets/** -> {}", assets.display()),
                &format!("data/*.pak -> {}", paks.display()),
                "*.dll -> libs",
            ],
        ),
        ..Default::default()
    };
    let r = extract_local(&archive, &dest, &o).unwrap();
    assert_eq!(r.stats.files, f.len() as u64);
    // Folder prefix stripped for anchored rules; kept for name rules.
    assert_eq!(std::fs::read(assets.join("tex/t3.dds")).unwrap(), f[7].1);
    assert_eq!(std::fs::read(paks.join("level2.pak")).unwrap(), f[18].1);
    assert_eq!(
        std::fs::read(dest.join("libs/bin/core.dll")).unwrap(),
        f[1].1
    );
    assert_eq!(std::fs::read(dest.join("bin/game.exe")).unwrap(), f[0].1);
    assert!(!dest.join("assets").exists());
    // The install report lists full destination paths.
    assert!(r.stats.entries.iter().any(|(p, _)| p.starts_with(&assets)));
}

#[test]
fn link_makes_a_split_install_look_like_one_folder() {
    let f = game_files();
    let archive = write_local(&zip_of(&f), "game.zip");
    let base = tmpdir("route-link");
    let dest = base.join("Game");
    let assets = base.join("Elsewhere").join("assets");
    let o = ExtractOptions {
        rules: rules(
            &dest,
            &[
                &format!("assets/** -> {}", assets.display()),
                "*.pdb -> symbols",
            ],
        ),
        link: true,
        ..Default::default()
    };
    let r = extract_local(&archive, &dest, &o).unwrap();
    assert_eq!(r.stats.links, vec![(dest.join("assets"), assets.clone())]);
    // The app sees dest/assets/... as usual.
    assert_eq!(
        std::fs::read(dest.join("assets/tex/t0.dds")).unwrap(),
        f[4].1
    );
    let md = std::fs::symlink_metadata(dest.join("assets")).unwrap();
    assert!(md.file_type().is_symlink() || md.is_dir());
}

#[test]
fn include_and_exclude_pick_components() {
    let f = game_files();
    let archive = write_local(&zip_of(&f), "game.zip");
    let dest = tmpdir("route-pick");
    let o = ExtractOptions {
        select: Selection {
            include: parse_list("bin/**;readme.txt").unwrap(),
            exclude: parse_list("*.pdb").unwrap(),
            ..Default::default()
        },
        ..Default::default()
    };
    let r = extract_local(&archive, &dest, &o).unwrap();
    assert_eq!(r.stats.files, 3);
    assert_eq!(r.stats.skipped_selection, f.len() as u64 - 3);
    assert!(dest.join("bin/game.exe").exists() && dest.join("readme.txt").exists());
    assert!(!dest.join("bin/debug.pdb").exists() && !dest.join("assets").exists());
}

#[test]
fn picker_works_on_streamed_tar_gz() {
    let f = game_files();
    let mut b = tar::Builder::new(Vec::new());
    for (n, d) in &f {
        let mut h = tar::Header::new_gnu();
        h.set_size(d.len() as u64);
        h.set_mode(0o644);
        b.append_data(&mut h, n, &d[..]).unwrap();
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&b.into_inner().unwrap()).unwrap();
    let (_srv, url) = server_with(
        "/g.tar.gz",
        Resource::new(Content::Bytes(Arc::new(gz.finish().unwrap()))),
    );
    let dest = tmpdir("route-pick-targz");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.select.exclude = parse_list("assets/").unwrap();
    let o = run(&s).result.unwrap();
    let st = &o.extracted.unwrap().stats;
    assert_eq!(st.skipped_selection, 12);
    assert!(!dest.join("assets").exists());
    assert!(dest.join("data/level5.pak").exists());
}

#[test]
fn unselected_zip_entries_are_never_downloaded() {
    let f = game_files();
    let z = zip_of(&f);
    let total = z.len() as u64;
    let (srv, url) = server_with("/game.zip", Resource::new(Content::Bytes(Arc::new(z))));
    let dest = tmpdir("route-partial-dl");
    let mut s = spec(&url, &dest);
    s.extract = true;
    s.select.include = parse_list("bin/game.exe;readme.txt").unwrap();
    let r = run(&s);
    assert!(
        r.infos()
            .iter()
            .any(|i| i.contains("downloading only the selected files")),
        "{:?}",
        r.infos()
    );
    let o = r.result.unwrap();
    assert_eq!(o.extracted.as_ref().unwrap().stats.files, 2);
    assert_eq!(std::fs::read(dest.join("bin/game.exe")).unwrap(), f[0].1);
    assert!(
        srv.bytes_sent() < total / 4,
        "sent {} of {total} bytes for 2 small files",
        srv.bytes_sent()
    );
    assert!(o.bytes < total / 4);
}

#[test]
fn routing_two_entries_onto_one_path_is_an_error() {
    let f = vec![
        ("a/x.txt".to_string(), b"one".to_vec()),
        ("b/x.txt".to_string(), b"two".to_vec()),
    ];
    let archive = write_local(&zip_of(&f), "clash.zip");
    let dest = tmpdir("route-clash");
    let o = ExtractOptions {
        rules: rules(&dest, &["a/** -> out", "b/** -> out"]),
        ..Default::default()
    };
    let e = extract_local(&archive, &dest, &o).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Exists, "{e}");
    assert!(e.message.contains("would both be written"), "{e}");
    assert!(files_under(&dest).is_empty(), "rolled back");
}

#[test]
fn rollback_cleans_every_target_folder() {
    let mut f = game_files();
    f.push(("zz-last.bin".to_string(), data(50_000, 99)));
    let mut z = zip_of(&f);
    // Corrupt the last entry's data so extraction fails at the very end.
    let pos = z
        .windows(8)
        .rposition(|w| w == &f.last().unwrap().1[100..108])
        .unwrap();
    z[pos] ^= 0xFF;
    let archive = write_local(&z, "bad.zip");
    let base = tmpdir("route-rollback");
    let dest = base.join("Game");
    let other = base.join("Other").join("assets");
    let o = ExtractOptions {
        rules: rules(&dest, &[&format!("assets/** -> {}", other.display())]),
        ..Default::default()
    };
    let e = extract_local(&archive, &dest, &o).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Integrity);
    assert!(
        files_under(&base)
            .iter()
            .all(|p| p.starts_with(archive.parent().unwrap())),
        "{:?}",
        files_under(&base)
    );
    assert!(!other.exists(), "created target folder removed");
    assert!(!dest.exists());
}

#[test]
fn not_enough_space_on_a_drive_is_caught_before_writing() {
    // A ZIP64 zip whose index claims an impossible (1 EiB) size for one entry.
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(true);
    w.start_file("huge.bin", o).unwrap();
    w.write_all(b"tiny").unwrap();
    let mut z = w.finish().unwrap().into_inner();
    let cd = z
        .windows(4)
        .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
        .unwrap();
    let nlen = u16::from_le_bytes([z[cd + 28], z[cd + 29]]) as usize;
    let extra = cd + 46 + nlen;
    assert_eq!(&z[extra..extra + 2], &[1, 0], "ZIP64 extra first");
    z[cd + 24..cd + 28].copy_from_slice(&u32::MAX.to_le_bytes()); // size lives in the extra
    z[extra + 4..extra + 12].copy_from_slice(&(1u64 << 60).to_le_bytes());
    let archive = write_local(&z, "huge.zip");
    let dest = tmpdir("route-space");
    let e = extract_local(&archive, &dest, &ExtractOptions::default()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::DiskFull, "{e}");
    assert!(e.message.contains("Not enough space on"), "{e}");
    assert!(files_under(&dest).is_empty());
}

#[test]
fn layout_preview_from_a_local_listing() {
    let f = game_files();
    let mut b = tar::Builder::new(Vec::new());
    for (n, d) in &f {
        let mut h = tar::Header::new_gnu();
        h.set_size(d.len() as u64);
        h.set_mode(0o644);
        b.append_data(&mut h, n, &d[..]).unwrap();
    }
    let mut xz = liblzma::write::XzEncoder::new(Vec::new(), 0);
    xz.write_all(&b.into_inner().unwrap()).unwrap();
    let archive = write_local(&xz.finish().unwrap(), "g.tar.xz");
    let entries = extract::list_file(&archive).unwrap();
    assert_eq!(entries.iter().filter(|e| !e.dir).count(), f.len());
    let dest = tmpdir("route-layout");
    let mut r = rivet_core::route::Router::new(&dest);
    r.rules = rules(&dest, &["data/*.pak -> paks"]);
    r.select.exclude = parse_list("*.pdb").unwrap();
    let l = layout::layout(&r, &entries);
    let paks = l.targets.iter().find(|t| t.rule.is_some()).unwrap();
    assert_eq!(paks.files, 6);
    assert_eq!(l.skipped_files, 1);
    assert!(!dest.exists(), "previewing writes nothing");
}

#[test]
fn dry_run_lists_a_remote_zip() {
    let f = game_files();
    let (_srv, url) = server_with(
        "/game.zip",
        Resource::new(Content::Bytes(Arc::new(zip_of(&f)))),
    );
    let dest = tmpdir("route-plan");
    let mut s = spec(&url, &dest);
    s.extract = true;
    let p = rivet_core::download::plan(&s, &Control::new()).unwrap();
    let entries = p.entries.expect("zip listed via range requests");
    assert_eq!(entries.iter().filter(|e| !e.dir).count(), f.len());
    let _ = Event::Info(String::new());
}
