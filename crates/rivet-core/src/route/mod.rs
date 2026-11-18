//! Routing rules and the component picker: decide, for every archive entry,
//! whether it is installed and where it goes.
//!
//! A rule is `PATTERN[;PATTERN...] -> TARGET`; the first matching rule wins and
//! unmatched entries go to the destination folder. The literal folder prefix of
//! the matching pattern is stripped: with `assets/** -> D:\Assets`, the entry
//! `assets/tex/a.png` lands at `D:\Assets\tex\a.png`. Name patterns such as
//! `*.dll` keep the entry's whole relative path under the target.

pub mod glob;
pub mod layout;

use glob::{Glob, parse_list};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Rule {
    pub globs: Vec<Glob>,
    pub target: PathBuf,
    pub text: String,
}

impl Rule {
    /// Parse `PATTERNS -> TARGET`; a relative target is relative to `dest`.
    pub fn parse(s: &str, dest: &Path) -> Result<Rule, String> {
        let (pats, target) = s.split_once("->").ok_or_else(|| {
            format!("route \"{s}\" should look like \"*.exe;*.dll -> C:\\Apps\\Bin\"")
        })?;
        let globs = parse_list(pats)?;
        let t = target.trim().trim_matches('"');
        if t.is_empty() {
            return Err(format!("route \"{s}\" has no target folder"));
        }
        let tp = PathBuf::from(t);
        let target = if tp.is_absolute() { tp } else { dest.join(tp) };
        Ok(Rule {
            globs,
            target,
            text: s.trim().to_string(),
        })
    }
}

/// Which entries to install (`--include` / `--exclude`, or the GUI's
/// checkbox tree).
#[derive(Clone, Debug, Default)]
pub struct Selection {
    pub include: Vec<Glob>,
    pub exclude: Vec<Glob>,
    /// Exact files and folders left out (lower-case, `/`-separated). A folder
    /// covers everything inside it. Checked per path component, so it stays
    /// fast with hundreds of thousands of entries.
    pub skip: std::sync::Arc<std::collections::HashSet<String>>,
}

