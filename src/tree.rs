//! The scanned tree and the accounting that counts shared data once.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::look::{Look, Numbers, Seen, Sizes, incomplete};
use crate::mounts::Mount;
use crate::sys::Extent;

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
    /// A program has it open, so a delete frees nothing before that program closes it.
    pub const OPEN: u16 = 1024;
    /// With `SKIPPED`: left out by a pattern, in a scan that ncdu saved.
    pub const EXCLUDED: u16 = 4096;
    /// Another file has its name since the scan. That one cannot be deleted unseen.
    pub const REPLACED: u16 = 2048;
}

/// No filesystem writes times in wider steps than this, in nanoseconds.
pub(crate) const STEP: i128 = 2_000_000_000;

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

/// In place of `Item::at`: the directory itself, or nothing that is listed in it.
pub(crate) const NO_ENTRY: u32 = u32::MAX;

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
    pub(crate) fn add(&mut self, t: &Totals) {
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
        self.frees = self.frees.wrapping_sub(t.frees);
        self.maybe = self.maybe.wrapping_sub(t.maybe);
        self.du = self.du.wrapping_sub(t.du);
        self.at_most = self.at_most.wrapping_sub(t.at_most);
    }
}

/// A directory's parent always has a smaller index than the directory itself.
#[derive(Clone, Copy, Default)]
pub struct Dir {
    pub parent: u32,
    /// Position in the parent.
    pub(crate) at: u32,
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
    /// The directory alone: on disk, and its apparent size.
    pub(crate) itself: (u64, u64),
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
    /// Nobody knows whether it gives anything back.
    pub unchecked: bool,
}

impl Link {
    pub fn new((dev, ino): (u64, u64), names: u32, item: Item, sizes: &Sizes) -> Self {
        let Totals { disk, apparent, du, at_most, .. } = sizes.own;
        Self { dev, ino, names, item, disk, apparent, du, at_most, unchecked: sizes.flags & (flag::UNCHECKED | flag::OPEN) != 0 }
    }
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
    /// Where in the file it is, in steps of 4 KiB.
    pub at: u32,
    /// The file ends here, and inside a block.
    pub to_end: bool,
}

impl SharedRange {
    /// `size` is that of the file.
    pub fn new(fs: u32, x: &Extent, item: Item, size: u64) -> Self {
        let to_end = !size.is_multiple_of(4096) && x.logical + x.length >= size;
        Self { fs, compressed: x.encoded(), start: x.physical, end: x.physical + x.length, item, at: (x.logical >> 12) as u32, to_end }
    }

    /// No compressed piece is longer.
    pub fn is_whole(&self) -> bool {
        self.end - self.start >= 128 << 10
    }

    /// Of two uses of one compressed piece: does this one certainly have all that the other has?
    /// Which part of the piece they use is not known. But a file can only end inside a block where
    /// a piece ends, so two that do end at the same place in it.
    pub fn has_all_of(&self, other: &SharedRange) -> bool {
        self.is_whole() || self.to_end && other.to_end && self.end >= other.end
    }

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
    /// When files and folders were made that were not older than `STEP` when they were listed.
    pub(crate) young: HashMap<Item, i128>,
    /// Mounts that were read, in the order of the mount table.
    pub mounts: Vec<Mount>,
}

/// Files and folders, and all that is in the folders.
pub(crate) struct Reach {
    dirs: Vec<bool>,
    files: HashSet<Item>,
}

impl Reach {
    pub fn dirs(&self) -> impl Iterator<Item = u32> {
        (0..self.dirs.len() as u32).filter(|d| self.dirs[*d as usize])
    }

    pub fn has(&self, i: Item) -> bool {
        self.dirs[i.dir as usize] || self.files.contains(&i)
    }
}

/// The shared data of some items that go, and who keeps it.
pub(crate) struct Promises {
    goes: Reach,
    /// Names that go while others, out of reach, keep the file.
    elsewhere: HashSet<Item>,
    pieces: Vec<Piece>,
    of: HashMap<Item, Vec<Use>>,
    /// Those of `elsewhere` that keep data of another file that goes.
    leave: HashSet<Item>,
}

struct Piece {
    range: SharedRange,
    /// The part of `Tree::shared` that all its users are in.
    run: std::ops::Range<usize>,
    /// One of them that keeps it. `None` if it is not certain that the data stays.
    keeper: Option<usize>,
    /// Names that go and use it.
    left: u32,
    /// One of those that went is still open in a program.
    open: bool,
}

/// Data that had no other known user when a name went.
pub(crate) struct Last {
    pub range: SharedRange,
    /// This file used it more than once.
    pub twice: bool,
    /// A program has it open.
    pub open: bool,
}

#[derive(Clone, Copy)]
struct Use {
    piece: u32,
    /// A file can use its own data more than once.
    twice: bool,
}

impl Promises {
    fn goes(&self, i: Item) -> bool {
        self.goes.has(i) && !self.elsewhere.contains(&i)
    }

