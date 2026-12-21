//! Which mounts a scan enters, so nothing is counted through two paths.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// The scan was asked to stay on one mount.
    OtherMount,
    /// The same files are reachable through another path in the scan.
    Duplicate,
    /// Lives in memory or is made up by the kernel.
    NotOnDisk,
    /// Stored on another machine.
    Network,
}

#[derive(Clone, Debug)]
pub struct Mount {
    pub id: u64,
    parent: u64,
    /// Identifies the filesystem: every subvolume mount of one btrfs has the same.
    pub dev: String,
    pub root: Vec<u8>,
    pub target: Vec<u8>,
    pub fstype: String,
    pub source: String,
    /// Regular files up to this size are stored inside btrfs's own tables, where they
    /// occupy their length and are never shared. Of 1.35 million such files on a real
    /// volume, 74 were stored outside (2026-12-21), each off by less than one block.
    pub inline_up_to: u64,
    pub skip: Option<Skip>,
}

/// What a filesystem lets an ordinary user know about the data of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Knows {
    /// Files never share data and `st_blocks` is what they occupy.
    Everything,
    /// Files can share data, and FIEMAP tells where it is.
    Places,
    /// `st_blocks` is right for each file, but clones or snapshots stay invisible.
    Sizes,
    /// `st_blocks` is the size before compression.
    Limits,
}

impl Mount {
    /// One number per filesystem, the same for all its mounts and in every scan.
    pub fn filesystem(&self) -> u32 {
        let (major, minor) = self.dev.split_once(':').unwrap_or_default();
        match (major.parse::<u32>(), minor.parse::<u32>()) {
            (Ok(major), Ok(minor)) => major << 20 | minor,
            _ => u32::MAX,
        }
    }

    pub fn knows(&self) -> Knows {
        match self.fstype.as_str() {
            "btrfs" | "xfs" | "ocfs2" => Knows::Places,
            // bcachefs lists every replica in FIEMAP without its device, so addresses
            // there do not identify data.
            "bcachefs" | "squashfs" => Knows::Limits,
            "ext2" | "ext3" | "ext4" | "f2fs" | "vfat" | "msdos" | "exfat" | "ntfs" | "ntfs3" | "fuseblk" | "tmpfs"
            | "ramfs" | "jfs" | "reiserfs" | "hfs" | "hfsplus" | "udf" | "minix" => Knows::Everything,
            _ => Knows::Sizes,
        }
    }

    fn off_disk(&self) -> Option<Skip> {
        match self.fstype.as_str() {
            "nfs" | "nfs4" | "cifs" | "smb3" | "ceph" | "9p" | "afs" | "virtiofs" | "fuse.sshfs" | "fuse.rclone"
            | "fuse.glusterfs" => Some(Skip::Network),
            // These show files that are ordinary files on another mount.
            "overlay" | "fuse.fuse-overlayfs" | "aufs" | "unionfs" | "ecryptfs" | "fuse.mergerfs" | "fuse.bindfs"
            | "fuse.unionfs" | "fuse.mhddfs" | "fuse.gocryptfs" | "fuse.encfs" | "fuse.cryfs" => Some(Skip::Duplicate),
            "tmpfs" | "ramfs" | "devtmpfs" | "hugetlbfs" | "proc" | "sysfs" | "devpts" | "cgroup" | "cgroup2"
            | "securityfs" | "debugfs" | "tracefs" | "pstore" | "bpf" | "mqueue" | "configfs" | "fusectl" | "efivarfs"
            | "binfmt_misc" | "autofs" | "nsfs" | "rpc_pipefs" | "selinuxfs" | "fuse.portal" | "fuse.gvfsd-fuse"
            | "fuse.lxcfs" => Some(Skip::NotOnDisk),
            _ => None,
        }
    }
}

pub struct Mounts {
    pub list: Vec<Mount>,
    by_id: HashMap<u64, u32>,
    filesystems: Vec<u32>,
    /// Mounts the walk really gets to.
    reached: Vec<bool>,
    home: Option<u64>,
    /// Folders a scan starts reading at: its own root and the root of each entered mount.
    starts: HashSet<(u64, u64)>,
}

