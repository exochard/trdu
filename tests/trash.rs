//! Moves real files made for the test to the trash and back. Runs only in the sandbox.

mod common;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use common::{mount, place_to_delete, reflink, subvolume, unmount};
use trdu::delete::{Answer, Base, Outcome, Progress, Victim};
use trdu::look;
use trdu::scan::{Options, scan};
use trdu::trash::{self, Bins, Contents, Moved};
use trdu::tree::{Item, Totals, Tree};

const KIB: usize = 1024;

fn options() -> Options {
    Options { threads: 4, ..Options::default() }
}

fn scanned(root: &Path) -> Tree {
    scan(root, &options(), &Default::default()).unwrap()
}

/// A scan, and the trash of somebody whose programs keep their data in `data`.
struct Sample {
    root: PathBuf,
    tree: Tree,
    bins: Bins,
}

impl Sample {
    fn new(root: &Path, data: &Path) -> Self {
        Self { root: root.to_owned(), tree: scanned(root), bins: Bins::new(Some(data.to_owned())) }
    }
    fn items(&self, paths: &[&str]) -> Vec<Item> {
        paths.iter().map(|p| self.tree.find(p).unwrap_or_else(|| panic!("{p} was not scanned"))).collect()
    }
    fn ask(&self, paths: &[&str]) -> Vec<Victim> {
        let base = Base::new(&self.tree);
        let victim = |(item, path): (Item, &&str)| Victim { item, path: path.into(), identity: base.identify(&self.tree, item, Path::new(path)).unwrap() };
        self.items(paths).into_iter().zip(paths).map(victim).collect()
    }
    /// What the question says about the trash.
    fn offer(&self, path: &str) -> Result<(), String> {
        self.bins.offer(&self.tree, &self.items(&[path]), &HashSet::new())
    }
    fn take(&self, victims: &[Victim]) -> (Outcome, Vec<Moved>) {
        self.bins.take(&self.tree, victims, &Progress::default(), &mut |_, _| Answer::Skip)
    }
    /// Moves one thing, which has to work.
    fn moved(&self, path: &str) -> Moved {
        let (out, mut moved) = self.take(&self.ask(&[path]));
        assert!(out.gone.len() == 1 && moved.len() == 1 && out.kept_count == 0, "{path}: {out:?}");
        moved.remove(0)
    }
    /// Tries to move one thing, which has to stay, and with it all there is. Returns why.
    fn stays(&self, path: &str) -> String {
        self.stays_after(path, || {})
    }
    /// The same, if something happens between the question and the move.
    fn stays_after(&self, path: &str, meanwhile: impl FnOnce()) -> String {
        let victims = self.ask(&[path]);
        meanwhile();
        let (before, untouched) = (names(self.root.parent().unwrap()), changed_last(&self.root));
        let (out, moved) = self.take(&victims);
        assert!(moved.is_empty() && out.gone.is_empty() && out.kept.len() == 1, "{path}: {out:?}");
        assert_eq!(names(self.root.parent().unwrap()), before, "{path}");
        assert_eq!(changed_last(&self.root), untouched, "{path} was away for a moment");
        format!("{}: {}", out.kept[0].0.display(), out.kept[0].1)
    }
    /// What the program does with the list after a move, there or back.
    fn update(&mut self, moved: &[Moved]) {
        let paths: Vec<PathBuf> = moved.iter().flat_map(|m| [m.from.clone(), m.path(), m.note()]).collect();
        self.look_at(&paths);
    }
    fn look_at(&mut self, paths: &[PathBuf]) {
        let (gone, new) = trash::changes(&self.tree, paths, &options(), &Default::default());
        let seen = look::after_change(&self.tree, &gone, &new, 4);
        self.tree.update(&gone, new, seen);
    }
    /// The list says what a new scan says. Only the length of the folders themselves may differ:
    /// btrfs changes it with every name.
    fn is_as_new(&self, when: &str) {
        let fresh = scanned(&self.root);
        let dirs = |t: &Tree| {
            let live = (0..t.dirs.len() as u32).filter(|d| *d == 0 || t.item_of(*d).is_some());
            live.map(|d| (t.dir_path(d), Totals { apparent: 0, ..t.dirs[d as usize].totals })).collect::<BTreeMap<_, _>>()
        };
        assert_eq!(dirs(&self.tree), dirs(&fresh), "{when}");
        let files = |t: &Tree| (0..t.dirs.len() as u32).flat_map(|d| t.children(d)).map(|(i, e)| (t.path(i), t.disk(e), t.frees(i))).collect::<BTreeSet<_>>();
        assert_eq!(files(&self.tree), files(&fresh), "{when}");
        assert_eq!(self.tree.on_filesystem(self.tree.dirs[0].filesystem).0, self.tree.total().disk, "{when}");
    }
    fn contents(&self) -> Contents {
        self.bins.contents(&self.tree, &options(), &Default::default()).unwrap()
    }
    /// What is in the trash: its name there, where it was, and when it went.
    fn listed(&self) -> Vec<(String, Option<PathBuf>, String)> {
        let c = self.contents();
        let things = c.bins.iter().flat_map(|(dir, _)| c.tree.children(*dir));
        let mut listed: Vec<_> = things.map(|(i, _)| (c.tree.name(i).to_string_lossy().into_owned(), c.notes[&i].from.clone(), c.notes[&i].deleted.clone())).collect();
        listed.sort();
        listed
    }
}

fn write(path: &Path, kib: usize) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![7; kib * KIB]).unwrap();
    fs::File::open(path).unwrap().sync_all().unwrap();
}

/// Every name below a folder with the file it stands for. Links are not followed.
fn names(of: &Path) -> BTreeMap<PathBuf, (u64, u64)> {
    let (mut found, mut open) = (BTreeMap::new(), vec![of.to_owned()]);
    while let Some(dir) = open.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let path = e.unwrap().path();
            let m = fs::symlink_metadata(&path).unwrap();
            found.insert(path.clone(), (m.dev(), m.ino()));
            open.extend(m.is_dir().then_some(path));
        }
    }
    found
}

/// When each of these changed last. A move there and back shows too.
fn changed_last(of: &Path) -> BTreeMap<PathBuf, (i64, i64)> {
    names(of).into_keys().map(|path| fs::symlink_metadata(&path).map(|m| (path, (m.ctime(), m.ctime_nsec()))).unwrap()).collect()
}

