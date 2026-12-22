//! Parallel directory walk.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::look::{Placed, Sizes, locate};
use crate::mounts::{Mounts, mounted_elsewhere};
use crate::sys::{self, Dents, ExtentMap};
use crate::tree::{Dir, Entry, Item, Link, NOT_A_DIR, ROOT, STEP, Segment, SharedRange, Totals, Tree, flag};

pub struct Options {
    pub threads: usize,
    /// Do not enter other mounts.
    pub one_mount: bool,
    /// Ask where data lives on filesystems whose files can share it.
    pub extents: bool,
}

impl Default for Options {
    fn default() -> Self {
        // Threads mostly wait for the disk. An SSD needs this many requests at once to be
        // busy: 64 beat 16 on a cold cache and cost nothing on a warm one (2026-12-21).
        Self { threads: 64, one_mount: false, extents: true }
    }
}

/// Shows how far a scan is, and stops it.
#[derive(Default)]
pub struct Progress {
    pub items: AtomicU64,
    /// Sizes as found, before shared data is taken off.
    pub bytes: AtomicU64,
    pub stop: AtomicBool,
    /// Set to have the next directory written to `at`.
    pub locate: AtomicBool,
    pub at: Mutex<PathBuf>,
}

/// The names to look for in a folder, and in each of those the same again, or everything.
#[derive(Default)]
pub struct Only(BTreeMap<CString, Option<Only>>);

impl Only {
    /// Adds a path with everything below it.
    pub fn add(&mut self, path: &Path) {
        let mut names = path.iter().filter(|n| *n != "/").filter_map(|n| CString::new(n.as_bytes()).ok()).peekable();
        let mut at = self;
        while let Some(name) = names.next() {
            let below = at.0.entry(name).or_insert_with(|| Some(Only::default()));
            if names.peek().is_none() {
                *below = None;
            }
            let Some(next) = below else { return };
            at = next;
        }
    }
}

/// A directory waiting to be read.
struct Work<'a> {
    id: u32,
    mount: u32,
    at: Arc<OwnedFd>,
    name: CString,
    /// What is known before reading it.
    dir: Dir,
    /// `None` for all that is in it.
    only: Option<&'a Only>,
}

struct Queue<'a> {
    ready: Mutex<Vec<Work<'a>>>,
    wake: Condvar,
    /// Directories found but not finished.
    pending: AtomicUsize,
    idle: AtomicUsize,
    next_dir: AtomicU32,
    failed: AtomicBool,
}

/// Wakes the other threads if one panics, which would otherwise leave them waiting.
struct Alarm<'a>(&'a Queue<'a>);

impl Drop for Alarm<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.failed.store(true, Ordering::SeqCst);
            let _lock = self.0.ready.lock();
            self.0.wake.notify_all();
        }
    }
}

pub fn scan(path: &Path, opt: &Options, progress: &Progress) -> io::Result<Tree> {
    let path = std::fs::canonicalize(path)?;
    scan_at(sys::walk_path(&path)?, path.clone(), &path, opt, progress)
}

/// Scans an open folder. `path` is its path without symlinks, `whole` that of the scan it
/// belongs to: which of two mounts shows a file must be decided the same way for both.
pub fn scan_at(at: OwnedFd, path: PathBuf, whole: &Path, opt: &Options, progress: &Progress) -> io::Result<Tree> {
    scan_only(at, path, whole, None, opt, progress)
}

