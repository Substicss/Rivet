//! Build and release tasks.
//!
//!   cargo xtask dist [--full]         release build -> dist/lite/ (or dist/full/), enforce size budget
//!   cargo xtask package [--full]      dist + itch.io-ready folder and zip
//!   cargo xtask package --butler user/game:windows
//!                                     ...and upload with itch.io's `butler push`
//!
//! `lite` is HTTP + archives (budget 3 MiB per exe). `full` adds torrents and
//! magnet links (budget 6 MiB); it builds into its own target folder so the
//! two never overwrite each other.

use std::path::{Path, PathBuf};
use std::process::{Command, exit};

const MIB: u64 = 1024 * 1024;

struct Variant {
    name: &'static str,
    budget: u64,
    features: &'static [&'static str],
    target_dir: &'static str,
}

const LITE: Variant = Variant {
    name: "lite",
    budget: 3 * MIB,
    features: &[],
    target_dir: "target",
};

const FULL: Variant = Variant {
    name: "full",
    budget: 6 * MIB,
    features: &["--features", "rivet-cli/torrent,rivet-gui/torrent"],
    target_dir: "target/full",
};
const VERSION: &str = env!("CARGO_PKG_VERSION");
const EXES: [&str; 2] = ["rivet.exe", "rivet-cli.exe"];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|a| a == name);
    let value = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let v = if flag("--full") { &FULL } else { &LITE };
    match args.first().map(String::as_str) {
        Some("dist") => {
            dist(v);
        }
        Some("package") => {
            let dir = dist(v);
            package(v, &dir, value("--butler").as_deref());
        }
        _ => {
            eprintln!(
                "usage:\n  cargo xtask dist [--full]\n  cargo xtask package [--full] [--butler <user/game:channel>]"
            );
            exit(2);
        }
    }
}

fn die(msg: &str) -> ! {
    eprintln!("error: {msg}");
    exit(1);
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Release build of both executables into dist/<variant>, with the size budget check.
fn dist(v: &Variant) -> PathBuf {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let root = root();
    let ok = Command::new(cargo)
        .args(["build", "--release", "-p", "rivet-cli", "-p", "rivet-gui"])
        .args(v.features)
        .arg("--target-dir")
        .arg(root.join(v.target_dir))
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        die("release build failed");
    }
    let out = root.join("dist").join(v.name);
    std::fs::create_dir_all(&out).unwrap();
    let mut over = false;
    println!(
        "{:<16} {:>12} {:>10}  {} build, budget {:.2} MiB",
        "binary",
        "bytes",
        "MiB",
        v.name,
        v.budget as f64 / 1048576.0
    );
    for exe in EXES {
        let src = root.join(v.target_dir).join("release").join(exe);
        let len = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
        std::fs::copy(&src, out.join(exe)).expect("copy to dist");
        let flag = if len > v.budget { "  OVER BUDGET" } else { "" };
        over |= len > v.budget;
        println!("{exe:<16} {len:>12} {:>10.3}{flag}", len as f64 / 1048576.0);
    }
    if over {
        die("size budget exceeded");
    }
    out
}

const PLAYER_README: &str = "\
Rivet {VERSION}: fast, resumable downloads straight to their destination
======================================================================

rivet.exe      The app: paste a link or drop a file, choose a folder, press Start
rivet-cli.exe  Command-line tool

Quick start (Command Prompt or PowerShell, in this folder):

    rivet-cli https://example.com/big.iso --dest D:\\Downloads
    rivet-cli https://example.com/tool.zip --dest C:\\Tools --sha256 <hash>
    rivet-cli https://example.com/big.iso --mirror https://mirror.example.org/big.iso
    rivet-cli https://example.com/game.zip --dest D:\\Games\\Game     (extracts while downloading)
    rivet-cli C:\\Downloads\\package.7z --dest C:\\Apps\\Package       (extracts a local archive)
{TORRENT}    rivet-cli --help

Ctrl+C stops a download and keeps the partial file. Run the same command again
to resume it.

Rivet only connects to the links you give it{PEERS}. No telemetry, no ads, no installer.
";

// No `\` line continuation here: it would eat the first line's indent.
const TORRENT_EXAMPLES: &str = concat!(
    "    rivet-cli \"magnet:?xt=urn:btih:...\" --dest D:\\Downloads            (torrent / magnet link)\n",
    "    rivet-cli game.torrent --dest D:\\Games --include \"*.exe;*.dll;data/**\"\n",
);

const ITCH_TOML: &str = "\
# itch.io app manifest: https://itch.io/docs/itch/integrating/manifest.html
[[actions]]
name = \"Rivet\"
path = \"rivet.exe\"
";

/// Folder + zip laid out for itch.io (upload either; butler prefers the folder).
fn package(v: &Variant, dist: &Path, butler: Option<&str>) {
    let root = root();
    let full = v.name == "full";
    let name = if full {
        format!("rivet-{VERSION}-full-windows-x64")
    } else {
        format!("rivet-{VERSION}-windows-x64")
    };
    let stage = root.join("dist").join("itch").join(&name);
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).unwrap();
    for exe in EXES {
        std::fs::copy(dist.join(exe), stage.join(exe)).expect("copy exe");
    }
    std::fs::write(
        stage.join("README.txt"),
        PLAYER_README
            .replace("{VERSION}", VERSION)
            .replace("{TORRENT}", if full { TORRENT_EXAMPLES } else { "" })
            .replace(
                "{PEERS}",
                if full {
                    " (and, for torrents, to the swarm's peers, its trackers and the DHT)"
                } else {
                    ""
                },
            )
            .replace('\n', "\r\n"),
    )
    .unwrap();
    std::fs::write(stage.join(".itch.toml"), ITCH_TOML).unwrap();
    for lic in ["LICENSE", "LICENSE.txt", "LICENSE-MIT", "LICENSE-APACHE"] {
        if root.join(lic).exists() {
            std::fs::copy(root.join(lic), stage.join(lic)).unwrap();
        }
    }

    // Windows 10+ ships bsdtar, which writes zip files with -a.
    let zip = root.join("dist").join(format!("{name}.zip"));
    let _ = std::fs::remove_file(&zip);
    let ok = Command::new("tar")
        .arg("-a")
        .arg("-c")
        .arg("-f")
        .arg(&zip)
        .arg("-C")
        .arg(stage.parent().unwrap())
        .arg(&name)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        die("creating the zip failed (tar.exe not found?)");
    }
    let zlen = std::fs::metadata(&zip).map(|m| m.len()).unwrap_or(0);
    println!("itch.io folder: {}", stage.display());
    println!(
        "itch.io zip:    {} ({:.2} MiB)",
        zip.display(),
        zlen as f64 / 1048576.0
    );

    match butler {
        Some(target) => {
            let ok = Command::new("butler")
                .arg("push")
                .arg(&stage)
                .arg(target)
                .args(["--userversion", VERSION])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                die(
                    "butler push failed. Install butler (https://itch.io/docs/butler/) and run `butler login` first",
                );
            }
        }
        None => println!(
            "upload: drag the zip onto your itch.io project page, or run\n  cargo xtask package{} --butler <your-itch-user>/<project>:{}",
            if full { " --full" } else { "" },
            if full { "windows-full" } else { "windows" }
        ),
    }
    println!(
        "reminder: unsigned exes trigger SmartScreen and are blocked by Smart App Control; sign them before public release."
    );
}
