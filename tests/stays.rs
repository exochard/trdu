//! What the question says stays does stay, and nothing is said to be freed that is not, also
//! when other programs change files meanwhile. Runs only in the sandbox.

mod common;

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use trdu::delete::{Answer, Base, Victim};
use trdu::look;
use trdu::scan::{Options, scan, scan_at};
use trdu::tree::{Item, Tree};
use trdu::ui::{Action, App};

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// trdu on a folder, used through its keys.
struct Session {
    app: App,
    root: PathBuf,
    victims: Vec<Victim>,
}

fn fresh(root: &Path) -> Tree {
    scan(root, &Options { threads: 4, ..Options::default() }, &Default::default()).unwrap()
}

impl Session {
    fn new(root: &Path) -> Self {
        Self { app: App::new(fresh(root), false), root: root.to_owned(), victims: Vec::new() }
    }
    fn show(&mut self) -> String {
        let mut t = Terminal::new(TestBackend::new(110, 30)).unwrap();
        t.draw(|f| self.app.draw(f)).unwrap();
        t.backend().to_string()
    }
    fn key(&mut self, key: KeyCode) -> Action {
        self.show();
        match self.app.key(KeyEvent::from(key)) {
            Action::Look(victims) => {
                let items: Vec<Item> = victims.iter().map(|v| v.item).collect();
                let seen = look::before_delete(&self.app.tree, &items, 4, &Default::default());
                self.app.ask(victims, seen);
                Action::None
            }
            other => other,
        }
    }
    /// Marks these and presses `d`. Returns the screen.
    fn ask(&mut self, names: &[&str]) -> String {
        self.key(KeyCode::Esc);
        for name in names {
            self.key(KeyCode::Home);
            while self.app.tree.name(self.app.selected().unwrap()) != *name {
                self.key(KeyCode::Down);
            }
            self.key(KeyCode::Char(' '));
        }
        self.key(KeyCode::Char('d'));
        self.show()
    }
    /// Says `delete`, and skips what cannot go. `at_error` runs while trdu waits for that answer.
    /// Returns the screen.
    fn yes(&mut self, at_error: &mut dyn FnMut()) -> String {
        self.key(KeyCode::Char('y'));
        let Action::Delete(victims) = self.key(KeyCode::Enter) else { panic!("there was no question: {}", self.show()) };
        let out = Base::new(&self.app.tree).remove(&self.app.tree, &victims, &Default::default(), &mut |_, _| {
            at_error();
            Answer::Skip
        });
        let gone = [&out.gone[..], &out.missing].concat();
        let seen = look::after_change(&self.app.tree, &gone, &[], 4);
        self.app.changed(&gone, Vec::new(), seen);
        self.app.deleted(&victims, out, 0);
        self.victims = victims;
        self.show()
    }
    /// The key `r` in one folder.
    fn rescan(&mut self, name: &str) {
        let tree = &self.app.tree;
        let dir = tree.entry(tree.find(name).unwrap()).dir;
        let (dir, at) = Base::new(tree).way(tree, dir).unwrap();
        let new = scan_at(at, tree.full_path(dir), &self.root, &Options::default(), &Default::default()).unwrap();
        let seen = look::after_rescan(tree, dir, &new, 4, &Default::default());
        self.app.rescanned(dir, new, seen);
    }
    fn frees(&self, path: &str) -> (u64, u64) {
        self.app.tree.frees(self.app.tree.find(path).unwrap())
    }
}

fn on_disk(file: &File) {
    file.sync_all().unwrap();
    const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
    let mut ask = [0u64, u64::MAX, 0, 0].map(u64::to_ne_bytes).concat();
    ask[16..20].copy_from_slice(&1u32.to_ne_bytes());
    unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, ask.as_mut_ptr()) };
}

/// Waits until something happens to a file or in a folder.
struct Watch(File);

impl Watch {
    fn new(files: &[&Path], what: u32) -> Self {
        let watch = unsafe { File::from_raw_fd(libc::inotify_init1(libc::IN_CLOEXEC)) };
        for file in files {
            let name = CString::new(file.as_os_str().as_bytes()).unwrap();
            assert!(unsafe { libc::inotify_add_watch(watch.as_raw_fd(), name.as_ptr(), what) } >= 0);
        }
        Self(watch)
    }
    /// Until it happens to one of the files. Returns which.
    fn wait(&self) -> usize {
        let mut event = [0; 4096];
        assert!((&self.0).read(&mut event).unwrap() > 0);
        i32::from_ne_bytes(event[..4].try_into().unwrap()) as usize - 1
    }
}

fn noise(size: usize, seed: u64) -> Vec<u8> {
    let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
    let next = |_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()
    };
    (0..size / 8).flat_map(next).collect()
}

fn file(path: PathBuf, size: usize) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = File::create(&path).unwrap();
    f.write_all(&noise(size, size as u64)).unwrap();
    on_disk(&f);
    path
}

fn copy(from: &Path, to: PathBuf) -> PathBuf {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    let (a, b) = (File::open(from).unwrap(), File::create(&to).unwrap());
    assert_eq!(unsafe { libc::ioctl(b.as_raw_fd(), libc::FICLONE as _, a.as_raw_fd()) }, 0, "no reflinks here");
    on_disk(&b);
    to
}

