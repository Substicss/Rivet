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
    rivet-cli [OPTIONS] <ARCHIVE-FILE> --dest <DIR>     (extract a local archive)
    rivet-cli [OPTIONS] <FOLDER> --dest <DIR>           (install from a folder)
    rivet-cli [OPTIONS] <MAGNET | .torrent> --dest <DIR> (full build only)
    rivet-cli [OPTIONS] <SOURCE> <SOURCE>... --dest <DIR> (a queue: one after another)

OPTIONS:
    -u, --url <URL>            Link to download (http:// or https://)
    -d, --dest <DIR>           Destination folder [default: current folder]
    -o, --out <NAME>           Output file name [default: from server / link]
    -m, --mirror <URL>         Another source for the same file (repeatable)
    -c, --connections <N>      Max parallel connections, 1-16 [default: 8]
        --min-split <KIB>      Smallest range handed to a new connection [default: 1024]
    -x, --extract              Extract the download (default for .zip .tar.* .tgz .7z ...)
        --no-extract           Save archives as files instead of extracting
        --keep-archive         When extracting, also keep the archive file
    -r, --route \"PATS -> DIR\"  Send matching files elsewhere, e.g. \"*.pak;*.bik -> E:\\Data\"
                               (repeatable, first match wins; \"dir/**\" strips \"dir\")
    -i, --include <PATS>       Install only matching files (\"bin/**;*.dll\"; repeatable)
    -e, --exclude <PATS>       Don't install matching files (repeatable)
        --link                 Junction in --dest for each \"dir/**\" route (one folder view)
    -l, --list                 Show where every file would go (implies --dry-run)
        --preset <FILE>        Load routes, picks, options and limits (flags still win)
        --save-preset <FILE>   Save this command's settings as a preset (.rivet.toml)
        --queue <FILE>         Add sources from a file, one per line (# for comments)
        --then <ACTION>        sleep | shutdown after everything succeeded
                               (shut down waits 60 s; cancel with: shutdown /a)

AFTER INSTALL (all optional; nothing outside --dest unless asked):
        --start-menu           Start Menu shortcut      --desktop   Desktop shortcut
        --shortcut-target <P>  Program the shortcuts start (default: the only .exe)
        --name <NAME>          Name for shortcuts and Apps & Features
        --add-to-path <DIR>    Add a folder of the install to your PATH (repeatable)
        --uninstall-entry      Apps & Features entry, with an uninstaller
        --install-record       Write the install record (.rivet\\install.txt) only
        --portable             Write nothing outside the install folder
        --run <COMMAND>        Run this after a successful install (in --dest)
        --uninstall <RECORD>   Remove an install from its record (--quiet: no output)

TORRENTS (full build; --include/--exclude/--route pick and place the torrent's files):
        --no-dht               Don't use the DHT (only trackers and --peer)
        --no-trackers          Don't contact the torrent's trackers
        --no-web-seeds         Don't fetch from the torrent's web seeds (HTTP
                               mirrors it lists; by default files come from
                               them first and peers fill in the rest)
        --peer <HOST:PORT>     Connect to this peer too (repeatable)
        --listen-port <PORT>   Accept incoming peers (Windows may ask about the firewall)
        --seed                 Keep uploading after the download completes (until Ctrl+C)
        --seed-ratio <R>       Seed until uploaded = R x downloaded (implies --seed)
        --seed-time <MIN>      Seed for at most this many minutes (implies --seed)
        --limit-up <RATE>      Upload cap

LIMITS (sizes: 500K, 20M, 1.5G = bytes or bytes/s; all adjustable live):
    -p, --profile <NAME>       max | balanced | quiet | background   [default: balanced]
        --limit-down <RATE>    Total download cap
        --limit-conn <RATE>    Per-connection cap
        --limit-disk <RATE>    Disk write cap
        --cpu <PERCENT>        Hard CPU cap, % of the whole machine (Job Object)
        --threads <N>          Worker threads for decompression and writing
        --ram <SIZE>           Buffer memory budget (the pipeline adapts to it)
        --cores <LIST>         Only use these CPUs: 8-15, 0,2,4, or !0-1 (all but)
        --priority <P>         idle | low | normal | high
        --background           Windows background mode (low CPU, I/O, memory priority)
        --eco                  EcoQoS: prefer efficient cores and low clocks
        --io-low               Low I/O priority for every file written
    While running, type a command and Enter to change limits live:
        down 5M | up 1M | conn 1M | disk 20M | cpu 30 | ram 32M | connections 4 | off

AUTOMATIC (all off unless asked; the job resumes or speeds up again by itself):
        --auto <RULES>         React to: game (a fullscreen app or game in front),
                               battery, metered (connection), busy (other programs
                               load the CPU or the disk). Each = pause | quiet |
                               background, e.g. --auto game=pause,battery=quiet,busy
                               (a bare name pauses; --auto off clears a preset's)
        --game-apps <LIST>     Programs that count as games even windowed: a.exe,b.exe
        --busy-cpu <PERCENT>   \"busy\" = other programs use this much CPU [default: 80]
        --busy-disk <PERCENT>  ...or keep the destination disk this busy [default: 90]
        --cpu-target <PERCENT> Adaptive: keep total system CPU under this, using what
                               is left (e.g. 60)
        --schedule <ENTRY>     \"[days] HH:MM-HH:MM ACTION\", ACTION = pause, a profile,
                               and/or limits; first match wins (repeatable), e.g.
                               \"mon-fri 09:00-17:00 download=5M\"  \"22:00-07:00 max\"

ADMINISTRATOR RIGHTS (asked for only when needed, never at start):
    A destination you can't write to (e.g. under Program Files) is installed
    by an elevated helper: Windows asks first (UAC). It runs only this job.
        --defender-exclusion   Exclude the destination from Microsoft Defender
                               scanning during this install (much faster for
                               many small files; asks for administrator rights;
                               removed when the job ends)
        --remove-defender-exclusions
                               Remove exclusions an interrupted job left behind

OTHER:
        --window <MIB>         Streaming extraction read-ahead (RAM) [default: 16]
        --sha256 <HEX>         Verify SHA-256 while downloading
        --blake3 <HEX>         Verify BLAKE3 while downloading
        --crc32 <HEX>          Verify CRC32 while downloading
        --overwrite <POLICY>   fail | skip | replace | newer   [default: fail]
        --no-resume            Discard partial data from an earlier attempt
        --verify               Check an existing install against the source; write
                               nothing (exit 5 if files are missing or changed)
        --repair               Like --verify, then fix only the missing or changed
                               files (zips and torrents fetch just those)
    -n, --dry-run              Show the plan (host, size, target, free space); write nothing
    -s, --silent               No output except errors; use the exit code
        --stats                Print time and the app's own peak RAM at the end
        --retries <N>          Consecutive retries before giving up [default: 8]
        --connect-timeout <S>  Seconds [default: 15]
        --read-timeout <S>     Seconds without data before reconnecting [default: 30]
        --buffers <N>          In-flight buffers (RAM cap = N x buffer size) [default: 16]
        --buffer-size <KIB>    Buffer size in KiB [default: 1024]
        --recv-buffer <KIB>    Force SO_RCVBUF (disables Windows auto-tuning)
        --http2                Prefer HTTP/2 (otherwise used only when a server
                               turns HTTP/1.1 down)
    -h, --help                 Show this help
    -V, --version              Show version

Ctrl+C stops and keeps the partial download; run the same command again to resume.

EXIT CODES:
    0 ok (or skipped)   2 usage   3 network/server/TLS   4 disk / not enough space
    5 hash mismatch     6 target exists   130 stopped by user   1 other
";

#[derive(Clone, Copy, PartialEq)]
enum ExtractMode {
    Auto,
    Yes,
    No,
}

const ARCHIVE_EXT: [&str; 14] = [
    ".zip",
    ".iso",
    ".tar",
    ".tgz",
    ".tar.gz",
    ".txz",
    ".tar.xz",
    ".tzst",
    ".tar.zst",
    ".7z",
    ".tar.zstd",
    ".gz",
    ".xz",
    ".zst",
];

fn looks_like_archive(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ARCHIVE_EXT.iter().any(|e| n.ends_with(e))
}

/// Torrent-only settings (parsed in every build; used by the full one).
#[derive(Default, Clone)]
#[cfg_attr(not(feature = "torrent"), allow(dead_code))]
struct TorrentArgs {
    no_dht: bool,
    no_trackers: bool,
    no_web_seeds: bool,
    peers: Vec<std::net::SocketAddr>,
    listen_port: Option<u16>,
    seed: bool,
    seed_ratio: Option<f64>,
    seed_time: Option<Duration>,
}

#[derive(Clone)]
struct Args {
    spec: DownloadSpec,
    torrent: Option<TorrentArgs>,
    /// Every source, in order (more than one = a queue).
    sources: Vec<String>,
    /// Torrent settings, for queued torrent sources.
    ta: TorrentArgs,
    routed: bool,
    /// After the last job succeeds.
    then: rivet_platform::power::AfterJob,
    /// Post-install steps (shortcuts, PATH, Apps & Features...).
    post: rivet_core::install::PostInstall,
    /// Automatic rules (pause/slow down, schedules, CPU target).
    auto: rivet_core::auto::AutoRules,
    /// Exclude the destination from Defender scanning during the job.
    defender: bool,
    list: bool,
    profile: rivet_core::limits::Profile,
    extract: ExtractMode,
    dry_run: bool,
    silent: bool,
    stats: bool,
}

fn parse_args(argv: Vec<std::ffi::OsString>) -> Result<Option<Args>, String> {
    use lexopt::prelude::*;
    let mut p = lexopt::Parser::from_args(argv.clone());
    let mut skips: Vec<String> = Vec::new();
    let mut defender = false;
    let mut url: Option<String> = None;
    let mut sources: Vec<String> = Vec::new();
    let mut then = rivet_platform::power::AfterJob::Nothing;
    let mut post = rivet_core::install::PostInstall::default();
    let mut dest: Option<PathBuf>;
    let mut spec = DownloadSpec::new("", "");
    let (mut dry_run, mut silent, mut stats) = (false, false, false);
    let mut extract = ExtractMode::Auto;
    let (mut routes, mut includes, mut excludes) = (Vec::new(), Vec::new(), Vec::new());
    use rivet_core::limits::{Profile, parse_size};
    let mut profile = Profile::Balanced;
    type Override = Box<dyn Fn(&mut rivet_core::limits::LimitSettings)>;
    let mut ov: Vec<Override> = Vec::new();
    let mut explicit_conns: Option<u32> = None;
    let mut list = false;
    let mut expected: Option<Expected> = None;
    let mut ta = TorrentArgs::default();
    // A preset is the starting point; every flag on the command line wins.
    let mut save_preset: Option<PathBuf> = None;
    let preset = {
        let a = &argv;
        match a
            .iter()
            .position(|x| x == "--preset")
            .and_then(|i| a.get(i + 1))
        {
            Some(f) => {
                rivet_core::preset::load(std::path::Path::new(f)).map_err(|e| e.to_string())?
            }
            None => rivet_core::preset::Preset::default(),
        }
    };
    dest = preset.dest.clone();
    if let Some(o) = preset.overwrite {
        spec.overwrite = o;
    }
    match preset.extract {
        Some(true) => extract = ExtractMode::Yes,
        Some(false) => extract = ExtractMode::No,
        None => {}
    }
    spec.keep_archive = preset.keep_archive.unwrap_or(false);
    spec.link = preset.link.unwrap_or(false);
    routes.extend(preset.routes.iter().cloned());
    includes.extend(preset.include.iter().cloned());
    excludes.extend(preset.exclude.iter().cloned());
    if let Some(pr) = preset.profile {
        profile = pr;
    }
    {
        let lim = preset.limits.clone();
        ov.push(Box::new(move |s| lim.apply(s)));
    }
    post.start_menu = preset.start_menu.unwrap_or(false);
    post.desktop = preset.desktop.unwrap_or(false);
    post.shortcut_target = preset.shortcut.clone();
    post.path_dirs = preset.add_to_path.clone();
    post.uninstall_entry = preset.uninstall_entry.unwrap_or(false);
    post.portable = preset.portable.unwrap_or(false);
    let mut auto = preset.auto.clone();
    ta.no_dht = preset.dht == Some(false);
    ta.seed = preset.seed.unwrap_or(false) || preset.seed_ratio.is_some();
    ta.seed_ratio = preset.seed_ratio;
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
            Short('u') | Long("url") => sources.push(val(&mut p)?),
            Value(v) => sources.push(v.into_string().map_err(|_| "URL is not valid Unicode")?),
            Long("queue") => {
                let f = val(&mut p)?;
                let text = std::fs::read_to_string(&f)
                    .map_err(|e| format!("couldn't read the queue file {f}: {e}"))?;
                sources.extend(
                    text.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty() && !l.starts_with('#'))
                        .map(String::from),
                );
            }
            Long("name") => post.name = Some(val(&mut p)?),
            Long("start-menu") => post.start_menu = true,
            Long("desktop") => post.desktop = true,
            Long("shortcut-target") => post.shortcut_target = Some(val(&mut p)?),
            Long("add-to-path") => post.path_dirs.push(val(&mut p)?),
            Long("uninstall-entry") => post.uninstall_entry = true,
            Long("install-record") => post.record = true,
            Long("portable") => post.portable = true,
            Long("run") => post.run = Some(val(&mut p)?),
            Long("then") => {
                let v = val(&mut p)?;
                then = rivet_platform::power::AfterJob::parse(&v)
                    .ok_or(format!("--then must be sleep or shutdown (got \"{v}\")"))?;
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
                explicit_conns = Some(c);
            }
            Short('p') | Long("profile") => {
                let v = val(&mut p)?;
                profile = Profile::parse(&v).ok_or(format!(
                    "unknown profile \"{v}\" (max, balanced, quiet, background)"
                ))?;
            }
            Long("limit-down") => {
                let v = parse_size(&val(&mut p)?)?;
                ov.push(Box::new(move |s| s.download_bps = v));
            }
            Long("limit-up") => {
                let v = parse_size(&val(&mut p)?)?;
                ov.push(Box::new(move |s| s.upload_bps = v));
            }
            Long("no-dht") => ta.no_dht = true,
            Long("no-trackers") => ta.no_trackers = true,
            Long("no-web-seeds") => ta.no_web_seeds = true,
            Long("peer") => {
                use std::net::ToSocketAddrs;
                let v = val(&mut p)?;
                let a = v
                    .to_socket_addrs()
                    .map_err(|e| format!("--peer \"{v}\": {e} (expected HOST:PORT)"))?
                    .next()
                    .ok_or(format!("--peer \"{v}\": no address found"))?;
                ta.peers.push(a);
            }
            Long("listen-port") => ta.listen_port = Some(n(&mut p, "--listen-port")?),
            Long("seed") => ta.seed = true,
            Long("seed-ratio") => {
                let r: f64 = n(&mut p, "--seed-ratio")?;
                if r.is_nan() || r <= 0.0 {
                    return Err("--seed-ratio must be greater than 0".into());
                }
                ta.seed_ratio = Some(r);
                ta.seed = true;
            }
            Long("seed-time") => {
                let m: f64 = n(&mut p, "--seed-time")?;
                if m.is_nan() || m <= 0.0 {
                    return Err("--seed-time must be greater than 0 (minutes)".into());
                }
                ta.seed_time = Some(Duration::from_secs_f64(m * 60.0));
                ta.seed = true;
            }
            Long("limit-conn") => {
                let v = parse_size(&val(&mut p)?)?;
                ov.push(Box::new(move |s| s.per_connection_bps = v));
            }
            Long("limit-disk") => {
                let v = parse_size(&val(&mut p)?)?;
                ov.push(Box::new(move |s| s.disk_bps = v));
            }
            Long("ram") => {
                let v = parse_size(&val(&mut p)?)?;
                if v < 1 << 20 {
                    return Err("--ram must be at least 1M".into());
                }
                ov.push(Box::new(move |s| s.ram_bytes = v));
            }
            Long("auto") => {
                let v = val(&mut p)?;
                if v.eq_ignore_ascii_case("off") {
                    for t in rivet_core::auto::Trigger::ALL {
                        auto.set(t, rivet_core::auto::Reaction::Off);
                    }
                } else {
                    auto.parse_reactions(&v).map_err(|e| format!("--auto: {e}"))?;
                }
            }
            Long("game-apps") => auto.game_apps.extend(
                val(&mut p)?
                    .split([',', ';'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            ),
            Long(f @ ("busy-cpu" | "busy-disk" | "cpu-target")) => {
                let f = f.to_string();
                let v: u32 = n(&mut p, &format!("--{f}"))?;
                if v > 100 {
                    return Err(format!("--{f} is a percentage, 0-100"));
                }
                match f.as_str() {
                    "busy-cpu" => auto.busy_cpu = v,
                    "busy-disk" => auto.busy_disk = v,
                    _ => auto.cpu_target = v,
                }
            }
            Long("schedule") => {
                let v = val(&mut p)?;
                if v.eq_ignore_ascii_case("off") {
                    auto.schedule.clear();
                } else {
                    auto.schedule.push(rivet_core::auto::ScheduleEntry::parse(&v)?);
                }
            }
            Long("skip") => skips.push(val(&mut p)?.replace('\\', "/").to_lowercase()),
            Long("limits") => {
                let s = rivet_core::helper::parse_limits_text(&val(&mut p)?)?;
                ov.push(Box::new(move |x| *x = s.clone()));
            }
            Long("defender-exclusion") => defender = true,
            Long("http2") => spec.net.http2 = true,
            Long("cpu") => {
                let v: u32 = n(&mut p, "--cpu")?;
                if !(1..=100).contains(&v) {
                    return Err("--cpu must be 1-100 (% of the whole machine)".into());
                }
                ov.push(Box::new(move |s| s.cpu_percent = v));
            }
            Long("threads") => {
                let v: u32 = n(&mut p, "--threads")?;
                ov.push(Box::new(move |s| s.threads = v.max(1)));
            }
            Long("cores") => {
                let v = rivet_core::limits::parse_cores(&val(&mut p)?)?;
                ov.push(Box::new(move |s| s.cores = Some(v.clone())));
            }
            Long("priority") => {
                use rivet_platform::limits::Priority;
                let v = match val(&mut p)?.to_ascii_lowercase().as_str() {
                    "idle" => Priority::Idle,
                    "low" | "below" | "belownormal" => Priority::BelowNormal,
                    "normal" => Priority::Normal,
                    "above" | "abovenormal" => Priority::AboveNormal,
                    "high" => Priority::High,
                    o => {
                        return Err(format!(
                            "--priority must be idle, low, normal or high (got \"{o}\")"
                        ));
                    }
                };
                ov.push(Box::new(move |s| s.priority = v));
            }
            Long("background") => ov.push(Box::new(|s| s.background = true)),
            Long("eco") => ov.push(Box::new(|s| s.eco_qos = true)),
            Long("io-low") => ov.push(Box::new(|s| s.io_low = true)),
            Long("min-split") => spec.min_split = n::<u64>(&mut p, "--min-split")? * 1024,
            Short('x') | Long("extract") => extract = ExtractMode::Yes,
            Long("no-extract") => extract = ExtractMode::No,
            Long("keep-archive") => spec.keep_archive = true,
            Long("window") => spec.stream_window = n::<u64>(&mut p, "--window")? << 20,
            Short('r') | Long("route") => routes.push(val(&mut p)?),
            Short('i') | Long("include") => includes.push(val(&mut p)?),
            Short('e') | Long("exclude") => excludes.push(val(&mut p)?),
            Long("link") => spec.link = true,
            Short('l') | Long("list") => {
                list = true;
                dry_run = true;
            }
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
                    "newer" => Overwrite::Newer,
                    o => {
                        return Err(format!(
                            "--overwrite must be fail, skip, replace or newer (got \"{o}\")"
                        ));
                    }
                }
            }
            Long("no-resume") => spec.resume = false,
            Long("verify") => spec.check = rivet_core::extract::Check::Verify,
            Long("repair") => spec.check = rivet_core::extract::Check::Repair,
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
            Long("preset") => {
                val(&mut p)?; // loaded before the other flags
            }
            Long("save-preset") => save_preset = Some(PathBuf::from(val(&mut p)?)),
            other => return Err(other.unexpected().to_string()),
        }
    }
    if let Some(path) = &save_preset {
        let mut settings = profile.settings();
        for f in &ov {
            f(&mut settings);
        }
        if let Some(c) = explicit_conns {
            settings.max_connections = c;
        }
        let pr = rivet_core::preset::Preset {
            dest: dest
                .as_ref()
                .map(|d| std::path::absolute(d).unwrap_or(d.clone())),
            overwrite: Some(spec.overwrite),
            extract: match extract {
                ExtractMode::Yes => Some(true),
                ExtractMode::No => Some(false),
                ExtractMode::Auto => None,
            },
            keep_archive: Some(spec.keep_archive),
            link: Some(spec.link),
            routes: routes.clone(),
            include: includes.clone(),
            exclude: excludes.clone(),
            profile: Some(profile),
            limits: rivet_core::preset::LimitOverrides::changed_from(
                &profile.settings(),
                &settings,
            ),
            dht: Some(!ta.no_dht),
            seed: Some(ta.seed),
            seed_ratio: ta.seed_ratio,
            start_menu: Some(post.start_menu),
            desktop: Some(post.desktop),
            shortcut: post.shortcut_target.clone(),
            add_to_path: post.path_dirs.clone(),
            uninstall_entry: Some(post.uninstall_entry),
            portable: Some(post.portable),
            auto: auto.clone(),
        };
        rivet_core::preset::save(path, &pr).map_err(|e| e.to_string())?;
        eprintln!("Preset saved to {}", path.display());
        if url.is_none() {
            return Ok(None);
        }
    }
    url = url.or_else(|| sources.first().cloned());
    if sources.len() > 1 && spec.file_name.is_some() {
        return Err("--out names one file; it can't be used with several sources".into());
    }
    let url = url.ok_or("no link given. Usage: rivet-cli <URL> --dest <DIR>  (see --help)")?;
    spec.url = url;
    spec.dest_dir = dest.unwrap_or_else(|| PathBuf::from("."));
    spec.expected = expected;
    let dest_abs = std::path::absolute(&spec.dest_dir).unwrap_or_else(|_| spec.dest_dir.clone());
    for r in &routes {
        spec.rules
            .push(rivet_core::route::Rule::parse(r, &dest_abs)?);
    }
    for i in &includes {
        spec.select
            .include
            .extend(rivet_core::route::glob::parse_list(i)?);
    }
    for e in &excludes {
        spec.select
            .exclude
            .extend(rivet_core::route::glob::parse_list(e)?);
    }
    if !skips.is_empty() {
        spec.select.skip = Arc::new(skips.into_iter().collect());
    }
    // Test hook: HTTP/2 to plain-HTTP servers without negotiating.
    if std::env::var_os("RIVET_H2C").is_some() {
        spec.net.h2c = true;
    }
    if spec.buffer_size == 0 || spec.buffers < 2 {
        return Err("--buffers must be at least 2 and --buffer-size at least 4".into());
    }
    if spec.net.read_timeout.is_zero() || spec.net.connect_timeout.is_zero() {
        return Err("timeouts must be greater than zero".into());
    }
    let name_hint = spec.file_name.clone().unwrap_or_else(|| {
        spec.url
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .to_string()
    });
    let is_torrent = rivet_core::url::is_torrent_source(&spec.url);
    spec.extract = match extract {
        ExtractMode::Yes => true,
        ExtractMode::No => false,
        // A torrent's content is only known once its metadata is in.
        ExtractMode::Auto => is_torrent || looks_like_archive(&name_hint),
    };
    let mut settings = profile.settings();
    for f in &ov {
        f(&mut settings);
    }
    if let Some(c) = explicit_conns {
        settings.max_connections = c;
    }
    if settings.max_connections > 0 {
        spec.max_connections = settings.max_connections;
        spec.initial_connections = spec.initial_connections.min(settings.max_connections);
    }
    spec.limits = std::sync::Arc::new(rivet_core::limits::Limits::new(&settings));
    let routed = !spec.rules.is_empty() || !spec.select.is_all() || spec.link;
    if routed && extract == ExtractMode::No && !is_torrent {
        return Err(
            "--route, --include, --exclude and --link need extraction (drop --no-extract)".into(),
        );
    }
    if routed && !is_torrent {
        spec.extract = true;
    }
    let targets: Vec<PathBuf> = spec.rules.iter().map(|r| r.target.clone()).collect();
    post.validate(&dest_abs, &targets)
        .map_err(|e| e.to_string())?;
    Ok(Some(Args {
        post,
        auto,
        defender,
        spec,
        torrent: is_torrent.then(|| ta.clone()),
        sources,
        ta,
        routed,
        then,
        list,
        profile,
        extract,
        dry_run,
        silent,
        stats,
    }))
}

static CONTROL: OnceLock<Arc<Control>> = OnceLock::new();

/// Installs with at least this many files get the Defender note.
const DEFENDER_HINT_FILES: u64 = 1000;

/// What automatic rules changed, printed by the progress line's thread so
/// it doesn't garble the line.
static AUTO_NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());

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
        ErrorKind::Other => 1,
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
    /// A line on stdout, clearing the progress line first.
    fn stdout_line(&self, msg: &str) {
        let mut shown = self.lock.lock().unwrap();
        if self.tty && *shown > 0 && !self.silent {
            let _ = write!(std::io::stderr(), "\r{:width$}\r", "", width = *shown);
            *shown = 0;
        }
        println!("{msg}");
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
            Overwrite::Newer => "  [exists: replaced only if the server's copy is newer]",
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

impl Args {
    /// This job's settings for one queued source.
    fn for_source(&self, src: &str) -> Result<Args, String> {
        let mut a = self.clone();
        a.spec.url = src.to_string();
        let is_torrent = rivet_core::url::is_torrent_source(src);
        let name = src
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("");
        a.spec.extract = match self.extract {
            ExtractMode::Yes => true,
            ExtractMode::No => false,
            ExtractMode::Auto => is_torrent || looks_like_archive(name),
        };
        if self.routed && !is_torrent {
            if self.extract == ExtractMode::No {
                return Err(
                    "--route, --include, --exclude and --link need extraction (drop --no-extract)"
                        .into(),
                );
            }
            a.spec.extract = true;
        }
        a.torrent = is_torrent.then(|| self.ta.clone());
        Ok(a)
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("--worker") {
        return worker_main(&argv);
    }
    if argv.iter().any(|a| a == "--uninstall") {
        return uninstall_main(&argv);
    }
    if argv.iter().any(|a| a == "--remove-defender-exclusions") {
        return remove_exclusions_main();
    }
    run_main(std::env::args_os().skip(1).collect())
}

/// The helper started through UAC: run exactly the job it was given.
static WORKER: OnceLock<Arc<rivet_core::helper::Worker>> = OnceLock::new();

fn worker_main(argv: &[String]) -> ExitCode {
    use std::io::Read;
    let (Some(job), Some(sha)) = (argv.get(2), argv.get(3)) else {
        return ExitCode::from(2);
    };
    let w = match rivet_core::helper::Worker::connect(std::path::Path::new(job), sha) {
        Ok(w) => Arc::new(w),
        Err(_) => return ExitCode::from(2),
    };
    let _ = WORKER.set(w.clone());
    // Everything this process prints goes to the parent.
    let mut cap = rivet_platform::elevate::capture_std().ok();
    let mut forwarders = Vec::new();
    if let Some(c) = cap.as_mut() {
        let (o, e) = c.readers();
        for (mut pipe, err) in [(o, false), (e, true)] {
            let w = w.clone();
            forwarders.push(std::thread::spawn(move || {
                let mut b = [0u8; 8192];
                while let Ok(n @ 1..) = pipe.read(&mut b) {
                    w.text(err, &String::from_utf8_lossy(&b[..n]));
                }
            }));
        }
    }
    let code = if !w.job.undo.is_empty() {
        for d in &w.job.undo {
            match rivet_platform::defender::remove_exclusion(d) {
                Ok(()) => {
                    rivet_core::helper::mark_exclusion(d, false);
                    println!("Removed the Defender exclusion for {}", d.display());
                }
                Err(e) => eprintln!("error: couldn't remove the Defender exclusion for {}: {e}", d.display()),
            }
        }
        ExitCode::SUCCESS
    } else {
        let mut excluded = None;
        if let Some(d) = &w.job.defender {
            // Noted first, so a crash leaves a reminder to undo it.
            rivet_core::helper::mark_exclusion(d, true);
            match rivet_platform::defender::add_exclusion(d) {
                Ok(()) => {
                    excluded = Some(d.clone());
                    println!("Defender won't scan {} until this install ends", d.display());
                }
                Err(e) => {
                    rivet_core::helper::mark_exclusion(d, false);
                    eprintln!("warning: couldn't add the Defender exclusion ({e}); installing with scanning on");
                }
            }
        }
        let code = run_main(w.job.args.iter().map(Into::into).collect());
        if let Some(d) = excluded {
            match rivet_platform::defender::remove_exclusion(&d) {
                Ok(()) => {
                    rivet_core::helper::mark_exclusion(&d, false);
                    println!("Defender scans {} again", d.display());
                }
                Err(e) => eprintln!(
                    "warning: couldn't remove the Defender exclusion for {} ({e}); run rivet-cli --remove-defender-exclusions",
                    d.display()
                ),
            }
        }
        code
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    if let Some(c) = cap.as_mut() {
        c.close();
    }
    for f in forwarders {
        let _ = f.join();
    }
    let n = (0..=255u8).find(|&n| ExitCode::from(n) == code).unwrap_or(1);
    w.done(n);
    code
}

/// `--remove-defender-exclusions`: undo what an interrupted job left on.
fn remove_exclusions_main() -> ExitCode {
    let pending = rivet_core::helper::pending_exclusions();
    if pending.is_empty() {
        println!("No Defender exclusions from Rivet are waiting to be removed.");
        return ExitCode::SUCCESS;
    }
    let control = Control::new();
    let progress = Progress::default();
    let limits = Arc::new(rivet_core::limits::Limits::default());
    let out = |err: bool, t: &str| {
        if err {
            eprint!("{t}");
        } else {
            print!("{t}");
        }
    };
    match rivet_core::helper::run_elevated(Vec::new(), None, pending, &progress, &control, &limits, &out, None) {
        Ok(d) => ExitCode::from(d.code),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(exit_code(e.kind))
        }
    }
}

/// Does this job have to run in the elevated helper?
fn needs_helper(a: &Args) -> bool {
    if a.dry_run || WORKER.get().is_some() || rivet_platform::storage::is_elevated() {
        return false;
    }
    if a.defender || std::env::var_os("RIVET_FORCE_HELPER").is_some() {
        return true;
    }
    let dest = abs(&a.spec.dest_dir);
    !rivet_platform::elevate::can_write(&dest)
        || a.spec.rules.iter().any(|r| !rivet_platform::elevate::can_write(&r.target))
}

/// Run one job in the elevated helper, showing its progress here.
fn run_in_helper(a: &Args, control: &Arc<Control>) -> ExitCode {
    let tf = rivet_core::helper::TorrentFlags {
        no_dht: a.ta.no_dht,
        no_trackers: a.ta.no_trackers,
        no_web_seeds: a.ta.no_web_seeds,
        peers: a.ta.peers.iter().map(|p| p.to_string()).collect(),
        listen_port: a.ta.listen_port,
        seed: a.ta.seed,
        seed_ratio: a.ta.seed_ratio,
        seed_time: a.ta.seed_time,
    };
    let job = match rivet_core::helper::job_args(&a.spec, &tf, &a.auto, &a.post) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let out = Out {
        tty: std::io::stderr().is_terminal(),
        silent: a.silent,
        lock: Mutex::new(0),
    };
    let dest = abs(&a.spec.dest_dir);
    if !a.silent {
        eprintln!(
            "{} needs administrator rights{}: Windows will ask (only this job runs with them)",
            if a.defender && rivet_platform::elevate::can_write(&dest) {
                "Excluding the destination from Defender".to_string()
            } else {
                format!("Writing to {}", dest.display())
            },
            if a.defender { " (and a temporary Defender exclusion)" } else { "" }
        );
    }
    let progress = Progress::default();
    let done = AtomicBool::new(false);
    // Whole lines only, so they don't mix with the progress line.
    let pending = Mutex::new([String::new(), String::new()]);
    let on_text = |err: bool, t: &str| {
        let mut p = pending.lock().unwrap();
        let buf = &mut p[err as usize];
        buf.push_str(t);
        while let Some(i) = buf.find('\n') {
            let line: String = buf.drain(..=i).collect();
            let line = line.trim_end_matches(['\r', '\n']);
            if err {
                out.line(line);
            } else {
                out.stdout_line(line);
            }
        }
    };
    let r = std::thread::scope(|s| {
        if !a.silent {
            s.spawn(|| progress_loop(&progress, &done, &out, &a.spec.limits, a.torrent.is_some()));
        }
        let r = rivet_core::helper::run_elevated(
            job,
            a.defender.then(|| dest.clone()),
            Vec::new(),
            &progress,
            control,
            &a.spec.limits,
            &on_text,
            None,
        );
        done.store(true, Ordering::Relaxed);
        r
    });
    for (i, rest) in std::mem::take(&mut *pending.lock().unwrap()).into_iter().enumerate() {
        if !rest.is_empty() {
            on_text(i == 1, &format!("{rest}\n"));
        }
    }
    out.end_progress();
    match r {
        Ok(d) => ExitCode::from(d.code),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(exit_code(e.kind))
        }
    }
}

fn run_main(argv: Vec<std::ffi::OsString>) -> ExitCode {
    let args = match parse_args(argv) {
        Ok(Some(a)) => a,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    rivet_platform::process::on_console_interrupt(on_ctrl_c);
    let control = CONTROL.get_or_init(|| Arc::new(Control::new())).clone();
    if let Some(w) = WORKER.get() {
        w.serve(control.clone(), args.spec.limits.clone());
    }
    let helper = needs_helper(&args);
    // Automatic rules watch the system for the whole run (no thread when
    // off); with a helper, they run there.
    let _auto = if args.dry_run || helper {
        None
    } else {
        let silent = args.silent;
        rivet_core::auto::Governor::start(
            args.spec.limits.clone(),
            args.auto.clone(),
            &abs(&args.spec.dest_dir),
            Some(Box::new(move |r: Option<&str>| {
                if !silent {
                    AUTO_NOTES.lock().unwrap().push(match r {
                        Some(r) => format!("  auto: {r}"),
                        None => "  auto: back to your own limits".into(),
                    });
                }
            })),
        )
    };
    let n = args.sources.len();
    let mut first_failure: Option<ExitCode> = None;
    for (i, src) in args.sources.iter().enumerate() {
        if control.stopped().is_some() {
            break;
        }
        let a = match args.for_source(src) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("error: {e}");
                first_failure.get_or_insert(ExitCode::from(2));
                continue;
            }
        };
        if n > 1 && !args.silent {
            eprintln!("[{}/{n}] {src}", i + 1);
        }
        let code = if needs_helper(&a) {
            run_in_helper(&a, &control)
        } else {
            run_one(a, &control, Instant::now())
        };
        for note in std::mem::take(&mut *AUTO_NOTES.lock().unwrap()) {
            eprintln!("{note}");
        }
        if code != ExitCode::SUCCESS {
            first_failure.get_or_insert(code);
        }
    }
    if n > 1 && !args.silent {
        eprintln!(
            "Queue finished: {}",
            if first_failure.is_none() {
                "every job succeeded"
            } else {
                "some jobs failed (see above)"
            }
        );
    }
    match first_failure {
        Some(code) => code,
        None => {
            if args.then != rivet_platform::power::AfterJob::Nothing && !args.dry_run {
                match rivet_platform::power::perform(args.then) {
                    Ok(m) => eprintln!("{m}"),
                    Err(e) => eprintln!(
                        "warning: couldn't {}: {e}",
                        rivet_platform::power::describe(args.then)
                    ),
                }
            }
            ExitCode::SUCCESS
        }
    }
}

fn run_one(args: Args, control: &Arc<Control>, t0: Instant) -> ExitCode {
    let control = control.clone();
    let out = Out {
        tty: std::io::stderr().is_terminal(),
        silent: args.silent,
        lock: Mutex::new(0),
    };

    if let Some(ta) = &args.torrent {
        return torrent_job(&args, ta, &control, &out, t0);
    }

    // A local archive (or folder) instead of a link: install it.
    let is_url = {
        let l = args.spec.url.to_ascii_lowercase();
        l.starts_with("http://") || l.starts_with("https://")
    };
    let progress = Progress::default();
    let done = AtomicBool::new(false);
    let local = std::path::Path::new(&args.spec.url);
    if !is_url && (local.is_file() || local.is_dir()) {
        let folder = local.is_dir();
        if args.extract == ExtractMode::No {
            eprintln!(
                "error: {} is on this PC; there's nothing to download (drop --no-extract to install it)",
                args.spec.url
            );
            return ExitCode::from(2);
        }
        let opts = rivet_core::extract::ExtractOptions {
            overwrite: args.spec.overwrite,
            check: args.spec.check,
            writers: args.spec.extract_writers,
            log_path: None,
            tag: None,
            rules: args.spec.rules.clone(),
            select: args.spec.select.clone(),
            link: args.spec.link,
            limits: args.spec.limits.clone(),
        };
        if args.dry_run {
            return match rivet_core::extract::list_file(std::path::Path::new(&args.spec.url)) {
                Ok(entries) => {
                    println!("Plan (dry run: nothing was written)");
                    println!("  {}      {}", if folder { "Folder " } else { "Archive" }, args.spec.url);
                    print_layout(&args.spec, &entries, args.list)
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(exit_code(e.kind))
                }
            };
        }
        out.line(&format!(
            "{} {}",
            if folder { "Copying" } else { "Extracting" },
            args.spec.url
        ));
        let r = std::thread::scope(|s| {
            if !args.silent || WORKER.get().is_some() {
                s.spawn(|| progress_loop(&progress, &done, &out, &args.spec.limits, false));
            }
            for w in args.spec.limits.apply_os() {
                out.line(&format!("  warning: {w}"));
            }
            let r = rivet_core::extract::extract_file(
                std::path::Path::new(&args.spec.url),
                &args.spec.dest_dir,
                &opts,
                &progress,
                &control,
            );
            done.store(true, Ordering::Relaxed);
            r
        });
        out.end_progress();
        let code = match r {
            Ok(rep) if args.spec.check != rivet_core::extract::Check::Off => {
                check_exit(Some(&rep), args.spec.check, args.silent)
            }
            Ok(rep) => {
                if !args.silent {
                    print_extract_report(&rep, &args.spec.dest_dir, t0.elapsed().as_secs_f64());
                }
                after_install(&args, installed_archive(&args, &rep))
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(exit_code(e.kind))
            }
        };
        print_stats(args.stats, t0);
        return code;
    }

    if args.dry_run {
        return match download::plan(&args.spec, &control) {
            Ok(p) => {
                print_plan(&p, args.spec.overwrite);
                let mut code = if p.fits() == Some(false) {
                    ExitCode::from(4)
                } else {
                    ExitCode::SUCCESS
                };
                if args.spec.extract {
                    match &p.entries {
                        Some(entries) => code = print_layout(&args.spec, entries, args.list),
                        None => println!(
                            "  Layout      shown after download starts (the file list of this archive type isn't available up front)"
                        ),
                    }
                }
                code
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(exit_code(e.kind))
            }
        };
    }

    out.line(&format!("Source: {}", args.spec.url));
    out.line(&format!(
        "  profile: {}{}",
        args.profile.name(),
        describe_limits(&args.spec.limits.settings())
    ));
    if args.spec.extract {
        out.line(&format!(
            "  extracting into {}{}",
            args.spec.dest_dir.display(),
            if args.spec.keep_archive {
                " (keeping the archive)"
            } else {
                " while downloading"
            }
        ));
    }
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
        if WORKER.get().is_some() {
            s.spawn(|| progress_loop(&progress, &done, &out, &args.spec.limits, false));
        } else if !args.silent {
            s.spawn(|| progress_loop(&progress, &done, &out, &args.spec.limits, false));
            if std::io::stdin().is_terminal() {
                let limits = args.spec.limits.clone();
                // Detached: a blocking console read must not hold up exit.
                std::thread::spawn(move || live_commands(limits));
            }
        }
        let r = download::download(&args.spec, &progress, &control, &on_event);
        done.store(true, Ordering::Relaxed);
        r
    });
    out.end_progress();

    let code = match result {
        Ok(o) if args.spec.check != rivet_core::extract::Check::Off => {
            check_exit(o.extracted.as_ref(), args.spec.check, args.silent)
        }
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
                let conns = format!(
                    "up to {} connection{}",
                    o.peak_connections,
                    if o.peak_connections == 1 { "" } else { "s" }
                );
                match &o.extracted {
                    Some(rep) => {
                        print_extract_report(rep, &args.spec.dest_dir, secs);
                        println!(
                            "Downloaded {} at {}/s, {conns}{}",
                            human(o.bytes),
                            human((fresh as f64 / secs) as u64),
                            if args.spec.keep_archive {
                                format!("; archive kept as {}", o.path.display())
                            } else {
                                "; no archive kept".to_string()
                            }
                        );
                    }
                    None => println!(
                        "Saved {} ({}) in {:.2}s, avg {}/s, {conns}{}",
                        o.path.display(),
                        human(o.bytes),
                        secs,
                        human((fresh as f64 / secs) as u64),
                        if o.resumed_from > 0 {
                            format!(" (resumed; {} this run)", human(fresh))
                        } else {
                            String::new()
                        }
                    ),
                }
                if let Some((algo, d)) = &o.digest {
                    println!("{} OK: {}", algo.name(), to_hex(d));
                }
            }
            let inst = match &o.extracted {
                Some(rep) => installed_archive(&args, rep),
                None => rivet_core::install::Installed {
                    source: args.spec.url.clone(),
                    root: abs(&args.spec.dest_dir),
                    files: vec![(o.path.clone(), o.bytes)],
                    dirs: Vec::new(),
                },
            };
            after_install(&args, inst)
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(exit_code(e.kind))
        }
    };
    print_stats(args.stats, t0);
    code
}