    /// Data of a file that stays when the file goes: each piece, where the file uses it, and
    /// where those do who keep it.
    pub fn of<'a>(&'a self, tree: &'a Tree, i: Item) -> impl Iterator<Item = (&'a SharedRange, impl Iterator<Item = &'a SharedRange>, impl Iterator<Item = &'a SharedRange> + Clone)> {
        let pieces = self.of.get(&i).into_iter().flatten().map(|u| &self.pieces[u.piece as usize]);
        pieces.filter_map(move |p| {
            let first = &tree.shared[p.keeper?];
            let users = tree.shared[p.run.clone()].iter().filter(|r| r.start < p.range.end && r.end > p.range.start);
            // The first one nearly always still has it.
            let keepers = std::iter::once(first).chain(users.clone().filter(|r| !self.goes(r.item)));
            Some((&p.range, users.filter(move |r| r.item == i), keepers))
        })
    }

    /// In how many pieces the shared data of a file is.
    pub fn pieces_of(&self, i: Item) -> usize {
        self.of.get(&i).map_or(0, Vec::len)
    }

    /// Does this name go, while other names keep the file and with it data that has to stay?
    pub fn leaves(&self, i: Item) -> bool {
        self.leave.contains(&i)
    }

    /// Notes that a name went, and whether a program has the file open.
    pub fn went(&mut self, i: Item, open: bool) -> Vec<Last> {
        let mut last = Vec::new();
        for u in self.of.remove(&i).unwrap_or_default() {
            let p = &mut self.pieces[u.piece as usize];
            p.left -= 1;
            p.open |= open;
            if p.left == 0 && p.keeper.is_none() {
                last.push(Last { range: p.range, twice: u.twice, open: p.open });
            }
        }
        last
    }
}

/// What comes back of one of several items.
#[derive(Clone, Copy, Default, Debug)]
pub struct Share {
    /// If it goes alone, see `Tree::frees`.
    pub frees: u64,
    pub maybe: u64,
    /// If all of them go: with the last copy, data goes that stays with each one of them.
    pub with_all: u64,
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

