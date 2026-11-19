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

#[derive(Clone, Debug, Default)]
pub struct VolumeUse {
    pub root: PathBuf,
    pub bytes: u64,
    pub free: Option<u64>,
    /// The drive's file system ("NTFS", "FAT32"...; empty if unknown).
    pub fs: String,
    /// The biggest file routed here: (archive path, size).
    pub largest: (String, u64),
}

impl VolumeUse {
    /// Room for everything, and no file too big for the file system.
    pub fn fits(&self) -> bool {
        self.problem().is_none()
    }

    /// A file bigger than the file system allows (FAT32: 4 GB).
    pub fn too_big(&self) -> bool {
        let v = rivet_platform::storage::Volume {
            fs: self.fs.clone(),
            ..Default::default()
        };
        v.max_file_size().is_some_and(|m| self.largest.1 > m)
    }

    /// What's wrong with this drive for this install, in a few words.
    pub fn problem(&self) -> Option<String> {
        if self.too_big() {
            Some(format!(
                "{} CAN'T HOLD {} ({}; {} allows up to 4 GB per file)",
                self.fs,
                self.largest.0.rsplit('/').next().unwrap_or(&self.largest.0),
                crate::download::human(self.largest.1),
                self.fs
            ))
        } else if self.free.is_some_and(|f| f < self.bytes) {
            Some("NOT ENOUGH SPACE".into())
        } else {
            None
        }
    }

    /// The error that stops a job that doesn't fit, or None.
    pub fn error(&self, what: &str) -> Option<crate::Error> {
        use crate::download::human;
        if self.too_big() {
            return Some(crate::Error::new(
                crate::ErrorKind::Disk,
                format!(
                    "{} is {}, which can't hold files over 4 GB, and {} is {}. Route it to an NTFS or exFAT drive",
                    self.root.display(),
                    self.fs,
                    self.largest.0,
                    human(self.largest.1)
                ),
            ));
        }
        let free = self.free?;
        (free < self.bytes).then(|| {
            crate::Error::new(
                crate::ErrorKind::DiskFull,
                format!(
                    "Not enough space on {}: {what} puts {} there, only {} free. Free some space or route files elsewhere",
                    self.root.display(),
                    human(self.bytes),
                    human(free)
                ),
            )
        })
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
            Some(v) => {
                v.bytes += size;
                if size > v.largest.1 {
                    v.largest = (path.to_string(), size);
                }
            }
            None => per.push(VolumeUse {
                root: vol,
                bytes: size,
                largest: (path.to_string(), size),
                ..Default::default()
            }),
        }
    }
    for v in &mut per {
        v.free = rivet_platform::storage::free_space(&v.root).ok();
        v.fs = rivet_platform::storage::volume_info(&v.root).fs;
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
    fn fat32_refuses_files_over_4_gb() {
        let v = VolumeUse {
            root: PathBuf::from("F:\\"),
            bytes: 5 << 30,
            free: Some(100 << 30),
            fs: "FAT32".into(),
            largest: ("data/install.wim".into(), 5 << 30),
        };
        assert!(v.too_big() && !v.fits());
        assert!(v.problem().unwrap().contains("install.wim"), "{:?}", v.problem());
        let e = v.error("this install").unwrap();
        assert!(e.message.contains("can't hold files over 4 GB"), "{}", e.message);
        let ntfs = VolumeUse {
            fs: "NTFS".into(),
            ..v.clone()
        };
        assert!(ntfs.fits() && ntfs.error("x").is_none());
        let full = VolumeUse {
            free: Some(1 << 30),
            ..ntfs
        };
        assert_eq!(full.problem().as_deref(), Some("NOT ENOUGH SPACE"));
        assert_eq!(full.error("x").unwrap().kind, crate::ErrorKind::DiskFull);
    }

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
