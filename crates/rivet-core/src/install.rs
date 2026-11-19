//! Post-install (all opt-in): an install record listing every file, an
//! Apps & Features entry with an uninstaller, Start Menu / desktop
//! shortcuts, PATH, portable mode, and a command to run afterwards.
//!
//! The record (`<install>\.rivet\install.txt`) is what uninstalling works
//! from: it removes exactly the files the install wrote, and keeps any file
//! that changed since (it may be a save game or an edited config).

use crate::{Error, ErrorKind, Result};
use rivet_platform::shell;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const RECORD: &str = "install.txt";
pub const UNINSTALLER: &str = "uninstall.exe";

/// What to do after a successful install.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PostInstall {
    /// Name in Apps & Features and on shortcuts (default: from the source).
    pub name: Option<String>,
    /// Program the shortcuts start, relative to the install folder; None =
    /// the only .exe at the top of the install.
    pub shortcut_target: Option<String>,
    pub start_menu: bool,
    pub desktop: bool,
    /// Folders (relative to the install folder) added to the user's PATH.
    pub path_dirs: Vec<String>,
    /// Apps & Features entry, with an uninstaller in the install folder.
    pub uninstall_entry: bool,
    /// Write the install record even without an Apps & Features entry.
    pub record: bool,
    /// Write nothing outside the install folder.
    pub portable: bool,
    /// Run after the install, in the install folder. Only ever what the user
    /// typed: never something from a download or a preset.
    pub run: Option<String>,
}

impl PostInstall {
    pub fn is_empty(&self) -> bool {
        !self.start_menu
            && !self.desktop
            && self.path_dirs.is_empty()
            && !self.uninstall_entry
            && !self.record
            && self.run.is_none()
    }

    fn wants_record(&self) -> bool {
        self.record
            || self.uninstall_entry
            || self.start_menu
            || self.desktop
            || !self.path_dirs.is_empty()
    }

    /// Check the options before anything is downloaded.
    pub fn validate(&self, dest: &Path, route_targets: &[PathBuf]) -> Result<()> {
        if !self.portable {
            return Ok(());
        }
        let outside = |what: &str| {
            Err(Error::new(
                ErrorKind::Usage,
                format!(
                    "Portable mode writes nothing outside the install folder, so {what} can't be used with it"
                ),
            ))
        };
        if self.start_menu || self.desktop {
            return outside("shortcuts");
        }
        if !self.path_dirs.is_empty() {
            return outside("adding to PATH");
        }
        if self.uninstall_entry {
            return outside("an Apps & Features entry");
        }
        let d = norm(dest);
        if let Some(t) = route_targets.iter().find(|t| !norm(t).starts_with(&d)) {
            return outside(&format!("the route to {}", t.display()));
        }
        Ok(())
    }
}

fn norm(p: &Path) -> String {
    let a = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut s = a.to_string_lossy().to_lowercase().replace('/', "\\");
    if !s.ends_with('\\') {
        s.push('\\');
    }
    s
}

/// What an install wrote.
#[derive(Clone, Debug, Default)]
pub struct Installed {
    pub source: String,
    /// The install folder (shortcuts and PATH folders are relative to it).
    pub root: PathBuf,
    /// Every file in place: (path, size).
    pub files: Vec<(PathBuf, u64)>,
    /// Folders the install created.
    pub dirs: Vec<PathBuf>,
}

/// The install record.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Record {
    pub name: String,
    pub source: String,
    pub root: PathBuf,
    /// Apps & Features key, when registered.
    pub key: Option<String>,
    /// (path, size, modified seconds since 1970)
    pub files: Vec<(PathBuf, u64, u64)>,
    pub dirs: Vec<PathBuf>,
    pub shortcuts: Vec<PathBuf>,
    pub path_dirs: Vec<PathBuf>,
}

fn mtime(p: &Path) -> u64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

