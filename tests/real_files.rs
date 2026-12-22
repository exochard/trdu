//! Scans real files made for the test and checks the totals.

mod common;

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use trdu::look;
use trdu::scan::{Options, Progress, scan};
use trdu::tree::{Item, Together, Totals, Tree, flag};
use trdu::volume::Volume;

const KIB: u64 = 1024;

struct Folder(PathBuf);

fn options() -> Options {
    Options { threads: 8, ..Options::default() }
}

impl Folder {
    fn new(name: &str) -> Self {
        Self(common::place(name))
    }
    /// Data that no filesystem stores inline or compresses away.
    fn file(&self, name: &str, kib: u64) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut x = kib ^ 0x9E37_79B9_7F4A_7C15;
        let noise = |_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()
        };
        let data: Vec<u8> = (0..kib * KIB / 8).flat_map(noise).collect();
        let mut f = File::create(&path).unwrap();
        f.write_all(&data).unwrap();
        on_disk(&f);
        path
    }
    fn scan(&self) -> Tree {
        scan(&self.0, &options(), &Progress::default()).unwrap()
    }
    /// Space taken by the folders themselves, which differs between filesystems.
    fn own(&self, folders: &[&str]) -> u64 {
        folders.iter().map(|f| fs::metadata(self.0.join(f)).unwrap().blocks() * 512).sum()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Waits until the filesystem's own tables show what was written. On btrfs `fsync` alone can
/// return earlier, and the piece of a clone that was just changed is then still listed as shared.
fn on_disk(file: &File) {
    file.sync_all().unwrap();
    const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
    // `struct fiemap`: the whole file, FIEMAP_FLAG_SYNC, no room for extents. Not every filesystem has it.
    let mut ask = [0u64, u64::MAX, 0, 0].map(u64::to_ne_bytes).concat();
    ask[16..20].copy_from_slice(&1u32.to_ne_bytes());
    unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, ask.as_mut_ptr()) };
}

/// Says that a check did not run. With TRDU_TEST_ALL set that is a failure.
fn skip(why: &str) {
    assert!(std::env::var_os("TRDU_TEST_ALL").is_none(), "could not run: {why}");
    eprintln!("skipped: {why}");
}

/// `false` when this filesystem cannot share data between files.
fn clone(from: &Path, to: &Path) -> bool {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    let (src, dst) = (File::open(from).unwrap(), File::create(to).unwrap());
    let done = unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE as _, src.as_raw_fd()) } == 0;
    if !done {
        skip("no reflinks here");
    }
    on_disk(&dst);
    done
}

fn disk(t: &Tree, path: &str) -> u64 {
    t.disk(t.entry(item(t, path)))
}
fn frees(t: &Tree, path: &str) -> u64 {
    t.frees(item(t, path)).0
}
fn item(t: &Tree, path: &str) -> Item {
    t.find(path).unwrap_or_else(|| panic!("{path} is missing"))
}

/// A tree kept up to date by hand must equal a fresh scan, folder by folder. Only the
/// length of the folders themselves may differ: btrfs shortens it with every name gone.
fn same_as_fresh(f: &Folder, t: &Tree) {
    let fresh = f.scan();
    let dirs = |t: &Tree| {
        let live = (0..t.dirs.len() as u32).filter(|d| *d == 0 || t.item_of(*d).is_some());
        live.map(|d| (t.dir_path(d), Totals { apparent: 0, ..t.dirs[d as usize].totals })).collect::<std::collections::BTreeMap<_, _>>()
    };
    assert_eq!(dirs(t), dirs(&fresh));
    let total = t.total();
    assert_eq!(t.on_filesystem(t.dirs[0].filesystem), (total.disk, total.at_most));
}

/// Items that are gone from the disk.
fn forget(t: &mut Tree, gone: &[Item]) {
    let seen = look::after_change(t, gone, &[], 4);
    t.update(gone, Vec::new(), seen);
}

fn rescan(f: &Folder, t: &mut Tree, dir: u32, path: &str) {
    let new = scan(&f.0.join(path), &options(), &Progress::default()).unwrap();
    let seen = look::after_rescan(t, dir, &new, 4, &Default::default());
    t.replace(dir, new, seen);
}

#[test]
fn plain_files_match_du() {
    let f = Folder::new("plain");
    f.file("a/one", 300);
    f.file("a/b/two", 20);
    f.file("three", 5);
    std::os::unix::fs::symlink("three", f.0.join("link")).unwrap();
    let t = f.scan();
    let out = Command::new("du").args(["-s", "-B1"]).arg(&f.0).output().unwrap();
    let du: u64 = String::from_utf8(out.stdout).unwrap().split_whitespace().next().unwrap().parse().unwrap();
    assert_eq!((t.total().disk, t.total().du), (du, du));
    assert_eq!((t.total().frees, t.total().items, t.total().errors), (du, 6, 0));
}

