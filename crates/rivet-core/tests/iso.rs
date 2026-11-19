//! Disc images made by Windows' own image writer (IMAPI2, the engine
//! behind "Burn to disc"), in each flavour Rivet reads: ISO 9660, Joliet,
//! and UDF 1.02 / 2.01 / 2.50 (with its metadata partition).
#![cfg(windows)]

use rivet_core::extract::{self, Check, ExtractOptions};
use rivet_core::progress::Progress;
use rivet_core::Control;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tmpdir(name: &str) -> rivet_testserver::TempDir {
    let d = rivet_testserver::TempDir::new(&format!("iso-{name}"));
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
        ("readme.txt".into(), b"hello from a disc image\n".to_vec()),
        ("big/data.bin".into(), data(3_000_001, 1)), // not a whole number of sectors
        ("big/more.bin".into(), data(700_000, 2)),
        ("sub dir/Long File Name.txt".into(), b"long name".to_vec()),
        ("sub dir/deeper/ünïcode ñame.txt".into(), b"utf".to_vec()),
        ("empty.dat".into(), Vec::new()),
    ]
}

/// Plain ISO 9660 can't hold long or non-ASCII names.
fn short_files() -> Vec<(String, Vec<u8>)> {
    vec![
        ("README.TXT".into(), b"plain".to_vec()),
        ("DATA/BIG.BIN".into(), data(1_234_567, 3)),
    ]
}

fn write_tree(root: &Path, files: &[(String, Vec<u8>)]) {
    for (n, d) in files {
        let p = root.join(n);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, d).unwrap();
    }
}

fn check_tree(dest: &Path, files: &[(String, Vec<u8>)]) {
    for (n, d) in files {
        let p = dest.join(n);
        let got = std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        assert!(got == *d, "content mismatch for {n}");
    }
}

fn base64(b: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// Build an image of `src` with IMAPI2. `fs`: 1 ISO 9660, 2 Joliet, 4 UDF
/// (or-ed). Returns None if IMAPI2 isn't available here.
fn build(src: &Path, out: &Path, fs: u32, udf_rev: u32) -> Option<PathBuf> {
    let q = |p: &Path| p.display().to_string().replace('\'', "''");
    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System; using System.IO; using System.Runtime.InteropServices; using System.Runtime.InteropServices.ComTypes;
public static class IsoOut {{ public static void Save(object s, string path) {{ var st = (IStream)s; var buf = new byte[1 << 16]; using (var f = File.Create(path)) {{ IntPtr p = Marshal.AllocHGlobal(4); try {{ while (true) {{ st.Read(buf, buf.Length, p); int n = Marshal.ReadInt32(p); if (n <= 0) break; f.Write(buf, 0, n); }} }} finally {{ Marshal.FreeHGlobal(p); }} }} }} }}
'@
$img = New-Object -ComObject IMAPI2FS.MsftFileSystemImage
$img.FileSystemsToCreate = {fs}
if ({udf_rev} -ne 0) {{ $img.UDFRevision = {udf_rev} }}
$img.VolumeName = 'RIVET'
$img.Root.AddTree('{src}', $false)
[IsoOut]::Save($img.CreateResultImage().ImageStream, '{out}')
"#,
        src = q(src),
        out = q(out),
    );
    let utf16: Vec<u8> = script.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
    let o = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &base64(&utf16)])
        .output()
        .ok()?;
    if !o.status.success() || !out.exists() {
        eprintln!(
            "IMAPI2 couldn't build a test image (skipping): {}",
            String::from_utf8_lossy(&o.stderr)
        );
        return None;
    }
    Some(out.to_path_buf())
}

fn local(iso: &Path, dest: &Path, o: &ExtractOptions) -> extract::ExtractReport {
    extract::extract_file(iso, dest, o, &Progress::default(), &Control::new())
        .unwrap_or_else(|e| panic!("{}: {e}", iso.display()))
}

/// As a download would arrive: front to back, no seeking.
fn streamed(iso: &Path, dest: &Path, o: &ExtractOptions) -> extract::ExtractReport {
    let mut r = BufReader::new(std::fs::File::open(iso).unwrap());
    extract::extract_from(
        &mut r,
        "image.iso",
        None,
        dest,
        o,
        &Progress::default(),
        &Control::new(),
        &|| Ok(()),
    )
    .unwrap_or_else(|e| panic!("{} (streamed): {e}", iso.display()))
}