/// As `scan_at`, but if `only` names something, nothing else is looked at. That is also found on
/// mounts a scan leaves out, and behind folders that cannot be listed.
pub fn scan_only(at: OwnedFd, path: PathBuf, whole: &Path, only: Option<&Only>, opt: &Options, progress: &Progress) -> io::Result<Tree> {
    sys::raise_fd_limit();
    if only.is_none() {
        sys::open_dir(at.as_raw_fd(), c".")?;
    }
    let st = sys::statx(at.as_raw_fd(), c"", libc::AT_EMPTY_PATH)?;
    if st.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(io::Error::other("Linux 5.8 or newer is needed"));
    }
    let mut mounts = Mounts::read(whole, opt.one_mount);
    if path != whole {
        // There is time to ask about each small file. One that was cut from a copy still shares.
        mounts.list.iter_mut().for_each(|m| m.inline_up_to = 0);
    }
    let mount = mounts.index(st.stx_mnt_id).ok_or_else(|| io::Error::other("this folder is not in the mount table"))?;

    let queue = Queue {
        ready: Mutex::new(vec![Work { id: ROOT, mount, at: Arc::new(at), name: c".".to_owned(), dir: folder(&st), only }]),
        wake: Condvar::new(),
        pending: AtomicUsize::new(1),
        idle: AtomicUsize::new(0),
        next_dir: AtomicU32::new(1),
        failed: AtomicBool::new(false),
    };
    let done: Vec<Harvest> = std::thread::scope(|s| {
        let spawn = |_| s.spawn(|| Worker::new(&queue, &mounts, opt.extents, progress).run());
        let handles: Vec<_> = (0..opt.threads.max(1)).map(spawn).collect();
        handles.into_iter().map(|h| h.join().expect("scanner thread panicked")).collect()
    });

    if progress.stop.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }

    let mut dirs = vec![Dir::default(); queue.next_dir.load(Ordering::Relaxed) as usize];
    let (mut segments, mut links, mut shared) = (Vec::new(), Vec::new(), Vec::new());
    let (mut mixed, mut private, mut young) = (HashMap::new(), HashMap::new(), HashMap::new());
    let mut used = vec![false; mounts.list.len()];
    for (segment, w) in done.into_iter().enumerate() {
        for (id, d) in w.dirs {
            dirs[id as usize] = Dir { segment: segment as u32, ..d };
        }
        segments.push(w.segment);
        links.extend(w.links);
        shared.extend(w.shared);
        mixed.extend(w.mixed);
        private.extend(w.private);
        young.extend(w.young);
        used.iter_mut().zip(w.used).for_each(|(a, b)| *a |= b);
    }
    let mounts = mounts.list.into_iter().zip(used).filter_map(|(m, used)| used.then_some(m)).collect();
    let mut tree = Tree { root: path, segments, dirs, links, shared, mixed, private, solo: HashMap::new(), young, mounts };
    tree.settle();
    tree.set_apart(&mounted_elsewhere(&tree.dirs.iter().map(|d| d.filesystem).collect()));
    Ok(tree)
}

/// What one thread brings back.
struct Harvest {
    segment: Segment,
    dirs: Vec<(u32, Dir)>,
    links: Vec<Link>,
    shared: Vec<SharedRange>,
    mixed: Vec<(Item, u64)>,
    private: Vec<(Item, u64)>,
    young: Vec<(Item, i128)>,
    used: Vec<bool>,
}

struct Worker<'a> {
    queue: &'a Queue<'a>,
    mounts: &'a Mounts,
    extents: bool,
    local: Vec<Work<'a>>,
    dents: Dents,
    map: ExtentMap,
    progress: &'a Progress,
    out: Harvest,
}

/// A subdirectory found while reading its parent: entry index, name, mount, own size and
/// identity.
type Found = (usize, CString, u32, Dir);

impl<'a> Worker<'a> {
    fn new(queue: &'a Queue<'a>, mounts: &'a Mounts, extents: bool, progress: &'a Progress) -> Self {
        Self {
            queue,
            mounts,
            extents,
            local: Vec::new(),
            dents: Dents::default(),
            map: ExtentMap::default(),
            progress,
            out: Harvest {
                segment: Segment::default(),
                dirs: Vec::new(),
                links: Vec::new(),
                shared: Vec::new(),
                mixed: Vec::new(),
                private: Vec::new(),
                young: Vec::new(),
                used: vec![false; mounts.list.len()],
            },
        }
    }

