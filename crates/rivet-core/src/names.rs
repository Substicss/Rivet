//! Output file naming: `Content-Disposition` parsing and Windows-safe file names.

use crate::url::percent_decode;

/// Extract the file name from a `Content-Disposition` header. Prefers the
/// RFC 5987 `filename*=` form when it is present.
pub fn content_disposition_filename(v: &str) -> Option<String> {
    let mut plain = None;
    for part in split_params(v) {
        let part = part.trim();
        let Some((k, val)) = part.split_once('=') else {
            continue;
        };
        let k = k.trim().to_ascii_lowercase();
        let val = val.trim();
        if k == "filename*" {
            // charset'lang'pct-encoded
            let mut it = val.splitn(3, '\'');
            let (charset, _lang, enc) = (it.next()?, it.next()?, it.next()?);
            if charset.eq_ignore_ascii_case("utf-8") || charset.eq_ignore_ascii_case("iso-8859-1") {
                let s = percent_decode(enc.trim_matches('"'));
                if !s.is_empty() {
                    return Some(s);
                }
            }
        } else if k == "filename" {
            let s = if let Some(q) = val.strip_prefix('"') {
                unquote(q)
            } else {
                val.to_string()
            };
            if !s.is_empty() {
                plain = Some(s);
            }
        }
    }
    plain
}

/// Split on `;` outside of quoted strings.
fn split_params(v: &str) -> Vec<&str> {
    let mut out = vec![];
    let (mut start, mut quoted, mut esc) = (0, false, false);
    for (i, c) in v.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match c {
            '\\' if quoted => esc = true,
            '"' => quoted = !quoted,
            ';' if !quoted => {
                out.push(&v[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&v[start..]);
    out
}

fn unquote(s: &str) -> String {
    let mut out = String::new();
    let mut esc = false;
    for c in s.chars() {
        if esc {
            out.push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == '"' {
            break;
        } else {
            out.push(c);
        }
    }
    out
}

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Make a server-supplied name safe as a single Windows file name. It strips any
/// directory part (no path traversal), illegal characters, trailing dots and
/// spaces, and reserved device names.
pub fn sanitize_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = base
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed_len = s.trim_end_matches(['.', ' ']).len();
    s.truncate(trimmed_len);
    let s = s.trim_start().to_string();
    let mut s = if s.is_empty() || s == "." || s == ".." {
        "download".to_string()
    } else {
        s
    };
    let stem = s.split('.').next().unwrap_or("").trim_end();
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        s.insert(0, '_');
    }
    // Keep well under MAX_PATH components (255 UTF-16 units); preserve extension.
    if s.encode_utf16().count() > 200 {
        let ext = s
            .rfind('.')
            .map(|i| s[i..].to_string())
            .filter(|e| e.len() <= 16)
            .unwrap_or_default();
        let mut stem: String = s[..s.len() - ext.len()].to_string();
        while stem.encode_utf16().count() + ext.encode_utf16().count() > 200 {
            stem.pop();
        }
        s = stem + &ext;
    }
    s
}

/// Parse an HTTP date (`Tue, 17 Nov 2026 12:00:00 GMT`, RFC 9110
/// IMF-fixdate) to a system time.
pub fn parse_http_date(s: &str) -> Option<std::time::SystemTime> {
    let mut it = s.split_whitespace();
    let _weekday = it.next()?;
    let day: u64 = it.next()?.parse().ok()?;
    let month = match it.next()?.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':').map(|p| p.parse::<u64>().ok());
    let (h, m, sec) = (hms.next()??, hms.next()??, hms.next()??);
    if !(1..=31).contains(&day) || h > 23 || m > 59 || sec > 60 || year < 1970 {
        return None;
    }
    // Days from 1970-01-01 (civil-from-days, Howard Hinnant's algorithm).
    let (y, mo) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * mo as i64 + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = days as u64 * 86400 + h * 3600 + m * 60 + sec;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_dates() {
        let t = parse_http_date("Tue, 17 Nov 2026 12:00:00 GMT").unwrap();
        let secs = t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs, 1_794_916_800);
        let e = parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT").unwrap();
        assert_eq!(e, std::time::UNIX_EPOCH);
        assert_eq!(parse_http_date("29 Feb 2024 nonsense"), None);
        assert_eq!(parse_http_date(""), None);
    }

    #[test]
    fn content_disposition() {
        assert_eq!(
            content_disposition_filename("attachment; filename=\"a b.zip\"").unwrap(),
            "a b.zip"
        );
        assert_eq!(
            content_disposition_filename("attachment; filename=plain.bin").unwrap(),
            "plain.bin"
        );
        assert_eq!(
            content_disposition_filename(
                "attachment; filename=\"x.zip\"; filename*=UTF-8''%C3%BC.zip"
            )
            .unwrap(),
            "ü.zip"
        );
        assert_eq!(
            content_disposition_filename("attachment; filename=\"semi;colon.zip\"").unwrap(),
            "semi;colon.zip"
        );
        assert_eq!(
            content_disposition_filename("attachment; filename=\"q\\\"t.zip\"").unwrap(),
            "q\"t.zip"
        );
        assert_eq!(content_disposition_filename("inline"), None);
    }

    #[test]
    fn sanitizes() {
        assert_eq!(sanitize_file_name("../../evil.exe"), "evil.exe");
        assert_eq!(sanitize_file_name("..\\..\\evil.exe"), "evil.exe");
        assert_eq!(sanitize_file_name("C:\\Windows\\x.dll"), "x.dll");
        assert_eq!(
            sanitize_file_name("a<b>c:d\"e|f?g*h.txt"),
            "a_b_c_d_e_f_g_h.txt"
        );
        assert_eq!(sanitize_file_name("name. . "), "name");
        assert_eq!(sanitize_file_name("CON"), "_CON");
        assert_eq!(sanitize_file_name("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_file_name("console.txt"), "console.txt");
        assert_eq!(sanitize_file_name(""), "download");
        assert_eq!(sanitize_file_name(".."), "download");
        assert_eq!(sanitize_file_name("a\u{0}b"), "a_b");
        let long = format!("{}.tar.gz", "x".repeat(400));
        let s = sanitize_file_name(&long);
        assert!(s.len() <= 200 && s.ends_with(".gz"));
    }
}