fn abs(p: &std::path::Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

fn installed_archive(
    args: &Args,
    rep: &rivet_core::extract::ExtractReport,
) -> rivet_core::install::Installed {
    rivet_core::install::Installed {
        source: args.spec.url.clone(),
        root: abs(&args.spec.dest_dir),
        files: rep.stats.entries.clone(),
        dirs: rep.stats.created_dirs.clone(),
    }
}

/// Post-install steps after a successful install.
fn after_install(args: &Args, inst: rivet_core::install::Installed) -> ExitCode {
    if args.post.is_empty() || args.dry_run {
        return ExitCode::SUCCESS;
    }
    let exe = std::env::current_exe().unwrap_or_default();
    match rivet_core::install::finish(&args.post, &inst, &exe) {
        Ok(f) => {
            if !args.silent {
                for l in &f.shortcuts {
                    println!("Shortcut: {}", l.display());
                }
                for d in &f.path_added {
                    println!("Added to PATH: {} (new terminals see it)", d.display());
                }
                if f.entry.is_some() {
                    println!("Added to Apps & Features (uninstall from there)");
                }
                if let Some(r) = &f.record {
                    println!("Install record: {}", r.display());
                }
                if let Some(c) = &f.ran {
                    println!("Started: {c}");
                }
                for w in &f.warnings {
                    println!("  warning: {w}");
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: the install finished, but a post-install step failed: {e}");
            ExitCode::from(exit_code(e.kind))
        }
    }
}

/// `--uninstall RECORD [--quiet]`.
fn uninstall_main(argv: &[String]) -> ExitCode {
    let pos = argv.iter().position(|a| a == "--uninstall").unwrap();
    let Some(record) = argv.get(pos + 1) else {
        eprintln!("error: --uninstall needs the install record (.rivet\\install.txt)");
        return ExitCode::from(2);
    };
    let quiet = argv.iter().any(|a| a == "--quiet");
    let from_temp = argv.iter().any(|a| a == "--from-temp");
    let record = std::path::Path::new(record);
    if argv.iter().any(|a| a == "--elevated") {
        // The copy started through UAC by the one below.
        return match rivet_core::install::uninstall_elevated(record) {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => ExitCode::from(exit_code(e.kind)),
        };
    }
    if !from_temp {
        let extra: Vec<&str> = if quiet { vec!["--quiet"] } else { vec![] };
        match rivet_core::install::relaunch_from_temp(record, &extra) {
            Ok(true) => return ExitCode::SUCCESS,
            Ok(false) => {}
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(exit_code(e.kind));
            }
        }
    }
    if rivet_core::install::needs_elevation(record) {
        if !quiet {
            eprintln!("This program was installed with administrator rights: Windows will ask to remove it");
        }
        let r = rivet_core::install::uninstall_as_admin(record, None);
        if from_temp {
            rivet_core::install::delete_self_later();
        }
        return match r {
            Ok(0) => {
                if !quiet {
                    println!("Uninstalled (with administrator rights)");
                }
                ExitCode::SUCCESS
            }
            Ok(code) => {
                eprintln!("error: the uninstall with administrator rights failed (exit code {code})");
                ExitCode::from(code.min(255) as u8)
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(exit_code(e.kind))
            }
        };
    }
    let r = rivet_core::install::uninstall(record);
    if from_temp {
        rivet_core::install::delete_self_later();
    }
    match r {
        Ok(u) => {
            if !quiet {
                println!("Uninstalled {}: removed {} files", u.name, u.removed);
                if !u.kept.is_empty() {
                    println!(
                        "Kept {} files that changed since the install:",
                        u.kept.len()
                    );
                    for k in u.kept.iter().take(20) {
                        println!("  {}", k.display());
                    }
                }
                for w in &u.warnings {
                    println!("  warning: {w}");
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(exit_code(e.kind))
        }
    }
}

/// Print a verify / repair report. Verify exits 5 when something is missing
/// or changed; repair exits 0 once it fixed them.
fn check_exit(
    rep: Option<&rivet_core::extract::ExtractReport>,
    check: rivet_core::extract::Check,
    silent: bool,
) -> ExitCode {
    let Some(rep) = rep else {
        return ExitCode::SUCCESS;
    };
    let s = &rep.stats;
    let bad = s.missing.len() + s.changed.len();
    if !silent {
        println!(
            "Checked {} files: {} ok, {} missing, {} changed{}",
            s.checked_ok as usize + bad,
            s.checked_ok,
            s.missing.len(),
            s.changed.len(),
            if check == rivet_core::extract::Check::Repair && bad > 0 {
                format!("; repaired {}", s.repaired)
            } else {
                String::new()
            }
        );
        for (label, list) in [("missing", &s.missing), ("changed", &s.changed)] {
            for p in list.iter().take(20) {
                println!("  {label}: {p}");
            }
            if list.len() > 20 {
                println!("  ... and {} more {label}", list.len() - 20);
            }
        }
        if check == rivet_core::extract::Check::Verify && bad > 0 {
            println!("Run the same command with --repair to fix them.");
        }
    }
    if check == rivet_core::extract::Check::Verify && bad > 0 {
        ExitCode::from(5)
    } else {
        ExitCode::SUCCESS
    }
}

/// Dry run: what goes where, per target and per drive. Exit 4 if a drive
/// lacks space.
fn print_layout(
    spec: &DownloadSpec,
    entries: &[rivet_core::extract::EntryInfo],
    list: bool,
) -> ExitCode {
    let router = rivet_core::route::Router {
        dest: std::path::absolute(&spec.dest_dir).unwrap_or_else(|_| spec.dest_dir.clone()),
        rules: spec.rules.clone(),
        select: spec.select.clone(),
        link: spec.link,
    };
    print_layout_for(&router, entries, list, "the archive")
}

fn print_layout_for(
    router: &rivet_core::route::Router,
    entries: &[rivet_core::extract::EntryInfo],
    list: bool,
    what: &str,
) -> ExitCode {
    let l = rivet_core::route::layout::layout(router, entries);
    println!(
        "Layout ({} files in {what})",
        entries.iter().filter(|e| !e.dir).count()
    );
    for t in &l.targets {
        println!(
            "  {:<44} {:>6} files {:>10}{}{}{}",
            t.root.display(),
            t.files,
            human(t.bytes),
            match &t.rule {
                Some(r) => format!("   [{r}]"),
                None => "   [default]".to_string(),
            },
            match &t.link {
                Some(lk) => format!("  linked at {}", lk.display()),
                None => String::new(),
            },
            if t.needs_admin {
                "  (needs administrator rights)"
            } else {
                ""
            }
        );
    }
    if l.skipped_files > 0 {
        println!(
            "  not selected: {} files, {}",
            l.skipped_files,
            human(l.skipped_bytes)
        );
    }
    let mut ok = true;
    for v in &l.volumes {
        let problem = v.problem();
        ok &= problem.is_none();
        println!(
            "  drive {:<10} needs {:>10}, {} free{}",
            v.root.display(),
            human(v.bytes),
            v.free.map(human).unwrap_or("?".into()),
            problem.map(|p| format!("   {p}")).unwrap_or_default()
        );
    }
    for r in router.unlinkable_rules() {
        println!("  note: --link only applies to \"dir/**\" routes; \"{r}\" won't be linked");
    }
    if list {
        println!("Files");
        for (path, to, size) in &l.placements {
            match to {
                Some(p) => println!("  {path}  ->  {}  ({})", p.display(), human(*size)),
                None => println!("  {path}  (not selected)"),
            }
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(4)
    }
}

fn print_stats(on: bool, t0: Instant) {
    if on {
        let m = rivet_platform::process::memory_stats();
        let wall = t0.elapsed().as_secs_f64();
        let cpu = rivet_platform::limits::process_cpu_time().as_secs_f64();
        let cores = rivet_platform::limits::cpu_selection();
        eprintln!(
            "stats: wall {wall:.3}s, cpu {cpu:.3}s ({:.1}% of machine), peak working set {}, peak private {}, cores {}",
            cpu / wall.max(1e-9) / rivet_platform::limits::logical_cpus() as f64 * 100.0,
            human(m.peak_working_set),
            human(m.peak_private_bytes),
            if cores.is_empty() {
                "all".to_string()
            } else {
                cores
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            }
        );
    }
}

fn print_extract_report(
    rep: &rivet_core::extract::ExtractReport,
    dest: &std::path::Path,
    secs: f64,
) {
    let s = &rep.stats;
    let mut extra = Vec::new();
    if s.skipped_resumed > 0 {
        extra.push(format!(
            "{} already done by an earlier run",
            s.skipped_resumed
        ));
    }
    if s.skipped_existing > 0 {
        extra.push(format!("{} existing files left alone", s.skipped_existing));
    }
    if s.skipped_selection > 0 {
        extra.push(format!("{} not selected", s.skipped_selection));
    }
    if s.unbuffered > 0 {
        extra.push(format!(
            "{} big {} written around the file cache",
            s.unbuffered,
            if s.unbuffered == 1 { "file" } else { "files" }
        ));
    }
    println!(
        "Extracted {} files and {} folders ({}) from {} into {} in {:.2}s{}",
        s.files,
        s.dirs,
        human(s.bytes),
        rep.format,
        dest.display(),
        secs.max(1e-6),
        if extra.is_empty() {
            String::new()
        } else {
            format!(" ({})", extra.join(", "))
        }
    );
    for (link, target) in &s.links {
        println!("  linked {} -> {}", link.display(), target.display());
    }
    let excluded = WORKER.get().is_some_and(|w| w.job.defender.is_some());
    if s.files >= DEFENDER_HINT_FILES
        && !excluded
        && rivet_platform::defender::realtime_scanning() == Some(true)
    {
        println!(
            "  note: Microsoft Defender scanned each of these {} files as it was written, which slows installs like this. --defender-exclusion turns that off for the destination during an install (asks for administrator rights; removed afterwards).",
            s.files
        );
    }
    for w in rep.warnings.iter().chain(s.warnings.iter()).take(10) {
        println!("  warning: {w}");
    }
    if rep.warnings.len() > 10 {
        println!("  ... and {} more warnings", rep.warnings.len() - 10);
    }
}

/// Short summary of the active caps for the start banner.
fn describe_limits(s: &rivet_core::limits::LimitSettings) -> String {
    let mut v = Vec::new();
    if s.download_bps > 0 {
        v.push(format!("down {}/s", human(s.download_bps)));
    }
    if s.upload_bps > 0 {
        v.push(format!("up {}/s", human(s.upload_bps)));
    }
    if s.per_connection_bps > 0 {
        v.push(format!("{}/s per connection", human(s.per_connection_bps)));
    }
    if s.disk_bps > 0 {
        v.push(format!("disk {}/s", human(s.disk_bps)));
    }
    if s.cpu_percent > 0 {
        v.push(format!("CPU {}%", s.cpu_percent));
    }
    if s.ram_bytes > 0 {
        v.push(format!("RAM {}", human(s.ram_bytes)));
    }
    if let Some(c) = &s.cores {
        v.push(format!("cores {c:?}"));
    }
    if s.background {
        v.push("background mode".into());
    }
    if s.eco_qos {
        v.push("EcoQoS".into());
    }
    if v.is_empty() {
        String::new()
    } else {
        format!(" ({})", v.join(", "))
    }
}

/// Console commands that change limits while a job runs.
fn live_commands(limits: Arc<rivet_core::limits::Limits>) {
    use rivet_core::limits::parse_size;
    let mut line = String::new();
    loop {
        line.clear();
        if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut it = line.split_whitespace();
        let (Some(cmd), arg) = (it.next(), it.next()) else {
            continue;
        };
        let mut s = limits.settings();
        let size = |a: Option<&str>| a.map(parse_size).transpose().ok().flatten();
        let ok = match (cmd.to_ascii_lowercase().as_str(), arg) {
            ("down", a) => size(a).map(|v| s.download_bps = v).is_some(),
            ("up", a) => size(a).map(|v| s.upload_bps = v).is_some(),
            ("conn", a) => size(a).map(|v| s.per_connection_bps = v).is_some(),
            ("disk", a) => size(a).map(|v| s.disk_bps = v).is_some(),
            ("ram", a) => size(a).map(|v| s.ram_bytes = v.max(1 << 20)).is_some(),
            ("cpu", Some(a)) => a.parse::<u32>().map(|v| s.cpu_percent = v.min(100)).is_ok(),
            ("connections", Some(a)) => a
                .parse::<u32>()
                .map(|v| s.max_connections = v.clamp(1, 16))
                .is_ok(),
            ("threads", Some(a)) => a.parse::<u32>().map(|v| s.threads = v.max(1)).is_ok(),
            ("off", _) => {
                s.download_bps = 0;
                s.upload_bps = 0;
                s.per_connection_bps = 0;
                s.disk_bps = 0;
                s.cpu_percent = 0;
                true
            }
            _ => false,
        };
        if ok {
            for w in limits.set(&s) {
                eprintln!("  warning: {w}");
            }
            eprintln!("  limits now:{}", describe_limits(&s));
        } else {
            eprintln!(
                "  commands: down 5M | up 1M | conn 1M | disk 20M | cpu 30 | ram 32M | connections 4 | threads 2 | off   (0 = unlimited)"
            );
        }
    }
}

/// Live status line, at most 5 updates a second (every 5 s when not a terminal).
fn progress_loop(
    progress: &Progress,
    done: &AtomicBool,
    out: &Out,
    limits: &rivet_core::limits::Limits,
    peers: bool,
) {
    let mut mon = rivet_core::limits::Monitor::new(limits, progress);
    if let Some(w) = WORKER.get() {
        // The helper: report to the parent instead of drawing a line.
        while !done.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
            w.progress(progress, &mon.sample(limits, progress));
        }
        w.progress(progress, &mon.sample(limits, progress));
        return;
    }
    let interval = if out.tty {
        Duration::from_millis(200)
    } else {
        Duration::from_secs(5)
    };
    let mut last = Instant::now();
    while !done.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        for note in std::mem::take(&mut *AUTO_NOTES.lock().unwrap()) {
            out.line(&note);
        }
        let now = Instant::now();
        if now - last < interval {
            continue;
        }
        last = now;
        let snap = progress.snapshot();
        // Rates, and what is holding the job back right now.
        let u = mon.sample(limits, progress);
        if u.paused {
            out.progress(&format!(
                "  {}  (resumes by itself)",
                u.auto.as_deref().unwrap_or("paused")
            ));
            continue;
        }
        let limited = u.limited_by;
        let rate = u.net_bps;
        if snap.stage == Stage::Seeding {
            out.progress(&format!(
                "  seeding: {} uploaded  [{} peers]  | RAM {}",
                human(snap.uploaded),
                snap.connections,
                human(rivet_platform::process::memory_stats().private_bytes)
            ));
            continue;
        }
        if snap.stage == Stage::Verifying && peers {
            out.progress("  checking data already on disk...");
            continue;
        }
        if !matches!(
            snap.stage,
            Stage::Downloading | Stage::Retrying | Stage::Extracting
        ) {
            continue;
        }
        let done_bytes = snap.written.max(snap.consumed);
        let mut line = match snap.total {
            Some(t) if t > 0 && snap.received > 0 => {
                let eta = (t - done_bytes.min(t)) as f64 / rate.max(1.0);
                format!(
                    "  {:5.1}%  {} / {}  {}/s  ETA {}  [{} {}]",
                    done_bytes as f64 * 100.0 / t as f64,
                    human(done_bytes),
                    human(t),
                    human(rate as u64),
                    fmt_eta(eta),
                    snap.connections,
                    if peers { "peers" } else { "conn" }
                )
            }
            Some(t) if t > 0 => format!("  {:5.1}%", snap.consumed as f64 * 100.0 / t as f64),
            _ => format!("  {}  {}/s", human(done_bytes), human(rate as u64)),
        };
        if snap.uploaded > 0 {
            line.push_str(&format!("  up {}", human(snap.uploaded)));
        }
        if snap.extracted_files > 0 || snap.stage == Stage::Extracting {
            line.push_str(&format!(
                "  | {} files, {} out",
                snap.extracted_files,
                human(snap.extracted_bytes)
            ));
        }
        line.push_str(&format!(
            "  | RAM {}",
            human(rivet_platform::process::memory_stats().private_bytes)
        ));
        if !limited.is_empty() {
            line.push_str(&format!("  [limited by {}]", limited.join(", ")));
        }
        if let Some(a) = &u.auto {
            line.push_str(&format!("  [auto: {a}]"));
        }
        out.progress(&line);
    }
}

#[cfg(not(feature = "torrent"))]
fn torrent_job(_: &Args, _: &TorrentArgs, _: &Control, _: &Out, _: Instant) -> ExitCode {
    eprintln!(
        "error: torrents and magnet links need the full build of Rivet (this is the lite build: HTTP and archives only)"
    );
    ExitCode::from(2)
}

#[cfg(feature = "torrent")]
fn print_torrent_plan(p: &rivet_core::torrent::TorrentPlan, dry_run: bool) {
    use rivet_core::torrent::ArchiveKind;
    if dry_run {
        println!("Plan (dry run: nothing was written)");
    }
    let real = p.files.iter().filter(|f| !f.padding).count();
    let picked = p.files.iter().filter(|f| f.selected).count();
    println!("  Torrent     {}  (info hash {})", p.name, p.info_hash);
    println!(
        "  Size        {} total; downloading {} ({picked} of {real} files), {} pieces",
        human(p.total),
        human(p.selected_bytes),
        human(p.piece_length as u64)
    );
    if p.dht_hosts.is_empty() {
        println!("  DHT         off");
    } else {
        println!(
            "  DHT         on; first contacts {}",
            p.dht_hosts.join(", ")
        );
    }
    if p.trackers.is_empty() {
        println!("  Trackers    none");
    } else {
        println!("  Trackers    {}", p.trackers.join(", "));
    }
    if !p.web_seeds.is_empty() {
        println!("  Web seeds   {} (files come from here first)", p.web_seeds.join(", "));
    }
    if p.peers_seen > 0 {
        println!("  Peers       {} found so far", p.peers_seen);
    }
    match p.listen {
        Some(a) => println!("  Incoming    accepted on {a}"),
        None => println!("  Incoming    off (outgoing connections only)"),
    }
    let skipped = p.files.iter().filter(|f| f.exists).count();
    if skipped > 0 {
        println!("  Existing    {skipped} files already there; left alone");
    }
    if let Some(k) = p.archive {
        println!(
            "  Extract     {} into {}{}",
            p.files
                .iter()
                .find(|f| f.selected)
                .map_or("", |f| f.path.as_str()),
            p.root.display(),
            if k == ArchiveKind::SevenZ {
                " once complete (7z keeps its index at the end)"
            } else {
                " while it downloads"
            }
        );
    }
}

#[cfg(feature = "torrent")]
fn torrent_job(
    args: &Args,
    ta: &TorrentArgs,
    control: &Control,
    out: &Out,
    t0: Instant,
) -> ExitCode {
    use rivet_core::torrent::{Seed, Torrent, TorrentSpec};
    let mut spec = TorrentSpec::from_download(&args.spec);
    spec.dest_dir = std::path::absolute(&spec.dest_dir).unwrap_or(spec.dest_dir);
    spec.dht = !ta.no_dht;
    spec.trackers = !ta.no_trackers;
    spec.web_seeds = !ta.no_web_seeds;
    spec.peers = ta.peers.clone();
    spec.listen = ta
        .listen_port
        .map(|p| std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, p)));
    spec.seed = ta.seed.then_some(Seed {
        ratio: ta.seed_ratio,
        time: ta.seed_time,
    });
    let fail = |e: rivet_core::Error| {
        out.end_progress();
        eprintln!("error: {e}");
        ExitCode::from(exit_code(e.kind))
    };
    if !args.silent {
        out.line(&format!("Source: {}", args.spec.url));
        out.line(&format!(
            "  profile: {}{}",
            args.profile.name(),
            describe_limits(&args.spec.limits.settings())
        ));
        if spec.dht {
            out.line(&format!(
                "  finding peers (DHT via {}{})",
                rivet_core::torrent::dht_bootstrap_hosts().join(", "),
                if spec.trackers { ", and trackers" } else { "" }
            ));
        }
    }
    for w in args.spec.limits.apply_os() {
        out.line(&format!("  warning: {w}"));
    }
    let torrent = match Torrent::open(spec, control) {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    let plan = &torrent.plan;
    if args.dry_run || !args.silent {
        print_torrent_plan(plan, args.dry_run);
    }
    let mut code = ExitCode::SUCCESS;
    if plan.archive.is_none() && (args.dry_run || args.list) {
        code = print_layout_for(&plan.router, &plan.entries(), args.list, "the torrent");
    }
    if args.dry_run {
        for v in plan.volumes() {
            if !v.fits() {
                code = ExitCode::from(4);
            }
        }
        return code;
    }

    let progress = Progress::default();
    let done = AtomicBool::new(false);
    let on_event = |e: Event| match e {
        Event::Resumed { from } => {
            out.line(&format!("  {} already on disk and verified", human(from)))
        }
        Event::Info(s) => out.line(&format!("  {s}")),
        _ => {}
    };
    let result = std::thread::scope(|s| {
        if WORKER.get().is_some() {
            s.spawn(|| progress_loop(&progress, &done, out, &args.spec.limits, true));
        } else if !args.silent {
            s.spawn(|| progress_loop(&progress, &done, out, &args.spec.limits, true));
            if std::io::stdin().is_terminal() {
                let limits = args.spec.limits.clone();
                std::thread::spawn(move || live_commands(limits));
            }
        }
        let r = torrent.download(&progress, control, &on_event);
        done.store(true, Ordering::Relaxed);
        r
    });
    out.end_progress();
    let code = match result {
        Ok(o) if args.spec.check != rivet_core::extract::Check::Off => {
            check_exit(o.extracted.as_ref(), args.spec.check, args.silent)
        }
        Ok(o) => {
            if !args.silent {
                let secs = o.elapsed.as_secs_f64().max(1e-6);
                if let Some(rep) = &o.extracted {
                    print_extract_report(rep, &args.spec.dest_dir, secs);
                }
                println!(
                    "Downloaded {} ({}{}) in {:.2}s, avg {}/s, up to {} peers{}",
                    o.name,
                    human(o.bytes),
                    if o.extracted.is_some() && !args.spec.keep_archive {
                        ", archive not kept".to_string()
                    } else {
                        format!(", {} files", o.files)
                    },
                    secs,
                    human((o.downloaded as f64 / secs) as u64),
                    o.peak_peers,
                    if o.resumed_from > 0 {
                        format!("; {} was already on disk", human(o.resumed_from))
                    } else {
                        String::new()
                    }
                );
                if let Some(t) = o.seeded {
                    println!(
                        "Seeded for {}; uploaded {} (ratio {:.2})",
                        fmt_eta(t.as_secs_f64()),
                        human(o.uploaded),
                        o.uploaded as f64 / o.bytes.max(1) as f64
                    );
                } else if o.uploaded > 0 {
                    println!(
                        "Uploaded {} to other peers while downloading",
                        human(o.uploaded)
                    );
                }
                for w in &o.warnings {
                    println!("  warning: {w}");
                }
            }
            let inst = match &o.extracted {
                Some(rep) => installed_archive(args, rep),
                None => rivet_core::install::Installed {
                    source: args.spec.url.clone(),
                    root: abs(&args.spec.dest_dir),
                    files: o.installed.clone(),
                    dirs: o.created_dirs.clone(),
                },
            };
            after_install(args, inst)
        }
        Err(e) => fail(e),
    };
    print_stats(args.stats, t0);
    code
}