#[test]
fn hard_links_count_once() {
    let f = Folder::new("links");
    let a = f.file("a/one", 100);
    fs::create_dir(f.0.join("b")).unwrap();
    fs::hard_link(&a, f.0.join("b/two")).unwrap();
    let t = f.scan();
    let own = f.own(&["", "a", "b"]);
    assert_eq!(t.total().disk, 100 * KIB + own);
    assert_eq!(t.total().frees, 100 * KIB + own, "deleting both names frees the data");
    assert_eq!((disk(&t, "a"), disk(&t, "b")), (100 * KIB + f.own(&["a"]), 100 * KIB + f.own(&["b"])));
    assert_eq!((frees(&t, "a"), frees(&t, "a/one")), (f.own(&["a"]), 0));
}

#[test]
fn cloned_files_count_once() {
    let f = Folder::new("clones");
    let a = f.file("a/one", 512);
    if !clone(&a, &f.0.join("b/two")) {
        return;
    }
    let t = f.scan();
    let own = f.own(&["", "a", "b"]);
    assert_eq!((t.total().disk, t.total().du), (512 * KIB + own, 1024 * KIB + own));
    assert_eq!((t.total().frees, t.total().maybe), (own, 512 * KIB));
    assert_eq!(disk(&t, "b/two"), 512 * KIB, "each copy still shows its full size");
    assert_eq!(frees(&t, "b/two"), 0);
    assert_ne!(t.entry(item(&t, "a/one")).flags & flag::SHARED, 0);
}

#[test]
fn a_changed_clone_adds_only_the_change() {
    let f = Folder::new("changed");
    let a = f.file("a", 512);
    let b = f.0.join("b");
    if !clone(&a, &b) {
        return;
    }
    let mut w = File::options().write(true).open(&b).unwrap();
    w.seek(SeekFrom::Start(128 * KIB)).unwrap();
    w.write_all(&vec![7; 64 * KIB as usize]).unwrap();
    on_disk(&w);
    assert_eq!(f.scan().total().disk, (512 + 64) * KIB + f.own(&[""]));
}

#[test]
fn sparse_files_count_what_is_written() {
    let f = Folder::new("sparse");
    f.file("s", 64);
    File::options().write(true).open(f.0.join("s")).unwrap().set_len(1 << 30).unwrap();
    let t = f.scan();
    assert_eq!((disk(&t, "s"), t.entry(item(&t, "s")).apparent), (64 * KIB, 1 << 30));
}

#[test]
fn odd_names_and_paths_longer_than_the_kernel_limit() {
    let f = Folder::new("odd");
    let raw = OsStr::from_bytes(b"caf\xe9\n");
    fs::write(f.0.join(raw), "x").unwrap();
    let deep = "cd \"$0\" && n=$(printf 'd%.0s' {1..200}) && for i in {1..30}; do mkdir $n && cd $n || exit 1; done; echo x > end";
    assert!(Command::new("bash").args(["-c", deep]).arg(&f.0).status().unwrap().success());
    let t = f.scan();
    assert!(t.children(0).any(|(i, _)| t.name(i) == raw));
    assert!(t.find(format!("{}/end", vec!["d".repeat(200); 30].join("/"))).is_some());
    assert_eq!(t.total().errors, 0);
    assert!(Command::new("rm").arg("-rf").arg(&f.0).status().unwrap().success());
}

#[test]
fn an_unreadable_folder_is_reported() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let f = Folder::new("closed");
    f.file("open/x", 8);
    let shut = f.0.join("shut");
    fs::create_dir(&shut).unwrap();
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o000)).unwrap();
    let t = f.scan();
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!((t.total().errors, t.total().items), (1, 3));
}

