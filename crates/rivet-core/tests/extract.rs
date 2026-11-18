//! Container decoders: round trips for every format, plus damaged,
//! truncated and hostile archives.

use rivet_core::download::Overwrite;
use rivet_core::extract::{self, ExtractOptions, ExtractReport, read_central_directory};
use rivet_core::hash::{HashAlgo, Hasher};
use rivet_core::progress::Progress;
use rivet_core::{Control, ErrorKind};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

/// A temp folder for one test, deleted when the test passes.
fn tmpdir(name: &str) -> rivet_testserver::TempDir {
    rivet_testserver::TempDir::new(&format!("x-{name}"))
}

fn crc(data: &[u8]) -> u32 {
    let mut h = Hasher::new(HashAlgo::Crc32);
    h.update(data);
    u32::from_be_bytes(h.finalize().try_into().unwrap())
}

/// Deterministic, poorly compressible test data.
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

fn sample_files() -> Vec<(String, Vec<u8>)> {
    vec![
        ("readme.txt".into(), b"hello rivet\n".to_vec()),
        ("bin/app.exe".into(), data(300_000, 1)),
        ("bin/lib/core.dll".into(), data(2_500_000, 2)), // > 1 MiB: preallocated path
        ("empty.dat".into(), vec![]),
        ("assets/ünïcode ñame.txt".into(), b"utf8".to_vec()),
        (
            format!("deep/{}/file.txt", "d".repeat(120)),
            b"long path".to_vec(),
        ),
    ]
}

fn check_tree(dest: &Path, files: &[(String, Vec<u8>)]) {
    for (name, content) in files {
        let p = dest.join(name);
        let got = std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        assert!(got == *content, "content mismatch for {name}");
    }
}

fn opts() -> ExtractOptions {
    ExtractOptions::default()
}

fn run_bytes(
    bytes: &[u8],
    name: &str,
    dest: &Path,
    o: &ExtractOptions,
) -> rivet_core::Result<ExtractReport> {
    let mut cur = Cursor::new(bytes.to_vec());
    extract::extract_from(
        &mut cur,
        name,
        None,
        dest,
        o,
        &Progress::default(),
        &Control::new(),
        &|| Ok(()),
    )
}

fn run_file(
    bytes: &[u8],
    name: &str,
    dest: &Path,
    o: &ExtractOptions,
) -> rivet_core::Result<ExtractReport> {
    let src = dest.with_extension("src");
    std::fs::create_dir_all(&src).unwrap();
    let p = src.join(name);
    std::fs::write(&p, bytes).unwrap();
    let r = extract::extract_file(&p, dest, o, &Progress::default(), &Control::new());
    let _ = std::fs::remove_dir_all(&src);
    r
}

// ---- archive builders -------------------------------------------------------

fn make_tar(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    b.mode(tar::HeaderMode::Deterministic);
    for (name, content) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(content.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(1_700_000_000);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, name, &content[..]).unwrap();
    }
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Directory);
    h.set_size(0);
    b.append_data(&mut h, "emptydir/", &[][..]).unwrap();
    b.into_inner().unwrap()
}

