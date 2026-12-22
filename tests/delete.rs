//! Deletes real files made for the test, and checks what must survive. Runs only in the
//! sandbox.

mod common;

use std::ffi::{CString, OsStr};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::{place_to_delete, subvolume};
use trdu::delete::{Answer, Base, Outcome, Progress, Victim};
use trdu::look;
use trdu::scan::{Options, scan, scan_at};
use trdu::sys;
use trdu::tree::Tree;

/// A scan, and deletes from it.
struct Scanned {
    root: PathBuf,
    tree: Tree,
}

impl Scanned {
    fn new(root: &Path) -> Self {
        let tree = scan(root, &Options { threads: 4, ..Options::default() }, &Default::default()).unwrap();
        Self { root: root.to_owned(), tree }
    }
    fn ask(&self, path: &str) -> io::Result<Victim> {
        let item = self.tree.find(path).unwrap_or_else(|| panic!("{path} was not scanned"));
        let path = PathBuf::from(path);
        Base::new(&self.tree).identify(&self.tree, item, &path).map(|identity| Victim { item, path, identity })
    }
    /// Asks, lets something happen, then deletes. Everything that cannot go is skipped.
    fn delete_after(&self, paths: &[&str], meanwhile: impl FnOnce()) -> Outcome {
        let victims: Vec<Victim> = paths.iter().map(|p| self.ask(p).unwrap()).collect();
        meanwhile();
        Base::new(&self.tree).remove(&self.tree, &victims, &Progress::default(), &mut |_, _| Answer::Skip)
    }
    fn delete(&self, path: &str) -> Outcome {
        self.delete_after(&[path], || {})
    }
    /// As the key `r` does it in this folder. Returns the folder that was scanned.
    fn rescan(&mut self, path: &str) -> PathBuf {
        let dir = self.tree.entry(self.tree.find(path).unwrap()).dir;
        let (dir, at) = Base::new(&self.tree).way(&self.tree, dir).unwrap();
        let new = scan_at(at, self.tree.full_path(dir), &self.root, &Options::default(), &Default::default()).unwrap();
        let seen = look::after_rescan(&self.tree, dir, &new, 4, &Default::default());
        self.tree.replace(dir, new, seen);
        self.tree.dir_path(dir)
    }
    /// How often a name is listed.
    fn listed(&self, name: &str) -> usize {
        let all = (0..self.tree.dirs.len() as u32).flat_map(|d| self.tree.children(d));
        all.filter(|(i, _)| self.tree.name(*i) == name).count()
    }
    fn went(&self, out: &Outcome, path: &str) -> bool {
        out.gone.contains(&self.tree.find(path).unwrap())
    }
    /// Takes what went out of the tree.
    fn update(&mut self, out: &Outcome) {
        let gone = [&out.gone[..], &out.missing].concat();
        let seen = look::after_delete(&self.tree, &gone, 4);
        self.tree.update(&gone, seen);
    }
    fn end(self) {
        fs::remove_dir_all(self.root).unwrap();
    }
}

fn write(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, path.as_os_str().as_bytes()).unwrap();
}

fn kept(out: &Outcome) -> Vec<(&str, &str)> {
    out.kept.iter().map(|(p, why)| (p.to_str().unwrap(), why.as_str())).collect()
}

fn mount(from: Option<&Path>, to: &Path) -> bool {
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).unwrap();
    let to = c(to);
    let done = unsafe {
        match from.map(c) {
            Some(from) => libc::mount(from.as_ptr(), to.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null()),
            None => libc::mount(c"none".as_ptr(), to.as_ptr(), c"tmpfs".as_ptr(), 0, std::ptr::null()),
        }
    } == 0;
    assert!(done || std::env::var_os("TRDU_TEST_ALL").is_none(), "cannot mount: {}", io::Error::last_os_error());
    done
}

