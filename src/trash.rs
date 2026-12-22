//! The trash that file managers use too, as version 1.0 of the freedesktop.org specification
//! describes it.
//!
//! What goes there is only ever moved, never copied: it stays on its disk, and nothing is freed.
//! It goes as one piece, with all the checks of a delete before. Nothing takes the place of
//! anything, on the way there or back, and no symlink is followed.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering;

use crate::delete::{Answer, Base, Found, Identity, Outcome, Progress, Victim, changed, reason};
use crate::mounts::Mounts;
use crate::scan::{self, Only, Options, scan_only};
use crate::sys::{self, Dents, Removable};
use crate::text;
use crate::tree::{Item, Paths, Together, Tree};

/// Where the user's trash folders are: one in the home folder, and one at the top of each other
/// mount.
#[derive(Clone)]
pub struct Bins {
    /// The folder that `Trash` is in.
    home: Option<PathBuf>,
}

/// One trash folder, which may not be there yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bin {
    pub path: PathBuf,
    /// Top of the mount, where the paths noted in this trash start. The one at home has whole paths.
    top: Option<PathBuf>,
}

/// Something in the trash.
#[derive(Clone, Debug, PartialEq)]
pub struct Moved {
    pub bin: Bin,
    pub name: OsString,
    /// Where it was.
    pub from: PathBuf,
    pub identity: Identity,
}

/// What is noted about something in the trash.
#[derive(Clone, Debug, Default)]
pub struct Note {
    /// Where it was. `None` if that cannot be known.
    pub from: Option<PathBuf>,
    /// Local time, as `2026-12-22T13:05:11`, or nothing.
    pub deleted: String,
}

/// All that is in the trash of the disks of a scan.
pub struct Contents {
    pub tree: Tree,
    /// The folders that hold it.
    pub bins: Vec<(u32, Bin)>,
    pub notes: HashMap<Item, Note>,
}

/// Mount and device. Something can be moved only where both are the same.
type Place = (u64, u64);

/// Device, inode, and whether it is a folder, see `sys::identity`.
type Inode = (u64, u64, bool);

fn place_of(st: &libc::statx) -> Place {
    (st.stx_mnt_id, sys::device(st))
}

fn itself(folder: &OwnedFd) -> io::Result<libc::statx> {
    sys::statx(folder.as_raw_fd(), c"", libc::AT_EMPTY_PATH)
}

fn denied() -> io::Error {
    io::Error::from_raw_os_error(libc::EACCES)
}

fn other(why: impl Into<String>) -> io::Error {
    io::Error::other(why.into())
}

/// A folder in or above a trash, which nobody else may have put there.
fn own(folder: OwnedFd, on: Place) -> io::Result<OwnedFd> {
    let st = itself(&folder)?;
    if place_of(&st) == on && st.stx_uid == sys::me() { Ok(folder) } else { Err(denied()) }
}

/// The last folder on the way to `path` that is there, and what is missing after it.
fn nearest(path: &Path) -> io::Result<(OwnedFd, Vec<&OsStr>)> {
    let mut names: Vec<&OsStr> = path.iter().filter(|name| *name != "/").collect();
    let mut at = sys::walk_path(Path::new("/"))?;
    while let Some(name) = names.first() {
        match sys::step(&at, name) {
            Ok(next) => at = next,
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        }
        names.remove(0);
    }
    Ok((at, names))
}

const SUBVOLUME: &str = "btrfs subvolume or dataset";
const PARTS: [&str; 2] = ["files", "info"];