impl Record {
    pub fn to_text(&self) -> String {
        let mut s = format!(
            "# Rivet install record. To uninstall: rivet-cli --uninstall \"<this file>\"\n\
             # (or Apps & Features). Lines: N name, S source, R root, K registry key,\n\
             # F size mtime path, D folder, L shortcut, P PATH folder.\n\
             N {}\nS {}\nR {}\n",
            self.name,
            self.source,
            self.root.display()
        );
        if let Some(k) = &self.key {
            s.push_str(&format!("K {k}\n"));
        }
        for (p, size, t) in &self.files {
            s.push_str(&format!("F {size} {t} {}\n", p.display()));
        }
        for p in &self.dirs {
            s.push_str(&format!("D {}\n", p.display()));
        }
        for p in &self.shortcuts {
            s.push_str(&format!("L {}\n", p.display()));
        }
        for p in &self.path_dirs {
            s.push_str(&format!("P {}\n", p.display()));
        }
        s
    }

    pub fn parse(text: &str) -> Result<Record> {
        let mut r = Record::default();
        let bad = |n: usize| {
            Error::new(
                ErrorKind::Usage,
                format!("The install record is damaged (line {n})"),
            )
        };
        for (n, line) in text.lines().enumerate() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let (tag, rest) = line.split_once(' ').ok_or_else(|| bad(n + 1))?;
            match tag {
                "N" => r.name = rest.to_string(),
                "S" => r.source = rest.to_string(),
                "R" => r.root = PathBuf::from(rest),
                "K" => r.key = Some(rest.to_string()),
                "F" => {
                    let mut it = rest.splitn(3, ' ');
                    let size = it
                        .next()
                        .and_then(|v| v.parse().ok())
                        .ok_or_else(|| bad(n + 1))?;
                    let t = it
                        .next()
                        .and_then(|v| v.parse().ok())
                        .ok_or_else(|| bad(n + 1))?;
                    let p = it.next().ok_or_else(|| bad(n + 1))?;
                    r.files.push((PathBuf::from(p), size, t));
                }
                "D" => r.dirs.push(PathBuf::from(rest)),
                "L" => r.shortcuts.push(PathBuf::from(rest)),
                "P" => r.path_dirs.push(PathBuf::from(rest)),
                _ => return Err(bad(n + 1)),
            }
        }
        if r.root.as_os_str().is_empty() {
            return Err(bad(0));
        }
        Ok(r)
    }
}

/// What `finish` did.
#[derive(Clone, Debug, Default)]
pub struct Finished {
    pub record: Option<PathBuf>,
    pub shortcuts: Vec<PathBuf>,
    pub path_added: Vec<PathBuf>,
    pub entry: Option<String>,
    pub ran: Option<String>,
    pub warnings: Vec<String>,
}

/// A name for the install: the option, else the source's file name stem.
pub fn display_name(p: &PostInstall, source: &str) -> String {
    if let Some(n) = p.name.as_ref().filter(|n| !n.trim().is_empty()) {
        return n.trim().to_string();
    }
    let last = source
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_string();
    let l = last.to_ascii_lowercase();
    for e in [
        ".tar.gz", ".tar.xz", ".tar.zst", ".zip", ".7z", ".tgz", ".txz", ".torrent", ".gz", ".xz",
        ".zst",
    ] {
        if l.ends_with(e) {
            return last[..last.len() - e.len()].to_string();
        }
    }
    if last.is_empty() {
        "Rivet install".into()
    } else {
        last
    }
}

