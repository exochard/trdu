//! The scanned tree and the accounting that counts shared data once.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use crate::mounts::Mount;

pub const ROOT: u32 = 0;
pub const NOT_A_DIR: u32 = u32::MAX;

pub mod flag {
    /// More than one name points at this file.
    pub const HARD_LINK: u16 = 1;
    /// Some of its data is also used by another file or a snapshot.
    pub const SHARED: u16 = 2;
    /// Counted at full size: compressed, or not readable enough to know better.
    pub const AT_MOST: u16 = 4;
    /// Could not be read, so its size may be too small.
    pub const UNREADABLE: u16 = 8;
    /// Another mount that the scan did not enter.
    pub const SKIPPED: u16 = 16;
    /// Not a regular file or directory.
    pub const SPECIAL: u16 = 32;
    /// Stored inside the filesystem's tables, where `du` still counts a block.
    pub const INLINE: u16 = 64;
    /// Deleted since the scan.
    pub const GONE: u16 = 128;
    /// Nothing says whether something else uses its data, so a delete may free nothing.
    pub const UNCHECKED: u16 = 256;
    /// Its birth time was in the future already when it was scanned.
    pub const AHEAD: u16 = 512;
}

/// What `du` counts for a file stored inside btrfs's tables.
pub(crate) const INLINE_BLOCK: u64 = 4096;

/// One name in a directory.
#[derive(Clone, Copy)]
pub struct Entry {
    pub apparent: u64,
    /// What this file occupies by itself, shared data included.
    pub disk: u64,
    pub(crate) ino: u64,
    /// Counted from the first name of its directory.
    pub(crate) name_at: u32,
    /// Index into the directories, or `NOT_A_DIR`.
    pub dir: u32,
    pub mtime: u32,
    pub(crate) name_len: u16,
    pub flags: u16,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.dir != NOT_A_DIR
    }
    pub fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }
}

/// An entry's place: its directory and its position there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Item {
    pub dir: u32,
    pub at: u32,
}

/// Entries read by one scanner thread. The entries of a directory are contiguous.
#[derive(Default)]
pub(crate) struct Segment {
    pub entries: Vec<Entry>,
    pub names: Vec<u8>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Totals {
    /// Distinct data below this directory: each piece once.
    pub disk: u64,
    pub apparent: u64,
    /// Data that deleting this directory is certain to give back.
    pub frees: u64,
    /// Data that comes back too, unless something the scan did not see uses it.
    pub maybe: u64,
    /// What `du` reports: hard links once, other shared data every time.
    pub du: u64,
    /// Part of `disk` that may be smaller in truth.
    pub at_most: u64,
    pub items: u32,
    pub errors: u32,
}

impl Totals {
    fn add(&mut self, t: &Totals) {
        // Shared data is taken off again where paths meet, so parts may be negative.
        self.disk = self.disk.wrapping_add(t.disk);
        self.apparent = self.apparent.wrapping_add(t.apparent);
        self.frees = self.frees.wrapping_add(t.frees);
        self.maybe = self.maybe.wrapping_add(t.maybe);
        self.du = self.du.wrapping_add(t.du);
        self.at_most = self.at_most.wrapping_add(t.at_most);
        self.items = self.items.wrapping_add(t.items);
        self.errors = self.errors.wrapping_add(t.errors);
    }
    fn take(&mut self, t: &Totals) {
        self.disk = self.disk.wrapping_sub(t.disk);
        self.apparent = self.apparent.wrapping_sub(t.apparent);
        self.du = self.du.wrapping_sub(t.du);
        self.at_most = self.at_most.wrapping_sub(t.at_most);
    }
}

/// A directory's parent always has a smaller index than the directory itself.
#[derive(Clone, Copy, Default)]
pub struct Dir {
    pub parent: u32,
    pub(crate) segment: u32,
    pub(crate) first: u32,
    pub(crate) len: u32,
    pub(crate) names_at: u64,
    /// See `Mounts::filesystem`.
    pub filesystem: u32,
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    /// When its listing began, in nanoseconds since 1970.
    pub(crate) since: i128,
    /// Start of a mount or of a btrfs subvolume inside the scan.
    pub(crate) border: bool,
    /// A border, or a folder that is also mounted elsewhere. Deleting a folder above it
    /// leaves it where it is.
    pub(crate) apart: bool,
    /// The directory itself and the files in it that share nothing.
    pub(crate) own: Totals,
    /// Everything below.
    pub totals: Totals,
    pub(crate) gone: bool,
}

/// One name of a file that has several.
#[derive(Clone, Copy)]
pub(crate) struct Link {
    pub dev: u64,
    pub ino: u64,
    pub names: u32,
    pub item: Item,
    pub disk: u64,
    pub apparent: u64,
    pub du: u64,
    pub at_most: u64,
    pub unchecked: bool,
}

/// A range of disk blocks that the filesystem says is used more than once. The order of
/// the fields is the order they are sorted in.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SharedRange {
    pub fs: u32,
    /// The start is real and the length is the one before compression, so this range may
    /// seem to reach into its neighbours. Equal starts are the same data.
    pub compressed: bool,
    pub start: u64,
    pub end: u64,
    pub item: Item,
}

impl SharedRange {
    /// Follows ranges in sorted order: how much of this one the earlier ones left out.
    fn beyond(&self, seen: &mut Option<SharedRange>) -> u64 {
        let new = match *seen {
            Some(s) if (s.fs, s.compressed) == (self.fs, self.compressed) && (!self.compressed || s.start == self.start) => {
                let new = self.end.saturating_sub(s.end.max(self.start));
                *seen = Some(SharedRange { end: s.end.max(self.end), ..s });
                return new;
            }
            _ => self.end - self.start,
        };
        *seen = Some(*self);
        new
    }
}