impl Bin {
    /// Can something be moved here from `on`, once the folders that are missing are made?
    fn check(&self, on: Place) -> io::Result<()> {
        let (there, missing) = nearest(&self.path)?;
        let st = itself(&there)?;
        // The top of another disk may belong to anybody.
        let ours = missing.is_empty() || self.top.is_none();
        if place_of(&st) != on || ours && st.stx_uid != sys::me() || sys::removable(&there) == Removable::None {
            return Err(denied());
        }
        for part in PARTS.iter().filter(|_| missing.is_empty()) {
            match sys::step(&there, OsStr::new(part)) {
                Ok(folder) => {
                    if sys::removable(&own(folder, on)?) != Removable::All {
                        return Err(denied());
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Makes what is missing.
    fn make(&self, on: Place) -> io::Result<(OwnedFd, OwnedFd)> {
        self.check(on)?;
        let make = |at: &OwnedFd, name: &OsStr| {
            let c_name = CString::new(name.as_bytes())?;
            let new = match sys::make_dir(at, &c_name) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
                other => other.map(|()| true)?,
            };
            let made = sys::step(at, name).and_then(|folder| own(folder, on));
            // Some disks give everything to one user.
            if new && made.is_err() {
                let _ = sys::unlink(at.as_raw_fd(), &c_name, libc::AT_REMOVEDIR);
            }
            made
        };
        let (mut at, missing) = nearest(&self.path)?;
        for name in missing {
            at = make(&at, name)?;
        }
        let at = own(at, on)?;
        Ok((make(&at, OsStr::new(PARTS[0]))?, make(&at, OsStr::new(PARTS[1]))?))
    }

    /// `files` and `info`, if they are there.
    fn open(&self) -> io::Result<(OwnedFd, OwnedFd)> {
        let at = sys::walk_path(&self.path)?;
        let on = place_of(&itself(&at)?);
        let at = own(at, on)?;
        let part = |name: &str| sys::step(&at, OsStr::new(name)).and_then(|folder| own(folder, on));
        Ok((part(PARTS[0])?, part(PARTS[1])?))
    }

    fn note(&self, from: &Path) -> Vec<u8> {
        let path = self.top.as_ref().and_then(|top| from.strip_prefix(top).ok()).unwrap_or(from);
        let mut note = b"[Trash Info]\nPath=".to_vec();
        for b in path.as_os_str().as_bytes() {
            match b {
                b'/' | b'-' | b'_' | b'.' | b'~' => note.push(*b),
                b if b.is_ascii_alphanumeric() => note.push(*b),
                b => note.extend(format!("%{b:02X}").bytes()),
            }
        }
        note.extend(format!("\nDeletionDate={}\n", sys::local_time()).bytes());
        note
    }

    /// Reads a note, which any program may have written.
    /// The note of a thing in the trash, or an empty one.
    fn note_of(&self, info: &OwnedFd, name: &[u8]) -> Note {
        // Notes are short. The file of one can be anything.
        let mut note = Vec::new();
        let read = note_name(name).and_then(|name| sys::open_file(info.as_raw_fd(), &name)).map(std::fs::File::from);
        let read = read.and_then(|file| if file.metadata()?.is_file() { file.take(64 << 10).read_to_end(&mut note) } else { Ok(0) });
        read.map_or_else(|_| Note::default(), |_| self.read(&note))
    }

    fn read(&self, note: &[u8]) -> Note {
        let mut lines = note.split(|b| *b == b'\n').map(|l| l.trim_ascii());
        if lines.next() != Some(b"[Trash Info]") {
            return Note::default();
        }
        let (mut path, mut deleted) = (None, None);
        for line in lines {
            let Some(at) = line.iter().position(|b| *b == b'=') else { continue };
            // The first one counts.
            match (line[..at].trim_ascii(), line[at + 1..].trim_ascii()) {
                (b"Path", value) if path.is_none() => path = Some(value),
                (b"DeletionDate", value) if deleted.is_none() => deleted = Some(value),
                _ => {}
            }
        }
        let from = path.map(plain).filter(|path| !path.is_empty()).and_then(|path| {
            let path = PathBuf::from(OsString::from_vec(path));
            let whole = match &self.top {
                Some(top) if path.is_relative() => top.join(path),
                Some(_) => return None,
                None => self.path.parent()?.join(path),
            };
            let fits = whole.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
            (fits && whole.file_name().is_some() && !whole.as_os_str().as_bytes().contains(&0)).then_some(whole)
        });
        let is_date = |d: &[u8]| d.len() == 19 && d.iter().zip(b"0000-00-00T00:00:00").all(|(b, like)| if *like == b'0' { b.is_ascii_digit() } else { b == like });
        Note { from, deleted: deleted.filter(|d| is_date(d)).map_or(String::new(), |d| String::from_utf8_lossy(d).into_owned()) }
    }
}

/// `%20` is a space.
fn plain(written: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(written.len());
    let mut at = 0;
    while at < written.len() {
        let code = written.get(at + 1..at + 3).filter(|_| written[at] == b'%').and_then(|d| u8::from_str_radix(std::str::from_utf8(d).ok()?, 16).ok());
        out.push(code.unwrap_or(written[at]));
        at += if code.is_some() { 3 } else { 1 };
    }
    out
}

/// The name of the note for something in `files`.
fn note_name(name: &[u8]) -> io::Result<CString> {
    Ok(CString::new([name, b".trashinfo"].concat())?)
}

/// `name`, `name.2`, `name.3` and so on, cut where the name of the note would get too long.
fn new_name(name: &CStr, n: u32) -> io::Result<CString> {
    let number = if n > 1 { format!(".{n}") } else { String::new() };
    let mut long = name.to_bytes().len().min(255 - ".trashinfo".len() - number.len());
    // Not inside a letter.
    while long > 0 && name.to_bytes().get(long).is_some_and(|b| b & 0xc0 == 0x80) {
        long -= 1;
    }
    Ok(CString::new([&name.to_bytes()[..long], number.as_bytes()].concat())?)
}

/// Where something was that cannot go, and why.
type Refused = (PathBuf, io::Error);

impl Bins {
    /// `home` is where programs keep their data, `~/.local/share` for most.
    pub fn new(home: Option<PathBuf>) -> Self {
        // Without symlinks, also if the end of it is not there yet.
        let real = |path: &Path| path.ancestors().find_map(|a| Some((std::fs::canonicalize(a).ok()?, path.strip_prefix(a).ok()?.to_owned())));
        Self { home: home.filter(|h| h.is_absolute()).and_then(|h| real(&h)).map(|(there, rest)| there.iter().chain(rest.iter()).collect()) }
    }

    pub fn of_user() -> Self {
        Self::new(sys::user_folder("XDG_DATA_HOME", ".local/share"))
    }

    fn at_home(&self) -> Option<Bin> {
        Some(Bin { path: self.home.as_ref()?.join("Trash"), top: None })
    }

    /// Those at the top of a mount, the shared one first. That has to be a real folder where
    /// nobody can take away what belongs to others.
    fn at_top(top: &Path) -> impl Iterator<Item = Bin> {
        let shared = sys::walk_path(&top.join(".Trash")).and_then(|folder| itself(&folder)).is_ok_and(|st| st.stx_mode as u32 & libc::S_ISVTX != 0);
        let paths = [shared.then(|| top.join(".Trash").join(sys::me().to_string())), Some(top.join(format!(".Trash-{}", sys::me())))];
        let top = top.to_owned();
        paths.into_iter().flatten().map(move |path| Bin { path, top: Some(top.clone()) })
    }

    /// The trash for what is in this folder. `Err` says why there is none.
    fn find(&self, mounts: &Mounts, folder: &OwnedFd) -> Result<Bin, String> {
        let on = place_of(&itself(folder).map_err(|e| reason(&e))?);
        let home = self.at_home();
        if let Some(bin) = home.as_ref().filter(|bin| bin.check(on).is_ok()) {
            return Ok(bin.clone());
        }
        let top = mounts.index(on.0).map(|m| PathBuf::from(OsStr::from_bytes(&mounts.list[m as usize].target))).ok_or("mount not found")?;
        let there = sys::walk_path(&top).and_then(|top| itself(&top)).map_err(|e| reason(&e))?;
        // No file manager would look there.
        if place_of(&there) != on {
            return Err(if there.stx_mnt_id == on.0 { SUBVOLUME } else { "mount hidden by another" }.into());
        }
        let at_top = Self::at_top(&top).find(|bin| bin.check(on).is_ok());
        at_top.ok_or_else(|| {
            // The one in the home folder would be it, and something is wrong with that.
            let near = |bin: &Bin| nearest(bin.path.parent()?).and_then(|(at, _)| itself(&at)).ok().filter(|st| place_of(st) == on);
            let which = home.filter(|bin| near(bin).is_some()).map_or(top, |bin| bin.path);
            format!("{} cannot be written", text::name(which.as_os_str()))
        })
    }

    /// The trash folder that `path` is or is in.
    fn around<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        let me = sys::me().to_string();
        let is_trash = |p: &&Path| {
            let named = |p: Option<&Path>, name: &str| p.and_then(Path::file_name).is_some_and(|n| n == name);
            self.at_home().is_some_and(|home| home.path == **p) || named(Some(p), &format!(".Trash-{me}")) || named(Some(p), &me) && named(p.parent(), ".Trash")
        };
        path.ancestors().find(is_trash)
    }

    /// The folders that this trash and the one at home are in. The same folder can be seen through
    /// two mounts.
    fn held_by(&self, bin: &Bin) -> HashSet<Inode> {
        let home = self.at_home().filter(|home| sys::walk_path(&home.path).is_ok());
        let folders = home.iter().chain([bin]).flat_map(|bin| bin.path.ancestors());
        folders.filter_map(|path| Some(sys::identity(&itself(&sys::walk_path(path).ok()?).ok()?))).collect()
    }

    /// Can all of these be moved to the trash, and why not?
    pub fn offer(&self, tree: &Tree, items: &[Item], locked: &HashSet<Item>) -> Result<(), String> {
        let named = |i: Item| text::name(tree.path(i).as_os_str());
        if let Some(i) = items.iter().find(|i| self.around(&tree.root.join(tree.path(**i))).is_some()) {
            return Err(format!("{} in the trash", named(*i)));
        }
        // The user could not empty the trash any more.
        if let Some(i) = locked.iter().min() {
            return Err(format!("{} locked", named(*i)));
        }
        if let Some(i) = tree.unread_in(items) {
            return Err(format!("{}/ unreadable", named(i)));
        }
        let base = Base::new(tree);
        if let Some(i) = tree.apart_in(items) {
            let why = base.identify(tree, i, &tree.path(i)).err().unwrap_or_else(changed);
            return Err(format!("holds {}/, {}", named(i), reason(&why)));
        }
        let mut known: HashMap<u32, Result<HashSet<Inode>, String>> = HashMap::new();
        for i in items {
            let find = || {
                let (folder, _) = base.parent(tree, *i).map_err(|e| reason(&e))?;
                Ok(self.held_by(&self.find(&base.mounts, &folder)?))
            };
            let holders = match known.entry(i.dir).or_insert_with(find) {
                Ok(holders) => holders,
                Err(why) => return Err(why.clone()),
            };
            if holders.contains(&tree.identity(*i)) {
                return Err(format!("{}/ holds it", named(*i)));
            }
            // A folder has to be changed to be moved into another one.
            let shut = tree.entry(*i).is_dir() && base.parent(tree, *i).and_then(|(folder, name)| sys::reach_dir(folder.as_raw_fd(), &name)).is_ok_and(|f| sys::removable(&f) == Removable::None);
            if shut {
                return Err(format!("{}/ locked", named(*i)));
            }
        }
        Ok(())
    }

    /// What these free once the trash is emptied, if they free `alone` on their own. Data that is
    /// shared with something there already can go with them. That is not certain: nobody has asked
    /// yet whether all of the trash can be deleted.
    pub fn once_emptied(&self, tree: &Tree, items: &[Item], alone: Together) -> Together {
        let mut listed = Paths::new(tree);
        let bins = self.on_disks_of(tree).into_iter().filter_map(|bin| listed.listed(&bin.path.join(PARTS[0])));
        let there: Vec<Item> = bins.flat_map(|files| tree.children(tree.entry(files).dir).map(|(i, _)| i)).collect();
        if there.is_empty() {
            return alone;
        }
        let (before, after) = (tree.together(&there), tree.together(&[items, &there].concat()));
        let most = (after.frees + after.maybe).saturating_sub(before.frees + before.maybe);
        Together { maybe: most.saturating_sub(alone.frees).max(alone.maybe), ..alone }
    }

    /// Moves what `Base::identify` found to the trash. `ask` is called for each thing that has to
    /// stay, and for what could not be moved back after it had changed.
    pub fn take(&self, tree: &Tree, victims: &[Victim], progress: &Progress, ask: &mut dyn FnMut(&Path, &str) -> Answer) -> (Outcome, Vec<Moved>) {
        let (mut out, mut moved, mut skip_all) = (Outcome::default(), Vec::new(), false);
        // Thousands of files can have the same name.
        let mut numbers = HashMap::new();
        let mut base = Base::new(tree);
        for v in victims {
            out.stopped |= progress.stop.load(Ordering::Relaxed);
            if out.stopped {
                break;
            }
            if base.is_old() {
                base = Base::new(tree);
            }
            let (path, e) = match self.take_one(&base, tree, v, &mut numbers, progress) {
                Ok((m, None)) => {
                    progress.removed.fetch_add(1, Ordering::Relaxed);
                    out.gone.push(v.item);
                    moved.push(m);
                    continue;
                }
                Ok((m, Some(e))) => {
                    moved.push(m);
                    (v.path.clone(), other(format!("{}, in the trash now", reason(&e))))
                }
                Err((path, e)) if e.kind() == io::ErrorKind::NotFound && path == v.path => {
                    out.missing.push(v.item);
                    continue;
                }
                Err((_, e)) if e.kind() == io::ErrorKind::Interrupted => {
                    out.stopped = true;
                    break;
                }
                Err(refused) => refused,
            };
            let why = reason(&e);
            if !skip_all {
                match ask(&path, &why) {
                    Answer::Stop => out.stopped = true,
                    Answer::Skip => {}
                    Answer::SkipAll => skip_all = true,
                }
            }
            out.keep(path, why);
        }
        (out, moved)
    }

    /// The error in `Ok` is about something that changed at the last moment and could not be moved
    /// back.
    fn take_one(&self, base: &Base, tree: &Tree, v: &Victim, numbers: &mut HashMap<CString, u32>, progress: &Progress) -> Result<(Moved, Option<io::Error>), Refused> {
        // Only the item itself can be missing.
        let here = |e: io::Error| (v.path.clone(), e);
        let rest = |e: io::Error| (v.path.clone(), if e.kind() == io::ErrorKind::NotFound { changed() } else { e });
        if base.identify(tree, v.item, &v.path).map_err(here)? != v.identity {
            return Err(here(changed()));
        }
        let from = tree.root.join(&v.path);
        let (parent, name) = base.parent(tree, v.item).map_err(rest)?;
        only_scanned(base, tree, v, (&parent, &name), progress, true)?;
        let bin = self.find(&base.mounts, &parent).map_err(|why| here(other(format!("no trash, {why}"))))?;
        if self.around(&from).is_some() {
            return Err(here(other("in the trash")));
        }
        if v.identity.is_folder() && self.held_by(&bin).contains(&tree.identity(v.item)) {
            return Err(here(other("holds the trash")));
        }
        let on = place_of(&itself(&parent).map_err(rest)?);
        let (files, info) = bin.make(on).map_err(rest)?;
        let note = bin.note(&from);
        let number = numbers.entry(name.clone()).or_insert(1);
        for n in *number.. {
            *number = n;
            let new = new_name(&name, n).map_err(rest)?;
            let note_name = note_name(new.to_bytes()).map_err(rest)?;
            // The note comes first and reserves the name.
            let mut file = match sys::make_file(&info, &note_name) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                other => other.map_err(rest)?,
            };
            let forget = || drop(sys::unlink(info.as_raw_fd(), &note_name, 0));
            // Without the note on the disk, nobody would know after a crash where this was.
            if let Err(e) = file.write_all(&note).and_then(|()| file.sync_all()).and_then(|()| sys::rename_new(&parent, &name, &files, &new)) {
                forget();
                if e.kind() == io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(rest(e));
            }
            // Something can have taken its name or come into it after the first look. Now nobody
            // finds it at its old place any more.
            let now = Found::at(&files, &new).map(|now| now.id);
            let same = if now.as_ref().is_ok_and(|now| *now == v.identity) { Ok(()) } else { Err(here(changed())) };
            let looked = same.and_then(|()| only_scanned(base, tree, v, (&files, &new), progress, false));
            let moved = Moved { bin, name: OsString::from_vec(new.to_bytes().to_vec()), from, identity: now.unwrap_or(v.identity) };
            let Err((path, e)) = looked else { return Ok((moved, None)) };
            return match sys::rename_new(&files, &new, &parent, &name) {
                Ok(()) => {
                    forget();
                    Err((path, e))
                }
                // The place it was at can be what is missing.
                Err(_) if Found::at(&files, &new).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) => {
                    forget();
                    Err(here(changed()))
                }
                Err(_) => Ok((moved, Some(e))),
            };
        }
        unreachable!("there are more names than files")
    }

    /// The trash folders that are there on the disks of this scan.
    fn on_disks_of(&self, tree: &Tree) -> Vec<Bin> {
        let is_there = |bin: &Bin, mount: &dyn Fn(u64) -> bool| bin.open().and_then(|(files, _)| itself(&files)).is_ok_and(|st| mount(st.stx_mnt_id));
        let mut bins: Vec<Bin> = self.at_home().into_iter().filter(|bin| is_there(bin, &|id| tree.mounts.iter().any(|m| m.id == id))).collect();
        for m in &tree.mounts {
            let tops = Self::at_top(Path::new(OsStr::from_bytes(&m.target)));
            bins.extend(tops.filter(|bin| is_there(bin, &|id| id == m.id)));
        }
        bins
    }

    /// Scans the trash of the disks of this scan.
    pub fn contents(&self, of: &Tree, opt: &Options, progress: &scan::Progress) -> io::Result<Contents> {
        let (top, bins) = (Path::new("/"), self.on_disks_of(of));
        let mut only = Only::default();
        let files = |bin: &Bin| bin.path.join(PARTS[0]);
        bins.iter().for_each(|bin| only.add(&files(bin)));
        let tree = scan_only(sys::walk_path(top)?, top.to_owned(), top, Some(&only), opt, progress)?;
        let bins: Vec<(u32, Bin)> = bins.into_iter().filter_map(|bin| Some((Paths::new(&tree).listed(&files(&bin)).map(|i| tree.entry(i).dir)?, bin))).collect();
        let mut notes = HashMap::new();
        for (dir, bin) in &bins {
            let Ok((_, info)) = bin.open() else { continue };
            notes.extend(tree.children(*dir).map(|(i, _)| (i, bin.note_of(&info, tree.name(i).as_bytes()))));
        }
        Ok(Contents { tree, bins, notes })
    }

    /// Removes the note of something that was deleted from the trash. Returns its path.
    pub fn forget(&self, path: &Path) -> Option<PathBuf> {
        let trash = self.around(path)?;
        let name = path.strip_prefix(trash.join(PARTS[0])).ok().filter(|name| name.iter().count() == 1)?;
        let gone = std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
        let note = note_name(name.as_os_str().as_bytes()).ok()?;
        let (_, info) = Bin { path: trash.to_owned(), top: None }.open().ok().filter(|_| gone)?;
        sys::unlink(info.as_raw_fd(), &note, 0).ok()?;
        Some(trash.join(PARTS[1]).join(OsStr::from_bytes(note.to_bytes())))
    }
}

impl Moved {
    /// Where it is now.
    pub fn path(&self) -> PathBuf {
        self.bin.path.join(PARTS[0]).join(&self.name)
    }

