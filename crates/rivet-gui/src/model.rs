//! UI-side models without Win32: the details list (sort, filter, CSV), the
//! component picker tree, and the limit slider scales. Unit-tested.

use rivet_core::download::human;
use rivet_core::items::{ItemStage, ItemsView};
use std::collections::{HashMap, HashSet};

// ---- details list ----------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Col {
    Name = 0,
    Size = 1,
    Dest = 2,
    Stage = 3,
    Speed = 4,
}

impl Col {
    pub fn from_index(i: i32) -> Col {
        match i {
            1 => Col::Size,
            2 => Col::Dest,
            3 => Col::Stage,
            4 => Col::Speed,
            _ => Col::Name,
        }
    }
}

/// Which rows show, in what order. `order: None` = all rows in file order
/// (no copy kept, which matters with 500k files).
#[derive(Default)]
pub struct Rows {
    pub order: Option<Vec<u32>>,
    pub sort: Option<(Col, bool)>,
    pub filter: String,
    pub built: usize,
}

impl Rows {
    pub fn len(&self, view: &ItemsView) -> usize {
        match &self.order {
            Some(o) => o.len(),
            None => view.len(),
        }
    }

    /// Row -> item index.
    pub fn item(&self, row: usize) -> usize {
        match &self.order {
            Some(o) => o[row] as usize,
            None => row,
        }
    }

    /// Needs a rebuild (rows were added) with a sort or filter on?
    pub fn stale(&self, view: &ItemsView) -> bool {
        self.order.is_some() && self.built != view.len()
    }

    pub fn rebuild(&mut self, view: &ItemsView, dest: &dyn Fn(&str) -> String) {
        self.built = view.len();
        if self.sort.is_none() && self.filter.is_empty() {
            self.order = None;
            return;
        }
        let f = self.filter.to_lowercase();
        let mut o: Vec<u32> = (0..view.len() as u32)
            .filter(|&i| f.is_empty() || view.name(i as usize).to_lowercase().contains(&f))
            .collect();
        if let Some((col, asc)) = self.sort {
            match col {
                Col::Name => o.sort_by_cached_key(|&i| view.name(i as usize).to_lowercase()),
                Col::Size => o.sort_by_key(|&i| view.size(i as usize)),
                Col::Dest => o.sort_by_cached_key(|&i| dest(view.name(i as usize)).to_lowercase()),
                Col::Stage => o.sort_by_key(|&i| view.stage(i as usize)),
                Col::Speed => o.sort_by_key(|&i| view.speed(i as usize).unwrap_or(0)),
            }
            if !asc {
                o.reverse();
            }
        }
        self.order = Some(o);
    }

    /// Click on a column header: sort by it, or flip the direction.
    pub fn toggle_sort(&mut self, col: Col) {
        self.sort = match self.sort {
            Some((c, asc)) if c == col => Some((col, !asc)),
            _ => Some((col, true)),
        };
    }
}

pub fn speed_text(bps: Option<u64>) -> String {
    match bps {
        Some(b) if b > 0 => format!("{}/s", human(b)),
        _ => String::new(),
    }
}

/// The cell text for `item` in `col`.
pub fn cell(view: &ItemsView, item: usize, col: Col, dest: &dyn Fn(&str) -> String) -> String {
    match col {
        Col::Name => view.name(item).to_string(),
        Col::Size => human(view.size(item)),
        Col::Dest => dest(view.name(item)),
        Col::Stage => {
            let s = view.stage(item);
            match s {
                ItemStage::Download | ItemStage::Extract if view.size(item) > 0 => format!(
                    "{} {:.0}%",
                    s.label(),
                    view.done(item).min(view.size(item)) as f64 * 100.0 / view.size(item) as f64
                ),
                _ => s.label().to_string(),
            }
        }
        Col::Speed => speed_text(view.speed(item)),
    }
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// The install report as CSV (every file, in file order).
pub fn csv(view: &ItemsView, dest: &dyn Fn(&str) -> String) -> String {
    let mut out = String::from("file,size_bytes,destination,status,avg_speed_bytes_per_s\r\n");
    for i in 0..view.len() {
        let name = view.name(i);
        out.push_str(&format!(
            "{},{},{},{},{}\r\n",
            csv_field(name),
            view.size(i),
            csv_field(&dest(name)),
            view.stage(i).label(),
            view.speed(i).unwrap_or(0)
        ));
    }
    out
}

/// Files and bytes per stage, for the summary line.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Counts {
    pub files: u64,
    pub bytes: u64,
    pub done_files: u64,
    pub done_bytes: u64,
    pub per_stage: [u64; 7],
}

