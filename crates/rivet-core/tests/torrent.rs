//! Torrent jobs against a local seeder: a librqbit session on 127.0.0.1 with
//! DHT, trackers and local discovery off, so nothing leaves the machine.
#![cfg(feature = "torrent")]

use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions,
};
use rivet_core::Control;
use rivet_core::limits::{LimitSettings, Limits, MIB};
use rivet_core::progress::{Progress, Stage};
use rivet_core::route::{Rule, glob::parse_list};
use rivet_core::torrent::{ArchiveKind, Seed, Torrent, TorrentOutcome, TorrentSpec};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

/// A temp folder for one test, deleted when the test passes.
fn tmpdir(name: &str) -> rivet_testserver::TempDir {
    let d = rivet_testserver::TempDir::new(&format!("torrent-{name}"));
    std::fs::create_dir_all(&*d).unwrap();
    d
}

/// Deterministic, poorly compressible test bytes.
fn data(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

struct Seeder {
    rt: tokio::runtime::Runtime,
    _session: Arc<Session>,
    addr: SocketAddr,
    bytes: Vec<u8>,
    magnet: String,
}

impl Drop for Seeder {
    fn drop(&mut self) {
        self.rt.block_on(self._session.stop());
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Seed `path` (a file, or a folder for a multi-file torrent).
fn seed(path: &Path, piece_length: u32) -> Seeder {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let res = rt
        .block_on(async {
            librqbit::create_torrent(
                path,
                CreateTorrentOptions {
                    name: None,
                    trackers: vec![],
                    piece_length: Some(piece_length),
                },
                &BlockingSpawner::new(4),
            )
            .await
        })
        .unwrap();
    let bytes = res.as_bytes().unwrap().to_vec();
    let magnet = res.as_magnet().to_string();
    let addr = SocketAddr::from(([127, 0, 0, 1], free_port()));
    let state = path.parent().unwrap().join(".seeder");
    let session = rt
        .block_on(Session::new_with_opts(
            state,
            SessionOptions {
                dht: None,
                persistence: None,
                fastresume: false,
                listen: Some(ListenerOptions {
                    listen_addr: addr,
                    ipv4_only: true,
                    ..Default::default()
                }),
                disable_local_service_discovery: true,
                disable_trackers: true,
                ipv4_only: true,
                ..Default::default()
            },
        ))
        .unwrap();
    let out = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent().unwrap().to_path_buf()
    };
    let h = rt
        .block_on(session.add_torrent(
            AddTorrent::from_bytes(bytes.clone()),
            Some(AddTorrentOptions {
                output_folder: Some(out.to_string_lossy().into_owned()),
                overwrite: true,
                disable_trackers: true,
                ..Default::default()
            }),
        ))
        .unwrap()
        .into_handle()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), h.wait_until_completed())
            .await
            .expect("seeder didn't verify its data")
            .unwrap()
    });
    Seeder {
        rt,
        _session: session,
        addr,
        bytes,
        magnet,
    }
}

impl Seeder {
    fn torrent_file(&self, dir: &Path) -> PathBuf {
        let p = dir.join("test.torrent");
        std::fs::write(&p, &self.bytes).unwrap();
        p
    }
}

fn spec(source: &str, dest: &Path, peer: SocketAddr) -> TorrentSpec {
    let mut s = TorrentSpec::new(source, dest);
    s.dht = false;
    s.trackers = false;
    s.peers = vec![peer];
    s.metadata_timeout = Duration::from_secs(20);
    s
}

fn run(spec: TorrentSpec) -> rivet_core::Result<TorrentOutcome> {
    run_with(spec, &Control::new(), &Progress::default())
}

fn run_with(
    spec: TorrentSpec,
    control: &Control,
    progress: &Progress,
) -> rivet_core::Result<TorrentOutcome> {
    let t = Torrent::open(spec, control)?;
    t.download(progress, control, &|_| {})
}