    pub fn note(&self) -> PathBuf {
        self.bin.path.join(PARTS[1]).join(OsStr::from_bytes(note_name(self.name.as_bytes()).unwrap_or_default().to_bytes()))
    }

    pub(crate) fn is_there(&self) -> bool {
        std::fs::symlink_metadata(self.path()).is_ok()
    }

    /// Moves it back to where it was, if nothing is there now.
    pub fn put_back(&self) -> io::Result<()> {
        let (files, info) = self.bin.open()?;
        let name = CString::new(self.name.as_bytes())?;
        match Found::at(&files, &name) {
            Ok(now) if now.id == self.identity => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(other("not in the trash any more")),
            _ => return Err(changed()),
        }
        // It can have come back and gone to the trash again, from another place.
        let own = self.bin.read(&self.bin.note(&self.from)).from;
        if self.bin.note_of(&info, self.name.as_bytes()).from.is_some_and(|from| own != Some(from)) {
            return Err(other("from another folder now"));
        }
        let (Some(folder), Some(was)) = (self.from.parent(), self.from.file_name()) else { return Err(denied()) };
        let to = sys::walk_path(folder).map_err(|e| match e.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => other("its folder is gone"),
            _ => e,
        })?;
        let was = CString::new(was.as_bytes())?;
        sys::rename_new(&files, &name, &to, &was).map_err(|e| match e.raw_os_error() {
            Some(libc::EEXIST) => other("another one is there now"),
            Some(libc::EXDEV) => other("on another disk now"),
            _ => e,
        })?;
        // Something else can have taken its name in the trash after the look.
        if Found::at(&to, &was).is_ok_and(|now| now.id != self.identity) {
            let back = sys::rename_new(&to, &was, &files, &name);
            return Err(if back.is_err() && Found::at(&to, &was).is_ok() { other("another one came back") } else { changed() });
        }
        let _ = sys::unlink(info.as_raw_fd(), &note_name(self.name.as_bytes())?, 0);
        Ok(())
    }
}