pub fn counts(view: &ItemsView) -> Counts {
    let mut c = Counts::default();
    for i in 0..view.len() {
        let s = view.stage(i);
        if s == ItemStage::Skipped {
            c.per_stage[s as usize] += 1;
            continue;
        }
        c.files += 1;
        c.bytes += view.size(i);
        c.per_stage[s as usize] += 1;
        if s == ItemStage::Done {
            c.done_files += 1;
            c.done_bytes += view.size(i);
        } else {
            c.done_bytes += view.done(i).min(view.size(i));
        }
    }
    c
}

// ---- component picker --------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    On,
    Off,
    Mixed,
}

pub struct Node {
    pub parent: u32,
    pub children: Vec<u32>,
    name: (u32, u32),
    pub size: u64,
    pub files: u64,
    pub is_file: bool,
    pub check: Check,
}

/// Folder tree of an archive's or torrent's files, with tri-state checks.
/// Node 0 is the (unnamed) root.
pub struct Tree {
    pub nodes: Vec<Node>,
    names: String,
}

impl Tree {
    pub fn build<'a>(files: impl IntoIterator<Item = (&'a str, u64)>) -> Tree {
        let mut t = Tree {
            nodes: vec![Node {
                parent: 0,
                children: Vec::new(),
                name: (0, 0),
                size: 0,
                files: 0,
                is_file: false,
                check: Check::On,
            }],
            names: String::new(),
        };
        let mut dirs: HashMap<(u32, String), u32> = HashMap::new();
        for (path, size) in files {
            let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
            let Some((file, folders)) = comps.split_last() else {
                continue;
            };
            let mut at = 0u32;
            for d in folders {
                at = match dirs.get(&(at, d.to_lowercase())) {
                    Some(&i) => i,
                    None => {
                        let i = t.add(at, d, false);
                        dirs.insert((at, d.to_lowercase()), i);
                        i
                    }
                };
            }
            let f = t.add(at, file, true);
            t.nodes[f as usize].size = size;
            // Totals up the chain.
            let mut p = f;
            loop {
                let up = t.nodes[p as usize].parent;
                if p == 0 {
                    break;
                }
                t.nodes[up as usize].size += size;
                t.nodes[up as usize].files += 1;
                p = up;
            }
            t.nodes[f as usize].files = 1;
        }
        // Folders first, then by name.
        for i in 0..t.nodes.len() {
            let mut ch = std::mem::take(&mut t.nodes[i].children);
            ch.sort_by_cached_key(|&c| {
                (
                    t.nodes[c as usize].is_file,
                    t.name(c as usize).to_lowercase(),
                )
            });
            t.nodes[i].children = ch;
        }
        t
    }

    fn add(&mut self, parent: u32, name: &str, is_file: bool) -> u32 {
        let off = self.names.len() as u32;
        self.names.push_str(name);
        self.nodes.push(Node {
            parent,
            children: Vec::new(),
            name: (off, name.len() as u32),
            size: 0,
            files: 0,
            is_file,
            check: Check::On,
        });
        let i = (self.nodes.len() - 1) as u32;
        self.nodes[parent as usize].children.push(i);
        i
    }

    pub fn name(&self, i: usize) -> &str {
        let (o, l) = self.nodes[i].name;
        &self.names[o as usize..(o + l) as usize]
    }

    /// `/`-separated path of node `i`.
    pub fn path(&self, i: usize) -> String {
        let mut parts = Vec::new();
        let mut p = i;
        while p != 0 {
            parts.push(self.name(p));
            p = self.nodes[p].parent as usize;
        }
        parts.reverse();
        parts.join("/")
    }

    /// Check or uncheck `i` and everything below it; parents follow.
    pub fn set(&mut self, i: usize, on: bool) {
        let c = if on { Check::On } else { Check::Off };
        let mut stack = vec![i];
        while let Some(n) = stack.pop() {
            self.nodes[n].check = c;
            stack.extend(self.nodes[n].children.iter().map(|&x| x as usize));
        }
        let mut p = i;
        while p != 0 {
            p = self.nodes[p].parent as usize;
            let ch = &self.nodes[p].children;
            let all = |k: Check| ch.iter().all(|&x| self.nodes[x as usize].check == k);
            self.nodes[p].check = if all(Check::On) {
                Check::On
            } else if all(Check::Off) {
                Check::Off
            } else {
                Check::Mixed
            };
        }
    }

    /// The smallest set of paths to leave out (whole folders where possible).
    pub fn skip_set(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        let mut stack = vec![0usize];
        while let Some(n) = stack.pop() {
            match self.nodes[n].check {
                Check::On => {}
                Check::Off if n != 0 => {
                    out.insert(self.path(n).to_lowercase());
                }
                _ => stack.extend(self.nodes[n].children.iter().map(|&x| x as usize)),
            }
        }
        out
    }

    /// Picked files and bytes.
    pub fn picked(&self) -> (u64, u64) {
        self.nodes
            .iter()
            .filter(|n| n.is_file && n.check == Check::On)
            .fold((0, 0), |(f, b), n| (f + 1, b + n.size))
    }
}