/// Distinct data in ranges of one file.
pub(crate) fn distinct(ranges: &mut [SharedRange]) -> u64 {
    ranges.sort_unstable();
    let mut seen = None;
    ranges.iter().map(|r| r.beyond(&mut seen)).sum()
}

pub struct Tree {
    pub root: PathBuf,
    pub(crate) segments: Vec<Segment>,
    pub dirs: Vec<Dir>,
    /// Sorted by file.
    pub(crate) links: Vec<Link>,
    /// Sorted by position on disk.
    pub(crate) shared: Vec<SharedRange>,
    /// Compressed bytes of files that are only partly compressed.
    pub(crate) mixed: HashMap<Item, u64>,
    /// Bytes of a file nobody shares, for files that share others.
    pub(crate) private: HashMap<Item, u64>,
    /// Bytes marked as shared for which the scan saw no user but this file.
    pub(crate) solo: HashMap<Item, u64>,
    /// Mounts that were read, in the order of the mount table.
    pub mounts: Vec<Mount>,
}

/// Several items taken as one.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Together {
    pub disk: u64,
    pub frees: u64,
    /// See `Totals::maybe`.
    pub maybe: u64,
}

impl Tree {
    /// Some data here is used by more than one file.
    pub fn shares_data(&self) -> bool {
        !self.shared.is_empty()
    }

    /// The entry of `dir` at `next` or after it that is still there. Moves `next` past it.
    pub(crate) fn next_entry(&self, dir: u32, next: &mut u32) -> Option<(Item, Entry)> {
        let entries = self.entries(dir);
        while let Some(e) = entries.get(*next as usize) {
            *next += 1;
            if !e.has(flag::GONE) {
                return Some((Item { dir, at: *next - 1 }, *e));
            }
        }
        None
    }

    /// Device and inode number of an item when it was scanned, and whether it was a folder.
    pub fn identity(&self, i: Item) -> (u64, u64, bool) {
        let e = self.entry(i);
        match e.is_dir() {
            true => (self.dirs[e.dir as usize].dev, self.dirs[e.dir as usize].ino, true),
            false => (self.dirs[i.dir as usize].dev, e.ino, false),
        }
    }

    pub fn identity_of_root(&self) -> (u64, u64) {
        (self.dirs[ROOT as usize].dev, self.dirs[ROOT as usize].ino)
    }

    /// When this item was known to be what it is, unless it came from the future.
    pub(crate) fn listed(&self, i: Item) -> Option<i128> {
        let e = self.entry(i);
        let dir = if e.is_dir() { e.dir } else { i.dir };
        (!e.has(flag::AHEAD)).then(|| self.dirs[dir as usize].since)
    }

    #[cfg(test)]
    pub(crate) fn flag(&mut self, i: Item, flag: u16) {
        let d = self.dirs[i.dir as usize];
        self.segments[d.segment as usize].entries[(d.first + i.at) as usize].flags |= flag;
    }

    /// Names each hard-linked file had, by each of its names.
    pub(crate) fn link_counts(&self) -> HashMap<Item, u32> {
        self.links.iter().map(|l| (l.item, l.names)).collect()
    }

    /// Notes the folders that stay when a folder above them is deleted. True if that is
    /// not as it was before.
    pub fn set_apart(&mut self, mounted: &HashMap<(u64, u64), PathBuf>) -> bool {
        let mut changed = false;
        for d in &mut self.dirs[1..] {
            let apart = d.border || mounted.contains_key(&(d.dev, d.ino));
            changed |= apart != d.apart;
            d.apart = apart;
        }
        if changed {
            self.settle();
        }
        changed
    }

    /// Files that are one of these, by device and inode number.
    pub(crate) fn files_among<'a>(&'a self, wanted: &'a HashSet<(u64, u64)>) -> impl Iterator<Item = Item> + 'a {
        let dirs = (0..self.dirs.len() as u32).filter(|d| !wanted.is_empty() && !self.dirs[*d as usize].gone);
        dirs.flat_map(move |d| {
            let dev = self.dirs[d as usize].dev;
            self.children(d).filter(move |(_, e)| !e.is_dir() && wanted.contains(&(dev, e.ino))).map(|(i, _)| i)
        })
    }

    /// Would a delete of folder `dir` reach this item?
    pub(crate) fn reached_from(&self, dir: u32, i: Item) -> bool {
        let mut at = i.dir;
        while at != dir {
            if at == ROOT || self.dirs[at as usize].apart {
                return false;
            }
            at = self.dirs[at as usize].parent;
        }
        true
    }

    /// The folder itself, or the nearest one above it that was not deleted.
    pub fn nearest(&self, mut dir: u32) -> u32 {
        while self.dirs[dir as usize].gone {
            dir = self.dirs[dir as usize].parent;
        }
        dir
    }

    /// The mount a folder is on, or another one of the same filesystem.
    pub fn mount(&self, dir: u32) -> Option<&Mount> {
        self.mounts.iter().find(|m| m.filesystem() == self.dirs[dir as usize].filesystem)
    }