impl Selection {
    pub fn is_all(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty() && self.skip.is_empty()
    }
    pub fn wants(&self, path: &str) -> bool {
        (self.include.is_empty() || self.include.iter().any(|g| g.matches(path)))
            && !self.exclude.iter().any(|g| g.matches(path))
            && !self.skipped(path)
    }
    fn skipped(&self, path: &str) -> bool {
        if self.skip.is_empty() {
            return false;
        }
        let p = path.trim_matches('/').to_lowercase();
        p.char_indices()
            .filter(|&(_, c)| c == '/')
            .any(|(i, _)| self.skip.contains(&p[..i]))
            || self.skip.contains(&p)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// Not selected.
    Skip,
    At {
        root: PathBuf,
        rel: PathBuf,
        /// Index of the rule that matched (None = default destination).
        rule: Option<usize>,
    },
}

impl Place {
    pub fn full(&self) -> Option<PathBuf> {
        match self {
            Place::Skip => None,
            Place::At { root, rel, .. } => Some(root.join(rel)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Router {
    pub dest: PathBuf,
    pub rules: Vec<Rule>,
    pub select: Selection,
    /// Create a directory junction in `dest` for each whole-folder rule, so
    /// the application still sees one folder.
    pub link: bool,
}

impl Router {
    pub fn new(dest: &Path) -> Self {
        Router {
            dest: dest.to_path_buf(),
            rules: Vec::new(),
            select: Selection::default(),
            link: false,
        }
    }

    pub fn is_trivial(&self) -> bool {
        self.rules.is_empty() && self.select.is_all()
    }

    /// Where `path` (archive-relative, `/`-separated) goes.
    pub fn place(&self, path: &str) -> Place {
        if !self.select.wants(path) {
            return Place::Skip;
        }
        let comps: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        for (i, r) in self.rules.iter().enumerate() {
            if let Some(g) = r.globs.iter().find(|g| g.matches(path)) {
                let n = g.base_len().min(comps.len());
                let rel: PathBuf = comps[n..].iter().collect();
                return Place::At {
                    root: r.target.clone(),
                    rel,
                    rule: Some(i),
                };
            }
        }
        Place::At {
            root: self.dest.clone(),
            rel: comps.iter().collect(),
            rule: None,
        }
    }

    /// Junctions to create when `link` is on: (link inside dest, target).
    /// Only rules whose single pattern covers a whole folder (`dir/**` or
    /// `dir/`) can be represented by a folder link.
    pub fn links(&self) -> Vec<(PathBuf, PathBuf)> {
        if !self.link {
            return Vec::new();
        }
        self.rules
            .iter()
            .filter_map(|r| match r.globs.as_slice() {
                [g] => g
                    .whole_folder()
                    .map(|base| (self.dest.join(base), r.target.clone())),
                _ => None,
            })
            .collect()
    }

    /// Rules that `--link` can't represent (for a warning).
    pub fn unlinkable_rules(&self) -> Vec<&str> {
        if !self.link {
            return Vec::new();
        }
        self.rules
            .iter()
            .filter(|r| !matches!(r.globs.as_slice(), [g] if g.whole_folder().is_some()))
            .map(|r| r.text.as_str())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn router(rules: &[&str]) -> Router {
        let dest = PathBuf::from(r"C:\Games\App");
        let mut r = Router::new(&dest);
        r.rules = rules
            .iter()
            .map(|s| Rule::parse(s, &dest).unwrap())
            .collect();
        r
    }

    fn at(r: &Router, p: &str) -> String {
        r.place(p).full().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn routes_first_match_and_strips_folder_base() {
        let r = router(&[
            r"*.exe;*.dll -> C:\Program Files\App",
            r"assets/** -> D:\Games\App\assets",
            r"data/*.pak -> E:\HDD\App\data",
        ]);
        assert_eq!(at(&r, "bin/app.exe"), r"C:\Program Files\App\bin\app.exe");
        assert_eq!(at(&r, "core.dll"), r"C:\Program Files\App\core.dll");
        assert_eq!(at(&r, "assets/tex/a.png"), r"D:\Games\App\assets\tex\a.png");
        assert_eq!(at(&r, "data/a.pak"), r"E:\HDD\App\data\a.pak");
        assert_eq!(at(&r, "data/sub/a.pak"), r"C:\Games\App\data\sub\a.pak");
        assert_eq!(at(&r, "readme.txt"), r"C:\Games\App\readme.txt");
        // first match wins: an .exe inside assets goes with the exe rule
        assert_eq!(
            at(&r, "assets/tool.exe"),
            r"C:\Program Files\App\assets\tool.exe"
        );
    }

    #[test]
    fn skip_set_covers_files_and_folders() {
        let mut r = router(&[]);
        r.select.skip = std::sync::Arc::new(
            ["docs".to_string(), "bin/tool.exe".to_string()]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            r.place("Docs/a/readme.txt"),
            Place::Skip,
            "case-insensitive"
        );
        assert_eq!(r.place("docs"), Place::Skip);
        assert_eq!(r.place("bin/tool.exe"), Place::Skip);
        assert!(r.place("bin/game.exe").full().is_some());
        assert!(
            r.place("docsx/a.txt").full().is_some(),
            "prefix of a name isn't a folder"
        );
        assert!(!r.select.is_all());
    }

    #[test]
    fn relative_targets_and_parse_errors() {
        let dest = PathBuf::from(r"C:\X");
        assert_eq!(
            Rule::parse("*.txt -> docs", &dest).unwrap().target,
            PathBuf::from(r"C:\X\docs")
        );
        assert_eq!(
            Rule::parse(r#"*.txt -> "D:\With Space""#, &dest)
                .unwrap()
                .target,
            PathBuf::from(r"D:\With Space")
        );
        assert!(Rule::parse("*.txt", &dest).is_err());
        assert!(Rule::parse("*.txt -> ", &dest).is_err());
        assert!(Rule::parse(" -> D:\\x", &dest).is_err());
    }

    #[test]
    fn selection() {
        let mut r = router(&[]);
        r.select.include = parse_list("bin/**;*.dll").unwrap();
        r.select.exclude = parse_list("*debug*").unwrap();
        assert_ne!(r.place("bin/app.exe"), Place::Skip);
        assert_ne!(r.place("lib/x.dll"), Place::Skip);
        assert_eq!(r.place("bin/app-debug.exe"), Place::Skip);
        assert_eq!(r.place("docs/readme.txt"), Place::Skip);
    }

    #[test]
    fn links_only_for_whole_folder_rules() {
        let mut r = router(&[r"assets/** -> D:\A", r"*.pak -> E:\P", r"music/ -> F:\M"]);
        r.link = true;
        let l = r.links();
        assert_eq!(
            l,
            vec![
                (
                    PathBuf::from(r"C:\Games\App\assets"),
                    PathBuf::from(r"D:\A")
                ),
                (PathBuf::from(r"C:\Games\App\music"), PathBuf::from(r"F:\M")),
            ]
        );
        assert_eq!(r.unlinkable_rules(), vec![r"*.pak -> E:\P"]);
    }
}