// ---- limit sliders -------------------------------------------------------------

/// One limit: slider positions <-> setting values. The last position is
/// "no limit" (setting 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scale {
    /// bytes/s, log scale 0.25 MiB/s .. ~2 GiB/s.
    Rate,
    /// percent 5..95, then no cap.
    Cpu,
    /// buffer budget 8 MiB .. 512 MiB (no "unlimited": the max is the max).
    Ram,
    /// 1..n-1 threads, then all n.
    Threads(u32),
    /// 1..=16 connections.
    Conns,
}

const MIB: f64 = 1048576.0;
const RAM_STEPS: [u64; 13] = [8, 11, 16, 22, 32, 45, 64, 90, 128, 181, 256, 362, 512];

impl Scale {
    pub fn max_pos(self) -> u32 {
        match self {
            Scale::Rate => 40,
            Scale::Cpu => 19,
            Scale::Ram => RAM_STEPS.len() as u32 - 1,
            Scale::Threads(n) => n.max(1) - 1,
            Scale::Conns => 15,
        }
    }

    pub fn value(self, pos: u32) -> u64 {
        let pos = pos.min(self.max_pos());
        match self {
            Scale::Rate if pos == 40 => 0,
            Scale::Rate => (0.25 * MIB * 10f64.powf(pos as f64 / 10.0)).round() as u64,
            Scale::Cpu if pos == 19 => 0,
            Scale::Cpu => (pos as u64 + 1) * 5,
            Scale::Ram => RAM_STEPS[pos as usize] << 20,
            Scale::Threads(n) if pos + 1 >= n => 0,
            Scale::Threads(_) => pos as u64 + 1,
            Scale::Conns => pos as u64 + 1,
        }
    }

