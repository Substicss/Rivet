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

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rivet-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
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

#[test]
fn dry_run_writes_nothing() {
    let (_srv, url) = server(Content::Generated { len: 1000, seed: 1 });
    let dir = tmpdir("dry").join("sub");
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