/// The program shortcuts start: the option, or the only .exe closest to the
/// top of the install.
fn shortcut_target(p: &PostInstall, inst: &Installed) -> Result<PathBuf> {
    if let Some(t) = &p.shortcut_target {
        let full = inst.root.join(t);
        if !full.is_file() {
            return Err(Error::new(
                ErrorKind::Usage,
                format!(
                    "The shortcut target {} isn't in the install",
                    full.display()
                ),
            ));
        }
        return Ok(full);
    }
    let exes: Vec<&PathBuf> = inst
        .files
        .iter()
        .map(|(p, _)| p)
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")))
        .collect();
    let depth = |p: &&PathBuf| {
        p.strip_prefix(&inst.root)
            .map_or(usize::MAX, |r| r.components().count())
    };
    let Some(min) = exes.iter().map(depth).min() else {
        return Err(Error::new(
            ErrorKind::Usage,
            "The install has no .exe for a shortcut; name the program with --shortcut-target",
        ));
    };
    let top: Vec<&&PathBuf> = exes.iter().filter(|p| depth(p) == min).collect();
    match top.as_slice() {
        [one] => Ok((**one).clone()),
        _ => Err(Error::new(
            ErrorKind::Usage,
            format!(
                "The install has {} programs at the same level; choose one with --shortcut-target",
                top.len()
            ),
        )),
    }
}

fn key_for(root: &Path) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in norm(root).bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    format!("Rivet-{:016x}", h)
}

/// Do the post-install steps. `exe` is the running Rivet executable (copied
/// as the uninstaller for an Apps & Features entry).
pub fn finish(p: &PostInstall, inst: &Installed, exe: &Path) -> Result<Finished> {
    let mut out = Finished::default();
    let name = display_name(p, &inst.source);
    let state = inst.root.join(crate::download::STATE_DIR);
    let disk = |what: String| move |e| Error::disk(what, e);

    let mut rec = Record {
        name: name.clone(),
        source: inst.source.clone(),
        root: inst.root.clone(),
        key: None,
        files: inst
            .files
            .iter()
            .map(|(f, s)| (f.clone(), *s, mtime(f)))
            .collect(),
        dirs: inst.dirs.clone(),
        shortcuts: Vec::new(),
        path_dirs: Vec::new(),
    };

    if !p.portable && (p.start_menu || p.desktop) {
        let target = shortcut_target(p, inst)?;
        let workdir = target.parent().unwrap_or(&inst.root).to_path_buf();
        let file = format!("{}.lnk", crate::names::sanitize_file_name(&name));
        for (on, place) in [
            (p.start_menu, shell::Place::StartMenu),
            (p.desktop, shell::Place::Desktop),
        ] {
            if !on {
                continue;
            }
            let link = shell::folder(place)
                .map_err(disk("Couldn't find the shortcut folder".into()))?
                .join(&file);
            shell::create_shortcut(&link, &target, &workdir, &name).map_err(disk(format!(
                "Couldn't create the shortcut {}",
                link.display()
            )))?;
            rec.shortcuts.push(link.clone());
            out.shortcuts.push(link);
        }
    }
    if !p.portable {
        for d in &p.path_dirs {
            let full = inst.root.join(d);
            if !full.is_dir() {
                return Err(Error::new(
                    ErrorKind::Usage,
                    format!(
                        "{} isn't a folder of the install, so it can't go on PATH",
                        full.display()
                    ),
                ));
            }
            shell::path_add(&full).map_err(disk("Couldn't change the user's PATH".into()))?;
            rec.path_dirs.push(full.clone());
            out.path_added.push(full);
        }
    }
    if p.wants_record() {
        std::fs::create_dir_all(&state)
            .map_err(disk(format!("Couldn't create {}", state.display())))?;
        let record = state.join(RECORD);
        if p.uninstall_entry && !p.portable {
            let un = state.join(UNINSTALLER);
            std::fs::copy(exe, &un).map_err(disk("Couldn't copy the uninstaller".into()))?;
            let key = key_for(&inst.root);
            let cmd = format!("\"{}\" --uninstall \"{}\"", un.display(), record.display());
            let bytes: u64 = inst.files.iter().map(|(_, s)| s).sum();
            let icon = p
                .shortcut_target
                .as_ref()
                .map(|t| inst.root.join(t))
                .or_else(|| shortcut_target(p, inst).ok());
            shell::register_uninstall(&shell::UninstallEntry {
                key: &key,
                name: &name,
                location: &inst.root,
                uninstall: &cmd,
                quiet_uninstall: &format!("{cmd} --quiet"),
                icon: icon.as_deref(),
                size_kib: (bytes / 1024).min(u32::MAX as u64) as u32,
            })
            .map_err(disk("Couldn't add the Apps & Features entry".into()))?;
            rec.key = Some(key.clone());
            out.entry = Some(key);
        }
        std::fs::write(&record, rec.to_text())
            .map_err(disk(format!("Couldn't write {}", record.display())))?;
        out.record = Some(record);
    }
    if let Some(cmd) = p.run.as_ref().filter(|c| !c.trim().is_empty()) {
        match run_command(cmd, &inst.root) {
            Ok(()) => out.ran = Some(cmd.clone()),
            Err(e) => out.warnings.push(format!("couldn't run \"{cmd}\": {e}")),
        }
    }
    Ok(out)
}

