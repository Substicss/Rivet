//! A folder as the source: its files are copied through the same output
//! sink as an archive's, so routes, picks, overwrite policies, verify and
//! repair, rollback, post-install and limits all work the same way.
//!
//! Links (symbolic links and junctions) inside the folder are skipped, not
//! followed: they could point outside it or back into it. A `.rivet`
//! folder at the top (an earlier Rivet install's record and uninstaller)
//! is skipped too, and copying a folder into itself is refused.

use super::out::OutputSink;
use super::path::safe_path;
use super::{EntryInfo, ExtractOptions, ExtractReport, Warnings};
use crate::control::{Control, StopReason};
use crate::error::{Error, ErrorKind, Result};
use crate::progress::{Progress, Stage};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::time::SystemTime;

const MAX_DEPTH: usize = 256;

struct Item {
    /// `/`-separated, relative to the source folder.
    rel: String,
    full: PathBuf,
    dir: bool,
    size: u64,
    mtime: Option<SystemTime>,
}

fn is_link(m: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || m.file_type().is_symlink()
    }
    #[cfg(not(windows))]
    {
        m.file_type().is_symlink()
    }
}

/// Every file and folder under `src`, sorted, without following links.
fn walk(src: &Path, warn: &mut Warnings) -> Result<Vec<Item>> {
    let err = |p: &Path, e| Error::disk(format!("Couldn't read {}", p.display()), e);
    let mut out = Vec::new();
    let mut stack = vec![(src.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, prefix, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(Error::new(
                ErrorKind::Usage,
                format!("{} is nested too deeply", dir.display()),
            ));
        }
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .map_err(|e| err(&dir, e))?
            .collect::<std::io::Result<_>>()
            .map_err(|e| err(&dir, e))?;
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            if depth == 0 && name.eq_ignore_ascii_case(crate::download::STATE_DIR) {
                warn.push(format!(
                    "skipped {}: Rivet's own records from an earlier install",
                    e.path().display()
                ));
                continue;
            }
            let m = e.metadata().map_err(|x| err(&e.path(), x))?;
            if is_link(&m) {
                warn.push(format!("skipped {rel}: a link (not followed)"));
                continue;
            }
            if m.is_dir() {
                out.push(Item {
                    rel: rel.clone(),
                    full: e.path(),
                    dir: true,
                    size: 0,
                    mtime: None,
                });
                subdirs.push((e.path(), rel, depth + 1));
            } else if m.is_file() {
                out.push(Item {
                    rel,
                    full: e.path(),
                    dir: false,
                    size: m.len(),
                    mtime: m.modified().ok(),
                });
            }
        }
        // Depth first, in name order.
        stack.extend(subdirs.into_iter().rev());
    }
    Ok(out)
}

fn same_or_inside(p: &Path, root: &Path) -> bool {
    let norm = |x: &Path| {
        let a = std::fs::canonicalize(x).unwrap_or_else(|_| std::path::absolute(x).unwrap_or(x.to_path_buf()));
        a.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
    };
    let (p, r) = (norm(p), norm(root));
    p == r || p.starts_with(&format!("{r}\\")) || p.starts_with(&format!("{r}/"))
}

/// The nearest existing ancestor of `p` (the destination may not exist yet).
fn existing(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut q = abs.as_path();
    loop {
        if q.exists() {
            // Keep the part that doesn't exist yet.
            let rest = abs.strip_prefix(q).unwrap_or(Path::new(""));
            return std::fs::canonicalize(q).unwrap_or(q.to_path_buf()).join(rest);
        }
        match q.parent() {
            Some(x) => q = x,
            None => return abs,
        }
    }
}

/// Entries of a folder (for listings and previews).
pub fn list(src: &Path) -> Result<Vec<EntryInfo>> {
    let mut warn = Vec::new();
    Ok(walk(src, &mut warn)?
        .into_iter()
        .filter_map(|i| {
            safe_path(&i.rel).ok().flatten().map(|p| EntryInfo {
                path: super::slash(&p.rel),
                size: i.size,
                dir: i.dir,
            })
        })
        .collect())
}

/// Copy the folder `src` into `dest` (and wherever routes send files).
pub fn extract_folder(
    src: &Path,
    dest: &Path,
    opts: &ExtractOptions,
    progress: &Progress,
    control: &Control,
) -> Result<ExtractReport> {
    let mut targets = vec![existing(dest)];
    targets.extend(opts.rules.iter().map(|r| existing(&r.target)));
    if targets.iter().any(|t| same_or_inside(t, src)) {
        return Err(Error::new(
            ErrorKind::Usage,
            format!(
                "Can't install {} into itself: choose a destination outside that folder",
                src.display()
            ),
        ));
    }
    progress.set_stage(Stage::Extracting);
    let mut warn = Vec::new();
    let items = walk(src, &mut warn)?;
    let total: u64 = items.iter().map(|i| i.size).sum();
    progress.total.store(total, Relaxed);
    let mut sink = OutputSink::new(
        opts.router(dest),
        opts.overwrite,
        opts.writers.min(opts.limits.thread_budget()),
        opts.log_path.clone(),
        opts.tag.clone(),
        opts.limits.clone(),
        control,
        progress,
    )?;
    sink.set_check(opts.check);
    let result = (|| -> Result<()> {
        let mut files = Vec::new();
        for i in items {
            let sp = safe_path(&i.rel).map_err(|m| {
                Error::new(ErrorKind::Usage, format!("Can't copy a file with this name: {m}"))
            })?;
            let Some(sp) = sp else { continue };
            if let Some(n) = &sp.note {
                warn.push(n.clone());
            }
            if i.dir {
                sink.mkdir(&sp.rel, &sp.key)?;
            } else {
                files.push((sp, i));
            }
        }
        let names: Vec<(String, u64)> = files.iter().map(|(sp, i)| (super::slash(&sp.rel), i.size)).collect();
        sink.check_space(names.iter().map(|(n, s)| (n.as_str(), *s)))?;
        sink.prefill(names.iter().map(|(n, s)| (n.as_str(), *s)));
        let mut done = 0u64;
        for (sp, i) in files {
            if let Some(r) = control.stopped() {
                return Err(crate::download::stopped_error(r));
            }
            let wanted = sink.begin_file(&sp.rel, &sp.key, Some(i.size), i.mtime)?;
            if wanted {
                let mut f = std::fs::File::open(&i.full)
                    .map_err(|e| Error::disk(format!("Couldn't read {}", i.full.display()), e))?;
                let mut copied = 0u64;
                loop {
                    let n = sink
                        .fill_from(&mut f, u64::MAX, None)
                        .map_err(|e| Error::disk(format!("Couldn't read {}", i.full.display()), e))?;
                    if n == 0 {
                        break;
                    }
                    copied += n as u64;
                    progress.consumed.store(done + copied, Relaxed);
                }
                if copied != i.size {
                    return Err(Error::new(
                        ErrorKind::Changed,
                        format!("{} changed while it was being copied; run again", i.full.display()),
                    ));
                }
            }
            sink.end_file()?;
            done += i.size;
            progress.consumed.store(done, Relaxed);
        }
        sink.wait_written()
    })();
    match result {
        Ok(()) => Ok(ExtractReport {
            format: "folder".into(),
            stats: sink.finish()?,
            warnings: warn,
        }),
        Err(e) => {
            match control.stopped() {
                Some(StopReason::Interrupt) => sink.suspend(),
                _ => sink.rollback(),
            }
            match control.stopped() {
                Some(r) => Err(crate::download::stopped_error(r)),
                None => Err(e),
            }
        }
    }
}
