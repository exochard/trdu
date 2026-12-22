//! Permanent removal, with the rules of ncdu and one more.
//!
//! As in ncdu, only names the scan saw are removed: files that came later stay, and so
//! does their folder. No symlink is followed, a stop is looked for before every single
//! item, and the first thing that cannot go stops everything until the user answers.
//! On top of that every file and folder has to be the one that was scanned, by device and
//! inode number. Mounts and btrfs subvolumes are never entered. Data that was said to stay is
//! looked for in the files that keep it, right before the last file that goes with it.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::look::{Eye, Keepers, Look, Sizes, open};
use crate::mounts::{Mount, Mounts, mount_points, mounted_elsewhere};
use crate::sys::{self, LastNames, MountWatch, unlink};
use crate::text;
use crate::tree::{Item, ROOT, Tree, flag};

/// Which file or folder a name stood for when the user was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    dev: u64,
    ino: u64,
    mount: u64,
    folder: bool,
    /// ext4 and XFS give the inode number of a deleted file to the next one made.
    born: i128,
}

impl Identity {
    pub fn is_folder(&self) -> bool {
        self.folder
    }
    fn of(st: &libc::statx) -> Self {
        let (dev, ino, folder) = sys::identity(st);
        Self { dev, ino, mount: st.stx_mnt_id, folder, born: sys::born(st) }
    }
}

/// What is there under a name now.
#[derive(Clone, Copy)]
pub(crate) struct Found {
    pub id: Identity,
    names: u32,
    st: libc::statx,
}

impl Found {
    pub fn at(folder: &OwnedFd, name: &CStr) -> io::Result<Self> {
        let flags = if name.is_empty() { libc::AT_EMPTY_PATH } else { libc::AT_SYMLINK_NOFOLLOW };
        let st = sys::statx(folder.as_raw_fd(), name, flags)?;
        Ok(Self { id: Identity::of(&st), names: st.stx_nlink, st })
    }
}

/// Something the user was asked about.
#[derive(Clone, Debug, PartialEq)]
pub struct Victim {
    pub item: Item,
    /// Relative to the scanned folder.
    pub path: PathBuf,
    pub identity: Identity,
}

/// What to do about something that cannot be deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Stop,
    Skip,
    SkipAll,
}

#[derive(Default)]
pub struct Progress {
    pub removed: AtomicU64,
    pub stop: AtomicBool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    /// Removed or moved, each with everything the scan saw in it.
    pub gone: Vec<Item>,
    /// Not there any more when their turn came.
    pub missing: Vec<Item>,
    /// Stopped before everything was removed.
    pub stopped: bool,
    /// What stayed, with the reason. Only the first ones are kept.
    pub kept: Vec<(PathBuf, String)>,
    pub kept_count: u64,
    /// What was given back, measured on each file right before it was removed.
    pub frees: u64,
    /// The same where the filesystem does not tell (`Totals::maybe`).
    pub maybe: u64,
    /// Comes back when the programs that have these files open close them.
    pub open: u64,
}

const KEPT_SHOWN: usize = 50;
/// How often the files that keep data are looked at while they change.
const PASSES: usize = 4;

fn mounted_on(path: &Path) -> String {
    format!("mounted on {}", text::name(path.as_os_str()))
}

pub(crate) fn changed() -> io::Error {
    io::Error::other("changed since the scan")
}

/// What was said to stay would go.
fn last_copy() -> io::Error {
    io::Error::other("now the last copy")
}

/// The scanned folder, for reaching the items in it.
pub struct Base {
    path: PathBuf,
    dev: u64,
    ino: u64,
    /// Files and folders that also show at another path. Deleting them would empty that.
    pub mounted: HashMap<(u64, u64), PathBuf>,
    /// Names of each hard-linked file at the last look.
    names: HashMap<Item, u32>,
    pub(crate) mounts: Mounts,
    watch: MountWatch,
    /// Counted as going with the folder they are in, though they would stay, and why.
    held: Vec<(Item, String)>,
}