    /// Distinct data on one filesystem, and the part of it that may be smaller in truth.
    pub fn on_filesystem(&self, filesystem: u32) -> (u64, u64) {
        let here = |d: &Dir| !d.gone && d.filesystem == filesystem;
        let mut sum = Totals::default();
        self.dirs.iter().filter(|d| here(d)).for_each(|d| sum.add(&d.own));
        for same in self.links.chunk_by(|a, b| (a.dev, a.ino) == (b.dev, b.ino)) {
            if here(&self.dirs[same[0].item.dir as usize]) {
                sum.disk += same[0].disk;
                sum.at_most += same[0].at_most;
            }
        }
        let from = self.shared.partition_point(|r| r.fs < filesystem);
        let to = self.shared.partition_point(|r| r.fs <= filesystem);
        pieces(&self.shared[from..to], |size, compressed, _| {
            sum.disk += size;
            sum.at_most += if compressed { size } else { 0 };
        });
        (sum.disk, sum.at_most)
    }

    pub fn total(&self) -> &Totals {
        &self.dirs[ROOT as usize].totals
    }

    /// Every entry ever read in this directory. Check for `flag::GONE`.
    fn entries(&self, dir: u32) -> &[Entry] {
        let d = &self.dirs[dir as usize];
        &self.segments[d.segment as usize].entries[d.first as usize..][..d.len as usize]
    }

    pub fn children(&self, dir: u32) -> impl Iterator<Item = (Item, &Entry)> {
        let numbered = self.entries(dir).iter().zip(0..);
        numbered.filter(|(e, _)| !e.has(flag::GONE)).map(move |(e, at)| (Item { dir, at }, e))
    }

    pub fn entry(&self, i: Item) -> &Entry {
        &self.entries(i.dir)[i.at as usize]
    }

    pub fn name(&self, i: Item) -> &OsStr {
        let e = self.entry(i);
        let d = &self.dirs[i.dir as usize];
        let names = &self.segments[d.segment as usize].names;
        OsStr::from_bytes(&names[d.names_at as usize + e.name_at as usize..][..e.name_len as usize])
    }

    /// Where a directory is listed; `None` for the root.
    pub fn item_of(&self, dir: u32) -> Option<Item> {
        if dir == ROOT {
            return None;
        }
        let parent = self.dirs[dir as usize].parent;
        self.children(parent).find(|(_, e)| e.dir == dir).map(|(i, _)| i)
    }

    /// Path below the scanned folder.
    pub fn dir_path(&self, dir: u32) -> PathBuf {
        let mut names = Vec::new();
        let mut at = dir;
        while let Some(i) = self.item_of(at) {
            names.push(self.name(i));
            at = i.dir;
        }
        names.iter().rev().collect()
    }

    pub fn path(&self, i: Item) -> PathBuf {
        self.dir_path(i.dir).join(self.name(i))
    }

    pub fn disk(&self, e: &Entry) -> u64 {
        if e.is_dir() { self.dirs[e.dir as usize].totals.disk } else { e.disk }
    }

    pub fn apparent(&self, e: &Entry) -> u64 {
        if e.is_dir() { self.dirs[e.dir as usize].totals.apparent } else { e.apparent }
    }

    /// What a delete gives back for certain, and what may come on top (`Totals::maybe`).
    pub fn frees(&self, i: Item) -> (u64, u64) {
        let e = self.entry(i);
        if e.is_dir() {
            let t = &self.dirs[e.dir as usize].totals;
            return (t.frees, t.maybe);
        }
        if e.has(flag::HARD_LINK) {
            return (0, 0);
        }
        let known = |of: &HashMap<Item, u64>| of.get(&i).copied().unwrap_or(0);
        let (certain, doubt) = self.split(i, if e.has(flag::SHARED) { known(&self.private) } else { e.disk });
        (certain, doubt + known(&self.solo))
    }

    /// Path of a directory, scanned folder included.
    pub fn full_path(&self, dir: u32) -> PathBuf {
        if dir == ROOT { self.root.clone() } else { self.root.join(self.dir_path(dir)) }
    }

    /// Part of the size on disk that may be smaller in truth.
    pub fn at_most(&self, i: Item) -> u64 {
        let e = self.entry(i);
        match e.is_dir() {
            true => self.dirs[e.dir as usize].totals.at_most,
            false if e.has(flag::AT_MOST) => self.mixed.get(&i).copied().unwrap_or(e.disk),
            false => 0,
        }
    }

    /// Certain and possible return of the part of a file that nobody shares.
    fn split(&self, i: Item, private: u64) -> (u64, u64) {
        let e = self.entry(i);
        let doubt = if e.has(flag::UNCHECKED) { private } else { self.at_most(i).min(private) };
        (private - doubt, doubt)
    }

    /// Who else uses the data of these items: for each piece of it used outside, its size goes
    /// to what `name` makes of every other user. The second number has no user in the scan.
    pub fn holders(&self, items: &[Item], name: impl Fn(Item) -> Item) -> (Vec<(Item, u64)>, u64) {
        let folders: HashSet<u32> = items.iter().map(|i| self.entry(*i).dir).filter(|d| *d != NOT_A_DIR).collect();
        let files: HashSet<Item> = items.iter().copied().collect();
        let inside = self.below(|d| folders.contains(&d));
        let has = |i: &Item| files.contains(i) || inside[i.dir as usize];
        let mut sums: HashMap<Item, u64> = HashMap::new();
        let mut unseen = 0;
        let mut others = Vec::new();
        let mut piece = |size: u64, users: &mut dyn Iterator<Item = Item>, all: bool| {
            let mut any = false;
            others.clear();
            for u in users {
                if has(&u) { any = true } else { others.push(name(u)) }
            }
            if !any {
                return;
            }
            others.sort_unstable();
            others.dedup();
            unseen += if others.is_empty() && !all { size } else { 0 };
            for o in &others {
                *sums.entry(*o).or_default() += size;
            }
        };
        for same in self.links.chunk_by(|a, b| (a.dev, a.ino) == (b.dev, b.ino)) {
            piece(same[0].disk, &mut same.iter().map(|l| l.item), same.len() >= same[0].names as usize);
        }
        // Two uses inside the item explain why the data is marked as shared.
        pieces(&self.shared, |size, _, users| piece(size, &mut users.iter().copied(), users.len() > 1));
        let mut sums: Vec<_> = sums.into_iter().collect();
        sums.sort_unstable_by_key(|(i, size)| (std::cmp::Reverse(*size), *i));
        (sums, unseen)
    }

