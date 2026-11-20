//! Installing from a folder: a copy through the same sink as archives.

use rivet_core::download::Overwrite;
use rivet_core::extract::{self, Check, ExtractOptions};
use rivet_core::progress::Progress;
use rivet_core::{Control, ErrorKind};
use std::path::Path;

fn tmpdir(name: &str) -> rivet_testserver::TempDir {
    let d = rivet_testserver::TempDir::new(&format!("folder-{name}"));
    std::fs::create_dir_all(&*d).unwrap();
    d
}

fn data(len: usize, seed: u8) -> Vec<u8> {
    let mut x = 0x9E37_79B9u32 ^ seed as u32;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect()
}

fn files() -> Vec<(String, Vec<u8>)> {
    vec![
        ("readme.txt".into(), b"hello".to_vec()),
        ("bin/app.exe".into(), data(300_000, 1)),
        ("bin/lib/core.dll".into(), data(2_500_000, 2)),
        ("data/x.pak".into(), data(50_000, 3)),
        ("assets/ünïcode ñame.txt".into(), b"utf".to_vec()),
        ("empty.dat".into(), Vec::new()),
    ]
}

fn make(src: &Path) {
    for (n, d) in files() {
        let p = src.join(&n);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, d).unwrap();
    }
    std::fs::create_dir_all(src.join("empty folder")).unwrap();
}

fn run(src: &Path, dest: &Path, o: &ExtractOptions) -> rivet_core::Result<extract::ExtractReport> {
    extract::extract_file(src, dest, o, &Progress::default(), &Control::new())
}

fn check(dest: &Path) {
    for (n, d) in files() {
        assert_eq!(std::fs::read(dest.join(&n)).unwrap(), d, "{n}");
    }
}

#[test]
fn copies_a_tree_with_times_and_empty_folders() {
    let dir = tmpdir("copy");
    let src = dir.join("src");
    make(&src);
    let dest = dir.join("out");
    let p = Progress::default();
    let rep = extract::extract_file(&src, &dest, &ExtractOptions::default(), &p, &Control::new()).unwrap();
    assert_eq!(rep.format, "folder");
    assert_eq!(rep.stats.files, files().len() as u64);
    check(&dest);
    assert!(dest.join("empty folder").is_dir());
    let t = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
    assert_eq!(t(&src.join("bin/app.exe")), t(&dest.join("bin/app.exe")));
    let total: u64 = files().iter().map(|(_, d)| d.len() as u64).sum();
    assert_eq!(p.consumed.load(std::sync::atomic::Ordering::Relaxed), total);
    // Listing for the preview.
    let list = extract::list_file(&src).unwrap();
    assert!(list.iter().any(|e| e.path == "bin/lib/core.dll" && e.size == 2_500_000));
    assert!(list.iter().any(|e| e.path == "empty folder" && e.dir));
    // Again: the existing files stop it (overwrite = fail), nothing changes.
    let e = run(&src, &dest, &ExtractOptions::default()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Exists);
    let skip = ExtractOptions {
        overwrite: Overwrite::Skip,
        ..Default::default()
    };
    assert_eq!(run(&src, &dest, &skip).unwrap().stats.skipped_existing, files().len() as u64);
}

#[test]
fn picks_routes_verify_and_repair() {
    let dir = tmpdir("picks");
    let src = dir.join("src");
    make(&src);
    let mut o = ExtractOptions::default();
    o.select.exclude = rivet_core::route::glob::parse_list("assets/**").unwrap();
    let dest = dir.join("out");
    o.rules.push(rivet_core::route::Rule::parse(&format!("*.pak -> {}", dir.join("paks").display()), &dest).unwrap());
    let rep = run(&src, &dest, &o).unwrap();
    assert_eq!(rep.stats.files, files().len() as u64 - 1);
    assert!(!dest.join("assets").exists());
    assert_eq!(std::fs::read(dir.join("paks/data/x.pak")).unwrap(), data(50_000, 3));

    let full = dir.join("full");
    run(&src, &full, &ExtractOptions::default()).unwrap();
    std::fs::write(full.join("bin/app.exe"), b"tampered").unwrap();
    std::fs::remove_file(full.join("readme.txt")).unwrap();
    let v = ExtractOptions {
        check: Check::Verify,
        ..Default::default()
    };
    let rep = run(&src, &full, &v).unwrap();
    assert_eq!(rep.stats.changed, vec!["bin/app.exe".to_string()]);
    assert_eq!(rep.stats.missing, vec!["readme.txt".to_string()]);
    let r = ExtractOptions {
        check: Check::Repair,
        ..Default::default()
    };
    run(&src, &full, &r).unwrap();
    check(&full);
}

#[test]
fn links_records_and_copies_into_itself_are_refused() {
    let dir = tmpdir("safety");
    let src = dir.join("src");
    make(&src);
    // A junction inside the source pointing out of it: not followed.
    let outside = dir.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), b"no").unwrap();
    rivet_platform::fs::create_junction(&src.join("link"), &outside).unwrap();
    // An earlier install's records at the top: not copied.
    std::fs::create_dir_all(src.join(".rivet")).unwrap();
    std::fs::write(src.join(".rivet/install.txt"), b"record").unwrap();
    let dest = dir.join("out");
    let rep = run(&src, &dest, &ExtractOptions::default()).unwrap();
    assert!(!dest.join("link").exists());
    assert!(!dest.join(".rivet/install.txt").exists());
    assert!(rep.warnings.iter().any(|w| w.contains("a link")), "{:?}", rep.warnings);
    assert!(rep.warnings.iter().any(|w| w.contains("earlier install")), "{:?}", rep.warnings);
    check(&dest);
    std::fs::remove_dir(src.join("link")).unwrap();

    // Into itself, or into a folder inside it: refused before anything is written.
    for d in [src.clone(), src.join("sub/deeper")] {
        let e = run(&src, &d, &ExtractOptions::default()).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Usage);
        assert!(e.message.contains("into itself"), "{}", e.message);
    }
    assert!(!src.join("sub").exists());
}
