//! Thin wrappers over the Linux calls the scanner needs.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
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
    let name = CString::new(name.as_bytes())?;
    open(from.as_raw_fd(), &name, libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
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

/// Nanoseconds since 1970.
pub fn now() -> i128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i128)
}

/// When a file was made, in nanoseconds since 1970. 0 where the filesystem does not say.
pub fn born(st: &libc::statx) -> i128 {
    let known = st.stx_mask & libc::STATX_BTIME != 0;
    if known { st.stx_btime.tv_sec as i128 * 1_000_000_000 + st.stx_btime.tv_nsec as i128 } else { 0 }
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

/// Year, month and day in the local time zone.
pub fn local_date(seconds: u32) -> (i32, i32, i32) {
    let t = seconds as libc::time_t;
    let mut out = MaybeUninit::<libc::tm>::zeroed();
    let tm = unsafe {
        libc::localtime_r(&t, out.as_mut_ptr());
        out.assume_init()
    };
    (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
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
    pub fn each(&mut self, file: &OwnedFd, mut f: impl FnMut(&Extent)) -> io::Result<()> {
        const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
        let mut start = 0;
        loop {
            let m = &mut *self.0;
            (m.start, m.length, m.flags) = (start, u64::MAX - start, 0);
            (m.mapped, m.count) = (0, EXTENTS as u32);
            if unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &raw mut *m) } < 0 {
                return Err(io::Error::last_os_error());
            }
            let got = &m.extents[..(m.mapped as usize).min(EXTENTS)];
            got.iter().for_each(&mut f);
            let Some(last) = got.last() else { return Ok(()) };
            let next = last.logical.saturating_add(last.length);
            if last.flags & Extent::LAST != 0 || next <= start {
                return Ok(());
            }
            start = next;
        }
    }
}
