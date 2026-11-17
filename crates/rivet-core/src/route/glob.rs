//! Case-insensitive globs over `/`-separated archive paths.
//!
//! * `*` any run of characters within one path component, `?` one character,
//!   `[a-z]` / `[!0-9]` character classes, `**` any number of components.
//! * A pattern without `/` matches a *name* at any depth (`*.dll` matches
//!   `bin/x/y.dll`). A pattern with `/` is anchored at the archive root.
//!   A trailing `/` means "this folder and everything in it".
//! * A pattern that matches a folder also matches everything inside it.

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Lit(char),
    Star,
    One,
    Class(Vec<(char, char)>, bool),
}

#[derive(Clone, Debug, PartialEq)]
enum Seg {
    DoubleStar,
    Pat(Vec<Tok>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Glob {
    text: String,
    segs: Vec<Seg>,
    /// Pattern has no `/`: match the last component of any path (or ancestor).
    name_only: bool,
    /// Literal leading folders (e.g. `assets` for `assets/**`), lower-cased.
    base: Vec<String>,
    /// `dir/**` or `dir/`: the folder, as written (for junctions).
    folder: Option<std::path::PathBuf>,
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn parse_seg(s: &str) -> Result<Seg, String> {
    if s == "**" {
        return Ok(Seg::DoubleStar);
    }
    let mut toks = Vec::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '*' => {
                if toks.last() != Some(&Tok::Star) {
                    toks.push(Tok::Star);
                }
            }
            '?' => toks.push(Tok::One),
            '[' => {
                let mut neg = false;
                if matches!(it.peek(), Some('!') | Some('^')) {
                    neg = true;
                    it.next();
                }
                let mut ranges = Vec::new();
                let mut closed = false;
                let mut first = true;
                while let Some(c) = it.next() {
                    if c == ']' && !first {
                        closed = true;
                        break;
                    }
                    first = false;
                    let lo = lower(c);
                    if it.peek() == Some(&'-') {
                        it.next();
                        match it.next() {
                            Some(']') | None => {
                                ranges.push((lo, lo));
                                ranges.push(('-', '-'));
                                closed = true;
                                break;
                            }
                            Some(hi) => ranges.push((lo, lower(hi))),
                        }
                    } else {
                        ranges.push((lo, lo));
                    }
                }
                if !closed {
                    return Err(format!("unclosed '[' in \"{s}\""));
                }
                toks.push(Tok::Class(ranges, neg));
            }
            c => toks.push(Tok::Lit(lower(c))),
        }
    }
    Ok(Seg::Pat(toks))
}

fn match_toks(t: &[Tok], s: &[char]) -> bool {
    match t.first() {
        None => s.is_empty(),
        Some(Tok::Star) => (0..=s.len()).any(|i| match_toks(&t[1..], &s[i..])),
        Some(Tok::One) => !s.is_empty() && match_toks(&t[1..], &s[1..]),
        Some(Tok::Lit(c)) => s.first() == Some(c) && match_toks(&t[1..], &s[1..]),
        Some(Tok::Class(r, neg)) => {
            s.first()
                .is_some_and(|ch| r.iter().any(|&(a, b)| a <= *ch && *ch <= b) != *neg)
                && match_toks(&t[1..], &s[1..])
        }
    }
}

fn match_segs(p: &[Seg], s: &[Vec<char>]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some(Seg::DoubleStar) => (0..=s.len()).any(|i| match_segs(&p[1..], &s[i..])),
        Some(Seg::Pat(t)) => !s.is_empty() && match_toks(t, &s[0]) && match_segs(&p[1..], &s[1..]),
    }
}

impl Glob {
    pub fn new(pattern: &str) -> Result<Glob, String> {
        let p = pattern.trim().replace('\\', "/");
        if p.is_empty() {
            return Err("empty pattern".into());
        }
        let dir = p.ends_with('/');
        let p = p
            .trim_start_matches("./")
            .trim_start_matches('/')
            .trim_end_matches('/');
        if p.is_empty() {
            return Err(format!("pattern \"{pattern}\" matches nothing"));
        }
        let name_only = !p.contains('/') && !dir;
        let mut segs = Vec::new();
        for s in p.split('/').filter(|s| !s.is_empty() && *s != ".") {
            if s == ".." {
                return Err(format!("\"..\" isn't allowed in patterns (\"{pattern}\")"));
            }
            segs.push(parse_seg(s)?);
        }
        let literal: Vec<&str> = p
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .take_while(|s| !s.contains(['*', '?', '[']))
            .collect();
        let whole = !name_only
            && !literal.is_empty()
            && ((dir && segs.len() == literal.len())
                || (segs.len() == literal.len() + 1 && segs.last() == Some(&Seg::DoubleStar)));
        let folder = whole.then(|| literal.iter().collect::<std::path::PathBuf>());
        let base = literal.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>();
        // A fully literal anchored pattern (e.g. "docs/readme.txt") has no
        // folder to strip beyond its parent.
        let base = if !name_only && base.len() == segs.len() && !dir {
            base[..base.len() - 1].to_vec()
        } else if name_only {
            Vec::new()
        } else {
            base
        };
        Ok(Glob {
            text: pattern.trim().to_string(),
            segs,
            name_only,
            base,
            folder,
        })
    }

