//! What the kernel says about a file now. The scan, the question before a delete and the
//! delete itself all look through here.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io;
use std::ops::Range;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::mounts::{Knows, Mount, Mounts};
use crate::scan::Progress;
use crate::sys::{self, ExtentMap, Removable};
use crate::tree::{Entry, INLINE_BLOCK, Item, Last, NO_ENTRY, Promises, ROOT, SharedRange, Totals, Tree, distinct, flag};

/// How much one file occupies.
#[derive(Clone, Copy, Default)]
pub(crate) struct Sizes {
    /// Those of `tree::flag` that follow from the sizes.
    pub flags: u16,
    /// Its data, each piece once.
    pub disk: u64,
    /// What it adds to its folder: all but the data that other files use.
    pub own: Totals,
}

impl Sizes {
    /// `place` is asked where the data is if the filesystem can tell.
    pub fn of(st: &libc::statx, mount: &Mount, place: impl FnOnce() -> io::Result<Placed>) -> Self {
        let blocks = st.stx_blocks * 512;
        let mut own = Totals { disk: blocks, du: blocks, apparent: st.stx_size, ..Totals::default() };
        let (mut flags, mut disk) = (0, blocks);
        let knows = mount.knows();
        if st.stx_mode as u32 & libc::S_IFMT != libc::S_IFREG {
            flags = flag::SPECIAL;
        } else if blocks > 0 && knows == Knows::Places {
            match place() {
                Ok(p) => {
                    if p.shared > 0 {
                        flags = flag::SHARED;
                        own.disk = blocks.saturating_sub(p.shared);
                    } else if p.inline && blocks == INLINE_BLOCK {
                        flags = flag::INLINE;
                        own.disk = blocks.min(st.stx_size);
                    }
                    disk = own.disk + p.distinct;
                    own.at_most = p.compressed.min(own.disk);
                    flags |= if p.compressed > 0 || p.shared_compressed { flag::AT_MOST } else { 0 };
                }
                Err(_) => {
                    flags = flag::AT_MOST | flag::UNCHECKED;
                    own.at_most = blocks;
                }
            }
        } else if blocks > 0 && knows == Knows::Limits {
            flags = flag::AT_MOST | flag::UNCHECKED;
            own.at_most = blocks;
        } else if knows == Knows::Sizes {
            flags = flag::UNCHECKED;
        }
        own.maybe = if flags & flag::UNCHECKED != 0 { own.disk } else { own.at_most };
        own.frees = own.disk - own.maybe;
        Self { flags, disk, own }
    }

    /// Data of a file that is open in a program stays until that program closes it.
    fn open(&mut self, in_use: Option<bool>) {
        self.flags |= match in_use {
            Some(false) => return,
            Some(true) => flag::OPEN,
            None => flag::UNCHECKED,
        };
        (self.own.frees, self.own.maybe) = (0, self.own.disk);
    }
}

/// Where the data of a file is.
#[derive(Default)]
pub(crate) struct Placed {
    /// Every use of shared data, as `st_blocks` counts it.
    shared: u64,
    /// The same with each piece once: a file can use its own data twice.
    distinct: u64,
    shared_compressed: bool,
    /// Compressed data nobody else uses.
    compressed: u64,
    inline: bool,
}

impl Placed {
    /// Small enough to be stored in btrfs's own tables.
    pub fn inline() -> Self {
        Self { inline: true, ..Self::default() }
    }
}

/// Asks the filesystem where a file's data is, and adds the shared parts to `shared`.
/// `written` as in `ExtentMap::each`.
pub(crate) fn locate(map: &mut ExtentMap, file: &OwnedFd, written: bool, fs: u32, item: Item, size: u64, shared: &mut Vec<SharedRange>) -> io::Result<Placed> {
    let mut p = Placed::default();
    let before = shared.len();
    let read = map.each(file, written, |x| {
        p.inline |= x.inline();
        if x.shared() && !x.inline() {
            p.shared += x.length;
            p.shared_compressed |= x.encoded();
            shared.push(SharedRange::new(fs, x, item, size));
        } else if x.encoded() {
            p.compressed += x.length;
        }
    });
    if read.is_err() {
        shared.truncate(before);
    }
    p.distinct = distinct(&mut shared[before..]);
    read.map(|()| p)
}