fn unmount(at: &Path) {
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

#[test]
fn a_folder_goes_and_its_neighbours_stay() {
    let Some(r) = place_to_delete("tree") else { return };
    for f in ["a/1", "a/b/2", "a/b/c/3", "keep", "ab/4"] {
        write(&r.join(f));
    }
    let s = Scanned::new(&r);
    let victims = [s.ask("a").unwrap()];
    let p = Progress::default();
    let out = Base::new(&s.tree).remove(&s.tree, &victims, &p, &mut |path, why| panic!("{path:?}: {why}"));
    assert!(s.went(&out, "a") && out.gone.len() == 1 && out.kept_count == 0 && !r.join("a").exists());
    assert_eq!(p.removed.load(Ordering::Relaxed), 6);
    assert!(r.join("keep").exists() && r.join("ab/4").exists());
    assert!(s.went(&s.delete("keep"), "keep") && !r.join("keep").exists());
    s.end();
}

#[test]
fn links_go_and_what_they_lead_to_stays() {
    let Some(r) = place_to_delete("links") else { return };
    write(&r.join("safe/file"));
    fs::create_dir(r.join("a")).unwrap();
    symlink("../safe", r.join("a/inside")).unwrap();
    symlink("safe", r.join("top")).unwrap();
    fs::hard_link(r.join("safe/file"), r.join("a/name")).unwrap();
    let s = Scanned::new(&r);
    let out = s.delete_after(&["a", "top"], || {});
    assert!(s.went(&out, "a") && s.went(&out, "top"));
    assert!(fs::read_to_string(r.join("safe/file")).unwrap().ends_with("safe/file"));
    s.end();
}

/// As in ncdu, only names the scan saw are removed.
#[test]
fn files_made_after_the_scan_stay() {
    let Some(r) = place_to_delete("later") else { return };
    for f in ["a/old", "a/b/old", "a/c/old"] {
        write(&r.join(f));
    }
    let s = Scanned::new(&r);
    write(&r.join("a/b/new"));
    write(&r.join("a/made/later/file"));
    let out = s.delete("a");
    assert_eq!(kept(&out), [("a/b", "holds files made after the scan")]);
    assert!(r.join("a/b/new").exists() && r.join("a/made/later/file").exists());
    assert!(!r.join("a/old").exists() && !r.join("a/b/old").exists() && !r.join("a/c").exists());
    assert!(s.went(&out, "a/old") && s.went(&out, "a/b/old") && s.went(&out, "a/c") && !s.went(&out, "a"));
    s.end();
}

/// What took the place of an item, before the question or after it, is left alone.
#[test]
fn something_else_under_the_same_name_stays() {
    let Some(r) = place_to_delete("swapped") else { return };
    type Swap = fn(&Path);
    let swaps: [(&str, Swap, &str); 6] = [
        ("file", |p| fs::rename(p.with_file_name("other"), p).unwrap(), "file"),
        ("file", |p| (fs::remove_file(p).unwrap(), write(&p.join("photos/1"))).1, "file/photos/1"),
        ("file", |p| (fs::remove_file(p).unwrap(), symlink("other", p).unwrap()).1, "other"),
        ("dir", |p| (fs::rename(p, p.with_file_name("moved")).unwrap(), write(&p.join("x"))).1, "dir/x"),
        ("dir", |p| (fs::rename(p, p.with_file_name("moved")).unwrap(), write(p)).1, "dir"),
        ("dir", |p| (fs::rename(p, p.with_file_name("moved")).unwrap(), symlink("full", p).unwrap()).1, "full/x"),
    ];
    for (n, (victim, swap, survivor)) in swaps.into_iter().enumerate() {
        for late in [false, true] {
            let r = r.join(format!("{n}-{late}"));
            for f in ["file", "other", "dir/x", "full/x"] {
                write(&r.join(f));
            }
            let s = Scanned::new(&r);
            if late {
                let out = s.delete_after(&[victim], || swap(&r.join(victim)));
                assert_eq!((out.gone.len(), kept(&out)), (0, vec![(victim, "changed since the scan")]), "{n}");
            } else {
                swap(&r.join(victim));
                assert_eq!(s.ask(victim).unwrap_err().to_string(), "changed since the scan", "{n}");
            }
            assert!(r.join(survivor).exists(), "{n}");
        }
    }
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn a_file_replaced_deep_inside_stays() {
    let Some(r) = place_to_delete("inside") else { return };
    for f in ["a/b/1", "a/b/2", "a/z", "new"] {
        write(&r.join(f));
    }
    let s = Scanned::new(&r);
    fs::rename(r.join("new"), r.join("a/b/1")).unwrap();
    let out = s.delete("a");
    assert_eq!(kept(&out), [("a/b/1", "changed since the scan")]);
    assert!(fs::read_to_string(r.join("a/b/1")).unwrap().ends_with("/new"));
    assert!(!r.join("a/b/2").exists() && !r.join("a/z").exists());
    s.end();
}

/// The scanned folder is moved away and its path leads somewhere else.
#[test]
fn another_folder_at_the_scanned_path_is_not_touched() {
    let Some(r) = place_to_delete("root") else { return };
    for by_link in [true, false] {
        let r = r.join(by_link.to_string());
        write(&r.join("way/projects/cache/1"));
        write(&r.join("elsewhere/projects/cache/1"));
        let s = Scanned::new(&r.join("way/projects"));
        let swap = |from: &str| {
            fs::rename(r.join("way"), r.join("moved")).unwrap();
            if by_link { symlink(from, r.join("way")).unwrap() } else { fs::rename(r.join(from), r.join("way")).unwrap() }
        };
        let out = s.delete_after(&["cache"], || swap("elsewhere"));
        assert_eq!(kept(&out), [("cache", "changed since the scan")]);
        assert_eq!(s.ask("cache").unwrap_err().to_string(), "changed since the scan");
        assert!(r.join("way/projects/cache/1").exists() && r.join("moved/projects/cache/1").exists());
    }
    fs::remove_dir_all(r).unwrap();
}

/// The very same files, now kept in another place that the old path leads to.
#[test]
fn what_was_moved_away_is_not_followed() {
    let Some(r) = place_to_delete("moved") else { return };
    write(&r.join("scan/a/x"));
    write(&r.join("archive/keep"));
    let s = Scanned::new(&r.join("scan"));
    fs::rename(r.join("scan/a"), r.join("archive/a")).unwrap();
    symlink("../archive/a", r.join("scan/a")).unwrap();
    assert_eq!(s.ask("a/x").unwrap_err().to_string(), "changed since the scan");

    let s = Scanned::new(&r.join("archive"));
    fs::rename(r.join("archive"), r.join("safe")).unwrap();
    symlink("safe", r.join("archive")).unwrap();
    assert_eq!(s.ask("a/x").unwrap_err().to_string(), "changed since the scan");

    // A new folder at the old path, holding the old files.
    fs::remove_file(r.join("archive")).unwrap();
    fs::create_dir(r.join("archive")).unwrap();
    fs::rename(r.join("safe/a"), r.join("archive/a")).unwrap();
    assert_eq!(s.ask("a/x").unwrap_err().to_string(), "changed since the scan");
    assert!(r.join("archive/a/x").exists());
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn what_is_gone_already_is_told_apart_from_what_moved() {
    let Some(r) = place_to_delete("missing") else { return };
    write(&r.join("p/big"));
    write(&r.join("small"));
    let s = Scanned::new(&r);
    let out = s.delete_after(&["small", "p/big"], || {
        fs::remove_file(r.join("small")).unwrap();
        fs::rename(r.join("p"), r.join("q")).unwrap();
    });
    assert_eq!(out.missing, [s.tree.find("small").unwrap()]);
    assert_eq!((out.gone.len(), kept(&out)), (0, vec![("p/big", "changed since the scan")]));
    assert!(r.join("q/big").exists());
    s.end();
}

#[test]
fn paths_that_leave_the_folder_are_refused() {
    let Some(r) = place_to_delete("escape") else { return };
    write(&r.join("a/x"));
    let s = Scanned::new(&r);
    let a = s.tree.find("a").unwrap();
    for bad in ["", "..", "a/..", ".", "/", "/a", "../escape/a", "a/../a"] {
        assert!(Base::new(&s.tree).identify(&s.tree, a, Path::new(bad)).is_err(), "{bad:?}");
    }
    s.end();
}

#[test]
fn a_locked_folder_keeps_its_files_and_the_rest_goes() {
    let Some(r) = place_to_delete("locked") else { return };
    for f in ["a/shut/x", "a/free", "b"] {
        write(&r.join(f));
    }
    fs::set_permissions(r.join("a/shut"), fs::Permissions::from_mode(0o500)).unwrap();
    let s = Scanned::new(&r);
    let out = s.delete_after(&["a", "b"], || {});
    fs::set_permissions(r.join("a/shut"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(kept(&out), [("a/shut/x", "Permission denied")]);
    assert!(r.join("a/shut/x").exists() && !r.join("a/free").exists() && !r.join("b").exists());
    s.end();
}

/// The first thing that cannot go stops everything, unless the user says otherwise.
#[test]
fn an_error_asks_and_stop_means_stop() {
    let Some(r) = place_to_delete("ask") else { return };
    for (n, (answer, asked, left)) in [(Answer::Stop, 1, 5), (Answer::Skip, 2, 2), (Answer::SkipAll, 1, 2)].into_iter().enumerate() {
        let r = r.join(n.to_string());
        for f in ["0/shut/x", "1", "2", "3/shut/x", "4"] {
            write(&r.join(f));
        }
        let lock = |mode| ["0/shut", "3/shut"].iter().for_each(|d| fs::set_permissions(r.join(d), fs::Permissions::from_mode(mode)).unwrap());
        lock(0o500);
        let s = Scanned::new(&r);
        let victims: Vec<Victim> = ["0", "1", "2", "3", "4"].iter().map(|p| s.ask(p).unwrap()).collect();
        let mut times = 0;
        let out = Base::new(&s.tree).remove(&s.tree, &victims, &Progress::default(), &mut |_, why| {
            assert_eq!(why, "Permission denied");
            times += 1;
            answer
        });
        lock(0o700);
        assert_eq!((times, fs::read_dir(&r).unwrap().count()), (asked, left), "{answer:?}");
        assert_eq!(out.stopped, answer == Answer::Stop);
    }
    fs::remove_dir_all(r).unwrap();
}

/// Stops after a number of items, wherever that falls: between marked files or inside a
/// folder. Nothing more goes, and the outcome names exactly what went.
#[test]
fn a_stop_takes_hold_before_the_next_item() {
    let Some(r) = place_to_delete("stop") else { return };
    let names: Vec<String> = (0..40).map(|n| if n < 20 { format!("f{n}") } else { format!("d/{}/{n}", n % 3) }).collect();
    names.iter().for_each(|n| write(&r.join(n)));
    let s = Scanned::new(&r);
    let mut paths: Vec<&str> = names[..20].iter().map(String::as_str).collect();
    paths.push("d");
    let victims: Vec<Victim> = paths.iter().map(|p| s.ask(p).unwrap()).collect();

    let p = Progress::default();
    p.stop.store(true, Ordering::Relaxed);
    let out = Base::new(&s.tree).remove(&s.tree, &victims, &p, &mut |_, _| Answer::Skip);
    assert!(out.stopped && out.gone.is_empty() && names.iter().all(|n| r.join(n).exists()));

    // A swapped file makes the remover ask, which is the moment the stop comes.
    let p = Progress::default();
    fs::remove_file(r.join("f7")).unwrap();
    write(&r.join("f7"));
    let out = Base::new(&s.tree).remove(&s.tree, &victims, &p, &mut |_, _| {
        p.stop.store(true, Ordering::Relaxed);
        Answer::Skip
    });
    assert_eq!((out.stopped, out.gone.len(), p.removed.load(Ordering::Relaxed)), (true, 7, 7));
    assert_eq!(names.iter().filter(|n| r.join(n).exists()).count(), 33);
    s.end();
}

#[test]
fn a_nested_subvolume_is_refused() {
    let Some(r) = place_to_delete("subvolume") else { return };
    write(&r.join("a/file"));
    if !subvolume(&r.join("a/sub")) {
        assert!(std::env::var_os("TRDU_TEST_ALL").is_none(), "cannot make a subvolume");
        fs::remove_dir_all(r).unwrap();
        return;
    }
    fs::write(r.join("a/sub/x"), vec![7; 1 << 20]).unwrap();
    fs::File::open(r.join("a/sub/x")).unwrap().sync_all().unwrap();
    let s = Scanned::new(&r);
    let a = s.tree.find("a").unwrap();
    let (frees, maybe) = s.tree.frees(a);
    let both = s.tree.together(&[a]);
    assert!(both.disk >= 1 << 20 && frees + maybe < 1 << 20, "what a delete leaves is not promised");
    assert_eq!((both.frees, both.maybe), (frees, maybe));
    assert_eq!(s.ask("a/sub").unwrap_err().to_string(), "btrfs subvolume or dataset");
    assert_eq!(s.tree.outermost(&[a, s.tree.find("a/sub").unwrap(), s.tree.find("a/file").unwrap()]).len(), 2);
    let out = s.delete("a");
    assert_eq!(kept(&out), [("a/sub", "btrfs subvolume or dataset")]);
    assert!(r.join("a/sub/x").exists() && !r.join("a/file").exists());
    s.end();
}

#[test]
fn mounts_are_never_entered() {
    let Some(r) = place_to_delete("mounts") else { return };
    for f in ["a/file", "store/x", "disk/media/film", "disk/other"] {
        write(&r.join(f));
    }
    for d in ["a/bound", "a/memory", "media", "a/late"] {
        fs::create_dir_all(r.join(d)).unwrap();
    }
    if !mount(Some(&r.join("store")), &r.join("a/bound")) {
        return;
    }
    mount(None, &r.join("a/memory"));
    write(&r.join("a/memory/y"));
    // The same files at two places: `disk/media` also shows as `media`.
    mount(Some(&r.join("disk/media")), &r.join("media"));
    let s = Scanned::new(&r);

    let elsewhere = format!("mounted on {}", r.join("media").display());
    assert_eq!(s.ask("disk/media").unwrap_err().to_string(), elsewhere);
    assert_eq!(s.ask("media").unwrap_err().to_string(), "mount point");
    let out = s.delete("disk");
    assert_eq!(kept(&out), [("disk/media", elsewhere.as_str())]);
    assert!(r.join("media/film").exists() && !r.join("disk/other").exists());

    // One more appears between the question and the delete.
    let out = s.delete_after(&["a"], || assert!(mount(Some(&r.join("store")), &r.join("a/late"))));
    let mut stayed = kept(&out);
    stayed.sort_unstable();
    assert_eq!(stayed, [("a/bound", "mount point"), ("a/late", "mount point"), ("a/memory", "mount point")]);
    assert!(r.join("store/x").exists() && r.join("a/memory/y").exists() && !r.join("a/file").exists());
    ["a/late", "media", "a/memory", "a/bound"].iter().for_each(|m| unmount(&r.join(m)));
    s.end();
}

/// While the first problem waits for an answer, a folder that is to go gets a second place.
#[test]
fn a_mount_made_during_the_delete_is_noticed() {
    let Some(r) = place_to_delete("mounts-late") else { return };
    for f in ["a/shut/x", "a/disk/media/film", "a/disk/other"] {
        write(&r.join(f));
    }
    fs::create_dir(r.join("media")).unwrap();
    fs::set_permissions(r.join("a/shut"), fs::Permissions::from_mode(0o500)).unwrap();
    let s = Scanned::new(&r);
    let mut mounted = None;
    let out = Base::new(&s.tree).remove(&s.tree, &[s.ask("a").unwrap()], &Progress::default(), &mut |_, _| {
        mounted.get_or_insert_with(|| mount(Some(&r.join("a/disk/media")), &r.join("media")));
        Answer::Skip
    });
    fs::set_permissions(r.join("a/shut"), fs::Permissions::from_mode(0o700)).unwrap();
    if mounted == Some(true) {
        let elsewhere = format!("mounted on {}", r.join("media").display());
        assert_eq!(kept(&out), [("a/shut/x", "Permission denied"), ("a/disk/media", elsewhere.as_str())]);
        assert!(r.join("media/film").exists() && !r.join("a/disk/other").exists());
        unmount(&r.join("media"));
    }
    s.end();
}

/// The same with a folder that is already being emptied: the one chosen, or one inside. What is
/// left in it stays, and the rest goes.
#[test]
fn a_folder_mounted_elsewhere_is_emptied_no_further() {
    let Some(r) = place_to_delete("mounts-inside") else { return };
    for (n, which) in ["a", "a/b"].into_iter().enumerate() {
        let r = r.join(n.to_string());
        for f in ["a/first", "a/b/shut/x", "a/b/c/film", "a/b/film", "a/last"] {
            write(&r.join(f));
        }
        fs::create_dir(r.join("media")).unwrap();
        fs::set_permissions(r.join("a/b/shut"), fs::Permissions::from_mode(0o500)).unwrap();
        let s = Scanned::new(&r);
        let mut mounted = None;
        let out = Base::new(&s.tree).remove(&s.tree, &[s.ask("a").unwrap()], &Progress::default(), &mut |_, _| {
            mounted.get_or_insert_with(|| mount(Some(&r.join(which)), &r.join("media")));
            Answer::Skip
        });
        fs::set_permissions(r.join("a/b/shut"), fs::Permissions::from_mode(0o700)).unwrap();
        if mounted == Some(true) {
            unmount(&r.join("media"));
            let elsewhere = format!("mounted on {}", r.join("media").display());
            assert_eq!(kept(&out), [("a/b/shut/x", "Permission denied"), (which, elsewhere.as_str())]);
            assert!(r.join("a/b/film").exists() && r.join("a/b/c/film").exists() && !r.join("a/first").exists());
            assert_eq!(r.join("a/last").exists(), which == "a");
        }
        s.end();
    }
    fs::remove_dir_all(r).unwrap();
}

/// Another program moves a folder away while it is being emptied and makes a new one.
#[test]
fn a_new_folder_with_the_old_name_stays() {
    let Some(r) = place_to_delete("new-folder") else { return };
    for n in 0..3000 {
        write(&r.join(format!("a/{n}")));
    }
    let s = Scanned::new(&r);
    let victims = [s.ask("a").unwrap()];
    let out = std::thread::scope(|t| {
        t.spawn(|| {
            while r.join("a/0").exists() {}
            fs::rename(r.join("a"), r.join("moved")).unwrap();
            fs::create_dir(r.join("a")).unwrap();
        });
        Base::new(&s.tree).remove(&s.tree, &victims, &Progress::default(), &mut |_, _| Answer::Skip)
    });
    assert_eq!(kept(&out), [("a", "changed since the scan")]);
    assert!(r.join("a").exists() && fs::read_dir(r.join("moved")).unwrap().count() == 0);
    s.end();
}

/// Two paths to one file through a bind mount: a rescan of one side must not turn the file
/// into two, or deleting the "copy" loses the only one.
#[test]
fn a_rescan_lists_a_file_once() {
    let Some(r) = place_to_delete("rescan") else { return };
    write(&r.join("store/photo"));
    write(&r.join("proj/x"));
    fs::create_dir(r.join("proj/bound")).unwrap();
    if !mount(Some(&r.join("store")), &r.join("proj/bound")) {
        return;
    }
    let mut s = Scanned::new(&r);
    assert_eq!(s.listed("photo"), 1);
    assert_eq!(s.rescan("proj"), Path::new("proj"));
    assert_eq!(s.listed("photo"), 1);
    unmount(&r.join("proj/bound"));
    s.end();
}

/// The mount point of the other place may be out of reach, covered, or in memory.
#[test]
fn a_folder_mounted_elsewhere_is_found_however_it_is_hidden() {
    let Some(r) = place_to_delete("hidden") else { return };
    for d in ["scan/shut", "scan/covered", "memory", "closed/a", "b"] {
        write(&r.join(d).join("x"));
    }
    if !mount(Some(&r.join("scan/shut")), &r.join("closed/a")) {
        return;
    }
    mount(Some(&r.join("scan/covered")), &r.join("b"));
    mount(None, &r.join("b"));
    fs::set_permissions(r.join("closed"), fs::Permissions::from_mode(0o000)).unwrap();
    let s = Scanned::new(&r.join("scan"));
    for folder in ["shut", "covered"] {
        assert!(s.ask(folder).unwrap_err().to_string().starts_with("mounted on "), "{folder}");
    }
    fs::set_permissions(r.join("closed"), fs::Permissions::from_mode(0o700)).unwrap();

    mount(None, &r.join("memory"));
    write(&r.join("memory/keep/x"));
    fs::create_dir(r.join("memory/view")).unwrap();
    mount(Some(&r.join("memory/keep")), &r.join("memory/view"));
    let s = Scanned::new(&r.join("memory"));
    assert_eq!(s.ask("keep").unwrap_err().to_string(), format!("mounted on {}", r.join("memory/view").display()));
    for m in ["memory/view", "memory", "b", "b", "closed/a"] {
        unmount(&r.join(m));
    }
    fs::remove_dir_all(r).unwrap();
}

/// The question promises what the delete then gives.
#[test]
fn a_folder_that_holds_one_mounted_elsewhere_frees_less() {
    let Some(r) = place_to_delete("promise") else { return };
    for (f, mib) in [("a/small", 1), ("a/disk/film", 4)] {
        write(&r.join(f));
        fs::write(r.join(f), vec![7; mib << 20]).unwrap();
        fs::File::open(r.join(f)).unwrap().sync_all().unwrap();
    }
    fs::create_dir(r.join("media")).unwrap();
    if !mount(Some(&r.join("a/disk")), &r.join("media")) {
        return;
    }
    let mut s = Scanned::new(&r);
    let a = s.tree.find("a").unwrap();
    let (promised, row) = (s.tree.together(&[a]), s.tree.frees(a));
    assert_eq!((promised.frees, promised.maybe), row);
    let out = s.delete("a");
    s.update(&out);
    let freed = &out;
    assert!(freed.frees >= 1 << 20 && promised.frees < 2 << 20 && promised.frees - freed.frees < 64 << 10, "{promised:?} {freed:?}");
    unmount(&r.join("media"));
    s.end();
}

#[test]
fn what_moved_out_or_got_a_new_name_is_not_counted_as_freed() {
    let Some(r) = place_to_delete("freed") else { return };
    for f in ["project/raw/video", "project/small", "a/big", "b/x"] {
        write(&r.join(f));
    }
    let s = Scanned::new(&r);
    fs::rename(r.join("project/raw/video"), r.join("saved")).unwrap();
    let out = s.delete("project");
    assert!(s.went(&out, "project") && out.missing == [s.tree.find("project/raw/video").unwrap()]);
    let out = s.delete_after(&["a/big"], || fs::hard_link(r.join("a/big"), r.join("b/big2")).unwrap());
    assert_eq!(kept(&out), [("a/big", "changed since the scan")]);
    assert!(r.join("saved").exists() && r.join("a/big").exists());
    s.end();
}

/// What was mounted at the scan may not be at the question, and the other way round.
#[test]
fn an_unmounted_folder_counts_again() {
    let Some(r) = place_to_delete("unmounted") else { return };
    write(&r.join("parent/child/film"));
    fs::write(r.join("parent/child/film"), vec![7; 1 << 20]).unwrap();
    fs::File::open(r.join("parent/child/film")).unwrap().sync_all().unwrap();
    fs::create_dir(r.join("media")).unwrap();
    if !mount(Some(&r.join("parent/child")), &r.join("media")) {
        return;
    }
    let mut s = Scanned::new(&r);
    let parent = s.tree.find("parent").unwrap();
    assert!(s.tree.frees(parent).0 < 1 << 20);
    unmount(&r.join("media"));
    assert!(s.tree.set_apart(&Base::new(&s.tree).mounted));
    assert!(s.tree.frees(parent).0 >= 1 << 20 && s.tree.together(&[parent]).frees >= 1 << 20);
    assert!(s.went(&s.delete("parent"), "parent"));
    s.end();
}

/// One name of a file goes, the other was renamed out of the scan: nothing is freed.
#[test]
fn a_name_that_moved_away_still_holds_the_file() {
    let Some(r) = place_to_delete("renamed") else { return };
    write(&r.join("scan/a/x"));
    fs::write(r.join("scan/a/x"), vec![7; 1 << 20]).unwrap();
    fs::File::open(r.join("scan/a/x")).unwrap().sync_all().unwrap();
    fs::create_dir(r.join("scan/b")).unwrap();
    fs::hard_link(r.join("scan/a/x"), r.join("scan/b/y")).unwrap();
    let mut s = Scanned::new(&r.join("scan"));
    let out = s.delete_after(&["a", "b"], || fs::rename(r.join("scan/b/y"), r.join("kept")).unwrap());
    assert!(s.went(&out, "a") && s.went(&out, "b") && r.join("kept").exists());
    assert!(out.frees < 1 << 20 && out.maybe == 0);
    s.update(&out);
    fs::remove_dir_all(r).unwrap();
}

/// Files made while the scan runs, or just before it, can be deleted like any other.
#[test]
fn files_made_during_a_scan_can_go() {
    let Some(r) = place_to_delete("during") else { return };
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (mut rounds, mut seen, mut refused) = (0, 0, Vec::new());
    std::thread::scope(|t| {
        t.spawn(|| {
            for n in 0.. {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                write(&r.join(format!("{}/{n}", n % 7)));
            }
        });
        // On a busy disk the files come slowly.
        while (rounds < 10 || seen < 100) && refused.is_empty() {
            let s = Scanned::new(&r);
            let base = Base::new(&s.tree);
            for (item, _) in (0..s.tree.dirs.len() as u32).flat_map(|d| s.tree.children(d)) {
                let path = s.tree.path(item);
                refused.extend(base.identify(&s.tree, item, &path).is_err().then_some(path));
                seen += 1;
            }
            rounds += 1;
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert!(refused.is_empty(), "{refused:?}");
    fs::remove_dir_all(r).unwrap();
}

/// Deleted, made again and opened with a new scan: it is the folder on the screen now.
#[test]
fn a_folder_made_again_can_go_after_a_rescan() {
    let Some(r) = place_to_delete("again") else { return };
    write(&r.join("build/old"));
    let mut s = Scanned::new(&r);
    fs::remove_dir_all(r.join("build")).unwrap();
    write(&r.join("build/new"));
    assert!(s.ask("build").is_err());
    // It is another folder, so the one above it is scanned.
    assert_eq!(s.rescan("build"), Path::new(""));
    assert!(s.went(&s.delete("build"), "build") && !r.join("build").exists());
    s.end();
}

/// What was hidden below a mount is listed after the mount is gone, and counted as going.
#[test]
fn what_a_mount_had_hidden_is_promised_after_a_rescan() {
    let Some(r) = place_to_delete("uncovered") else { return };
    write(&r.join("scan/parent/child/precious"));
    fs::write(r.join("scan/parent/child/precious"), vec![7; 3 << 20]).unwrap();
    fs::File::open(r.join("scan/parent/child/precious")).unwrap().sync_all().unwrap();
    write(&r.join("other/x"));
    if !mount(Some(&r.join("other")), &r.join("scan/parent/child")) {
        return;
    }
    let mut s = Scanned::new(&r.join("scan"));
    unmount(&r.join("scan/parent/child"));
    s.rescan("parent/child");
    let parent = s.tree.find("parent").unwrap();
    assert!(s.tree.find("parent/child/precious").is_some() && s.tree.together(&[parent]).frees >= 3 << 20);
    assert!(s.went(&s.delete("parent"), "parent") && !r.join("scan/parent").exists());
    s.end();
}

/// A folder mounted over another one after the scan shows files that are listed already.
#[test]
fn a_mount_made_after_the_scan_does_not_list_a_file_twice() {
    let Some(r) = place_to_delete("bound") else { return };
    write(&r.join("real/only"));
    fs::create_dir(r.join("other")).unwrap();
    let mut s = Scanned::new(&r);
    if !mount(Some(&r.join("real")), &r.join("other")) {
        return;
    }
    assert_eq!(s.rescan("other"), Path::new(""));
    assert_eq!(s.listed("only"), 1);
    unmount(&r.join("other"));
    s.end();
}

/// Mounted on itself a folder keeps its number, so only the mount tells that it was to stay.
#[test]
fn what_the_question_said_stays_does_stay() {
    let Some(r) = place_to_delete("itself") else { return };
    write(&r.join("p/m/x"));
    if !mount(Some(&r.join("p/m")), &r.join("p/m")) {
        return;
    }
    let s = Scanned::new(&r);
    let out = s.delete_after(&["p"], || unmount(&r.join("p/m")));
    assert!(r.join("p/m/x").exists() && !s.went(&out, "p"), "{out:?}");
    s.end();
}

/// Neither goes with the folder, so the folder is refused before anything is promised.
#[test]
fn a_folder_that_holds_a_mounted_file_or_a_new_mount_is_refused() {
    let Some(r) = place_to_delete("holds") else { return };
    for f in ["p/deep/big", "q/m/x", "fine/x", "elsewhere"] {
        write(&r.join(f));
    }
    let s = Scanned::new(&r);
    if !mount(Some(&r.join("p/deep/big")), &r.join("elsewhere")) {
        return;
    }
    mount(None, &r.join("q/m"));
    assert_eq!(s.ask("p").unwrap_err().to_string(), format!("holds big, mounted on {}", r.join("elsewhere").display()));
    assert_eq!(s.ask("q").unwrap_err().to_string(), "holds m, mount point");
    assert!(s.ask("fine").is_ok());
    unmount(&r.join("elsewhere"));
    unmount(&r.join("q/m"));
    s.end();
}

#[test]
fn a_file_cut_short_after_the_scan_gave_less() {
    let Some(r) = place_to_delete("short") else { return };
    write(&r.join("log"));
    fs::write(r.join("log"), vec![7; 3 << 20]).unwrap();
    fs::File::open(r.join("log")).unwrap().sync_all().unwrap();
    let s = Scanned::new(&r);
    let out = s.delete_after(&["log"], || fs::write(r.join("log"), b"").unwrap());
    assert!(s.went(&out, "log"));
    assert_eq!((out.frees, out.maybe), (0, 0));
    s.end();
}

#[test]
fn odd_names_go_and_their_look_alikes_stay() {
    let Some(r) = place_to_delete("names") else { return };
    let odd: [&[u8]; 6] = [b"a\xff", b"new\nline", b"-rf", b"*", b"$(x) `y`", &[b'n'; 255]];
    let near: [&[u8]; 5] = [b"a\xfe", b"new", b"rf", b"star", &[b'n'; 254]];
    for n in odd.iter().chain(&near) {
        fs::write(r.join(OsStr::from_bytes(n)), "x").unwrap();
    }
    let s = Scanned::new(&r);
    let base = Base::new(&s.tree);
    let victims: Vec<Victim> = s.tree.children(0).filter(|(i, _)| odd.contains(&s.tree.name(*i).as_bytes())).map(|(item, _)| {
        let path = s.tree.path(item);
        Victim { item, identity: base.identify(&s.tree, item, &path).unwrap(), path }
    }).collect();
    let out = base.remove(&s.tree, &victims, &Progress::default(), &mut |p, why| panic!("{p:?}: {why}"));
    assert_eq!(out.gone.len(), odd.len());
    let mut left: Vec<_> = fs::read_dir(&r).unwrap().map(|e| e.unwrap().file_name().as_bytes().to_vec()).collect();
    left.sort();
    assert_eq!(left, { let mut n: Vec<_> = near.iter().map(|n| n.to_vec()).collect(); n.sort(); n });
    s.end();
}

#[test]
fn a_very_deep_tree() {
    let Some(r) = place_to_delete("deep") else { return };
    let mut at: OwnedFd = fs::File::open(&r).unwrap().into();
    for name in std::iter::once("a".into()).chain(std::iter::repeat_n("d".repeat(200), 60)) {
        let name = CString::new(name).unwrap();
        assert_eq!(unsafe { libc::mkdirat(at.as_raw_fd(), name.as_ptr(), 0o700) }, 0);
        at = sys::open_dir(at.as_raw_fd(), &name).unwrap();
    }
    assert_eq!(unsafe { libc::symlinkat(c"x".as_ptr(), at.as_raw_fd(), c"end".as_ptr()) }, 0);
    let s = Scanned::new(&r);
    assert!(s.went(&s.delete("a"), "a") && !r.join("a").exists());
    s.end();
}