    pub fn pos(self, v: u64) -> u32 {
        match self {
            Scale::Rate if v == 0 => 40,
            Scale::Rate => ((v as f64 / (0.25 * MIB)).log10() * 10.0)
                .round()
                .clamp(0.0, 39.0) as u32,
            Scale::Cpu if v == 0 || v >= 100 => 19,
            Scale::Cpu => (v.div_ceil(5).max(1) - 1).min(18) as u32,
            Scale::Ram => {
                let m = if v == 0 { 64 } else { v >> 20 };
                RAM_STEPS
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, s)| s.abs_diff(m))
                    .map(|(i, _)| i as u32)
                    .unwrap_or(6)
            }
            Scale::Threads(n) if v == 0 || v >= n as u64 => n.max(1) - 1,
            Scale::Threads(_) => v.max(1) as u32 - 1,
            Scale::Conns => (v.clamp(1, 16) - 1) as u32,
        }
    }

    /// Text for the number field: "unlimited" positions show empty.
    pub fn text(self, v: u64) -> String {
        match self {
            Scale::Rate if v == 0 => String::new(),
            Scale::Rate => {
                let m = v as f64 / MIB;
                if m >= 10.0 {
                    format!("{m:.0}")
                } else {
                    format!("{m:.2}")
                }
            }
            Scale::Cpu | Scale::Threads(_) if v == 0 => String::new(),
            Scale::Ram => format!("{}", v.max(1 << 20) >> 20),
            _ => v.to_string(),
        }
    }

    /// Parse the number field (MB/s, %, MB, count). Empty or 0 = no limit.
    pub fn parse(self, s: &str) -> Option<u64> {
        let s = s.trim();
        if s.is_empty() {
            return Some(match self {
                Scale::Ram => 64 << 20,
                Scale::Conns => 8,
                _ => 0,
            });
        }
        let f: f64 = s.replace(',', ".").parse().ok()?;
        if f.is_nan() || f < 0.0 {
            return None;
        }
        Some(match self {
            Scale::Rate => (f * MIB).round() as u64,
            Scale::Cpu => (f.round() as u64).min(100) % 100,
            Scale::Ram => ((f.round() as u64).clamp(8, 4096)) << 20,
            Scale::Threads(n) => (f.round() as u64).min(n as u64),
            Scale::Conns => (f.round() as u64).clamp(1, 16),
        })
    }

    pub fn unit(self) -> &'static str {
        match self {
            Scale::Rate => "MB/s",
            Scale::Cpu => "%",
            Scale::Ram => "MB",
            Scale::Threads(_) => "threads",
            Scale::Conns => "conns",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rivet_core::items::Items;

    fn items() -> Items {
        let it = Items::new();
        it.prefill([("b/z.txt", 5), ("a.bin", 300), ("b/y.dat", 40)]);
        it.set_stage(1, ItemStage::Done);
        it
    }

    #[test]
    fn rows_sort_and_filter() {
        let it = items();
        let v = it.view();
        let dest = |n: &str| format!(r"C:\X\{n}");
        let mut r = Rows::default();
        r.rebuild(&v, &dest);
        assert!(r.order.is_none(), "no copy without sort/filter");
        assert_eq!(r.len(&v), 3);
        r.toggle_sort(Col::Size);
        r.rebuild(&v, &dest);
        assert_eq!(r.order.as_deref(), Some(&[0u32, 2, 1][..]));
        r.toggle_sort(Col::Size);
        r.rebuild(&v, &dest);
        assert_eq!(r.item(0), 1, "descending");
        r.filter = "B/".into();
        r.sort = Some((Col::Name, true));
        r.rebuild(&v, &dest);
        assert_eq!(r.order.as_deref(), Some(&[2u32, 0][..]));
        assert_eq!(cell(&v, 1, Col::Stage, &dest), "done");
        assert_eq!(cell(&v, 1, Col::Dest, &dest), r"C:\X\a.bin");
    }

    #[test]
    fn csv_quotes_where_needed() {
        let it = Items::new();
        it.prefill([("a,b.txt", 3), ("plain", 1)]);
        let v = it.view();
        let s = csv(&v, &|n| format!("D:\\{n}"));
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(
            lines[0],
            "file,size_bytes,destination,status,avg_speed_bytes_per_s"
        );
        assert_eq!(lines[1], "\"a,b.txt\",3,\"D:\\a,b.txt\",waiting,0");
        assert_eq!(lines[2], "plain,1,D:\\plain,waiting,0");
    }

    #[test]
    fn counts_per_stage() {
        let it = items();
        it.set_stage(2, ItemStage::Skipped);
        let c = counts(&it.view());
        assert_eq!((c.files, c.bytes), (2, 305));
        assert_eq!((c.done_files, c.done_bytes), (1, 300));
        assert_eq!(c.per_stage[ItemStage::Skipped as usize], 1);
    }

    #[test]
    fn picker_tree_checks_and_minimal_skip_set() {
        let mut t = Tree::build([
            ("bin/app.exe", 10),
            ("bin/core.dll", 5),
            ("docs/a.txt", 1),
            ("docs/img/b.png", 2),
            ("readme.txt", 1),
        ]);
        let root = &t.nodes[0];
        assert_eq!(root.files, 5);
        assert_eq!(root.size, 19);
        // Folders first.
        let names: Vec<&str> = root.children.iter().map(|&c| t.name(c as usize)).collect();
        assert_eq!(names, ["bin", "docs", "readme.txt"]);
        let docs = t.nodes[0].children[1] as usize;
        t.set(docs, false);
        assert_eq!(t.skip_set(), ["docs".to_string()].into_iter().collect());
        let bin = t.nodes[0].children[0] as usize;
        let dll = t.nodes[bin]
            .children
            .iter()
            .copied()
            .find(|&c| t.name(c as usize) == "core.dll")
            .unwrap() as usize;
        t.set(dll, false);
        assert_eq!(t.nodes[bin].check, Check::Mixed);
        assert_eq!(t.nodes[0].check, Check::Mixed);
        let s = t.skip_set();
        assert!(
            s.contains("docs") && s.contains("bin/core.dll") && s.len() == 2,
            "{s:?}"
        );
        assert_eq!(t.picked(), (2, 11));
        t.set(docs, true);
        t.set(dll, true);
        assert_eq!(t.nodes[0].check, Check::On);
        assert!(t.skip_set().is_empty());
        assert_eq!(t.path(dll), "bin/core.dll");
    }

    #[test]
    fn slider_scales_round_trip() {
        for s in [
            Scale::Rate,
            Scale::Cpu,
            Scale::Ram,
            Scale::Threads(16),
            Scale::Conns,
        ] {
            for p in 0..=s.max_pos() {
                assert_eq!(s.pos(s.value(p)), p, "{s:?} pos {p}");
            }
        }
        assert_eq!(Scale::Rate.value(40), 0, "last = unlimited");
        assert_eq!(Scale::Rate.parse("12.5"), Some(13_107_200));
        assert_eq!(Scale::Rate.parse(""), Some(0));
        assert_eq!(Scale::Cpu.parse("100"), Some(0), "100% = no cap");
        assert_eq!(Scale::Cpu.parse("30"), Some(30));
        assert_eq!(Scale::Ram.parse("2"), Some(8 << 20), "clamped");
        assert_eq!(Scale::Conns.parse("x"), None);
        assert_eq!(Scale::Rate.text(5 << 20), "5.00");
        assert_eq!(Scale::Rate.text(0), "");
    }
}