impl Mounts {
    pub fn read(scan_root: &Path, one_mount: bool) -> Self {
        let info = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
        let mut mounts = Self::parse(&info, scan_root, one_mount);
        let entered = mounts.list.iter().zip(&mounts.reached).filter(|(m, reached)| **reached && Some(m.id) != mounts.home);
        mounts.starts = entered
            .map(|(m, _)| Path::new(OsStr::from_bytes(&m.target)))
            .chain([scan_root])
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| (m.dev(), m.ino()))
            .collect();
        mounts
    }

    /// True for a folder met inside a mount that the scan also reads from its own path,
    /// as when a whole btrfs volume is mounted next to its subvolumes.
    pub fn is_start(&self, dev: u64, ino: u64) -> bool {
        self.starts.len() > 1 && self.starts.contains(&(dev, ino))
    }

    pub fn parse(info: &[u8], scan_root: &Path, one_mount: bool) -> Self {
        let mut list: Vec<Mount> = info.split(|b| *b == b'\n').filter_map(parse_line).collect();
        let scan_root = scan_root.as_os_str().as_bytes();
        let paths: Vec<Vec<usize>> = list.iter().map(|m| passed(&list, &m.target)).collect();
        let home = passed(&list, scan_root).last().copied();
        let mut reached = vec![false; list.len()];
        // A mount is decided after every mount on the way to it.
        let mut order: Vec<usize> = (0..list.len()).filter(|i| Some(*i) != home).collect();
        order.sort_by_key(|i| (paths[*i].len(), *i));
        for m in &mut list {
            m.skip = Some(Skip::OtherMount);
        }
        if let Some(home) = home {
            (list[home].skip, reached[home]) = (None, true);
            for i in order {
                // Hidden below a later mount, outside the scan, or behind one left out.
                let way = &paths[i];
                let Some(from) = way.iter().position(|m| *m == home) else { continue };
                let open = way[from..].iter().all(|m| *m == i || reached[*m]);
                if one_mount || !within(&list[i].target, scan_root) || way.last() != Some(&i) || !open {
                    continue;
                }
                let twin = (0..list.len()).any(|n| reached[n] && covers(&list, n, i, scan_root, home));
                let skip = list[i].off_disk().or_else(|| (twin || backing_file_inside(&list[i], scan_root)).then_some(Skip::Duplicate));
                (list[i].skip, reached[i]) = (skip, skip.is_none());
            }
        }
        let home = home.map(|h| list[h].id);
        let by_id = list.iter().enumerate().map(|(i, m)| (m.id, i as u32)).collect();
        let filesystems = list.iter().map(Mount::filesystem).collect();
        Self { list, by_id, filesystems, starts: HashSet::new(), reached, home }
    }

    pub fn filesystem(&self, mount: u32) -> u32 {
        self.filesystems[mount as usize]
    }

    pub fn index(&self, id: u64) -> Option<u32> {
        self.by_id.get(&id).copied()
    }
}

/// The folders and files that are mounted somewhere now, on these filesystems: what is in
/// them also shows at the path given here.
pub fn mounted_elsewhere(filesystems: &HashSet<u32>) -> HashMap<(u64, u64), PathBuf> {
    let info = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    let near: Vec<Mount> = info.split(|b| *b == b'\n').filter_map(parse_line).filter(|m| filesystems.contains(&m.filesystem())).collect();
    let mut found = HashMap::new();
    for m in &near {
        let target = PathBuf::from(OsStr::from_bytes(&m.target));
        // The mount point may be out of reach or below another mount. Then the same folder
        // is still found through the other mounts of its filesystem.
        let twins = near.iter().filter(|n| n.id != m.id && within(&m.root, &n.root)).map(|n| {
            let rest = m.root[n.root.len()..].strip_prefix(b"/").unwrap_or(&m.root[n.root.len()..]);
            Path::new(OsStr::from_bytes(&n.target)).join(OsStr::from_bytes(rest))
        });
        for path in std::iter::once(target.clone()).chain(twins) {
            if let Ok(st) = std::fs::symlink_metadata(&path) {
                found.insert((st.dev(), st.ino()), target.clone());
            }
        }
    }
    found
}

/// Every place where something is mounted now.
pub fn mount_points() -> Vec<PathBuf> {
    let info = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    info.split(|b| *b == b'\n').filter_map(parse_line).map(|m| PathBuf::from(OsStr::from_bytes(&m.target))).collect()
}