#[test]
fn removing_and_rescanning_match_a_fresh_scan() {
    let f = Folder::new("update");
    let a = f.file("a/one", 256);
    f.file("a/deep/er/two", 64);
    f.file("b/three", 40);
    f.file("b/tiny", 1);
    fs::hard_link(&a, f.0.join("b/link")).unwrap();
    clone(&f.0.join("b/three"), &f.0.join("c/copy"));
    clone(&f.0.join("b/three"), &f.0.join("c/copy2"));
    let mut t = f.scan();

    fs::remove_dir_all(f.0.join("a/deep")).unwrap();
    fs::remove_file(f.0.join("b/tiny")).unwrap();
    fs::remove_file(f.0.join("b/link")).unwrap();
    fs::remove_file(f.0.join("c/copy2")).unwrap();
    let gone = ["a/deep", "b/tiny", "b/link", "c/copy2"].map(|p| item(&t, p));
    forget(&mut t, &gone);
    same_as_fresh(&f, &t);
    assert_eq!(t.frees(item(&t, "a/one")), (256 * KIB, 0), "its other name is gone");

    f.file("b/new/more", 100);
    fs::remove_file(f.0.join("b/three")).unwrap();
    let b_dir = t.entry(item(&t, "b")).dir;
    rescan(&f, &mut t, b_dir, "b");
    let c_dir = t.entry(item(&t, "c")).dir;
    rescan(&f, &mut t, c_dir, "c");
    same_as_fresh(&f, &t);
    rescan(&f, &mut t, 0, "");
    same_as_fresh(&f, &t);
}

#[test]
fn marked_items_are_counted_together() {
    let f = Folder::new("marks");
    let a = f.file("a/one", 100);
    fs::create_dir(f.0.join("b")).unwrap();
    fs::hard_link(&a, f.0.join("b/two")).unwrap();
    f.file("c", 32);
    let cloned = clone(&f.0.join("c"), &f.0.join("d"));
    let t = f.scan();
    let sum = |paths: &[&str]| t.together(&paths.iter().map(|p| item(&t, p)).collect::<Vec<_>>());
    let k = |disk: u64, frees: u64| Together { disk: disk * KIB, frees: frees * KIB, maybe: 0 };
    assert_eq!(sum(&["a/one"]), k(100, 0));
    assert_eq!(sum(&["a/one", "b/two"]), k(100, 100), "both names together free the data");
    let folders = f.own(&["a", "b"]);
    assert_eq!(sum(&["a", "b", "b/two"]), Together { disk: 100 * KIB + folders, frees: 100 * KIB + folders, maybe: 0 });
    if cloned {
        assert_eq!(sum(&["c", "d"]), Together { maybe: 32 * KIB, ..k(32, 0) });
        assert_eq!(sum(&["c"]), k(32, 0));
    }
}

/// A file btrfs compresses. `None` where that is not possible.
fn compressed(f: &Folder, name: &str, kib: u64) -> Option<PathBuf> {
    let path = f.0.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = File::create(&path).unwrap();
    let value = b"zstd";
    let set = unsafe { libc::fsetxattr(file.as_raw_fd(), c"btrfs.compression".as_ptr(), value.as_ptr().cast(), value.len(), 0) };
    if set != 0 {
        skip("no btrfs compression here");
        return None;
    }
    let line = (0..kib * KIB / 8).flat_map(|i| (i / 40).to_le_bytes()).collect::<Vec<u8>>();
    file.write_all(&line).unwrap();
    on_disk(&file);
    Some(path)
}

#[test]
fn compressed_clones_keep_their_size() {
    let f = Folder::new("zstd");
    let Some(a) = compressed(&f, "a/one", 4096) else { return };
    clone(&a, &f.0.join("b/two"));
    let t = f.scan();
    let own = f.own(&["", "a", "b"]);
    assert_eq!((t.total().disk, t.total().at_most), (4096 * KIB + own, 4096 * KIB));
    assert_eq!(disk(&t, "a/one"), 4096 * KIB);
    assert_eq!(t.together(&[item(&t, "a/one"), item(&t, "b/two")]), Together { disk: 4096 * KIB, frees: 0, maybe: 4096 * KIB });
}

#[test]
fn a_compressed_file_with_two_names_is_one_doubt() {
    let f = Folder::new("zstd-link");
    let Some(a) = compressed(&f, "one", 256) else { return };
    fs::hard_link(&a, f.0.join("two")).unwrap();
    let t = f.scan();
    assert_eq!(t.total().at_most, 256 * KIB);
    assert_eq!((t.total().frees, t.total().maybe), (f.own(&[""]), 256 * KIB), "the size it gives back is not known");
}

#[test]
fn a_partly_compressed_file_is_removed_exactly() {
    let f = Folder::new("mixed");
    let Some(a) = compressed(&f, "a", 256) else { return };
    let Some(_) = compressed(&f, "b", 256) else { return };
    // Noise in the middle is stored as it is.
    let noise = fs::read(f.file("noise", 256)).unwrap();
    let mut w = File::options().append(true).open(&a).unwrap();
    w.write_all(&noise).unwrap();
    on_disk(&w);
    let mut t = f.scan();
    let i = item(&t, "a");
    assert!((1..512 * KIB).contains(&t.at_most(i)), "{}", t.at_most(i));
    fs::remove_file(&a).unwrap();
    forget(&mut t, &[i]);
    same_as_fresh(&f, &t);
}