/// Start `cmd` (through cmd.exe, in `dir`) without waiting for it.
fn run_command(cmd: &str, dir: &Path) -> std::io::Result<()> {
    let mut c = std::process::Command::new("cmd.exe");
    c.current_dir(dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // cmd.exe parses its own command line: pass the user's text as is
        // (Rust's quoting for normal programs would garble it).
        c.raw_arg("/c").raw_arg(cmd);
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW (for cmd itself)
    }
    #[cfg(not(windows))]
    c.arg("/c").arg(cmd);
    c.spawn().map(|_| ())
}

/// What uninstalling did.
#[derive(Clone, Debug, Default)]
pub struct Uninstalled {
    pub name: String,
    pub removed: u64,
    /// Changed since the install (kept).
    pub kept: Vec<PathBuf>,
    /// Already gone.
    pub missing: u64,
    pub warnings: Vec<String>,
}

/// Remove an install from its record. Files that changed since the install
/// are kept and reported. `keep_uninstaller` leaves the uninstaller in place
/// (it can't delete itself while running; see [`relaunch_from_temp`]).
pub fn uninstall(record: &Path) -> Result<Uninstalled> {
    uninstall_inner(record, None)
}

/// Does removing this install need administrator rights (its record is in
/// a folder this user can't change)?
pub fn needs_elevation(record: &Path) -> bool {
    !rivet_platform::storage::is_elevated()
        && record
            .parent()
            .is_some_and(|d| !rivet_platform::elevate::can_write(d))
}

/// Uninstall with administrator rights. Stricter than [`uninstall`]: the
/// record must be `<install>\.rivet\install.txt` in a place only
/// administrators can change (under Program Files or Windows), so nobody
/// else can have written it, and only files inside that install folder are
/// removed.
pub fn uninstall_elevated(record: &Path) -> Result<Uninstalled> {
    let refuse = |why: &str| {
        Error::new(
            ErrorKind::Usage,
            format!("Won't uninstall {} with administrator rights: {why}", record.display()),
        )
    };
    let rec = std::path::absolute(record).map_err(|_| refuse("unusable path"))?;
    let state = rec.parent().ok_or_else(|| refuse("unusable path"))?;
    let root = state.parent().ok_or_else(|| refuse("unusable path"))?;
    if rec.file_name().is_none_or(|n| n != RECORD)
        || state.file_name().is_none_or(|n| n != crate::download::STATE_DIR)
    {
        return Err(refuse("not an install record"));
    }
    if !crate::route::layout::needs_admin(root) {
        return Err(refuse("the install isn't in a folder only administrators can change"));
    }
    uninstall_inner(&rec, Some(root))
}

