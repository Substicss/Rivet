//! End-to-end tests of the rivet-cli binary, including a hard kill mid-download
//! (TerminateProcess, same as `taskkill /f`) followed by a resume.

use rivet_core::download::state_path;
use rivet_core::hash::{HashAlgo, Hasher, to_hex};
use rivet_core::rangeset::RangeSet;
use rivet_core::state::ResumeState;
use rivet_testserver::{Config, Content, Resource, TestServer};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_rivet-cli");

/// A temp folder for one test, deleted when the test passes.
fn tmpdir(name: &str) -> rivet_testserver::TempDir {
    rivet_testserver::TempDir::new(&format!("cli-{name}"))
}

fn server(content: Content) -> (TestServer, String) {
    let mut cfg = Config::default();
    cfg.resources
        .insert("/file.bin".into(), Resource::new(content));
    let s = TestServer::start(cfg).unwrap();
    let u = s.url("/file.bin");
    (s, u)
}

fn sha256_hex(c: &Content) -> String {
    let mut h = Hasher::new(HashAlgo::Sha256);
    h.update(&c.to_vec());
    to_hex(&h.finalize())
}

fn cli(args: &[&str]) -> Output {
    Command::new(EXE)
        .args(args)
        .output()
        .expect("run rivet-cli")
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn d(p: &Path) -> &str {
    p.to_str().unwrap()
}

#[test]
fn kill_mid_download_then_resume() {
    let content = Content::Generated {
        len: 24_000_000,
        seed: 42,
    };
    let (srv, url) = server(content.clone());
    // ~2 MB/s total over two connections: slow enough to pass a 3 s checkpoint.
    srv.with(|c| c.faults.throttle_bps = Some(1_000_000));
    let dir = tmpdir("kill");

    let mut child = Command::new(EXE)
        .args([&url, "--dest", d(&dir), "--silent", "--connections", "2"])
        .spawn()
        .expect("spawn rivet-cli");
    // Wait until at least one checkpoint (3 s interval) has recorded progress.
    let sp = state_path(&dir, &url);
    let deadline = Instant::now() + Duration::from_secs(30);
    let done = loop {
        if let Some(st) = ResumeState::load(&sp) {
            let done = RangeSet::from_ranges(&st.done);
            if done.len() > 4_000_000 {
                break done;
            }
        }
        assert!(Instant::now() < deadline, "no checkpoint written");
        std::thread::sleep(Duration::from_millis(50));
    };
    child.kill().unwrap(); // TerminateProcess: no cleanup runs
    child.wait().unwrap();
    assert!(dir.join("file.bin.rivet-part").exists());
    assert!(!dir.join("file.bin").exists());

    srv.with(|c| c.faults.throttle_bps = None);
    let before = srv.log().len();
    let hash = sha256_hex(&content);
    let o = cli(&[&url, "--dest", d(&dir), "--sha256", &hash]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("resuming at"), "{out}");
    assert!(out.contains("SHA-256 OK"), "{out}");
    // The resumed run only asks for ranges that weren't checkpointed as done.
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
    }
    assert!(!dir.join(".rivet").exists());
}

/// "(12.3% of machine)" and "cores 0,1" from `--stats`.
fn stats(o: &Output) -> (f64, String) {
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    let line = err
        .lines()
        .find(|l| l.starts_with("stats:"))
        .unwrap_or_else(|| panic!("{err}"));
    let pct: f64 = line
        .split('(')
        .nth(1)
        .unwrap()
        .split('%')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let cores = line.rsplit("cores ").next().unwrap().trim().to_string();
    (pct, cores)
}

/// A CPU-heavy job: a large multi-block .xz (decoded on many threads).
fn big_xz(dir: &Path) -> PathBuf {
    use std::io::Write;
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join("big.bin.xz");
    let mut data = Vec::with_capacity(384 << 20);
    let mut x = 0x2545_F491u32;
    while data.len() < 384 << 20 {
        // Half random, half repetitive: real work for the decoder.
        for _ in 0..4096 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            data.push((x >> 24) as u8);
        }
        data.extend_from_slice(&[b'r'; 4096]);
    }
    let mut e = liblzma::write::XzEncoder::new_parallel(Vec::new(), 1);
    e.write_all(&data).unwrap();
    std::fs::write(&p, e.finish().unwrap()).unwrap();
    p
}