/// One file, looked at again.
#[derive(Clone, Copy)]
pub(crate) struct Look {
    pub id: (u64, u64),
    pub names: u32,
    pub mtime: u32,
    pub sizes: Sizes,
}

impl Look {
    /// Looks at an open folder's file. `st` is what was found under the name. A file that stays
    /// (`keeps`) is written to disk first, one that goes only if it shares data: `shares` if
    /// that was so before. Whether a program has it open matters for one that goes.
    pub fn at(eye: &mut Eye, st: &libc::statx, mount: &Mount, file: io::Result<OwnedFd>, keeps: bool, shares: bool, item: Item) -> Self {
        let mut sizes = Sizes::of(st, mount, || {
            let (file, before) = (file.as_ref().map_err(|e| e.kind())?, eye.shared.len());
            let written = keeps || shares;
            let placed = locate(&mut eye.map, file, written, mount.filesystem(), item, st.stx_size, &mut eye.shared)?;
            if written || placed.shared == 0 {
                return Ok(placed);
            }
            // New data shows at the old, shared place until it is written to disk.
            eye.shared.truncate(before);
            locate(&mut eye.map, file, true, mount.filesystem(), item, st.stx_size, &mut eye.shared)
        });
        if !keeps && sizes.flags & flag::SPECIAL == 0 && st.stx_blocks > 0 {
            sizes.open(file.ok().and_then(|f| sys::in_use(&f)));
        }
        Self { id: (sys::device(st), st.stx_ino), names: st.stx_nlink, mtime: sys::modified(st), sizes }
    }

    /// Another file that has the name now. A delete leaves it alone, so it frees nothing.
    fn replaced_by(st: &libc::statx) -> Self {
        let disk = st.stx_blocks * 512;
        let own = Totals { disk, du: disk, apparent: st.stx_size, ..Totals::default() };
        Self { id: (sys::device(st), st.stx_ino), names: 1, mtime: sys::modified(st), sizes: Sizes { flags: flag::REPLACED, disk, own } }
    }

    pub fn replaced(&self) -> bool {
        self.sizes.flags & flag::REPLACED != 0
    }
}

/// What looking needs again and again.
#[derive(Default)]
pub(crate) struct Eye {
    pub map: ExtentMap,
    /// Shared parts of the files looked at.
    pub shared: Vec<SharedRange>,
}

/// Opens folders of a scan again by their path, never through a symlink.
pub(crate) struct Folders<'a> {
    tree: &'a Tree,
    top: Option<OwnedFd>,
    /// Files next to each other are looked at one after the other.
    last: Option<(u32, OwnedFd)>,
}

/// What is there under the name of a scanned file.
pub(crate) enum There<'a> {
    Nothing,
    Another(libc::statx),
    Same(&'a OwnedFd, CString, libc::statx),
}

impl<'a> Folders<'a> {
    pub fn new(tree: &'a Tree) -> Self {
        Self { tree, top: None, last: None }
    }

    fn open(&mut self, dir: u32) -> io::Result<&OwnedFd> {
        if self.last.as_ref().is_none_or(|(d, _)| *d != dir) {
            if self.top.is_none() {
                self.top = Some(sys::walk_path(&self.tree.root)?);
            }
            let top = self.top.as_ref().expect("just opened").try_clone()?;
            self.last = Some((dir, sys::walk(top, self.tree.dir_path(dir).iter())?));
        }
        Ok(&self.last.as_ref().expect("just opened").1)
    }

    /// What a folder occupies by itself, if it still is where it was.
    fn itself(&mut self, dir: u32) -> Option<(u64, u64)> {
        let was = &self.tree.dirs[dir as usize];
        let st = sys::statx(self.open(dir).ok()?.as_raw_fd(), c"", libc::AT_EMPTY_PATH).ok()?;
        ((sys::device(&st), st.stx_ino) == (was.dev, was.ino)).then_some((st.stx_blocks * 512, st.stx_size))
    }

    /// What cannot be taken out of a folder: what the scan could not enter, all of it if the
    /// folder is not to be changed, and the files of others in one like `/tmp`.
    fn locked(&mut self, dir: u32) -> Vec<Item> {
        let tree = self.tree;
        let Ok(folder) = self.open(dir) else { return Vec::new() };
        let from = sys::removable(folder);
        let others = |i: Item| CString::new(tree.name(i).as_bytes()).is_ok_and(|name| sys::statx(folder.as_raw_fd(), &name, libc::AT_SYMLINK_NOFOLLOW).is_ok_and(|st| !sys::is_own(&st)));
        let stays = |i: Item, e: &Entry| from == Removable::None || e.has(flag::SKIPPED | flag::UNREADABLE) || from == Removable::Own && others(i);
        tree.children(dir).filter(|(i, e)| stays(*i, e)).map(|(i, _)| i).collect()
    }