/// Every file below `dir`, relative, `/`-separated, sorted.
fn tree(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, d: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(d).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                out.push(
                    p.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    let mut v = Vec::new();
    if dir.exists() {
        walk(dir, dir, &mut v);
    }
    v.sort();
    v
}

/// A folder `Game` with files whose sizes don't line up with pieces, so
/// pieces span file boundaries.
fn game(dir: &Path) -> (PathBuf, Vec<(&'static str, Vec<u8>)>) {
    let root = dir.join("Game");
    let files = vec![
        ("bin/game.exe", data(100_003, 1)),
        ("bin/core.dll", data(3_001, 2)),
        ("data/level1.pak", data(250_001, 3)),
        ("data/level2.pak", data(70_000, 4)),
        ("readme.txt", data(517, 5)),
    ];
    for (p, d) in &files {
        let f = root.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, d).unwrap();
    }
    (root, files)
}

#[test]
fn downloads_a_multi_file_torrent() {
    let base = tmpdir("multi");
    let (root, files) = game(&base.join("src"));
    let s = seed(&root, 16 * 1024);
    let dest = base.join("dest");
    let tf = s.torrent_file(&base);
    let o = run(spec(tf.to_str().unwrap(), &dest, s.addr)).unwrap();
    assert_eq!(o.name, "Game");
    assert_eq!(o.files, files.len());
    for (p, d) in &files {
        assert_eq!(&std::fs::read(dest.join("Game").join(p)).unwrap(), d, "{p}");
    }
    let mut want: Vec<String> = files.iter().map(|(p, _)| format!("Game/{p}")).collect();
    want.sort();
    assert_eq!(tree(&dest), want, "no part files or state left behind");
}

#[test]
fn magnet_link_gets_metadata_from_the_peer() {
    let base = tmpdir("magnet");
    let f = base.join("src").join("movie.mkv");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    let d = data(300_000, 9);
    std::fs::write(&f, &d).unwrap();
    let s = seed(&f, 32 * 1024);
    let dest = base.join("dest");
    let c = Control::new();
    let t = Torrent::open(spec(&s.magnet, &dest, s.addr), &c).unwrap();
    assert_eq!(t.plan.name, "movie.mkv");
    assert_eq!(t.plan.total, 300_000);
    assert!(t.plan.dht_hosts.is_empty(), "DHT is off");
    assert_eq!(t.plan.archive, None);
    t.download(&Progress::default(), &c, &|_| {}).unwrap();
    assert_eq!(std::fs::read(dest.join("movie.mkv")).unwrap(), d);
}

#[test]
fn selection_downloads_only_picked_files_and_leaves_no_strays() {
    let base = tmpdir("select");
    let (root, files) = game(&base.join("src"));
    let s = seed(&root, 16 * 1024);
    let dest = base.join("dest");
    let mut sp = spec(s.torrent_file(&base).to_str().unwrap(), &dest, s.addr);
    sp.select.include = parse_list("bin/**").unwrap();
    sp.select.exclude = parse_list("*.dll").unwrap();
    let c = Control::new();
    let t = Torrent::open(sp, &c).unwrap();
    let picked: Vec<&str> = t
        .plan
        .files
        .iter()
        .filter(|f| f.selected)
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(picked, ["bin/game.exe"]);
    let o = t.download(&Progress::default(), &c, &|_| {}).unwrap();
    assert_eq!(o.bytes, 100_003);
    assert!(
        o.downloaded < 100_003 + 3 * 16 * 1024 + 8 * 1024,
        "fetched {} bytes for a 100 KB pick",
        o.downloaded
    );
    // core.dll shares a piece with game.exe but must not appear.
    assert_eq!(tree(&dest), ["Game/bin/game.exe"]);
    assert_eq!(
        std::fs::read(dest.join("Game/bin/game.exe")).unwrap(),
        files[0].1
    );
}

#[test]
fn routes_files_to_other_folders() {
    let base = tmpdir("route");
    let (root, files) = game(&base.join("src"));
    let s = seed(&root, 16 * 1024);
    let dest = base.join("dest");
    let paks = base.join("paks");
    let mut sp = spec(s.torrent_file(&base).to_str().unwrap(), &dest, s.addr);
    sp.rules = vec![Rule::parse(&format!("data/** -> {}", paks.display()), &dest).unwrap()];
    run(sp).unwrap();
    assert_eq!(
        tree(&paks),
        ["level1.pak", "level2.pak"],
        "the literal folder is stripped"
    );
    assert_eq!(std::fs::read(paks.join("level1.pak")).unwrap(), files[2].1);
    assert_eq!(
        tree(&dest),
        ["Game/bin/core.dll", "Game/bin/game.exe", "Game/readme.txt"]
    );
}

fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (n, d) in entries {
        w.start_file(*n, o).unwrap();
        w.write_all(d).unwrap();
    }
    w.finish().unwrap().into_inner()
}

