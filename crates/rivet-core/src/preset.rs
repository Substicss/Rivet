//! Presets: routes, picks, options and limits saved as a small TOML file
//! (`*.rivet.toml`), loaded by the CLI (`--preset`) and the GUI.
//!
//! Only a TOML subset is read and written: `key = value` lines with strings
//! (basic `"..."` or literal `'...'`), integers, floats, booleans and arrays
//! of strings, plus `#` comments. Unknown keys are reported, not ignored,
//! so a typo doesn't silently change a job.

use crate::download::Overwrite;
use crate::limits::{LimitSettings, Profile, parse_cores, parse_size};
use rivet_platform::limits::Priority;
use std::path::PathBuf;

/// Everything a preset can hold. `None` / empty = not set (the default or
/// the command line decides).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Preset {
    pub dest: Option<PathBuf>,
    pub overwrite: Option<Overwrite>,
    pub extract: Option<bool>,
    pub keep_archive: Option<bool>,
    pub link: Option<bool>,
    pub routes: Vec<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub profile: Option<Profile>,
    /// Explicit limits on top of the profile.
    pub limits: LimitOverrides,
    pub dht: Option<bool>,
    pub seed: Option<bool>,
    pub seed_ratio: Option<f64>,
    // Post-install. A command to run is deliberately not part of presets:
    // a shared preset must never make Rivet start a program.
    pub start_menu: Option<bool>,
    pub desktop: Option<bool>,
    pub shortcut: Option<String>,
    pub add_to_path: Vec<String>,
    pub uninstall_entry: Option<bool>,
    pub portable: Option<bool>,
    /// Automatic rules (pause/slow down, schedules, CPU target).
    pub auto: crate::auto::AutoRules,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LimitOverrides {
    pub download_bps: Option<u64>,
    pub upload_bps: Option<u64>,
    pub per_connection_bps: Option<u64>,
    pub disk_bps: Option<u64>,
    pub cpu_percent: Option<u32>,
    pub ram_bytes: Option<u64>,
    pub threads: Option<u32>,
    pub max_connections: Option<u32>,
    pub priority: Option<Priority>,
    pub background: Option<bool>,
    pub eco_qos: Option<bool>,
    pub io_low: Option<bool>,
    pub cores: Option<Vec<usize>>,
}

impl LimitOverrides {
    /// Every field taken from `s` (for saving the limits in effect).
    pub fn from_settings(s: &LimitSettings) -> Self {
        Self {
            download_bps: Some(s.download_bps),
            upload_bps: Some(s.upload_bps),
            per_connection_bps: Some(s.per_connection_bps),
            disk_bps: Some(s.disk_bps),
            cpu_percent: Some(s.cpu_percent),
            ram_bytes: Some(s.ram_bytes),
            threads: Some(s.threads),
            max_connections: Some(s.max_connections),
            priority: Some(s.priority),
            background: Some(s.background),
            eco_qos: Some(s.eco_qos),
            io_low: Some(s.io_low),
            cores: s.cores.clone(),
        }
    }

    /// Only the fields of `s` that differ from `base` (usually the
    /// profile's own settings), so a preset stays portable between PCs.
    pub fn changed_from(base: &LimitSettings, s: &LimitSettings) -> Self {
        let all = Self::from_settings(s);
        macro_rules! keep {
            ($($f:ident),*) => {
                Self { $($f: all.$f.filter(|_| s.$f != base.$f),)* cores: all.cores.filter(|_| s.cores != base.cores) }
            };
        }
        keep!(
            download_bps,
            upload_bps,
            per_connection_bps,
            disk_bps,
            cpu_percent,
            ram_bytes,
            threads,
            max_connections,
            priority,
            background,
            eco_qos,
            io_low
        )
    }

    pub fn apply(&self, s: &mut LimitSettings) {
        macro_rules! set {
            ($($f:ident),*) => {$(if let Some(v) = self.$f { s.$f = v; })*};
        }
        set!(
            download_bps,
            upload_bps,
            per_connection_bps,
            disk_bps,
            cpu_percent,
            ram_bytes,
            threads,
            max_connections,
            priority,
            background,
            eco_qos,
            io_low
        );
        if let Some(c) = &self.cores {
            s.cores = Some(c.clone());
        }
    }
}