/// A part of one file, shared with a new one. All three numbers in whole blocks of 4 KiB.
fn part(from: &Path, at: usize, size: usize, to: PathBuf, to_at: usize) -> PathBuf {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    let (a, b) = (File::open(from).unwrap(), File::options().create(true).truncate(false).write(true).open(&to).unwrap());
    let range = libc::file_clone_range { src_fd: a.as_raw_fd() as i64, src_offset: at as u64, src_length: size as u64, dest_offset: to_at as u64 };
    assert_eq!(unsafe { libc::ioctl(b.as_raw_fd(), libc::FICLONERANGE as _, &range) }, 0, "no reflinks here");
    on_disk(&b);
    to
}

/// A file that btrfs compresses, with other data in every block.
fn packed(path: PathBuf, size: usize) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = File::create(&path).unwrap();
    let set = unsafe { libc::fsetxattr(f.as_raw_fd(), c"btrfs.compression".as_ptr(), c"zstd".as_ptr().cast(), 4, 0) };
    assert_eq!(set, 0, "no btrfs compression here");
    f.write_all(&(0..size.div_ceil(8)).flat_map(|i| (i / 40).to_le_bytes()).take(size).collect::<Vec<u8>>()).unwrap();
    on_disk(&f);
    path
}

fn link(from: &Path, to: PathBuf) {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::hard_link(from, to).unwrap();
}

/// Writes new data over a part of a file.
fn overwrite(path: &Path, at: usize, size: usize, written: bool) {
    let mut f = File::options().write(true).open(path).unwrap();
    f.seek(SeekFrom::Start(at as u64)).unwrap();
    f.write_all(&noise(size, (at + size) as u64 ^ 77)).unwrap();
    if written {
        on_disk(&f);
    }
}