#[test]
fn extracts_an_archive_torrent_while_it_downloads() {
    let base = tmpdir("zip");
    let a = data(200_000, 11);
    let b = data(50_000, 12);
    let z = zip_of(&[
        ("app/a.bin", &a),
        ("app/sub/b.bin", &b),
        ("app/skip.pdb", b"x"),
    ]);
    let f = base.join("src").join("App.zip");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(&f, &z).unwrap();
    let s = seed(&f, 16 * 1024);
    let dest = base.join("dest");
    let mut sp = spec(s.torrent_file(&base).to_str().unwrap(), &dest, s.addr);
    // Picker and routes apply to what is inside the archive.
    sp.select.exclude = parse_list("*.pdb").unwrap();
    let c = Control::new();
    let t = Torrent::open(sp, &c).unwrap();
    assert_eq!(t.plan.archive, Some(ArchiveKind::Zip));
    let p = Progress::default();
    let o = t.download(&p, &c, &|_| {}).unwrap();
    let rep = o.extracted.expect("extracted");
    assert_eq!(rep.format, "zip");
    assert_eq!(rep.stats.files, 2);
    assert_eq!(std::fs::read(dest.join("app/a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(dest.join("app/sub/b.bin")).unwrap(), b);
    assert_eq!(
        tree(&dest),
        ["app/a.bin", "app/sub/b.bin"],
        "archive not kept, no state left"
    );
    assert_eq!(p.stage(), Stage::Done);
}

#[test]
fn keep_archive_keeps_the_torrent_file_too() {
    let base = tmpdir("keep");
    let z = zip_of(&[("x.txt", b"hello")]);
    let f = base.join("src").join("small.zip");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(&f, &z).unwrap();
    let s = seed(&f, 16 * 1024);
    let dest = base.join("dest");
    let mut sp = spec(s.torrent_file(&base).to_str().unwrap(), &dest, s.addr);
    sp.keep_archive = true;
    run(sp).unwrap();
    assert_eq!(tree(&dest), ["small.zip", "x.txt"]);
    assert_eq!(std::fs::read(dest.join("small.zip")).unwrap(), z);
}

fn limited(down: u64) -> Arc<Limits> {
    Arc::new(Limits::new(&LimitSettings {
        download_bps: down,
        ..Default::default()
    }))
}

fn big(base: &Path, len: usize) -> (Seeder, Vec<u8>) {
    let f = base.join("src").join("big.bin");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    let d = data(len, 21);
    std::fs::write(&f, &d).unwrap();
    (seed(&f, 64 * 1024), d)
}

#[test]
fn download_cap_holds() {
    let base = tmpdir("cap");
    let (s, d) = big(&base, 6 << 20);
    let dest = base.join("dest");
    let mut sp = spec(s.torrent_file(&base).to_str().unwrap(), &dest, s.addr);
    sp.limits = limited(2 * MIB);
    let t0 = Instant::now();
    let o = run(sp).unwrap();
    let secs = t0.elapsed().as_secs_f64();
    let rate = o.downloaded as f64 / secs / MIB as f64;
    assert!(rate < 2.0 * 1.15, "{rate:.2} MiB/s with a 2 MiB/s cap");
    assert!(secs > 2.0, "6 MiB at 2 MiB/s took {secs:.2}s");
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), d);
}

/// Wait until `p` shows at least `n` bytes written, then run `f`.
fn when_written(p: &Progress, n: u64, f: impl FnOnce()) {
    let t0 = Instant::now();
    while p.written.load(Relaxed) < n {
        assert!(t0.elapsed() < Duration::from_secs(30), "no progress");
        std::thread::sleep(Duration::from_millis(20));
    }
    f();
}

#[test]
fn cancel_rolls_everything_back() {
    let base = tmpdir("cancel");
    let (s, _) = big(&base, 8 << 20);
    let dest = base.join("dest");
    let mut sp = spec(s.torrent_file(&base).to_str().unwrap(), &dest, s.addr);
    sp.limits = limited(2 * MIB);
    let c = Control::new();
    let p = Progress::default();
    let r = std::thread::scope(|sc| {
        sc.spawn(|| when_written(&p, 1 << 20, || c.cancel()));
        run_with(sp, &c, &p)
    });
    assert_eq!(r.unwrap_err().kind, rivet_core::ErrorKind::Cancelled);
    assert_eq!(tree(&dest), Vec::<String>::new(), "nothing left behind");
}

#[test]
fn interrupted_download_resumes_from_verified_data() {
    let base = tmpdir("resume");
    let (s, d) = big(&base, 8 << 20);
    let dest = base.join("dest");
    let tf = s.torrent_file(&base);
    let mut sp = spec(tf.to_str().unwrap(), &dest, s.addr);
    sp.limits = limited(3 * MIB);
    let c = Control::new();
    let p = Progress::default();
    let r = std::thread::scope(|sc| {
        sc.spawn(|| when_written(&p, 2 << 20, || c.interrupt()));
        run_with(sp, &c, &p)
    });
    assert_eq!(r.unwrap_err().kind, rivet_core::ErrorKind::Interrupted);
    assert!(
        dest.join("big.bin.rivet-part").exists(),
        "partial data kept"
    );
    assert!(!dest.join("big.bin").exists());

    let o = run(spec(tf.to_str().unwrap(), &dest, s.addr)).unwrap();
    assert!(o.resumed_from >= 1 << 20, "resumed from {}", o.resumed_from);
    assert!(
        o.downloaded < (8 << 20) - (1 << 20),
        "refetched {}",
        o.downloaded
    );
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), d);
    assert_eq!(tree(&dest), ["big.bin"]);
}