    /// The entry of `dir` that holds `i`, or `i` itself when it is not below `dir`.
    pub fn child_holding(&self, dir: u32, i: Item) -> Item {
        let mut at = i.dir;
        while at != dir {
            if at < dir || at == ROOT {
                return i;
            }
            let parent = self.dirs[at as usize].parent;
            if parent == dir {
                return self.item_of(at).unwrap_or(i);
            }
            at = parent;
        }
        i
    }

    /// Follows names down from the scan root.
    pub fn find(&self, path: impl AsRef<OsStr>) -> Option<Item> {
        let mut dir = ROOT;
        let mut found = None;
        for part in path.as_ref().as_bytes().split(|b| *b == b'/').filter(|p| !p.is_empty()) {
            let (i, e) = self.children(dir).find(|(i, _)| self.name(*i).as_bytes() == part)?;
            dir = e.dir;
            found = Some(i);
            if !e.is_dir() {
                break;
            }
        }
        found
    }

    /// Marks each directory below the ones chosen. Parents come first in the index.
    fn below(&self, chosen: impl Fn(u32) -> bool) -> Vec<bool> {
        let mut inside = vec![false; self.dirs.len()];
        for (i, d) in self.dirs.iter().enumerate() {
            inside[i] = chosen(i as u32) || (i > 0 && inside[d.parent as usize]);
        }
        inside
    }

    /// The directories that go when these items are deleted.
    fn going(&self, chosen: &HashSet<u32>) -> Vec<bool> {
        let mut goes = vec![false; self.dirs.len()];
        for (i, d) in self.dirs.iter().enumerate() {
            goes[i] = chosen.contains(&(i as u32)) || (i > 0 && goes[d.parent as usize] && !d.apart);
        }
        goes
    }

    /// Leaves out what goes with another one of these items.
    pub fn outermost(&self, items: &[Item]) -> Vec<Item> {
        let folder = |i: &Item| Some(self.entry(*i).dir).filter(|d| *d != NOT_A_DIR);
        let goes = self.going(&items.iter().filter_map(folder).collect());
        let stays = |i: &Item| folder(i).is_some_and(|d| self.dirs[d as usize].apart);
        items.iter().copied().filter(|i| !goes[i.dir as usize] || stays(i)).collect()
    }

    /// Space used by, and freed by deleting, all these items at once. Names of one file
    /// spread over several items count as freed when together they are all of its names.
    pub fn together(&self, items: &[Item]) -> Together {
        let chosen: HashSet<u32> = items.iter().map(|i| self.entry(*i).dir).filter(|d| *d != NOT_A_DIR).collect();
        let inside = self.below(|d| chosen.contains(&d));
        let going = self.going(&chosen);
        let files: HashSet<Item> = items.iter().copied().filter(|i| !self.entry(*i).is_dir() && !going[i.dir as usize]).collect();
        let has = |i: &Item| inside[i.dir as usize] || files.contains(i);
        let goes = |i: &Item| going[i.dir as usize] || files.contains(i);

        let mut t = Together::default();
        for (n, d) in self.dirs.iter().enumerate().filter(|(n, _)| inside[*n]) {
            t.disk += d.own.disk;
            if going[n] {
                (t.frees, t.maybe) = (t.frees + d.own.frees, t.maybe + d.own.maybe);
            }
        }
        let shared = self.shared_in(&files);
        for i in files.iter().filter(|i| !self.entry(**i).has(flag::HARD_LINK)) {
            let e = self.entry(*i);
            let private = e.disk - shared.get(i).copied().unwrap_or(0);
            t.disk += if inside[i.dir as usize] { 0 } else { private };
            let (certain, doubt) = self.split(*i, private);
            (t.frees, t.maybe) = (t.frees + certain, t.maybe + doubt);
        }
        for same in self.links.chunk_by(|a, b| (a.dev, a.ino) == (b.dev, b.ino)) {
            if same.iter().any(|l| has(&l.item)) {
                t.disk += same[0].disk;
                // A name added while the scan ran is in the later counts only.
                let names = same.iter().map(|l| l.names).max().unwrap_or(0);
                if same.iter().filter(|l| goes(&l.item)).count() >= names as usize {
                    let doubt = if same[0].unchecked { same[0].disk } else { same[0].at_most };
                    (t.frees, t.maybe) = (t.frees + same[0].disk - doubt, t.maybe + doubt);
                }
            }
        }
        pieces(&self.shared, |size, _, users| {
            if users.iter().any(&has) {
                t.disk += size;
                t.maybe += if users.iter().all(&goes) { size } else { 0 };
            }
        });
        t
    }

