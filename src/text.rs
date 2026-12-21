//! How sizes, counts, dates and names are written.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Never wider than nine columns.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let (mut v, mut unit) = (bytes as f64, 0);
    while v >= 999.95 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[unit]) }
}

pub fn count(n: u64) -> String {
    match n {
        0..10_000 => exact(n),
        10_000..1_000_000 => format!("{:.0}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

/// Every digit, in groups of three.
pub fn exact(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

/// A doubt gets a sign when it is over one percent and could change the number shown.
pub fn matters(low: u64, high: u64) -> bool {
    size(low) != size(high) && (high - low) as f64 > high as f64 / 100.0
}

/// What a delete gives back, in eleven columns: `≥` when more may follow, `≤` when all of
/// it depends on data nobody else uses.
pub fn frees(certain: u64, maybe: u64) -> String {
    match certain {
        c if !matters(c, c + maybe) => size(c),
        0 => format!("≤ {}", size(maybe)),
        c => format!("≥ {}", size(c)),
    }
}

/// A size on disk of which `doubtful` may be less in truth.
pub fn disk(bytes: u64, doubtful: u64) -> String {
    let sign = if matters(bytes - doubtful.min(bytes), bytes) { "≤ " } else { "" };
    format!("{sign}{}", size(bytes))
}

/// Two bounds of one size: `4.2 to 5.3 GiB`, or a single size where both read the same.
pub fn range(low: u64, high: u64) -> String {
    let (a, b) = (size(low), size(high));
    match (a.split_once(' '), b.split_once(' ')) {
        _ if a == b => b,
        _ if low == 0 => format!("0 to {b}"),
        (Some((n, unit)), Some((_, same))) if unit == same => format!("{n} to {b}"),
        _ => format!("{a} to {b}"),
    }
}

pub fn items(n: u64) -> String {
    format!("{} item{}", count(n), if n == 1 { "" } else { "s" })
}

pub fn date(seconds: u32) -> String {
    let (y, m, d) = crate::sys::local_date(seconds);
    format!("{y:04}-{m:02}-{d:02}")
}

/// A name as it can be shown. Whatever would be invisible, look like something else or
/// steer the terminal is written out, so two different names never look the same.
pub fn name(n: &OsStr) -> String {
    let mut out = String::with_capacity(n.len());
    for part in n.as_bytes().utf8_chunks() {
        let mut before = ' ';
        for c in part.valid().chars() {
            // Two characters that Persian and Indic words and joined emoji are written with.
            let joins = matches!(c, '\u{200c}' | '\u{200d}') && !before.is_ascii() || c == '\u{fe0f}' && pictures(before);
            let space = c.is_whitespace() && !matches!(c, ' ' | '\u{3000}');
            if c.is_control() || space || (unseen(c) && !joins) {
                out.extend(c.escape_unicode());
            } else if c == '\\' {
                // Or a name that has `\u{a}` written in it would look like one with a line break.
                out.push_str("\\\\");
            } else {
                out.push(c);
            }
            before = c;
        }
        part.invalid().iter().for_each(|b| out.push_str(&format!("\\x{b:02x}")));
    }
    out
}

/// Symbols that U+FE0F turns into coloured pictures.
fn pictures(c: char) -> bool {
    matches!(c, '©' | '®' | '\u{203c}'..='\u{2bff}' | '\u{3030}' | '\u{303d}' | '\u{3297}' | '\u{3299}' | '\u{1f000}'..='\u{1faff}')
}

/// Formatting characters and blanks that take no room or show nothing.
fn unseen(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}'
        | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}' | '\u{feff}'
        | '\u{ffa0}' | '\u{fe00}'..='\u{fe0f}' | '\u{fff0}'..='\u{fffb}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

/// Columns a text takes on the screen.
pub fn width(s: &str) -> usize {
    s.width()
}

/// The end of a long path matters more than its start.
pub fn keep_end(s: &str, columns: usize) -> String {
    if width(s) <= columns {
        return s.to_owned();
    }
    // Measured as a whole: some characters are wider together than one by one.
    let room = columns.saturating_sub(1);
    let starts = s.char_indices().filter(|(_, c)| c.width() != Some(0)).map(|(at, _)| at);
    let from = starts.rev().take_while(|at| width(&s[*at..]) <= room).last().unwrap_or(s.len());
    format!("…{}", &s[from..])
}

/// The start of a text, `…` included.
pub fn keep_start(s: &str, columns: usize) -> String {
    format!("{}…", &s[..fitting(s, columns.saturating_sub(1))])
}

/// How many bytes from the start fit in this many columns.
fn fitting(s: &str, columns: usize) -> usize {
    let ends = s.char_indices().map(|(at, c)| at + c.len_utf8());
    ends.take_while(|end| width(&s[..*end]) <= columns).last().unwrap_or(0)
}

/// All of a text, on as many lines as it takes.
pub fn wrap(mut s: &str, columns: usize) -> Vec<String> {
    let mut lines = Vec::new();
    while width(s) > columns {
        // At least one character, however narrow the window is.
        let end = fitting(s, columns).max(s.chars().next().map_or(0, char::len_utf8));
        lines.push(s[..end].to_owned());
        s = &s[end..];
    }
    lines.push(s.to_owned());
    lines
}

/// Shortens paths that are read below each other. Two that would look the same are shown
/// from the folder where they part.
pub fn keep_apart(paths: &[String], columns: usize) -> Vec<String> {
    let short: Vec<String> = paths.iter().map(|p| keep_ends(p, columns)).collect();
    let common = |a: &str, b: &str| a.split('/').zip(b.split('/')).take_while(|(a, b)| a == b).count();
    let shown = |(i, p): (usize, &String)| {
        let alike = (0..paths.len()).filter(|j| *j != i && short[*j] == short[i] && paths[*j] != *p);
        match alike.map(|j| common(p, &paths[j])).min() {
            Some(n) if n > 0 => format!("…/{}", keep_ends(p.splitn(n + 1, '/').last().unwrap_or(p), columns.saturating_sub(2))),
            _ => short[i].clone(),
        }
    };
    paths.iter().enumerate().map(shown).collect()
}

/// Shortens a path in the middle: where it starts and what it is called tell files apart.
pub fn keep_ends(path: &str, columns: usize) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    if width(path) <= columns || parts.len() < 3 {
        return keep_end(path, columns);
    }
    let last = parts[parts.len() - 1];
    // The first folder and the name, then as many folders from the front as fit, then
    // from the back.
    let (mut front, mut back) = (parts[0].to_owned(), last.to_owned());
    if width(&front) + width(&back) + 3 > columns {
        return keep_end(&format!("…/{last}"), columns);
    }
    let (mut a, mut b) = (1, parts.len() - 1);
    while a < b {
        let fits = |part: &str| width(&front) + width(&back) + width(part) + 4 <= columns;
        if fits(parts[a]) {
            front = format!("{front}/{}", parts[a]);
            a += 1;
        } else if fits(parts[b - 1]) {
            b -= 1;
            back = format!("{}/{back}", parts[b]);
        } else {
            break;
        }
    }
    let left = columns.saturating_sub(width(&front) + width(&back) + 2);
    if left < 5 { format!("{front}/…/{back}") } else { format!("{front}/{}/{back}", keep_start(parts[a], left)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_fit_their_column() {
        let shown = [0, 999, 1000, 1024, 1_048_000, 322 << 30, u64::MAX].map(size);
        assert_eq!(shown, ["0 B", "999 B", "1.0 KiB", "1.0 KiB", "1.0 MiB", "322.0 GiB", "16.0 EiB"]);
        assert!((0..64).all(|b| size((1u64 << b).wrapping_sub(1)).len() <= 9));
    }

    #[test]
    fn exact_numbers() {
        assert_eq!([0, 999, 1000, 12582912].map(exact), ["0", "999", "1,000", "12,582,912"]);
        assert_eq!([frees(5, 0), frees(0, 5), frees(5, 5), frees(1 << 30, 5), frees(995 << 20, 5 << 20)], ["5 B", "≤ 5 B", "≥ 5 B", "1.0 GiB", "995.0 MiB"]);
        assert_eq!([disk(5, 0), disk(5, 1), disk(1 << 30, 9)], ["5 B", "≤ 5 B", "1.0 GiB"]);
    }

    #[test]
    fn names_and_paths() {
        assert_eq!([range(4 << 30, 5 << 30), range(1 << 20, 5 << 30), range(0, 5), range(7, 7)], ["4.0 to 5.0 GiB", "1.0 MiB to 5.0 GiB", "0 to 5 B", "7 B"]);
        assert_eq!(name(OsStr::new("a\x1b[31m\n")), "a\\u{1b}[31m\\u{a}");
        let look_alike: [&[u8]; 9] = [b"c", "c\u{200b}".as_bytes(), b"c\xff", b"c\xfe", b"c\x01", b"c\x02", b"c d", "c\u{a0}d".as_bytes(), "c\u{202e}".as_bytes()];
        let shown: std::collections::HashSet<String> = look_alike.iter().map(|n| name(OsStr::from_bytes(n))).collect();
        assert_eq!(shown.len(), look_alike.len(), "{shown:?}");
        assert_eq!(name(OsStr::new("日本 é می\u{200c}روم")), "日本 é می\u{200c}روم");
        assert_eq!(keep_end("日本語日本語", 7), "…日本語");
        assert_eq!(keep_ends("one/two/three/four/file.so", 26), "one/two/three/four/file.so");
        assert_eq!(keep_ends("one/two/three/four/file.so", 22), "one/two/…/four/file.so");
        assert_eq!(keep_ends("one/two/three/four/file.so", 14), "one/…/file.so");
        assert_eq!(keep_ends("one/incremental-1/x/file.so", 20), "one/incre…/x/file.so");
        assert_eq!(keep_ends("one/two/three/four/file.so", 9), "…/file.so");
        assert!((1..30).all(|w| keep_ends("one/two/three/four/file.so", w).chars().count() <= w));
        let builds = ["v/target/lanes/one/debug/build/lib.so", "v/target/lanes/two/debug/build/lib.so", "v/x"].map(String::from);
        assert_eq!(keep_apart(&builds, 22), ["…/one/debug/…/lib.so", "…/two/debug/…/lib.so", "v/x"]);
        assert_eq!(keep_apart(&builds, 60), builds);
        // A picture is wider than its characters one by one.
        assert_eq!((width("☂\u{fe0f}"), name(OsStr::new("☂\u{fe0f}")).as_str(), name(OsStr::new("a\u{fe0f}")).as_str()), (2, "☂\u{fe0f}", "a\\u{fe0f}"));
        let umbrellas = "☂\u{fe0f}".repeat(40) + "-KEEPME";
        assert!((1..90).all(|w| width(&keep_end(&umbrellas, w)) <= w && width(&keep_start(&umbrellas, w)) <= w));
        assert!((1..90).all(|w| wrap(&umbrellas, w).concat() == umbrellas && (w < 2 || wrap(&umbrellas, w).iter().all(|l| width(l) <= w))));
        // A line break, and a name that has the sign for it written out.
        assert_ne!(name(OsStr::new("a\nb")), name(OsStr::new("a\\u{a}b")));
        assert_eq!((keep_end("abcdef", 4), keep_end("abc", 3)), ("…def".into(), "abc".into()));
    }
}
