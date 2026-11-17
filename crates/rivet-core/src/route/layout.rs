//! Layout preview: what goes where, how much per target and per drive.

use super::{Place, Router};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// One archive entry, as listed before extracting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryInfo {
    /// Archive path, `/`-separated.
    pub path: String,
    pub size: u64,
    pub dir: bool,
}

#[derive(Clone, Debug)]
pub struct VolumeUse {
    pub root: PathBuf,
    pub bytes: u64,
    pub free: Option<u64>,
}

impl VolumeUse {
    pub fn fits(&self) -> bool {
        self.free.is_none_or(|f| f >= self.bytes)
    }
}

#[derive(Clone, Debug)]
pub struct TargetUse {
    pub root: PathBuf,
    /// The rule text, or None for the default destination.
    pub rule: Option<String>,
    pub files: u64,
    pub bytes: u64,
    /// Junction that `--link` will create for this target.
    pub link: Option<PathBuf>,
    /// Likely needs administrator rights (e.g. under Program Files).
    pub needs_admin: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Layout {
    pub targets: Vec<TargetUse>,
    pub volumes: Vec<VolumeUse>,
    pub skipped_files: u64,
    pub skipped_bytes: u64,
    /// (archive path, destination or None if not selected, size) per file.
    pub placements: Vec<(String, Option<PathBuf>, u64)>,
}

/// Bytes routed to each drive, with its free space.
pub fn volumes<'e>(
    router: &Router,
    entries: impl Iterator<Item = (&'e str, u64)>,
) -> Vec<VolumeUse> {
    let mut vol_of: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut per: Vec<VolumeUse> = Vec::new();
    for (path, size) in entries {
        let Place::At { root, .. } = router.place(path) else {
            continue;
        };
        let vol = vol_of
            .entry(root.clone())
            .or_insert_with(|| rivet_platform::fs::volume_root(&root))
            .clone();
        match per.iter_mut().find(|v| v.root == vol) {
            Some(v) => v.bytes += size,
            None => per.push(VolumeUse {
                root: vol,
                bytes: size,
                free: None,
            }),
        }
    }
    for v in &mut per {
        v.free = rivet_platform::storage::free_space(&v.root).ok();
    }
    per
}

/// Locations that normally need administrator rights to write.
pub fn needs_admin(p: &Path) -> bool {
    let lp = p.to_string_lossy().to_lowercase();
    [
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "SystemRoot",
    ]
    .iter()
    .filter_map(|v| std::env::var(v).ok())
    .any(|base| {
        let b = base.to_lowercase();
        !b.is_empty() && (lp == b || lp.starts_with(&format!("{b}\\")))
    })
}

pub fn layout(router: &Router, entries: &[EntryInfo]) -> Layout {
    let mut l = Layout::default();
    let links = router.links();
    for e in entries.iter().filter(|e| !e.dir) {
        match router.place(&e.path) {
            Place::Skip => {
                l.skipped_files += 1;
                l.skipped_bytes += e.size;
                l.placements.push((e.path.clone(), None, e.size));
            }
            p @ Place::At { .. } => {
                let full = p.full().unwrap();
                let Place::At { root, rule, .. } = p else {
                    unreachable!()
                };
                match l.targets.iter_mut().find(|t| t.root == root) {
                    Some(t) => {
                        t.files += 1;
                        t.bytes += e.size;
                    }
                    None => l.targets.push(TargetUse {
                        needs_admin: needs_admin(&root),
                        link: links
                            .iter()
                            .find(|(_, t)| *t == root)
                            .map(|(l, _)| l.clone()),
                        rule: rule.map(|i| router.rules[i].text.clone()),
                        root,
                        files: 1,
                        bytes: e.size,
                    }),
                }
                l.placements.push((e.path.clone(), Some(full), e.size));
            }
        }
    }
    l.volumes = volumes(
        router,
        entries
            .iter()
            .filter(|e| !e.dir)
            .map(|e| (e.path.as_str(), e.size)),
    );
    l
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::{Rule, glob::parse_list};

    #[test]
    fn summarises_targets_and_skips() {
        let dest = std::env::temp_dir().join("rivet-layout-dest");
        let mut r = Router::new(&dest);
        r.rules = vec![Rule::parse("*.pak -> paks", &dest).unwrap()];
        r.select.exclude = parse_list("*.pdb").unwrap();
        let e = |p: &str, s| EntryInfo {
            path: p.into(),
            size: s,
            dir: false,
        };
        let l = layout(
            &r,
            &[
                e("a.exe", 10),
                e("data/x.pak", 100),
                e("data/y.pak", 50),
                e("a.pdb", 7),
            ],
        );
        assert_eq!(l.targets.len(), 2);
        let paks = l.targets.iter().find(|t| t.rule.is_some()).unwrap();
        assert_eq!((paks.files, paks.bytes), (2, 150));
        assert_eq!((l.skipped_files, l.skipped_bytes), (1, 7));
        assert_eq!(l.volumes.len(), 1, "same drive");
        assert_eq!(l.volumes[0].bytes, 160);
        assert!(l.volumes[0].fits());
        assert_eq!(l.placements.len(), 4);
    }

    #[test]
    fn admin_hint() {
        if let Ok(pf) = std::env::var("ProgramFiles") {
            assert!(needs_admin(&Path::new(&pf).join("App")));
        }
        assert!(!needs_admin(&std::env::temp_dir()));
    }
}