fn gz(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn xz(data: &[u8]) -> Vec<u8> {
    let mut e = liblzma::write::XzEncoder::new(Vec::new(), 1);
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

/// With a content checksum, as the zstd command-line tool writes by default.
fn zst(data: &[u8]) -> Vec<u8> {
    let mut e = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
    e.include_checksum(true).unwrap();
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn make_zip(files: &[(String, Vec<u8>)], method: zip::CompressionMethod, zip64: bool) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default()
        .compression_method(method)
        .large_file(zip64);
    for (name, content) in files {
        w.start_file(name.as_str(), o).unwrap();
        w.write_all(content).unwrap();
    }
    w.add_directory("emptydir/", o).unwrap();
    w.finish().unwrap().into_inner()
}

/// Zip written to a non-seekable stream: sizes come after the data
/// (data descriptors), as produced by streaming zip tools.
fn make_stream_zip(files: &[(String, Vec<u8>)], method: zip::CompressionMethod) -> Vec<u8> {
    let mut w = zip::ZipWriter::new_stream(Vec::new());
    let o = zip::write::SimpleFileOptions::default().compression_method(method);
    for (name, content) in files {
        w.start_file(name.as_str(), o).unwrap();
        w.write_all(content).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// Minimal stored zip with arbitrary (possibly hostile) names.
fn raw_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, d) in entries {
        let off = out.len() as u32;
        let c = crc(d);
        let mut lh = Vec::new();
        lh.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        lh.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
        lh.extend_from_slice(&c.to_le_bytes());
        lh.extend_from_slice(&(d.len() as u32).to_le_bytes());
        lh.extend_from_slice(&(d.len() as u32).to_le_bytes());
        lh.extend_from_slice(&(name.len() as u16).to_le_bytes());
        lh.extend_from_slice(&0u16.to_le_bytes());
        lh.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&lh);
        out.extend_from_slice(d);
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
        cd.extend_from_slice(&c.to_le_bytes());
        cd.extend_from_slice(&(d.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(d.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&[0; 8]);
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&off.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn assert_empty(dest: &Path) {
    if dest.exists() {
        let left: Vec<_> = walk(dest);
        assert!(left.is_empty(), "rollback left files behind: {left:?}");
    }
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(d).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            v.extend(walk(&p));
        } else {
            v.push(p);
        }
    }
    v
}

// ---- round trips ----------------------------------------------------------------

#[test]
fn tar_roundtrip() {
    let files = sample_files();
    let dest = tmpdir("tar");
    let r = run_bytes(&make_tar(&files), "x.tar", &dest, &opts()).unwrap();
    assert_eq!(r.format, "tar");
    assert_eq!(r.stats.files, files.len() as u64);
    assert!(dest.join("emptydir").is_dir());
    check_tree(&dest, &files);
    // mtime from the archive
    let m = std::fs::metadata(dest.join("readme.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        m.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
        1_700_000_000
    );
}

#[test]
fn compressed_tars_roundtrip() {
    let files = sample_files();
    let tarb = make_tar(&files);
    for (bytes, name, fmt) in [
        (gz(&tarb), "x.tar.gz", "tar.gz"),
        (xz(&tarb), "x.tar.xz", "tar.xz"),
        (zst(&tarb), "x.tar.zst", "tar.zst"),
    ] {
        let dest = tmpdir(fmt);
        let r = run_bytes(&bytes, name, &dest, &opts()).unwrap();
        assert_eq!(r.format, fmt);
        check_tree(&dest, &files);
    }
}

#[test]
fn single_compressed_file() {
    let payload = data(100_000, 7);
    for (bytes, name, out) in [
        (gz(&payload), "data.bin.gz", "data.bin"),
        (xz(&payload), "data.bin.xz", "data.bin"),
        (zst(&payload), "data.bin.zst", "data.bin"),
    ] {
        let dest = tmpdir(&format!("single-{out}-{name}"));
        run_bytes(&bytes, name, &dest, &opts()).unwrap();
        assert_eq!(std::fs::read(dest.join(out)).unwrap(), payload);
    }
}

#[test]
fn zip_roundtrip_stored_and_deflate_with_and_without_central_directory() {
    let files = sample_files();
    for method in [
        zip::CompressionMethod::Stored,
        zip::CompressionMethod::Deflated,
    ] {
        for zip64 in [false, true] {
            let z = make_zip(&files, method, zip64);
            let dest = tmpdir(&format!("zip-{method:?}-{zip64}-file"));
            let r = run_file(&z, "a.zip", &dest, &opts()).unwrap();
            assert_eq!(r.format, "zip");
            check_tree(&dest, &files);
            assert!(dest.join("emptydir").is_dir());
            let dest = tmpdir(&format!("zip-{method:?}-{zip64}-stream"));
            run_bytes(&z, "a.zip", &dest, &opts()).unwrap();
            check_tree(&dest, &files);
        }
    }
}

#[test]
fn zip_with_data_descriptors() {
    let files = sample_files();
    // Deflate entries stream fine even without the central directory.
    let z = make_stream_zip(&files, zip::CompressionMethod::Deflated);
    let dest = tmpdir("zipdd-deflate");
    run_bytes(&z, "a.zip", &dest, &opts()).unwrap();
    check_tree(&dest, &files);
    // Stored + descriptor: needs the central directory...
    let z = make_stream_zip(&files, zip::CompressionMethod::Stored);
    let dest = tmpdir("zipdd-stored-stream");
    let e = run_bytes(&z, "a.zip", &dest, &opts()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Usage, "{e}");
    assert!(e.message.contains("can't be streamed"), "{e}");
    assert_empty(&dest);
    // ...which a local file provides.
    let dest = tmpdir("zipdd-stored-file");
    run_file(&z, "a.zip", &dest, &opts()).unwrap();
    check_tree(&dest, &files);
}

#[test]
fn zip_central_directory_parse() {
    let files = sample_files();
    let z = make_zip(&files, zip::CompressionMethod::Deflated, false);
    let mut ra = |o: u64, n: usize| Ok(z[o as usize..o as usize + n].to_vec());
    let cd = read_central_directory(z.len() as u64, &mut ra).unwrap();
    assert_eq!(cd.len(), files.len() + 1);
    assert!(cd.windows(2).all(|w| w[0].offset < w[1].offset));
    let big = cd.iter().find(|e| e.name == "bin/lib/core.dll").unwrap();
    assert_eq!(big.usize, 2_500_000);
    assert!(cd.iter().any(|e| e.dir && e.name == "emptydir/"));
}

#[test]
fn zip_with_self_extractor_prefix() {
    let files = sample_files();
    let mut z = b"MZ fake executable stub ".repeat(100);
    z.extend_from_slice(&make_zip(&files, zip::CompressionMethod::Deflated, false));
    let dest = tmpdir("sfx");
    run_file(&z, "setup.exe.zip", &dest, &opts()).unwrap();
    check_tree(&dest, &files);
}

// ---- damaged and truncated ----------------------------------------------------------

fn expect_damaged(bytes: &[u8], name: &str, tag: &str) {
    let dest = tmpdir(tag);
    let e = run_bytes(bytes, name, &dest, &opts()).unwrap_err();
    assert!(
        matches!(e.kind, ErrorKind::Integrity | ErrorKind::Usage),
        "{tag}: {:?} {e}",
        e.kind
    );
    assert_empty(&dest);
}

#[test]
fn truncated_archives_fail_cleanly_and_roll_back() {
    let files = sample_files();
    let tarb = make_tar(&files);
    for (bytes, name) in [
        (tarb.clone(), "t.tar"),
        (gz(&tarb), "t.tar.gz"),
        (xz(&tarb), "t.tar.xz"),
        (zst(&tarb), "t.tar.zst"),
        (
            make_zip(&files, zip::CompressionMethod::Deflated, false),
            "t.zip",
        ),
        (
            make_zip(&files, zip::CompressionMethod::Stored, false),
            "s.zip",
        ),
    ] {
        for frac in [0.3, 0.6, 0.95] {
            let cut = (bytes.len() as f64 * frac) as usize;
            expect_damaged(&bytes[..cut], name, &format!("trunc-{name}-{frac}"));
        }
    }
}

#[test]
fn corrupted_bytes_are_detected() {
    let files = sample_files();
    let tarb = make_tar(&files);
    // Flip a byte inside the big file's data in each format.
    let mut t = tarb.clone();
    t[700_000] ^= 0x55; // tar has no checksum on data: compressed formats catch it
    let cases = [
        (gz(&t), gz(&tarb), "c.tar.gz"),
        (xz(&t), xz(&tarb), "c.tar.xz"),
        (zst(&t), zst(&tarb), "c.tar.zst"),
    ];
    for (_, good, name) in &cases {
        let mut bad = good.clone();
        let i = bad.len() / 2;
        bad[i] ^= 0xFF;
        expect_damaged(&bad, name, &format!("corrupt-{name}"));
    }
    // Zip: CRC check catches a flipped byte in stored data.
    let mut z = make_zip(&files, zip::CompressionMethod::Stored, false);
    let i = z.len() / 2;
    z[i] ^= 0xFF;
    let dest = tmpdir("corrupt-zip");
    let e = run_bytes(&z, "c.zip", &dest, &opts()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Integrity, "{e}");
    assert_empty(&dest);
    // Tar header checksum.
    let mut t = tarb.clone();
    t[10] ^= 1;
    expect_damaged(&t, "h.tar", "corrupt-tar-header");
}

#[test]
fn random_garbage_is_not_mistaken_for_an_archive() {
    // Not an archive: saved as a single file under its own name.
    let dest = tmpdir("raw");
    let r = run_bytes(b"just some bytes", "notes.txt", &dest, &opts()).unwrap();
    assert_eq!(r.format, "file");
    assert_eq!(
        std::fs::read(dest.join("notes.txt")).unwrap(),
        b"just some bytes"
    );
}

// ---- hostile input --------------------------------------------------------------

#[test]
fn zip_slip_and_friends_are_refused() {
    for evil in [
        "../evil.txt",
        "a/../../evil.txt",
        "/abs.txt",
        "C:/Windows/evil.dll",
        "\\\\host\\share\\x",
        "file.txt:ads",
        "dir/.../x",
    ] {
        let z = raw_zip(&[("ok.txt", b"fine"), (evil, b"pwned")]);
        let dest = tmpdir("slip");
        let e = run_bytes(&z, "evil.zip", &dest, &opts()).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Integrity, "{evil}: {e}");
        assert!(e.message.contains("unsafe path"), "{e}");
        assert_empty(&dest);
        assert!(!dest.parent().unwrap().join("evil.txt").exists());
    }
}

#[test]
fn tar_slip_is_refused() {
    // Write a header by hand: the tar crate refuses to build ".." paths.
    let mut h = tar::Header::new_ustar();
    h.as_old_mut().name[..13].copy_from_slice(b"../escape.txt");
    h.set_size(4);
    h.set_entry_type(tar::EntryType::Regular);
    h.set_cksum();
    let mut t = h.as_bytes().to_vec();
    t.extend_from_slice(b"evil");
    t.resize(t.len() + 508 + 1024, 0);
    let dest = tmpdir("tarslip");
    let e = run_bytes(&t, "e.tar", &dest, &opts()).unwrap_err();
    assert!(e.message.contains("unsafe path"), "{e}");
}

#[test]
fn reserved_names_are_renamed_with_a_warning() {
    let z = raw_zip(&[("CON", b"x"), ("aux.txt", b"y")]);
    let dest = tmpdir("reserved");
    let r = run_bytes(&z, "r.zip", &dest, &opts()).unwrap();
    assert!(dest.join("_CON").exists() && dest.join("_aux.txt").exists());
    assert_eq!(r.warnings.len(), 2);
}

#[test]
fn case_only_collision_is_an_error() {
    let z = raw_zip(&[("Readme.txt", b"a"), ("README.TXT", b"b")]);
    let dest = tmpdir("case");
    let e = run_bytes(&z, "c.zip", &dest, &opts()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Exists);
    assert!(e.message.contains("case-insensitive"), "{e}");
    assert_empty(&dest);
}

#[test]
fn encrypted_entries_are_reported() {
    let mut z = raw_zip(&[("secret.txt", b"xxxx")]);
    z[6] |= 1; // general purpose flag bit 0 in the local header
    let dest = tmpdir("enc");
    let e = run_bytes(&z, "e.zip", &dest, &opts()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Usage);
    assert!(e.message.contains("encrypted"), "{e}");
}

// ---- policies, resume, cancel ---------------------------------------------------------

#[test]
fn overwrite_policies() {
    let z = raw_zip(&[("a.txt", b"new a"), ("b.txt", b"new b")]);
    let dest = tmpdir("ow");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("a.txt"), b"old a").unwrap();

    let e = run_bytes(&z, "o.zip", &dest, &opts()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Exists);
    assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"old a");
    assert!(!dest.join("b.txt").exists());

    let skip = ExtractOptions {
        overwrite: Overwrite::Skip,
        ..opts()
    };
    let r = run_bytes(&z, "o.zip", &dest, &skip).unwrap();
    assert_eq!(r.stats.skipped_existing, 1);
    assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"old a");
    assert_eq!(std::fs::read(dest.join("b.txt")).unwrap(), b"new b");

    std::fs::remove_file(dest.join("b.txt")).unwrap();
    let rep = ExtractOptions {
        overwrite: Overwrite::Replace,
        ..opts()
    };
    run_bytes(&z, "o.zip", &dest, &rep).unwrap();
    assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"new a");
}