/// Is `p` inside `root` (Windows paths: case doesn't matter)?
fn inside(p: &Path, root: &Path) -> bool {
    let low = |x: &Path| x.to_string_lossy().replace('/', "\\").to_lowercase();
    let (p, r) = (low(p), low(root));
    let r = r.trim_end_matches('\\');
    p.starts_with(&format!("{r}\\")) && !p.contains("\\..\\")
}

fn uninstall_inner(record: &Path, only_inside: Option<&Path>) -> Result<Uninstalled> {
    let text = std::fs::read_to_string(record).map_err(|e| {
        Error::disk(
            format!("Couldn't read the install record {}", record.display()),
            e,
        )
    })?;
    let rec = Record::parse(&text)?;
    let mut out = Uninstalled {
        name: rec.name.clone(),
        ..Default::default()
    };
    for (p, size, t) in &rec.files {
        if let Some(root) = only_inside
            && !inside(p, root)
        {
            out.warnings.push(format!(
                "left {} (outside the install folder; remove it yourself if you want)",
                p.display()
            ));
            continue;
        }
        match std::fs::metadata(p) {
            Err(_) => out.missing += 1,
            Ok(m) if m.len() != *size || mtime(p) != *t => out.kept.push(p.clone()),
            Ok(_) => match std::fs::remove_file(p) {
                Ok(()) => out.removed += 1,
                Err(e) => out
                    .warnings
                    .push(format!("couldn't remove {}: {e}", p.display())),
            },
        }
    }
    for l in &rec.shortcuts {
        let _ = std::fs::remove_file(l);
    }
    for d in &rec.path_dirs {
        if let Err(e) = shell::path_remove(d) {
            out.warnings
                .push(format!("couldn't take {} off PATH: {e}", d.display()));
        }
    }
    if let Some(k) = &rec.key
        && let Err(e) = shell::unregister_uninstall(k)
    {
        out.warnings
            .push(format!("couldn't remove the Apps & Features entry: {e}"));
    }
    let state = rec.root.join(crate::download::STATE_DIR);
    let _ = std::fs::remove_file(record);
    // The uninstaller may still be running from here; retry briefly.
    for _ in 0..50 {
        match std::fs::remove_file(state.join(UNINSTALLER)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                std::thread::sleep(std::time::Duration::from_millis(100))
            }
            _ => break,
        }
    }
    let _ = std::fs::remove_dir(&state);
    // Folders the install created, deepest first, if now empty.
    let mut dirs = rec.dirs.clone();
    if let Some(root) = only_inside {
        dirs.retain(|d| inside(d, root));
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        let _ = std::fs::remove_dir(d);
    }
    let _ = std::fs::remove_dir(&rec.root);
    Ok(out)
}

/// Run this uninstaller again with administrator rights (Windows asks) and
/// wait for it. Returns its exit code.
pub fn uninstall_as_admin(record: &Path, owner: Option<isize>) -> Result<u32> {
    let exe = std::env::current_exe().map_err(|e| Error::disk("Couldn't find the uninstaller", e))?;
    let params = format!("--uninstall \"{}\" --elevated --quiet", record.display());
    let p = rivet_platform::elevate::run_elevated(&exe, &params, owner).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            Error::new(
                ErrorKind::Usage,
                "This program was installed with administrator rights; removing it needs them too, and the request was declined",
            )
        } else {
            Error::new(ErrorKind::Other, format!("Couldn't start the uninstaller: {e}"))
        }
    })?;
    Ok(p.wait(std::time::Duration::from_secs(600)).unwrap_or(1))
}