impl Preset {
    /// The limits: the profile (Balanced if unset) plus explicit overrides.
    pub fn settings(&self) -> LimitSettings {
        let mut s = self.profile.unwrap_or(Profile::Balanced).settings();
        self.limits.apply(&mut s);
        s
    }
}

fn overwrite_name(o: Overwrite) -> &'static str {
    match o {
        Overwrite::Fail => "fail",
        Overwrite::Skip => "skip",
        Overwrite::Replace => "replace",
        Overwrite::Newer => "newer",
    }
}

pub fn parse_overwrite(s: &str) -> Option<Overwrite> {
    Some(match s.to_ascii_lowercase().as_str() {
        "fail" | "stop" => Overwrite::Fail,
        "skip" => Overwrite::Skip,
        "replace" => Overwrite::Replace,
        "newer" => Overwrite::Newer,
        _ => return None,
    })
}

pub fn priority_name(p: Priority) -> &'static str {
    match p {
        Priority::Idle => "idle",
        Priority::BelowNormal => "low",
        Priority::Normal => "normal",
        Priority::AboveNormal => "above",
        Priority::High => "high",
    }
}

pub fn parse_priority(s: &str) -> Option<Priority> {
    Some(match s.to_ascii_lowercase().as_str() {
        "idle" => Priority::Idle,
        "low" | "below" | "belownormal" => Priority::BelowNormal,
        "normal" => Priority::Normal,
        "above" | "abovenormal" => Priority::AboveNormal,
        "high" => Priority::High,
        _ => return None,
    })
}

// ---- the TOML subset -----------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Val {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    List(Vec<String>),
}

/// Read one string starting at `s` (which begins with a quote). Returns the
/// string and the rest of the input.
fn read_str(s: &str) -> Result<(String, &str), String> {
    let q = s.chars().next().unwrap();
    let body = &s[1..];
    if q == '\'' {
        let end = body.find('\'').ok_or("unclosed ' string")?;
        return Ok((body[..end].to_string(), &body[end + 1..]));
    }
    let mut out = String::new();
    let mut it = body.char_indices();
    while let Some((i, c)) = it.next() {
        match c {
            '"' => return Ok((out, &body[i + 1..])),
            '\\' => match it.next().map(|(_, e)| e) {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(e) => {
                    return Err(format!(
                        "unknown escape \\{e} (use '...' strings for Windows paths)"
                    ));
                }
                None => return Err("unclosed \" string".into()),
            },
            c => out.push(c),
        }
    }
    Err("unclosed \" string".into())
}

fn strip_comment(s: &str) -> &str {
    s.trim_start().strip_prefix('#').map_or(s, |_| "")
}

fn parse_value(text: &str) -> Result<Val, String> {
    let t = text.trim();
    if t.starts_with('"') || t.starts_with('\'') {
        let (v, rest) = read_str(t)?;
        if !strip_comment(rest).trim().is_empty() {
            return Err(format!("unexpected text after the string: {}", rest.trim()));
        }
        return Ok(Val::Str(v));
    }
    if let Some(mut rest) = t.strip_prefix('[') {
        let mut items = Vec::new();
        loop {
            rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
            if let Some(r) = rest.strip_prefix(']') {
                if !strip_comment(r).trim().is_empty() {
                    return Err("unexpected text after the list".into());
                }
                return Ok(Val::List(items));
            }
            if rest.starts_with('#') {
                // A comment inside a multi-line list: skip to the line end.
                rest = rest.find('\n').map_or("", |i| &rest[i..]);
                continue;
            }
            if rest.starts_with('"') || rest.starts_with('\'') {
                let (v, r) = read_str(rest)?;
                items.push(v);
                rest = r;
            } else if rest.is_empty() {
                return Err("unclosed list (missing ])".into());
            } else {
                return Err("lists hold strings only".into());
            }
        }
    }
    let v = t.split('#').next().unwrap_or("").trim();
    match v {
        "true" => Ok(Val::Bool(true)),
        "false" => Ok(Val::Bool(false)),
        _ => {
            if let Ok(i) = v.replace('_', "").parse::<i64>() {
                Ok(Val::Int(i))
            } else if let Ok(f) = v.parse::<f64>() {
                Ok(Val::Float(f))
            } else {
                Err(format!(
                    "can't read the value \"{v}\" (strings need quotes)"
                ))
            }
        }
    }
}

