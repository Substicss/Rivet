//! rivet.exe: the native Windows GUI. Shares the engine with rivet-cli.
//!
//!   rivet.exe [SOURCE] [--dest DIR] [--start] [--exit-when-done]
//!             [--theme light|dark] [--details] [--limits] [--tab files|pick|routes]
//!             [--snapshot FILE.bmp [--snapshot-when planned|running|done]]
//!
//! SOURCE (a link, magnet link, .torrent or archive) can also be dropped on
//! the exe or the window. `--start` starts as soon as the source is looked
//! up; `--exit-when-done` closes with the CLI's exit codes (scripted use and
//! tests). RIVET_GUI_PROBE=<file> records start-up time and memory.
#![cfg_attr(not(test), windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod dialogs;
mod job;
mod model;
mod procbar;
mod theme;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn parse_args() -> app::Args {
    let mut a = app::Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--dest" | "-d" => a.dest = it.next().map(Into::into),
            "--start" => a.start = true,
            "--exit-when-done" => a.exit_when_done = true,
            "--details" => a.details = true,
            "--limits" => a.limits = true,
            "--tab" => {
                a.details = true;
                a.tab = match it.next().as_deref() {
                    Some("pick") => 1,
                    Some("routes") => 2,
                    _ => 0,
                }
            }
            "--theme" => {
                a.theme = match it.next().as_deref() {
                    Some("dark") => Some(true),
                    Some("light") => Some(false),
                    _ => None,
                }
            }
            "--snapshot" => a.snapshot = it.next().map(Into::into),
            "--snapshot-when" => {
                a.snapshot_when = match it.next().as_deref() {
                    Some("planned") => Some(app::When::Planned),
                    Some("running") => Some(app::When::Running),
                    Some("done") => Some(app::When::Done),
                    _ => None,
                }
            }
            s if a.source.is_none() && !s.starts_with("--") => a.source = Some(s.to_string()),
            _ => {}
        }
    }
    a.probe = std::env::var_os("RIVET_GUI_PROBE").map(Into::into);
    a
}

#[cfg(windows)]
fn main() {
    let code = app::run(parse_args());
    std::process::exit(code);
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The Rivet GUI is Windows-only for now; use rivet-cli.");
}