    /// For `dir/**` or `dir/`: the folder it covers.
    pub fn whole_folder(&self) -> Option<&std::path::Path> {
        self.folder.as_deref()
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Number of leading path components this pattern's literal base covers.
    pub fn base_len(&self) -> usize {
        self.base.len()
    }

    /// Does `path` (`/`-separated, relative) match, directly or through one
    /// of its parent folders?
    pub fn matches(&self, path: &str) -> bool {
        let comps: Vec<Vec<char>> = path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().map(lower).collect())
            .collect();
        if self.name_only {
            let Seg::Pat(t) = &self.segs[0] else {
                return true; // "**"
            };
            return comps.iter().any(|c| match_toks(t, c));
        }
        (1..=comps.len()).any(|n| match_segs(&self.segs, &comps[..n]))
    }
}

/// Parse a `;`-separated list of patterns.
pub fn parse_list(s: &str) -> Result<Vec<Glob>, String> {
    let v: Vec<Glob> = s
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(Glob::new)
        .collect::<Result<_, _>>()?;
    if v.is_empty() {
        return Err(format!("no patterns in \"{s}\""));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &str, s: &str) -> bool {
        Glob::new(p).unwrap().matches(s)
    }

    #[test]
    fn name_patterns_match_at_any_depth() {
        assert!(m("*.exe", "app.exe"));
        assert!(m("*.exe", "bin/x64/App.EXE"));
        assert!(!m("*.exe", "app.exe.config"));
        assert!(m("*.dll", "a/b/c.dll"));
        assert!(m("readme*", "docs/README.md"));
        // A matching folder covers its contents.
        assert!(m("assets", "game/assets/tex/a.png"));
        assert!(!m("asset", "game/assets/tex/a.png"));
    }

    #[test]
    fn anchored_patterns() {
        assert!(m("assets/**", "assets/tex/a.png"));
        assert!(m("assets/**", "assets/x"));
        assert!(!m("assets/**", "game/assets/x"));
        assert!(m("assets/", "assets/tex/a.png"));
        assert!(m("data/*.pak", "data/a.pak"));
        assert!(!m("data/*.pak", "data/sub/a.pak"));
        assert!(m("data/**/*.pak", "data/sub/deeper/a.pak"));
        assert!(m("data/**/*.pak", "data/a.pak"));
        assert!(m("**/*.txt", "a/b.txt"));
        assert!(m("**/*.txt", "b.txt"));
        assert!(m("/root.txt", "root.txt"));
        assert!(m("bin", "bin/x.exe"), "folder by name");
    }

    #[test]
    fn wildcards_and_classes() {
        assert!(m("file?.bin", "file1.bin"));
        assert!(!m("file?.bin", "file10.bin"));
        assert!(m("lang/[a-c]*.json", "lang/b-en.json"));
        assert!(!m("lang/[!a-c]*.json", "lang/b-en.json"));
        assert!(m("lang/[!a-c]*.json", "lang/de.json"));
        assert!(m("*.[Pp][Aa][Kk]", "x.PAK"));
        assert!(m("**", "anything/at/all"));
    }

    #[test]
    fn bases_for_routing() {
        assert_eq!(Glob::new("assets/**").unwrap().base_len(), 1);
        assert_eq!(Glob::new("assets/").unwrap().base_len(), 1);
        assert_eq!(Glob::new("game/data/*.pak").unwrap().base_len(), 2);
        assert_eq!(Glob::new("*.exe").unwrap().base_len(), 0);
        assert_eq!(Glob::new("docs/readme.txt").unwrap().base_len(), 1);
        assert_eq!(Glob::new("**/*.txt").unwrap().base_len(), 0);
    }

    #[test]
    fn bad_patterns() {
        assert!(Glob::new("").is_err());
        assert!(Glob::new("/").is_err());
        assert!(Glob::new("a/../b").is_err());
        assert!(Glob::new("[abc").is_err());
        assert!(parse_list(" ; ").is_err());
        assert_eq!(parse_list("*.exe; *.dll").unwrap().len(), 2);
    }
}
