//! Turn an archive entry name into a safe relative Windows path.
//!
//! Archives are untrusted input. A hostile entry name must never be able to
//! write outside the destination (zip-slip), hit an alternate data stream,
//! open a device, or collide with another entry once Windows normalises it.

use std::path::PathBuf;

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Debug, PartialEq, Eq)]
pub struct SafePath {
    pub rel: PathBuf,
    /// Case-folded `/`-joined form, for collision detection.
    pub key: String,
    /// Set when the name had to be adjusted (still safe, but not verbatim).
    pub note: Option<String>,
}

/// Validate and normalise `name`. Returns `Ok(None)` for names that denote the
/// archive root itself (e.g. `./`).
pub fn safe_path(name: &str) -> Result<Option<SafePath>, String> {
    let unified = name.replace('\\', "/");
    if unified.starts_with('/') {
        return Err(format!("\"{name}\" is an absolute path"));
    }
    let b = unified.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return Err(format!("\"{name}\" names a drive"));
    }
    let mut parts: Vec<String> = Vec::new();
    let mut note = None;
    for comp in unified.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            return Err(format!("\"{name}\" points outside the destination (..)"));
        }
        if comp.contains(':') {
            return Err(format!(
                "\"{name}\" contains ':' (would write an alternate data stream)"
            ));
        }
        let mut c: String = comp
            .chars()
            .map(|ch| {
                if ch.is_control() || "<>\"|?*".contains(ch) {
                    '_'
                } else {
                    ch
                }
            })
            .collect();
        // Windows silently drops trailing dots and spaces, so "a." and "a"
        // would be the same file, and "..." would become "..".
        let trimmed = c.trim_end_matches(['.', ' ']).to_string();
        if trimmed.is_empty() {
            return Err(format!(
                "\"{name}\" has a component made only of dots/spaces"
            ));
        }
        if trimmed != c {
            c = trimmed;
        }
        let stem = c.split('.').next().unwrap_or("").trim_end();
        if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
            c.insert(0, '_');
        }
        if c != comp {
            note = Some(format!("\"{name}\" was renamed to be a valid Windows name"));
        }
        parts.push(c);
    }
    if parts.is_empty() {
        return Ok(None);
    }
    let key = parts.join("/").to_lowercase();
    let rel: PathBuf = parts.iter().collect();
    Ok(Some(SafePath { rel, key, note }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(n: &str) -> String {
        safe_path(n)
            .unwrap()
            .unwrap()
            .rel
            .to_string_lossy()
            .replace('\\', "/")
    }

    #[test]
    fn normal_paths() {
        assert_eq!(ok("a/b/c.txt"), "a/b/c.txt");
        assert_eq!(ok("./a//b/./c"), "a/b/c");
        assert_eq!(ok("dir\\sub\\f.dll"), "dir/sub/f.dll");
        assert_eq!(ok("dir/"), "dir");
        assert!(safe_path("./").unwrap().is_none());
    }

    #[test]
    fn rejects_escapes() {
        for bad in [
            "../evil",
            "a/../../evil",
            "/etc/passwd",
            "\\\\server\\share\\x",
            "C:\\Windows\\x.dll",
            "c:x",
            "file.txt:stream",
            "a/.../b",
            "a/ . /b",
        ] {
            assert!(safe_path(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn renames_invalid_names() {
        assert_eq!(ok("a/CON"), "a/_CON");
        assert_eq!(ok("nul.txt"), "_nul.txt");
        assert_eq!(ok("x?y*.txt"), "x_y_.txt");
        assert_eq!(ok("trail. "), "trail");
        assert!(safe_path("trail.").unwrap().unwrap().note.is_some());
        assert!(safe_path("fine.txt").unwrap().unwrap().note.is_none());
    }

    #[test]
    fn case_folded_key() {
        assert_eq!(
            safe_path("Dir/File.TXT").unwrap().unwrap().key,
            "dir/file.txt"
        );
    }
}
