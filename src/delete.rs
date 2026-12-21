//! Permanent removal, with the rules of ncdu and one more.
//!
//! As in ncdu, only names the scan saw are removed: files that came later stay, and so
//! does their folder. No symlink is followed, a stop is looked for before every single
//! item, and the first thing that cannot go stops everything until the user answers.
//! On top of that every file and folder has to be the one that was scanned, by device and
//! inode number. Mounts and btrfs subvolumes are never entered.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::mounts::{mount_points, mounted_elsewhere};
use crate::tree::{Item, ROOT, Tree, flag};
use crate::{sys, text};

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
        let folder = st.stx_mode as u32 & libc::S_IFMT == libc::S_IFDIR;
        Self { dev: sys::device(st), ino: st.stx_ino, mount: st.stx_mnt_id, folder, born: sys::born(st) }
    }
}

/// What is there under a name now.
#[derive(Clone, Copy)]
struct Found {
    id: Identity,
    names: u32,
    disk: u64,
}

impl Found {
    fn at(folder: &OwnedFd, name: &CStr) -> io::Result<Self> {
        let flags = if name.is_empty() { libc::AT_EMPTY_PATH } else { libc::AT_SYMLINK_NOFOLLOW };
        let st = sys::statx(folder.as_raw_fd(), name, flags)?;
        Ok(Self { id: Identity::of(&st), names: st.stx_nlink, disk: st.stx_blocks * 512 })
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

#[derive(Debug, Default)]
pub struct Outcome {
    /// Removed, each with everything the scan saw in it.
    pub gone: Vec<Item>,
    /// Not there any more when their turn came.
    pub missing: Vec<Item>,
    /// Stopped before everything was removed.
    pub stopped: bool,
    /// What stayed, with the reason. Only the first ones are kept.
    pub kept: Vec<(PathBuf, String)>,
    pub kept_count: u64,
    /// How much smaller files had become since the scan when they were removed.
    pub shrunk: u64,
}

const KEPT_SHOWN: usize = 50;

fn mounted_on(path: &Path) -> String {
    format!("mounted on {}", text::name(path.as_os_str()))
}

fn changed() -> io::Error {
    io::Error::other("changed since the scan")
}

/// The scanned folder, for reaching the items in it.
pub struct Base {
    path: PathBuf,
    dev: u64,
    ino: u64,
    /// Files and folders that also show at another path. Deleting them would empty that.
    pub mounted: HashMap<(u64, u64), PathBuf>,
    /// Names of each hard-linked file at the scan.
    names: HashMap<Item, u32>,
    /// Counted as going with the folder they are in, though they would stay, and why.
    held: Vec<(Item, String)>,
}

impl Base {
    pub fn new(tree: &Tree) -> Self {
        let root = &tree.dirs[ROOT as usize];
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
        Self { path: tree.root.clone(), dev: root.dev, ino: root.ino, mounted, names: tree.link_counts(), held }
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
            if (there.dev, there.ino, true) != tree.identity(item) || border != tree.dirs[to as usize].border {
                break;
            }
            (at, here, fd) = (to, there, next);
        }
        Ok((at, fd))
    }

    /// The folder an item is in, open, and its name.
    fn parent(&self, tree: &Tree, item: Item) -> io::Result<(OwnedFd, CString)> {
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
        self.check(tree, &Found::at(&parent, c"")?.id, now, item)?;
        let dir = tree.entry(item).dir;
        match self.held.iter().find(|(i, _)| tree.entry(item).is_dir() && tree.reached_from(dir, *i)) {
            Some((i, why)) => Err(io::Error::other(format!("holds {}, {why}", text::name(tree.name(*i))))),
            None => Ok(now.id),
        }
    }

    /// Is this the item that was scanned, and may it go?
    fn check(&self, tree: &Tree, above: &Identity, now: Found, item: Item) -> io::Result<()> {
        let Found { id: now, names, .. } = now;
        self.refuse(above, &now)?;
        // A folder that was to stay behind a mount, and the mount is gone.
        let was_to_stay = now.folder && tree.entry(item).is_dir() && tree.dirs[tree.entry(item).dir as usize].apart;
        let same = (now.dev, now.ino, now.folder) == tree.identity(item);
        let made_later = tree.listed(item).is_some_and(|since| now.born > since);
        // With one more name than the scan saw, a delete would free nothing.
        let more_names = !now.folder && names > self.names.get(&item).copied().unwrap_or(1);
        if same && !was_to_stay && !made_later && !more_names { Ok(()) } else { Err(changed()) }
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
        let mut r = Remover { base: self, tree, progress, ask, skip_all: false, stays: tree.kept_by_a_name(victims.iter().map(|v| v.item)), at: PathBuf::new(), out: Outcome::default() };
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
    tree: &'a Tree,
    progress: &'a Progress,
    ask: &'a mut dyn FnMut(&Path, &str) -> Answer,
    skip_all: bool,
    /// Hard-linked files that keep a name when everything chosen is gone.
    stays: HashSet<(u64, u64)>,
    /// What is being worked on, relative to the scanned folder.
    at: PathBuf,
    out: Outcome,
}

/// A folder being emptied. An explicit stack keeps very deep trees off the call stack.
struct Level {
    fd: OwnedFd,
    here: Identity,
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
            let stop = self.stopped();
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
            let removed = if stop || level.kept { false } else { self.rmdir(above, &level.name) };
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
    fn folder(&self, parent: &OwnedFd, name: &CStr, above: &Identity, item: Item) -> io::Result<Level> {
        let fd = sys::open_dir(parent.as_raw_fd(), name)?;
        // Checked on the open handle, so nothing can take its place afterwards.
        let now = Found::at(&fd, c"")?;
        self.base.check(self.tree, above, now, item)?;
        Ok(Level { fd, here: now.id, item, name: name.to_owned(), next: 0, gone: Vec::new(), kept: false })
    }

    fn file(&mut self, parent: &OwnedFd, name: &CStr, above: &Identity, item: Item) -> io::Result<()> {
        let now = Found::at(parent, name)?;
        self.base.check(self.tree, above, now, item)?;
        // The question said that another name keeps it, and this is the last one.
        if now.names == 1 && self.stays.contains(&(now.id.dev, now.id.ino)) {
            return Err(changed());
        }
        unlink(parent.as_raw_fd(), name, 0)?;
        self.out.shrunk += if now.names == 1 { self.tree.entry(item).disk.saturating_sub(now.disk) } else { 0 };
        self.progress.removed.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn rmdir(&mut self, parent: RawFd, name: &CStr) -> bool {
        match unlink(parent, name, libc::AT_REMOVEDIR) {
            Ok(()) => {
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

fn unlink(parent: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    match unsafe { libc::unlinkat(parent, name.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Options, scan};
    use crate::tree::flag;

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
        tree.dirs[0].since = 1;
        assert_eq!(ask(&tree).unwrap_err().to_string(), "changed since the scan");
        // A clock that was wrong when the file was made does not protect it for ever.
        tree.flag(x, flag::AHEAD);
        assert!(ask(&tree).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