#[test]
fn every_flavour_extracts_locally_and_streamed() {
    let dir = tmpdir("flavours");
    let src = dir.join("src");
    write_tree(&src, &files());
    let short_src = dir.join("short");
    write_tree(&short_src, &short_files());
    for (name, fs, rev, kind, tree) in [
        ("bridge", 7, 0, "UDF", files()),
        ("udf201", 4, 0x201, "UDF 2.01", files()),
        ("udf250", 4, 0x250, "UDF 2.50", files()),
        ("joliet", 3, 0, "Joliet", files()),
        ("plain", 1, 0, "iso", short_files()),
    ] {
        let from = if fs == 1 { &short_src } else { &src };
        let Some(iso) = build(from, &dir.join(format!("{name}.iso")), fs, rev) else {
            return;
        };
        let rep = local(&iso, &dir.join(format!("{name}-local")), &ExtractOptions::default());
        assert!(rep.format.contains(kind), "{name}: {}", rep.format);
        assert_eq!(rep.stats.files, tree.len() as u64, "{name}");
        check_tree(&dir.join(format!("{name}-local")), &tree);
        let rep = streamed(&iso, &dir.join(format!("{name}-stream")), &ExtractOptions::default());
        assert!(rep.format.contains(kind), "{name}: {}", rep.format);
        check_tree(&dir.join(format!("{name}-stream")), &tree);
        // Listing for the layout preview.
        let list = extract::list_file(&iso).unwrap();
        for (n, d) in &tree {
            assert!(
                list.iter().any(|e| e.path.eq_ignore_ascii_case(n) && e.size == d.len() as u64),
                "{name}: {n} missing from the listing"
            );
        }
    }
}

#[test]
fn picks_routes_and_verify_work_on_images() {
    let dir = tmpdir("picks");
    let src = dir.join("src");
    write_tree(&src, &files());
    let Some(iso) = build(&src, &dir.join("bridge.iso"), 7, 0) else {
        return;
    };
    // Only the big folder.
    let mut o = ExtractOptions::default();
    o.select.include = rivet_core::route::glob::parse_list("big/**").unwrap();
    let dest = dir.join("picked");
    let rep = local(&iso, &dest, &o);
    assert_eq!(rep.stats.files, 2);
    assert!(dest.join("big/data.bin").exists());
    assert!(!dest.join("readme.txt").exists());

    // Full install, then verify finds a changed file.
    let full = dir.join("full");
    local(&iso, &full, &ExtractOptions::default());
    std::fs::write(full.join("sub dir/Long File Name.txt"), b"edited").unwrap();
    let v = ExtractOptions {
        check: Check::Verify,
        ..Default::default()
    };
    let rep = local(&iso, &full, &v);
    assert_eq!(rep.stats.changed, vec!["sub dir/Long File Name.txt".to_string()]);
    assert_eq!(rep.stats.checked_ok, files().len() as u64 - 1);
}

#[test]
fn damaged_images_fail_cleanly() {
    let dir = tmpdir("damaged");
    let src = dir.join("src");
    write_tree(&src, &files());
    let Some(iso) = build(&src, &dir.join("bridge.iso"), 7, 0) else {
        return;
    };
    let full = std::fs::read(&iso).unwrap();
    // Cut short: the file data is missing.
    let cut = dir.join("cut.iso");
    std::fs::write(&cut, &full[..full.len() / 2]).unwrap();
    let dest = dir.join("cut-out");
    let e = extract::extract_file(&cut, &dest, &ExtractOptions::default(), &Progress::default(), &Control::new())
        .unwrap_err();
    assert!(!e.message.is_empty());
    assert!(!dest.join("big/data.bin").exists(), "partial files are rolled back");
    // Garbage where the UDF anchor and ISO descriptors are.
    let mut junk = full.clone();
    for b in &mut junk[16 * 2048..260 * 2048] {
        *b = 0x5A;
    }
    junk[0x8001..0x8006].copy_from_slice(b"CD001"); // still looks like an image
    let jp = dir.join("junk.iso");
    std::fs::write(&jp, &junk).unwrap();
    let e = extract::extract_file(&jp, &dir.join("junk-out"), &ExtractOptions::default(), &Progress::default(), &Control::new())
        .unwrap_err();
    assert!(e.message.contains("image"), "{}", e.message);
}