    fn run(mut self) -> Harvest {
        let _alarm = Alarm(self.queue);
        while let Some(work) = self.next() {
            if !self.progress.stop.load(Ordering::Relaxed) {
                self.read_dir(work);
                self.share();
            }
            if self.queue.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
                let _lock = self.queue.ready.lock().unwrap();
                self.queue.wake.notify_all();
            }
        }
        self.out
    }

    fn next(&mut self) -> Option<Work<'a>> {
        if let Some(w) = self.local.pop() {
            return Some(w);
        }
        let mut ready = self.queue.ready.lock().unwrap();
        loop {
            if let Some(w) = ready.pop() {
                return Some(w);
            }
            if self.queue.pending.load(Ordering::SeqCst) == 0 || self.queue.failed.load(Ordering::SeqCst) {
                return None;
            }
            self.queue.idle.fetch_add(1, Ordering::SeqCst);
            ready = self.queue.wake.wait(ready).unwrap();
            self.queue.idle.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Hands the older half of this thread's directories to threads that ran out.
    fn share(&mut self) {
        if self.local.len() > 1 && self.queue.idle.load(Ordering::Relaxed) > 0 {
            let half = self.local.len() / 2;
            self.queue.ready.lock().unwrap().extend(self.local.drain(..half));
            self.queue.wake.notify_all();
        }
    }

    fn read_dir(&mut self, work: Work<'a>) {
        let (first, names_at) = (self.out.segment.entries.len() as u32, self.out.segment.names.len() as u64);
        let mut dir = Dir { first, names_at, filesystem: self.mounts.filesystem(work.mount), ..work.dir };
        // Before the listing: a file made while it runs may not be the one that was listed.
        dir.since = sys::now();
        let opened = match work.only {
            Some(_) => sys::reach_dir(work.at.as_raw_fd(), &work.name),
            None => sys::open_dir(work.at.as_raw_fd(), &work.name),
        };
        match opened {
            Err(_) => dir.own.errors += 1,
            Ok(fd) => {
                self.out.used[work.mount as usize] = true;
                let mut found = Vec::new();
                if let Some(only) = work.only {
                    only.0.keys().for_each(|name| self.entry(&fd, name, &work, &mut dir, &mut found));
                    self.queue_found(fd, &work, dir.first, found);
                    dir.len = self.out.segment.entries.len() as u32 - dir.first;
                    self.out.dirs.push((work.id, dir));
                    return;
                }
                let mut dents = std::mem::take(&mut self.dents);
                loop {
                    match dents.fill(fd.as_raw_fd()) {
                        Ok(true) => dents.names().for_each(|name| self.entry(&fd, name, &work, &mut dir, &mut found)),
                        Ok(false) => break,
                        Err(_) => {
                            dir.own.errors += 1;
                            break;
                        }
                    }
                }
                self.dents = dents;
                self.progress.items.fetch_add(dir.own.items as u64, Ordering::Relaxed);
                self.progress.bytes.fetch_add(dir.own.du, Ordering::Relaxed);
                if self.progress.locate.load(Ordering::Relaxed) && self.progress.locate.swap(false, Ordering::Relaxed) {
                    let here = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()));
                    *self.progress.at.lock().unwrap() = here.unwrap_or_default();
                }
                self.queue_found(fd, &work, dir.first, found);
            }
        }
        dir.len = self.out.segment.entries.len() as u32 - dir.first;
        self.out.dirs.push((work.id, dir));
    }

    fn queue_found(&mut self, fd: OwnedFd, above: &Work<'a>, first: u32, found: Vec<Found>) {
        if found.is_empty() {
            return;
        }
        self.queue.pending.fetch_add(found.len(), Ordering::SeqCst);
        let ids = self.queue.next_dir.fetch_add(found.len() as u32, Ordering::Relaxed);
        let fd = Arc::new(fd);
        for (id, (entry, name, mount, dir)) in (ids..).zip(found) {
            self.out.segment.entries[entry].dir = id;
            let only = above.only.and_then(|only| only.0.get(&name)?.as_ref());
            self.local.push(Work { id, mount, at: fd.clone(), name, dir: Dir { parent: above.id, at: entry as u32 - first, ..dir }, only });
        }
    }

    fn entry(&mut self, fd: &OwnedFd, name: &CStr, work: &Work, dir: &mut Dir, found: &mut Vec<Found>) {
        let bytes = name.to_bytes();
        let name_at = (self.out.segment.names.len() as u64 - dir.names_at) as u32;
        let mut e = Entry { apparent: 0, disk: 0, ino: 0, name_at, dir: NOT_A_DIR, mtime: 0, name_len: bytes.len() as u16, flags: 0 };
        match sys::statx(fd.as_raw_fd(), name, libc::AT_SYMLINK_NOFOLLOW) {
            // Deleted since the directory was read: no longer uses space.
            Err(err) if err.kind() == io::ErrorKind::NotFound => return,
            Err(_) => {
                e.flags |= flag::UNREADABLE;
                dir.own.errors += 1;
            }
            Ok(st) => {
                e.apparent = st.stx_size;
                e.disk = st.stx_blocks * 512;
                e.ino = st.stx_ino;
                let item = Item { dir: work.id, at: self.out.segment.entries.len() as u32 - dir.first };
                // One made a moment ago can be told from one made in the next moment only by its
                // own time. This also holds if the clock was wrong when it was made.
                if sys::born(&st) >= dir.since - STEP || work.only.is_some() {
                    self.out.young.push((item, sys::born(&st)));
                }
                e.mtime = sys::modified(&st);
                match st.stx_mode as u32 & libc::S_IFMT {
                    libc::S_IFDIR => self.subdir(&mut e, name, &st, work, found),
                    _ => {
                        let same = st.stx_mnt_id == self.mounts.list[work.mount as usize].id;
                        // A single file can be a mount point too.
                        match if same { Some(work.mount) } else { self.entered(&st, work) } {
                            Some(mount) => self.file(&mut e, fd.as_raw_fd(), name, &st, mount, item, &mut dir.own),
                            None => (e.flags, e.disk, e.apparent) = (e.flags | flag::SKIPPED, 0, 0),
                        }
                    }
                }
            }
        }
        dir.own.items += 1;
        self.out.segment.names.extend_from_slice(bytes);
        self.out.segment.entries.push(e);
    }

    /// The mount this name leads into, unless the scan leaves it out.
    fn entered(&self, st: &libc::statx, from: &Work) -> Option<u32> {
        self.mounts.index(st.stx_mnt_id).filter(|i| from.only.is_some() || self.mounts.list[*i as usize].skip.is_none())
    }

    fn subdir(&mut self, e: &mut Entry, name: &CStr, st: &libc::statx, work: &Work, found: &mut Vec<Found>) {
        let mount = work.mount;
        let here = self.mounts.list[mount as usize].id;
        let target = if st.stx_mnt_id == here {
            // Nested subvolumes and datasets share the mount and are read like any folder.
            (work.only.is_some() || !self.mounts.is_start(sys::device(st), st.stx_ino)).then_some(mount)
        } else {
            self.entered(st, work)
        };
        match target {
            Some(to) => {
                let apart = to != mount || sys::device(st) != work.dir.dev;
                found.push((self.out.segment.entries.len(), name.to_owned(), to, Dir { border: apart, apart, ..folder(st) }));
            }
            None => {
                e.flags |= flag::SKIPPED;
                (e.disk, e.apparent) = (0, 0);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn file(&mut self, e: &mut Entry, dir: RawFd, name: &CStr, st: &libc::statx, mount: u32, item: Item, own: &mut Totals) {
        let place = || match self.extents {
            // Not asked, which saves much time. It could be compressed.
            true if st.stx_size <= self.mounts.list[mount as usize].inline_up_to => Ok(Placed::inline()),
            true => locate(&mut self.map, &sys::open_file(dir, name)?, false, self.mounts.filesystem(mount), item, st.stx_size, &mut self.out.shared),
            false => Err(io::ErrorKind::Unsupported.into()),
        };
        let sizes = Sizes::of(st, &self.mounts.list[mount as usize], place);
        (e.flags, e.disk) = (e.flags | sizes.flags, sizes.disk);
        if e.has(flag::SHARED) && sizes.own.disk > 0 {
            self.out.private.push((item, sizes.own.disk));
        }
        if e.has(flag::AT_MOST) && sizes.own.at_most < sizes.disk {
            self.out.mixed.push((item, sizes.own.at_most));
        }
        if st.stx_nlink > 1 {
            e.flags |= flag::HARD_LINK;
            self.out.links.push(Link::new((sys::device(st), st.stx_ino), st.stx_nlink, item, &sizes));
        } else {
            own.add(&sizes.own);
        }
    }
}

/// What a folder occupies by itself.
fn folder(st: &libc::statx) -> Dir {
    let disk = st.stx_blocks * 512;
    let own = Totals { disk, frees: disk, du: disk, apparent: st.stx_size, ..Totals::default() };
    Dir { dev: sys::device(st), ino: st.stx_ino, since: sys::now(), own, itself: (disk, st.stx_size), ..Dir::default() }
}