impl Base {
    pub fn new(tree: &Tree) -> Self {
        let root = &tree.dirs[ROOT as usize];
        let watch = MountWatch::start();
        let mounted = mounted_elsewhere(&tree.dirs.iter().map(|d| d.filesystem).collect());
        // Files mounted elsewhere, and what was mounted here after the scan.
        let files = mounted.iter().filter(|(_, at)| !at.is_dir()).map(|(id, _)| *id).collect();
        let mut held: Vec<(Item, String)> = tree.files_among(&files).map(|i| (i, mounted_on(&mounted[&(tree.identity(i).0, tree.identity(i).1)]))).collect();
        for at in mount_points() {
            let Some(item) = at.strip_prefix(&tree.root).ok().filter(|p| *p != Path::new("")).and_then(|p| tree.find(p)) else { continue };
            let e = tree.entry(item);
            let known = e.has(flag::SKIPPED) || e.is_dir() && tree.dirs[e.dir as usize].border;
            held.extend((!known).then(|| (item, "mount point".to_owned())));
        }
        Self { path: tree.root.clone(), dev: root.dev, ino: root.ino, mounted, names: tree.link_counts(), mounts: Mounts::read(&tree.root, false), watch, held }
    }

    /// Something was mounted or unmounted since. True only once.
    pub(crate) fn is_old(&self) -> bool {
        self.watch.changed()
    }

    /// Goes from the scanned folder down to `dir` and stops at the last folder that still is
    /// the scanned one, in the place it had. A scan that starts there puts everything right.
    pub fn way(&self, tree: &Tree, dir: u32) -> io::Result<(u32, OwnedFd)> {
        let gone = |e: &io::Error| matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP));
        let mut fd = sys::walk_path(&self.path).map_err(|e| if gone(&e) { changed() } else { e })?;
        let mut here = Found::at(&fd, c"")?.id;
        if (here.dev, here.ino) != (self.dev, self.ino) {
            return Err(changed());
        }
        let mut items = Vec::new();
        let mut at = dir;
        while let Some(i) = tree.item_of(at) {
            items.push(i);
            at = i.dir;
        }
        for item in items.into_iter().rev() {
            let next = match sys::step(&fd, tree.name(item)) {
                Err(e) if gone(&e) => break,
                other => other?,
            };
            let there = Found::at(&next, c"")?.id;
            let border = (here.mount, here.dev) != (there.mount, there.dev);
            let to = tree.entry(item).dir;
            if !tree.is(item, (there.dev, there.ino, true), there.born) || border != tree.dirs[to as usize].border {
                break;
            }
            (at, here, fd) = (to, there, next);
        }
        Ok((at, fd))
    }

    /// The folder an item is in, open, and its name.
    pub(crate) fn parent(&self, tree: &Tree, item: Item) -> io::Result<(OwnedFd, CString)> {
        match self.way(tree, item.dir)? {
            (at, fd) if at == item.dir => Ok((fd, CString::new(tree.name(item).as_bytes())?)),
            _ => Err(changed()),
        }
    }

    /// Checks that `path` still is this item of the scan and may be deleted.
    pub fn identify(&self, tree: &Tree, item: Item, path: &Path) -> io::Result<Identity> {
        if path != tree.path(item) {
            return Err(io::Error::other("not inside the scanned folder"));
        }
        let (parent, name) = self.parent(tree, item)?;
        let now = Found::at(&parent, &name)?;
        self.check(tree, &Found::at(&parent, c"")?.id, &now, item)?;
        let dir = tree.entry(item).dir;
        match self.held.iter().find(|(i, _)| tree.entry(item).is_dir() && tree.reached_from(dir, *i)) {
            Some((i, why)) => Err(io::Error::other(format!("holds {}, {why}", text::name(tree.name(*i))))),
            None => Ok(now.id),
        }
    }

    /// Is this the item that was scanned, and may it go?
    pub(crate) fn check(&self, tree: &Tree, above: &Identity, now: &Found, item: Item) -> io::Result<()> {
        let now = now.id;
        self.refuse(above, &now)?;
        // A folder that was to stay behind a mount, and the mount is gone.
        let was_to_stay = now.folder && tree.entry(item).is_dir() && tree.dirs[tree.entry(item).dir as usize].apart;
        let same = tree.is(item, (now.dev, now.ino, now.folder), now.born);
        if same && !was_to_stay { Ok(()) } else { Err(changed()) }
    }

    /// `to` is met inside `from`.
    fn refuse(&self, from: &Identity, to: &Identity) -> io::Result<()> {
        if from.mount != to.mount {
            Err(io::Error::other("mount point"))
        } else if from.dev != to.dev {
            Err(io::Error::other("btrfs subvolume or dataset"))
        } else if let Some(path) = self.mounted.get(&(to.dev, to.ino)) {
            Err(io::Error::other(mounted_on(path)))
        } else {
            Ok(())
        }
    }

    /// Removes what `identify` found. `ask` is called for each thing that has to stay.
    pub fn remove(&self, tree: &Tree, victims: &[Victim], progress: &Progress, ask: &mut dyn FnMut(&Path, &str) -> Answer) -> Outcome {
        let items: Vec<Item> = victims.iter().map(|v| v.item).collect();
        let (stays, keepers) = (tree.kept_by_a_name(&items), Keepers::new(tree, tree.promises(&items)));
        let mut r = Remover { base: self, mounts_now: None, entered: Vec::new(), apart: None, tree, progress, ask, skip_all: false, stays, keepers, eye: Eye::default(), last_names: LastNames::start(), at: PathBuf::new(), out: Outcome::default() };
        for v in victims {
            if r.stopped() {
                break;
            }
            r.at = v.path.clone();
            // The name is checked and removed in the same open folder.
            let found = self.parent(tree, v.item).and_then(|(parent, name)| Ok((Found::at(&parent, &name), Found::at(&parent, c"")?.id, parent, name)));
            match found {
                Ok((Ok(now), above, parent, name)) if now.id == v.identity => r.top(&parent, &name, &above, v.item),
                Ok((Err(e), ..)) if e.kind() == io::ErrorKind::NotFound => r.out.missing.push(v.item),
                Ok((Ok(_), ..)) => r.keep(&changed()),
                Ok((Err(e), ..)) | Err(e) => r.keep(&e),
            }
        }
        r.out
    }
}

