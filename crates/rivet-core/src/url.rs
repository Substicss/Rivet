//! Minimal http/https URL handling. Deliberately small (no IDNA tables): hosts
//! must be ASCII; internationalised names must be given in punycode (`xn--`).

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    pub fn default_port(self) -> u16 {
        match self {
            Scheme::Http => 80,
            Scheme::Https => 443,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub scheme: Scheme,
    /// Lower-case host. IPv6 literals are stored without brackets.
    pub host: String,
    pub port: u16,
    /// Always starts with `/`. Includes the query, never the fragment.
    pub path_and_query: String,
}

impl Url {
    pub fn parse(input: &str) -> Result<Url, String> {
        let s = input.trim();
        let (scheme, rest) = if let Some(r) = strip_prefix_ci(s, "https://") {
            (Scheme::Https, r)
        } else if let Some(r) = strip_prefix_ci(s, "http://") {
            (Scheme::Http, r)
        } else {
            return Err(format!(
                "unsupported link \"{s}\": only http:// and https:// links are supported"
            ));
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(end);
        if authority.contains('@') {
            return Err("links with a user name or password in them are not supported".into());
        }
        let (host, port) = parse_authority(authority, scheme)?;
        let tail = tail.split('#').next().unwrap_or("");
        let path_and_query = if tail.is_empty() {
            "/".to_string()
        } else if tail.starts_with('?') {
            format!("/{tail}")
        } else {
            tail.to_string()
        };
        Ok(Url {
            scheme,
            host,
            port,
            path_and_query: encode_unsafe(&path_and_query),
        })
    }

    /// Resolve a `Location` header against this URL (RFC 3986 section 5.2, simplified).
    pub fn join(&self, location: &str) -> Result<Url, String> {
        let loc = location.trim();
        if strip_prefix_ci(loc, "http://").is_some() || strip_prefix_ci(loc, "https://").is_some() {
            return Url::parse(loc);
        }
        if let Some(rest) = loc.strip_prefix("//") {
            return Url::parse(&format!("{}://{rest}", self.scheme.as_str()));
        }
        let loc = loc.split('#').next().unwrap_or("");
        let mut out = self.clone();
        if loc.is_empty() {
            return Ok(out);
        }
        let joined = if loc.starts_with('/') {
            loc.to_string()
        } else if loc.starts_with('?') {
            format!("{}{loc}", self.path())
        } else {
            let base = self.path();
            let dir = &base[..base.rfind('/').map(|i| i + 1).unwrap_or(0)];
            format!("{dir}{loc}")
        };
        let (p, q) = match joined.find('?') {
            Some(i) => joined.split_at(i),
            None => (joined.as_str(), ""),
        };
        out.path_and_query = encode_unsafe(&format!("{}{q}", remove_dot_segments(p)));
        Ok(out)
    }

    pub fn path(&self) -> &str {
        self.path_and_query.split('?').next().unwrap_or("/")
    }

    /// Value for the `Host` header.
    pub fn host_header(&self) -> String {
        let h = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == self.scheme.default_port() {
            h
        } else {
            format!("{h}:{}", self.port)
        }
    }

    /// Last path segment, percent-decoded (for naming the output file).
    pub fn file_name_hint(&self) -> Option<String> {
        let seg = self.path().rsplit('/').next()?;
        if seg.is_empty() {
            return None;
        }
        Some(percent_decode(seg))
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}://{}{}",
            self.scheme.as_str(),
            self.host_header(),
            self.path_and_query
        )
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn parse_authority(a: &str, scheme: Scheme) -> Result<(String, u16), String> {
    if a.is_empty() {
        return Err("the link has no host name".into());
    }
    let (host, port_str) = if let Some(rest) = a.strip_prefix('[') {
        let close = rest.find(']').ok_or("unterminated IPv6 address in link")?;
        let host = &rest[..close];
        let after = &rest[close + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => return Err("invalid characters after IPv6 address".into()),
        };
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
        {
            return Err("invalid IPv6 address in link".into());
        }
        (host.to_ascii_lowercase(), port)
    } else {
        let (h, p) = match a.rfind(':') {
            Some(i) => (&a[..i], Some(&a[i + 1..])),
            None => (a, None),
        };
        if !h.is_ascii() {
            return Err(
                "international domain names must be given in punycode (xn--...) form for now"
                    .into(),
            );
        }
        if h.is_empty()
            || !h
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
        {
            return Err(format!("invalid host name \"{h}\""));
        }
        (h.to_ascii_lowercase(), p)
    };
    let port = match port_str {
        None | Some("") => scheme.default_port(),
        Some(p) => p
            .parse::<u16>()
            .map_err(|_| format!("invalid port \"{p}\""))?,
    };
    if port == 0 {
        return Err("port 0 is not valid".into());
    }
    Ok((host, port))
}

/// Percent-encode bytes that may not appear raw in a request target
/// (space, controls, non-ASCII, `"<>\^`{|}`). Existing `%XX` escapes are kept.
fn encode_unsafe(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b <= 0x20 || b >= 0x7f || b"\"<>\\^`{|}".contains(&b) {
            out.push_str(&format!("%{b:02X}"));
        } else {
            out.push(b as char);
        }
    }
    out
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn remove_dot_segments(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let trailing = path.ends_with("/.") || path.ends_with("/..") || path.ends_with('/');
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let mut s = String::from("/");
    s.push_str(&out.join("/"));
    if trailing && s.len() > 1 {
        s.push('/');
    }
    s
}

/// A magnet link, a `.torrent` URL or file, or a bare info hash. Known in
/// every build, so the lite build can say torrents need the full one.
pub fn is_torrent_source(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    if l.starts_with("magnet:") {
        return true;
    }
    let path = l.split(['?', '#']).next().unwrap_or("");
    if path.ends_with(".torrent") {
        return true;
    }
    l.len() == 40 && l.bytes().all(|b| b.is_ascii_hexdigit()) && !std::path::Path::new(s).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_torrent_sources() {
        assert!(is_torrent_source("magnet:?xt=urn:btih:abc"));
        assert!(is_torrent_source("MAGNET:?xt=urn:btih:abc"));
        assert!(is_torrent_source("https://example.com/a/b.torrent?x=1"));
        assert!(is_torrent_source(r"C:\Downloads\thing.torrent"));
        assert!(is_torrent_source(
            "0123456789abcdef0123456789abcdef01234567"
        ));
        assert!(!is_torrent_source("https://example.com/a.zip"));
        assert!(!is_torrent_source("archive.tar.gz"));
    }

    #[test]
    fn parses_basic() {
        let u = Url::parse("https://Example.COM/a/b.zip?x=1#frag").unwrap();
        assert_eq!(u.scheme, Scheme::Https);
        assert_eq!(u.host, "example.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path_and_query, "/a/b.zip?x=1");
        assert_eq!(u.to_string(), "https://example.com/a/b.zip?x=1");
    }

    #[test]
    fn parses_ports_and_ipv6() {
        let u = Url::parse("http://127.0.0.1:8080").unwrap();
        assert_eq!((u.port, u.path_and_query.as_str()), (8080, "/"));
        let u = Url::parse("http://[::1]:9/x").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.host_header(), "[::1]:9");
        let u = Url::parse("https://h:443/").unwrap();
        assert_eq!(u.host_header(), "h");
        let u = Url::parse("http://h?q").unwrap();
        assert_eq!(u.path_and_query, "/?q");
    }

    #[test]
    fn rejects_bad() {
        assert!(Url::parse("ftp://x/").is_err());
        assert!(Url::parse("https://user:pw@x/").is_err());
        assert!(Url::parse("https://:80/").is_err());
        assert!(Url::parse("https://x:99999/").is_err());
        assert!(Url::parse("https://bücher.de/").is_err());
        assert!(Url::parse("https://a b/").is_err());
    }

    #[test]
    fn encodes_spaces_and_unicode() {
        let u = Url::parse("http://h/My File ü.zip").unwrap();
        assert_eq!(u.path_and_query, "/My%20File%20%C3%BC.zip");
        assert_eq!(u.file_name_hint().unwrap(), "My File ü.zip");
    }

    #[test]
    fn joins_locations() {
        let b = Url::parse("https://h/dir/sub/file?x").unwrap();
        assert_eq!(b.join("https://o/z").unwrap().to_string(), "https://o/z");
        assert_eq!(b.join("//cdn/p").unwrap().to_string(), "https://cdn/p");
        assert_eq!(b.join("/abs").unwrap().to_string(), "https://h/abs");
        assert_eq!(
            b.join("rel.zip").unwrap().to_string(),
            "https://h/dir/sub/rel.zip"
        );
        assert_eq!(
            b.join("../up.zip?q=1#f").unwrap().to_string(),
            "https://h/dir/up.zip?q=1"
        );
        assert_eq!(
            b.join("?y").unwrap().to_string(),
            "https://h/dir/sub/file?y"
        );
        assert_eq!(
            b.join("./a/../b/").unwrap().to_string(),
            "https://h/dir/sub/b/"
        );
    }

    #[test]
    fn decodes_percent() {
        assert_eq!(percent_decode("a%20b%zz%4"), "a b%zz%4");
    }
}