#[test]
fn overwrite_newer_compares_entry_times() {
    // zip entries made here are dated 1980-01-01.
    let files = vec![
        ("keep.txt".to_string(), b"from archive".to_vec()),
        ("old.txt".to_string(), b"from archive".to_vec()),
    ];
    let z = make_zip(&files, zip::CompressionMethod::Stored, false);
    let dest = tmpdir("ow-newer");
    std::fs::create_dir_all(&*dest).unwrap();
    std::fs::write(dest.join("keep.txt"), b"mine, newer").unwrap();
    std::fs::write(dest.join("old.txt"), b"mine, older").unwrap();
    // Older than the archive's entries.
    std::fs::File::options()
        .write(true)
        .open(dest.join("old.txt"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let o = ExtractOptions {
        overwrite: Overwrite::Newer,
        ..opts()
    };
    let r = run_bytes(&z, "n.zip", &dest, &o).unwrap();
    assert_eq!(
        std::fs::read(dest.join("keep.txt")).unwrap(),
        b"mine, newer"
    );
    assert_eq!(
        std::fs::read(dest.join("old.txt")).unwrap(),
        b"from archive"
    );
    assert_eq!(r.stats.skipped_existing, 1);
}

#[test]
fn replace_is_undone_when_a_later_entry_is_damaged() {
    let mut z = raw_zip(&[("a.txt", b"new a"), ("b.txt", b"new b")]);
    // Corrupt b.txt's data (last stored bytes before the central directory).
    let pos = z.windows(5).position(|w| w == b"new b").unwrap();
    z[pos] = b'X';
    let dest = tmpdir("ow-rollback");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("a.txt"), b"old a").unwrap();
    let rep = ExtractOptions {
        overwrite: Overwrite::Replace,
        ..opts()
    };
    let e = run_bytes(&z, "o.zip", &dest, &rep).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Integrity);
    assert_eq!(
        std::fs::read(dest.join("a.txt")).unwrap(),
        b"old a",
        "original must survive"
    );
    assert!(!dest.join("b.txt").exists());
    assert_eq!(walk(&dest).len(), 1, "no .rivet-new leftovers");
}