#[test]
fn cpu_cap_is_enforced() {
    let src = tmpdir("cpu-src");
    let archive = big_xz(&src);
    let a = d(&archive).to_string();
    let free_dir = tmpdir("cpu-free");
    let o = cli(&[
        &a,
        "--dest",
        d(&free_dir),
        "--stats",
        "-s",
        "--profile",
        "max",
    ]);
    assert!(o.status.success(), "{}", text(&o));
    let (free, _) = stats(&o);
    let capped_dir = tmpdir("cpu-capped");
    let o = cli(&[
        &a,
        "--dest",
        d(&capped_dir),
        "--stats",
        "-s",
        "--profile",
        "max",
        "--cpu",
        "10",
    ]);
    assert!(o.status.success(), "{}", text(&o));
    let (capped, _) = stats(&o);
    eprintln!("cpu use: uncapped {free:.1}%, capped {capped:.1}% (cap 10%)");
    assert!(
        capped <= 11.0,
        "capped run used {capped:.1}% of the machine (cap 10%)"
    );
    assert!(free > capped, "uncapped {free:.1}% vs capped {capped:.1}%");
    let _ = std::fs::remove_dir_all(src);
    let _ = std::fs::remove_dir_all(free_dir);
    let _ = std::fs::remove_dir_all(capped_dir);
}

