//! rivet.exe: the native Windows GUI. Shares the engine with rivet-cli.
//!
//!   rivet.exe [SOURCE] [--dest DIR] [--start] [--exit-when-done]
//!             [--theme light|dark] [--details] [--limits] [--tab files|pick|routes|queue|after]
//!             [--preset FILE.rivet.toml] [--queue FILE] [--then sleep|shutdown]
//!             [--verify | --repair]
//!             [--start-menu] [--desktop] [--uninstall-entry] [--portable]
//!             [--name N] [--shortcut-target P] [--add-to-path DIR] [--run CMD]
//!             [--auto RULES] [--game-apps LIST] [--busy-cpu N] [--busy-disk N]
//!             [--cpu-target N] [--schedule ENTRY]
//!   rivet.exe --uninstall RECORD [--quiet]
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
                    Some("queue") => 3,
                    Some("after") => 4,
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
            "--preset" => a.preset = it.next().map(Into::into),
            "--name" => a.post.name = it.next(),
            "--start-menu" => a.post.start_menu = true,
            "--desktop" => a.post.desktop = true,
            "--shortcut-target" => a.post.shortcut_target = it.next(),
            "--add-to-path" => a.post.path_dirs.extend(it.next()),
            "--uninstall-entry" => a.post.uninstall_entry = true,
            "--portable" => a.post.portable = true,
            "--run" => a.post.run = it.next(),
            "--defender-exclusion" => a.defender = true,
            "--auto" => {
                if let Some(v) = it.next() {
                    let _ = a.auto.parse_reactions(&v);
                }
            }
            "--game-apps" => a.auto.game_apps.extend(
                it.next()
                    .unwrap_or_default()
                    .split([',', ';'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
            ),
            "--busy-cpu" => a.auto.busy_cpu = it.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--busy-disk" => a.auto.busy_disk = it.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--cpu-target" => {
                a.auto.cpu_target = it.next().and_then(|v| v.parse().ok()).unwrap_or(0).min(100)
            }
            "--schedule" => {
                if let Some(e) = it.next().and_then(|v| rivet_core::auto::ScheduleEntry::parse(&v).ok()) {
                    a.auto.schedule.push(e);
                }
            }
            "--verify" => a.check = rivet_core::extract::Check::Verify,
            "--repair" => a.check = rivet_core::extract::Check::Repair,
            "--then" => {
                a.then = it
                    .next()
                    .and_then(|v| rivet_platform::power::AfterJob::parse(&v))
                    .unwrap_or(rivet_platform::power::AfterJob::Nothing)
            }
            "--queue" => {
                if let Some(text) = it.next().and_then(|f| std::fs::read_to_string(f).ok()) {
                    a.queue.extend(
                        text.lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty() && !l.starts_with('#'))
                            .map(String::from),
                    );
                }
            }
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

/// `rivet.exe --uninstall RECORD [--quiet]` (what Apps & Features runs).
#[cfg(windows)]
fn uninstall(argv: &[String]) -> i32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_YESNO, MessageBoxW,
    };
    let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let message = |text: &str, flags| {
        let (t, c) = (w(text), w("Rivet"));
        // SAFETY: valid NUL-terminated strings.
        unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), flags) }
    };
    let pos = argv.iter().position(|a| a == "--uninstall").unwrap();
    let Some(record) = argv.get(pos + 1).map(std::path::PathBuf::from) else {
        return 2;
    };
    let quiet = argv.iter().any(|a| a == "--quiet");
    if argv.iter().any(|a| a == "--elevated") {
        // The copy started through UAC below: no windows of its own.
        return match rivet_core::install::uninstall_elevated(&record) {
            Ok(_) => 0,
            Err(e) => app::exit_code(e.kind),
        };
    }
    if !argv.iter().any(|a| a == "--from-temp") {
        // Ask once (the user started this), then hand over to a temp copy
        // that can delete this one.
        if !quiet {
            let name = std::fs::read_to_string(&record)
                .ok()
                .and_then(|t| rivet_core::install::Record::parse(&t).ok())
                .map(|r| r.name)
                .unwrap_or_else(|| "this program".into());
            let q = format!(
                "Uninstall {name}?\n\nThis removes the files it installed. Files that changed since (saves, settings) are kept."
            );
            if message(&q, MB_YESNO | MB_ICONQUESTION) != IDYES {
                return 0;
            }
        }
        let extra = ["--quiet", "--confirmed"];
        match rivet_core::install::relaunch_from_temp(
            &record,
            if quiet { &extra[..1] } else { &extra[1..] },
        ) {
            Ok(true) => return 0,
            Ok(false) => {}
            Err(e) => {
                if !quiet {
                    message(&e.to_string(), MB_OK | MB_ICONWARNING);
                }
                return app::exit_code(e.kind);
            }
        }
    }
    if rivet_core::install::needs_elevation(&record) {
        let r = rivet_core::install::uninstall_as_admin(&record, None);
        if argv.iter().any(|a| a == "--from-temp") {
            rivet_core::install::delete_self_later();
        }
        let msg = match &r {
            Ok(0) => None,
            Ok(code) => Some(format!("The uninstall with administrator rights failed (exit code {code}).")),
            Err(e) => Some(e.to_string()),
        };
        if !quiet {
            match &msg {
                None => message("The program was uninstalled.", MB_OK | MB_ICONINFORMATION),
                Some(m) => message(m, MB_OK | MB_ICONWARNING),
            };
        }
        return match r {
            Ok(c) => c as i32,
            Err(e) => app::exit_code(e.kind),
        };
    }
    let r = rivet_core::install::uninstall(&record);
    if argv.iter().any(|a| a == "--from-temp") {
        rivet_core::install::delete_self_later();
    }
    match r {
        Ok(u) => {
            if !quiet {
                let mut t = format!("{} was uninstalled ({} files removed).", u.name, u.removed);
                if !u.kept.is_empty() {
                    t.push_str(&format!(
                        "\n\nKept {} files that changed since the install, in {}.",
                        u.kept.len(),
                        u.kept[0]
                            .parent()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default()
                    ));
                }
                message(&t, MB_OK | MB_ICONINFORMATION);
            }
            0
        }
        Err(e) => {
            if !quiet {
                message(&e.to_string(), MB_OK | MB_ICONWARNING);
            }
            app::exit_code(e.kind)
        }
    }
}

#[cfg(windows)]
fn main() {
    let argv: Vec<String> = std::env::args().collect();
    if argv.iter().any(|a| a == "--uninstall") {
        std::process::exit(uninstall(&argv));
    }
    let code = app::run(parse_args());
    std::process::exit(code);
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The Rivet GUI is Windows-only for now; use rivet-cli.");
}
