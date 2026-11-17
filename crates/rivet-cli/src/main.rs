//! rivet-cli: console front-end for the Rivet engine.

use rivet_core::download::{self, DownloadSpec, Overwrite, Plan, human};
use rivet_core::hash::{Expected, HashAlgo, to_hex};
use rivet_core::progress::{Event, Progress, Stage};
use rivet_core::{Control, ErrorKind};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const USAGE: &str = "\
rivet-cli: fast, resumable downloads straight to their destination

USAGE:
    rivet-cli [OPTIONS] <URL> [--dest <DIR>]

OPTIONS:
    -u, --url <URL>            Link to download (http:// or https://)
    -d, --dest <DIR>           Destination folder [default: current folder]
    -o, --out <NAME>           Output file name [default: from server / link]
    -m, --mirror <URL>         Another source for the same file (repeatable)
    -c, --connections <N>      Max parallel connections, 1-16 [default: 8]
        --min-split <KIB>      Smallest range handed to a new connection [default: 1024]
        --sha256 <HEX>         Verify SHA-256 while downloading
        --blake3 <HEX>         Verify BLAKE3 while downloading
        --crc32 <HEX>          Verify CRC32 while downloading
        --overwrite <POLICY>   fail | skip | replace   [default: fail]
        --no-resume            Discard partial data from an earlier attempt
    -n, --dry-run              Show the plan (host, size, target, free space); write nothing
    -s, --silent               No output except errors; use the exit code
        --stats                Print time and the app's own peak RAM at the end
        --retries <N>          Consecutive retries before giving up [default: 8]
        --connect-timeout <S>  Seconds [default: 15]
        --read-timeout <S>     Seconds without data before reconnecting [default: 30]
        --buffers <N>          In-flight buffers (RAM cap = N x buffer size) [default: 16]
        --buffer-size <KIB>    Buffer size in KiB [default: 1024]
        --recv-buffer <KIB>    Force SO_RCVBUF (disables Windows auto-tuning)
    -h, --help                 Show this help
    -V, --version              Show version

Ctrl+C stops and keeps the partial download; run the same command again to resume.

EXIT CODES:
    0 ok (or skipped)   2 usage   3 network/server/TLS   4 disk / not enough space
    5 hash mismatch     6 target exists   130 stopped by user   1 other
";

struct Args {
    spec: DownloadSpec,
    dry_run: bool,
    silent: bool,
    stats: bool,
}

fn parse_args() -> Result<Option<Args>, String> {
    use lexopt::prelude::*;
    let mut p = lexopt::Parser::from_env();
    let mut url: Option<String> = None;
    let mut dest: Option<PathBuf> = None;
    let mut spec = DownloadSpec::new("", "");
    let (mut dry_run, mut silent, mut stats) = (false, false, false);
    let mut expected: Option<Expected> = None;
    fn val(p: &mut lexopt::Parser) -> Result<String, String> {
        p.value()
            .map_err(|e| e.to_string())?
            .into_string()
            .map_err(|_| "argument is not valid Unicode".to_string())
    }
    fn n<T: std::str::FromStr>(p: &mut lexopt::Parser, what: &str) -> Result<T, String> {
        let v = val(p)?;
        v.parse()
            .map_err(|_| format!("invalid value \"{v}\" for {what}"))
    }
    while let Some(arg) = p.next().map_err(|e| e.to_string())? {
        match arg {
            Short('h') | Long("help") => {
                print!("{USAGE}");
                return Ok(None);
            }
            Short('V') | Long("version") => {
                println!("rivet-cli {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            Short('u') | Long("url") => url = Some(val(&mut p)?),
            Value(v) if url.is_none() => {
                url = Some(v.into_string().map_err(|_| "URL is not valid Unicode")?)
            }
            Short('d') | Long("dest") => dest = Some(PathBuf::from(val(&mut p)?)),
            Short('o') | Long("out") => spec.file_name = Some(val(&mut p)?),
            Short('m') | Long("mirror") => spec.mirrors.push(val(&mut p)?),
            Short('c') | Long("connections") => {
                let c: u32 = n(&mut p, "--connections")?;
                if !(1..=download::MAX_CONNECTIONS).contains(&c) {
                    return Err(format!(
                        "--connections must be between 1 and {}",
                        download::MAX_CONNECTIONS
                    ));
                }
                spec.max_connections = c;
                spec.initial_connections = spec.initial_connections.min(c);
            }
            Long("min-split") => spec.min_split = n::<u64>(&mut p, "--min-split")? * 1024,
            Long(a @ ("sha256" | "blake3" | "crc32")) => {
                let algo = match a {
                    "sha256" => HashAlgo::Sha256,
                    "blake3" => HashAlgo::Blake3,
                    _ => HashAlgo::Crc32,
                };
                if expected.is_some() {
                    return Err("give only one of --sha256, --blake3, --crc32".into());
                }
                expected = Some(Expected::parse(algo, &val(&mut p)?)?);
            }
            Long("overwrite") => {
                spec.overwrite = match val(&mut p)?.as_str() {
                    "fail" => Overwrite::Fail,
                    "skip" => Overwrite::Skip,
                    "replace" => Overwrite::Replace,
                    o => {
                        return Err(format!(
                            "--overwrite must be fail, skip or replace (got \"{o}\")"
                        ));
                    }
                }
            }
            Long("no-resume") => spec.resume = false,
            Short('n') | Long("dry-run") => dry_run = true,
            Short('s') | Long("silent") => silent = true,
            Long("stats") => stats = true,
            Long("retries") => spec.max_retries = n(&mut p, "--retries")?,
            Long("connect-timeout") => {
                spec.net.connect_timeout = Duration::from_secs_f64(n(&mut p, "--connect-timeout")?)
            }
            Long("read-timeout") => {
                spec.net.read_timeout = Duration::from_secs_f64(n(&mut p, "--read-timeout")?)
            }
            Long("buffers") => spec.buffers = n(&mut p, "--buffers")?,
            Long("buffer-size") => spec.buffer_size = n::<usize>(&mut p, "--buffer-size")? * 1024,
            Long("recv-buffer") => {
                spec.net.recv_buffer = Some(n::<usize>(&mut p, "--recv-buffer")? * 1024)
            }
            other => return Err(other.unexpected().to_string()),
        }
    }
    let url = url.ok_or("no link given. Usage: rivet-cli <URL> --dest <DIR>  (see --help)")?;
    spec.url = url;
    spec.dest_dir = dest.unwrap_or_else(|| PathBuf::from("."));
    spec.expected = expected;
    if spec.buffer_size == 0 || spec.buffers < 2 {
        return Err("--buffers must be at least 2 and --buffer-size at least 4".into());
    }
    if spec.net.read_timeout.is_zero() || spec.net.connect_timeout.is_zero() {
        return Err("timeouts must be greater than zero".into());
    }
    Ok(Some(Args {
        spec,
        dry_run,
        silent,
        stats,
    }))
}

static CONTROL: OnceLock<Arc<Control>> = OnceLock::new();

fn on_ctrl_c() {
    if let Some(c) = CONTROL.get() {
        c.interrupt();
    }
}

fn exit_code(kind: ErrorKind) -> u8 {
    match kind {
        ErrorKind::Usage => 2,
        ErrorKind::Network | ErrorKind::Http | ErrorKind::Tls | ErrorKind::Changed => 3,
        ErrorKind::Disk | ErrorKind::DiskFull => 4,
        ErrorKind::Integrity => 5,
        ErrorKind::Exists => 6,
        ErrorKind::Interrupted | ErrorKind::Cancelled => 130,
    }
}

/// stderr output shared by the progress line and event messages.
struct Out {
    tty: bool,
    silent: bool,
    lock: Mutex<usize>, // length of the progress line currently shown
}

impl Out {
    fn line(&self, msg: &str) {
        if self.silent {
            return;
        }
        let mut shown = self.lock.lock().unwrap();
        let mut e = std::io::stderr().lock();
        if self.tty && *shown > 0 {
            let _ = write!(e, "\r{:width$}\r", "", width = *shown);
            *shown = 0;
        }
        let _ = writeln!(e, "{msg}");
    }
    fn progress(&self, msg: &str) {
        if self.silent {
            return;
        }
        let mut shown = self.lock.lock().unwrap();
        let mut e = std::io::stderr().lock();
        if self.tty {
            let pad = shown.saturating_sub(msg.len());
            let _ = write!(e, "\r{msg}{:pad$}", "");
            *shown = msg.len();
        } else {
            let _ = writeln!(e, "{msg}");
        }
        let _ = e.flush();
    }
    fn end_progress(&self) {
        let mut shown = self.lock.lock().unwrap();
        if self.tty && *shown > 0 && !self.silent {
            let _ = writeln!(std::io::stderr());
        }
        *shown = 0;
    }
}

fn fmt_eta(secs: f64) -> String {
    if !secs.is_finite() || secs > 99.0 * 3600.0 {
        return "--:--".into();
    }
    let s = secs.round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn print_plan(p: &Plan, overwrite: Overwrite) {
    let yes_no = |b| if b { "yes" } else { "no" };
    println!("Plan (dry run: nothing was written)");
    println!("  Source      {}", p.url);
    println!("  Host(s)     {}", p.hosts.join("  ->  "));
    if p.final_url != p.url {
        println!("  Final URL   {}", p.final_url);
    }
    println!(
        "  Secure      {}",
        if p.tls {
            "HTTPS, certificate verified by Windows"
        } else {
            "NO: plain HTTP"
        }
    );
    match p.total {
        Some(t) => println!("  Size        {} ({t} bytes)", human(t)),
        None => println!("  Size        unknown (server didn't say)"),
    }
    println!(
        "  Resumable   {}",
        if p.resumable {
            "yes".to_string()
        } else {
            format!("no (ranges: {})", yes_no(p.ranges))
        }
    );
    let exists = if p.exists {
        match overwrite {
            Overwrite::Fail => "  [EXISTS: will stop; use --overwrite]",
            Overwrite::Skip => "  [exists: will skip]",
            Overwrite::Replace => "  [exists: will replace]",
        }
    } else {
        ""
    };
    println!("  Save as     {}{exists}", p.dest_path.display());
    println!(
        "  Connections {}",
        if p.max_connections > 1 {
            format!("up to {} in parallel", p.max_connections)
        } else {
            "1 (server doesn't support parallel ranges, or file is small)".to_string()
        }
    );
    for m in &p.mirrors {
        println!(
            "  Mirror      {}  [{}: {}]",
            m.url,
            if m.usable { "ok" } else { "NOT USED" },
            m.note
        );
    }
    if p.resume_from > 0 {
        println!(
            "  Partial     {} already downloaded; will resume",
            human(p.resume_from)
        );
    }
    match (p.free_space, p.fits()) {
        (Some(f), Some(true)) => println!("  Free space  {} (fits)", human(f)),
        (Some(f), Some(false)) => println!("  Free space  {} (NOT ENOUGH)", human(f)),
        (Some(f), None) => println!("  Free space  {}", human(f)),
        _ => println!("  Free space  unknown"),
    }
}

fn main() -> ExitCode {
    let t0 = Instant::now();
    let args = match parse_args() {
        Ok(Some(a)) => a,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let control = CONTROL.get_or_init(|| Arc::new(Control::new())).clone();
    rivet_platform::process::on_console_interrupt(on_ctrl_c);
    let out = Out {
        tty: std::io::stderr().is_terminal(),
        silent: args.silent,
        lock: Mutex::new(0),
    };

    if args.dry_run {
        return match download::plan(&args.spec, &control) {
            Ok(p) => {
                print_plan(&p, args.spec.overwrite);
                if p.fits() == Some(false) {
                    ExitCode::from(4)
                } else {
                    ExitCode::SUCCESS
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(exit_code(e.kind))
            }
        };
    }

    out.line(&format!("Source: {}", args.spec.url));
    let progress = Progress::default();
    let done = AtomicBool::new(false);
    let on_event = |e: Event| match e {
        Event::Host {
            host,
            tls,
            redirect,
        } => {
            let how = if tls {
                "HTTPS"
            } else {
                "plain HTTP, not encrypted"
            };
            if redirect {
                out.line(&format!("  redirected to {host} ({how})"));
            } else {
                out.line(&format!("  host: {host} ({how})"));
            }
        }
        Event::Resumed { from } => out.line(&format!("  resuming at {}", human(from))),
        Event::Restarted { reason } => out.line(&format!("  starting over: {reason}")),
        Event::Retry {
            attempt,
            delay_ms,
            reason,
        } => out.line(&format!(
            "  retry {attempt} in {:.1}s: {reason}",
            delay_ms as f64 / 1000.0
        )),
        Event::Info(s) => out.line(&format!("  {s}")),
    };

    let result = std::thread::scope(|s| {
        if !args.silent {
            s.spawn(|| {
                let interval = if out.tty {
                    Duration::from_millis(200)
                } else {
                    Duration::from_secs(5)
                };
                let mut last = (Instant::now(), 0u64);
                let mut rate = 0.0f64;
                while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    let now = Instant::now();
                    if now - last.0 < interval {
                        continue;
                    }
                    let snap = progress.snapshot();
                    let dt = (now - last.0).as_secs_f64();
                    let inst = (snap.received.saturating_sub(last.1)) as f64 / dt;
                    rate = if rate == 0.0 {
                        inst
                    } else {
                        rate * 0.7 + inst * 0.3
                    };
                    last = (now, snap.received);
                    if !matches!(snap.stage, Stage::Downloading | Stage::Retrying) {
                        continue;
                    }
                    let line = match snap.total {
                        Some(t) if t > 0 => {
                            let eta = (t - snap.written.min(t)) as f64 / rate.max(1.0);
                            format!(
                                "  {:5.1}%  {} / {}  {}/s  ETA {}  [{} conn]",
                                snap.written as f64 * 100.0 / t as f64,
                                human(snap.written),
                                human(t),
                                human(rate as u64),
                                fmt_eta(eta),
                                snap.connections
                            )
                        }
                        _ => format!("  {}  {}/s", human(snap.written), human(rate as u64)),
                    };
                    out.progress(&line);
                }
            });
        }
        let r = download::download(&args.spec, &progress, &control, &on_event);
        done.store(true, Ordering::Relaxed);
        r
    });
    out.end_progress();

    let code = match result {
        Ok(o) if o.skipped => {
            if !args.silent {
                println!("Skipped: {} already exists", o.path.display());
            }
            ExitCode::SUCCESS
        }
        Ok(o) => {
            if !args.silent {
                let secs = o.elapsed.as_secs_f64().max(1e-6);
                let fresh = o.bytes - o.resumed_from;
                println!(
                    "Saved {} ({}) in {:.2}s, avg {}/s, up to {} connection{}{}",
                    o.path.display(),
                    human(o.bytes),
                    secs,
                    human((fresh as f64 / secs) as u64),
                    o.peak_connections,
                    if o.peak_connections == 1 { "" } else { "s" },
                    if o.resumed_from > 0 {
                        format!(" (resumed; {} this run)", human(fresh))
                    } else {
                        String::new()
                    }
                );
                if let Some((algo, d)) = &o.digest {
                    println!("{} OK: {}", algo.name(), to_hex(d));
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(exit_code(e.kind))
        }
    };
    if args.stats {
        let m = rivet_platform::process::memory_stats();
        eprintln!(
            "stats: wall {:.3}s, peak working set {}, peak private {}",
            t0.elapsed().as_secs_f64(),
            human(m.peak_working_set),
            human(m.peak_private_bytes)
        );
    }
    code
}