    /// Distinct shared data of each of these files.
    fn shared_in(&self, files: &HashSet<Item>) -> HashMap<Item, u64> {
        let mut sums: HashMap<Item, (Option<SharedRange>, u64)> = HashMap::new();
        for r in self.shared.iter().filter(|r| files.contains(&r.item)) {
            let (seen, sum) = sums.entry(r.item).or_default();
            *sum += r.beyond(seen);
        }
        sums.into_iter().map(|(i, (_, sum))| (i, sum)).collect()
    }

    /// Forgets items that were deleted and works out every total again.
    pub fn remove(&mut self, items: &[Item]) {
        self.take_out(items, true);
    }

    /// Forgets items that are not there any more. They may live on under another name, so
    /// other names of the same files are not counted as the last ones.
    pub fn lose(&mut self, items: &[Item]) {
        self.take_out(items, false);
    }

    fn take_out(&mut self, items: &[Item], deleted: bool) {
        let mut chosen = HashSet::new();
        let files: HashSet<Item> = items.iter().copied().filter(|i| !self.entry(*i).is_dir()).collect();
        let shared = self.shared_in(&files);
        for i in items {
            let d = self.dirs[i.dir as usize];
            let e = &self.segments[d.segment as usize].entries[(d.first + i.at) as usize];
            if e.has(flag::GONE) {
                continue;
            }
            let e = *e;
            let private = e.disk - shared.get(i).copied().unwrap_or(0);
            let (certain, doubt) = if e.is_dir() { (0, 0) } else { self.split(*i, private) };
            let at_most = if e.is_dir() { 0 } else { self.at_most(*i).min(private) };
            self.segments[d.segment as usize].entries[(d.first + i.at) as usize].flags |= flag::GONE;
            let own = &mut self.dirs[i.dir as usize].own;
            own.items -= 1;
            if e.is_dir() {
                chosen.insert(e.dir);
                continue;
            }
            if !e.has(flag::HARD_LINK) {
                own.disk -= private;
                (own.frees, own.maybe) = (own.frees - certain, own.maybe - doubt);
                own.apparent = own.apparent.wrapping_sub(e.apparent);
                own.du -= if e.has(flag::INLINE) { INLINE_BLOCK } else { e.disk };
                own.at_most -= at_most;
            }
        }
        let names = self.links.clone();
        self.forget(&chosen, |i| files.contains(i));
        if deleted {
            self.drop_names(&names);
        } else {
            self.recount_after(&names);
        }
        self.settle();
    }

    /// Lowers the number of names of each file that was in `before` more often than now.
    /// A file left with one name is an ordinary file again.
    fn drop_names(&mut self, before: &[Link]) {
        let mut lost: HashMap<(u64, u64), i64> = HashMap::new();
        for l in before {
            *lost.entry((l.dev, l.ino)).or_default() += 1;
        }
        for l in &self.links {
            *lost.entry((l.dev, l.ino)).or_default() -= 1;
        }
        lost.retain(|_, n| *n > 0);
        let left = |l: &Link| Some(((l.dev, l.ino), l.names.saturating_sub(*lost.get(&(l.dev, l.ino))? as u32).max(1)));
        let names = self.links.iter().filter_map(left).collect();
        self.set_names(&names);
    }

    /// Asks the disk again how many names the hard-linked files among these have. Without it a
    /// file whose other names are gone by now would seem to live on. True if a number changed.
    pub fn recount(&mut self, items: &[Item]) -> bool {
        let chosen: HashSet<u32> = items.iter().map(|i| self.entry(*i).dir).filter(|d| *d != NOT_A_DIR).collect();
        let inside = self.below(|d| chosen.contains(&d));
        let files: HashSet<Item> = items.iter().copied().collect();
        let changed = self.recount_where(|l| inside[l.item.dir as usize] || files.contains(&l.item));
        if changed {
            self.settle();
        }
        changed
    }

    /// Hard-linked files that lose names with these items, but not the last one.
    pub(crate) fn kept_by_a_name(&self, items: impl Iterator<Item = Item>) -> HashSet<(u64, u64)> {
        let files: HashSet<Item> = items.collect();
        let going = self.going(&files.iter().map(|i| self.entry(*i).dir).filter(|d| *d != NOT_A_DIR).collect());
        let mut left: HashMap<(u64, u64), (u32, bool)> = HashMap::new();
        for l in &self.links {
            let (names, touched) = left.entry((l.dev, l.ino)).or_insert((l.names, false));
            if going[l.item.dir as usize] || files.contains(&l.item) {
                (*names, *touched) = (names.saturating_sub(1), true);
            }
        }
        left.into_iter().filter(|(_, (names, touched))| *names > 0 && *touched).map(|(id, _)| id).collect()
    }

    fn recount_where(&mut self, which: impl Fn(&Link) -> bool) -> bool {
        let mut names = HashMap::new();
        for l in self.links.iter().filter(|l| which(l)) {
            // Any name of the file that is still there will do.
            if !names.contains_key(&(l.dev, l.ino))
                && let Some(st) = self.still_there(l.item)
            {
                names.insert((l.dev, l.ino), st.nlink().max(1) as u32);
            }
        }
        let known: HashMap<(u64, u64), u32> = self.links.iter().map(|l| ((l.dev, l.ino), l.names)).collect();
        names.retain(|id, n| known[id] != *n);
        self.set_names(&names);
        !names.is_empty()
    }

    /// What is at the place of an item, if it still is that item.
    fn still_there(&self, i: Item) -> Option<std::fs::Metadata> {
        let st = std::fs::symlink_metadata(self.root.join(self.path(i))).ok()?;
        let (dev, ino, folder) = self.identity(i);
        ((st.dev(), st.ino(), st.is_dir()) == (dev, ino, folder)).then_some(st)
    }