impl Outcome {
    pub(crate) fn keep(&mut self, path: PathBuf, why: String) {
        self.kept_count += 1;
        if self.kept.len() < KEPT_SHOWN {
            self.kept.push((path, why));
        }
    }
}

/// An error in words, without the number.
pub(crate) fn reason(e: &io::Error) -> String {
    let text = e.to_string();
    text.split(" (os error").next().unwrap_or_default().to_owned()
}

struct Remover<'a> {
    base: &'a Base,
    /// In place of `base`, after something was mounted or unmounted.
    mounts_now: Option<Base>,
    /// The folders being emptied, each in the one before.
    entered: Vec<(u64, u64)>,
    /// The first of them that was mounted elsewhere since, and where.
    apart: Option<(usize, PathBuf)>,
    tree: &'a Tree,
    progress: &'a Progress,
    ask: &'a mut dyn FnMut(&Path, &str) -> Answer,
    skip_all: bool,
    /// Hard-linked files that keep a name when everything chosen is gone.
    stays: HashSet<(u64, u64)>,
    /// Other files that keep data of what is chosen.
    keepers: Keepers<'a>,
    eye: Eye,
    last_names: LastNames,
    /// What is being worked on, relative to the scanned folder.
    at: PathBuf,
    out: Outcome,
}

/// A folder being emptied. An explicit stack keeps very deep trees off the call stack.
struct Level {
    fd: OwnedFd,
    here: Identity,
    disk: u64,
    item: Item,
    name: CString,
    /// The next entry of the scan to look at.
    next: u32,
    /// What went out of this folder.
    gone: Vec<Item>,
    /// Something in it stayed, and the user knows.
    kept: bool,
}