#[test]
fn existing_files_fail_or_are_skipped() {
    let base = tmpdir("exists");
    let (root, files) = game(&base.join("src"));
    let s = seed(&root, 16 * 1024);
    let dest = base.join("dest");
    let tf = s.torrent_file(&base);
    std::fs::create_dir_all(dest.join("Game")).unwrap();
    std::fs::write(dest.join("Game/readme.txt"), b"mine").unwrap();
    let e = Torrent::open(spec(tf.to_str().unwrap(), &dest, s.addr), &Control::new())
        .err()
        .unwrap();
    assert_eq!(e.kind, rivet_core::ErrorKind::Exists);

    let mut sp = spec(tf.to_str().unwrap(), &dest, s.addr);
    sp.overwrite = rivet_core::download::Overwrite::Skip;
    run(sp).unwrap();
    assert_eq!(
        std::fs::read(dest.join("Game/readme.txt")).unwrap(),
        b"mine"
    );
    assert_eq!(
        std::fs::read(dest.join("Game/bin/game.exe")).unwrap(),
        files[0].1
    );
    assert_eq!(tree(&dest).len(), files.len());
}

#[test]
fn seeds_for_the_requested_time() {
    let base = tmpdir("seed");
    let f = base.join("src").join("s.bin");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(&f, data(50_000, 31)).unwrap();
    let s = seed(&f, 16 * 1024);
    let dest = base.join("dest");
    let mut sp = spec(s.torrent_file(&base).to_str().unwrap(), &dest, s.addr);
    sp.seed = Some(Seed {
        ratio: None,
        time: Some(Duration::from_millis(600)),
    });
    let o = run(sp).unwrap();
    let t = o.seeded.unwrap();
    assert!(
        t >= Duration::from_millis(600) && t < Duration::from_secs(5),
        "{t:?}"
    );
    assert_eq!(tree(&dest), ["s.bin"], "renamed into place while seeding");
}

fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut b = tar::Builder::new(Vec::new());
    b.mode(tar::HeaderMode::Deterministic);
    for (name, content) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(content.len() as u64);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, name, *content).unwrap();
    }
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(&b.into_inner().unwrap()).unwrap();
    e.finish().unwrap()
}