    /// Data of these items that stays only because another file uses it, when that file is
    /// gone or was changed since the scan. Returns the file.
    pub fn lost_holder(&self, items: &[Item]) -> Option<Item> {
        let chosen: HashSet<u32> = items.iter().map(|i| self.entry(*i).dir).filter(|d| *d != NOT_A_DIR).collect();
        let (inside, going) = (self.below(|d| chosen.contains(&d)), self.going(&chosen));
        let files: HashSet<Item> = items.iter().copied().collect();
        let has = |i: &Item| inside[i.dir as usize] || files.contains(i);
        let goes = |i: &Item| going[i.dir as usize] || files.contains(i);
        let mut lost: HashMap<Item, bool> = HashMap::new();
        let mut found = None;
        pieces(&self.shared, |_, _, users| {
            if found.is_some() || !users.iter().any(has) || users.iter().all(goes) {
                return;
            }
            let mut is_lost = |i: &Item| {
                *lost.entry(*i).or_insert_with(|| {
                    let same = |st: std::fs::Metadata| st.mtime().clamp(0, u32::MAX as i64) as u32 == self.entry(*i).mtime;
                    !self.still_there(*i).is_some_and(same)
                })
            };
            if users.iter().filter(|i| !goes(i)).all(&mut is_lost) {
                found = users.iter().find(|i| !goes(i)).copied();
            }
        });
        found
    }

    /// Files left with a single name are ordinary files again.
    fn set_names(&mut self, names: &HashMap<(u64, u64), u32>) {
        let mut listed: HashMap<(u64, u64), u32> = HashMap::new();
        for l in &self.links {
            *listed.entry((l.dev, l.ino)).or_default() += 1;
        }
        let (dirs, segments) = (&mut self.dirs, &mut self.segments);
        self.links.retain_mut(|l| {
            let Some(n) = names.get(&(l.dev, l.ino)) else { return true };
            l.names = *n;
            // With more names listed than there are, one of them is gone already.
            if l.names > 1 || listed[&(l.dev, l.ino)] > 1 {
                return true;
            }
            let d = &mut dirs[l.item.dir as usize];
            segments[d.segment as usize].entries[(d.first + l.item.at) as usize].flags &= !flag::HARD_LINK;
            let doubt = if l.unchecked { l.disk } else { l.at_most };
            d.own.add(&Totals { disk: l.disk, apparent: l.apparent, du: l.du, at_most: l.at_most, frees: l.disk - doubt, maybe: doubt, ..Totals::default() });
            false
        });
    }

    fn forget(&mut self, dirs: &HashSet<u32>, also: impl Fn(&Item) -> bool) {
        let gone = self.below(|d| dirs.contains(&d));
        self.mixed.retain(|i, _| !gone[i.dir as usize] && !also(i));
        self.private.retain(|i, _| !gone[i.dir as usize] && !also(i));
        self.links.retain(|l| !gone[l.item.dir as usize] && !also(&l.item));
        self.shared.retain(|r| !gone[r.item.dir as usize] && !also(&r.item));
        for (d, _) in self.dirs.iter_mut().zip(&gone).filter(|(_, gone)| **gone) {
            (d.gone, d.own, d.len) = (true, Totals::default(), 0);
        }
    }

    /// Puts a fresh scan of one directory in place of what was known about it.
    pub fn replace(&mut self, dir: u32, new: Tree) {
        if self.dirs[dir as usize].gone {
            return;
        }
        let before = self.links.clone();
        let old: HashSet<u32> = self.entries(dir).iter().map(|e| e.dir).filter(|d| *d != NOT_A_DIR).collect();
        self.forget(&old, |i| i.dir == dir);
        let (dirs, segments) = (self.dirs.len() as u32, self.segments.len() as u32);
        let moved = |d: u32| match d {
            NOT_A_DIR => NOT_A_DIR,
            ROOT => dir,
            d => dirs + d - 1,
        };
        for mut s in new.segments {
            s.entries.iter_mut().for_each(|e| e.dir = moved(e.dir));
            self.segments.push(s);
        }
        // The newest count of a file's names is the right one.
        let names: HashMap<(u64, u64), u32> = new.links.iter().map(|l| ((l.dev, l.ino), l.names)).collect();
        for l in &mut self.links {
            l.names = names.get(&(l.dev, l.ino)).copied().unwrap_or(l.names);
        }
        for (i, mut d) in new.dirs.into_iter().enumerate() {
            d.segment += segments;
            if i == 0 {
                // Still the same folder in the same place, see `Base::way`.
                let old = &self.dirs[dir as usize];
                (d.parent, d.border, d.apart) = (old.parent, old.border, old.apart);
                self.dirs[dir as usize] = d;
            } else {
                d.parent = moved(d.parent);
                self.dirs.push(d);
            }
        }
        let place = |i: Item| Item { dir: moved(i.dir), ..i };
        self.links.extend(new.links.into_iter().map(|l| Link { item: place(l.item), ..l }));
        self.mixed.extend(new.mixed.into_iter().map(|(i, size)| (place(i), size)));
        self.private.extend(new.private.into_iter().map(|(i, size)| (place(i), size)));
        self.shared.extend(new.shared.into_iter().map(|r| SharedRange { item: place(r.item), ..r }));
        self.recount_after(&before);
        self.settle();
    }