#[test]
fn the_other_user_of_shared_data_is_named() {
    let f = Folder::new("holders");
    let a = f.file("a/one", 64);
    f.file("a/two", 32);
    fs::create_dir(f.0.join("c")).unwrap();
    fs::hard_link(f.0.join("a/two"), f.0.join("c/link")).unwrap();
    if !clone(&a, &f.0.join("b/deep/copy")) {
        return;
    }
    let t = f.scan();
    let (who, unseen) = t.holders(&[item(&t, "a")], |u| t.child_holding(0, u));
    assert_eq!((who, unseen), (vec![(item(&t, "b"), 64 * KIB), (item(&t, "c"), 32 * KIB)], 0));
    fs::remove_dir_all(f.0.join("b")).unwrap();
    // The rest of the clone lives outside the scan.
    clone(&a, &f.0.with_extension("out"));
    let t = f.scan();
    let unseen = t.holders(&[item(&t, "a")], |u| u).1;
    fs::remove_file(f.0.with_extension("out")).unwrap();
    assert_eq!(unseen, 64 * KIB);
}

#[test]
fn nothing_is_promised_for_what_could_not_be_checked() {
    let f = Folder::new("unchecked");
    let a = f.file("a", 512);
    if !clone(&a, &f.0.join("d/b")) || unsafe { libc::geteuid() } == 0 {
        return;
    }
    fs::set_permissions(f.0.join("d/b"), fs::Permissions::from_mode(0o000)).unwrap();
    let t = f.scan();
    assert_eq!((frees(&t, "d/b"), frees(&t, "d")), (0, f.own(&["d"])));
    assert_eq!(t.at_most(item(&t, "d")), 512 * KIB);

    let fast = scan(&f.0, &Options { extents: false, ..options() }, &Progress::default()).unwrap();
    assert_eq!((frees(&fast, "a"), fast.total().frees), (0, f.own(&["", "d"])));
    assert_eq!(fast.total().disk, fast.total().du);
}

#[test]
fn a_file_that_uses_its_own_data_twice() {
    let f = Folder::new("self");
    let a = f.file("a", 512);
    let file = File::options().read(true).write(true).open(&a).unwrap();
    let range = libc::file_clone_range { src_fd: file.as_raw_fd() as i64, src_offset: 0, src_length: 512 * KIB, dest_offset: 512 * KIB };
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::FICLONERANGE as _, &range) } != 0 {
        return skip("no reflinks here");
    }
    on_disk(&file);
    let mut t = f.scan();
    assert_eq!((disk(&t, "a"), t.total().disk), (512 * KIB, 512 * KIB + f.own(&[""])));
    let i = item(&t, "a");
    assert_eq!(t.together(&[i]).disk, 512 * KIB);
    forget(&mut t, &[i]);
    assert_eq!((t.total().disk, t.total().items), (f.own(&[""]), 0));
}

#[test]
fn tiny_files_count_their_length_where_du_counts_a_block() {
    let f = Folder::new("tiny");
    for i in 0..100 {
        let mut file = File::create(f.0.join(format!("{i}"))).unwrap();
        file.write_all(&[b'x'; 100]).unwrap();
        on_disk(&file);
    }
    let t = f.scan();
    let kind = t.mounts[0].fstype.as_str();
    if kind != "btrfs" {
        return skip("not btrfs");
    }
    assert_eq!((t.total().disk, t.total().du, t.total().frees), (10_000, 409_600, 10_000));
    assert!(!t.shares_data());
}

#[test]
fn many_pieces_and_many_names() {
    let f = Folder::new("many");
    let mut w = File::create(f.0.join("holes")).unwrap();
    for i in 0..1000 {
        w.seek(SeekFrom::Start(i * 128 * KIB)).unwrap();
        w.write_all(&[7; 4096]).unwrap();
    }
    on_disk(&w);
    clone(&f.0.join("holes"), &f.0.join("copy"));
    fs::create_dir(f.0.join("names")).unwrap();
    let small = f.file("small", 8);
    for i in 0..5000 {
        fs::hard_link(&small, f.0.join(format!("names/a-rather-long-name-to-fill-the-buffer-{i}"))).unwrap();
    }
    let t = f.scan();
    assert_eq!((t.total().disk, t.total().items), (4008 * KIB + f.own(&["", "names"]), 5004));
}

