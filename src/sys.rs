//! Thin wrappers over the Linux calls the scanner needs.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::mem::MaybeUninit;
use std::ops::Range;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CWD: RawFd = libc::AT_FDCWD;

fn open(at: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::openat(at, name.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Opens the directory a scan starts from. A symlink given by the user is followed.
pub fn open_root(path: &CStr) -> io::Result<OwnedFd> {
    open(CWD, path, libc::O_RDONLY | libc::O_DIRECTORY)
}

pub fn open_dir(at: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    open(at, name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)
}

/// Opens the folder that `names` lead to from `from`, one name at a time and never
/// through a symlink. Good for reaching what is in the folder, not for listing it.
pub fn walk<'a>(from: OwnedFd, names: impl IntoIterator<Item = &'a OsStr>) -> io::Result<OwnedFd> {
    names.into_iter().try_fold(from, |fd, name| step(&fd, name))
}

/// One step of `walk`.
pub fn step(from: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
    reach_dir(from.as_raw_fd(), &CString::new(name.as_bytes())?)
}

/// As `open_dir` for a folder that nobody has to list, which takes no right to read it.
pub fn reach_dir(at: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    open(at, name, libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
}

/// As `walk`, for a path without symlinks from the top.
pub fn walk_path(path: &Path) -> io::Result<OwnedFd> {
    let top = open(CWD, c"/", libc::O_PATH | libc::O_DIRECTORY)?;
    walk(top, path.iter().filter(|name| *name != "/"))
}

/// Opens a regular file to ask where its data lives. Nothing is read from it.
pub fn open_file(at: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
    match open(at, name, flags | libc::O_NOATIME) {
        // O_NOATIME is only allowed on files the caller owns.
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => open(at, name, flags),
        other => other,
    }
}

pub fn statx(at: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<libc::statx> {
    let mut out = MaybeUninit::<libc::statx>::zeroed();
    let mask = libc::STATX_BASIC_STATS | libc::STATX_MNT_ID | libc::STATX_BTIME;
    let flags = flags | libc::AT_NO_AUTOMOUNT;
    if unsafe { libc::statx(at, name.as_ptr(), flags, mask, out.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { out.assume_init() })
}

pub fn device(st: &libc::statx) -> u64 {
    libc::makedev(st.stx_dev_major, st.stx_dev_minor)
}

/// Does another program have this file open, or mapped into its memory? `None` where nobody says,
/// as for files of other users.
///
/// Linux grants a write lease only to the one program that has the file open. It is given back
/// at once. Should somebody open the file in between, SIGURG comes, which does nothing.
///
/// Whoever lists the open files of trdu itself (`lsof`) keeps one that it closes just then for a
/// moment. Only what is still open a little later is open.
pub fn in_use(file: &OwnedFd) -> Option<bool> {
    const F_SETSIG: libc::c_int = 10;
    let set = |what, value: libc::c_int| match unsafe { libc::fcntl(file.as_raw_fd(), what, value) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    };
    set(F_SETSIG, libc::SIGURG).ok()?;
    for wait in [0, 1, 2] {
        std::thread::sleep(std::time::Duration::from_millis(wait));
        match set(libc::F_SETLEASE, libc::F_WRLCK as libc::c_int) {
            Ok(()) => {
                let _ = set(libc::F_SETLEASE, libc::F_UNLCK as libc::c_int);
                return Some(false);
            }
            Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => {}
            Err(_) => return None,
        }
    }
    Some(true)
}

/// Nanoseconds since 1970.
pub fn now() -> i128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i128)
}

fn nanoseconds(t: libc::statx_timestamp) -> i128 {
    t.tv_sec as i128 * 1_000_000_000 + t.tv_nsec as i128
}

/// When a file was made, in nanoseconds since 1970. 0 where the filesystem does not say.
pub fn born(st: &libc::statx) -> i128 {
    if st.stx_mask & libc::STATX_BTIME != 0 { nanoseconds(st.stx_btime) } else { 0 }
}

/// When the content of a file was changed, in seconds since 1970.
pub fn modified(st: &libc::statx) -> u32 {
    st.stx_mtime.tv_sec.clamp(0, u32::MAX as i64) as u32
}

/// When a file last changed in any way. Unlike the date of its content nobody can set it.
pub fn changed(st: &libc::statx) -> i128 {
    nanoseconds(st.stx_ctime)
}

/// Device and inode number, and whether it is a folder.
pub fn identity(st: &libc::statx) -> (u64, u64, bool) {
    (device(st), st.stx_ino, st.stx_mode as u32 & libc::S_IFMT == libc::S_IFDIR)
}

/// Waits for a key, a signal or the end of the time. Fails once the terminal is closed.
pub fn wait_for_key(time: Duration) -> io::Result<()> {
    let mut p = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    let ready = unsafe { libc::poll(&raw mut p, 1, time.as_millis() as libc::c_int) } > 0;
    match ready && p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        true => Err(io::ErrorKind::BrokenPipe.into()),
        false => Ok(()),
    }
}

/// Whose files can be taken out of a folder.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Removable {
    All,
    /// As in `/tmp`.
    Own,
    None,
}