    /// Asks again about files that have fewer names here than in `before`.
    fn recount_after(&mut self, before: &[Link]) {
        let mut lost: HashMap<(u64, u64), i64> = HashMap::new();
        before.iter().for_each(|l| *lost.entry((l.dev, l.ino)).or_default() += 1);
        self.links.iter().for_each(|l| *lost.entry((l.dev, l.ino)).or_default() -= 1);
        self.recount_where(|l| lost.get(&(l.dev, l.ino)).is_some_and(|n| *n > 0));
    }

    /// Adds shared data to the directories and sums everything up to the root.
    ///
    /// Data used from several places counts once in every directory that contains at least
    /// one of them. Adding its size at each place and taking it off again where two paths
    /// to the root meet gives exactly that once the totals are summed upwards.
    pub(crate) fn settle(&mut self) {
        for d in &mut self.dirs {
            d.totals = d.own;
        }
        let apart = self.dirs.iter().any(|d| d.apart);
        let mut ledger = Ledger { seen: vec![0; self.dirs.len()], stamp: 0, apart, dirs: &mut self.dirs };
        let mut places = Vec::new();

        self.links.sort_unstable_by_key(|l| (l.dev, l.ino, l.item));
        for same in self.links.chunk_by(|a, b| (a.dev, a.ino) == (b.dev, b.ino)) {
            let l = &same[0];
            let part = Totals { disk: l.disk, apparent: l.apparent, du: l.du, at_most: l.at_most, ..Totals::default() };
            places.clear();
            places.extend(same.iter().map(|l| l.item.dir));
            let doubt = if same.iter().any(|l| l.unchecked) { l.disk } else { l.at_most };
            let back = if same.len() < l.names as usize { Back::No } else { Back::Except(doubt) };
            ledger.add(&places, &part, back);
        }

        self.shared.sort_unstable();
        self.solo.clear();
        pieces(&self.shared, |size, compressed, users| {
            if users.iter().all(|u| *u == users[0]) {
                *self.solo.entry(users[0]).or_default() += size;
            }
            places.clear();
            places.extend(users.iter().map(|u| u.dir));
            // `du` already counted every use of shared data with the file.
            let part = Totals { disk: size, at_most: if compressed { size } else { 0 }, ..Totals::default() };
            ledger.add(&places, &part, Back::Except(size));
        });

        for i in (1..self.dirs.len()).rev() {
            let (mut t, parent) = (self.dirs[i].totals, self.dirs[i].parent as usize);
            if self.dirs[i].apart {
                (t.frees, t.maybe) = (0, 0);
            }
            if !self.dirs[i].gone {
                self.dirs[parent].totals.add(&t);
            }
        }
    }
}

/// Cuts shared data into pieces that each have one set of users.
fn pieces(shared: &[SharedRange], mut piece: impl FnMut(u64, bool, &[Item])) {
    let mut users = Vec::new();
    let mut rest = shared;
    while let Some(first) = rest.first() {
        // Ranges that overlap each other, or all uses of one piece of compressed data.
        let (mut n, mut end, mut same) = (1, first.end, true);
        while let Some(r) = rest.get(n) {
            let joined = if first.compressed { r.start == first.start } else { r.start < end };
            if (r.fs, r.compressed) != (first.fs, first.compressed) || !joined {
                break;
            }
            same &= first.compressed || (r.start, r.end) == (first.start, first.end);
            end = end.max(r.end);
            n += 1;
        }
        let (run, tail) = rest.split_at(n);
        rest = tail;
        if same {
            users.clear();
            users.extend(run.iter().map(|r| r.item));
            piece(end - first.start, first.compressed, &users);
            continue;
        }
        let mut cuts: Vec<u64> = run.iter().flat_map(|r| [r.start, r.end]).collect();
        cuts.sort_unstable();
        cuts.dedup();
        let mut waiting = run.iter().peekable();
        let mut active: Vec<&SharedRange> = Vec::new();
        for cut in cuts.windows(2) {
            active.retain(|r| r.end > cut[0]);
            while let Some(r) = waiting.next_if(|r| r.start <= cut[0]) {
                active.push(r);
            }
            users.clear();
            users.extend(active.iter().map(|r| r.item));
            piece(cut[1] - cut[0], false, &users);
        }
    }
}

/// Does deleting every known user of some data give it back?
enum Back {
    /// All of it, but this much only if nothing the scan did not see uses it.
    Except(u64),
    No,
}

struct Ledger<'a> {
    dirs: &'a mut [Dir],
    /// Last piece of data that reached each directory.
    seen: Vec<u32>,
    stamp: u32,
    /// Some directories do not go with the one above them.
    apart: bool,
}