    /// A folder that cannot be reached or read keeps everything below it.
    fn is_shut(&mut self, dir: u32) -> bool {
        self.open(dir).map_or_else(|e| !is_gone(&e), |folder| !sys::is_readable(folder))
    }

    /// `Err` if nobody can say.
    pub fn file(&mut self, item: Item) -> io::Result<There<'_>> {
        let tree = self.tree;
        let folder = match self.open(item.dir) {
            Err(e) if is_gone(&e) => return Ok(There::Nothing),
            other => other?,
        };
        let name = CString::new(tree.name(item).as_bytes())?;
        match sys::statx(folder.as_raw_fd(), &name, libc::AT_SYMLINK_NOFOLLOW) {
            Err(e) if is_gone(&e) => Ok(There::Nothing),
            Err(e) => Err(e),
            // Something mounted over it hides the file, which is still there.
            Ok(st) if sys::device(&st) != tree.identity(item).0 => Err(io::ErrorKind::Unsupported.into()),
            Ok(st) if tree.is(item, sys::identity(&st), sys::born(&st)) => Ok(There::Same(folder, name, st)),
            Ok(st) => Ok(There::Another(st)),
        }
    }
}

fn is_gone(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP))
}

/// What a new look at some files found. `Tree::update` puts it in place of what was known.
#[derive(Default)]
pub struct Seen {
    /// `None` for a file that is not there any more.
    pub(crate) files: Vec<(Item, Option<Look>)>,
    /// What folders occupy by themselves, as in `Dir::itself`. It changes with what is in them.
    pub(crate) folders: Vec<(u32, (u64, u64))>,
    pub(crate) shared: Vec<SharedRange>,
    /// What was to go and cannot be removed.
    pub(crate) locked: HashSet<Item>,
    /// Folders that cannot be reached or read.
    pub(crate) shut: HashSet<u32>,
}

/// Files looked at by one thread before it asks for more.
const PART: usize = 256;

fn look_at(tree: &Tree, mut items: Vec<Item>, dirs: impl IntoIterator<Item = u32>, keeps: bool, threads: usize, progress: &Progress) -> Seen {
    items.extend(dirs.into_iter().map(|dir| Item { dir, at: NO_ENTRY }));
    items.sort_unstable();
    items.dedup();
    let mounts = Mounts::read(&tree.root, false);
    let (next, all) = (AtomicUsize::new(0), Mutex::new(Seen::default()));
    // One thread has a file open under one name while another one asks who has it open. Files
    // with several names are therefore looked at one after the other, those with equal ends of
    // their numbers.
    let turns = [const { Mutex::new(()) }; 64];
    let work = || {
        let (mut eye, mut folders, mut files, mut sizes) = (Eye::default(), Folders::new(tree), Vec::new(), Vec::new());
        let (mut locked, mut shut) = (Vec::new(), Vec::new());
        while let Some(part) = items.chunks(PART).nth(next.fetch_add(1, Ordering::Relaxed)) {
            if progress.stop.load(Ordering::Relaxed) {
                break;
            }
            for item in part {
                if item.at == NO_ENTRY {
                    sizes.extend(folders.itself(item.dir).map(|now| (item.dir, now)));
                    if !keeps {
                        locked.extend(folders.locked(item.dir));
                        shut.extend(folders.is_shut(item.dir).then_some(item.dir));
                    }
                    continue;
                }
                // What cannot be looked at cannot be deleted either, and stays as it was.
                let found = match folders.file(*item) {
                    Ok(There::Nothing) => None,
                    Ok(There::Another(st)) => Some(Look::replaced_by(&st)),
                    Ok(There::Same(folder, name, st)) => {
                        locked.extend(sys::is_fixed(&st).then_some(*item));
                        let Some(mount) = mounts.index(st.stx_mnt_id) else {
                            locked.push(*item);
                            continue;
                        };
                        let _turn = (st.stx_nlink > 1).then(|| turns[st.stx_ino as usize % turns.len()].lock());
                        let shares = tree.entry(*item).has(flag::SHARED);
                        Some(Look::at(&mut eye, &st, &mounts.list[mount as usize], open(folder, &name, &st), keeps, shares, *item))
                    }
                    Err(_) => {
                        locked.push(*item);
                        continue;
                    }
                };
                files.push((*item, found));
            }
            progress.items.fetch_add(part.len() as u64, Ordering::Relaxed);
        }
        let mut all = all.lock().unwrap_or_else(|e| e.into_inner());
        all.files.extend(files);
        all.folders.extend(sizes);
        all.locked.extend(locked);
        all.shut.extend(shut);
        all.shared.extend(eye.shared);
    };
    std::thread::scope(|s| {
        for _ in 1..threads.min(items.len().div_ceil(PART)) {
            s.spawn(work);
        }
        work();
    });
    all.into_inner().unwrap_or_else(|e| e.into_inner())
}

