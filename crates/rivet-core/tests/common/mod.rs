#![allow(dead_code)]
//! Helpers shared by the integration tests.

use rivet_core::Control;
use rivet_core::download::{self, DownloadSpec, Outcome};
use rivet_core::hash::{Expected, HashAlgo, Hasher};
use rivet_core::progress::{Event, Progress};
use rivet_testserver::{Config, Content, Resource, TestServer};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rivet-seg-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

pub fn generated(len: u64, seed: u64) -> Content {
    Content::Generated { len, seed }
}

pub fn sha256_of(c: &Content) -> Expected {
    let mut h = Hasher::new(HashAlgo::Sha256);
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0;
    while off < c.len() {
        let n = (buf.len() as u64).min(c.len() - off) as usize;
        c.fill(off, &mut buf[..n]);
        h.update(&buf[..n]);
        off += n as u64;
    }
    Expected {
        algo: HashAlgo::Sha256,
        digest: h.finalize(),
    }
}

pub fn spec(url: &str, dir: &Path) -> DownloadSpec {
    let mut s = DownloadSpec::new(url, dir);
    s.retry_base_delay = Duration::from_millis(10);
    s.net.read_timeout = Duration::from_secs(3);
    s.net.connect_timeout = Duration::from_secs(2);
    s.checkpoint_interval = Duration::from_millis(100);
    s.buffer_size = 64 * 1024;
    s.min_split = 256 * 1024;
    s
}

pub fn server_with(path: &str, res: Resource) -> (TestServer, String) {
    let mut cfg = Config::default();
    cfg.resources.insert(path.into(), res);
    let s = TestServer::start(cfg).unwrap();
    let u = s.url(path);
    (s, u)
}

pub struct Run {
    pub result: rivet_core::Result<Outcome>,
    pub events: Vec<Event>,
    pub elapsed: Duration,
}

impl Run {
    pub fn infos(&self) -> Vec<String> {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::Info(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }
}

pub fn run_with(spec: &DownloadSpec, control: &Control, progress: &Progress) -> Run {
    let events = Mutex::new(Vec::new());
    let t = std::time::Instant::now();
    let result = download::download(spec, progress, control, &|e| events.lock().unwrap().push(e));
    Run {
        result,
        events: events.into_inner().unwrap(),
        elapsed: t.elapsed(),
    }
}

pub fn run(spec: &DownloadSpec) -> Run {
    run_with(spec, &Control::new(), &Progress::default())
}

/// Run a download and call `at` once `bytes` are on disk (on another thread).
pub fn run_and_then(
    spec: &DownloadSpec,
    bytes: u64,
    at: impl FnOnce(&Control) + Send + 'static,
) -> Run {
    let control = Arc::new(Control::new());
    let progress = Arc::new(Progress::default());
    let (c2, p2) = (control.clone(), progress.clone());
    let watcher = std::thread::spawn(move || {
        while p2.written.load(Relaxed) < bytes && p2.stage() != rivet_core::progress::Stage::Done {
            std::thread::sleep(Duration::from_millis(5));
        }
        at(&c2);
    });
    let r = run_with(spec, &control, &progress);
    watcher.join().unwrap();
    r
}

pub fn read_matches(path: &Path, c: &Content) -> bool {
    let got = std::fs::read(path).unwrap();
    got.len() as u64 == c.len() && got == c.to_vec()
}