/// An uninstaller inside the install folder can't delete itself: copy it to
/// the temp folder and run the copy instead. Returns true when the copy was
/// started (the caller exits).
pub fn relaunch_from_temp(record: &Path, extra: &[&str]) -> Result<bool> {
    let exe =
        std::env::current_exe().map_err(|e| Error::disk("Couldn't find the uninstaller", e))?;
    let in_state_dir = exe
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n == crate::download::STATE_DIR);
    if !in_state_dir {
        return Ok(false);
    }
    let tmp = std::env::temp_dir().join(format!("rivet-uninstall-{}.exe", std::process::id()));
    std::fs::copy(&exe, &tmp).map_err(|e| Error::disk("Couldn't prepare the uninstaller", e))?;
    std::process::Command::new(&tmp)
        .arg("--uninstall")
        .arg(record)
        .arg("--from-temp")
        .args(extra)
        .spawn()
        .map_err(|e| Error::disk("Couldn't start the uninstaller", e))?;
    Ok(true)
}

/// The temp copy deletes itself shortly after it exits.
pub fn delete_self_later() {
    if let Ok(exe) = std::env::current_exe() {
        let mut c = std::process::Command::new("cmd.exe");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.raw_arg(format!(
                "/c ping -n 3 127.0.0.1 >nul & del /f /q \"{}\"",
                exe.display()
            ));
            c.creation_flags(0x0800_0000);
        }
        let _ = c.spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_round_trip() {
        let r = Record {
            name: "My Game".into(),
            source: "https://example.com/g.zip".into(),
            root: PathBuf::from(r"D:\Games\My Game"),
            key: Some("Rivet-0123".into()),
            files: vec![(
                PathBuf::from(r"D:\Games\My Game\a b.exe"),
                10,
                1_700_000_000,
            )],
            dirs: vec![PathBuf::from(r"D:\Games\My Game\data")],
            shortcuts: vec![PathBuf::from(r"C:\x\My Game.lnk")],
            path_dirs: vec![PathBuf::from(r"D:\Games\My Game")],
        };
        assert_eq!(Record::parse(&r.to_text()).unwrap(), r);
        assert!(Record::parse("X nonsense").is_err());
    }

    #[test]
    fn names_and_portable_checks() {
        let p = PostInstall::default();
        assert_eq!(
            display_name(&p, "https://x.example/dl/Cool-Tool-1.2.tar.gz?y=1"),
            "Cool-Tool-1.2"
        );
        let named = PostInstall {
            name: Some(" Game ".into()),
            ..Default::default()
        };
        assert_eq!(display_name(&named, "x.zip"), "Game");
        let portable = PostInstall {
            portable: true,
            desktop: true,
            ..Default::default()
        };
        assert!(portable.validate(Path::new(r"D:\G"), &[]).is_err());
        let portable = PostInstall {
            portable: true,
            ..Default::default()
        };
        assert!(
            portable
                .validate(Path::new(r"D:\G"), &[PathBuf::from(r"D:\G\data")])
                .is_ok()
        );
        assert!(
            portable
                .validate(Path::new(r"D:\G"), &[PathBuf::from(r"E:\Bulk")])
                .is_err()
        );
        assert!(PostInstall::default().is_empty());
    }
}

#[cfg(test)]
mod elevated_tests {
    use super::*;

    #[test]
    fn elevated_uninstall_only_trusts_protected_records() {
        // A record in a folder anyone can write: refused before reading it.
        let tmp = std::env::temp_dir().join(format!("rivet-elev-{}", std::process::id()));
        let rec = tmp.join(crate::download::STATE_DIR).join(RECORD);
        let e = uninstall_elevated(&rec).unwrap_err();
        assert!(e.message.contains("only administrators"), "{}", e.message);
        let e = uninstall_elevated(&tmp.join("install.txt")).unwrap_err();
        assert!(e.message.contains("not an install record"), "{}", e.message);
        // Containment, case-insensitively, without "..".
        let root = Path::new(r"C:\Program Files\App");
        assert!(inside(Path::new(r"c:\program files\app\bin\x.exe"), root));
        assert!(!inside(Path::new(r"C:\Program Files\App2\x.exe"), root));
        assert!(!inside(Path::new(r"C:\Program Files\App\..\Other\x"), root));
        assert!(!inside(Path::new(r"C:\Windows\x.dll"), root));
    }
}