/// Opens a file only if there is something to ask.
pub(crate) fn open(folder: &OwnedFd, name: &CStr, st: &libc::statx) -> io::Result<OwnedFd> {
    if st.stx_mode as u32 & libc::S_IFMT != libc::S_IFREG || st.stx_blocks == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    sys::open_file(folder.as_raw_fd(), name)
}

/// Looks again at all files a delete of these items takes, and at every other one that shares
/// data or an inode with them.
pub fn before_delete(tree: &Tree, items: &[Item], threads: usize, progress: &Progress) -> Seen {
    let goes = tree.reach(items);
    let mut seen = look_at(tree, tree.files_in(&goes), goes.dirs().chain(items.iter().map(|i| i.dir)), false, threads, progress);
    if !seen.shut.is_empty() {
        let shut: HashSet<u32> = goes.dirs().filter(|d| seen.shut.contains(d)).collect();
        let below = tree.below(|d| shut.contains(&d));
        seen.locked.extend((0..).zip(below).filter(|(_, stays)| *stays).flat_map(|(d, _)| tree.children(d).map(|(i, _)| i)));
    }
    seen.locked.retain(|i| goes.has(*i));
    let numbers = seen.files.iter().filter_map(|(_, l)| l.filter(|l| l.names > 1).map(|l| (l.id, l.names))).collect();
    let others = tree.around(&|i| goes.has(i), &seen.shared, numbers);
    let more = look_at(tree, others, [], true, threads, progress);
    seen.files.extend(more.files);
    seen.shared.extend(more.shared);
    seen
}

/// Looks again at what shares data or an inode with items that are gone from where they were, or
/// came there. Both as in `Tree::update`.
pub fn after_change(tree: &Tree, gone: &[Item], new: &[(u32, Tree)], threads: usize) -> Seen {
    let left: HashSet<u32> = gone.iter().map(|i| i.dir).collect();
    let gone = tree.reach_all(gone);
    let trees = || new.iter().map(|(_, new)| new);
    let shared: Vec<SharedRange> = trees().flat_map(|t| &t.shared).map(|r| SharedRange { item: Item { dir: ROOT, at: NO_ENTRY }, ..*r }).collect();
    let numbers = trees().flat_map(|t| &t.links).map(|l| ((l.dev, l.ino), l.names)).collect();
    look_at(tree, tree.around(&|i| i.at == NO_ENTRY || gone.has(i), &shared, numbers), left, true, threads, &Progress::default())
}

/// Looks again at what shares data or an inode with a folder, as it was and as it is in `new`.
pub fn after_rescan(tree: &Tree, dir: u32, new: &Tree, threads: usize, progress: &Progress) -> Seen {
    if dir == ROOT {
        return Seen::default();
    }
    let inside = tree.below(|d| d == dir);
    let shared: Vec<SharedRange> = new.shared.iter().map(|r| SharedRange { item: Item { dir, at: NO_ENTRY }, ..*r }).collect();
    let numbers = new.links.iter().map(|l| ((l.dev, l.ino), l.names)).collect();
    let mut others = tree.around(&|i| inside[i.dir as usize], &shared, numbers);
    others.extend(tree.may_share(&inside, &shared));
    look_at(tree, others, [], true, threads, progress)
}

/// The files that the question said will keep data, looked at right before a file with that
/// data is removed.
pub(crate) struct Keepers<'a> {
    promises: Promises,
    files: Files<'a>,
}