impl Remover<'_> {
    fn stopped(&mut self) -> bool {
        self.out.stopped |= self.progress.stop.load(Ordering::Relaxed);
        self.out.stopped
    }

    fn base(&self) -> &Base {
        self.mounts_now.as_ref().unwrap_or(self.base)
    }

    /// To be called before anything is checked. Fails if a folder that is being emptied has a
    /// second place by now, where somebody may count on what is left in it.
    fn look_at_mounts(&mut self) -> io::Result<()> {
        if self.base().is_old() {
            let now = Base::new(self.tree);
            let apart = self.entered.iter().enumerate().find_map(|(n, id)| Some((n, now.mounted.get(id)?.clone())));
            self.apart = apart.into_iter().chain(self.apart.take()).min();
            self.mounts_now = Some(now);
        }
        self.apart.as_ref().map_or(Ok(()), |(_, path)| Err(io::Error::other(mounted_on(path))))
    }

    fn keep(&mut self, why: &io::Error) {
        let why = reason(why);
        if !self.skip_all {
            match (self.ask)(&self.at, &why) {
                Answer::Stop => self.out.stopped = true,
                Answer::Skip => {}
                Answer::SkipAll => self.skip_all = true,
            }
        }
        self.out.keep(self.at.clone(), why);
    }

    fn top(&mut self, parent: &OwnedFd, name: &CStr, above: &Identity, item: Item) {
        if !self.tree.entry(item).is_dir() {
            match self.file(parent, name, above, item) {
                Ok(()) => self.out.gone.push(item),
                Err(e) => self.keep(&e),
            }
            return;
        }
        let mut stack = match self.folder(parent, name, above, item) {
            Ok(first) => vec![first],
            Err(e) => return self.keep(&e),
        };
        while let Some(level) = stack.last_mut() {
            let stop = self.stopped() || self.look_at_mounts().is_err();
            let dir = self.tree.entry(level.item).dir;
            if !stop && let Some((item, e)) = self.tree.next_entry(dir, &mut level.next) {
                let name = self.tree.name(item);
                self.at.push(name);
                let c_name = CString::new(name.as_bytes()).expect("a name from the kernel");
                let done = if e.is_dir() {
                    self.folder(&level.fd, &c_name, &level.here, item).map(Some)
                } else {
                    self.file(&level.fd, &c_name, &level.here, item).map(|()| None)
                };
                match done {
                    // `at` stays on the folder until it is done.
                    Ok(Some(inner)) => {
                        stack.push(inner);
                        continue;
                    }
                    Ok(None) => level.gone.push(item),
                    // Said once, when that folder is left.
                    Err(_) if self.apart.is_some() => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => self.out.missing.push(item),
                    Err(e) => {
                        level.kept = true;
                        self.keep(&e);
                    }
                }
                self.at.pop();
                continue;
            }
            let Some(level) = stack.pop() else { break };
            let above = stack.last().map_or(parent.as_raw_fd(), |l| l.fd.as_raw_fd());
            let removed = if stop || level.kept { false } else { self.rmdir(above, &level) };
            self.entered.pop();
            if let Some((_, path)) = self.apart.take_if(|(n, _)| *n == stack.len()) {
                self.keep(&io::Error::other(mounted_on(&path)));
            }
            if !removed {
                self.out.gone.extend(level.gone);
            }
            match stack.last_mut() {
                Some(up) if removed => up.gone.push(level.item),
                Some(up) => up.kept = true,
                None if removed => self.out.gone.push(level.item),
                None => {}
            }
            self.at.pop();
        }
    }

    /// Opens a folder of the scan, if it still is the same one and may be emptied.
    fn folder(&mut self, parent: &OwnedFd, name: &CStr, above: &Identity, item: Item) -> io::Result<Level> {
        self.look_at_mounts()?;
        let fd = sys::open_dir(parent.as_raw_fd(), name)?;
        // Checked on the open handle, so nothing can take its place afterwards.
        let now = Found::at(&fd, c"")?;
        self.base().check(self.tree, above, &now, item)?;
        self.entered.push((now.id.dev, now.id.ino));
        Ok(Level { fd, here: now.id, disk: now.st.stx_blocks * 512, item, name: name.to_owned(), next: 0, gone: Vec::new(), kept: false })
    }

    fn file(&mut self, parent: &OwnedFd, name: &CStr, above: &Identity, item: Item) -> io::Result<()> {
        self.look_at_mounts()?;
        let now = Found::at(parent, name)?;
        self.base().check(self.tree, above, &now, item)?;
        let last = now.names == 1;
        // The question said that another name keeps it, and this is the last one.
        if last && self.stays.contains(&(now.id.dev, now.id.ino)) {
            return Err(last_copy());
        }
        // With one more name than at the question, a delete would free nothing.
        if now.names > self.base().names.get(&item).copied().unwrap_or(1) {
            return Err(changed());
        }
        let mounts = &self.base().mounts;
        let Some(mount) = mounts.index(now.id.mount).map(|m| mounts.list[m as usize].clone()) else { return Err(changed()) };
        self.eye.shared.clear();
        let gives = if last {
            Some(self.measure(parent, name, &now, &mount, item)?)
        } else {
            self.keepers.hold(item, parent, name);
            None
        };
        // Nothing comes between this look and the removal.
        self.look_at_mounts()?;
        let then = Found::at(parent, name)?;
        self.base().check(self.tree, above, &then, item)?;
        if then.names != now.names {
            return Err(changed());
        }
        let went = match &gives {
            Some(s) if s.disk > 0 => self.last_names.remove(parent.as_raw_fd(), name)?,
            _ => unlink(parent.as_raw_fd(), name, 0).map(|()| None)?,
        };
        self.progress.removed.fetch_add(1, Ordering::Relaxed);
        let in_use = went.map_or(gives.is_some_and(|s| s.flags & flag::OPEN != 0), |went| !went);
        let (maybe, open) = self.keepers.went(item, &self.eye.shared, &mount, in_use);
        (self.out.maybe, self.out.open) = (self.out.maybe + maybe, self.out.open + open);
        match gives {
            Some(s) if in_use => self.out.open += s.own.disk,
            // Nobody said that it went.
            Some(s) if went.is_none() => self.out.maybe += s.own.frees + s.own.maybe,
            Some(s) => (self.out.frees, self.out.maybe) = (self.out.frees + s.own.frees, self.out.maybe + s.own.maybe),
            None => {}
        }
        Ok(())
    }

    /// What the last name of a file gives back. Fails if data would go that was said to stay.
    fn measure(&mut self, parent: &OwnedFd, name: &CStr, now: &Found, mount: &Mount, item: Item) -> io::Result<Sizes> {
        if self.keepers.lose_with(item, None) {
            return Err(last_copy());
        }
        let shares = self.tree.entry(item).has(flag::SHARED);
        let mut again = 0;
        loop {
            self.eye.shared.clear();
            // The file is closed again here, or its data would not be given back at once.
            let sizes = Look::at(&mut self.eye, &now.st, mount, open(parent, name, &now.st), false, shares, item).sizes;
            // All that can take long. What changed since then is looked at once more. A file that
            // never rests is looked at last, right before the removal.
            let changed = self.keepers.changed();
            if !changed.is_empty() && self.keepers.lose_with(item, Some(&changed)) {
                return Err(last_copy());
            }
            again += 1;
            if changed.is_empty() || again == PASSES {
                return Ok(sizes);
            }
        }
    }

    fn rmdir(&mut self, parent: RawFd, level: &Level) -> bool {
        // Another folder can have the name by now.
        let same = sys::statx(parent, &level.name, libc::AT_SYMLINK_NOFOLLOW).and_then(|st| match Identity::of(&st) == level.here {
            true => Ok(()),
            false => Err(changed()),
        });
        match same.and_then(|()| unlink(parent, &level.name, libc::AT_REMOVEDIR)) {
            Ok(()) => {
                self.out.frees += level.disk;
                self.progress.removed.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(e) => {
                let new = e.kind() == io::ErrorKind::DirectoryNotEmpty;
                self.keep(&if new { io::Error::other("holds files made after the scan") } else { e });
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Options, scan};

    /// ext4 and XFS hand out a freed inode number again, btrfs does not, so the time of the
    /// scan is moved instead.
    #[test]
    fn a_file_made_after_the_scan_is_another_file() {
        let dir = std::env::temp_dir().join(format!("trdu-later-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x"), "x").unwrap();
        let mut tree = scan(&dir, &Options { threads: 1, ..Options::default() }, &Default::default()).unwrap();
        let x = tree.find("x").unwrap();
        let ask = |tree: &Tree| Base::new(tree).identify(tree, x, Path::new("x"));
        assert!(ask(&tree).is_ok());
        // Made a moment before the scan: another one of the same moment has another time.
        let born = tree.young.insert(x, 1).unwrap();
        assert_eq!(ask(&tree).unwrap_err().to_string(), "changed since the scan");
        // Made long before the scan.
        tree.young.clear();
        tree.dirs[0].since = born + 3_000_000_000;
        assert!(ask(&tree).is_ok());
        for since in [born, born + 1_000_000] {
            tree.dirs[0].since = since;
            assert_eq!(ask(&tree).unwrap_err().to_string(), "changed since the scan");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