#[test]
fn resume_skips_files_finished_earlier() {
    let files = sample_files();
    let tarb = make_tar(&files);
    let dest = tmpdir("resume");
    let log = dest.join(".rivet").join("job.done");
    std::fs::create_dir_all(dest.join("bin")).unwrap();
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    // A previous run finished bin/app.exe and recorded it.
    std::fs::write(dest.join("bin/app.exe"), &files[1].1).unwrap();
    std::fs::write(&log, format!("#\n{}\tbin/app.exe\n", files[1].1.len())).unwrap();
    let o = ExtractOptions {
        log_path: Some(log.clone()),
        ..opts()
    };
    let r = run_bytes(&tarb, "x.tar", &dest, &o).unwrap();
    assert_eq!(r.stats.skipped_resumed, 1);
    assert_eq!(r.stats.files, files.len() as u64 - 1);
    check_tree(&dest, &files);
    assert!(!log.exists(), "log removed after success");
}

#[test]
fn cancel_rolls_back_everything() {
    let files = sample_files();
    let tarb = make_tar(&files);
    let dest = tmpdir("cancel");
    let control = Control::new();
    control.cancel();
    let mut cur = Cursor::new(tarb);
    let e = extract::extract_from(
        &mut cur,
        "x.tar",
        None,
        &dest,
        &opts(),
        &Progress::default(),
        &control,
        &|| Ok(()),
    )
    .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Cancelled);
    assert_empty(&dest);
}