/// `id parent maj:min root target options [tags] - fstype source superoptions`
fn parse_line(line: &[u8]) -> Option<Mount> {
    let f: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
    let dash = f.iter().position(|x| *x == b"-")?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    Some(Mount {
        id: std::str::from_utf8(f.first()?).ok()?.parse().ok()?,
        parent: std::str::from_utf8(f.get(1)?).ok()?.parse().ok()?,
        dev: text(f.get(2)?),
        root: unescape(f.get(3)?),
        target: unescape(f.get(4)?),
        fstype: text(f.get(dash + 1)?),
        source: text(&unescape(f.get(dash + 2)?)),
        inline_up_to: if f[dash + 1] == b"btrfs" && !line.windows(11).any(|w| w == b"max_inline=") { 2048 } else { 0 },
        skip: None,
    })
}

/// mountinfo writes spaces, tabs, newlines and backslashes as `\ooo`.
fn unescape(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let code = s.get(i + 1..i + 4).filter(|d| s[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
        if let Some(d) = code {
            out.push(d.iter().fold(0u8, |v, c| v.wrapping_mul(8).wrapping_add(c - b'0')));
            i += 4;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

fn within(path: &[u8], dir: &[u8]) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| dir.ends_with(b"/") || rest.is_empty() || rest[0] == b'/')
}

/// The mounts a lookup of `path` goes through; the last one serves it. Following the
/// parents skips mounts that a later one hides.
fn passed(list: &[Mount], path: &[u8]) -> Vec<usize> {
    let known: HashSet<u64> = list.iter().map(|m| m.id).collect();
    let first = (0..list.len()).filter(|i| !known.contains(&list[*i].parent) || list[*i].parent == list[*i].id);
    let Some(mut at) = first.filter(|i| within(path, &list[*i].target)).max_by_key(|i| list[*i].target.len()) else {
        return Vec::new();
    };
    let mut way = vec![at];
    loop {
        let next = (0..list.len()).filter(|i| !way.contains(i) && list[*i].parent == list[at].id && within(path, &list[*i].target));
        let Some(n) = next.min_by_key(|i| list[*i].target.len()) else { return way };
        way.push(n);
        at = n;
    }
}

/// Does mount `n`, which is read, already show the files of mount `m`? A bind mount is
/// left out in favour of the main tree. Between two other mounts the narrower one stays,
/// and the wider one stops at its root (`Mounts::is_start`).
fn covers(list: &[Mount], n: usize, m: usize, scan_root: &[u8], home: usize) -> bool {
    let (a, b) = (&list[n], &list[m]);
    if a.dev != b.dev || !within(&b.root, &a.root) {
        return false;
    }
    let mut path = a.target.clone();
    let rest = b.root[a.root.len()..].strip_prefix(b"/").unwrap_or(&b.root[a.root.len()..]);
    if !rest.is_empty() {
        if !path.ends_with(b"/") {
            path.push(b'/');
        }
        path.extend_from_slice(rest);
    }
    if passed(list, &path).last() != Some(&n) {
        return false;
    }
    // A mount below the very folder it shows could only be reached through that folder.
    within(&path, scan_root) && (n == home || a.root == b.root || within(&b.target, &path))
}

/// A loop-mounted image is already counted as the image file.
fn backing_file_inside(m: &Mount, scan_root: &[u8]) -> bool {
    let Some(name) = m.source.strip_prefix("/dev/loop") else { return false };
    let name = format!("/sys/class/block/loop{name}");
    let file = [format!("{name}/loop/backing_file"), format!("{name}/../loop/backing_file")];
    file.iter().filter_map(|f| std::fs::read(f).ok()).any(|f| within(OsStr::from_bytes(f.trim_ascii_end()).as_bytes(), scan_root))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skips(info: &str, root: &str, one: bool) -> Vec<Option<Skip>> {
        Mounts::parse(info.as_bytes(), Path::new(root), one).list.into_iter().map(|m| m.skip).collect()
    }

    const ROOT: &str = "1 0 0:30 /@ / rw - btrfs /dev/sda1 rw\n";

    #[test]
    fn separate_subvolumes_are_all_entered() {
        let info = format!("{ROOT}2 1 0:30 /@home /home rw - btrfs /dev/sda1 rw\n");
        assert_eq!(skips(&info, "/", false), [None, None]);
        assert_eq!(skips(&info, "/", true), [None, Some(Skip::OtherMount)]);
    }

    #[test]
    fn bind_mount_of_a_scanned_folder_is_a_duplicate() {
        let info = format!("{ROOT}2 1 0:30 /@/srv/data /export rw - btrfs /dev/sda1 rw\n");
        assert_eq!(skips(&info, "/", false), [None, Some(Skip::Duplicate)]);
        // Scanning only the bind mount must still read it.
        assert_eq!(skips(&info, "/export", false), [Some(Skip::OtherMount), None]);
    }

    #[test]
    fn whole_filesystem_mounted_over_its_subvolumes_counts_once() {
        let info = format!("{ROOT}2 1 0:30 / /mnt/top rw - btrfs /dev/sda1 rw\n");
        assert_eq!(skips(&info, "/", false), [None, None], "the root cannot be skipped");
        let info = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 8:2 / /a rw - ext4 /dev/sda2 rw\n3 1 8:2 / /b rw - ext4 /dev/sda2 rw\n";
        assert_eq!(skips(info, "/", false), [None, None, Some(Skip::Duplicate)]);
        let info = format!("{ROOT}2 1 0:30 /@home /home rw - btrfs /dev/sda1 rw\n3 1 0:30 / /mnt/top rw - btrfs /dev/sda1 rw\n");
        assert_eq!(skips(&info, "/", false), [None, None, None], "/home stays readable at /home");
    }

    #[test]
    fn memory_network_and_overlays_are_not_entered() {
        let info = format!(
            "{ROOT}2 1 0:5 / /proc rw - proc proc rw\n3 1 0:6 / /tmp rw - tmpfs tmpfs rw\n4 1 0:7 / /nas rw - cifs //nas/x rw\n5 1 0:8 / /var/lib/docker/overlay2/x/merged rw shared:1 - overlay overlay rw\n"
        );
        let got = skips(&info, "/", false);
        assert_eq!(got[1..], [Some(Skip::NotOnDisk), Some(Skip::NotOnDisk), Some(Skip::Network), Some(Skip::Duplicate)]);
        assert_eq!(skips(&info, "/nas", false)[3], None, "a named network share is read");
    }

    #[test]
    fn mounts_of_one_filesystem_share_a_number() {
        let info = format!("{ROOT}2 1 0:9 / /x rw - ext4 /dev/sdb1 rw\n3 1 0:30 /@home /home rw - btrfs /dev/sda1 rw\n");
        let m = Mounts::parse(info.as_bytes(), Path::new("/"), false);
        assert_eq!([0, 1, 2].map(|i| m.filesystem(i)), [30, 9, 30]);
    }

    #[test]
    fn a_twin_that_is_never_reached_does_not_hide_files() {
        // The same folder mounted under a tmpfs first, and then in the open.
        let info = "1 0 8:1 / / rw - ext4 a rw\n2 1 0:6 / /run rw - tmpfs t rw\n3 2 8:2 / /run/disk rw - ext4 b rw\n4 1 8:2 / /srv rw - ext4 b rw\n";
        assert_eq!(skips(info, "/", false), [None, Some(Skip::NotOnDisk), Some(Skip::OtherMount), None]);
    }

    #[test]
    fn a_mount_hidden_by_a_later_one_is_not_read() {
        let info = "1 0 8:1 / / rw - ext4 a rw\n2 1 8:2 / /a/b rw - ext4 b rw\n3 1 8:3 / /a rw - ext4 c rw\n4 1 8:2 / /z rw - ext4 b rw\n";
        assert_eq!(skips(info, "/", false), [None, Some(Skip::OtherMount), None, None]);
        let stacked = "1 0 8:1 / / rw - ext4 a rw\n2 1 8:2 / /a rw - ext4 b rw\n3 2 8:3 / /a rw - ext4 c rw\n";
        assert_eq!(passed(&Mounts::parse(stacked.as_bytes(), Path::new("/"), false).list, b"/a/x"), [0, 1, 2]);
    }

    #[test]
    fn escaped_targets() {
        assert_eq!(unescape(br"/mnt/a\040b\134c"), b"/mnt/a b\\c");
    }
}