#[test]
fn streams_a_tar_gz_torrent_with_routes() {
    let base = tmpdir("targz");
    let a = data(300_000, 41);
    let b = data(20_000, 42);
    let f = base.join("src").join("pack.tar.gz");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(&f, tar_gz(&[("bin/a.exe", &a), ("assets/b.pak", &b)])).unwrap();
    let s = seed(&f, 16 * 1024);
    let dest = base.join("dest");
    let assets = base.join("assets");
    let mut sp = spec(s.torrent_file(&base).to_str().unwrap(), &dest, s.addr);
    sp.rules = vec![Rule::parse(&format!("assets/** -> {}", assets.display()), &dest).unwrap()];
    let o = run(sp).unwrap();
    assert_eq!(o.extracted.unwrap().format, "tar.gz");
    assert_eq!(std::fs::read(dest.join("bin/a.exe")).unwrap(), a);
    assert_eq!(std::fs::read(assets.join("b.pak")).unwrap(), b);
    assert_eq!(tree(&dest), ["bin/a.exe"]);
}

#[test]
fn extracts_a_7z_torrent_once_complete() {
    let base = tmpdir("7z");
    let content = base.join("content");
    std::fs::create_dir_all(content.join("d")).unwrap();
    let a = data(120_000, 51);
    std::fs::write(content.join("d/a.bin"), &a).unwrap();
    let f = base.join("src").join("pack.7z");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    sevenz_rust2::compress_to_path(&content, &f).unwrap();
    let s = seed(&f, 16 * 1024);
    let dest = base.join("dest");
    let c = Control::new();
    let t = Torrent::open(
        spec(s.torrent_file(&base).to_str().unwrap(), &dest, s.addr),
        &c,
    )
    .unwrap();
    assert_eq!(t.plan.archive, Some(ArchiveKind::SevenZ));
    let o = t.download(&Progress::default(), &c, &|_| {}).unwrap();
    assert_eq!(o.extracted.unwrap().format, "7z");
    assert_eq!(std::fs::read(dest.join("d/a.bin")).unwrap(), a);
    assert_eq!(tree(&dest), ["d/a.bin"]);
}

#[test]
fn picks_can_change_after_the_metadata_is_in() {
    let base = tmpdir("reselect");
    let (root, files) = game(&base.join("src"));
    let s = seed(&root, 16 * 1024);
    let dest = base.join("dest");
    let c = Control::new();
    let mut t = Torrent::open(
        spec(s.torrent_file(&base).to_str().unwrap(), &dest, s.addr),
        &c,
    )
    .unwrap();
    assert_eq!(
        t.plan.files.iter().filter(|f| f.selected).count(),
        files.len()
    );
    t.reselect(|sp| {
        sp.select.skip = Arc::new(
            ["data".to_string(), "bin/core.dll".to_string()]
                .into_iter()
                .collect(),
        );
    })
    .unwrap();
    assert_eq!(t.plan.selected_bytes, 100_003 + 517);
    // A change that selects nothing is refused and leaves the plan alone.
    assert!(
        t.reselect(|sp| sp.select.include = parse_list("nothing/**").unwrap())
            .is_err()
    );
    assert_eq!(t.plan.selected_bytes, 100_003 + 517);
    t.download(&Progress::default(), &c, &|_| {}).unwrap();
    assert_eq!(tree(&dest), ["Game/bin/game.exe", "Game/readme.txt"]);
}