/// Split the text into `(line number, key, value text)`, joining the lines
/// of multi-line lists.
fn entries(text: &str) -> Result<Vec<(usize, String, String)>, String> {
    let mut out = Vec::new();
    let mut lines = text.lines().enumerate().peekable();
    while let Some((n, line)) = lines.next() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if l.starts_with('[') {
            return Err(format!(
                "line {}: tables ([...]) aren't used in presets",
                n + 1
            ));
        }
        let (k, v) = l
            .split_once('=')
            .ok_or_else(|| format!("line {}: expected key = value", n + 1))?;
        let mut v = v.trim().to_string();
        if v.starts_with('[') {
            // Keep reading until the list closes (outside strings).
            while !list_closed(&v) {
                match lines.next() {
                    Some((_, more)) => {
                        v.push('\n');
                        v.push_str(more);
                    }
                    None => return Err(format!("line {}: unclosed list", n + 1)),
                }
            }
        }
        out.push((n + 1, k.trim().to_string(), v));
    }
    Ok(out)
}

fn list_closed(v: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut esc = false;
    for c in v.chars() {
        match quote {
            Some('"') if esc => esc = false,
            Some('"') if c == '\\' => esc = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == ']' => return true,
            None => {}
        }
    }
    false
}

fn want_str(v: Val, k: &str) -> Result<String, String> {
    match v {
        Val::Str(s) => Ok(s),
        _ => Err(format!("{k} must be a string")),
    }
}
fn want_bool(v: Val, k: &str) -> Result<bool, String> {
    match v {
        Val::Bool(b) => Ok(b),
        _ => Err(format!("{k} must be true or false")),
    }
}
fn want_list(v: Val, k: &str) -> Result<Vec<String>, String> {
    match v {
        Val::List(l) => Ok(l),
        Val::Str(s) => Ok(vec![s]),
        _ => Err(format!("{k} must be a list of strings")),
    }
}
/// A size or rate: a number of bytes or a string like "20M".
fn want_size(v: Val, k: &str) -> Result<u64, String> {
    match v {
        Val::Int(i) if i >= 0 => Ok(i as u64),
        Val::Str(s) => parse_size(&s).map_err(|e| format!("{k}: {e}")),
        _ => Err(format!("{k} must be a size such as \"20M\" (0 = no limit)")),
    }
}
fn want_count(v: Val, k: &str) -> Result<u32, String> {
    match v {
        Val::Int(i) if (0..=u32::MAX as i64).contains(&i) => Ok(i as u32),
        _ => Err(format!("{k} must be a whole number (0 = no limit)")),
    }
}