fn allows(folder: &OwnedFd, what: libc::c_int) -> bool {
    unsafe { libc::faccessat(folder.as_raw_fd(), c".".as_ptr(), what, libc::AT_EACCESS) == 0 }
}

/// Can what is in a folder be listed?
pub fn is_readable(folder: &OwnedFd) -> bool {
    allows(folder, libc::R_OK)
}

pub fn removable(folder: &OwnedFd) -> Removable {
    match statx(folder.as_raw_fd(), c"", libc::AT_EMPTY_PATH) {
        Ok(st) if !allows(folder, libc::W_OK | libc::X_OK) || is_fixed(&st) => Removable::None,
        Ok(st) if st.stx_mode as u32 & libc::S_ISVTX != 0 && !is_own(&st) => Removable::Own,
        _ => Removable::All,
    }
}

/// Made unchangeable with `chattr`, also for root.
pub fn is_fixed(st: &libc::statx) -> bool {
    st.stx_attributes & (libc::STATX_ATTR_IMMUTABLE | libc::STATX_ATTR_APPEND) as u64 != 0
}

/// A folder that this variable names, or the usual place of it in the home folder.
pub fn user_folder(variable: &str, usual: &str) -> Option<PathBuf> {
    let folder = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    folder(variable).or_else(|| Some(folder("HOME")?.join(usual)))
}

/// The user this program runs as.
pub fn me() -> u32 {
    unsafe { libc::geteuid() }
}

pub fn is_own(st: &libc::statx) -> bool {
    me() == 0 || st.stx_uid == me()
}

/// Says when something is mounted or unmounted.
pub struct MountWatch(Option<std::fs::File>);

impl MountWatch {
    pub fn start() -> Self {
        Self(std::fs::File::open("/proc/self/mountinfo").ok())
    }

    /// Did that happen since the last call?
    pub fn changed(&self) -> bool {
        let Some(file) = &self.0 else { return false };
        let mut p = libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLPRI, revents: 0 };
        unsafe { libc::poll(&raw mut p, 1, 0) > 0 }
    }
}

/// Moves a file or folder on its disk. Fails if something has the new name.
pub fn rename_new(from: &OwnedFd, name: &CStr, to: &OwnedFd, new: &CStr) -> io::Result<()> {
    match unsafe { libc::renameat2(from.as_raw_fd(), name.as_ptr(), to.as_raw_fd(), new.as_ptr(), libc::RENAME_NOREPLACE) } {
        0 => Ok(()),
        // Some network filesystems can only replace what is there.
        _ if io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) => Err(io::Error::other("no safe move on this filesystem")),
        _ => Err(io::Error::last_os_error()),
    }
}