/// A folder goes to the trash as a whole. So all that is in it has to be what the scan saw, as for
/// a delete, and the user has to be able to empty it later. `(parent, name)` is where it is now.
fn only_scanned(base: &Base, tree: &Tree, v: &Victim, (parent, name): (&OwnedFd, &CStr), progress: &Progress, counts: bool) -> Result<(), Refused> {
    if !tree.entry(v.item).is_dir() {
        return Ok(());
    }
    let top = |e: io::Error| (v.path.clone(), if e.kind() == io::ErrorKind::NotFound { changed() } else { e });
    let above = Found::at(parent, c"").map_err(top)?.id;
    let mut dents = Dents::default();
    let mut to_do = vec![(Rc::new(parent.try_clone().map_err(top)?), name.to_owned(), above, v.item, v.path.clone())];
    while let Some((folder, name, above, item, path)) = to_do.pop() {
        if progress.stop.load(Ordering::Relaxed) {
            return Err((path, io::ErrorKind::Interrupted.into()));
        }
        let here = |e: io::Error| (path.clone(), if e.kind() == io::ErrorKind::NotFound { changed() } else { e });
        let fd = Rc::new(sys::open_dir(folder.as_raw_fd(), &name).map_err(here)?);
        let now = Found::at(&fd, c"").map_err(here)?;
        base.check(tree, &above, &now, item).map_err(here)?;
        let shut = sys::removable(&fd) == Removable::None;
        let known: HashMap<&[u8], Item> = tree.children(tree.entry(item).dir).map(|(i, _)| (tree.name(i).as_bytes(), i)).collect();
        while dents.fill(fd.as_raw_fd()).map_err(here)? {
            for name in dents.names() {
                let Some(i) = known.get(name.to_bytes()) else { return Err(here(other("holds files made after the scan"))) };
                // An empty folder can go whatever its rights are.
                if shut {
                    return Err(here(denied()));
                }
                progress.removed.fetch_add(counts as u64, Ordering::Relaxed);
                let path = || path.join(tree.name(*i));
                if tree.entry(*i).is_dir() {
                    to_do.push((fd.clone(), name.to_owned(), now.id, *i, path()));
                    continue;
                }
                match Found::at(&fd, name).and_then(|file| base.check(tree, &now.id, &file, *i)) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err((path(), e)),
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// Looks again at whole paths where something came or went: which items `tree` lists there, and
/// scans of what is there now. For `Tree::update`.
pub fn changes(tree: &Tree, paths: &[PathBuf], opt: &Options, progress: &scan::Progress) -> (Vec<Item>, Vec<(u32, Tree)>) {
    if paths.is_empty() {
        return Default::default();
    }
    let mut listed = Paths::new(tree);
    let gone: HashSet<Item> = paths.iter().filter_map(|path| listed.listed(path)).collect();
    let mut folders: HashMap<u32, (Only, bool)> = HashMap::new();
    for (dir, name) in paths.iter().filter_map(|path| listed.place_for(path, &gone)) {
        let (only, deep) = folders.entry(dir).or_default();
        only.add(Path::new(&name));
        *deep |= std::fs::symlink_metadata(tree.full_path(dir).join(name)).is_ok_and(|m| m.is_dir());
    }
    let base = Base::new(tree);
    let scan = |(dir, (only, deep)): (u32, (Only, bool))| {
        let (at, folder) = base.way(tree, dir).ok()?;
        // Files alone are nothing to share between threads, and it takes long to start them.
        let opt = Options { threads: if deep { opt.threads } else { 1 }, ..*opt };
        let new = scan_only(folder, tree.full_path(dir), &tree.root, Some(&only), &opt, progress).ok().filter(|_| at == dir)?;
        Some((dir, new))
    };
    let new = folders.into_iter().filter_map(scan).collect();
    (gone.into_iter().collect(), new)
}