struct Files<'a> {
    folders: Folders<'a>,
    map: ExtentMap,
    known: HashMap<Item, Keeper>,
    /// Files whose listed names are deleted while others, out of reach, keep them. They are
    /// asked through here.
    held: HashMap<(u64, u64), OwnedFd>,
    /// Pieces in `known`.
    pieces: usize,
    /// Those that were there for the file that goes next: when they had last changed, and when
    /// they were looked at.
    counted_on: HashMap<Item, (i128, i128)>,
}

struct Keeper {
    changed: i128,
    looked: i128,
    has: Places,
}

/// Where a file that keeps data is asked, for one file that goes.
enum Ask {
    /// In `Files::known`.
    Known,
    /// It changes all the time and is in many pieces, of which few matter: on the disk. With
    /// its size.
    Disk(OwnedFd, u64),
}

/// Every piece of data of one file.
#[derive(Default)]
struct Places {
    /// From where to where on the disk, in order and never touching each other.
    plain: Vec<(u64, u64)>,
    compressed: Vec<SharedRange>,
}

impl Places {
    /// `None` if the file cannot be asked.
    fn of(map: &mut ExtentMap, file: &OwnedFd, item: Item, size: u64) -> Option<Self> {
        Self::of_part(map, file, true, 0..u64::MAX, item, size)
    }

    fn of_part(map: &mut ExtentMap, file: &OwnedFd, written: bool, part: Range<u64>, item: Item, size: u64) -> Option<Self> {
        let mut all = Vec::new();
        map.each_in(file, written, part, |x| all.extend(x.placed().then(|| SharedRange::new(0, x, item, size)))).ok()?;
        Some(Self::new(all))
    }

    fn len(&self) -> usize {
        self.plain.len() + self.compressed.len() + 1
    }

    fn new(mut all: Vec<SharedRange>) -> Self {
        all.sort_unstable();
        let mut places = Self::default();
        for r in all {
            match places.plain.last_mut() {
                _ if r.compressed => places.compressed.push(r),
                Some((_, end)) if r.start <= *end => *end = r.end.max(*end),
                _ => places.plain.push((r.start, r.end)),
            }
        }
        places
    }

    /// Takes away from `rest` what is here.
    fn cover(&self, rest: &mut Vec<(u64, u64)>) {
        let mut left = Vec::new();
        for (mut start, end) in rest.drain(..) {
            for (from, to) in &self.plain[self.plain.partition_point(|p| p.1 <= start)..] {
                if *from >= end {
                    break;
                }
                left.extend((*from > start).then_some((start, *from)));
                start = start.max(*to);
            }
            left.extend((start < end).then_some((start, end)));
        }
        *rest = left;
    }

    fn uses(&self, compressed: &SharedRange) -> &[SharedRange] {
        let from = self.compressed.partition_point(|r| r.start < compressed.start);
        let to = self.compressed.partition_point(|r| r.start <= compressed.start);
        &self.compressed[from..to]
    }
}

/// Pieces remembered of files that keep data, before they are forgotten.
const REMEMBERED: usize = 1 << 20;
/// A file changed again this soon can still have the same time of change. Linux takes that time
/// from a clock that moves every 1 to 10 ms.
const TICK: i128 = 20_000_000;