#[test]
fn core_selection_is_applied() {
    let (_srv, url) = server(Content::Generated {
        len: 100_000,
        seed: 9,
    });
    let dir = tmpdir("cores");
    let o = cli(&[&url, "--dest", d(&dir), "--stats", "-s", "--cores", "0-1"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(stats(&o).1, "0,1");
    let dir = tmpdir("cores-all");
    let o = cli(&[&url, "--dest", d(&dir), "--stats", "-s"]);
    assert_eq!(stats(&o).1, "all");
}

#[test]
fn profiles_and_limit_flags_parse() {
    let (_srv, url) = server(Content::Generated { len: 1000, seed: 3 });
    let dir = tmpdir("profiles");
    for args in [
        vec!["--profile", "quiet"],
        vec!["--profile", "background", "--limit-down", "20M"],
        vec![
            "--limit-conn",
            "1.5M",
            "--limit-disk",
            "50M",
            "--ram",
            "32M",
            "--threads",
            "2",
        ],
        vec!["--priority", "low", "--eco", "--io-low"],
    ] {
        let _ = std::fs::remove_dir_all(&dir);
        let mut a = vec![url.as_str(), "--dest", d(&dir), "-s"];
        a.extend(args.iter().copied());
        let o = cli(&a);
        assert!(o.status.success(), "{args:?}: {}", text(&o));
    }
    assert_eq!(cli(&[&url, "--profile", "turbo"]).status.code(), Some(2));
    assert_eq!(cli(&[&url, "--cpu", "0"]).status.code(), Some(2));
    assert_eq!(cli(&[&url, "--limit-down", "fast"]).status.code(), Some(2));
    assert_eq!(cli(&[&url, "--cores", "9-3"]).status.code(), Some(2));
}

#[test]
fn dry_run_writes_nothing() {
    let (_srv, url) = server(Content::Generated { len: 1000, seed: 1 });
    let dir_base = tmpdir("dry");
    let dir = dir_base.join("sub");
    let o = cli(&[&url, "--dest", d(&dir), "--dry-run"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(
        out.contains("Host(s)") && out.contains("127.0.0.1") && out.contains("1000 bytes"),
        "{out}"
    );
    assert!(!dir.exists());
}

#[test]
fn exit_codes() {
    let (srv, url) = server(Content::Generated { len: 1000, seed: 2 });
    let dir = tmpdir("codes");
    assert_eq!(cli(&[]).status.code(), Some(2));
    assert_eq!(cli(&["ftp://x/y"]).status.code(), Some(2));
    assert_eq!(cli(&[&url, "--sha256", "nothex"]).status.code(), Some(2));
    assert_eq!(
        cli(&[&srv.url("/nope"), "--dest", d(&dir)]).status.code(),
        Some(3)
    );
    assert_eq!(
        cli(&[&url, "--dest", d(&dir), "--sha256", &"0".repeat(64), "-s"])
            .status
            .code(),
        Some(5)
    );
    assert_eq!(cli(&[&url, "--dest", d(&dir), "-s"]).status.code(), Some(0));
    assert_eq!(cli(&[&url, "--dest", d(&dir), "-s"]).status.code(), Some(6));
    assert_eq!(
        cli(&[&url, "--dest", d(&dir), "-s", "--overwrite", "skip"])
            .status
            .code(),
        Some(0)
    );
    let silent = cli(&[&url, "--dest", d(&dir), "-s", "--overwrite", "replace"]);
    assert!(silent.stdout.is_empty() && silent.stderr.is_empty());
}

#[test]
fn stats_reports_memory() {
    let (_srv, url) = server(Content::Generated {
        len: 50_000_000,
        seed: 3,
    });
    let dir = tmpdir("stats");
    let o = cli(&[&url, "--dest", d(&dir), "--stats", "-s"]);
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(o.status.success(), "{err}");
    assert!(err.contains("peak working set"), "{err}");
}

#[cfg(not(feature = "torrent"))]
#[test]
fn lite_build_explains_torrents_need_the_full_build() {
    let dir = tmpdir("lite-magnet");
    let o = cli(&[
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        "--dest",
        d(&dir),
    ]);
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o).contains("full build"), "{}", text(&o));
    assert!(!dir.exists(), "nothing written");
}

/// A librqbit seeder on 127.0.0.1 (no DHT, trackers or local discovery).
#[cfg(feature = "torrent")]
struct Seeder {
    rt: tokio::runtime::Runtime,
    session: std::sync::Arc<librqbit::Session>,
    addr: std::net::SocketAddr,
    torrent: Vec<u8>,
}

#[cfg(feature = "torrent")]
impl Drop for Seeder {
    fn drop(&mut self) {
        self.rt.block_on(self.session.stop());
    }
}

#[cfg(feature = "torrent")]
fn seeder(file: &Path) -> Seeder {
    use librqbit::*;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let res = rt
        .block_on(async {
            create_torrent(
                file,
                CreateTorrentOptions {
                    name: None,
                    trackers: vec![],
                    piece_length: Some(256 * 1024),
                },
                &spawn_utils::BlockingSpawner::new(4),
            )
            .await
        })
        .unwrap();
    let torrent = res.as_bytes().unwrap().to_vec();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let session = rt
        .block_on(Session::new_with_opts(
            file.parent().unwrap().join(".seeder"),
            SessionOptions {
                dht: None,
                persistence: None,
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
    let h = rt
        .block_on(session.add_torrent(
            AddTorrent::from_bytes(torrent.clone()),
            Some(AddTorrentOptions {
                output_folder: Some(file.parent().unwrap().to_string_lossy().into_owned()),
                overwrite: true,
                disable_trackers: true,
                ..Default::default()
            }),
        ))
        .unwrap()
        .into_handle()
        .unwrap();
    rt.block_on(h.wait_until_completed()).unwrap();
    Seeder {
        rt,
        session,
        addr,
        torrent,
    }
}

#[cfg(feature = "torrent")]
#[test]
fn torrent_end_to_end_with_plan_and_stats() {
    let dir = tmpdir("torrent");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let content = Content::Generated {
        len: 40_000_000,
        seed: 7,
    };
    std::fs::write(src.join("payload.bin"), content.to_vec()).unwrap();
    let s = seeder(&src.join("payload.bin"));
    let tf = dir.join("payload.torrent");
    std::fs::write(&tf, &s.torrent).unwrap();
    let dest = dir.join("dest");
    let peer = s.addr.to_string();
    let base = [
        d(&tf),
        "--dest",
        d(&dest),
        "--no-dht",
        "--no-trackers",
        "--peer",
        &peer,
    ];

    let o = cli(&[&base[..], &["--dry-run"]].concat());
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(
        t.contains("payload.bin") && t.contains("DHT         off"),
        "{t}"
    );
    assert!(t.contains("Incoming    off"), "{t}");
    assert!(!dest.join("payload.bin").exists());

    let o = cli(&[&base[..], &["--stats"]].concat());
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("Downloaded payload.bin"), "{t}");
    assert!(t.contains("peak private"), "{t}");
    assert!(read_eq(&dest.join("payload.bin"), &content));
    assert!(!dest.join(".rivet").exists());
    for l in t.lines().filter(|l| l.starts_with("stats:")) {
        println!("{l}");
    }
}

#[cfg(feature = "torrent")]
fn read_eq(p: &Path, c: &Content) -> bool {
    std::fs::read(p).map(|v| v == c.to_vec()).unwrap_or(false)
}

#[test]
fn presets_save_and_load() {
    let dir = tmpdir("preset");
    let p = dir.join("t.rivet.toml");
    std::fs::create_dir_all(&*dir).unwrap();
    let o = cli(&[
        "--profile",
        "quiet",
        "--limit-down",
        "7M",
        "--route",
        "*.pak -> paks",
        "--overwrite",
        "newer",
        "--save-preset",
        d(&p),
    ]);
    assert!(o.status.success(), "{}", text(&o));
    let saved = std::fs::read_to_string(&p).unwrap();
    assert!(
        saved.contains("limit_down = \"7M\"") && saved.contains("'quiet'"),
        "{saved}"
    );
    assert!(
        !saved.contains("threads"),
        "only changes from the profile: {saved}"
    );
    // Loaded, and a flag on the command line still wins.
    let (_srv, url) = server(Content::Generated { len: 1000, seed: 1 });
    let o = cli(&[&url, "--preset", d(&p), "--overwrite", "skip", "--dry-run"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("will skip") || t.contains("Save as"), "{t}");
    let bad = dir.join("bad.rivet.toml");
    std::fs::write(&bad, "conections = 3\n").unwrap();
    let o = cli(&[&url, "--preset", d(&bad), "--dry-run"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(
        text(&o).contains("line 1") && text(&o).contains("conections"),
        "{}",
        text(&o)
    );
}

#[test]
fn queue_runs_every_source_then_the_after_action() {
    let mut cfg = Config::default();
    cfg.resources.insert(
        "/a.bin".into(),
        Resource::new(Content::Generated {
            len: 300_000,
            seed: 1,
        }),
    );
    cfg.resources.insert(
        "/b.bin".into(),
        Resource::new(Content::Generated {
            len: 200_000,
            seed: 2,
        }),
    );
    let srv = TestServer::start(cfg).unwrap();
    let dir = tmpdir("queue");
    std::fs::create_dir_all(&*dir).unwrap();
    let list = dir.join("q.txt");
    std::fs::write(&list, format!("# two files\n{}\n\n", srv.url("/b.bin"))).unwrap();
    let run = |extra: &[&str]| {
        Command::new(EXE)
            .args([
                srv.url("/a.bin").as_str(),
                "--queue",
                d(&list),
                "--dest",
                d(&dir),
            ])
            .args(extra)
            .env("RIVET_POWER_DRY_RUN", "1")
            .output()
            .unwrap()
    };
    let o = run(&["--then", "shutdown"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("[1/2]") && t.contains("[2/2]"), "{t}");
    assert!(t.contains("dry run: would shut the PC down"), "{t}");
    assert_eq!(std::fs::metadata(dir.join("a.bin")).unwrap().len(), 300_000);
    assert_eq!(std::fs::metadata(dir.join("b.bin")).unwrap().len(), 200_000);
    // Second run: the files exist (overwrite policy: stop), so the jobs fail
    // and the PC is left alone.
    let o = run(&["--then", "shutdown"]);
    let t = text(&o);
    assert_eq!(o.status.code(), Some(6), "{t}");
    assert!(!t.contains("would shut"), "{t}");
    assert!(t.contains("some jobs failed"), "{t}");
}

#[test]
fn verify_and_repair_exit_codes() {
    let content = Content::Generated {
        len: 400_000,
        seed: 9,
    };
    let (_srv, url) = server(content.clone());
    let dir = tmpdir("verify");
    let sha = sha256_hex(&content);
    // A single file is checked against its hash.
    assert!(
        cli(&[&url, "--dest", d(&dir), "--sha256", &sha, "-s"])
            .status
            .success()
    );
    let o = cli(&[&url, "--dest", d(&dir), "--sha256", &sha, "--verify"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("1 ok"), "{}", text(&o));
    std::fs::write(dir.join("file.bin"), b"broken").unwrap();
    let o = cli(&[&url, "--dest", d(&dir), "--sha256", &sha, "--verify"]);
    assert_eq!(o.status.code(), Some(5), "{}", text(&o));
    assert!(text(&o).contains("changed: file.bin"), "{}", text(&o));
    let o = cli(&[&url, "--dest", d(&dir), "--sha256", &sha, "--repair"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(
        std::fs::read(dir.join("file.bin")).unwrap(),
        content.to_vec()
    );
    // Without a hash a single file can't be verified.
    let o = cli(&[&url, "--dest", d(&dir), "--verify"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
}

/// Registry queries for the post-install sandbox.
fn reg(args: &[&str]) -> String {
    let o = Command::new("reg.exe").args(args).output().unwrap();
    String::from_utf8_lossy(&o.stdout).to_string()
}

#[test]
fn post_install_and_uninstall_in_a_sandbox() {
    use std::io::Write;
    let dir = tmpdir("post");
    let sandbox = dir.join("sandbox");
    std::fs::create_dir_all(&sandbox).unwrap();
    let zip_path = dir.join("Test Game.zip");
    {
        let mut w = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        let o: zip::write::SimpleFileOptions = Default::default();
        for (n, d) in [
            ("game.exe", &b"MZ fake exe"[..]),
            ("bin/tool.exe", b"MZ tool"),
            ("data/save.cfg", b"volume=5"),
        ] {
            w.start_file(n, o).unwrap();
            w.write_all(d).unwrap();
        }
        w.finish().unwrap();
    }
    let dest = dir.join("Test Game");
    let run = |args: &[&str]| {
        Command::new(EXE)
            .args(args)
            .env("RIVET_POSTINSTALL_SANDBOX", &sandbox)
            .output()
            .unwrap()
    };
    let _ = reg(&["delete", r"HKCU\Software\RivetSandbox", "/f"]);
    let o = run(&[
        d(&zip_path),
        "--dest",
        d(&dest),
        "--start-menu",
        "--desktop",
        "--add-to-path",
        "bin",
        "--uninstall-entry",
    ]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(sandbox.join("StartMenu/Test Game.lnk").exists(), "{t}");
    assert!(sandbox.join("Desktop/Test Game.lnk").exists(), "{t}");
    let entry = reg(&["query", r"HKCU\Software\RivetSandbox\Uninstall", "/s"]);
    assert!(
        entry.contains("Test Game") && entry.contains("uninstall.exe"),
        "{entry}"
    );
    let path = reg(&[
        "query",
        r"HKCU\Software\RivetSandbox\Environment",
        "/v",
        "Path",
    ]);
    assert!(
        path.to_lowercase()
            .contains(&dest.join("bin").display().to_string().to_lowercase()),
        "{path}"
    );
    let record = dest.join(".rivet").join("install.txt");
    assert!(record.exists());

    // The user changes a file: uninstalling keeps it.
    std::thread::sleep(Duration::from_millis(1100));
    std::fs::write(dest.join("data/save.cfg"), b"volume=9").unwrap();
    let un = dest.join(".rivet").join("uninstall.exe");
    let o = Command::new(&un)
        .args(["--uninstall", d(&record), "--quiet"])
        .env("RIVET_POSTINSTALL_SANDBOX", &sandbox)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    // The uninstaller hands over to a copy in %TEMP% and returns at once.
    let t0 = Instant::now();
    while dest.join("game.exe").exists() || un.exists() {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "uninstall didn't finish"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !dest.join("bin").exists(),
        "empty folders created by the install are removed"
    );
    assert_eq!(
        std::fs::read(dest.join("data/save.cfg")).unwrap(),
        b"volume=9",
        "changed file kept"
    );
    assert!(!sandbox.join("StartMenu/Test Game.lnk").exists());
    assert!(!sandbox.join("Desktop/Test Game.lnk").exists());
    assert!(!reg(&["query", r"HKCU\Software\RivetSandbox\Uninstall", "/s"]).contains("Test Game"));
    let path = reg(&[
        "query",
        r"HKCU\Software\RivetSandbox\Environment",
        "/v",
        "Path",
    ]);
    assert!(
        !path
            .to_lowercase()
            .contains(&dest.join("bin").display().to_string().to_lowercase()),
        "{path}"
    );
    let _ = reg(&["delete", r"HKCU\Software\RivetSandbox", "/f"]);
}

#[test]
fn portable_refuses_changes_outside_the_folder() {
    let dir = tmpdir("portable");
    let o = cli(&[
        "https://example.com/x.zip",
        "--dest",
        d(&dir),
        "--portable",
        "--desktop",
    ]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    assert!(text(&o).contains("Portable mode"), "{}", text(&o));
    let o = cli(&[
        "https://example.com/x.zip",
        "--dest",
        d(&dir),
        "--portable",
        "--route",
        r"*.pak -> C:\Elsewhere",
    ]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
}

#[test]
fn run_after_install_starts_the_given_command() {
    use std::io::Write;
    let dir = tmpdir("run-after");
    std::fs::create_dir_all(&*dir).unwrap();
    let zip_path = dir.join("app.zip");
    {
        let mut w = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        w.start_file("readme.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(b"hi").unwrap();
        w.finish().unwrap();
    }
    let dest = dir.join("out");
    let o = cli(&[
        d(&zip_path),
        "--dest",
        d(&dest),
        "--portable",
        "--run",
        "copy readme.txt \"ran ok.txt\"",
    ]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("Started:"), "{}", text(&o));
    let t0 = Instant::now();
    while !dest.join("ran ok.txt").exists() {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "the command didn't run"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