/// Fault 1. The other copy goes while the delete waits for an answer.
#[test]
fn a_copy_that_goes_during_the_delete_is_noticed() {
    let Some(r) = common::place_to_delete("stays-wait") else { return };
    let holder = file(r.join("keep/holder"), 4 * MIB);
    // A folder is emptied in the order its files were made.
    file(r.join("chosen/locked/x"), 8 * KIB);
    copy(&holder, r.join("chosen/clone"));
    fs::set_permissions(r.join("chosen/locked"), fs::Permissions::from_mode(0o500)).unwrap();
    let mut s = Session::new(&r);
    let text = s.ask(&["chosen"]);
    assert!(text.contains("Stays  4.0 MiB, shared with keep"), "{text}");
    let text = s.yes(&mut || drop(fs::remove_file(&holder)));
    fs::set_permissions(r.join("chosen/locked"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(r.join("chosen/clone").exists(), "the last copy went: {text}");
    assert!(text.contains("0 B freed") || text.contains("Nothing deleted"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// Fault 3. Another program takes away one name of a file, before the question or after it.
#[test]
fn a_name_that_went_is_not_counted_as_freed() {
    let Some(r) = common::place_to_delete("stays-names") else { return };
    for late in [false, true] {
        let r = r.join(late.to_string());
        let x = file(r.join("old/x"), 4 * MIB);
        link(&x, r.join("old/y"));
        link(&x, r.join("keep/z"));
        let mut s = Session::new(&r);
        if !late {
            fs::remove_file(r.join("old/y")).unwrap();
        }
        let text = s.ask(&["old"]);
        assert!(text.contains("Frees  0 B") && text.contains("Stays  4.0 MiB, shared with keep"), "{text}");
        if late {
            fs::remove_file(r.join("old/y")).unwrap();
        }
        let text = s.yes(&mut || {});
        assert!(text.contains("Deleted old/, 0 B freed"), "{text}");
        assert!(r.join("keep/z").exists() && !r.join("old").exists());
    }
    fs::remove_dir_all(r).unwrap();
}

/// Fault 4. A copy made after the scan, and only its own folder is scanned again.
#[test]
fn a_new_copy_found_by_a_rescan_keeps_the_data() {
    let Some(r) = common::place_to_delete("stays-rescan") else { return };
    let orig = file(r.join("a/orig"), 8 * MIB);
    fs::create_dir(r.join("b")).unwrap();
    let mut s = Session::new(&r);
    assert_eq!(s.frees("a/orig"), (8 << 20, 0));
    copy(&orig, r.join("b/copy"));
    s.rescan("b");
    assert_eq!(s.frees("a/orig"), (0, 0));
    let text = s.ask(&["a"]);
    assert!(text.contains("Frees  0 B") && text.contains("Stays  8.0 MiB, shared with b"), "{text}");
    let text = s.yes(&mut || {});
    assert!(text.contains("Deleted a/, 0 B freed"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// Two files are joined into a new one. What is next to each other on the disk is one range, which
/// can be larger than each of them.
#[test]
fn a_rescan_finds_the_files_that_were_joined() {
    let Some(r) = common::place_to_delete("stays-joined") else { return };
    let (one, two) = (file(r.join("a/one"), 64 * KIB), file(r.join("a/two"), 256 * KIB));
    fs::create_dir(r.join("b")).unwrap();
    let mut s = Session::new(&r);
    part(&one, 0, 64 * KIB, r.join("b/both"), 0);
    part(&two, 0, 256 * KIB, r.join("b/both"), 64 * KIB);
    s.rescan("b");
    assert_eq!((s.frees("a/one"), s.frees("a/two"), s.frees("a")), ((0, 0), (0, 0), (0, 0)));
    fs::remove_dir_all(r).unwrap();
}

/// What is left of a copy that was cut to a few bytes is not asked about in a whole scan.
#[test]
fn a_rescan_asks_the_small_files_too() {
    let Some(r) = common::place_to_delete("stays-cut") else { return };
    let big = file(r.join("a/big"), 8 * MIB);
    fs::create_dir(r.join("b")).unwrap();
    let mut s = Session::new(&r);
    let small = copy(&big, r.join("b/small"));
    File::options().write(true).open(&small).unwrap().set_len(1000).unwrap();
    s.rescan("b");
    let new = fresh(&r);
    let frees = |t: &Tree| t.frees(t.find("a/big").unwrap());
    assert!(s.frees("a/big").0 <= frees(&new).0, "{:?} {:?}", s.frees("a/big"), frees(&new));
    fs::remove_dir_all(r).unwrap();
}

/// The same without any rescan: nobody knows who has the copy, only that somebody does.
#[test]
fn a_new_copy_that_no_scan_saw_is_no_promise() {
    let Some(r) = common::place_to_delete("stays-unseen") else { return };
    let orig = file(r.join("a/orig"), 8 * MIB);
    let mut s = Session::new(&r);
    copy(&orig, r.join("b/copy"));
    let text = s.ask(&["a"]);
    assert!(text.contains("Frees  0 to 8.0 MiB"), "{text}");
    let text = s.yes(&mut || {});
    assert!(text.contains("Deleted a/, 0 B freed"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// Fault 5. The other copy gets new content after the question and keeps its date.
#[test]
fn a_copy_with_new_content_is_noticed_whatever_its_date_says() {
    let Some(r) = common::place_to_delete("stays-date") else { return };
    // In one piece the filesystem marks all of it as shared as long as any part is.
    for (n, size, from, written) in [("all", 4 * MIB, 0, true), ("half", 2 * MIB, 0, true), ("cached", 4 * MIB, 0, false), ("little", 64 * KIB, MIB, true)] {
        let r = r.join(n);
        let kept = file(r.join("keep/it"), 4 * MIB);
        let clone = copy(&kept, r.join("clone"));
        let mut s = Session::new(&r);
        let text = s.ask(&["clone"]);
        assert!(text.contains("Stays  4.0 MiB, shared with keep"), "{text}");
        let date = File::open(&kept).unwrap().metadata().unwrap().modified().unwrap();
        overwrite(&kept, from, size, written);
        File::options().write(true).open(&kept).unwrap().set_modified(date).unwrap();
        let text = s.yes(&mut || {});
        assert!(clone.exists() && text.contains("now the last copy") && text.contains("Nothing deleted"), "{n}: {text}");
    }
    fs::remove_dir_all(r).unwrap();
}

/// New data in one copy is still where the old was until it is written to disk. Nobody else has
/// it, so it goes with its file.
#[test]
fn new_data_that_is_not_on_disk_yet_is_not_said_to_stay() {
    let Some(r) = common::place_to_delete("stays-new-data") else { return };
    let kept = file(r.join("keep/it"), 4 * MIB);
    let clone = copy(&kept, r.join("clone"));
    overwrite(&clone, 0, MIB, false);
    let mut s = Session::new(&r);
    let text = s.ask(&["clone"]);
    assert!(text.contains("Frees  1.0 MiB") && text.contains("Stays  3.0 MiB, shared with keep"), "{text}");
    overwrite(&clone, MIB, MIB, false);
    let text = s.yes(&mut || {});
    assert!(text.contains("Deleted clone, 2.0 MiB freed"), "{text}");
    // The same when the scan saw no copy.
    let alone = file(r.join("alone"), 4 * MIB);
    let mut s = Session::new(&r);
    copy(&alone, r.join("unseen"));
    overwrite(&alone, 0, MIB, false);
    let text = s.ask(&["alone"]);
    assert!(text.contains("Frees  1.0 to 4.0 MiB"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// Looking at the other copy can take long. What takes the place of the file meanwhile stays.
#[test]
fn a_file_swapped_during_the_last_look_stays() {
    let Some(r) = common::place_to_delete("stays-swap") else { return };
    // Another file takes its name, or another name is given to it: then nothing is freed.
    for swap in [true, false] {
        let in_time = |n: u32| {
            let r = r.join(format!("{swap}-{n}"));
            let kept = file(r.join("keep/it"), 4 * MIB);
            let clone = copy(&kept, r.join("clone"));
            fs::write(r.join("precious"), "x").unwrap();
            let mut s = Session::new(&r);
            s.ask(&["clone"]);
            // All of this has to be written to the disk before it can be asked where it is.
            File::options().append(true).open(&kept).unwrap().write_all(&noise(MIB, 5).repeat(160)).unwrap();
            let watch = Watch::new(&[&kept], libc::IN_OPEN);
            let (text, came) = std::thread::scope(|t| {
                let other = t.spawn(|| {
                    // Until the delete opens the other copy.
                    watch.wait();
                    if swap { exchange(&r.join("precious"), &clone) } else { fs::hard_link(&clone, r.join("new")).is_ok() }
                });
                let text = s.yes(&mut || {});
                // The thread ends in any case.
                File::open(&kept).unwrap();
                (text, other.join().unwrap())
            });
            let stays = clone.exists() && text.contains("changed since the scan");
            assert!(came || !stays, "{text}");
            // The other name can also come after the last look. Then nothing is freed either.
            assert!(swap || !came || stays || text.contains("Deleted clone, 0 B freed"), "{text}");
            assert!(!swap || !stays || fs::read(&clone).unwrap() == b"x");
            stays
        };
        // On a busy machine the thread can wake up when the file is gone already.
        assert!((0..20).any(in_time), "never in time");
    }
    fs::remove_dir_all(r).unwrap();
}

/// Two files get the name of each other. False if one is not there.
fn exchange(a: &Path, b: &Path) -> bool {
    let [a, b] = [a, b].map(|p| CString::new(p.as_os_str().as_bytes()).unwrap());
    unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_EXCHANGE) == 0 }
}

/// A copy that changes while the delete is on its way, after it was looked at once.
#[test]
fn a_copy_that_changes_during_the_delete_is_noticed() {
    let Some(r) = common::place_to_delete("stays-cached") else { return };
    // A folder is emptied in the order its files were made.
    let one = file(r.join("go/1"), 4 * MIB);
    let new = file(r.join("go/changed"), 4 * KIB);
    let two = file(r.join("go/2"), 3 * MIB);
    let kept = part(&one, 0, 4 * MIB, r.join("keep"), 0);
    part(&two, 0, 3 * MIB, kept.clone(), 4 * MIB);
    // What was looked at is only used again when the file is not of this very moment.
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let mut s = Session::new(&r);
    let text = s.ask(&["go"]);
    assert!(text.contains("Stays  7.0 MiB, shared with keep"), "{text}");
    fs::rename(file(r.join("saved"), 4 * KIB), &new).unwrap();
    let mut once = true;
    let text = s.yes(&mut || if std::mem::take(&mut once) { overwrite(&kept, 4 * MIB, 3 * MIB, true) });
    assert!(!one.exists() && two.exists() && new.exists(), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// A large file in many pieces that is written to all the time is only asked where it matters.
#[test]
fn a_busy_file_in_many_pieces_is_asked_piece_by_piece() {
    let Some(r) = common::place_to_delete("stays-pieces") else { return };
    let disk = file(r.join("disk"), 4 * MIB);
    (0..100).for_each(|n| overwrite(&disk, n * 40 * KIB, 4 * KIB, true));
    let goes = [1, 2, 3, 4].map(|n| part(&disk, n * MIB / 2, 4 * KIB, r.join(format!("go/{n}")), 0));
    let new = file(r.join("saved"), 4 * KIB);
    let mut s = Session::new(&r);
    let text = s.ask(&["go"]);
    assert!(text.contains("Frees  0 B") && text.contains("Stays  16.0 KiB, shared with disk"), "{text}");
    // The second one is another file now. Then the disk changes where the third one is from.
    fs::rename(&new, &goes[1]).unwrap();
    let mut once = true;
    let text = s.yes(&mut || if std::mem::take(&mut once) { overwrite(&disk, 3 * MIB / 2, 4 * KIB, false) });
    assert_eq!(goes.map(|p| p.exists()), [false, true, true, false], "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// Threads can look at one file under different names, and none of them is another program.
#[test]
fn a_file_with_many_names_is_not_open_because_of_trdu() {
    let Some(r) = common::place_to_delete("stays-many-names") else { return };
    let one = file(r.join("a/one"), MIB);
    // Each thread takes 256 names.
    for n in 0..2000 {
        link(&one, r.join("a").join(n.to_string()));
    }
    let mut s = Session::new(&r);
    for _ in 0..5 {
        let text = s.ask(&["a"]);
        assert!(text.contains("Frees  1.0 MiB") && !text.contains("Open"), "{text}");
    }
    fs::remove_dir_all(r).unwrap();
}

/// The file that goes was saved again after the question, with the same content. That is at
/// another place on the disk now, and it is the last of it.
#[test]
fn a_file_saved_again_can_be_the_last_copy() {
    let Some(r) = common::place_to_delete("stays-touched") else { return };
    for part in [MIB, 4 * MIB] {
        let r = r.join(part.to_string());
        let kept = file(r.join("keep/it"), 4 * MIB);
        let clone = copy(&kept, r.join("clone"));
        let data = fs::read(&clone).unwrap();
        let mut s = Session::new(&r);
        s.ask(&["clone"]);
        fs::remove_file(&kept).unwrap();
        let mut f = File::options().write(true).open(&clone).unwrap();
        f.write_all(&data[..part]).unwrap();
        f.set_modified(f.metadata().unwrap().modified().unwrap() + std::time::Duration::from_secs(9)).unwrap();
        drop(f);
        let text = s.yes(&mut || {});
        assert!(clone.exists() && text.contains("now the last copy"), "{text}");
    }
    fs::remove_dir_all(r).unwrap();
}

/// A thousandth of what a large file keeps is all that a small one keeps.
#[test]
fn a_small_file_with_new_content_is_no_small_change() {
    let Some(r) = common::place_to_delete("stays-both-keep") else { return };
    let small = file(r.join("keep/small"), 32 * KIB);
    let both = copy(&file(r.join("keep/large"), 32 * MIB), r.join("both"));
    part(&small, 0, 32 * KIB, both.clone(), 32 * MIB);
    let mut s = Session::new(&r);
    let text = s.ask(&["both"]);
    assert!(text.contains("Stays  32.0 MiB, shared with keep"), "{text}");
    fs::write(&small, noise(32 * KIB, 99)).unwrap();
    // What changed a moment ago is looked at twice.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let text = s.yes(&mut || {});
    assert!(both.exists() && text.contains("now the last copy"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// Two files keep the data. One goes while the other one is still being looked at.
#[test]
fn a_copy_that_goes_during_the_look_at_another_one_is_noticed() {
    let Some(r) = common::place_to_delete("stays-window") else { return };
    // Removed, or emptied as a log is when its copy was made.
    for remove in [true, false] {
        // A busy disk can hold up the removal itself, and then the other program comes too late.
        let noticed = (0..6).any(|n| {
            let r = r.join(format!("{remove}-{n}"));
            let (one, two) = (file(r.join("keep/one"), 4 * MIB), file(r.join("keep/two"), 3 * MIB));
            let both = copy(&one, r.join("both"));
            part(&two, 0, 3 * MIB, both.clone(), 4 * MIB);
            let mut s = Session::new(&r);
            s.ask(&["both"]);
            // All of this has to be written to the disk before it can be asked where it is.
            for f in [&one, &two] {
                File::options().append(true).open(f).unwrap().write_all(&noise(MIB, 5).repeat(100)).unwrap();
            }
            let files = [&*one, &*two];
            let watch = Watch::new(&files, libc::IN_CLOSE_NOWRITE);
            let text = std::thread::scope(|t| {
                t.spawn(|| {
                    // The one that was looked at first, while the other one takes its time.
                    let first = files[watch.wait()];
                    if remove { fs::remove_file(first).unwrap() } else { drop(File::create(first).unwrap()) }
                });
                s.yes(&mut || {})
            });
            both.exists() && text.contains("now the last copy")
        });
        assert!(noticed, "removed: {remove}");
    }
    fs::remove_dir_all(r).unwrap();
}

/// btrfs does not say which part of a compressed piece a file uses.
#[test]
fn half_of_a_compressed_piece_is_no_copy_of_the_other_half() {
    let Some(r) = common::place_to_delete("stays-halves") else { return };
    let half = 64 * KIB;
    let whole = packed(r.join("whole"), 2 * half);
    // The one with all of it goes after the question, and the other half is left.
    let full = copy(&whole, r.join("1/keep/full"));
    part(&whole, half, half, r.join("1/keep/tail"), half);
    let head = part(&whole, 0, half, r.join("1/gone/head"), 0);
    let mut s = Session::new(&r.join("1"));
    let text = s.ask(&["gone"]);
    assert!(text.contains("Frees  0 B") && text.contains("shared with keep"), "{text}");
    fs::remove_file(full).unwrap();
    let text = s.yes(&mut || {});
    assert!(head.exists() && text.contains("now the last copy"), "{text}");
    // Each half goes and has a copy of its own. One of the copies is lost.
    let halves = |n: &str, at: usize| part(&whole, at, half, r.join("2").join(n), at);
    let gone = [halves("gone/1", 0), halves("gone/2", half)];
    halves("keep/1", 0);
    halves("keep/2", half);
    let mut s = Session::new(&r.join("2"));
    let text = s.ask(&["gone"]);
    assert!(text.contains("Frees  0 to 64.0 KiB") && !text.contains("Stays"), "nobody knows which half they have: {text}");
    s.yes(&mut || {});
    assert!(!gone[0].exists() && !gone[1].exists());
    // Both halves are at the start of their files, so they look like copies.
    let head = part(&whole, 0, half, r.join("3/head"), 0);
    part(&whole, half, half, r.join("3/tail"), 0);
    let mut s = Session::new(&r.join("3"));
    let text = s.ask(&["head"]);
    assert!(text.contains("Frees  0 to 64.0 KiB") && !text.contains("Stays"), "{text}");
    s.yes(&mut || {});
    assert!(!head.exists());
    // Real copies can go, whatever their size.
    for size in [half, 50_000, 3 * half, 300_000] {
        let r = r.join(size.to_string());
        copy(&packed(r.join("keep/it"), size), r.join("clone"));
        let mut s = Session::new(&r);
        s.ask(&["clone"]);
        let text = s.yes(&mut || {});
        assert!(!r.join("clone").exists(), "{size}: {text}");
    }
    fs::remove_dir_all(r).unwrap();
}

/// How much a compressed file really takes is not known, also when btrfs has it in its tables.
#[test]
fn a_small_compressed_file_is_no_certain_return() {
    let Some(r) = common::place_to_delete("stays-tables") else { return };
    for (name, size) in [("a", 4 * KIB), ("b", 1500)] {
        packed(r.join(name), size);
        let mut s = Session::new(&r);
        let text = s.ask(&[name]);
        assert!(text.contains("Frees  0 to "), "{text}");
        let text = s.yes(&mut || {});
        assert!(text.contains(&format!("Deleted {name}, ≤ ")), "{text}");
    }
    fs::remove_dir_all(r).unwrap();
}

/// Editors write a new file and give it the old name. It was not scanned, so it cannot be
/// deleted, but it is there.
#[test]
fn a_file_that_was_saved_again_is_still_listed() {
    let Some(r) = common::place_to_delete("stays-saved") else { return };
    let doc = file(r.join("dir/doc"), 64 * KIB);
    let copied = copy(&doc, r.join("copy"));
    file(r.join("dir/other"), MIB);
    let mut s = Session::new(&r);
    fs::rename(file(r.join("new"), 128 * KIB), &doc).unwrap();
    let text = s.ask(&["dir"]);
    assert!(text.contains("Frees  1.0 MiB") && text.contains("Stays  128.0 KiB"), "{text}");
    s.key(KeyCode::Esc);
    assert_eq!((s.frees("dir/doc"), s.frees("dir"), s.frees("copy")), ((0, 0), (1 << 20, 0), (64 << 10, 0)));
    assert_eq!(s.app.tree.total().disk, fresh(&r).total().disk);
    s.ask(&["dir"]);
    let text = s.yes(&mut || {});
    assert!(doc.exists() && copied.exists() && text.contains("changed since the scan") && text.contains("1.0 MiB freed"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// Fault 6. One name outside the scan keeps a file whose copy goes too.
#[test]
fn a_name_outside_keeps_the_data_of_a_copied_file() {
    let Some(r) = common::place_to_delete("stays-outside") else { return };
    let x = file(r.join("scan/a/x"), 4 * MIB);
    link(&x, r.join("outside/x"));
    copy(&x, r.join("scan/b/copy"));
    let mut s = Session::new(&r.join("scan"));
    assert_eq!(s.app.tree.total().maybe, 0, "deleting all of it frees nothing");
    let text = s.ask(&["a", "b"]);
    assert!(text.contains("Frees  0 B") && text.contains("Stays  4.0 MiB"), "{text}");
    let text = s.yes(&mut || {});
    assert!(text.contains("Deleted 2 items, 0 B freed"), "{text}");
    // That name goes too, after the name in the scan and before the copy.
    let x = file(r.join("scan/a/x"), 4 * MIB);
    fs::remove_file(r.join("outside/x")).unwrap();
    link(&x, r.join("outside/x"));
    // A folder is emptied in the order its files were made.
    file(r.join("scan/a/y/locked/z"), 8 * KIB);
    copy(&x, r.join("scan/a/y/copy"));
    fs::set_permissions(r.join("scan/a/y/locked"), fs::Permissions::from_mode(0o500)).unwrap();
    let mut s = Session::new(&r.join("scan"));
    s.ask(&["a"]);
    let mut gone = false;
    let text = s.yes(&mut || gone |= fs::remove_file(r.join("outside/x")).is_ok());
    fs::set_permissions(r.join("scan/a/y/locked"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(gone && (x.exists() || r.join("scan/a/y/copy").exists()), "both went: {text}");
    fs::remove_dir_all(r).unwrap();
}

/// Fault 7. The disk of a running machine, and a copy of it.
#[test]
fn a_copy_of_a_busy_file_can_go() {
    let Some(r) = common::place_to_delete("stays-busy") else { return };
    // How much is overwritten after the question, and whether the copy may still go.
    for (n, size, changes, goes) in [(0, 16 * MIB, 4 * KIB, true), (1, 16 * MIB, 12 * KIB, true), (2, 16 * MIB, 16 * KIB, false), (3, 2 * MIB, 4 * KIB, false)] {
        let r = r.join(n.to_string());
        let disk = file(r.join("vm/disk"), size);
        let backup = copy(&disk, r.join("backup"));
        let mut s = Session::new(&r);
        overwrite(&disk, 0, MIB, true);
        // Another date than at the scan.
        let later = fs::metadata(&disk).unwrap().modified().unwrap() + std::time::Duration::from_secs(9);
        File::options().write(true).open(&disk).unwrap().set_modified(later).unwrap();
        let text = s.ask(&["backup"]);
        assert!(text.contains("Delete backup?") && text.contains(&format!("Stays  {}.0 MiB, shared with vm", size / MIB - 1)), "{text}");
        overwrite(&disk, MIB, changes, false);
        let text = s.yes(&mut || {});
        assert_eq!(backup.exists(), !goes, "{size} {changes}: {text}");
        if goes {
            // A disk again, with nobody to share it.
            s.ask(&["vm"]);
            assert_eq!(s.frees("vm/disk"), (size as u64, 0));
        }
    }
    fs::remove_dir_all(r).unwrap();
}

/// Little of a large file is a whole small one, which has to stay.
#[test]
fn a_small_copy_that_went_is_no_small_change() {
    let Some(r) = common::place_to_delete("stays-part") else { return };
    let small = file(r.join("keep/small"), 4 * KIB);
    let large = file(r.join("keep/large"), 32 * MIB);
    let both = copy(&large, r.join("both"));
    let (from, to) = (File::open(&small).unwrap(), File::options().write(true).open(&both).unwrap());
    let range = libc::file_clone_range { src_fd: from.as_raw_fd() as i64, src_offset: 0, src_length: 4 * KIB as u64, dest_offset: 32 * MIB as u64 };
    assert_eq!(unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONERANGE as _, &range) }, 0);
    on_disk(&to);
    let mut s = Session::new(&r);
    s.ask(&["both"]);
    fs::remove_file(&small).unwrap();
    let text = s.yes(&mut || {});
    assert!(both.exists() && text.contains("now the last copy"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// Two files keep nearly all of it. The first block has only one of them, and that one is removed.
#[test]
fn a_copy_that_is_gone_is_no_small_change() {
    let Some(r) = common::place_to_delete("stays-block") else { return };
    let all = file(r.join("keep/all"), 8 * MIB);
    part(&all, 4 * KIB, 8 * MIB - 4 * KIB, r.join("keep/most"), 0);
    let clone = copy(&all, r.join("clone"));
    let mut s = Session::new(&r);
    s.ask(&["clone"]);
    fs::remove_file(&all).unwrap();
    let text = s.yes(&mut || {});
    assert!(clone.exists() && text.contains("now the last copy"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// The large copy is gone and two others have its data between them. One of those gets new content,
/// which is little of the large one and all of the small one.
#[test]
fn a_copy_that_is_gone_does_not_answer_for_the_others() {
    let Some(r) = common::place_to_delete("stays-answer") else { return };
    let all = file(r.join("keep/all"), 8 * MIB);
    let small = part(&all, 0, 8 * KIB, r.join("keep/small"), 0);
    part(&all, 8 * KIB, 8 * MIB - 8 * KIB, r.join("keep/most"), 0);
    let clone = copy(&all, r.join("clone"));
    let mut s = Session::new(&r);
    s.ask(&["clone"]);
    fs::remove_file(&all).unwrap();
    overwrite(&small, 0, 8 * KIB, true);
    let text = s.yes(&mut || {});
    assert!(clone.exists() && text.contains("now the last copy"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// A removed file keeps its data as long as a program has it open, and no longer.
#[test]
fn a_removed_copy_that_is_still_open_is_no_copy() {
    let Some(r) = common::place_to_delete("stays-open") else { return };
    let kept = file(r.join("keep/it"), 4 * MIB);
    let clone = copy(&kept, r.join("clone"));
    let mut s = Session::new(&r);
    s.ask(&["clone"]);
    let open = File::open(&kept).unwrap();
    fs::remove_file(&kept).unwrap();
    let text = s.yes(&mut || {});
    assert!(clone.exists() && text.contains("now the last copy"), "{text}");
    drop(open);
    fs::remove_dir_all(r).unwrap();
}

/// What a program has open is given back when it closes it, not before.
#[test]
fn an_open_file_frees_nothing_yet() {
    let Some(r) = common::place_to_delete("stays-used") else { return };
    let film = file(r.join("a/film"), 4 * MIB);
    file(r.join("a/other"), 2 * MIB);
    let mut s = Session::new(&r);
    // Mapped into memory and closed. No other program is started for this: it would have all
    // files of the other tests open for a moment.
    let map = {
        let f = File::open(&film).unwrap();
        unsafe { libc::mmap(std::ptr::null_mut(), 4096, libc::PROT_READ, libc::MAP_SHARED, f.as_raw_fd(), 0) }
    };
    assert_ne!(map, libc::MAP_FAILED);
    let text = s.ask(&["a"]);
    assert!(text.contains("Frees  2.0 MiB to 6.0 MiB") || text.contains("Frees  2.0 to 6.0 MiB"), "{text}");
    assert!(text.contains("Open   4.0 MiB"), "{text}");
    s.key(KeyCode::Esc);
    assert_eq!(unsafe { libc::munmap(map, 4096) }, 0);
    // One that is only open can be named.
    let open = File::open(&film).unwrap();
    let text = s.ask(&["a"]);
    let name = fs::read_to_string(format!("/proc/{}/comm", std::process::id())).unwrap();
    assert!(text.contains(&format!("Open   4.0 MiB, {}", name.trim_end())), "{text}");
    let text = s.yes(&mut || {});
    assert!(text.contains("Deleted a/, 2.0 MiB freed, 4.0 MiB open"), "{text}");
    drop(open);
    fs::remove_dir_all(r).unwrap();
}

/// A handle that only names a file keeps it as well. Nobody can say so before it is removed.
#[test]
fn a_file_held_without_being_open_is_not_freed() {
    let Some(r) = common::place_to_delete("stays-handle") else { return };
    let film = file(r.join("a/film"), 4 * MIB);
    file(r.join("a/other"), 2 * MIB);
    let handle = File::options().read(true).custom_flags(libc::O_PATH).open(&film).unwrap();
    let mut s = Session::new(&r);
    s.ask(&["a"]);
    let text = s.yes(&mut || {});
    assert!(text.contains("Deleted a/, 2.0 MiB freed, 4.0 MiB open"), "{text}");
    drop(handle);
    fs::remove_dir_all(r).unwrap();
}

/// A folder that cannot be written keeps its files, as in the module cache of Go.
#[test]
fn what_cannot_be_removed_is_not_promised() {
    let Some(r) = common::place_to_delete("stays-shut") else { return };
    file(r.join("cache/mod/a"), 8 * MIB);
    file(r.join("cache/mod/sub/b"), 2 * MIB);
    file(r.join("cache/c"), MIB);
    let shut = |mode| fs::set_permissions(r.join("cache/mod"), fs::Permissions::from_mode(mode)).unwrap();
    shut(0o555);
    let mut s = Session::new(&r);
    let text = s.ask(&["cache"]);
    assert!(text.contains("Frees  3.0 MiB") && text.contains("Locked 8.0 MiB, cache/mod") && !text.contains("Stays"), "{text}");
    assert!(text.contains("1 marked, frees 3.0 MiB"), "{text}");
    let text = s.yes(&mut || {});
    assert!(text.contains("Deleted part of cache/, 3.0 MiB freed"), "{text}");
    // Only what is in it is locked, and it can be seen before.
    s.key(KeyCode::Esc);
    shut(0o755);
    let text = s.ask(&["cache"]);
    assert!(text.contains("Frees  8.0 MiB") && !text.contains("Locked"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// The same for a folder that was locked after the scan.
#[test]
fn what_was_locked_since_the_scan_is_not_promised() {
    let Some(r) = common::place_to_delete("stays-shut-since") else { return };
    for (folder, mode, question) in [("a", 0o600, "Frees  0 B"), ("a", 0o300, "Frees  0 B"), ("a/b", 0o300, "Frees  1.0 MiB"), ("a/b", 0o600, "Frees  1.0 MiB")] {
        file(r.join("a/small"), MIB);
        file(r.join("a/b/big"), 8 * MIB);
        let mut s = Session::new(&r);
        fs::set_permissions(r.join(folder), fs::Permissions::from_mode(mode)).unwrap();
        let text = s.ask(&["a"]);
        fs::set_permissions(r.join(folder), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(text.contains(question) && text.contains("Locked"), "{folder} {mode:o}: {text}");
    }
    fs::remove_dir_all(r).unwrap();
}

/// Both copies go and one of them is open: that one gives the data back, later.
#[test]
fn an_open_copy_holds_the_data_of_the_others() {
    let Some(r) = common::place_to_delete("stays-open-copy") else { return };
    let film = file(r.join("a/film"), 4 * MIB);
    copy(&film, r.join("a/copy"));
    let open = File::open(&film).unwrap();
    let mut s = Session::new(&r);
    let text = s.ask(&["a"]);
    assert!(text.contains("Frees  0 to 4.0 MiB") && text.contains("Open   4.0 MiB"), "{text}");
    let text = s.yes(&mut || {});
    assert!(text.contains("Deleted a/, 0 B freed, 4.0 MiB open"), "{text}");
    drop(open);
    fs::remove_dir_all(r).unwrap();
}

/// Another name keeps an open file, so nothing of it goes later either.
#[test]
fn an_open_file_with_another_name_stays() {
    let Some(r) = common::place_to_delete("stays-named") else { return };
    let film = file(r.join("a/film"), 4 * MIB);
    link(&film, r.join("b/film"));
    let mut s = Session::new(&r);
    let open = File::open(&film).unwrap();
    let text = s.ask(&["a"]);
    assert!(text.contains("Frees  0 B") && text.contains("Stays  4.0 MiB, shared with b") && !text.contains("Open"), "{text}");
    s.key(KeyCode::Esc);
    let text = s.ask(&["a", "b"]);
    assert!(text.contains("Frees  0 to 4.0 MiB") && text.contains("Open   4.0 MiB"), "{text}");
    let text = s.yes(&mut || {});
    assert!(text.contains("Deleted 2 items, 0 B freed, 4.0 MiB open"), "{text}");
    drop(open);
    fs::remove_dir_all(r).unwrap();
}

/// After a delete the list knows that what is left has nobody to share with.
#[test]
fn the_copy_that_is_left_frees_all_of_it() {
    let Some(r) = common::place_to_delete("stays-left") else { return };
    let a = file(r.join("a"), 4 * MIB);
    copy(&a, r.join("b"));
    link(&a, r.join("c"));
    let mut s = Session::new(&r);
    for (name, left) in [("c", vec![("a", (0, 0)), ("b", (0, 0))]), ("b", vec![("a", (4 << 20, 0))])] {
        let text = s.ask(&[name]);
        assert!(text.contains("Frees  0 B") && text.contains("Stays  4.0 MiB"), "{text}");
        let text = s.yes(&mut || {});
        assert!(text.contains(&format!("Deleted {name}, 0 B freed")), "{text}");
        left.iter().for_each(|(path, frees)| assert_eq!(s.frees(path), *frees, "{path}"));
    }
    s.ask(&["a"]);
    let text = s.yes(&mut || {});
    assert!(text.contains("Deleted a, 4.0 MiB freed"), "{text}");
    assert_eq!(s.app.tree.total().disk, fs::metadata(&r).unwrap().blocks() * 512);
    fs::remove_dir_all(r).unwrap();
}

/// Both copies go: what is given back is counted once.
#[test]
fn copies_that_go_together_are_freed_once() {
    let Some(r) = common::place_to_delete("stays-both") else { return };
    let a = file(r.join("a/one"), 4 * MIB);
    copy(&a, r.join("a/two"));
    copy(&a, r.join("a/three"));
    // One file that uses its own data twice.
    let own = file(r.join("a/twice"), MIB);
    let f = File::options().read(true).write(true).open(&own).unwrap();
    let range = libc::file_clone_range { src_fd: f.as_raw_fd() as i64, src_offset: 0, src_length: MIB as u64, dest_offset: MIB as u64 };
    assert_eq!(unsafe { libc::ioctl(f.as_raw_fd(), libc::FICLONERANGE as _, &range) }, 0);
    on_disk(&f);
    drop(f);
    let mut s = Session::new(&r);
    let text = s.ask(&["a"]);
    assert!(text.contains("Frees  0 to 5.0 MiB"), "{text}");
    let text = s.yes(&mut || {});
    // XFS says only later that nobody else has the data.
    assert!(text.contains("Deleted a/, 4.0 to 5.0 MiB freed") || text.contains("Deleted a/, ≥ 4.0 MiB freed") || text.contains("Deleted a/, ≤ 5.0 MiB freed"), "{text}");
    fs::remove_dir_all(r).unwrap();
}

/// btrfs keeps a compressed piece whole while any part of it is used, but what the other copy
/// overwrote can only be read from this one.
#[test]
fn a_compressed_copy_that_changed_in_part_is_a_doubt() {
    let Some(r) = common::place_to_delete("stays-zip") else { return };
    let a = packed(r.join("keep/a"), 4 * MIB);
    copy(&a, r.join("clone"));
    let mut s = Session::new(&r);
    let text = s.ask(&["clone"]);
    assert!(text.contains("Frees  0 B") && text.contains("Stays  4.0 MiB"), "{text}");
    s.key(KeyCode::Esc);
    // Half of every piece of 128 KiB in the first MiB.
    (0..8).for_each(|n| overwrite(&a, n * 128 * KIB, 64 * KIB, true));
    let text = s.ask(&["clone"]);
    assert!(text.contains("Frees  0 to 1.0 MiB") && text.contains("Stays  3.0 MiB"), "{text}");
    overwrite(&a, 2 * MIB, 64 * KIB, true);
    let text = s.yes(&mut || {});
    assert!(r.join("clone").exists() && text.contains("now the last copy"), "{text}");
    fs::remove_dir_all(r).unwrap();
}