#[test]
fn verify_and_repair_a_torrent_install_in_place() {
    let base = tmpdir("verify-t");
    let (root, files) = game(&base.join("src"));
    let s = seed(&root, 16 * 1024);
    let dest = base.join("dest");
    let tf = s.torrent_file(&base);
    run(spec(tf.to_str().unwrap(), &dest, s.addr)).unwrap();

    let p = dest.join("Game/data/level1.pak");
    let mut b = std::fs::read(&p).unwrap();
    b[100_000] ^= 0xff;
    std::fs::write(&p, b).unwrap();
    std::fs::remove_file(dest.join("Game/readme.txt")).unwrap();

    let mut sp = spec(tf.to_str().unwrap(), &dest, s.addr);
    sp.check = rivet_core::extract::Check::Verify;
    let o = run(sp).unwrap();
    let st = &o.extracted.as_ref().unwrap().stats;
    // Torrents check pieces, not files: level2.pak shares its last piece
    // with the deleted readme.txt, so it can't be proven intact either.
    assert!(
        st.changed.contains(&"data/level1.pak".to_string()),
        "{st:?}"
    );
    assert!(!st.changed.contains(&"bin/game.exe".to_string()), "{st:?}");
    assert_eq!(st.missing, ["readme.txt"], "{st:?}");
    assert_eq!(o.downloaded, 0, "verify downloads nothing");

    let mut sp = spec(tf.to_str().unwrap(), &dest, s.addr);
    sp.check = rivet_core::extract::Check::Repair;
    let o = run(sp).unwrap();
    let st = &o.extracted.as_ref().unwrap().stats;
    assert!(
        st.repaired >= 2,
        "{st:?} downloaded {} resumed {}",
        o.downloaded,
        o.resumed_from
    );
    assert!(
        o.downloaded < 120_000,
        "repair fetched {} bytes",
        o.downloaded
    );
    for (p, d) in &files {
        assert_eq!(&std::fs::read(dest.join("Game").join(p)).unwrap(), d, "{p}");
    }
    assert!(!dest.join(".rivet").exists());
}

/// The .torrent with a web seed (`url-list`) added: the key sorts after
/// "info", so it goes last in the top-level dictionary.
fn with_web_seed(torrent: &[u8], url: &str) -> Vec<u8> {
    let mut t = torrent[..torrent.len() - 1].to_vec();
    t.extend_from_slice(format!("8:url-list{}:{}e", url.len(), url).as_bytes());
    t
}

/// A web server holding `files` under `/ws/Game/...`.
fn web_seed_server(files: &[(&str, Vec<u8>)], break_one: bool) -> rivet_testserver::TestServer {
    let mut cfg = rivet_testserver::Config::default();
    for (i, (p, d)) in files.iter().enumerate() {
        let mut d = d.clone();
        if break_one && i == 2 {
            d[1000] ^= 0xff; // right size, wrong bytes
        }
        cfg.resources.insert(
            format!("/ws/Game/{p}"),
            rivet_testserver::Resource::new(rivet_testserver::Content::Bytes(Arc::new(d))),
        );
    }
    rivet_testserver::TestServer::start(cfg).unwrap()
}

fn infos(run: impl FnOnce(&(dyn Fn(rivet_core::progress::Event) + Sync))) -> Vec<String> {
    let seen = std::sync::Mutex::new(Vec::new());
    run(&|e| {
        if let rivet_core::progress::Event::Info(m) = e {
            seen.lock().unwrap().push(m);
        }
    });
    seen.into_inner().unwrap()
}

#[test]
fn a_web_seed_alone_delivers_the_torrent() {
    let base = tmpdir("webseed");
    let (root, files) = game(&base.join("src"));
    let s = seed(&root, 16 * 1024);
    let ws = web_seed_server(&files, false);
    let tf = base.join("ws.torrent");
    std::fs::write(&tf, with_web_seed(&s.bytes, &ws.url("/ws/"))).unwrap();
    let dest = base.join("dest");
    // No usable peer: everything has to come from the web seed.
    let dead = SocketAddr::from(([127, 0, 0, 1], free_port()));
    let sp = spec(tf.to_str().unwrap(), &dest, dead);
    let t = Torrent::open(sp, &Control::new()).unwrap();
    assert_eq!(t.plan.web_seeds, vec![ws.addr.to_string()]);
    let mut o = None;
    let msgs = infos(|ev| o = Some(t.download(&Progress::default(), &Control::new(), ev)));
    let o = o.unwrap().unwrap();
    assert_eq!(o.files, files.len());
    for (p, d) in &files {
        assert_eq!(&std::fs::read(dest.join("Game").join(p)).unwrap(), d, "{p}");
    }
    assert!(msgs.iter().any(|m| m.contains("web seed")), "{msgs:?}");
    assert_eq!(ws.log().len(), files.len());
    let mut want: Vec<String> = files.iter().map(|(p, _)| format!("Game/{p}")).collect();
    want.sort();
    assert_eq!(tree(&dest), want, "no part files or state left behind");
}