#[test]
fn huge_sparse_files_do_not_stop_a_scan() {
    let f = Folder::new("huge");
    for i in 0..3 {
        if File::create(f.0.join(format!("{i}"))).unwrap().set_len(i64::MAX as u64).is_err() {
            return skip("files this long do not exist here");
        }
    }
    assert_eq!(f.scan().total().items, 3);
}

/// Mounts made in a private namespace, which needs no root. `$1` is an empty folder with
/// `fs/sub` holding 4 MiB and 1 MiB.
fn plain_with_mounts(name: &str, script: &str, args: &[&str]) -> Option<String> {
    let f = Folder::new(name);
    f.file("fs/sub/big", 4096);
    f.file("fs/small", 1024);
    fs::create_dir_all(f.0.join("scan/w")).unwrap();
    let run = format!("set -e; cd \"$1\"; {script}; shift; exec \"$0\" --plain \"$@\"");
    let out = Command::new("unshare").args(["-Urm", "bash", "-c", &run, env!("CARGO_BIN_EXE_trdu")]).arg(&f.0).args(args).arg(f.0.join("scan")).output();
    match out {
        Ok(o) if o.status.success() => Some(String::from_utf8(o.stdout).unwrap()),
        other => {
            skip(&format!("no private mounts here: {other:?}"));
            None
        }
    }
}

#[test]
fn mounts_are_read_once_and_never_lost() {
    let total = |out: &str| out.lines().find(|l| l.contains(" on disk, ")).unwrap().split(" on disk").next().unwrap().to_owned();
    let cases = [
        ("bind", "mount --bind fs scan/w", "5.0 MiB"),
        ("twice", "mkdir scan/v; mount --bind fs scan/v; mount --bind fs scan/w", "5.0 MiB"),
        ("behind-tmpfs", "mkdir scan/run; mount -t tmpfs t scan/run; mkdir scan/run/d; mount --bind fs scan/run/d; mount --bind fs scan/w", "5.0 MiB"),
        ("part-behind-tmpfs", "mkdir scan/run; mount -t tmpfs t scan/run; mkdir scan/run/d; mount --bind fs/sub scan/run/d; mount --bind fs scan/w", "5.0 MiB"),
        ("part-in-the-open", "mkdir scan/v; mount --bind fs/sub scan/v; mount --bind fs scan/w", "5.0 MiB"),
        ("inside-itself", "mkdir -p fs/sub/deep; mount --rbind fs scan/w; mount --bind fs/sub scan/w/sub/deep", "5.0 MiB"),
        ("one-file", "cp fs/small scan/a; touch scan/b; mount --bind scan/a scan/b", "1.0 MiB"),
        ("file-from-outside", "touch scan/b; mount --bind fs/small scan/b", "1.0 MiB"),
    ];
    for (name, script, expected) in cases {
        let Some(out) = plain_with_mounts(name, script, &[]) else { return };
        assert_eq!(total(&out), expected, "{name}:\n{out}");
    }
    let Some(out) = plain_with_mounts("one-mount", "mount --bind fs scan/w", &["-x"]) else { return };
    assert_eq!(total(&out), "0 B", "{out}");
}

#[test]
fn the_filesystem_is_described_as_df_does() {
    let f = Folder::new("volume");
    let held = File::open(f.file("held", 3 * KIB)).unwrap();
    fs::remove_file(f.0.join("held")).unwrap();
    f.file("kept", 8);
    let t = f.scan();
    let v = Volume::read(&f.0, t.dirs[0].filesystem).unwrap();
    let df = Command::new("df").args(["-B1", "--output=size,used,avail"]).arg(&f.0).output().unwrap();
    let df: Vec<u64> = String::from_utf8(df.stdout).unwrap().lines().nth(1).unwrap().split_whitespace().map(|n| n.parse().unwrap()).collect();
    // Other programs write to the same disk while this runs.
    let near = |a: u64, b: u64| a.abs_diff(b) < 256 * KIB * KIB;
    assert!(v.space.size == df[0] && near(v.space.used, df[1]) && near(v.space.free, df[2]), "{:?} {df:?}", v.space);
    assert!(v.metadata < v.space.used);
    let me = fs::read_to_string("/proc/self/comm").unwrap();
    let mine = v.holders.iter().find(|(name, _)| *name == me.trim_end()).map_or(0, |h| h.1);
    assert!(mine >= 3 * KIB * KIB && v.held >= mine, "{:?}", v.holders);
    drop(held);
}