pub fn parse(text: &str) -> Result<Preset, String> {
    let mut p = Preset::default();
    for (line, k, v) in entries(text)? {
        let err = |e: String| format!("line {line}: {e}");
        let v = parse_value(&v).map_err(err)?;
        let key = k.as_str();
        let l = &mut p.limits;
        match key {
            "dest" => p.dest = Some(PathBuf::from(want_str(v, key).map_err(err)?)),
            "overwrite" => {
                let s = want_str(v, key).map_err(err)?;
                p.overwrite = Some(parse_overwrite(&s).ok_or_else(|| {
                    err(format!(
                        "overwrite must be fail, skip, replace or newer (got \"{s}\")"
                    ))
                })?);
            }
            "extract" => p.extract = Some(want_bool(v, key).map_err(err)?),
            "keep_archive" => p.keep_archive = Some(want_bool(v, key).map_err(err)?),
            "link" => p.link = Some(want_bool(v, key).map_err(err)?),
            "routes" => p.routes = want_list(v, key).map_err(err)?,
            "include" => p.include = want_list(v, key).map_err(err)?,
            "exclude" => p.exclude = want_list(v, key).map_err(err)?,
            "profile" => {
                let s = want_str(v, key).map_err(err)?;
                p.profile = Some(Profile::parse(&s).ok_or_else(|| {
                    err(format!(
                        "unknown profile \"{s}\" (max, balanced, quiet, background)"
                    ))
                })?);
            }
            "limit_down" => l.download_bps = Some(want_size(v, key).map_err(err)?),
            "limit_up" => l.upload_bps = Some(want_size(v, key).map_err(err)?),
            "limit_conn" => l.per_connection_bps = Some(want_size(v, key).map_err(err)?),
            "limit_disk" => l.disk_bps = Some(want_size(v, key).map_err(err)?),
            "ram" => l.ram_bytes = Some(want_size(v, key).map_err(err)?),
            "cpu" => {
                let c = want_count(v, key).map_err(err)?;
                if c > 100 {
                    return Err(err("cpu is a percentage, 0-100".into()));
                }
                l.cpu_percent = Some(c);
            }
            "threads" => l.threads = Some(want_count(v, key).map_err(err)?),
            "connections" => {
                let c = want_count(v, key).map_err(err)?;
                if c > crate::download::MAX_CONNECTIONS {
                    return Err(err(format!(
                        "connections is at most {}",
                        crate::download::MAX_CONNECTIONS
                    )));
                }
                l.max_connections = Some(c);
            }
            "priority" => {
                let s = want_str(v, key).map_err(err)?;
                l.priority = Some(parse_priority(&s).ok_or_else(|| {
                    err(format!(
                        "priority must be idle, low, normal, above or high (got \"{s}\")"
                    ))
                })?);
            }
            "background" => l.background = Some(want_bool(v, key).map_err(err)?),
            "eco" => l.eco_qos = Some(want_bool(v, key).map_err(err)?),
            "io_low" => l.io_low = Some(want_bool(v, key).map_err(err)?),
            "cores" => {
                let s = want_str(v, key).map_err(err)?;
                l.cores = if s.is_empty() || s == "all" {
                    None
                } else {
                    Some(parse_cores(&s).map_err(err)?)
                };
            }
            "dht" => p.dht = Some(want_bool(v, key).map_err(err)?),
            "seed" => p.seed = Some(want_bool(v, key).map_err(err)?),
            "seed_ratio" => {
                p.seed_ratio = Some(match v {
                    Val::Float(f) if f > 0.0 => f,
                    Val::Int(i) if i > 0 => i as f64,
                    _ => return Err(err("seed_ratio must be a number above 0".into())),
                })
            }
            "start_menu" => p.start_menu = Some(want_bool(v, key).map_err(err)?),
            "desktop" => p.desktop = Some(want_bool(v, key).map_err(err)?),
            "shortcut" => p.shortcut = Some(want_str(v, key).map_err(err)?),
            "add_to_path" => p.add_to_path = want_list(v, key).map_err(err)?,
            "uninstall_entry" => p.uninstall_entry = Some(want_bool(v, key).map_err(err)?),
            "portable" => p.portable = Some(want_bool(v, key).map_err(err)?),
            "auto" => {
                let s = want_str(v, key).map_err(err)?;
                p.auto.parse_reactions(&s).map_err(err)?;
            }
            "game_apps" => p.auto.game_apps = want_list(v, key).map_err(err)?,
            "busy_cpu" | "busy_disk" | "cpu_target" => {
                let c = want_count(v, key).map_err(err)?;
                if c > 100 {
                    return Err(err(format!("{key} is a percentage, 0-100")));
                }
                match key {
                    "busy_cpu" => p.auto.busy_cpu = c,
                    "busy_disk" => p.auto.busy_disk = c,
                    _ => p.auto.cpu_target = c,
                }
            }
            "schedule" => {
                p.auto.schedule = want_list(v, key)
                    .map_err(err)?
                    .iter()
                    .map(|e| crate::auto::ScheduleEntry::parse(e))
                    .collect::<Result<_, _>>()
                    .map_err(err)?;
            }
            "run" => {
                return Err(err(
                    "presets can't run commands (use --run on the command line)".into(),
                ));
            }
            _ => return Err(err(format!("unknown setting \"{key}\""))),
        }
    }
    Ok(p)
}

/// A TOML string: literal ('...') when possible, so Windows paths stay
/// readable; basic ("...") with escapes otherwise.
fn quote(s: &str) -> String {
    if !s.contains('\'') && !s.contains('\n') {
        format!("'{s}'")
    } else {
        format!(
            "\"{}\"",
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
        )
    }
}

