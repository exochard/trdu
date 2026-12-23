//! How sizes, counts, dates and names are written.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use ratatui::buffer::CellWidth;
use unicode_segmentation::UnicodeSegmentation;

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
    (high - low) as f64 > high as f64 / 100.0 && size(low) != size(high)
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

/// How much something has grown: `+1.2 GiB`, `-300.0 MiB`, or nothing.
pub fn grown(by: i64) -> String {
    match by {
        0 => String::new(),
        _ => format!("{}{}", if by > 0 { '+' } else { '-' }, size(by.unsigned_abs())),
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
    let (mut out, bytes, mut at) = (String::with_capacity(n.len()), n.as_bytes(), 0);
    for part in bytes.utf8_chunks() {
        let mut before = ' ';
        for c in part.valid().chars() {
            let (first, next) = (at == 0 || bytes[at - 1] == b'/', at + c.len_utf8());
            let last = next == bytes.len() || bytes[next] == b'/';
            at = next;
            // Two characters that Persian and Indic words and joined emoji are written with.
            let joins = matches!(c, '\u{200c}' | '\u{200d}') && !before.is_ascii() || c == '\u{fe0f}' && pictures(before);
            // At an end nobody sees a space.
            let space = c.is_whitespace() && (first || last || !matches!(c, ' ' | '\u{3000}'));
            // An accent with no letter to be on.
            let bare = matches!(before, ' ' | '/') && !c.is_control() && c.encode_utf8(&mut [0; 4]).cell_width() == 0;
            if c.is_control() || space || (unseen(c) && !joins) || bare {
                out.extend(c.escape_unicode());
                before = ' ';
                continue;
            }
            if c == '\\' {
                // Or a name that has `\u{a}` written in it would look like one with a line break.
                out.push_str("\\\\");
            } else {
                out.push(c);
            }
            before = c;
        }
        part.invalid().iter().for_each(|b| out.push_str(&format!("\\x{b:02x}")));
        at += part.invalid().len();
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

/// Columns a text takes on the screen. It is drawn one character after the other, so letters that
/// are narrower together count one by one.
pub fn width(s: &str) -> usize {
    s.graphemes(true).map(|part| part.cell_width() as usize).sum()
}

/// The end of a long path matters more than its start.
pub fn keep_end(s: &str, columns: usize) -> String {
    if width(s) <= columns {
        return s.to_owned();
    }
    let mut left = columns.saturating_sub(1);
    let fits = |part: &(usize, &str)| left.checked_sub(width(part.1)).map(|l| left = l).is_some();
    let from = s.grapheme_indices(true).rev().take_while(fits).last().map_or(s.len(), |(at, _)| at);
    format!("…{}", &s[from..])
}

/// The start of a text, `…` included.
pub fn keep_start(s: &str, columns: usize) -> String {
    format!("{}…", &s[..fitting(s, columns.saturating_sub(1))])
}

/// Shortens a name in the middle, because files next to each other often start or end the same.
pub fn keep_both(s: &str, columns: usize) -> String {
    if width(s) <= columns {
        return s.to_owned();
    }
    let end = keep_end(s, columns / 3);
    format!("{}{end}", &s[..fitting(s, columns.saturating_sub(width(&end)))])
}

/// How many bytes from the start fit in this many columns.
fn fitting(s: &str, mut columns: usize) -> usize {
    let fits = |part: &(usize, &str)| columns.checked_sub(width(part.1)).map(|left| columns = left).is_some();
    s.grapheme_indices(true).take_while(fits).last().map_or(0, |(at, part)| at + part.len())
}

/// All of a text, on as many lines as it takes.
pub fn wrap(s: &str, columns: usize) -> Vec<String> {
    wrap_after(s, columns, columns)
}

/// As `wrap`, with another width for the first line.
fn wrap_after(mut s: &str, first: usize, columns: usize) -> Vec<String> {
    let mut lines = Vec::new();
    if width(s) <= first {
        return vec![s.to_owned()];
    }
    let end = fitting(s, first).max(s.graphemes(true).next().map_or(0, str::len));
    lines.push(s[..end].to_owned());
    s = &s[end..];
    while width(s) > columns {
        // At least one character, however narrow the window is.
        let end = fitting(s, columns).max(s.graphemes(true).next().map_or(0, str::len));
        lines.push(s[..end].to_owned());
        s = &s[end..];
    }
    lines.push(s.to_owned());
    lines
}

/// Names of what is asked about: all in full if there are `room` lines for that, or each on one
/// line. The only one is always there in full, on as many lines as that takes, and so are those
/// that would look the same. With each name comes what tells it from another one at the same place.
/// The first line of a name has so many `columns`, those `below` it have others.
pub fn in_full(names: &[(String, String)], (columns, below): (usize, usize), room: usize, shorten: impl Fn(&str, usize) -> String) -> Vec<Vec<String>> {
    // The name is not shortened for the sake of the other, which gets a line of its own instead.
    let with = |mut lines: Vec<String>, end: &str| {
        let columns = if lines.len() > 1 { below } else { columns };
        match lines.last_mut() {
            Some(last) if end.is_empty() || width(last) + width(end) <= columns => last.push_str(end),
            _ => lines.push(end.to_owned()),
        }
        lines
    };
    let whole: Vec<Vec<String>> = names.iter().take(room + 1).map(|(name, end)| with(wrap_after(name, columns, below), end)).collect();
    if whole.len() == names.len() && whole.iter().map(Vec::len).sum::<usize>() <= room {
        return whole;
    }
    let short: Vec<String> = names.iter().map(|(name, _)| shorten(name, columns)).collect();
    let mut alike: HashMap<&String, HashSet<&String>> = HashMap::new();
    for (short, (name, _)) in short.iter().zip(names) {
        alike.entry(short).or_default().insert(name);
    }
    let lines = |((name, end), short): (&(String, String), &String)| with(if names.len() == 1 || alike[short].len() > 1 { wrap_after(name, columns, below) } else { vec![short.clone()] }, end);
    names.iter().zip(&short).map(lines).collect()
}

/// How many of these names have all their lines among the first ones.
pub fn fitting_in(names: &[Vec<String>], mut lines: usize) -> usize {
    names.iter().take_while(|name| lines.checked_sub(name.len()).map(|left| lines = left).is_some()).count()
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
    if let Some(folder) = path.strip_suffix('/').filter(|f| !f.is_empty()) {
        return keep_ends(folder, columns.saturating_sub(1)) + "/";
    }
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
        // Spaces at an end, and accents with no letter below them.
        assert_eq!(["backup ", " a  b", "x /y", "\u{301}report", "a/\u{301}\u{302}", "é"].map(|n| name(OsStr::new(n))), ["backup\\u{20}", "\\u{20}a  b", "x\\u{20}/y", "\\u{301}report", "a/\\u{301}\\u{302}", "é"]);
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
        assert_eq!((keep_both("page-0451.tif", 12), keep_both("abc", 3)), ("page-045…tif".into(), "abc".into()));
        assert!((1..90).all(|w| width(&keep_both(&umbrellas, w)) <= w));
        // Two letters that are one column together are drawn on two.
        assert_eq!((width("لا"), wrap("لالا.mov", 4)), (2, vec!["لالا".to_owned(), ".mov".to_owned()]));
        // A folder keeps its name too.
        assert_eq!(keep_ends("projects-from-the-old-laptop/photos-original/", 24), "…laptop/photos-original/");
        let alone = |names: &[String]| names.iter().map(|n| (n.clone(), String::new())).collect::<Vec<_>>();
        let alike = ["backup-of-database-2024-01-15.tar.gz", "backup-of-database-2024-02-15.tar.gz", "other"].map(String::from);
        let shown = in_full(&alone(&alike), (23, 23), 0, keep_both);
        assert_eq!(shown[2], ["other"]);
        assert_eq!((shown[0].concat(), shown[1].concat()), (alike[0].clone(), alike[1].clone()));
        let long = ["the-first-of-two-long-names.txt", "another-long-name-here.txt"].map(String::from);
        assert_eq!(in_full(&alone(&long), (20, 20), 4, keep_both).iter().map(|n| n.concat()).collect::<Vec<_>>(), long);
        assert_eq!(in_full(&alone(&long), (20, 20), 3, keep_both), long.each_ref().map(|n| vec![keep_both(n, 20)]));
        // A date takes nothing away from the name.
        let twins = ["  12-20 09:14", "  12-21 10:20"].map(|date| ("one/two/three/final-cut/".to_owned(), date.to_owned()));
        assert_eq!(in_full(&alone(&long), (5, 60), 9, keep_both)[0].iter().map(|l| width(l)).collect::<Vec<_>>(), [5, width(&long[0]) - 5]);
        assert_eq!(in_full(&twins, (24, 24), 0, keep_ends)[0], ["one/two/three/final-cut/", "  12-20 09:14"]);
        assert_eq!(in_full(&twins, (20, 20), 0, keep_ends)[1], ["one/two/…/final-cut/", "  12-21 10:20"]);
        assert_eq!(in_full(&twins, (40, 40), 0, keep_ends)[1], ["one/two/three/final-cut/  12-21 10:20"]);
    }
}
