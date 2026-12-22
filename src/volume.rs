//! What a filesystem says about itself, to set beside what a scan found on it.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::mounts::Mounts;
use crate::sys::{self, Space};

pub struct Volume {
    pub space: Space,
    /// The filesystem's own tables with every copy of them. 0 where it does not say.
    pub metadata: u64,
    /// Deleted files that a program still has open.
    pub held: u64,
    /// The programs that hold them, the one with the most first.
    pub holders: Vec<(String, u64)>,
    /// Programs of other users could not be looked at.
    pub partly: bool,
}

impl Volume {
    /// Looks at the filesystem with this number (`Mounts::filesystem`) that `path` is on.
    pub fn read(path: &Path, filesystem: u32) -> Option<Self> {
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let space = sys::space(&path)?;
        let metadata = metadata(&path).unwrap_or(0);
        let mut found = Held { filesystem, mounts: Mounts::read(Path::new("/"), false), seen: HashSet::new(), sums: HashMap::new(), refused: false };
        found.processes();
        let mut holders: Vec<_> = found.sums.into_iter().collect();
        holders.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Some(Self { space, metadata, held: holders.iter().map(|h| h.1).sum(), holders, partly: found.refused })
    }
}

/// btrfs counts its tables as used space, in units of what one copy of data takes.
fn metadata(path: &CStr) -> io::Result<u64> {
    let groups = sys::btrfs_space(&sys::open_root(path)?)?;
    let data = groups.iter().filter(|g| g.data()).map(|g| g.copies()).max().unwrap_or(1);
    let tables: u64 = groups.iter().filter(|g| !g.data() && !g.reserve()).map(|g| g.used * g.copies()).sum();
    let reserve: u64 = groups.iter().filter(|g| g.reserve()).map(|g| g.total).sum();
    Ok(tables / data + reserve)
}

/// Programs that have one of these files open, by device and inode number. Only those of the
/// same user are seen without root.
pub(crate) fn programs_with(files: &HashSet<(u64, u64)>) -> Vec<String> {
    let mut found = Vec::new();
    for p in std::fs::read_dir("/proc").into_iter().flatten().flatten().filter(|p| p.file_name().as_bytes()[0].is_ascii_digit()) {
        let open = std::fs::read_dir(p.path().join("fd")).into_iter().flatten().flatten();
        if open.filter_map(|f| std::fs::metadata(f.path()).ok()).any(|m| files.contains(&(m.dev(), m.ino()))) {
            found.push(program(&p.path()));
        }
    }
    found.sort();
    found.dedup();
    found
}

fn program(process: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(process.join("comm")).unwrap_or_default()).trim_end().to_owned()
}

struct Held {
    filesystem: u32,
    mounts: Mounts,
    seen: HashSet<(u32, u32, u64)>,
    sums: HashMap<String, u64>,
    refused: bool,
}

impl Held {
    fn processes(&mut self) {
        for p in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            if p.file_name().as_bytes()[0].is_ascii_digit() {
                match std::fs::read_dir(p.path().join("fd")) {
                    Ok(files) => files.flatten().for_each(|f| self.file(&p.path(), &f.path())),
                    Err(e) => self.refused |= e.kind() == io::ErrorKind::PermissionDenied,
                }
            }
        }
    }

    fn file(&mut self, process: &Path, file: &Path) {
        let deleted = std::fs::read_link(file).is_ok_and(|to| {
            let to = to.as_os_str().as_bytes();
            to.starts_with(b"/") && to.ends_with(b" (deleted)")
        });
        if !deleted {
            return;
        }
        let Ok(name) = CString::new(file.as_os_str().as_bytes()) else { return };
        let Ok(st) = sys::statx(sys::CWD, &name, 0) else { return };
        let here = self.mounts.index(st.stx_mnt_id).is_some_and(|m| self.mounts.filesystem(m) == self.filesystem);
        if here && st.stx_nlink == 0 && self.seen.insert((st.stx_dev_major, st.stx_dev_minor, st.stx_ino)) {
            *self.sums.entry(program(process)).or_default() += st.stx_blocks * 512;
        }
    }
}