impl Files<'_> {
    /// A file that was to stay, as it is now, if it is still there. `needed` says whether it
    /// has to be opened, too.
    fn find(&mut self, item: Item, needed: impl FnOnce(&libc::statx) -> bool) -> Option<(libc::statx, Option<OwnedFd>)> {
        let (dev, ino, _) = self.folders.tree.identity(item);
        if let Some(file) = self.held.get(&(dev, ino)) {
            let st = sys::statx(file.as_raw_fd(), c"", libc::AT_EMPTY_PATH).ok().filter(|st| st.stx_nlink > 0)?;
            let file = if needed(&st) { Some(file.try_clone().ok()?) } else { None };
            return Some((st, file));
        }
        let There::Same(folder, name, st) = self.folders.file(item).ok()? else { return None };
        let file = if needed(&st) { Some(sys::open_file(folder.as_raw_fd(), &name).ok()?) } else { None };
        Some((st, file))
    }

    /// Prepares a file that was to stay for questions about `pieces` pieces of its data.
    fn ask(&mut self, item: Item, pieces: usize) -> Option<Ask> {
        let known = self.known.get(&item).map(|k| (k.changed, k.looked, k.has.len()));
        let same = |st: &libc::statx| known.is_some_and(|(before, looked, _)| before == sys::changed(st) && before + TICK < looked);
        let now = sys::now();
        let (st, file) = self.find(item, |st| !same(st))?;
        let looked = if file.is_some() { now } else { known.map_or(now, |k| k.1) };
        self.counted_on.insert(item, (sys::changed(&st), looked));
        let Some(file) = file else { return Some(Ask::Known) };
        // Reading all of it takes longer than asking for each piece.
        if known.is_some_and(|(.., long)| long > pieces.saturating_mul(16)) {
            Places::of_part(&mut self.map, &file, true, 0..4096, item, st.stx_size)?;
            return Some(Ask::Disk(file, st.stx_size));
        }
        self.read(item, &file).then_some(Ask::Known)
    }

    fn read(&mut self, item: Item, file: &OwnedFd) -> bool {
        let looked = sys::now();
        let has = sys::statx(file.as_raw_fd(), c"", libc::AT_EMPTY_PATH).ok().and_then(|st| Some((sys::changed(&st), Places::of(&mut self.map, file, item, st.stx_size)?)));
        let Some((changed, has)) = has else { return false };
        self.pieces += has.len();
        self.pieces -= self.known.insert(item, Keeper { changed, looked, has }).map_or(0, |k| k.has.len());
        true
    }

    /// Takes away from `rest` what a file still has of a piece. `had` is where it was.
    fn cover(&mut self, ask: &mut Ask, had: &SharedRange, rest: &mut Vec<(u64, u64)>) {
        if let Ask::Disk(file, size) = ask {
            for (from, to) in rest.clone() {
                let at = had.at as u64 * 4096 + from.saturating_sub(had.start);
                if let Some(has) = Places::of_part(&mut self.map, file, false, at..at + (to - from), had.item, *size) {
                    has.cover(rest);
                }
            }
            if rest.is_empty() || !self.read(had.item, file) {
                return;
            }
            *ask = Ask::Known;
        }
        self.known[&had.item].has.cover(rest);
    }

    /// Does a file that was to stay have all that `goes` has of one compressed piece?
    fn has_all_of(&mut self, ask: &mut Ask, had: &SharedRange, goes: &SharedRange) -> bool {
        let enough = |has: &Places| has.uses(goes).iter().any(|r| r.has_all_of(goes));
        if let Ask::Disk(file, size) = ask {
            let at = had.at as u64 * 4096;
            if Places::of_part(&mut self.map, file, false, at..at + (had.end - had.start), had.item, *size).is_some_and(|has| enough(&has)) {
                return true;
            }
            if !self.read(had.item, file) {
                return false;
            }
            *ask = Ask::Known;
        }
        enough(&self.known[&had.item].has)
    }
}

impl<'a> Keepers<'a> {
    pub fn new(tree: &'a Tree, promises: Promises) -> Self {
        let files = Files { folders: Folders::new(tree), map: ExtentMap::default(), known: HashMap::new(), held: HashMap::new(), pieces: 0, counted_on: HashMap::new() };
        Self { promises, files }
    }

    /// To be called before a name of a file goes that has others.
    pub fn hold(&mut self, item: Item, folder: &OwnedFd, name: &CStr) {
        let (dev, ino, _) = self.files.folders.tree.identity(item);
        if self.promises.leaves(item)
            && !self.files.held.contains_key(&(dev, ino))
            && let Ok(file) = sys::open_file(folder.as_raw_fd(), name)
        {
            self.files.held.insert((dev, ino), file);
        }
    }

    /// Notes that a name went. `marked` is what the filesystem called shared until then, `open`
    /// whether a program has the file open. Returns how much of that may come back, because no
    /// listed file uses it any more, and how much does when programs close their files.
    pub fn went(&mut self, item: Item, marked: &[SharedRange], mount: &Mount, open: bool) -> (u64, u64) {
        // btrfs takes the mark off with the other user, XFS some time later.
        let at_once = mount.fstype == "btrfs";
        let last = self.promises.went(item, open);
        if last.is_empty() || marked.is_empty() {
            return (0, 0);
        }
        let marked = Places::new(marked.to_vec());
        let still = |piece: &SharedRange| {
            let mut rest = vec![(piece.start, piece.end)];
            marked.cover(&mut rest);
            let all = piece.end - piece.start;
            match piece.compressed {
                true => if marked.uses(piece).is_empty() { 0 } else { all },
                false => all - rest.iter().map(|(from, to)| to - from).sum::<u64>(),
            }
        };
        let sum = |which: &dyn Fn(&Last) -> bool| last.iter().filter(|l| which(l)).map(|l| still(&l.range)).sum();
        (sum(&|l| !l.open && (l.twice || !at_once)), sum(&|l| l.open))
    }