/// A new folder that only this user can enter.
pub fn make_dir(at: &OwnedFd, name: &CStr) -> io::Result<()> {
    match unsafe { libc::mkdirat(at.as_raw_fd(), name.as_ptr(), 0o700) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// A new file that only this user can read. Fails if something has the name.
pub fn make_file(at: &OwnedFd, name: &CStr) -> io::Result<std::fs::File> {
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    match unsafe { libc::openat(at.as_raw_fd(), name.as_ptr(), flags, 0o600) } {
        fd if fd >= 0 => Ok(unsafe { std::fs::File::from_raw_fd(fd) }),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn unlink(parent: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    match unsafe { libc::unlinkat(parent, name.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Removes the last names of files and hears from the kernel whether the files went with them.
pub struct LastNames(Option<std::fs::File>);

impl LastNames {
    pub fn start() -> Self {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        Self((fd >= 0).then(|| unsafe { std::fs::File::from_raw_fd(fd) }))
    }

    /// `Some(false)` if the data is still there because somebody holds the file. That can also
    /// be a handle or a container, which `in_use` does not see. `None` if nobody can say.
    pub fn remove(&self, folder: RawFd, name: &CStr) -> io::Result<Option<bool>> {
        let watch = self.0.as_ref().and_then(|events| {
            let mut path = format!("/proc/self/fd/{folder}/").into_bytes();
            path.extend_from_slice(name.to_bytes());
            let path = CString::new(path).ok()?;
            let id = unsafe { libc::inotify_add_watch(events.as_raw_fd(), path.as_ptr(), libc::IN_DELETE_SELF | libc::IN_DONT_FOLLOW) };
            (id >= 0).then_some((events, id))
        });
        let removed = unlink(folder, name, 0);
        let went = watch.map(|(events, id)| {
            let went = removed.is_ok() && Self::heard(events, id);
            if !went {
                unsafe { libc::inotify_rm_watch(events.as_raw_fd(), id) };
            }
            went
        });
        removed.map(|()| went)
    }

    /// Who lists the open files of trdu can keep this one for a moment, as in `in_use`.
    fn heard(events: &std::fs::File, id: libc::c_int) -> bool {
        let mut p = libc::pollfd { fd: events.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // The watch, what happened, and two more numbers. No name comes for a file.
        let mut all = [[0_u32; 4]; 64];
        loop {
            let size = unsafe { libc::read(events.as_raw_fd(), (&raw mut all).cast(), size_of_val(&all)) };
            if size <= 0 {
                if unsafe { libc::poll(&raw mut p, 1, 3) } > 0 {
                    continue;
                }
                return false;
            }
            let new = &all[..size as usize / size_of_val(&all[0])];
            if new.iter().any(|[of, what, ..]| *of as libc::c_int == id && what & libc::IN_DELETE_SELF != 0) {
                return true;
            }
        }
    }
}

/// The figures of `df`.
#[derive(Clone, Copy, Debug)]
pub struct Space {
    pub size: u64,
    pub used: u64,
    /// What an ordinary user can still write.
    pub free: u64,
    /// Free, and kept for root or for the filesystem's own tables.
    pub reserved: u64,
}

pub fn space(path: &CStr) -> Option<Space> {
    let mut s = MaybeUninit::<libc::statvfs>::zeroed();
    if unsafe { libc::statvfs(path.as_ptr(), s.as_mut_ptr()) } != 0 {
        return None;
    }
    let s = unsafe { s.assume_init() };
    let bytes = |blocks: u64| blocks * s.f_frsize;
    Some(Space {
        size: bytes(s.f_blocks),
        used: bytes(s.f_blocks.saturating_sub(s.f_bfree)),
        free: bytes(s.f_bavail),
        reserved: bytes(s.f_bfree.saturating_sub(s.f_bavail)),
    })
}

/// One kind of space on btrfs: data, tables, or the reserve.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SpaceGroup {
    flags: u64,
    pub total: u64,
    /// Without counting copies.
    pub used: u64,
}

impl SpaceGroup {
    pub fn data(&self) -> bool {
        self.flags & 1 != 0
    }
    pub fn reserve(&self) -> bool {
        self.flags & (1 << 49) != 0
    }
    /// How many times each block is stored. Parity is left out, as `df` does.
    pub fn copies(&self) -> u64 {
        const RAID1: u64 = 1 << 4;
        const DUP: u64 = 1 << 5;
        const RAID10: u64 = 1 << 6;
        const RAID1C3: u64 = 1 << 9;
        const RAID1C4: u64 = 1 << 10;
        match self.flags {
            f if f & RAID1C4 != 0 => 4,
            f if f & RAID1C3 != 0 => 3,
            f if f & (RAID1 | DUP | RAID10) != 0 => 2,
            _ => 1,
        }
    }
}

/// How btrfs divides its space. Needs no root. Fails on any other filesystem.
pub fn btrfs_space(dir: &OwnedFd) -> io::Result<Vec<SpaceGroup>> {
    const BTRFS_IOC_SPACE_INFO: libc::Ioctl = 0xC010_9414_u32 as libc::Ioctl;
    const GROUPS: usize = 32;
    #[repr(C)]
    struct Args {
        slots: u64,
        found: u64,
        groups: [SpaceGroup; GROUPS],
    }
    let mut args = Args { slots: GROUPS as u64, found: 0, groups: [SpaceGroup::default(); GROUPS] };
    if unsafe { libc::ioctl(dir.as_raw_fd(), BTRFS_IOC_SPACE_INFO, &raw mut args) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(args.groups[..(args.found as usize).min(GROUPS)].to_vec())
}

fn local(seconds: i64) -> libc::tm {
    let mut out = MaybeUninit::<libc::tm>::zeroed();
    unsafe {
        libc::localtime_r(&seconds, out.as_mut_ptr());
        out.assume_init()
    }
}

/// Year, month and day in the local time zone.
pub fn local_date(seconds: u32) -> (i32, i32, i32) {
    let tm = local(seconds as i64);
    (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

/// Now, in the local time zone: `2026-12-22T13:05:11`.
pub fn local_time() -> String {
    let tm = local((now() / 1_000_000_000) as i64);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Lets a wide tree keep one descriptor open per directory in progress.
pub fn raise_fd_limit() {
    unsafe {
        let mut lim = MaybeUninit::<libc::rlimit>::zeroed().assume_init();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
            lim.rlim_cur = lim.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
    }
}

/// Reusable buffer for `getdents64`.
pub struct Dents {
    buf: Box<[u64]>,
    len: usize,
}

impl Default for Dents {
    fn default() -> Self {
        Self { buf: vec![0; 64 * 1024 / 8].into(), len: 0 }
    }
}

impl Dents {
    /// Fills the buffer with the next entries; `false` at the end of the directory.
    pub fn fill(&mut self, dir: RawFd) -> io::Result<bool> {
        let size = self.buf.len() * 8;
        let n = unsafe { libc::syscall(libc::SYS_getdents64, dir, self.buf.as_mut_ptr(), size) };
        if n < 0 {
            self.len = 0;
            return Err(io::Error::last_os_error());
        }
        self.len = n as usize;
        Ok(n > 0)
    }

    /// Names in the buffer, without `.` and `..`.
    pub fn names(&self) -> impl Iterator<Item = &CStr> {
        // d_ino u64, d_off u64, d_reclen u16, d_type u8, then the name and a NUL.
        const NAME: usize = 19;
        let bytes = unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), self.len) };
        let mut at = 0;
        std::iter::from_fn(move || {
            while at < bytes.len() {
                let rec = u16::from_ne_bytes([bytes[at + 16], bytes[at + 17]]) as usize;
                let name = CStr::from_bytes_until_nul(&bytes[at + NAME..at + rec]).ok();
                at += rec;
                match name {
                    Some(n) if n != c"." && n != c".." => return Some(n),
                    _ => {}
                }
            }
            None
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Extent {
    pub logical: u64,
    pub physical: u64,
    pub length: u64,
    reserved64: [u64; 2],
    pub flags: u32,
    reserved: [u32; 3],
}

impl Extent {
    const LAST: u32 = 0x1;
    const ENCODED: u32 = 0x8;
    const INLINE: u32 = 0x200;
    const SHARED: u32 = 0x2000;

    /// Compressed: `length` is the size before compression.
    pub fn encoded(&self) -> bool {
        self.flags & Self::ENCODED != 0
    }
    /// Stored inside the filesystem's metadata.
    pub fn inline(&self) -> bool {
        self.flags & Self::INLINE != 0
    }
    /// Its place on the disk is known. New data has none until it is written.
    pub fn placed(&self) -> bool {
        const UNKNOWN: u32 = 2;
        const DELALLOC: u32 = 4;
        self.flags & (UNKNOWN | DELALLOC) == 0 && !self.inline()
    }
    /// Also referenced from somewhere else.
    pub fn shared(&self) -> bool {
        self.flags & Self::SHARED != 0
    }
}

const EXTENTS: usize = 256;

#[repr(C)]
struct Fiemap {
    start: u64,
    length: u64,
    flags: u32,
    mapped: u32,
    count: u32,
    reserved: u32,
    extents: [Extent; EXTENTS],
}

/// Reusable buffer for `FS_IOC_FIEMAP`.
pub struct ExtentMap(Box<Fiemap>);

impl Default for ExtentMap {
    fn default() -> Self {
        Self(Box::new(Fiemap {
            start: 0,
            length: 0,
            flags: 0,
            mapped: 0,
            count: 0,
            reserved: 0,
            extents: [Extent::default(); EXTENTS],
        }))
    }
}

impl ExtentMap {
    /// Every piece of a file. With `written` the file is written to disk first: without it, data
    /// that was overwritten a moment ago is still listed at its old place.
    pub fn each(&mut self, file: &OwnedFd, written: bool, f: impl FnMut(&Extent)) -> io::Result<()> {
        self.each_in(file, written, 0..u64::MAX, f)
    }

    /// The same for the pieces that reach into a part of the file.
    pub fn each_in(&mut self, file: &OwnedFd, written: bool, part: Range<u64>, mut f: impl FnMut(&Extent)) -> io::Result<()> {
        const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
        const FIEMAP_FLAG_SYNC: u32 = 1;
        let mut start = part.start;
        loop {
            let m = &mut *self.0;
            (m.start, m.length, m.flags) = (start, part.end - start, if written && start == part.start { FIEMAP_FLAG_SYNC } else { 0 });
            (m.mapped, m.count) = (0, EXTENTS as u32);
            if unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &raw mut *m) } < 0 {
                return Err(io::Error::last_os_error());
            }
            let got = &m.extents[..(m.mapped as usize).min(EXTENTS)];
            got.iter().for_each(&mut f);
            let Some(last) = got.last() else { return Ok(()) };
            let next = last.logical.saturating_add(last.length);
            if last.flags & Extent::LAST != 0 || next <= start || next >= part.end {
                return Ok(());
            }
            start = next;
        }
    }
}

/// Makes the terminal the standard input.
pub fn keys_from_terminal() -> io::Result<()> {
    let terminal = std::fs::File::open("/dev/tty")?;
    // SAFETY: both are open, and nothing here holds on to the old standard input.
    if unsafe { libc::dup2(terminal.as_raw_fd(), libc::STDIN_FILENO) } < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;

    fn sample(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("trdu-{name}-{}", std::process::id()));
        std::fs::write(&path, "x").unwrap();
        path
    }

    #[test]
    fn a_file_is_in_use_while_somebody_has_it_open() {
        let path = sample("lease");
        let ask = |path: &Path| in_use(&File::open(path).unwrap().into());
        assert_eq!(ask(&path), Some(false));
        let other = File::open(&path).unwrap();
        assert_eq!(ask(&path), Some(true));
        drop(other);
        assert_eq!(ask(&path), Some(false));
        std::fs::remove_file(path).unwrap();
        // Of files of other users only root is told.
        let theirs = Path::new("/usr/bin/env");
        if std::os::unix::fs::MetadataExt::uid(&theirs.metadata().unwrap()) != unsafe { libc::geteuid() } {
            assert_eq!(ask(theirs), None);
        }
    }

    /// Who lists the open files of a program keeps those it closes just then for a moment.
    #[test]
    fn a_list_of_open_files_opens_none() {
        let path = sample("listed");
        let wrong = || std::thread::scope(|s| {
            let asks = s.spawn(|| (0..200_000).filter(|_| in_use(&File::open(&path).unwrap().into()) != Some(false)).count());
            while !asks.is_finished() {
                let open = std::fs::read_dir("/proc/self/fd").unwrap().flatten();
                open.for_each(|f| drop(std::fs::metadata(f.path())));
            }
            asks.join().unwrap()
        });
        // On a busy machine the moment can be a long one, but not every time.
        assert!((0..3).any(|_| wrong() == 0));
        std::fs::remove_file(path).unwrap();
    }

    /// The same for a file that goes.
    #[test]
    fn a_list_of_open_files_keeps_no_data() {
        let path = sample("gone");
        let folder = open_root(&CString::new(path.parent().unwrap().as_os_str().as_bytes()).unwrap()).unwrap();
        let name = CString::new(path.file_name().unwrap().as_bytes()).unwrap();
        let names = LastNames::start();
        let kept = || std::thread::scope(|s| {
            let asks = s.spawn(|| (0..50_000).filter(|_| {
                std::fs::write(&path, "x").unwrap();
                drop(File::open(&path).unwrap());
                names.remove(folder.as_raw_fd(), &name).unwrap() != Some(true)
            }).count());
            let list = || while !asks.is_finished() {
                let open = std::fs::read_dir("/proc/self/fd").unwrap().flatten();
                open.for_each(|f| drop(std::fs::metadata(f.path())));
            };
            std::thread::scope(|s| (0..4).for_each(|_| drop(s.spawn(list))));
            asks.join().unwrap()
        });
        assert!((0..3).any(|_| kept() == 0));
    }

    /// A user can have used up what the kernel allows. The file goes anyway.
    #[test]
    fn a_last_name_goes_without_being_watched() {
        let path = std::env::temp_dir().join(format!("trdu-last-name-{}", std::process::id()));
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        for (names, said) in [(LastNames::start(), Some(true)), (LastNames(None), None)] {
            std::fs::write(&path, "x").unwrap();
            let folder = open_root(&CString::new(path.parent().unwrap().as_os_str().as_bytes()).unwrap()).unwrap();
            assert_eq!(names.remove(folder.as_raw_fd(), &CString::new(path.file_name().unwrap().as_bytes()).unwrap()).unwrap(), said);
            assert!(!path.exists(), "{name:?}");
        }
    }

    /// Who opens the file just then has the kernel send a signal, which ends most programs.
    #[test]
    fn asking_who_has_a_file_open_survives_the_answer() {
        let path = sample("signal");
        let open = |path: &Path| File::options().write(true).custom_flags(libc::O_NONBLOCK).open(path);
        std::thread::scope(|s| {
            let asks = s.spawn(|| (0..2_000).for_each(|_| drop(File::open(&path).map(|f| in_use(&f.into())))));
            while !asks.is_finished() {
                drop(open(&path));
            }
        });
        std::fs::remove_file(path).unwrap();
    }
}