    /// Is this what was scanned? ext4 and XFS give the number of a deleted file to the next one
    /// made, so the time it was made has to fit too. It is 0 where the filesystem does not say.
    pub(crate) fn is(&self, i: Item, (dev, ino, folder): (u64, u64, bool), born: i128) -> bool {
        let e = self.entry(i);
        let since = self.dirs[if e.is_dir() { e.dir } else { i.dir } as usize].since;
        (dev, ino, folder) == self.identity(i) && self.young.get(&i).map_or(born < since - STEP, |b| born == *b)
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
        pieces(&self.shared[from..to], |from, to, users| {
            sum.disk += to - from;
            sum.at_most += if users[0].compressed { to - from } else { 0 };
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
        let d = &self.dirs[dir as usize];
        let there = self.entries(d.parent).get(d.at as usize).is_some_and(|e| e.dir == dir && !e.has(flag::GONE));
        there.then_some(Item { dir: d.parent, at: d.at })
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
        let (certain, doubt) = self.split(i);
        (certain, doubt + self.solo.get(&i).copied().unwrap_or(0))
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

    /// The part of a file that no other file uses.
    fn private(&self, i: Item) -> u64 {
        let e = self.entry(i);
        if e.has(flag::SHARED) { self.private.get(&i).copied().unwrap_or(0) } else { e.disk }
    }

    /// Certain and possible return of that part.
    fn split(&self, i: Item) -> (u64, u64) {
        let private = if self.entry(i).has(flag::REPLACED) { 0 } else { self.private(i) };
        let doubt = if self.entry(i).has(flag::UNCHECKED | flag::OPEN) { private } else { self.at_most(i).min(private) };
        (private - doubt, doubt)
    }

    /// Data that goes with these items as soon as programs close it, and the files.
    pub(crate) fn open(&self, items: &[Item]) -> (u64, Vec<Item>) {
        let goes = self.reach(items);
        let mut files = self.files_in(&goes);
        files.retain(|i| self.entry(*i).has(flag::OPEN) && !self.entry(*i).has(flag::HARD_LINK));
        let mut size = files.iter().map(|i| self.private(*i)).sum::<u64>();
        for same in self.links.chunk_by(|a, b| (a.dev, a.ino) == (b.dev, b.ino)) {
            let last = same.iter().filter(|l| goes.has(l.item)).count() >= same[0].names as usize;
            if last && same.iter().any(|l| self.entry(l.item).has(flag::OPEN)) {
                size += same[0].disk;
                files.push(same[0].item);
            }
        }
        let elsewhere = self.with_names_elsewhere();
        pieces(&self.shared, |start, end, users| {
            let open = |u: &&SharedRange| self.entry(u.item).has(flag::OPEN);
            if users.iter().any(|u| open(&u)) && users.iter().all(|u| goes.has(u.item) && !elsewhere.contains(&u.item)) {
                size += end - start;
                files.extend(users.iter().filter(open).map(|u| u.item));
            }
        });
        (size, files)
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
        pieces(&self.shared, |from, to, users| piece(to - from, &mut users.iter().map(|u| u.item), users.len() > 1));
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
    pub(crate) fn below(&self, chosen: impl Fn(u32) -> bool) -> Vec<bool> {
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

    fn folders(&self, items: &[Item]) -> HashSet<u32> {
        items.iter().map(|i| self.entry(*i).dir).filter(|d| *d != NOT_A_DIR).collect()
    }

    /// What a delete of these items takes.
    pub(crate) fn reach(&self, items: &[Item]) -> Reach {
        Reach { dirs: self.going(&self.folders(items)), files: items.iter().copied().collect() }
    }

    /// These items with everything in them, also what a delete would leave.
    pub(crate) fn reach_all(&self, items: &[Item]) -> Reach {
        let folders = self.folders(items);
        Reach { dirs: self.below(|d| folders.contains(&d)), files: items.iter().copied().collect() }
    }

    /// What goes of these items when the `locked` ones stay, and with them every folder they are
    /// in.
    pub(crate) fn without(&self, items: &[Item], locked: &HashSet<Item>) -> Vec<Item> {
        let mut stays = vec![false; self.dirs.len()];
        for i in locked {
            stays[i.dir as usize] = true;
            stays.get_mut(self.entry(*i).dir as usize).into_iter().for_each(|s| *s = true);
        }
        for (n, d) in self.dirs.iter().enumerate().skip(1).rev() {
            stays[d.parent as usize] |= stays[n] || d.apart && !d.gone;
        }
        let (mut goes, mut look) = (Vec::new(), items.to_vec());
        while let Some(i) = look.pop() {
            match self.entry(i).dir {
                NOT_A_DIR if locked.contains(&i) => {}
                d if d == NOT_A_DIR || !stays[d as usize] => goes.push(i),
                d => look.extend(self.children(d).filter(|(_, e)| !e.is_dir() || !self.dirs[e.dir as usize].apart).map(|(i, _)| i)),
            }
        }
        goes
    }

    /// The files among these items and in their folders. What the scan could not look at is
    /// left out.
    pub(crate) fn files_in(&self, reach: &Reach) -> Vec<Item> {
        let file = |e: &Entry| !e.is_dir() && !e.has(flag::GONE | flag::SKIPPED | flag::UNREADABLE);
        let mut files: Vec<Item> = reach.files.iter().copied().filter(|i| !reach.dirs[i.dir as usize] && file(self.entry(*i))).collect();
        for d in reach.dirs() {
            files.extend(self.children(d).filter(|(_, e)| file(e)).map(|(i, _)| i));
        }
        files
    }

    /// Names of files that have more names than are listed.
    fn with_names_elsewhere(&self) -> HashSet<Item> {
        let files = self.links.chunk_by(|a, b| (a.dev, a.ino) == (b.dev, b.ino));
        files.filter(|same| same.len() < same[0].names as usize).flatten().map(|l| l.item).collect()
    }

    /// Who keeps this data when some of its users go? A file goes with the last of its names.
    /// Compressed data can take several files to keep it; this is one of them.
    fn keeper<'a>(users: &'a [SharedRange], goes: &impl Fn(Item) -> bool) -> Option<&'a SharedRange> {
        let mut keepers = users.iter().filter(|u| !goes(u.item));
        if !users[0].compressed {
            return keepers.next();
        }
        let keepers: Vec<&SharedRange> = keepers.collect();
        let has_all = |u: &SharedRange| keepers.iter().find(|k| k.has_all_of(u)).copied();
        users.iter().filter(|u| goes(u.item)).try_fold(*keepers.first()?, |_, u| has_all(u))
    }

    /// What a delete of these items was said to leave with other files.
    pub(crate) fn promises(&self, items: &[Item]) -> Promises {
        let mut p = Promises { goes: self.reach(items), elsewhere: self.with_names_elsewhere(), pieces: Vec::new(), of: HashMap::new(), leave: HashSet::new() };
        runs(&self.shared, |run, same| {
            if !self.shared[run.clone()].iter().any(|u| p.goes(u.item)) {
                return;
            }
            cut(&self.shared[run.clone()], same, |start, end, users| {
                let (piece, mut left) = (p.pieces.len() as u32, 0);
                for u in users {
                    if !p.goes(u.item) {
                        continue;
                    }
                    let of = p.of.entry(u.item).or_default();
                    match of.last_mut() {
                        Some(before) if before.piece == piece => before.twice = true,
                        _ => {
                            of.push(Use { piece, twice: false });
                            left += 1;
                        }
                    }
                }
                if left == 0 {
                    return;
                }
                p.leave.extend(users.iter().map(|u| u.item).filter(|i| p.goes.has(*i) && p.elsewhere.contains(i)));
                let keeper = Self::keeper(users, &|i| p.goes(i)).and_then(|k| self.shared[run.clone()].binary_search(k).ok()).map(|at| run.start + at);
                p.pieces.push(Piece { range: SharedRange { start, end, ..users[0] }, run: run.clone(), keeper, left, open: false });
            });
        });
        p
    }

    /// Every listed name of a file outside that shares data or an inode with what is inside.
    /// `also` and `numbers` are inside too, and not in this tree yet.
    pub(crate) fn around(&self, inside: &dyn Fn(Item) -> bool, also: &[SharedRange], mut numbers: Numbers) -> Vec<Item> {
        for l in self.links.iter().filter(|l| inside(l.item)) {
            let names = numbers.entry((l.dev, l.ino)).or_default();
            *names = l.names.max(*names);
        }
        let mut others = HashSet::new();
        if !numbers.is_empty() {
            let mut found = HashMap::new();
            for l in self.links.iter().filter(|l| numbers.contains_key(&(l.dev, l.ino))) {
                *found.entry((l.dev, l.ino)).or_default() += 1;
                others.insert(l.item);
            }
            // With one name when it was scanned, a file is not among the links.
            others.extend(self.files_among(&incomplete(&numbers, &found)));
        }
        let mut find = |shared: &[SharedRange]| {
            pieces(shared, |_, _, users| {
                if users.iter().any(|u| inside(u.item)) {
                    others.extend(users.iter().map(|u| u.item));
                }
            });
        };
        let new: Vec<SharedRange> = also.iter().filter(|r| self.shared.binary_search(r).is_err()).copied().collect();
        if new.is_empty() {
            find(&self.shared);
        } else {
            let mut all = [&self.shared[..], &new].concat();
            all.sort();
            find(&all);
        }
        others.into_iter().filter(|i| !inside(*i)).collect()
    }

    /// Files outside that may use data which is shared `now` and was used once when they were
    /// looked at.
    pub(crate) fn may_share(&self, inside: &[bool], now: &[SharedRange]) -> Vec<Item> {
        let place = |r: &SharedRange| (r.fs, r.compressed, r.start, r.end);
        let mut new = now.iter().filter(|r| self.shared.binary_search_by_key(&place(r), place).is_err());
        if new.next().is_none() {
            return Vec::new();
        }
        // It can be a small one: what is next to each other on the disk comes as one range.
        let dirs = inside.iter().map(|inside| !inside).collect();
        let mut files = self.files_in(&Reach { dirs, files: HashSet::new() });
        files.retain(|i| self.private(*i) > 0 && !self.entry(*i).has(flag::INLINE));
        files
    }

    /// Leaves out what goes with another one of these items.
    pub fn outermost(&self, items: &[Item]) -> Vec<Item> {
        let folder = |i: &Item| Some(self.entry(*i).dir).filter(|d| *d != NOT_A_DIR);
        let goes = self.going(&self.folders(items));
        let stays = |i: &Item| folder(i).is_some_and(|d| self.dirs[d as usize].apart);
        items.iter().copied().filter(|i| !goes[i.dir as usize] || stays(i)).collect()
    }

    /// Space used by, and freed by deleting, all these items at once. Names of one file
    /// spread over several items count as freed when together they are all of its names.
    pub fn together(&self, items: &[Item]) -> Together {
        let (all, goes) = (self.reach_all(items), self.reach(items));
        let mut t = Together::default();
        for (n, d) in self.dirs.iter().enumerate().filter(|(n, _)| all.dirs[*n]) {
            t.disk += d.own.disk;
            if goes.dirs[n] {
                (t.frees, t.maybe) = (t.frees + d.own.frees, t.maybe + d.own.maybe);
            }
        }
        for i in items.iter().filter(|i| !goes.dirs[i.dir as usize] && !self.entry(**i).is_dir() && !self.entry(**i).has(flag::HARD_LINK)) {
            t.disk += if all.dirs[i.dir as usize] { 0 } else { self.private(*i) };
            let (certain, doubt) = self.split(*i);
            (t.frees, t.maybe) = (t.frees + certain, t.maybe + doubt);
        }
        for same in self.links.chunk_by(|a, b| (a.dev, a.ino) == (b.dev, b.ino)) {
            if same.iter().any(|l| all.has(l.item)) {
                t.disk += same[0].disk;
                if same.iter().filter(|l| goes.has(l.item)).count() >= same[0].names as usize {
                    let doubt = if same.iter().any(|l| l.unchecked) { same[0].disk } else { same[0].at_most };
                    (t.frees, t.maybe) = (t.frees + same[0].disk - doubt, t.maybe + doubt);
                }
            }
        }
        let elsewhere = self.with_names_elsewhere();
        pieces(&self.shared, |start, end, users| {
            if users.iter().any(|u| all.has(u.item)) {
                t.disk += end - start;
                t.maybe += if Self::keeper(users, &|i| goes.has(i) && !elsewhere.contains(&i)).is_some() { 0 } else { end - start };
            }
        });
        t
    }

    /// What each of these items gives back when what is in `goes` does (`without`). Data that
    /// several of them share is in `with_all` of each one.
    pub fn each(&self, items: &[Item], goes: &[Item]) -> Vec<Share> {
        let mut of_dir: Vec<Option<usize>> = vec![None; self.dirs.len()];
        let mut of_file = HashMap::new();
        for (n, i) in items.iter().enumerate() {
            match self.entry(*i).dir {
                NOT_A_DIR => drop(of_file.insert(*i, n)),
                d => of_dir[d as usize] = Some(n),
            }
        }
        for (n, d) in self.dirs.iter().enumerate().skip(1) {
            of_dir[n] = of_dir[n].or(of_dir[d.parent as usize]);
        }
        let of = |i: Item| of_file.get(&i).copied().or(of_dir[i.dir as usize]);
        let mut each = vec![Share::default(); items.len()];
        // `alone` if no one else has it.
        let mut add = |who: &mut dyn Iterator<Item = Item>, alone: bool, certain: u64, doubt: u64| {
            let who: HashSet<usize> = who.filter_map(of).collect();
            let alone = alone && who.len() == 1;
            for n in who {
                each[n].with_all += certain + doubt;
                if alone {
                    (each[n].frees, each[n].maybe) = (each[n].frees + certain, each[n].maybe + doubt);
                }
            }
        };
        let goes = self.reach(goes);
        for d in goes.dirs() {
            let own = &self.dirs[d as usize].own;
            add(&mut std::iter::once(Item { dir: d, at: NO_ENTRY }), true, own.frees, own.maybe);
        }
        for i in goes.files.iter().filter(|i| !goes.dirs[i.dir as usize] && !self.entry(**i).is_dir() && !self.entry(**i).has(flag::HARD_LINK)) {
            let (certain, doubt) = self.split(*i);
            add(&mut std::iter::once(*i), true, certain, doubt);
        }
        for same in self.links.chunk_by(|a, b| (a.dev, a.ino) == (b.dev, b.ino)) {
            if same.iter().filter(|l| goes.has(l.item)).count() >= same[0].names as usize {
                let doubt = if same.iter().any(|l| l.unchecked) { same[0].disk } else { same[0].at_most };
                add(&mut same.iter().map(|l| l.item), true, same[0].disk - doubt, doubt);
            }
        }
        let elsewhere = self.with_names_elsewhere();
        pieces(&self.shared, |start, end, users| {
            if users.iter().any(|u| goes.has(u.item)) && Self::keeper(users, &|i| goes.has(i) && !elsewhere.contains(&i)).is_none() {
                add(&mut users.iter().map(|u| u.item), users.iter().all(|u| goes.has(u.item) && !elsewhere.contains(&u.item)), 0, end - start);
            }
        });
        each
    }

    fn entry_mut(&mut self, i: Item) -> &mut Entry {
        let d = &self.dirs[i.dir as usize];
        &mut self.segments[d.segment as usize].entries[(d.first + i.at) as usize]
    }

    fn take_in(&mut self, gone: &[Item], seen: Seen) {
        let looked: HashSet<Item> = seen.files.iter().map(|(i, _)| *i).collect();
        let gone: HashSet<Item> = gone.iter().chain(seen.files.iter().filter(|(_, l)| l.is_none()).map(|(i, _)| i)).copied().collect();
        // As `st_blocks` counts it, shared data is in a file every time the file uses it.
        let mut uses: HashMap<Item, u64> = HashMap::new();
        for r in self.shared.iter().filter(|r| looked.contains(&r.item) || gone.contains(&r.item)) {
            *uses.entry(r.item).or_default() += r.end - r.start;
        }
        for i in looked.iter().chain(gone.difference(&looked)) {
            let e = *self.entry(*i);
            if !e.is_dir() && !e.has(flag::HARD_LINK | flag::GONE) {
                let (private, (certain, doubt), at_most) = (self.private(*i), self.split(*i), self.at_most(*i));
                let du = if e.has(flag::INLINE) { INLINE_BLOCK } else { private + uses.get(i).copied().unwrap_or(0) };
                self.dirs[i.dir as usize].own.take(&Totals { disk: private, apparent: e.apparent, du, at_most: at_most.min(private), frees: certain, maybe: doubt, ..Totals::default() });
            }
        }
        let mut folders = HashSet::new();
        for i in &gone {
            let e = self.entry_mut(*i);
            if !e.has(flag::GONE) {
                e.flags |= flag::GONE;
                folders.extend(e.is_dir().then_some(e.dir));
                self.dirs[i.dir as usize].own.items -= 1;
            }
        }
        self.forget(&folders, |i| looked.contains(i) || gone.contains(i));

        // One count for all names of a file, though they were looked at one after the other.
        let mut names: HashMap<(u64, u64), (u32, u32)> = HashMap::new();
        for l in seen.files.iter().filter_map(|(_, l)| l.as_ref()).filter(|l| !l.replaced()) {
            let (most, listed) = names.entry(l.id).or_default();
            (*most, *listed) = (l.names.max(*most), *listed + 1);
        }
        for (i, l) in seen.files.iter().filter_map(|(i, l)| Some((*i, l.as_ref()?))) {
            let (most, listed) = names.get(&l.id).copied().filter(|_| !l.replaced()).unwrap_or_default();
            if !self.dirs[i.dir as usize].gone {
                self.put(i, l, (most > 1 || listed > 1).then_some(most));
            }
        }
        for l in &mut self.links {
            l.names = names.get(&(l.dev, l.ino)).map_or(l.names, |n| n.0);
        }
        self.shared.extend(seen.shared.into_iter().filter(|r| !self.dirs[r.item.dir as usize].gone));
        for (d, now) in seen.folders {
            let d = &mut self.dirs[d as usize];
            if !d.gone {
                d.own.take(&itself(d.itself));
                d.own.add(&itself(now));
                d.itself = now;
            }
        }
    }

    /// Adds a file that was taken out. `names` are those of a file with several.
    fn put(&mut self, i: Item, l: &Look, names: Option<u32>) {
        let (own, mut flags) = (l.sizes.own, l.sizes.flags);
        if flags & flag::SHARED != 0 && own.disk > 0 {
            self.private.insert(i, own.disk);
        }
        if flags & flag::AT_MOST != 0 && own.at_most < l.sizes.disk {
            self.mixed.insert(i, own.at_most);
        }
        match names {
            Some(names) => {
                flags |= flag::HARD_LINK;
                self.links.push(Link::new(l.id, names, i, &l.sizes));
            }
            None => self.dirs[i.dir as usize].own.add(&own),
        }
        let e = self.entry_mut(i);
        (e.flags, e.disk, e.apparent, e.mtime) = (flags, l.sizes.disk, own.apparent, l.mtime);
    }

    /// Hard-linked files that lose names with these items, but not the last one.
    pub(crate) fn kept_by_a_name(&self, items: &[Item]) -> HashSet<(u64, u64)> {
        let goes = self.reach(items);
        let mut left: HashMap<(u64, u64), (u32, bool)> = HashMap::new();
        for l in &self.links {
            let (names, touched) = left.entry((l.dev, l.ino)).or_insert((l.names, false));
            if goes.has(l.item) {
                (*names, *touched) = (names.saturating_sub(1), true);
            }
        }
        left.into_iter().filter(|(_, (names, touched))| *names > 0 && *touched).map(|(id, _)| id).collect()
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

    /// Puts a fresh scan of one directory in place of what was known about it. `seen` is what
    /// `look::after_rescan` found.
    pub fn replace(&mut self, dir: u32, new: Tree, seen: Seen) {
        if self.dirs[dir as usize].gone {
            return;
        }
        let old: HashSet<u32> = self.entries(dir).iter().map(|e| e.dir).filter(|d| *d != NOT_A_DIR).collect();
        self.forget(&old, |i| i.dir == dir);
        self.young.retain(|i, _| i.dir != dir && !self.dirs[i.dir as usize].gone);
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
        for (i, mut d) in new.dirs.into_iter().enumerate() {
            d.segment += segments;
            if i == 0 {
                // Still the same folder in the same place, see `Base::way`.
                let old = &self.dirs[dir as usize];
                (d.parent, d.at, d.border, d.apart) = (old.parent, old.at, old.border, old.apart);
                self.dirs[dir as usize] = d;
            } else {
                d.parent = moved(d.parent);
                self.dirs.push(d);
            }
        }
        let place = |i: Item| Item { dir: moved(i.dir), ..i };
        // One can have been mounted since, with the number of another one that is not there any more.
        self.mounts.retain(|old| new.mounts.iter().all(|m| m.id != old.id));
        self.mounts.extend(new.mounts);
        self.links.extend(new.links.into_iter().map(|l| Link { item: place(l.item), ..l }));
        self.young.extend(new.young.into_iter().map(|(i, born)| (place(i), born)));
        self.mixed.extend(new.mixed.into_iter().map(|(i, size)| (place(i), size)));
        self.private.extend(new.private.into_iter().map(|(i, size)| (place(i), size)));
        self.shared.extend(new.shared.into_iter().map(|r| SharedRange { item: place(r.item), ..r }));
        self.take_in(&[], seen);
        self.settle();
    }

    /// Something in these items that is on another disk or shows elsewhere too, so a delete would
    /// leave it.
    pub(crate) fn apart_in(&self, items: &[Item]) -> Option<Item> {
        let all = self.reach_all(items);
        let skipped = |d: u32| self.children(d).find(|(_, e)| e.has(flag::SKIPPED)).map(|(i, _)| i);
        all.dirs().find_map(|d| if self.dirs[d as usize].apart { self.item_of(d) } else { skipped(d) })
    }

    /// A folder in these items that could not be read as a whole.
    pub(crate) fn unread_in(&self, items: &[Item]) -> Option<Item> {
        self.reach_all(items).dirs().find(|d| self.dirs[*d as usize].own.errors > 0).and_then(|d| self.item_of(d))
    }

    /// Forgets items that are `gone`, takes in what is `new`, and puts what another look found in
    /// place of what was known. Each `new` is a scan of this folder in which only what appeared
    /// was looked at.
    pub fn update(&mut self, gone: &[Item], new: Vec<(u32, Tree)>, seen: Seen) {
        for (dir, new) in new {
            self.graft(dir, new);
        }
        self.take_in(gone, seen);
        self.settle();
    }

    /// Lists what is in `new` next to what is in `dir` already.
    fn graft(&mut self, dir: u32, new: Tree) {
        let old = self.dirs[dir as usize];
        // What is in a folder is listed in one piece, so all of it is listed again.
        let entries = |segments: &[Segment], d: &Dir| {
            let s = &segments[d.segment as usize];
            let entries = s.entries[d.first as usize..][..d.len as usize].to_vec();
            let long = entries.last().map_or(0, |e| e.name_at as usize + e.name_len as usize);
            (entries, s.names[d.names_at as usize..][..long].to_vec())
        };
        let (mut all, mut names) = entries(&self.segments, &old);
        let (more, more_names) = entries(&new.segments, &new.dirs[ROOT as usize]);
        let before = names.len() as u32;
        let (dirs, first, segments) = (self.dirs.len() as u32, all.len() as u32, self.segments.len() as u32);
        let moved = |d: u32| match d {
            NOT_A_DIR => NOT_A_DIR,
            ROOT => dir,
            d => dirs + d - 1,
        };
        let place = |i: Item| Item { dir: moved(i.dir), at: if i.dir == ROOT { first + i.at } else { i.at } };
        all.extend(more.into_iter().map(|e| Entry { dir: moved(e.dir), name_at: before + e.name_at, ..e }));
        names.extend(more_names);
        for mut s in new.segments {
            s.entries.iter_mut().for_each(|e| e.dir = moved(e.dir));
            self.segments.push(s);
        }
        let top = new.dirs[ROOT as usize];
        for d in &new.dirs[1..] {
            let up = place(Item { dir: d.parent, at: d.at });
            self.dirs.push(Dir { parent: up.dir, at: up.at, segment: d.segment + segments, ..*d });
        }
        let d = &mut self.dirs[dir as usize];
        (d.segment, d.first, d.names_at, d.len) = (self.segments.len() as u32, 0, 0, all.len() as u32);
        self.segments.push(Segment { entries: all, names });
        d.own.add(&top.own);
        // The folder itself is in both.
        d.own.take(&itself(old.itself));
        d.itself = top.itself;
        self.links.extend(new.links.into_iter().map(|l| Link { item: place(l.item), ..l }));
        self.young.extend(new.young.into_iter().map(|(i, born)| (place(i), born)));
        self.mixed.extend(new.mixed.into_iter().map(|(i, size)| (place(i), size)));
        self.private.extend(new.private.into_iter().map(|(i, size)| (place(i), size)));
        self.shared.extend(new.shared.into_iter().map(|r| SharedRange { item: place(r.item), ..r }));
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
        let (mut places, mut elsewhere) = (Vec::new(), HashSet::new());

        self.links.sort_unstable_by_key(|l| (l.dev, l.ino, l.item));
        for same in self.links.chunk_by_mut(|a, b| (a.dev, a.ino) == (b.dev, b.ino)) {
            // A name added while the scan ran is in the later counts only.
            let names = same.iter().map(|l| l.names).max().unwrap_or(0);
            same.iter_mut().for_each(|l| l.names = names);
            let l = &same[0];
            let part = Totals { disk: l.disk, apparent: l.apparent, du: l.du, at_most: l.at_most, ..Totals::default() };
            places.clear();
            places.extend(same.iter().map(|l| l.item.dir));
            let doubt = if same.iter().any(|l| l.unchecked) { l.disk } else { l.at_most };
            let back = if same.len() < l.names as usize { Back::No } else { Back::Except(doubt) };
            elsewhere.extend(same.iter().filter(|_| same.len() < names as usize).map(|l| l.item));
            ledger.add(&places, &part, back);
        }

        self.shared.sort_unstable();
        self.solo.clear();
        pieces(&self.shared, |start, end, users| {
            let size = end - start;
            if users.iter().all(|u| u.item == users[0].item) {
                *self.solo.entry(users[0].item).or_default() += size;
            }
            places.clear();
            places.extend(users.iter().map(|u| u.item.dir));
            // `du` already counted every use of shared data with the file.
            let part = Totals { disk: size, at_most: if users[0].compressed { size } else { 0 }, ..Totals::default() };
            let kept = !elsewhere.is_empty() && users.iter().any(|u| elsewhere.contains(&u.item));
            ledger.add(&places, &part, if kept { Back::No } else { Back::Except(size) });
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

/// Finds items by their whole path. Each folder on the way is read once, however many are asked for.
pub(crate) struct Paths<'a> {
    tree: &'a Tree,
    names: HashMap<u32, HashMap<&'a OsStr, Item>>,
}

impl<'a> Paths<'a> {
    pub fn new(tree: &'a Tree) -> Self {
        Self { tree, names: HashMap::new() }
    }

    fn in_folder(&mut self, dir: u32, name: &OsStr) -> Option<Item> {
        let all = || self.tree.children(dir).map(|(i, _)| (self.tree.name(i), i)).collect();
        self.names.entry(dir).or_insert_with(all).get(name).copied()
    }

    /// What is listed there.
    pub fn listed(&mut self, path: &Path) -> Option<Item> {
        let (mut dir, mut found) = (ROOT, None);
        for name in path.strip_prefix(&self.tree.root).ok()? {
            let i = Some(dir).filter(|d| *d != NOT_A_DIR).and_then(|dir| self.in_folder(dir, name))?;
            (dir, found) = (self.tree.entry(i).dir, Some(i));
        }
        found
    }

    /// Where something that appeared belongs: the last folder on the way that is listed, and the
    /// first name that is not. What is in `gone` does not count as listed. `None` for what is not
    /// in the scan, or listed already.
    pub fn place_for(&mut self, path: &Path, gone: &HashSet<Item>) -> Option<(u32, OsString)> {
        let mut dir = ROOT;
        for name in path.strip_prefix(&self.tree.root).ok()? {
            match self.in_folder(dir, name).filter(|i| !gone.contains(i)) {
                None => return Some((dir, name.to_owned())),
                Some(i) if self.tree.entry(i).is_dir() => dir = self.tree.entry(i).dir,
                Some(_) => return None,
            }
        }
        None
    }
}

/// What a folder adds to its totals by itself (`Dir::itself`).
fn itself((disk, apparent): (u64, u64)) -> Totals {
    Totals { disk, frees: disk, du: disk, apparent, ..Totals::default() }
}

/// Cuts shared data into pieces that each have one set of users, and says from where to where
/// each piece is.
fn pieces(shared: &[SharedRange], mut piece: impl FnMut(u64, u64, &[SharedRange])) {
    runs(shared, |run, same| cut(&shared[run], same, &mut piece));
}

/// Finds ranges that overlap each other, or all uses of one piece of compressed data. Says
/// where they are, and whether they all are one piece.
fn runs(shared: &[SharedRange], mut run: impl FnMut(std::ops::Range<usize>, bool)) {
    let mut from = 0;
    while let Some(first) = shared.get(from) {
        let (mut to, mut end, mut same) = (from + 1, first.end, true);
        while let Some(r) = shared.get(to) {
            let joined = if first.compressed { r.start == first.start } else { r.start < end };
            if (r.fs, r.compressed) != (first.fs, first.compressed) || !joined {
                break;
            }
            same &= first.compressed || (r.start, r.end) == (first.start, first.end);
            end = end.max(r.end);
            to += 1;
        }
        run(from..to, same);
        from = to;
    }
}

fn cut(run: &[SharedRange], same: bool, mut piece: impl FnMut(u64, u64, &[SharedRange])) {
    if same {
        // Uses of compressed data are in the order of their length.
        return piece(run[0].start, run[run.len() - 1].end, run);
    }
    let mut cuts: Vec<u64> = run.iter().flat_map(|r| [r.start, r.end]).collect();
    cuts.sort_unstable();
    cuts.dedup();
    let mut waiting = run.iter().peekable();
    let mut active: Vec<SharedRange> = Vec::new();
    for cut in cuts.windows(2) {
        active.retain(|r| r.end > cut[0]);
        while let Some(r) = waiting.next_if(|r| r.start <= cut[0]) {
            active.push(*r);
        }
        piece(cut[0], cut[1], &active);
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
        let mut t = Tree { root: PathBuf::new(), segments: vec![], dirs, links, shared, mixed: HashMap::new(), private: HashMap::new(), solo: HashMap::new(), young: HashMap::new(), mounts: vec![] };
        t.settle();
        t
    }
    fn range(start: u64, end: u64, dir: u32) -> SharedRange {
        SharedRange { fs: 0, start, end, item: Item { dir, at: 0 }, compressed: false, at: 0, to_end: false }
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

    /// A name made while the scan ran: the first count is 2, the next one 3.
    #[test]
    fn all_names_of_a_file_have_one_count() {
        let e = Entry { apparent: 9, disk: 10, ino: 7, name_at: 0, dir: NOT_A_DIR, mtime: 0, name_len: 1, flags: flag::HARD_LINK };
        for counts in [[2, 3], [3, 2]] {
            let mut t = tree(vec![], vec![]);
            t.segments = vec![Segment { entries: vec![e], names: b"x".to_vec() }];
            (t.dirs[1].len, t.dirs[2].len) = (1, 1);
            t.links = vec![link(1, counts[0]), link(2, counts[1])];
            t.settle();
            let both = [1, 2].map(|dir| Item { dir, at: 0 });
            assert_eq!((t.together(&both).frees, t.total().frees), (0, 0), "a third name keeps it");
            assert!(t.kept_by_a_name(&both).contains(&(1, 7)), "so its last name must not go");
        }
    }

    /// ZFS and overlays give right sizes and do not say what is shared, so a file there is
    /// in doubt without being "at most".
    #[test]
    fn removing_a_file_of_unknown_sharing_keeps_the_totals() {
        let mut t = tree(vec![], vec![]);
        let e = Entry { apparent: 9, disk: 10, ino: 5, name_at: 0, dir: NOT_A_DIR, mtime: 0, name_len: 1, flags: flag::UNCHECKED };
        t.segments = vec![Segment { entries: vec![e, e], names: b"x".to_vec() }];
        (t.dirs[1].len, t.dirs[1].own) = (2, Totals { disk: 20, maybe: 20, apparent: 18, du: 20, items: 2, ..Totals::default() });
        t.update(&[Item { dir: 1, at: 0 }], Vec::new(), Seen::default());
        assert_eq!(*t.total(), Totals { disk: 10, maybe: 10, apparent: 9, du: 10, items: 1, ..Totals::default() });
    }

    /// Folders of ext4 and XFS take space, which changes with what is in them.
    #[test]
    fn a_folder_that_shrinks_gives_less_back() {
        let mut t = tree(vec![], vec![]);
        let size = |disk| Totals { disk, frees: disk, du: disk, apparent: disk, ..Totals::default() };
        (t.dirs[1].own, t.dirs[1].itself) = (size(9000), (8000, 8000));
        for now in [4000, 6000] {
            t.update(&[], Vec::new(), Seen { folders: vec![(1, (now, now))], ..Seen::default() });
            assert_eq!(*t.total(), size(1000 + now));
        }
    }
}