#[test]
fn a_bad_web_seed_is_corrected_by_peers() {
    let base = tmpdir("webseed-bad");
    let (root, files) = game(&base.join("src"));
    let s = seed(&root, 16 * 1024);
    // One file has the right size but a wrong byte: its piece fails the
    // hash check and comes from the peer instead.
    let ws = web_seed_server(&files, true);
    let tf = base.join("ws.torrent");
    std::fs::write(&tf, with_web_seed(&s.bytes, &ws.url("/ws/"))).unwrap();
    let dest = base.join("dest");
    let o = run(spec(tf.to_str().unwrap(), &dest, s.addr)).unwrap();
    assert!(o.downloaded > 0, "the peer supplied the bad piece");
    for (p, d) in &files {
        assert_eq!(&std::fs::read(dest.join("Game").join(p)).unwrap(), d, "{p}");
    }

    // A web seed that doesn't have the files: noted, and peers do it all.
    let empty = rivet_testserver::TestServer::start(Default::default()).unwrap();
    let tf2 = base.join("ws2.torrent");
    std::fs::write(&tf2, with_web_seed(&s.bytes, &empty.url("/ws/"))).unwrap();
    let dest2 = base.join("dest2");
    let t = Torrent::open(spec(tf2.to_str().unwrap(), &dest2, s.addr), &Control::new()).unwrap();
    let mut o = None;
    let msgs = infos(|ev| o = Some(t.download(&Progress::default(), &Control::new(), ev)));
    o.unwrap().unwrap();
    assert!(msgs.iter().any(|m| m.contains("didn't work")), "{msgs:?}");
    for (p, d) in &files {
        assert_eq!(&std::fs::read(dest2.join("Game").join(p)).unwrap(), d, "{p}");
    }
    assert_eq!(empty.log().len(), 1, "one failed file stops using that seed");

    // Turned off: never contacted.
    let ws3 = web_seed_server(&files, false);
    let tf3 = base.join("ws3.torrent");
    std::fs::write(&tf3, with_web_seed(&s.bytes, &ws3.url("/ws/"))).unwrap();
    let mut sp = spec(tf3.to_str().unwrap(), &base.join("dest3"), s.addr);
    sp.web_seeds = false;
    let t = Torrent::open(sp, &Control::new()).unwrap();
    assert!(t.plan.web_seeds.is_empty());
    t.download(&Progress::default(), &Control::new(), &|_| {}).unwrap();
    assert!(ws3.log().is_empty());
}

#[test]
fn a_web_seed_feeds_an_archive_torrent_that_is_extracted() {
    let base = tmpdir("webseed-zip");
    let entries: Vec<(String, Vec<u8>)> = (0..12)
        .map(|i| (format!("app/f{i}.bin"), data(40_000 + i * 977, 70 + i as u64)))
        .collect();
    let refs: Vec<(&str, &[u8])> = entries.iter().map(|(n, d)| (n.as_str(), d.as_slice())).collect();
    let zip = zip_of(&refs);
    let src = base.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("app.zip"), &zip).unwrap();
    let s = seed(&src.join("app.zip"), 16 * 1024);
    // A single-file torrent's web seed URL names the file itself.
    let mut cfg = rivet_testserver::Config::default();
    cfg.resources.insert(
        "/mirror/app.zip".into(),
        rivet_testserver::Resource::new(rivet_testserver::Content::Bytes(Arc::new(zip))),
    );
    let ws = rivet_testserver::TestServer::start(cfg).unwrap();
    let tf = base.join("z.torrent");
    std::fs::write(&tf, with_web_seed(&s.bytes, &ws.url("/mirror/app.zip"))).unwrap();
    let dest = base.join("dest");
    let dead = SocketAddr::from(([127, 0, 0, 1], free_port()));
    let o = run(spec(tf.to_str().unwrap(), &dest, dead)).unwrap();
    assert_eq!(o.extracted.as_ref().unwrap().stats.files, entries.len() as u64);
    for (n, d) in &entries {
        assert_eq!(&std::fs::read(dest.join(n)).unwrap(), d, "{n}");
    }
    assert_eq!(ws.log().len(), 1);
    assert!(!dest.join("app.zip").exists(), "the archive isn't kept");
}