/// Damage an install: change one byte of `changed`, delete `missing`,
/// append to `longer`.
fn damage(dest: &Path, changed: &str, missing: &str, longer: Option<&str>) {
    let p = dest.join(changed);
    let mut b = std::fs::read(&p).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 0xff;
    std::fs::write(&p, b).unwrap();
    std::fs::remove_file(dest.join(missing)).unwrap();
    if let Some(l) = longer {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dest.join(l))
            .unwrap();
        f.write_all(b"extra").unwrap();
    }
}

fn check_opts(c: extract::Check) -> ExtractOptions {
    ExtractOptions { check: c, ..opts() }
}

#[test]
fn verify_and_repair_a_zip_install_from_its_index() {
    let files = sample_files();
    let z = make_zip(&files, zip::CompressionMethod::Deflated, false);
    let dest = tmpdir("verify-zip");
    let src = tmpdir("verify-zip-src");
    std::fs::create_dir_all(&*src).unwrap();
    let archive = src.join("pkg.zip");
    std::fs::write(&archive, &z).unwrap();
    let run = |c| {
        extract::extract_file(
            &archive,
            &dest,
            &check_opts(c),
            &Progress::default(),
            &Control::new(),
        )
    };
    extract::extract_file(
        &archive,
        &dest,
        &opts(),
        &Progress::default(),
        &Control::new(),
    )
    .unwrap();
    let r = run(extract::Check::Verify).unwrap();
    assert!(
        r.stats.missing.is_empty() && r.stats.changed.is_empty(),
        "{:?}",
        r.stats
    );
    assert_eq!(r.stats.checked_ok, files.len() as u64);

    damage(&dest, "bin/app.exe", "readme.txt", None);
    let r = run(extract::Check::Verify).unwrap();
    assert_eq!(r.stats.missing, ["readme.txt"]);
    assert_eq!(r.stats.changed, ["bin/app.exe"]);
    assert!(!dest.join("readme.txt").exists(), "verify writes nothing");

    let r = run(extract::Check::Repair).unwrap();
    assert_eq!(r.stats.repaired, 2);
    check_tree(&dest, &files);
    let r = run(extract::Check::Verify).unwrap();
    assert_eq!(r.stats.checked_ok, files.len() as u64);
}

#[test]
fn verify_and_repair_a_tar_gz_install_by_streaming() {
    let files = sample_files();
    let t = gz(&make_tar(&files));
    let dest = tmpdir("verify-tgz");
    run_bytes(&t, "p.tar.gz", &dest, &opts()).unwrap();
    damage(&dest, "bin/lib/core.dll", "bin/app.exe", Some("readme.txt"));
    let r = run_bytes(&t, "p.tar.gz", &dest, &check_opts(extract::Check::Verify)).unwrap();
    let mut changed = r.stats.changed.clone();
    changed.sort();
    assert_eq!(changed, ["bin/lib/core.dll", "readme.txt"], "{:?}", r.stats);
    assert_eq!(r.stats.missing, ["bin/app.exe"]);
    assert!(!dest.join("bin/app.exe").exists());
    let r = run_bytes(&t, "p.tar.gz", &dest, &check_opts(extract::Check::Repair)).unwrap();
    assert_eq!(r.stats.repaired, 3);
    check_tree(&dest, &files);
    assert_eq!(
        std::fs::metadata(dest.join("readme.txt")).unwrap().len(),
        12,
        "the longer file is cut back"
    );
}
