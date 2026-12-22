//! Where tests put their files.

use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// True where nothing but `/sandbox` can be written, see `sandbox/enter`.
pub fn sandboxed() -> bool {
    Path::new("/sandbox/.trdu-sandbox").exists()
}

/// A new folder for one test.
pub fn place(name: &str) -> PathBuf {
    let base = if sandboxed() { Path::new("/sandbox") } else { Path::new(env!("CARGO_TARGET_TMPDIR")) };
    let path = base.join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

/// As `place`, for a test that has trdu delete files. There is none outside the sandbox.
#[allow(dead_code)]
pub fn place_to_delete(name: &str) -> Option<PathBuf> {
    if sandboxed() {
        return Some(place(name));
    }
    assert!(std::env::var_os("TRDU_TEST_ALL").is_none(), "tests that delete need sandbox/enter and bubblewrap");
    eprintln!("skipped: not in the sandbox");
    None
}

// The next two do without `btrfs` and `cp`. A test that starts a program lends it, for a moment,
// all files that other tests have open, and those count as open then.

/// A new btrfs subvolume. False on other filesystems.
#[allow(dead_code)]
pub fn subvolume(at: &Path) -> bool {
    const BTRFS_IOC_SUBVOL_CREATE: u32 = 0x5000_940E;
    #[repr(C)]
    struct Args {
        fd: i64,
        name: [u8; 4088],
    }
    let mut args = Args { fd: 0, name: [0; 4088] };
    let name = at.file_name().unwrap().as_bytes();
    args.name[..name.len()].copy_from_slice(name);
    let parent = File::open(at.parent().unwrap()).unwrap();
    unsafe { libc::ioctl(parent.as_raw_fd(), BTRFS_IOC_SUBVOL_CREATE as _, &raw const args) == 0 }
}

/// A copy that shares all its data. False where the filesystem cannot do that.
#[allow(dead_code)]
pub fn reflink(from: &Path, to: &Path) -> bool {
    let (from, to) = (File::open(from).unwrap(), File::create(to).unwrap());
    let done = unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE as _, from.as_raw_fd()) } == 0;
    to.sync_all().unwrap();
    done
}

/// Mounts a folder at another place, or a new memory filesystem of 64 MiB.
#[allow(dead_code)]
pub fn mount(from: Option<&Path>, to: &Path) -> bool {
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).unwrap();
    let to = c(to);
    let done = unsafe {
        match from.map(c) {
            Some(from) => libc::mount(from.as_ptr(), to.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null()),
            None => libc::mount(c"none".as_ptr(), to.as_ptr(), c"tmpfs".as_ptr(), 0, c"size=64m".as_ptr().cast()),
        }
    } == 0;
    assert!(done || std::env::var_os("TRDU_TEST_ALL").is_none(), "cannot mount: {}", io::Error::last_os_error());
    done
}

#[allow(dead_code)]
pub fn unmount(at: &Path) {
    let path = CString::new(at.as_os_str().as_bytes()).unwrap();
    // Busy for the moment in which another test looks at all mounts.
    let done = (0..100).any(|_| {
        let done = unsafe { libc::umount2(path.as_ptr(), 0) } == 0;
        if !done {
            std::thread::sleep(Duration::from_millis(10));
        }
        done
    });
    assert!(done, "cannot unmount {}: {}", at.display(), io::Error::last_os_error());
}