    /// Would data go with the last name of this file that was said to stay? With `again` only
    /// the data is looked at that these files were to keep.
    pub fn lose_with(&mut self, item: Item, again: Option<&HashSet<Item>>) -> bool {
        let (promises, files) = (&self.promises, &mut self.files);
        files.counted_on.retain(|i, _| again.is_some_and(|again| !again.contains(i)));
        if files.pieces > REMEMBERED {
            (files.known, files.pieces) = (HashMap::new(), 0);
        }
        // Each keeper is opened once for this file, however many pieces it keeps.
        let mut asked: HashMap<Item, Option<Ask>> = HashMap::new();
        // How much each one was to keep, and how much of that nobody has any more.
        let mut kept: HashMap<Item, (u64, u64)> = HashMap::new();
        let pieces = promises.pieces_of(item);
        for (piece, uses, keepers) in promises.of(files.folders.tree, item) {
            if again.is_some_and(|again| !keepers.clone().any(|k| again.contains(&k.item))) {
                continue;
            }
            let mut rest = vec![(piece.start, piece.end)];
            // Another file may use another part of a compressed piece.
            let mut uses: Vec<&SharedRange> = if piece.compressed { uses.collect() } else { Vec::new() };
            // The first one that is still there answers for this piece.
            let mut keeper = None;
            for k in keepers {
                let Some(ask) = asked.entry(k.item).or_insert_with(|| files.ask(k.item, pieces)) else { continue };
                keeper = keeper.or(Some(k.item));
                if piece.compressed {
                    uses.retain(|u| !files.has_all_of(ask, k, u));
                    if uses.is_empty() {
                        rest.clear();
                    }
                } else {
                    files.cover(ask, k, &mut rest);
                }
                if rest.is_empty() {
                    break;
                }
            }
            let Some(keeper) = keeper else { return true };
            let (stays, lost) = kept.entry(keeper).or_default();
            (*stays, *lost) = (*stays + piece.end - piece.start, *lost + rest.iter().map(|(from, to)| to - from).sum::<u64>());
        }
        // The disk of a running machine changes all the time. A copy of it can still go, with
        // less than a thousandth of old data that only the copy had.
        kept.values().any(|(stays, lost)| *lost > stays / 1024)
    }

    /// The files counted on in `lose_with` that are gone or changed since, or may have.
    pub fn changed(&mut self) -> HashSet<Item> {
        let files = &mut self.files;
        let counted_on: Vec<_> = files.counted_on.iter().map(|(i, c)| (*i, *c)).collect();
        let mut same = |(item, (changed, looked)): &(Item, (i128, i128))| changed + TICK < *looked && files.find(*item, |_| false).is_some_and(|(st, _)| sys::changed(&st) == *changed);
        counted_on.iter().filter(|c| !same(c)).map(|c| c.0).collect()
    }
}

/// Numbers of hard-linked files and how many names each of them has.
pub(crate) type Numbers = HashMap<(u64, u64), u32>;

/// Files among `wanted` that are not listed with all their names in `found`.
pub(crate) fn incomplete(wanted: &Numbers, found: &HashMap<(u64, u64), u32>) -> HashSet<(u64, u64)> {
    wanted.iter().filter(|(id, names)| found.get(id).copied().unwrap_or(0) < **names).map(|(id, _)| *id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_may_be_open_is_no_certain_return() {
        let own = Totals { disk: 9, frees: 9, ..Totals::default() };
        for (in_use, sign, frees, maybe) in [(Some(false), 0, 9, 0), (Some(true), flag::OPEN, 0, 9), (None, flag::UNCHECKED, 0, 9)] {
            let mut sizes = Sizes { flags: 0, disk: 9, own };
            sizes.open(in_use);
            assert_eq!((sizes.flags, sizes.own.frees, sizes.own.maybe), (sign, frees, maybe));
        }
    }
}
