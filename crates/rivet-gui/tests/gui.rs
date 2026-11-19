//! End-to-end tests of rivet.exe: real windows, driven with `--start
//! --exit-when-done` (the window opens without taking the keyboard focus).
//! Snapshots land in the test's temp folder for a visual check.
#![cfg(windows)]

use rivet_testserver::{Config, Content, Resource, TestServer};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_rivet");

/// A temp folder for one test, deleted when the test passes.
fn tmpdir(name: &str) -> rivet_testserver::TempDir {
    let d = rivet_testserver::TempDir::new(&format!("gui-{name}"));
    std::fs::create_dir_all(&*d).unwrap();
    d
}

fn d(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// Run rivet.exe with `args`; kill it after `limit`. Returns the exit code.
fn gui(args: &[&str], limit: Duration) -> i32 {
    let mut c = Command::new(EXE)
        .args(args)
        .spawn()
        .expect("start rivet.exe");
    let t0 = Instant::now();
    loop {
        if let Some(s) = c.try_wait().unwrap() {
            return s.code().unwrap_or(-1);
        }
        if t0.elapsed() > limit {
            let _ = c.kill();
            panic!("rivet.exe didn't finish within {limit:?} ({args:?})");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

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

/// A zip with `n` small files in folders plus two bigger ones.
fn make_zip(path: &Path, n: usize) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    for i in 0..n {
        files.push((
            format!("app/data/{:02}/f{i}.bin", i % 17),
            data(500 + i % 3000, i as u64),
        ));
    }
    files.push(("app/big1.pak".into(), data(3 << 20, 900)));
    files.push(("app/docs/readme.txt".into(), b"hello".to_vec()));
    let mut w = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let o: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in &files {
        w.start_file(name.as_str(), o).unwrap();
        w.write_all(bytes).unwrap();
    }
    w.finish().unwrap();
    files
}

fn bmp_ok(p: &Path) {
    let b = std::fs::read(p).unwrap_or_else(|e| panic!("snapshot {}: {e}", p.display()));
    assert!(
        b.len() > 54 + 4 * 600 * 300 && &b[..2] == b"BM",
        "{} is not a window capture",
        p.display()
    );
}

#[test]
fn installs_a_local_archive_and_shows_the_report() {
    let dir = tmpdir("local");
    let zip = dir.join("pack.zip");
    let files = make_zip(&zip, 1500);
    let dest = dir.join("out");
    let snap = dir.join("done.bmp");
    let code = gui(
        &[
            d(&zip),
            "--dest",
            d(&dest),
            "--start",
            "--exit-when-done",
            "--details",
            "--theme",
            "dark",
            "--snapshot",
            d(&snap),
            "--snapshot-when",
            "done",
        ],
        Duration::from_secs(60),
    );
    assert_eq!(code, 0);
    for (name, bytes) in files.iter().step_by(97) {
        assert_eq!(&std::fs::read(dest.join(name)).unwrap(), bytes, "{name}");
    }
    bmp_ok(&snap);
    println!("snapshot: {}", snap.display());
}

#[test]
fn downloads_and_extracts_over_http() {
    let dir = tmpdir("http");
    let zip = dir.join("served.zip");
    let files = make_zip(&zip, 300);
    let mut cfg = Config::default();
    cfg.resources.insert(
        "/game.zip".into(),
        Resource::new(Content::Bytes(std::fs::read(&zip).unwrap().into())),
    );
    // Slow enough to catch the window mid-job.
    cfg.faults.throttle_bps = Some(160 << 10);
    let srv = TestServer::start(cfg).unwrap();
    let dest = dir.join("game");
    let snap = dir.join("running.bmp");
    let code = gui(
        &[
            &srv.url("/game.zip"),
            "--dest",
            d(&dest),
            "--start",
            "--exit-when-done",
            "--details",
            "--limits",
            "--theme",
            "light",
            "--snapshot",
            d(&snap),
            "--snapshot-when",
            "running",
        ],
        Duration::from_secs(90),
    );
    assert_eq!(code, 0);
    let (name, bytes) = &files[files.len() - 2];
    assert_eq!(&std::fs::read(dest.join(name)).unwrap(), bytes);
    assert!(!dest.join(".rivet").exists());
    bmp_ok(&snap);
    println!("snapshot: {}", snap.display());
}

#[test]
fn saves_a_plain_file() {
    let dir = tmpdir("raw");
    let body = data(5 << 20, 7);
    let mut cfg = Config::default();
    cfg.resources.insert(
        "/disk.img".into(),
        Resource::new(Content::Bytes(body.clone().into())),
    );
    let srv = TestServer::start(cfg).unwrap();
    let code = gui(
        &[
            &srv.url("/disk.img"),
            "--dest",
            d(&dir),
            "--start",
            "--exit-when-done",
        ],
        Duration::from_secs(60),
    );
    assert_eq!(code, 0);
    assert_eq!(std::fs::read(dir.join("disk.img")).unwrap(), body);
}

#[test]
fn errors_exit_with_the_cli_codes() {
    let dir = tmpdir("err");
    let code = gui(
        &[
            d(&dir.join("missing.zip")),
            "--dest",
            d(&dir),
            "--start",
            "--exit-when-done",
        ],
        Duration::from_secs(30),
    );
    assert_eq!(code, 2, "usage error");
    // An existing file with the default overwrite policy (stop).
    let zip = dir.join("p.zip");
    make_zip(&zip, 3);
    let dest = dir.join("o");
    assert_eq!(
        gui(
            &[d(&zip), "--dest", d(&dest), "--start", "--exit-when-done"],
            Duration::from_secs(30)
        ),
        0
    );
    assert_eq!(
        gui(
            &[d(&zip), "--dest", d(&dest), "--start", "--exit-when-done"],
            Duration::from_secs(30)
        ),
        6,
        "target exists"
    );
}

#[test]
fn starts_fast_and_idles_small() {
    let dir = tmpdir("probe");
    let probe = dir.join("probe.txt");
    let mut c = Command::new(EXE)
        .args(["--exit-when-done", "--theme", "light"])
        .env("RIVET_GUI_PROBE", &probe)
        .spawn()
        .unwrap();
    let t0 = Instant::now();
    while !probe.exists() && t0.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(100));
    let _ = c.kill();
    let _ = c.wait();
    let text = std::fs::read_to_string(&probe).expect("probe written");
    println!("{text}");
    let val = |k: &str| -> f64 {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .unwrap()
            .parse()
            .unwrap()
    };
    // Generous bounds: debug builds and loaded CI machines are slower. The
    // release numbers are what README reports.
    assert!(val("first_paint_ms") < 2000.0, "{text}");
    assert!(val("working_set") < 60.0 * 1048576.0, "{text}");
}

#[test]
fn a_preset_sets_routes_and_options() {
    let dir = tmpdir("preset");
    let zip = dir.join("p.zip");
    make_zip(&zip, 5);
    let dest = dir.join("out");
    let paks = dir.join("paks");
    let preset = dir.join("t.rivet.toml");
    std::fs::write(
        &preset,
        format!(
            "routes = ['*.pak -> {}']\nexclude = ['app/docs/**']\noverwrite = 'replace'\nprofile = 'quiet'\n",
            paks.display()
        ),
    )
    .unwrap();
    let code = gui(
        &[
            d(&zip),
            "--dest",
            d(&dest),
            "--preset",
            d(&preset),
            "--start",
            "--exit-when-done",
        ],
        Duration::from_secs(60),
    );
    assert_eq!(code, 0);
    // Name patterns keep the folder path under the target.
    assert!(paks.join("app/big1.pak").exists(), "routed by the preset");
    assert!(!dest.join("app/big1.pak").exists());
    assert!(
        !dest.join("app/docs/readme.txt").exists(),
        "excluded by the preset"
    );
    assert!(dest.join("app/data/00/f0.bin").exists());
}

#[test]
fn a_queue_runs_in_order_then_the_after_action() {
    let dir = tmpdir("queue");
    let (z1, z2) = (dir.join("one.zip"), dir.join("two.zip"));
    make_zip(&z1, 4);
    make_zip(&z2, 7); // overlaps the first: replaced by the preset's policy
    let list = dir.join("q.txt");
    std::fs::write(
        &list,
        format!("{}\n# comment\n{}\n", z1.display(), z2.display()),
    )
    .unwrap();
    let preset = dir.join("r.rivet.toml");
    std::fs::write(&preset, "overwrite = 'replace'\n").unwrap();
    let dest = dir.join("out");
    let snap = dir.join("queue.bmp");
    let mut c = Command::new(EXE)
        .args([
            "--queue",
            d(&list),
            "--dest",
            d(&dest),
            "--preset",
            d(&preset),
        ])
        .args([
            "--start",
            "--exit-when-done",
            "--then",
            "shutdown",
            "--tab",
            "queue",
            "--snapshot",
            d(&snap),
            "--snapshot-when",
            "done",
        ])
        .env("RIVET_POWER_DRY_RUN", "1")
        .spawn()
        .unwrap();
    let t0 = Instant::now();
    let code = loop {
        if let Some(s) = c.try_wait().unwrap() {
            break s.code().unwrap_or(-1);
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "queue didn't finish"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(code, 0);
    assert!(dest.join("app/data/06/f6.bin").exists(), "second job ran");
    bmp_ok(&snap);
    println!("snapshot: {}", snap.display());
}

#[test]
fn verify_and_repair_from_the_app() {
    let dir = tmpdir("check");
    let zip = dir.join("p.zip");
    let files = make_zip(&zip, 20);
    let dest = dir.join("out");
    let run = |extra: &[&str]| {
        let mut a = vec![d(&zip), "--dest", d(&dest), "--start", "--exit-when-done"];
        a.extend_from_slice(extra);
        gui(&a, Duration::from_secs(60))
    };
    assert_eq!(run(&[]), 0);
    std::fs::remove_file(dest.join(&files[3].0)).unwrap();
    std::fs::write(dest.join(&files[5].0), b"damaged").unwrap();
    assert_eq!(run(&["--verify"]), 5, "verify reports problems");
    assert!(!dest.join(&files[3].0).exists(), "verify changes nothing");
    assert_eq!(run(&["--repair"]), 0);
    for (n, b) in &files {
        assert_eq!(&std::fs::read(dest.join(n)).unwrap(), b, "{n}");
    }
    assert_eq!(run(&["--verify"]), 0, "clean after repair");
}

#[test]
fn post_install_from_the_app_then_uninstall() {
    let dir = tmpdir("post");
    let sandbox = dir.join("sandbox");
    std::fs::create_dir_all(&sandbox).unwrap();
    let zip = dir.join("Demo.zip");
    make_zip(&zip, 3);
    let dest = dir.join("Demo");
    let reg = |args: &[&str]| {
        String::from_utf8_lossy(&Command::new("reg.exe").args(args).output().unwrap().stdout)
            .to_string()
    };
    let key = r"HKCU\Software\RivetSandbox";
    let _ = reg(&["delete", key, "/f"]);
    let mut c = Command::new(EXE)
        .args([
            d(&zip),
            "--dest",
            d(&dest),
            "--start-menu",
            "--uninstall-entry",
            "--name",
            "Demo App",
            "--shortcut-target",
            "app/big1.pak",
            "--start",
            "--exit-when-done",
        ])
        .env("RIVET_POSTINSTALL_SANDBOX", &sandbox)
        .spawn()
        .unwrap();
    assert_eq!(c.wait().unwrap().code(), Some(0));
    assert!(sandbox.join("StartMenu/Demo App.lnk").exists());
    assert!(reg(&["query", &format!(r"{key}\Uninstall"), "/s"]).contains("Demo App"));
    let record = dest.join(".rivet/install.txt");
    let un = dest.join(".rivet/uninstall.exe");
    let status = Command::new(&un)
        .args(["--uninstall", d(&record), "--quiet"])
        .env("RIVET_POSTINSTALL_SANDBOX", &sandbox)
        .status()
        .unwrap();
    assert!(status.success());
    let t0 = Instant::now();
    while dest.exists() {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "uninstall didn't finish"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!sandbox.join("StartMenu/Demo App.lnk").exists());
    assert!(!reg(&["query", &format!(r"{key}\Uninstall"), "/s"]).contains("Demo App"));
    let _ = reg(&["delete", key, "/f"]);
}

/// Kills the app if the test fails first (a paused job would wait forever).
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn an_automatic_rule_pauses_the_app_until_it_lets_go() {
    let dir = tmpdir("auto");
    let body = data(3 << 20, 11);
    let mut cfg = Config::default();
    cfg.resources.insert(
        "/big.bin".into(),
        Resource::new(Content::Bytes(body.clone().into())),
    );
    let srv = TestServer::start(cfg).unwrap();
    // Automatic rules read this file instead of the system.
    let fake = dir.join("signals.txt");
    std::fs::write(&fake, "battery=1\n").unwrap();
    let out = dir.join("out");
    let shot = dir.join("paused.bmp");
    let c = Command::new(EXE)
        .args([
            &srv.url("/big.bin"),
            "--dest",
            d(&out),
            "--start",
            "--exit-when-done",
            "--auto",
            "battery=pause",
            "--snapshot",
            d(&shot),
            "--snapshot-when",
            "running",
        ])
        .env("RIVET_AUTO_FAKE", &fake)
        .spawn()
        .expect("start rivet.exe");
    let mut c = KillOnDrop(c);
    // Rules apply before the first request; wait for it (slow machines).
    let t0 = Instant::now();
    while srv.log().is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(30), "no request arrived");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(2000));
    assert!(c.0.try_wait().unwrap().is_none(), "finished while paused");
    assert!(!out.join("big.bin").exists());
    bmp_ok(&shot);
    std::fs::write(&fake, "battery=0\n").unwrap();
    let t0 = Instant::now();
    let code = loop {
        if let Some(s) = c.0.try_wait().unwrap() {
            break s.code().unwrap_or(-1);
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "didn't resume");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(code, 0);
    assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), body);
}

#[test]
fn a_job_runs_through_the_elevated_helper() {
    // The real helper path (job file, hash, pipes, progress relayed back),
    // started without UAC.
    let dir = tmpdir("helper");
    let zip = dir.join("app.zip");
    let files = make_zip(&zip, 40);
    let out = dir.join("out");
    let c = Command::new(EXE)
        .args([d(&zip), "--dest", d(&out), "--start", "--exit-when-done"])
        .env("RIVET_FORCE_HELPER", "1")
        .env("RIVET_ELEVATE_NO_UAC", "1")
        .env("RIVET_JOBS_DIR", dir.join("jobs"))
        .spawn()
        .expect("start rivet.exe");
    let mut c = KillOnDrop(c);
    let t0 = Instant::now();
    let code = loop {
        if let Some(s) = c.0.try_wait().unwrap() {
            break s.code().unwrap_or(-1);
        }
        assert!(t0.elapsed() < Duration::from_secs(60), "didn't finish");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(code, 0);
    for (n, data) in &files {
        assert_eq!(&std::fs::read(out.join(n)).unwrap(), data, "{n}");
    }
}