fn id(path: &Path) -> (u64, u64) {
    let m = fs::symlink_metadata(path).unwrap();
    (m.dev(), m.ino())
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// What a program makes for its user alone is so without the help of the shell.
fn open_to_others() {
    unsafe { libc::umask(0o022) };
}

fn me() -> u32 {
    unsafe { libc::getuid() }
}

/// A trash is made as the specification says: for nobody else, with a note of where it was.
#[test]
fn a_move_can_be_undone() {
    let Some(r) = place_to_delete("trash") else { return };
    open_to_others();
    let (root, data) = (r.join("scan"), r.join("data"));
    let odd = "a b/100% ünï=\n;#.txt";
    for f in ["a/1", "a/b/2", "keep", odd] {
        write(&root.join(f), 8);
    }
    symlink("../keep", root.join("a/link")).unwrap();
    let s = Sample::new(&root, &data);
    let was = names(&root);
    assert_eq!(s.offer("a"), Ok(()));
    let (folder, file) = (s.moved("a"), s.moved(odd));

    let there = data.join("Trash/files/a");
    assert_eq!((folder.path(), id(&there)), (there.clone(), was[&root.join("a")]), "moved, not copied");
    assert!(!root.join("a").exists() && root.join("keep").exists() && there.join("b/2").exists());
    for (path, private) in [("Trash", 0o700), ("Trash/files", 0o700), ("Trash/info", 0o700), ("Trash/info/a.trashinfo", 0o600)] {
        assert_eq!(mode(&data.join(path)), private, "{path}");
    }
    let note = fs::read_to_string(file.note()).unwrap();
    let (path, date) = note.strip_prefix("[Trash Info]\nPath=").unwrap().split_once("\nDeletionDate=").unwrap();
    assert_eq!(path, format!("{}/a%20b/100%25%20%C3%BCn%C3%AF%3D%0A%3B%23.txt", root.display()));
    let now = std::process::Command::new("date").arg("+%Y-%m-%dT%H:%M").output().unwrap().stdout;
    assert!(date.len() == 20 && date.ends_with('\n') && date[..14] == String::from_utf8(now).unwrap()[..14], "{date}");
    assert_eq!(s.listed().into_iter().map(|(_, from, _)| from.unwrap()).collect::<Vec<_>>(), [root.join(odd), root.join("a")]);

    file.put_back().unwrap();
    folder.put_back().unwrap();
    assert_eq!(names(&root), was);
    assert_eq!(names(&data).len(), 3, "the notes went too");
    fs::remove_dir_all(r).unwrap();
}

/// Nothing in the trash is replaced, also if its note or its file is missing.
#[test]
fn names_in_the_trash_are_new_ones() {
    let Some(r) = place_to_delete("trash-names") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    let long = format!("{}xy", "ü".repeat(126));
    for f in ["1/same", "2/same", "3/same", "1/alone", "1/noted"] {
        write(&root.join(f), 4);
    }
    (1..=2).for_each(|n| write(&root.join(format!("{n}/{long}")), 4));
    write(&data.join("Trash/files/alone"), 4);
    write(&data.join("Trash/info/noted.trashinfo"), 4);
    let s = Sample::new(&root, &data);
    let before = names(&data);
    let name = |path: &str| s.moved(path).name.into_string().unwrap();
    assert_eq!([name("1/same"), name("2/same"), name("3/same")], ["same", "same.2", "same.3"]);
    assert_eq!([name("1/alone"), name("1/noted")], ["alone.2", "noted.2"]);
    let cut = [name(&format!("1/{long}")), name(&format!("2/{long}"))];
    assert!(cut[0] != cut[1] && cut.iter().all(|n| long.starts_with(n.trim_end_matches(".2")) && n.len() + 10 <= 255 && n.len() > 240), "{cut:?}");
    let after = names(&data);
    assert!(before.iter().all(|(p, id)| after.get(p) == Some(id)) && after.len() == before.len() + 14);
    let c = s.contents();
    let from = |name: &str| c.notes.iter().find(|(i, _)| c.tree.name(**i) == name).unwrap().1.from.clone();
    assert_eq!((from("alone"), from(&cut[1])), (None, Some(root.join("2").join(&long))));
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn what_cannot_go_back_stays_in_the_trash() {
    let Some(r) = place_to_delete("trash-back") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    for f in ["taken", "folder/gone", "led/away", "swapped", "emptied"] {
        write(&root.join(f), 4);
    }
    fs::create_dir(r.join("elsewhere")).unwrap();
    let s = Sample::new(&root, &data);
    let [taken, gone, away, swapped, emptied] = ["taken", "folder/gone", "led/away", "swapped", "emptied"].map(|p| s.moved(p));
    fs::write(root.join("taken"), "newer").unwrap();
    fs::remove_dir(root.join("folder")).unwrap();
    fs::remove_dir(root.join("led")).unwrap();
    symlink(r.join("elsewhere"), root.join("led")).unwrap();
    fs::write(r.join("other"), "other").unwrap();
    fs::rename(r.join("other"), swapped.path()).unwrap();
    fs::remove_file(emptied.path()).unwrap();
    let before = names(&r);
    let why = |m: &Moved| m.put_back().unwrap_err().to_string();
    assert_eq!(why(&taken), "another one is there now");
    // Somebody put it back, moved it and threw it away again.
    let note = fs::read_to_string(gone.note()).unwrap();
    fs::write(gone.note(), "[Trash Info]\nPath=/elsewhere/x\n").unwrap();
    assert_eq!(why(&gone), "from another folder now");
    assert!(gone.path().exists() && gone.note().exists());
    fs::write(gone.note(), note).unwrap();
    assert_eq!(why(&gone), "its folder is gone");
    assert_eq!(why(&away), "its folder is gone");
    let untouched = changed_last(&r);
    assert_eq!(why(&swapped), "changed since the scan");
    assert_eq!(changed_last(&r), untouched, "not even for a moment");
    assert_eq!(why(&emptied), "not in the trash any more");
    assert_eq!(names(&r), before, "nothing was touched, no note either");
    assert_eq!(fs::read_to_string(root.join("taken")).unwrap(), "newer");
    fs::remove_file(root.join("taken")).unwrap();
    fs::create_dir(root.join("folder")).unwrap();
    taken.put_back().unwrap();
    gone.put_back().unwrap();
    assert!(root.join("taken").metadata().unwrap().len() == 4096 && root.join("folder/gone").exists());
    fs::remove_dir_all(r).unwrap();
}

/// A folder goes as one piece, so what a delete would leave in it keeps all of it where it is.
#[test]
fn a_folder_with_something_that_cannot_go_stays_whole() {
    let Some(r) = place_to_delete("trash-whole") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    for f in ["new/b/old", "swapped/b/x", "shut/b/x", "bound/b/x", "sub/b/x", "elsewhere/b/x", "late/b/x", "store/x"] {
        write(&root.join(f), 4);
    }
    for d in ["bound/b/at", "late/b/at"] {
        fs::create_dir(root.join(d)).unwrap();
    }
    fs::create_dir(r.join("media")).unwrap();
    if !mount(Some(&root.join("store")), &root.join("bound/b/at")) || !subvolume(&root.join("sub/b/at")) {
        return;
    }
    write(&root.join("sub/b/at/y"), 4);
    mount(Some(&root.join("elsewhere/b")), &r.join("media"));
    chmod(&root.join("shut/b"), 0o500);
    let s = Sample::new(&root, &data);

    // These are known before the question.
    assert_eq!(s.offer("bound"), Err("holds bound/b/at/, mount point".into()));
    assert_eq!(s.offer("sub"), Err("holds sub/b/at/, btrfs subvolume or dataset".into()));
    assert_eq!(s.offer("elsewhere"), Err(format!("holds elsewhere/b/, mounted on {}", r.join("media").display())));
    let locked = HashSet::from([s.tree.find("shut/b/x").unwrap()]);
    assert_eq!(s.bins.offer(&s.tree, &s.items(&["shut"]), &locked), Err("shut/b/x locked".into()));
    // And they are found by the move itself.
    assert_eq!(s.stays("bound"), "bound/b/at: mount point");
    assert_eq!(s.stays("sub"), "sub/b/at: btrfs subvolume or dataset");
    assert_eq!(s.stays("elsewhere"), format!("elsewhere/b: mounted on {}", r.join("media").display()));
    assert_eq!(s.stays("shut"), "shut/b: Permission denied");
    // Everything the user did not see on the screen.
    assert_eq!(s.stays_after("new", || fs::write(root.join("new/b/new"), "new").unwrap()), "new/b: holds files made after the scan");
    fs::write(r.join("other"), "other").unwrap();
    assert_eq!(s.stays_after("swapped", || fs::rename(r.join("other"), root.join("swapped/b/x")).unwrap()), "swapped/b/x: changed since the scan");
    assert_eq!(s.stays_after("late", || assert!(mount(Some(&root.join("store")), &root.join("late/b/at")))), "late: holds at, mount point");
    assert!(!data.exists(), "no trash is made for nothing");

    ["scan/bound/b/at", "scan/late/b/at", "media"].iter().for_each(|m| unmount(&r.join(m)));
    chmod(&root.join("shut/b"), 0o700);
    fs::remove_dir_all(r).unwrap();
}

/// Rights inside a folder matter only where they would stop the trash from being emptied.
#[test]
fn folders_without_rights_are_told_apart() {
    let Some(r) = place_to_delete("trash-rights") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    for d in ["empty/shut", "secret/shut/x", "itself"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    chmod(&root.join("empty/shut"), 0o500);
    chmod(&root.join("secret/shut"), 0);
    chmod(&root.join("itself"), 0o500);
    let s = Sample::new(&root, &data);
    assert_eq!(s.offer("secret"), Err("secret/shut/ unreadable".into()));
    assert_eq!(s.offer("itself"), Err("itself/ locked".into()));
    assert_eq!(s.offer("empty"), Ok(()));
    s.moved("empty").put_back().unwrap();
    chmod(&root.join("secret/shut"), 0o700);
    fs::remove_dir_all(r).unwrap();
}

/// The user can take a while to answer about one thing. What is mounted until then is noticed.
#[test]
fn a_mount_made_during_the_move_is_noticed() {
    let Some(r) = place_to_delete("trash-meanwhile") else { return };
    let (root, media) = (r.join("scan"), r.join("media"));
    for f in ["first", "second/b/x"] {
        write(&root.join(f), 4);
    }
    fs::create_dir(&media).unwrap();
    let s = Sample::new(&root, &r.join("data"));
    let victims = s.ask(&["first", "second"]);
    fs::rename(root.join("first"), r.join("old")).unwrap();
    write(&root.join("first"), 4);
    let mut asked = 0;
    let (out, moved) = s.bins.take(&s.tree, &victims, &Progress::default(), &mut |_, _| {
        asked += 1;
        if asked == 1 {
            assert!(mount(Some(&root.join("second/b")), &media));
        }
        Answer::Skip
    });
    let kept: Vec<_> = out.kept.iter().map(|(p, why)| (p.to_str().unwrap(), why.clone())).collect();
    assert_eq!(kept, [("first", "changed since the scan".into()), ("second/b", format!("mounted on {}", media.display()))]);
    assert!(moved.is_empty() && root.join("second/b/x").exists());
    unmount(&media);
    fs::remove_dir_all(r).unwrap();
}

/// What was looked at for the question is what goes, or nothing does.
#[test]
fn what_changed_after_the_question_stays() {
    let Some(r) = place_to_delete("trash-changed") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    for f in ["file", "folder/x", "gone", "on/x", "stop", "next"] {
        write(&root.join(f), 4);
    }
    let s = Sample::new(&root, &data);
    let victims = s.ask(&["file", "folder", "gone", "on/x"]);
    write(&r.join("other"), 4);
    fs::rename(r.join("other"), root.join("file")).unwrap();
    fs::rename(root.join("folder"), r.join("away")).unwrap();
    write(&root.join("folder/x"), 4);
    fs::remove_file(root.join("gone")).unwrap();
    // The way there is another one now.
    fs::rename(root.join("on"), r.join("on")).unwrap();
    symlink(r.join("on"), root.join("on")).unwrap();
    let (before, untouched) = (names(&r), changed_last(&r));
    let (out, moved) = s.take(&victims);
    assert_eq!(changed_last(&r), untouched);
    let kept: Vec<_> = out.kept.iter().map(|(p, why)| (p.to_str().unwrap(), why.as_str())).collect();
    assert_eq!(kept, [("file", "changed since the scan"), ("folder", "changed since the scan"), ("on/x", "changed since the scan")]);
    assert!(moved.is_empty() && out.gone.is_empty() && out.missing == s.items(&["gone"]) && names(&r) == before);

    // Not even for a moment, if it is another thing than the one that was asked about.
    let (asked, untouched) = (s.ask(&["stop", "next"]), changed_last(&r));
    let (out, moved) = s.take(&[Victim { identity: asked[1].identity, ..asked[0].clone() }]);
    assert!(moved.is_empty() && out.kept[0].1 == "changed since the scan" && changed_last(&r) == untouched);

    let (victims, p) = (s.ask(&["stop"]), Progress::default());
    p.stop.store(true, Ordering::Relaxed);
    let (out, moved) = s.bins.take(&s.tree, &victims, &p, &mut |_, _| panic!("nothing to ask"));
    assert!(out.stopped && moved.is_empty() && names(&r) == before);
    p.stop.store(false, Ordering::Relaxed);
    s.bins.take(&s.tree, &victims, &p, &mut |_, _| panic!("nothing to ask"));
    assert_eq!(p.removed.load(Ordering::Relaxed), 1, "the window says how many");
    fs::remove_dir_all(r).unwrap();
}

/// Another program puts something else in the place of the item all the time. Whatever goes is
/// what was asked about, and nothing is lost.
#[test]
fn a_swap_at_the_last_moment_moves_nothing_else() {
    let Some(r) = place_to_delete("trash-race") else { return };
    let (root, data, spare) = (r.join("scan"), r.join("data"), r.join("spare"));
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let (mut went, mut caught) = (0, 0);
    for round in 0..400 {
        write(&root.join("item/x"), 0);
        write(&spare.join("x"), 0);
        let s = Sample::new(&root, &data);
        let (victims, asked) = (s.ask(&["item"]), id(&root.join("item")));
        let all = HashSet::from([asked, id(&spare)]);
        let done = AtomicBool::new(false);
        let (out, moved) = std::thread::scope(|t| {
            t.spawn(|| {
                let (a, b) = (c(&root.join("item")), c(&spare));
                while !done.load(Ordering::Relaxed) {
                    unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_EXCHANGE) };
                }
            });
            let taken = s.take(&victims);
            done.store(true, Ordering::Relaxed);
            taken
        });
        let trash = data.join("Trash/files/item");
        let places = [root.join("item"), spare.clone(), trash.clone()];
        let left: HashSet<_> = places.iter().filter(|p| p.exists()).map(|p| id(p)).collect();
        assert_eq!(left, all, "round {round}: {out:?}");
        assert_eq!(trash.exists(), data.join("Trash/info/item.trashinfo").exists(), "round {round}");
        assert_eq!(trash.exists(), moved.len() == 1, "round {round}: {out:?}");
        if out.gone.is_empty() {
            caught += moved.len();
        } else {
            went += 1;
            assert_eq!(id(&trash), asked, "round {round}");
        }
        fs::remove_dir_all(&r).unwrap();
        fs::create_dir(&r).unwrap();
    }
    assert!(went > 5, "{went} went, {caught} could not be moved back");
    fs::remove_dir_all(r).unwrap();
}

/// Until there is a note about `item`, or no more hope for it.
fn wait_for_note(data: &Path, done: &AtomicBool) {
    while !data.join("Trash/info/item.trashinfo").exists() && !done.load(Ordering::Relaxed) {
        std::hint::spin_loop();
    }
}

#[test]
fn what_comes_into_a_folder_on_the_way_does_not_go() {
    let Some(r) = place_to_delete("trash-late") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    let (inside, new) = (root.join("item/sub"), root.join("item/sub/new"));
    let mut caught = [0; 3];
    for round in 0..90 {
        for n in 0..20 {
            write(&inside.join(format!("f{n}")), 0);
        }
        write(&r.join("saved"), 0);
        let s = Sample::new(&root, &data);
        let (victims, asked, before) = (s.ask(&["item"]), names(&root.join("item")), names(&root));
        let (done, p) = (AtomicBool::new(false), Progress::default());
        let (out, moved) = std::thread::scope(|t| {
            t.spawn(|| {
                // It was looked at before the note is written.
                wait_for_note(&data, &done);
                match round % 3 {
                    0 => drop(fs::write(&new, "x")),
                    1 => drop(fs::rename(r.join("saved"), inside.join("f7"))),
                    _ => p.stop.store(true, Ordering::Relaxed),
                }
            });
            let taken = s.bins.take(&s.tree, &victims, &p, &mut |_, _| Answer::Skip);
            done.store(true, Ordering::Relaxed);
            taken
        });
        let when = format!("round {round}: {out:?}");
        if let [m] = &moved[..] {
            assert!(out.gone.len() == 1 && out.kept_count == 0 && !root.join("item").exists(), "{when}");
            let asked: BTreeMap<_, _> = asked.into_iter().map(|(path, id)| (m.path().join(path.strip_prefix(root.join("item")).unwrap()), id)).collect();
            // Who was on the way into the folder already can still write there after the last look.
            // What was there before the move is noticed.
            let (there, changed, went) = (names(&m.path()), changed_last(&m.path()), fs::symlink_metadata(m.path()).unwrap());
            assert!(asked.keys().all(|path| there.contains_key(path)), "{when}");
            for (path, _) in there.iter().filter(|(path, id)| asked.get(*path) != Some(id)) {
                assert!(changed[path] >= (went.ctime(), went.ctime_nsec()), "{path:?} {when}");
            }
        } else {
            caught[round % 3] += 1;
            assert!(out.gone.is_empty() && out.stopped == (round % 3 == 2) && out.kept_count == !out.stopped as u64, "{when}");
            assert!(names(&data.join("Trash")).keys().all(|path| path.ends_with("files") || path.ends_with("info")), "{when}");
            let expected = before.into_keys().chain((round % 3 == 0).then(|| new.clone())).collect::<BTreeSet<_>>();
            assert_eq!(names(&root).into_keys().collect::<BTreeSet<_>>(), expected, "{when}");
        }
        fs::remove_dir_all(&r).unwrap();
        fs::create_dir(&r).unwrap();
    }
    assert!(caught.iter().all(|n| *n > 0), "{caught:?}");
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn what_cannot_be_moved_back_is_named_and_can_come_back_later() {
    let Some(r) = place_to_delete("trash-stuck") else { return };
    let (root, data, doc) = (r.join("scan"), r.join("data"), r.join("scan/item"));
    let mut stuck = 0;
    for round in 0..60 {
        write(&doc, 4);
        write(&r.join("second"), 8);
        let mut s = Sample::new(&root, &data);
        let (victims, asked, second) = (s.ask(&["item"]), id(&doc), id(&r.join("second")));
        let done = AtomicBool::new(false);
        let (out, moved) = std::thread::scope(|t| {
            t.spawn(|| {
                wait_for_note(&data, &done);
                // Saved again just before the move, and once more right after it.
                let _ = fs::rename(r.join("second"), &doc);
                while !done.load(Ordering::Relaxed) && fs::File::create_new(&doc).is_err() {
                    std::hint::spin_loop();
                }
            });
            let taken = s.take(&victims);
            done.store(true, Ordering::Relaxed);
            taken
        });
        let trash = data.join("Trash/files/item");
        assert_eq!(trash.exists(), moved.len() == 1, "round {round}: {out:?}");
        if let ([m], [(path, why)]) = (&moved[..], &out.kept[..]) {
            stuck += 1;
            assert!(out.gone.is_empty() && id(&trash) == second && m.note().exists(), "round {round}");
            assert_eq!((path.to_str(), &why[..]), (Some("item"), "changed since the scan, in the trash now"));
            s.update(&moved);
            s.is_as_new("something else has its place");
            assert_eq!(m.put_back().unwrap_err().to_string(), "another one is there now");
            fs::remove_file(&doc).unwrap();
            m.put_back().unwrap();
            assert!(id(&doc) == second && !m.note().exists(), "round {round}");
        } else if !moved.is_empty() {
            assert!(id(&trash) == asked, "round {round}: {out:?}");
        }
        fs::remove_dir_all(&r).unwrap();
        fs::create_dir(&r).unwrap();
    }
    // With one processor nobody comes between the two moves.
    assert!(stuck > 0 || std::thread::available_parallelism().unwrap().get() == 1);
    fs::remove_dir_all(r).unwrap();
}

/// The same if the folder it was in has gone.
#[test]
fn what_has_no_place_to_go_back_to_is_named() {
    let Some(r) = place_to_delete("trash-homeless") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    let (above, trash) = (root.join("above"), data.join("Trash/files/item"));
    let mut stuck = 0;
    for round in 0..100 {
        if stuck == 3 {
            break;
        }
        for n in 0..300 {
            // To look at all of them takes a moment, and the new file is somewhere in the middle.
            fs::create_dir_all(above.join(format!("item/{n}"))).unwrap();
        }
        let mut s = Sample::new(&root, &data);
        let victims = s.ask(&["above/item"]);
        let done = AtomicBool::new(false);
        let (out, moved) = std::thread::scope(|t| {
            t.spawn(|| {
                wait_for_note(&data, &done);
                let _ = fs::write(above.join("item/150/new"), "x");
                while !done.load(Ordering::Relaxed) && fs::remove_dir(&above).is_err() {
                    std::hint::spin_loop();
                }
            });
            let taken = s.take(&victims);
            done.store(true, Ordering::Relaxed);
            taken
        });
        assert_eq!(trash.exists(), moved.len() == 1, "round {round}: {out:?}");
        assert!(trash.exists() || above.join("item").exists(), "round {round}: {out:?}");
        if let ([m], [(path, why)]) = (&moved[..], &out.kept[..]) {
            stuck += 1;
            assert_eq!((path.to_str(), &why[..]), (Some("above/item"), "holds files made after the scan, in the trash now"));
            assert!(out.gone.is_empty() && m.note().exists() && trash.join("150/new").exists(), "round {round}");
            assert_eq!(m.put_back().unwrap_err().to_string(), "its folder is gone");
            s.look_at(&[m.from.clone(), m.path(), m.note()]);
            assert!(s.tree.find("above/item").is_none());
            fs::create_dir(&above).unwrap();
            m.put_back().unwrap();
            assert!(above.join("item/150/new").exists() && !m.note().exists());
        }
        fs::remove_dir_all(&r).unwrap();
        fs::create_dir(&r).unwrap();
    }
    assert!(stuck > 0);
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn a_swap_in_the_trash_puts_nothing_else_back() {
    let Some(r) = place_to_delete("trash-swap-back") else { return };
    let (root, data, spare) = (r.join("scan"), r.join("data"), r.join("spare"));
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let (mut went, mut refused) = (0, 0);
    for round in 0..400 {
        write(&root.join("item"), 0);
        write(&spare, 0);
        let s = Sample::new(&root, &data);
        let (asked, other) = (id(&root.join("item")), id(&spare));
        let m = s.moved("item");
        let (done, started) = (AtomicBool::new(false), AtomicBool::new(false));
        let back = std::thread::scope(|t| {
            t.spawn(|| {
                let (a, b) = (c(&m.path()), c(&spare));
                while !done.load(Ordering::Relaxed) {
                    unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_EXCHANGE) };
                    started.store(true, Ordering::Relaxed);
                }
            });
            while !started.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
            let back = m.put_back();
            done.store(true, Ordering::Relaxed);
            back
        });
        assert_eq!(back.is_ok(), root.join("item").exists(), "round {round}: {back:?}");
        assert_eq!(m.path().exists(), m.note().exists(), "round {round}: {back:?}");
        let left: HashSet<_> = [root.join("item"), spare.clone(), m.path()].iter().filter(|p| p.exists()).map(|p| id(p)).collect();
        assert_eq!(left, HashSet::from([asked, other]), "round {round}: {back:?}");
        match back {
            Ok(()) => assert_eq!((went += 1, id(&root.join("item"))), ((), asked), "round {round}"),
            Err(e) => assert_eq!((refused += 1, &e.to_string()[..]), ((), "changed since the scan"), "round {round}"),
        }
        fs::remove_dir_all(&r).unwrap();
        fs::create_dir(&r).unwrap();
    }
    assert!(went > 5 && refused > 5, "{went} went, {refused} did not");
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn a_trash_that_cannot_be_written_is_not_used() {
    let Some(r) = place_to_delete("trash-shut") else { return };
    let at = r.join("m");
    fs::create_dir(&at).unwrap();
    write(&r.join("disk/scan/x"), 4);
    if !mount(Some(&r.join("disk")), &at) {
        return;
    }
    let (root, home) = (at.join("scan"), at.join("data/Trash"));
    for shut in ["files", "info", ""] {
        for part in ["files", "info"] {
            fs::create_dir_all(home.join(part)).unwrap();
        }
        chmod(&home.join(shut), 0o500);
        let s = Sample::new(&root, &at.join("data"));
        assert_eq!(s.offer("x"), Ok(()));
        let m = s.moved("x");
        assert_eq!(m.bin.path, at.join(format!(".Trash-{}", me())), "{shut} cannot be written");
        m.put_back().unwrap();
        chmod(&home.join(shut), 0o700);
    }
    unmount(&at);
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn what_shares_data_with_the_trash_frees_it_there() {
    let Some(r) = place_to_delete("trash-shares") else { return };
    let (root, data) = (r.join("scan"), r.join("scan/share"));
    for f in ["link", "clone", "alone", "before"] {
        write(&root.join(f), 400);
    }
    fs::hard_link(root.join("link"), root.join("link2")).unwrap();
    let cloned = reflink(&root.join("clone"), &root.join("clone2"));
    let mut s = Sample::new(&root, &data);
    let figures = |s: &Sample, path: &str| {
        let items = s.items(&[path]);
        let mut tree = scanned(&s.root);
        // What the question does.
        tree.update(&[], Vec::new(), look::before_delete(&tree, &items, 4, &Default::default()));
        let alone = tree.together(&items);
        let later = s.bins.once_emptied(&tree, &tree.find(path).into_iter().collect::<Vec<_>>(), alone);
        ((alone.frees, alone.maybe), (later.frees, later.maybe))
    };
    let size = 400 * KIB as u64;
    assert_eq!(figures(&s, "link"), ((0, 0), (0, 0)));
    for f in ["before", "link2"].into_iter().chain(cloned.then_some("clone2")) {
        s.moved(f);
        s = Sample::new(&root, &data);
    }
    assert_eq!(figures(&s, "link"), ((0, 0), (0, size)), "up to all of it");
    assert_eq!(figures(&s, "alone"), ((size, 0), (size, 0)));
    if cloned {
        let (alone, (frees, maybe)) = figures(&s, "clone");
        assert!(alone == (0, 0) && (frees, maybe) == (0, size), "{frees} + {maybe}");
    }
    fs::remove_dir_all(r).unwrap();
}

/// On another mount than the home folder the trash is at the top of it, and only one that nobody
/// else could have made up.
#[test]
fn each_mount_has_its_own_trash() {
    let Some(r) = place_to_delete("trash-top") else { return };
    open_to_others();
    let (root, data) = (r.join("scan"), r.join("data"));
    for f in ["a/1", "a/2", "a/3", "a/4", "a/5", "a/6"] {
        write(&r.join("disk").join(f), 4);
    }
    fs::create_dir(&root).unwrap();
    if !mount(Some(&r.join("disk")), &root) {
        return;
    }
    let s = Sample::new(&root, &data);
    let (own, shared) = (root.join(format!(".Trash-{}", me())), root.join(".Trash"));
    let first = s.moved("a/1");
    assert_eq!((first.bin.path.clone(), mode(&own)), (own.clone(), 0o700));
    assert!(fs::read_to_string(first.note()).unwrap().contains("\nPath=a/1\n"), "relative to the top");
    assert!(!data.exists());

    // `.Trash` belongs to everybody.
    fs::create_dir(&shared).unwrap();
    chmod(&shared, 0o777);
    assert_eq!(s.moved("a/2").bin.path, own, "others could take it away");
    chmod(&shared, 0o1777);
    let third = s.moved("a/3");
    assert_eq!((third.bin.path.clone(), mode(&third.bin.path)), (shared.join(me().to_string()), 0o700));
    let listed: Vec<_> = s.listed().into_iter().map(|(name, from, _)| (name, from.unwrap())).collect();
    assert_eq!(listed, ["1", "2", "3"].map(|n| (n.into(), root.join("a").join(n))));
    [&first, &third].iter().for_each(|m| m.put_back().unwrap());

    // Links lead anywhere.
    fs::remove_dir_all(&shared).unwrap();
    fs::remove_dir_all(&own).unwrap();
    let away = r.join("away");
    fs::create_dir_all(away.join("files")).unwrap();
    fs::create_dir_all(away.join("info")).unwrap();
    chmod(&away, 0o1777);
    symlink(&away, &shared).unwrap();
    assert_eq!(s.moved("a/4").bin.path, own);
    fs::remove_dir_all(&own).unwrap();
    let none = Err(format!("{} cannot be written", root.display()));
    symlink(&away, &own).unwrap();
    assert_eq!(s.offer("a/5"), none);
    assert_eq!(s.stays("a/5"), format!("a/5: no trash, {} cannot be written", root.display()));
    fs::remove_file(&own).unwrap();
    fs::create_dir(&own).unwrap();
    symlink(away.join("files"), own.join("files")).unwrap();
    assert_eq!(s.offer("a/5"), none);
    fs::remove_file(own.join("files")).unwrap();
    chmod(&own, 0o500);
    assert_eq!(s.offer("a/5"), none);
    chmod(&own, 0o700);
    fs::create_dir(own.join("files")).unwrap();
    mount(Some(&away), &own.join("files"));
    assert_eq!(s.offer("a/5"), none);
    unmount(&own.join("files"));
    fs::remove_dir(own.join("files")).unwrap();
    fs::remove_dir(&own).unwrap();
    chmod(&root, 0o500);
    assert_eq!(s.offer("a/5"), none);
    chmod(&root, 0o700);
    assert_eq!(s.offer("a/5"), Ok(()));
    // The one in the home folder comes first, and the reason is about that.
    let home = Bins::new(Some(root.join("share")));
    fs::create_dir(root.join("share")).unwrap();
    symlink(&away, root.join("share/Trash")).unwrap();
    chmod(&root, 0o500);
    assert_eq!(home.offer(&s.tree, &s.items(&["a/5"]), &HashSet::new()), Err(format!("{} cannot be written", root.join("share/Trash").display())));
    chmod(&root, 0o700);
    assert!(names(&away).len() == 2, "nothing went through a link");
    unmount(&root);
    fs::remove_dir_all(r).unwrap();
}

/// A subvolume that is not mounted has no trash: what is in it would have to be copied.
#[test]
fn a_subvolume_has_no_trash() {
    let Some(r) = place_to_delete("trash-subvolume") else { return };
    let root = r.join("scan");
    fs::create_dir(&root).unwrap();
    if !subvolume(&root.join("sub")) {
        assert!(std::env::var_os("TRDU_TEST_ALL").is_none(), "cannot make a subvolume");
        return;
    }
    write(&root.join("sub/x"), 4);
    let s = Sample::new(&root, &r.join("data"));
    assert_eq!(s.offer("sub/x"), Err("btrfs subvolume or dataset".into()));
    assert_eq!(s.stays("sub/x"), "sub/x: no trash, btrfs subvolume or dataset");
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn the_trash_itself_does_not_go_to_the_trash() {
    let Some(r) = place_to_delete("trash-itself") else { return };
    let (root, data) = (r.join("scan"), r.join("scan/share"));
    write(&root.join("x"), 4);
    write(&root.join("y"), 4);
    let first = Sample::new(&root, &data);
    first.moved("x");
    let s = Sample::new(&root, &data);
    for path in ["share/Trash", "share/Trash/files", "share/Trash/files/x", "share/Trash/info/x.trashinfo"] {
        assert_eq!(s.offer(path), Err(format!("{path} in the trash")), "{path}");
        assert!(s.stays(path).ends_with(": in the trash"), "{path}");
    }
    assert_eq!(s.offer("share"), Err("share/ holds it".into()));
    assert!(s.stays("share").ends_with("holds the trash"));
    // The way to the trash that the user gives can have a link in it.
    symlink(root.join("share"), r.join("link")).unwrap();
    let s = Sample::new(&root, &r.join("link"));
    assert_eq!(s.offer("share"), Err("share/ holds it".into()));
    assert!(s.stays("share").ends_with("holds the trash"));
    // The same folder through another mount.
    fs::create_dir(r.join("view")).unwrap();
    if mount(Some(&root), &r.join("view")) {
        let s = Sample::new(&r.join("view"), &data);
        assert_eq!(s.offer("share"), Err("share/ holds it".into()));
        assert!(s.stays("share").ends_with("holds the trash"));
        assert_eq!(s.offer("y"), Ok(()));
        unmount(&r.join("view"));
    }
    fs::remove_dir_all(r).unwrap();
}

/// Any program can write into the trash of the user.
#[test]
fn notes_of_others_are_read_with_care() {
    let Some(r) = place_to_delete("trash-notes") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    write(&root.join("x"), 4);
    let at_top = r.join("top");
    write(&at_top.join("y"), 4);
    fs::create_dir(root.join("m")).unwrap();
    if !mount(Some(&at_top), &root.join("m")) {
        return;
    }
    let own = at_top.join(format!(".Trash-{}", me()));
    // The trash, the name, what is written, and what is read from that.
    type Case<'a> = (&'a Path, &'a str, &'a [u8], Option<PathBuf>, &'a str);
    let long = [b"[Trash Info]\n".to_vec(), vec![b'x'; 100 * KIB], b"\nPath=/a\n".to_vec()].concat();
    let notes: [Case; 14] = [
        (&data.join("Trash"), "long", &long, None, ""),
        (&data.join("Trash"), "whole", b"[Trash Info]\nPath=/some/where%20else\nDeletionDate=2026-12-03T18:22:40\n", Some("/some/where else".into()), "2026-12-03T18:22:40"),
        (&data.join("Trash"), "spaced", b"[Trash Info]\r\n Path = /a/b \r\nDeletionDate = 2026-12-03T18:22:40\r\n", Some("/a/b".into()), "2026-12-03T18:22:40"),
        (&data.join("Trash"), "first", b"[Trash Info]\nPath=/first\nPath=/second\nDeletionDate=yesterday\n", Some("/first".into()), ""),
        (&data.join("Trash"), "percent", b"[Trash Info]\nPath=/50%/%zz/%4\n", Some("/50%/%zz/%4".into()), ""),
        (&data.join("Trash"), "byte", b"[Trash Info]\nPath=/%FF\n", Some(PathBuf::from(OsStr::from_bytes(b"/\xff"))), ""),
        (&data.join("Trash"), "up", b"[Trash Info]\nPath=/a/../../etc/passwd\n", None, ""),
        (&data.join("Trash"), "nothing", b"[Trash Info]\nPath=\n", None, ""),
        (&data.join("Trash"), "zero", b"[Trash Info]\nPath=/a%00b\n", None, ""),
        (&data.join("Trash"), "headless", b"Path=/a\n", None, ""),
        (&data.join("Trash"), "date", b"[Trash Info]\nPath=/a\nDeletionDate=2026-12-03T18:22:4\x1b\n", Some("/a".into()), ""),
        (&own, "relative", b"[Trash Info]\nPath=sub/y\n", Some(root.join("m/sub/y")), ""),
        (&own, "elsewhere", b"[Trash Info]\nPath=/etc/passwd\n", None, ""),
        (&own, "above", b"[Trash Info]\nPath=../y\n", None, ""),
    ];
    for (trash, name, note, ..) in &notes {
        write(&trash.join("files").join(name), 4);
        fs::create_dir_all(trash.join("info")).unwrap();
        fs::write(trash.join("info").join(format!("{name}.trashinfo")), note).unwrap();
    }
    // One that never ends, one that leads away and one that is a folder.
    for name in ["pipe", "link", "folder"] {
        write(&data.join("Trash/files").join(name), 4);
    }
    let info = data.join("Trash/info");
    let pipe = std::ffi::CString::new(info.join("pipe.trashinfo").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    symlink("whole.trashinfo", info.join("link.trashinfo")).unwrap();
    fs::create_dir(info.join("folder.trashinfo")).unwrap();

    let s = Sample::new(&root, &data);
    let mut expected: Vec<_> = notes.iter().map(|(_, name, _, from, date)| (name.to_string(), from.clone(), date.to_string())).collect();
    expected.extend(["pipe", "link", "folder"].map(|name| (name.into(), None, String::new())));
    expected.sort();
    assert_eq!(s.listed(), expected);
    unmount(&root.join("m"));
    fs::remove_dir_all(r).unwrap();
}

/// The note goes with what it is about, and with nothing else.
#[test]
fn a_note_goes_after_its_file() {
    let Some(r) = place_to_delete("trash-forget") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    for f in ["a/x", "b"] {
        write(&root.join(f), 4);
    }
    let s = Sample::new(&root, &data);
    let (a, b) = (s.moved("a"), s.moved("b"));
    assert_eq!(s.bins.forget(&a.path()), None, "it is still there");
    fs::remove_dir_all(a.path()).unwrap();
    // A part of it, if there is a way to the note of something else.
    write(&r.join("elsewhere/x.trashinfo"), 0);
    symlink(r.join("elsewhere"), data.join("Trash/info/a")).unwrap();
    assert_eq!(s.bins.forget(&a.path().join("x")), None);
    assert!(a.note().exists() && r.join("elsewhere/x.trashinfo").exists());
    assert_eq!(s.bins.forget(&a.path()), Some(a.note()));
    assert!(!a.note().exists() && b.note().exists() && b.path().exists());
    // A path that only looks like one in the trash.
    write(&root.join("files/c"), 4);
    write(&root.join("info/c.trashinfo"), 4);
    assert_eq!(s.bins.forget(&root.join("files/d")), None);
    assert!(root.join("info/c.trashinfo").exists());
    fs::remove_dir_all(r).unwrap();
}

/// After a move the list is what a new scan would say, with the trash inside the scan or outside,
/// also for data that is shared across the two.
#[test]
fn the_list_is_that_of_a_new_scan() {
    let Some(r) = place_to_delete("trash-list") else { return };
    for (n, data) in ["scan/share", "scan/deep/new/share", "data"].iter().enumerate() {
        let r = r.join(n.to_string());
        let root = r.join("scan");
        for (f, kib) in [("a/one", 300), ("a/b/two", 100), ("c/three", 50), ("four", 20), ("deep/x", 4)] {
            write(&root.join(f), kib);
        }
        fs::hard_link(root.join("a/one"), root.join("c/link")).unwrap();
        fs::hard_link(root.join("a/b/two"), root.join("a/again")).unwrap();
        reflink(&root.join("a/b/two"), &root.join("c/copy"));
        reflink(&root.join("four"), &root.join("a/b/four"));
        let mut s = Sample::new(&root, &r.join(data));
        let mut undo = Vec::new();
        for (path, name) in [("a/b", "b"), ("c/link", "link"), ("a", "a"), ("four", "four")] {
            let m = s.moved(path);
            assert_eq!(m.name, name);
            s.update(std::slice::from_ref(&m));
            s.is_as_new(&format!("{data}: {path} went"));
            undo.push(m);
        }
        // Deleted from the trash for good, as the program does it.
        if s.tree.find("share/Trash/files/four").is_some() {
            let victims = s.ask(&["share/Trash/files/four"]);
            let out = Base::new(&s.tree).remove(&s.tree, &victims, &Progress::default(), &mut |_, _| Answer::Skip);
            assert_eq!(out.gone.len(), 1);
            let m = undo.pop().unwrap();
            assert_eq!(s.bins.forget(&m.path()), Some(m.note()));
            s.update(&[m]);
            s.is_as_new("deleted for good");
        }
        while let Some(m) = undo.pop() {
            m.put_back().unwrap();
            let from = m.from.clone();
            s.update(&[m]);
            s.is_as_new(&format!("{data}: {from:?} is back"));
        }
    }
    fs::remove_dir_all(r).unwrap();
}

/// Copied after the scan and moved to the trash by another program: what comes back holds data that
/// a file in the list had for itself.
#[test]
fn a_copy_that_was_never_scanned_comes_back() {
    let Some(r) = place_to_delete("trash-unknown") else { return };
    let (root, files) = (r.join("scan"), r.join("data/Trash/files"));
    // Of `part` 100 KiB are its own, and all of `alone`.
    for (f, kib) in [("alone", 300), ("other", 300), ("linked", 200)] {
        write(&root.join(f), kib);
    }
    if !reflink(&root.join("other"), &root.join("part")) {
        return;
    }
    let mut part = fs::File::options().write(true).open(root.join("part")).unwrap();
    part.write_all(&[9; 100 * KIB]).unwrap();
    part.sync_all().unwrap();
    let mut s = Sample::new(&root, &r.join("data"));
    fs::create_dir_all(&files).unwrap();
    fs::create_dir(files.with_file_name("info")).unwrap();
    let come_back = |s: &mut Sample, name: &str| {
        fs::write(files.with_file_name("info").join(format!("{name}.trashinfo")), format!("[Trash Info]\nPath={}\n", root.join(name).display())).unwrap();
        let c = s.contents();
        let ((dir, bin), base) = (&c.bins[0], Base::new(&c.tree));
        let (i, _) = c.tree.children(*dir).next().unwrap();
        let identity = base.identify(&c.tree, i, &c.tree.path(i)).unwrap();
        let back = Moved { bin: bin.clone(), name: name.into(), from: c.notes[&i].from.clone().unwrap(), identity };
        back.put_back().unwrap();
        s.update(&[back]);
    };
    assert!(reflink(&root.join("part"), &files.join("copy")));
    come_back(&mut s, "copy");
    s.is_as_new("a copy is back");
    fs::hard_link(root.join("linked"), files.join("name")).unwrap();
    come_back(&mut s, "name");
    s.is_as_new("a name is back");

    // The scan does not say where the data of a file is that had it all for itself. The question
    // does not go by the scan.
    assert!(reflink(&root.join("alone"), &files.join("again")));
    come_back(&mut s, "again");
    let items = s.items(&["alone"]);
    let seen = look::before_delete(&s.tree, &items, 4, &Default::default());
    s.tree.update(&[], Vec::new(), seen);
    assert_eq!(s.tree.frees(items[0]), (0, 0));
    s.is_as_new("after the question");
    fs::remove_dir_all(r).unwrap();
}

/// What the scan lists at a path is not what is there now.
#[test]
fn what_was_listed_at_the_same_place_is_replaced() {
    let Some(r) = place_to_delete("trash-stale") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    write(&root.join("a/x"), 40);
    let mut s = Sample::new(&root, &data);
    let first = s.moved("a");
    // The list was not told, and another one is at the same place.
    write(&root.join("a/y"), 80);
    fs::remove_dir_all(root.join("a")).unwrap();
    first.put_back().unwrap();
    write(&root.join("a/more/z"), 12);
    s.look_at(&[root.join("a")]);
    s.is_as_new("listed twice");
    s.look_at(&[root.join("a"), root.join("a/more/z"), root.join("nothing"), r.join("outside")]);
    s.is_as_new("a path in another one");
    // Another folder has its place. Nothing from elsewhere is listed in it.
    write(&root.join("z"), 4);
    fs::rename(root.join("a"), r.join("away")).unwrap();
    write(&root.join("a/more/z"), 12);
    s.look_at(&[root.join("a/more/z")]);
    assert!(s.tree.find("a/more").is_some() && s.tree.find("a/more/z").is_none());
    fs::remove_dir_all(r).unwrap();
}

/// A disk that is mounted while trdu runs has a trash after the next scan.
#[test]
fn a_disk_mounted_later_has_its_trash() {
    let Some(r) = place_to_delete("trash-later") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    write(&root.join("x"), 4);
    write(&r.join("disk/y"), 4);
    fs::create_dir(root.join("m")).unwrap();
    let mut s = Sample::new(&root, &data);
    if !mount(Some(&r.join("disk")), &root.join("m")) {
        return;
    }
    let new = scanned(&root);
    let seen = look::after_rescan(&s.tree, 0, &new, 4, &Default::default());
    s.tree.replace(0, new, seen);
    let m = s.moved("m/y");
    assert_eq!(m.bin.path, root.join("m").join(format!(".Trash-{}", me())));
    assert_eq!(s.listed().len(), 1);
    unmount(&root.join("m"));
    fs::remove_dir_all(r).unwrap();
}

/// The kernel gives the number of a mount that is gone to a later one.
#[test]
fn a_disk_with_the_number_of_another_has_its_trash() {
    let Some(r) = place_to_delete("trash-number") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    for f in ["one/x", "two/y"] {
        write(&r.join(f), 4);
    }
    for d in ["1", "2"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    if !mount(Some(&r.join("one")), &root.join("1")) {
        return;
    }
    let mut s = Sample::new(&root, &data);
    unmount(&root.join("1"));
    assert!(mount(Some(&r.join("two")), &root.join("2")));
    let new = scanned(&root);
    let number = |t: &Tree, at: &str| t.mounts.iter().position(|m| m.target.ends_with(at.as_bytes())).unwrap();
    let (old, later) = (number(&s.tree, "scan/1"), new.mounts[number(&new, "scan/2")].id);
    s.tree.mounts[old].id = later;
    let seen = look::after_rescan(&s.tree, 0, &new, 4, &Default::default());
    s.tree.replace(0, new, seen);
    s.moved("2/y");
    assert_eq!(s.listed().len(), 1);
    unmount(&root.join("2"));
    fs::remove_dir_all(r).unwrap();
}

/// Only the trash of the disks in the scan is listed, whatever else is on them.
#[test]
fn the_trash_of_other_disks_is_not_listed() {
    let Some(r) = place_to_delete("trash-disks") else { return };
    let (root, data) = (r.join("scan"), r.join("data"));
    for f in ["scan/x", "one/y", "two/z"] {
        write(&r.join(f), 4);
    }
    fs::create_dir(root.join("m")).unwrap();
    fs::create_dir(r.join("n")).unwrap();
    if !mount(Some(&r.join("one")), &root.join("m")) || !mount(Some(&r.join("two")), &r.join("n")) {
        return;
    }
    let s = Sample::new(&root, &data);
    let other = Sample::new(&r.join("n"), &data);
    s.moved("x");
    s.moved("m/y");
    other.moved("z");
    let listed = |s: &Sample| s.listed().into_iter().map(|(name, ..)| name).collect::<Vec<_>>();
    assert_eq!((listed(&s), listed(&other)), (vec!["x".into(), "y".into()], vec!["z".to_string()]));
    // One that is mounted over the trash since the scan is of another disk too.
    let over = root.join("m").join(format!(".Trash-{}", me()));
    write(&r.join("over/files/w"), 4);
    fs::create_dir(r.join("over/info")).unwrap();
    assert!(mount(Some(&r.join("over")), &over));
    assert_eq!(listed(&s), ["x"]);
    unmount(&over);
    let c = s.contents();
    assert!((0..c.tree.dirs.len() as u32).flat_map(|d| c.tree.children(d)).all(|(i, _)| !["one", "two"].iter().any(|n| c.tree.name(i) == *n)), "nothing else is looked at");
    // What is listed can be deleted for good, with all its checks.
    let things: Vec<Item> = c.bins.iter().flat_map(|(dir, _)| c.tree.children(*dir)).map(|(i, _)| i).collect();
    let base = Base::new(&c.tree);
    let victims: Vec<Victim> = things.iter().map(|i| (*i, c.tree.path(*i))).map(|(item, path)| Victim { item, identity: base.identify(&c.tree, item, &path).unwrap(), path }).collect();
    let out = base.remove(&c.tree, &victims, &Progress::default(), &mut |p, why| panic!("{p:?}: {why}"));
    assert!(out.gone.len() == 2 && listed(&s).is_empty() && listed(&other) == ["z"]);
    unmount(&r.join("n"));
    unmount(&root.join("m"));
    fs::remove_dir_all(r).unwrap();
}