fn list(v: &[String]) -> String {
    if v.is_empty() {
        return "[]".into();
    }
    let mut s = String::from("[\n");
    for x in v {
        s.push_str(&format!("    {},\n", quote(x)));
    }
    s.push(']');
    s
}

fn size_text(v: u64) -> String {
    if v == 0 {
        return "0".into();
    }
    for (d, suf) in [(1u64 << 30, "G"), (1 << 20, "M"), (1 << 10, "K")] {
        if v.is_multiple_of(d) {
            return format!("\"{}{suf}\"", v / d);
        }
    }
    v.to_string()
}

pub fn to_text(p: &Preset) -> String {
    let mut s = String::from(
        "# Rivet preset: load with  rivet-cli --preset <file>  or in the app.\n# Sizes: \"500K\", \"20M\", \"1.5G\" or bytes; 0 = no limit.\n\n",
    );
    let mut kv = |k: &str, v: String| s.push_str(&format!("{k} = {v}\n"));
    if let Some(d) = &p.dest {
        kv("dest", quote(&d.to_string_lossy()));
    }
    if let Some(o) = p.overwrite {
        kv("overwrite", quote(overwrite_name(o)));
    }
    if let Some(b) = p.extract {
        kv("extract", b.to_string());
    }
    if let Some(b) = p.keep_archive {
        kv("keep_archive", b.to_string());
    }
    if let Some(b) = p.link {
        kv("link", b.to_string());
    }
    kv("routes", list(&p.routes));
    kv("include", list(&p.include));
    kv("exclude", list(&p.exclude));
    if let Some(pr) = p.profile {
        kv("profile", quote(pr.name()));
    }
    let l = &p.limits;
    let sizes = [
        ("limit_down", l.download_bps),
        ("limit_up", l.upload_bps),
        ("limit_conn", l.per_connection_bps),
        ("limit_disk", l.disk_bps),
        ("ram", l.ram_bytes),
    ];
    for (k, v) in sizes {
        if let Some(v) = v {
            kv(k, size_text(v));
        }
    }
    for (k, v) in [
        ("cpu", l.cpu_percent),
        ("threads", l.threads),
        ("connections", l.max_connections),
    ] {
        if let Some(v) = v {
            kv(k, v.to_string());
        }
    }
    if let Some(pr) = l.priority {
        kv("priority", quote(priority_name(pr)));
    }
    for (k, v) in [
        ("background", l.background),
        ("eco", l.eco_qos),
        ("io_low", l.io_low),
    ] {
        if let Some(v) = v {
            kv(k, v.to_string());
        }
    }
    if let Some(c) = &l.cores {
        let t: Vec<String> = c.iter().map(|x| x.to_string()).collect();
        kv("cores", quote(&t.join(",")));
    }
    if let Some(b) = p.dht {
        kv("dht", b.to_string());
    }
    if let Some(b) = p.seed {
        kv("seed", b.to_string());
    }
    if let Some(r) = p.seed_ratio {
        kv("seed_ratio", format!("{r:?}"));
    }
    for (k, v) in [
        ("start_menu", p.start_menu),
        ("desktop", p.desktop),
        ("uninstall_entry", p.uninstall_entry),
        ("portable", p.portable),
    ] {
        if let Some(v) = v {
            kv(k, v.to_string());
        }
    }
    if let Some(t) = &p.shortcut {
        kv("shortcut", quote(t));
    }
    if !p.add_to_path.is_empty() {
        kv("add_to_path", list(&p.add_to_path));
    }
    let a = &p.auto;
    let reactions = a.reactions_text();
    if !reactions.is_empty() {
        kv("auto", quote(&reactions));
    }
    if !a.game_apps.is_empty() {
        kv("game_apps", list(&a.game_apps));
    }
    for (k, v) in [
        ("busy_cpu", a.busy_cpu),
        ("busy_disk", a.busy_disk),
        ("cpu_target", a.cpu_target),
    ] {
        if v > 0 {
            kv(k, v.to_string());
        }
    }
    if !a.schedule.is_empty() {
        let lines: Vec<String> = a.schedule.iter().map(|e| e.to_text()).collect();
        kv("schedule", list(&lines));
    }
    s
}

pub fn load(path: &std::path::Path) -> Result<Preset, crate::Error> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        crate::Error::disk(format!("Couldn't read the preset {}", path.display()), e)
    })?;
    parse(&text).map_err(|m| {
        crate::Error::new(
            crate::ErrorKind::Usage,
            format!("Preset {}: {m}", path.display()),
        )
    })
}