impl Ledger<'_> {
    /// Deleting `top` leaves this directory below it in place.
    fn cut_off(&self, mut dir: u32, top: u32) -> bool {
        while dir != top {
            let d = &self.dirs[dir as usize];
            if d.apart {
                return true;
            }
            dir = d.parent;
        }
        false
    }

    /// Counts one piece of data used from `places`.
    fn add(&mut self, places: &[u32], part: &Totals, back: Back) {
        let Some((&first, others)) = places.split_first() else { return };
        // Directory that contains every place; ancestors have smaller indexes.
        let mut top = first;
        if others.iter().all(|d| *d == first) {
            self.dirs[first as usize].totals.add(part);
        } else {
            self.stamp = self.stamp.checked_add(1).unwrap_or_else(|| {
                self.seen.fill(0);
                1
            });
            for &place in places {
                if self.seen[place as usize] == self.stamp {
                    top = top.min(place);
                    continue;
                }
                self.dirs[place as usize].totals.add(part);
                let mut at = place;
                loop {
                    self.seen[at as usize] = self.stamp;
                    if at == ROOT {
                        break;
                    }
                    at = self.dirs[at as usize].parent;
                    if self.seen[at as usize] == self.stamp {
                        self.dirs[at as usize].totals.take(part);
                        top = top.min(at);
                        break;
                    }
                }
            }
        }
        if self.apart && places.iter().any(|p| self.cut_off(*p, top)) {
            return;
        }
        let t = &mut self.dirs[top as usize].totals;
        if let Back::Except(doubt) = back {
            t.frees = t.frees.wrapping_add(part.disk - doubt);
            t.maybe = t.maybe.wrapping_add(doubt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// root(0) > a(1) > b(3); root > c(2)
    fn tree(links: Vec<Link>, shared: Vec<SharedRange>) -> Tree {
        let dirs = [0, 0, 0, 1].map(|parent| Dir { parent, ..Dir::default() }).to_vec();
        let mut t = Tree { root: PathBuf::new(), segments: vec![], dirs, links, shared, mixed: HashMap::new(), private: HashMap::new(), solo: HashMap::new(), mounts: vec![] };
        t.settle();
        t
    }
    fn range(start: u64, end: u64, dir: u32) -> SharedRange {
        SharedRange { fs: 0, start, end, item: Item { dir, at: 0 }, compressed: false }
    }
    fn link(dir: u32, names: u32) -> Link {
        Link { dev: 1, ino: 7, names, item: Item { dir, at: 0 }, disk: 10, apparent: 9, du: 10, at_most: 0, unchecked: false }
    }
    fn all(t: &Tree, f: impl Fn(&Totals) -> u64) -> Vec<u64> {
        t.dirs.iter().map(|d| f(&d.totals)).collect()
    }

    #[test]
    fn a_hard_link_counts_once_in_every_folder_holding_it() {
        let t = tree(vec![link(3, 3), link(1, 3), link(2, 3)], vec![]);
        assert_eq!(all(&t, |t| t.disk), [10, 10, 10, 10]);
        assert_eq!(all(&t, |t| t.du), [10, 10, 10, 10]);
        assert_eq!(all(&t, |t| t.frees), [10, 0, 0, 0]);
        assert_eq!(t.total().apparent, 9);
    }

    #[test]
    fn a_link_outside_the_scan_frees_nothing() {
        let t = tree(vec![link(3, 3), link(1, 3)], vec![]);
        assert_eq!((t.total().disk, t.total().frees), (10, 0));
    }

    #[test]
    fn links_below_one_folder_are_freed_by_that_folder() {
        let t = tree(vec![link(3, 2), link(1, 2)], vec![]);
        assert_eq!(all(&t, |t| t.frees), [10, 10, 0, 0]);
    }

    #[test]
    fn partly_overlapping_ranges() {
        let t = tree(vec![], vec![range(0, 100, 3), range(50, 150, 2), range(90, 95, 1), range(150, 160, 2)]);
        assert_eq!(all(&t, |t| t.disk), [160, 100, 110, 100]);
        // Only 0..50 and 100..160 have all their users below one of the folders.
        assert_eq!(all(&t, |t| t.maybe), [160, 50, 60, 50]);
    }

    #[test]
    fn compressed_data_never_swallows_its_neighbours() {
        // Three pieces of 128 whose starts are 4 apart. The second is also used in part,
        // which keeps all of it on disk.
        let zip = |start, len, dir| SharedRange { compressed: true, ..range(start, start + len, dir) };
        let t = tree(vec![], vec![zip(0, 128, 1), zip(4, 128, 1), zip(8, 128, 1), zip(0, 128, 2), zip(4, 60, 2), range(12, 20, 2)]);
        assert_eq!(all(&t, |t| t.disk), [392, 384, 264, 0]);
        assert_eq!(all(&t, |t| t.at_most), [384, 384, 256, 0]);
    }

    #[test]
    fn a_link_that_could_not_be_checked_frees_nothing() {
        let t = tree(vec![Link { unchecked: true, ..link(1, 1) }], vec![]);
        assert_eq!((t.total().disk, t.total().frees, t.total().maybe), (10, 0, 10));
    }

    #[test]
    fn compressed_data_is_no_certain_return() {
        let t = tree(vec![Link { at_most: 4, ..link(1, 1) }], vec![]);
        assert_eq!((t.total().disk, t.total().frees, t.total().maybe), (10, 6, 4));
    }

    #[test]
    fn equal_addresses_on_two_filesystems_are_different_data() {
        let t = tree(vec![], vec![range(0, 100, 1), SharedRange { fs: 1, ..range(0, 100, 2) }]);
        assert_eq!(t.total().disk, 200);
    }

    /// ZFS and overlays give right sizes and do not say what is shared, so a file there is
    /// in doubt without being "at most".
    #[test]
    fn removing_a_file_of_unknown_sharing_keeps_the_totals() {
        let mut t = tree(vec![], vec![]);
        let e = Entry { apparent: 9, disk: 10, ino: 5, name_at: 0, dir: NOT_A_DIR, mtime: 0, name_len: 1, flags: flag::UNCHECKED };
        t.segments = vec![Segment { entries: vec![e, e], names: b"x".to_vec() }];
        (t.dirs[1].len, t.dirs[1].own) = (2, Totals { disk: 20, maybe: 20, apparent: 18, du: 20, items: 2, ..Totals::default() });
        t.remove(&[Item { dir: 1, at: 0 }]);
        assert_eq!(*t.total(), Totals { disk: 10, maybe: 10, apparent: 9, du: 10, items: 1, ..Totals::default() });
    }
}
