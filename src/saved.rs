//! Saved scans, in the JSON format of ncdu: each program opens what the other one saved.
//! <https://dev.yorhel.nl/ncdu/jsonfmt>
//!
//! ncdu does not know shared data, so its sizes of folders cannot be trusted where files share
//! some. What trdu found is in a field of its own, `trdu`, which ncdu passes over: for a folder
//! the totals of all that is in it, for a file its flags and what a delete of it gives back.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::look::Sizes;
use crate::tree::{Dir, Entry, Item, Link, NOT_A_DIR, ROOT, Segment, Totals, Tree, flag};

/// What a saved file still says of itself.
const KEPT: u16 = flag::SHARED | flag::AT_MOST | flag::INLINE | flag::UNCHECKED | flag::OPEN;
/// All sizes of a scan together stay below this, so that nothing added from them overflows.
const LARGEST: u64 = i64::MAX as u64;

/// Saves a scan. A file is there whole or not at all, and an old one is kept until then.
/// `-` is the standard output.
pub fn save(tree: &Tree, to: &Path) -> io::Result<()> {
    if to == Path::new("-") {
        return write(tree, io::stdout().lock());
    }
    let old = match std::fs::OpenOptions::new().write(true).open(to) {
        // What may not be written may not be replaced either.
        Ok(old) => Some(old),
        Err(e) if e.kind() == io::ErrorKind::NotFound && std::fs::symlink_metadata(to).is_ok() => return Err(wrong("the link leads nowhere")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let was = old.as_ref().map(|old| old.metadata()).transpose()?;
    if let (Some(old), Some(was)) = (old, &was)
        && !was.is_file()
    {
        // A pipe or a device is written to as it is.
        return write(tree, old);
    }
    // Not the link to it.
    let to = if was.is_some() { std::fs::canonicalize(to)? } else { to.to_owned() };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let part = to.with_file_name(format!(".trdu-{}-{now}.part", std::process::id()));
    let mut new = std::fs::OpenOptions::new();
    if was.is_some() {
        new.mode(0o600);
    }
    let file = new.write(true).create_new(true).open(&part)?;
    let kept = was.map_or(Ok(()), |was| file.set_permissions(was.permissions()));
    let done = kept.and_then(|()| write(tree, &file)).and_then(|()| file.sync_all()).and_then(|()| std::fs::rename(&part, &to));
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

pub fn write(tree: &Tree, to: impl Write) -> io::Result<()> {
    let mut out = io::BufWriter::with_capacity(1 << 20, to);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    write!(out, r#"[1,2,{{"progname":"trdu","progver":"{}","timestamp":{now}}}"#, env!("CARGO_PKG_VERSION"))?;
    let links = tree.links.iter().map(|l| (l.item, (l.dev, l.names))).collect();
    folder(tree, &mut out, ROOT, tree.root.as_os_str().as_bytes(), None)?;
    // Folders whose items are being written, and how far.
    let mut open = vec![(ROOT, tree.children(ROOT))];
    while let Some((dir, items)) = open.last_mut() {
        let dir = *dir;
        match items.next() {
            None => {
                out.write_all(b"]")?;
                open.pop();
            }
            Some((i, e)) if e.is_dir() => {
                folder(tree, &mut out, e.dir, tree.name(i).as_bytes(), Some(e.mtime))?;
                open.push((e.dir, tree.children(e.dir)));
            }
            Some((i, e)) => file(tree, &mut out, &links, (dir, i, e))?,
        }
    }
    out.write_all(b"]\n")?;
    out.flush()
}

fn folder(tree: &Tree, out: &mut impl Write, dir: u32, name: &[u8], mtime: Option<u32>) -> io::Result<()> {
    let d = &tree.dirs[dir as usize];
    out.write_all(b",\n[{\"name\":")?;
    text(out, name)?;
    write!(out, r#","asize":{},"dsize":{}"#, d.itself.1, d.itself.0)?;
    if dir == ROOT || tree.dirs[d.parent as usize].dev != d.dev {
        write!(out, r#","dev":{}"#, d.dev)?;
    }
    if let Some(mtime) = mtime {
        write!(out, r#","mtime":{mtime}"#)?;
    }
    let bad = tree.children(dir).filter(|(_, e)| e.has(flag::UNREADABLE)).count();
    if d.own.errors as usize > bad {
        out.write_all(br#","read_error":true"#)?;
    }
    let t = &d.totals;
    write!(out, r#","trdu":[{},{},{},{},{},{}]}}"#, t.disk, t.apparent, t.frees, t.maybe, t.du, t.at_most)
}

fn file(tree: &Tree, out: &mut impl Write, links: &HashMap<Item, (u64, u32)>, (dir, i, e): (u32, Item, &Entry)) -> io::Result<()> {
    out.write_all(b",\n{\"name\":")?;
    text(out, tree.name(i).as_bytes())?;
    if e.has(flag::SKIPPED) {
        return out.write_all(if e.has(flag::EXCLUDED) { br#","excluded":"pattern"}"# } else { br#","excluded":"otherfs"}"# });
    }
    write!(out, r#","asize":{},"dsize":{}"#, e.apparent, e.disk)?;
    if e.has(flag::HARD_LINK) {
        // A single file can be a mount of its own, so its device is not always that of its folder.
        let (dev, names) = links.get(&i).copied().unwrap_or((tree.dirs[dir as usize].dev, 0));
        if dev != tree.dirs[dir as usize].dev {
            write!(out, r#","dev":{dev}"#)?;
        }
        write!(out, r#","ino":{},"hlnkc":true,"nlink":{names}"#, e.ino)?;
    }
    if e.has(flag::SPECIAL) {
        out.write_all(br#","notreg":true"#)?;
    }
    if e.has(flag::UNREADABLE) {
        out.write_all(br#","read_error":true"#)?;
    }
    write!(out, r#","mtime":{}"#, e.mtime)?;
    if e.flags & KEPT != 0 {
        let (frees, maybe) = tree.frees(i);
        write!(out, r#","trdu":[{},{frees},{maybe},{}]"#, e.flags & KEPT, tree.at_most(i))?;
    }
    out.write_all(b"}")
}

/// A name is any bytes. Those that are no UTF-8 are written as they are, as ncdu does.
fn text(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    out.write_all(b"\"")?;
    let mut from = 0;
    for (at, b) in bytes.iter().enumerate() {
        if matches!(b, b'"' | b'\\' | 0..0x20 | 0x7f) {
            out.write_all(&bytes[from..at])?;
            match b {
                b'"' | b'\\' => out.write_all(&[b'\\', *b])?,
                _ => write!(out, "\\u{b:04x}")?,
            }
            from = at + 1;
        }
    }
    out.write_all(&bytes[from..])?;
    out.write_all(b"\"")
}

/// Reads a saved scan. `-` is the standard input.
pub fn load(from: &Path) -> io::Result<Tree> {
    let mut json = Vec::new();
    if from == Path::new("-") {
        io::stdin().lock().read_to_end(&mut json)?;
    } else {
        std::fs::File::open(from)?.read_to_end(&mut json)?;
    }
    read(&json)
}

/// What is known of a file or a folder, as far as trdu has a use for it.
#[derive(Default)]
struct Fields {
    name: Vec<u8>,
    apparent: u64,
    disk: u64,
    dev: Option<u64>,
    ino: u64,
    links: u32,
    mtime: u32,
    link: bool,
    special: bool,
    bad: bool,
    /// By a pattern, and not because it is another mount.
    pattern: bool,
    left_out: bool,
    trdu: Vec<u64>,
}

/// A folder whose items are being read.
struct Open {
    id: u32,
    dev: u64,
    entries: Vec<Entry>,
    names: Vec<u8>,
}

pub fn read(json: &[u8]) -> io::Result<Tree> {
    if json.starts_with(b"\xbfncduEX1") {
        return Err(wrong("ncdu's binary format, save it with -o"));
    }
    if json.starts_with(b"\x28\xb5\x2f\xfd") {
        return Err(wrong("compressed, unpack it with zstd -d"));
    }
    let mut j = Json { json, at: 0 };
    j.must(b'[')?;
    if j.number()? != 1 {
        return Err(wrong("a newer format than trdu knows"));
    }
    j.must(b',')?;
    j.number()?;
    j.must(b',')?;
    j.skip()?;
    j.must(b',')?;
    j.must(b'[')?;

    let first = j.fields()?;
    // Sparse files can seem larger than any disk. What is on the disk cannot.
    let (mut disk, mut apparent) = (0_u64, 0_u64);
    let mut within = |f: &mut Fields| {
        f.apparent = f.apparent.min(LARGEST - apparent);
        apparent += f.apparent;
        disk = disk.checked_add(f.disk).filter(|sum| *sum <= LARGEST).ok_or_else(|| wrong("sizes that no disk has"))?;
        io::Result::Ok(())
    };
    let mut first = first;
    within(&mut first)?;
    let root = PathBuf::from(OsString::from_vec(first.name.clone()));
    let mut segment = Segment::default();
    let mut dirs = vec![dir_of(&first, 0, 0, 0)];
    let mut known: HashMap<u32, Vec<u64>> = HashMap::from([(ROOT, first.trdu)]);
    let (mut links, mut private, mut solo, mut mixed) = (Vec::new(), HashMap::new(), HashMap::new(), HashMap::new());
    let mut open = vec![Open { id: ROOT, dev: first.dev.unwrap_or(0), entries: Vec::new(), names: Vec::new() }];
    while let Some(here) = open.last_mut() {
        if j.next()? == b']' {
            let d = &mut dirs[here.id as usize];
            (d.first, d.len, d.names_at) = (small(segment.entries.len())?, small(here.entries.len())?, segment.names.len() as u64);
            segment.entries.append(&mut here.entries);
            segment.names.append(&mut here.names);
            open.pop();
            continue;
        }
        j.back();
        j.must(b',')?;
        let mut folder = j.next()? == b'[';
        if !folder {
            j.back();
        }
        let mut f = j.fields()?;
        within(&mut f)?;
        if f.name.is_empty() || f.name.contains(&b'/') || f.name.contains(&0) {
            return Err(wrong("a name that no file can have"));
        }
        let item = Item { dir: here.id, at: small(here.entries.len())? };
        let name_len = u16::try_from(f.name.len()).map_err(|_| wrong("a name that no file can have"))?;
        let mut e = Entry { apparent: f.apparent, disk: f.disk, ino: f.ino, name_at: small(here.names.len())?, dir: NOT_A_DIR, mtime: f.mtime, name_len, flags: 0 };
        here.names.extend_from_slice(&f.name);
        let own = &mut dirs[here.id as usize].own;
        own.items += 1;
        // ncdu lists a mount that it did not enter as an empty folder.
        if folder && f.left_out {
            folder = j.next()? != b']';
            if folder {
                j.back();
            }
        }
        if folder {
            e.dir = small(dirs.len())?;
            let dev = f.dev.unwrap_or(here.dev);
            here.entries.push(e);
            dirs.push(dir_of(&f, dev, item.dir, item.at));
            if !f.trdu.is_empty() {
                known.insert(e.dir, f.trdu);
            }
            open.push(Open { id: e.dir, dev, entries: Vec::new(), names: Vec::new() });
            continue;
        }
        if f.left_out {
            (e.flags, e.disk, e.apparent) = (flag::SKIPPED | if f.pattern { flag::EXCLUDED } else { 0 }, 0, 0);
            here.entries.push(e);
            continue;
        }
        if f.bad {
            e.flags |= flag::UNREADABLE;
            own.errors += 1;
        }
        if f.special {
            e.flags |= flag::SPECIAL;
        }
        let (mut frees, mut maybe, mut at_most) = (e.disk, 0, 0);
        if let [flags, a, b, c] = f.trdu[..] {
            e.flags |= flags as u16 & KEPT;
            frees = a.min(e.disk);
            maybe = b.min(e.disk - frees);
            at_most = c.min(e.disk);
        }
        if e.has(flag::AT_MOST) {
            mixed.insert(item, at_most);
        }
        let mut sizes = Sizes { flags: e.flags, disk: e.disk, own: Totals { disk: e.disk, apparent: e.apparent, du: e.disk, frees, maybe, at_most, ..Totals::default() } };
        if f.link {
            e.flags |= flag::HARD_LINK;
            sizes.flags = e.flags;
            links.push(Link::new((f.dev.unwrap_or(here.dev), f.ino), f.links, item, &sizes));
        } else {
            if e.has(flag::SHARED) {
                // `Tree::frees` puts the two together again.
                private.insert(item, if e.has(flag::UNCHECKED | flag::OPEN) { frees + maybe } else { frees });
                solo.insert(item, if e.has(flag::UNCHECKED | flag::OPEN) { 0 } else { maybe });
                if e.has(flag::AT_MOST) && !e.has(flag::UNCHECKED | flag::OPEN) {
                    private.insert(item, frees + maybe.min(at_most));
                    solo.insert(item, maybe - maybe.min(at_most));
                }
            }
            own.add(&sizes.own);
        }
        here.entries.push(e);
    }
    j.must(b']')?;
    if j.next().is_ok() {
        return Err(j.bad());
    }

    let mut tree = Tree { root, segments: vec![segment], dirs, links, shared: Vec::new(), mixed, private, solo: HashMap::new(), young: HashMap::new(), mounts: Vec::new() };
    // Files of ncdu say nothing of how many names there are.
    let mut names: HashMap<(u64, u64), u32> = HashMap::new();
    tree.links.iter().for_each(|l| *names.entry((l.dev, l.ino)).or_default() += 1);
    tree.links.iter_mut().filter(|l| l.names == 0).for_each(|l| l.names = names[&(l.dev, l.ino)]);
    tree.settle();
    tree.solo = solo;
    for (dir, known) in known {
        if let [disk, _, frees, maybe, du, at_most] = known[..] {
            let t = &mut tree.dirs[dir as usize].totals;
            // Shared data once is never more than each time.
            let (disk, du) = (disk.min(t.disk), du.min(t.du));
            let frees = frees.min(disk);
            *t = Totals { disk, frees, maybe: maybe.min(disk - frees), du, at_most: at_most.min(disk), ..*t };
        }
    }
    Ok(tree)
}

fn dir_of(f: &Fields, dev: u64, parent: u32, at: u32) -> Dir {
    let own = Totals { disk: f.disk, frees: f.disk, du: f.disk, apparent: f.apparent, errors: f.bad as u32, ..Totals::default() };
    Dir { parent, at, dev: f.dev.unwrap_or(dev), ino: f.ino, own, itself: (f.disk, f.apparent), ..Dir::default() }
}

fn small(n: usize) -> io::Result<u32> {
    u32::try_from(n).ok().filter(|n| *n != NOT_A_DIR).ok_or_else(|| wrong("too many items"))
}

fn wrong(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// As much of JSON as the format has. Nothing in it calls itself, so depth costs no stack.
struct Json<'a> {
    json: &'a [u8],
    at: usize,
}

impl Json<'_> {
    fn bad(&self) -> io::Error {
        wrong(&format!("not a saved scan, or damaged at byte {}", self.at))
    }

    /// The next character that is no space.
    fn next(&mut self) -> io::Result<u8> {
        while let Some(b) = self.json.get(self.at) {
            self.at += 1;
            if !b.is_ascii_whitespace() {
                return Ok(*b);
            }
        }
        Err(self.bad())
    }

    fn back(&mut self) {
        self.at -= 1;
    }

    fn must(&mut self, what: u8) -> io::Result<()> {
        if self.next()? == what { Ok(()) } else { Err(self.bad()) }
    }

    fn number(&mut self) -> io::Result<u64> {
        let first = self.next()?;
        if !first.is_ascii_digit() {
            return Err(self.bad());
        }
        let mut n = (first - b'0') as u64;
        while let Some(b) = self.json.get(self.at).filter(|b| b.is_ascii_digit()) {
            n = n.checked_mul(10).and_then(|n| n.checked_add((b - b'0') as u64)).ok_or_else(|| self.bad())?;
            self.at += 1;
        }
        Ok(n)
    }

    fn yes(&mut self) -> io::Result<bool> {
        let from = self.at;
        self.skip()?;
        Ok(self.json[from..self.at].trim_ascii() == b"true")
    }

    fn string(&mut self) -> io::Result<Vec<u8>> {
        self.must(b'"')?;
        let mut out = Vec::new();
        loop {
            let b = *self.json.get(self.at).ok_or_else(|| self.bad())?;
            self.at += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let b = *self.json.get(self.at).ok_or_else(|| self.bad())?;
                    self.at += 1;
                    match b {
                        b'"' | b'\\' | b'/' => out.push(b),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let mut c = self.hex()?;
                            if (0xd800..0xdc00).contains(&c) && self.json[self.at..].starts_with(b"\\u") {
                                self.at += 2;
                                c = 0x10000 + ((c - 0xd800) << 10) + self.hex()?.checked_sub(0xdc00).filter(|low| *low < 0x400).ok_or_else(|| self.bad())?;
                            }
                            let c = char::from_u32(c).ok_or_else(|| self.bad())?;
                            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                        }
                        _ => return Err(self.bad()),
                    }
                }
                b => out.push(b),
            }
        }
    }

    fn hex(&mut self) -> io::Result<u32> {
        let digits = self.json.get(self.at..self.at + 4).filter(|d| d.iter().all(u8::is_ascii_hexdigit)).ok_or_else(|| self.bad())?;
        self.at += 4;
        Ok(digits.iter().fold(0, |n, d| n * 16 + (*d as char).to_digit(16).unwrap_or(0)))
    }

    /// Passes over a value of any kind.
    fn skip(&mut self) -> io::Result<()> {
        let mut deep = 0_u64;
        loop {
            match self.next()? {
                b'"' => {
                    self.back();
                    self.string()?;
                }
                b'[' | b'{' => deep += 1,
                b']' | b'}' => deep = deep.checked_sub(1).ok_or_else(|| self.bad())?,
                b',' | b':' if deep > 0 => continue,
                b if b.is_ascii_alphanumeric() || b == b'-' => {
                    while self.json.get(self.at).is_some_and(|b| b.is_ascii_alphanumeric() || b"+-.".contains(b)) {
                        self.at += 1;
                    }
                }
                _ => return Err(self.bad()),
            }
            if deep == 0 {
                return Ok(());
            }
        }
    }

    fn fields(&mut self) -> io::Result<Fields> {
        let mut f = Fields::default();
        self.must(b'{')?;
        if self.next()? == b'}' {
            return Err(self.bad());
        }
        self.back();
        loop {
            let key = self.string()?;
            self.must(b':')?;
            match &key[..] {
                b"name" => f.name = self.string()?,
                b"asize" => f.apparent = self.number()?,
                b"dsize" => f.disk = self.number()?,
                b"dev" => f.dev = Some(self.number()?),
                b"ino" => f.ino = self.number()?,
                b"nlink" => f.links = self.number()?.min(u32::MAX as u64) as u32,
                // It can have a fraction.
                b"mtime" => {
                    let from = self.at;
                    self.skip()?;
                    let digits = std::str::from_utf8(self.json[from..self.at].trim_ascii()).unwrap_or_default();
                    f.mtime = digits.parse::<f64>().unwrap_or(0.) as u32;
                }
                b"hlnkc" => f.link = self.yes()?,
                b"notreg" => f.special = self.yes()?,
                b"read_error" => f.bad = self.yes()?,
                b"excluded" => {
                    f.pattern = !matches!(&self.string()?[..], b"otherfs" | b"othfs" | b"kernfs");
                    f.left_out = true;
                }
                b"trdu" => {
                    self.must(b'[')?;
                    loop {
                        f.trdu.push(self.number()?);
                        match self.next()? {
                            b',' if f.trdu.len() < 8 => {}
                            b']' => break,
                            _ => return Err(self.bad()),
                        }
                    }
                }
                _ => self.skip()?,
            }
            match self.next()? {
                b',' => {}
                b'}' => return Ok(f),
                _ => return Err(self.bad()),
            }
        }
    }
}

/// An older scan to compare with.
pub struct Since {
    tree: Tree,
    /// The folder scanned now, below the one scanned then.
    below: PathBuf,
}

impl Since {
    /// `root` is what is scanned now. It was scanned then too, or a folder above it was.
    pub fn new(tree: Tree, root: &Path) -> io::Result<Self> {
        match root.strip_prefix(&tree.root).map(Path::to_owned) {
            Ok(below) if below.as_os_str().is_empty() || tree.find(&below).is_some_and(|i| tree.entry(i).is_dir()) => Ok(Self { tree, below }),
            Ok(_) => Err(wrong("this folder was not there")),
            Err(_) => Err(wrong(&format!("it is a scan of {}", crate::text::name(tree.root.as_os_str())))),
        }
    }

    /// How much the items of a folder have grown on disk, and all of it. What is new has grown by its
    /// size. What is gone is only in the sum.
    pub fn grown(&self, now: &Tree, dir: u32) -> (HashMap<Item, i64>, i64) {
        let path = self.below.join(now.dir_path(dir));
        let there = if path.as_os_str().is_empty() { Some(ROOT) } else { self.tree.find(&path).map(|i| self.tree.entry(i).dir).filter(|d| *d != NOT_A_DIR) };
        let sizes: HashMap<_, _> = there.into_iter().flat_map(|d| self.tree.children(d)).map(|(i, e)| (self.tree.name(i), self.tree.disk(e))).collect();
        let grown = |i: Item, e: &Entry| now.disk(e) as i64 - sizes.get(now.name(i)).map_or(0, |then| *then as i64);
        let before = there.map_or(0, |d| self.tree.dirs[d as usize].totals.disk);
        (now.children(dir).map(|(i, e)| (i, grown(i, e))).collect(), now.dirs[dir as usize].totals.disk as i64 - before as i64)
    }
}