pub fn save(path: &std::path::Path, p: &Preset) -> Result<(), crate::Error> {
    std::fs::write(path, to_text(p))
        .map_err(|e| crate::Error::disk(format!("Couldn't save the preset {}", path.display()), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let p = Preset {
            dest: Some(PathBuf::from(r"D:\Games\It's here")),
            overwrite: Some(Overwrite::Newer),
            extract: Some(true),
            keep_archive: Some(false),
            link: Some(true),
            routes: vec![
                r"*.pak;*.bik -> E:\Bulk".into(),
                r#"assets/** -> D:\A "x""#.into(),
            ],
            include: vec!["bin/**".into()],
            exclude: vec![],
            profile: Some(Profile::Quiet),
            limits: LimitOverrides {
                download_bps: Some(20 << 20),
                ram_bytes: Some(48 << 20),
                cpu_percent: Some(30),
                cores: Some(vec![2, 3]),
                priority: Some(Priority::BelowNormal),
                eco_qos: Some(true),
                ..Default::default()
            },
            dht: Some(false),
            seed: Some(true),
            seed_ratio: Some(1.5),
            start_menu: Some(true),
            desktop: Some(false),
            shortcut: Some(r"bin\game.exe".into()),
            add_to_path: vec!["bin".into()],
            uninstall_entry: Some(true),
            portable: Some(false),
            auto: crate::auto::AutoRules {
                game: crate::auto::Reaction::Pause,
                battery: crate::auto::Reaction::Slow(Profile::Quiet),
                game_apps: vec!["game.exe".into()],
                busy_cpu: 70,
                cpu_target: 60,
                schedule: vec![
                    crate::auto::ScheduleEntry::parse("mon-fri 09:00-17:00 download=5M").unwrap(),
                    crate::auto::ScheduleEntry::parse("22:00-07:00 max-speed").unwrap(),
                ],
                ..Default::default()
            },
        };
        let text = to_text(&p);
        assert!(text.contains("auto = 'game=pause,battery=quiet'"), "{text}");
        let base = Profile::Quiet.settings();
        let mut changed = base.clone();
        changed.download_bps = 1 << 20;
        let d = LimitOverrides::changed_from(&base, &changed);
        assert_eq!(
            d,
            LimitOverrides {
                download_bps: Some(1 << 20),
                ..Default::default()
            }
        );
        // A quote in the path forces a basic string with escapes.
        assert!(text.contains(r#"dest = "D:\\Games\\It's here""#), "{text}");
        assert_eq!(parse(&text).unwrap(), p, "{text}");
    }

    #[test]
    fn reads_hand_written_files() {
        let p = parse(
            r#"
# my game install
dest = 'D:\Games\Game'
profile = "background"
limit_down = "5M"     # evenings
cpu = 20
routes = [
    "*.pak -> E:\\Bulk",  # big files
    '*.exe;*.dll -> C:\Apps\Game',
]
exclude = "*.pdb"
"#,
        )
        .unwrap();
        assert_eq!(
            p.dest.as_deref(),
            Some(std::path::Path::new(r"D:\Games\Game"))
        );
        assert_eq!(
            p.routes,
            [r"*.pak -> E:\Bulk", r"*.exe;*.dll -> C:\Apps\Game"]
        );
        assert_eq!(p.exclude, ["*.pdb"]);
        let s = p.settings();
        assert_eq!((s.download_bps, s.cpu_percent), (5 << 20, 20));
        assert!(s.background, "from the background profile");
    }

    #[test]
    fn errors_name_the_line_and_the_problem() {
        let e = parse("dest = 'x'\nconections = 4\n").unwrap_err();
        assert!(e.contains("line 2") && e.contains("conections"), "{e}");
        let e = parse("limit_down = fast\n").unwrap_err();
        assert!(e.contains("line 1"), "{e}");
        let e = parse("dest = \"C:\\Games\"\n").unwrap_err();
        assert!(e.contains("'...'"), "{e}");
        assert!(parse("routes = [\n 'a -> b'\n").is_err());
        assert!(parse("cpu = 150").is_err());
    }
}
