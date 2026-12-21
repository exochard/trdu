//! The filter line: words that all have to match.
//!
//! `cache` finds the text in a name, `*.iso` matches the whole name, `>100M` and `<1G`
//! compare sizes, `>30d` and `<2w` compare age, and a leading `!` reverses a word.

#[derive(Clone, Debug, Default)]
pub struct Filter {
    words: Vec<Word>,
}

#[derive(Clone, Debug)]
struct Word {
    not: bool,
    test: Test,
}

#[derive(Clone, Debug, PartialEq)]
enum Test {
    Text(String),
    Glob(String),
    Larger(u64),
    Smaller(u64),
    Older(u64),
    Newer(u64),
}

impl Filter {
    pub fn parse(line: &str) -> Self {
        let word = |w: &str| {
            let (not, w) = match w.strip_prefix('!') {
                Some(rest) if !rest.is_empty() => (true, rest),
                _ => (false, w),
            };
            Word { not, test: Test::parse(w) }
        };
        Self { words: line.split_whitespace().map(word).collect() }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Looks for names, so a matching folder is a result of its own.
    pub fn names_something(&self) -> bool {
        self.words.iter().any(|w| !w.not && matches!(w.test, Test::Text(_) | Test::Glob(_)))
    }

    /// `age` in seconds since the last change.
    pub fn matches(&self, name: &[u8], size: u64, age: u64) -> bool {
        self.words.iter().all(|w| w.test.matches(name, size, age) != w.not)
    }
}

impl Test {
    fn parse(w: &str) -> Self {
        let bound = w.strip_prefix('>').map(|v| (true, v)).or_else(|| w.strip_prefix('<').map(|v| (false, v)));
        if let Some((more, value)) = bound {
            if let Some(age) = age(value) {
                return if more { Self::Older(age) } else { Self::Newer(age) };
            }
            if let Some(size) = size(value) {
                return if more { Self::Larger(size) } else { Self::Smaller(size) };
            }
        }
        let lower = w.to_lowercase();
        if w.contains(['*', '?']) { Self::Glob(lower) } else { Self::Text(lower) }
    }

    fn matches(&self, name: &[u8], size: u64, age: u64) -> bool {
        match self {
            Self::Text(t) if t.is_ascii() => contains(name, t.as_bytes()),
            Self::Text(t) => String::from_utf8_lossy(name).to_lowercase().contains(t),
            Self::Glob(g) => glob(g, &String::from_utf8_lossy(name).to_lowercase()),
            Self::Larger(n) => size >= *n,
            Self::Smaller(n) => size < *n,
            Self::Older(n) => age >= *n,
            Self::Newer(n) => age < *n,
        }
    }
}

/// `needle` is lower case ASCII.
fn contains(name: &[u8], needle: &[u8]) -> bool {
    name.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle))
}

fn split_unit(v: &str) -> Option<(f64, &str)> {
    let at = v.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(v.len());
    Some((v[..at].parse().ok()?, &v[at..]))
}

fn size(v: &str) -> Option<u64> {
    let (n, unit) = split_unit(v)?;
    let unit = unit.to_ascii_lowercase();
    let power = match unit.trim_end_matches("ib").trim_end_matches('b') {
        "" => 0,
        "k" => 1,
        "m" => 2,
        "g" => 3,
        "t" => 4,
        _ => return None,
    };
    Some((n * 1024f64.powi(power)) as u64)
}

fn age(v: &str) -> Option<u64> {
    let (n, unit) = split_unit(v)?;
    let days = match unit {
        "h" => 1.0 / 24.0,
        "d" => 1.0,
        "w" => 7.0,
        "y" => 365.0,
        _ => return None,
    };
    Some((n * days * 86400.0) as u64)
}

/// `*` stands for any text and `?` for one character.
fn glob(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut i, mut j, mut star) = (0, 0, None);
    while j < n.len() {
        if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if i < p.len() && (p[i] == '?' || p[i] == n[j]) {
            (i, j) = (i + 1, j + 1);
        } else if let Some((si, sj)) = star {
            star = Some((si, sj + 1));
            (i, j) = (si + 1, sj + 1);
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const DAY: u64 = 86400;

    fn hit(line: &str, name: &str, size: u64, age: u64) -> bool {
        Filter::parse(line).matches(name.as_bytes(), size, age)
    }

    #[test]
    fn names() {
        assert!(hit("cache", "MyCache", 0, 0) && !hit("cache", "cash", 0, 0));
        assert!(hit("*.iso", "Arch.ISO", 0, 0) && !hit("*.iso", "arch.iso.sig", 0, 0));
        assert!(hit("img?.*g", "img1.jpeg", 0, 0) && hit("*", "", 0, 0) && hit("a*b*c", "a--b-bc", 0, 0));
        assert!(hit("ÉTÉ", "été 2024", 0, 0));
        assert!(!hit("abc", "ab", 0, 0));
    }

    #[test]
    fn sizes_and_ages_combine() {
        assert!(hit(">100M *.log", "a.log", 100 * MIB, 0) && !hit(">100M *.log", "a.txt", 100 * MIB, 0));
        assert!(hit("<1.5K", "x", 1535, 0) && !hit("<1.5K", "x", 1536, 0));
        assert!(hit(">2w <1GiB", "x", 5, 14 * DAY) && !hit(">2w", "x", 5, 13 * DAY));
    }

    #[test]
    fn reversed_and_odd_words() {
        assert!(hit("!node", "src", 0, 0) && !hit("!node", "node_modules", 0, 0));
        assert!(hit("!", "wow!", 0, 0), "a lone mark is text");
        assert!(hit(">", "a>b", 0, 0) && hit(">12q", "x>12q", 0, 0), "not a size or an age: text");
        assert!(Filter::parse("  ").is_empty() && hit("", "anything", 0, 0));
        assert!(!Filter::parse(">1G !tmp").names_something() && Filter::parse(">1G tmp").names_something());
    }
}
