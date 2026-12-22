//! Drives the screen with keys and reads it back as text.

mod common;

use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use trdu::delete::{Answer, Base, Outcome, Victim};
use trdu::look::{self, Seen};
use trdu::scan::{Options, Progress, scan};
use trdu::ui::{Action, App};

struct Screen {
    app: App,
    root: PathBuf,
    size: (u16, u16),
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Screen {
    /// big/{a.log 300K, b.txt 200K, deep/c.log 100K}, mid/node_modules/x 80K, .hidden 50K, z 4K
    fn new(name: &str, read_only: bool) -> Self {
        let root = common::place(&format!("screen-{name}"));
        for (file, kib) in [("big/a.log", 300), ("big/b.txt", 200), ("big/deep/c.log", 100), ("mid/node_modules/x", 80), (".hidden", 50), ("z", 4)] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, vec![b'x'; kib * 1024]).unwrap();
            fs::File::open(&path).unwrap().sync_all().unwrap();
        }
        let tree = scan(&root, &Options { threads: 4, ..Options::default() }, &Progress::default()).unwrap();
        Self { app: App::new(tree, read_only), root, size: (100, 24) }
    }
    fn press(&mut self, keys: &str) -> Action {
        keys.chars().map(|c| self.key(match c { '\n' => KeyCode::Enter, '\x1b' => KeyCode::Esc, c => KeyCode::Char(c) })).last().unwrap()
    }
    /// The screen is drawn before every key, as in the program.
    fn key(&mut self, k: KeyCode) -> Action {
        self.show(self.size.0, self.size.1);
        self.send(k)
    }
    /// What the program does with a key.
    fn send(&mut self, k: KeyCode) -> Action {
        match self.app.key(KeyEvent::from(k)) {
            Action::Look(victims) => {
                let items: Vec<_> = victims.iter().map(|v| v.item).collect();
                let seen = look::before_delete(&self.app.tree, &items, 4, &Progress::default());
                self.app.ask(victims, seen);
                Action::None
            }
            other => other,
        }
    }
    /// What the program does after `yes`.
    fn delete(&mut self, victims: &[Victim]) {
        let out = Base::new(&self.app.tree).remove(&self.app.tree, victims, &Default::default(), &mut |_, _| Answer::Skip);
        let seen = look::after_delete(&self.app.tree, &out.gone, 4);
        self.app.deleted(victims, out, seen, 0);
    }
    fn show(&mut self, width: u16, height: u16) -> String {
        self.size = (width, height);
        let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
        t.draw(|f| self.app.draw(f)).unwrap();
        t.backend().to_string()
    }
    /// Names listed, in order: what comes after the date.
    fn names(&mut self) -> Vec<String> {
        let text = self.show(100, 24);
        let after_date = |l: &str| {
            let l = l.trim_matches('"');
            let at = l.as_bytes().windows(10).position(|w| w[4] == b'-' && w[7] == b'-' && w[..4].iter().all(u8::is_ascii_digit))?;
            Some(l[at + 10..].trim().to_owned())
        };
        text.lines().filter_map(after_date).collect()
    }
}

/// The ground a block of the last strip is painted on.
fn ground(s: &mut Screen, block: &str) -> Color {
    let mut t = Terminal::new(TestBackend::new(100, 24)).unwrap();
    t.draw(|f| s.app.draw(f)).unwrap();
    let buf = t.backend().buffer();
    let line = |y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>();
    let find = |y: u16| line(y).find(block).map(|x| buf[(x as u16, y)].bg);
    (0..6).filter_map(find).find(|c| *c != Color::Reset).unwrap()
}

/// The scanned folder keeps its place on the disk, however small it is.
#[test]
fn the_first_strip_names_the_folder() {
    let mut s = Screen::new("own", false);
    for width in 40..200 {
        let text = s.show(width, 24);
        let strip = text.lines().nth(1).unwrap();
        assert!(strip.contains("other") && strip.contains("scr") && strip.contains("free") && !strip.contains("more"), "{width}: {strip}");
    }
}

/// Red says what goes, wherever the cursor is, until it is gone.
#[test]
fn what_goes_is_red() {
    let mut s = Screen::new("red", false);
    let (yellow, red) = (Color::Indexed(220), Color::Indexed(160));
    assert_eq!(ground(&mut s, "big"), yellow);
    s.press("d");
    assert_eq!(ground(&mut s, "big"), red);
    let Action::Delete(victims) = s.press("l\n") else { panic!("nothing to delete") };
    assert_eq!(ground(&mut s, "big"), red, "while it is deleted");
    s.delete(&victims);
    assert_eq!(ground(&mut s, "mid"), yellow);
    s.press(" k");
    assert_eq!(ground(&mut s, "mid"), red, "marked under the cursor");
}

#[test]
fn folders_open_and_close_where_they_were() {
    let mut s = Screen::new("move", false);
    assert_eq!(s.names(), ["big/", "mid/", ".hidden", "z"]);
    s.press("jl");
    assert_eq!(s.names(), ["node_modules/"]);
    s.press("h");
    assert!(matches!(s.press("d"), Action::None));
    assert!(s.show(100, 24).contains("mid/"), "the folder just left is still selected");
}

#[test]
fn sorting_and_hiding() {
    let mut s = Screen::new("sort", false);
    s.press("n");
    assert_eq!(s.names(), [".hidden", "big/", "mid/", "z"]);
    s.press("n");
    assert_eq!(s.names(), ["z", "mid/", "big/", ".hidden"]);
    s.press("set");
    assert_eq!(s.names(), ["big/", "mid/", "z"]);
}

#[test]
fn filters_list_what_matches() {
    let mut s = Screen::new("filter", false);
    s.press("/>60K");
    assert_eq!(s.names(), ["big/", "mid/"]);
    s.press("\x1b");
    assert_eq!(s.names().len(), 4);
    // Keys that are commands elsewhere are text here.
    s.press("/dq\n");
    assert!(s.names().is_empty() && s.show(100, 24).contains("No matches"));
}

#[test]
fn largest_files_and_folders_by_name() {
    let mut s = Screen::new("flat", false);
    s.press("f");
    assert_eq!(s.names(), ["big/a.log", "big/b.txt", "big/deep/c.log", "mid/node_modules/x", ".hidden", "z"]);
    s.press("/node_mod\n");
    assert_eq!(s.names(), ["mid/node_modules/"], "a folder found by name is one result");
    s.press("/\x1b/*.log\n");
    assert_eq!(s.names(), ["big/a.log", "big/deep/c.log"]);
    s.press("\n");
    assert_eq!(s.names(), ["a.log", "b.txt", "deep/"], "Enter shows a file in its own folder");
}

#[test]
fn deleting_asks_first_and_takes_only_what_is_marked() {
    let mut s = Screen::new("delete", false);
    s.press("f/*.log\n*");
    assert!(s.show(100, 24).contains("2 marked, frees 400.0 KiB"));
    s.press("d");
    let text = s.show(100, 24);
    assert!(text.contains("Delete 2 items?") && text.contains("big/deep/c.log") && text.contains("Frees  400.0 KiB"), "{text}");
    assert_eq!(s.press("\n"), Action::None, "no is chosen at first");
    s.press("d");
    let Action::Delete(victims) = s.press("y\n") else { panic!("nothing to delete") };
    let mut paths: Vec<_> = victims.iter().map(|v| v.path.to_str().unwrap()).collect();
    paths.sort_unstable();
    assert_eq!(paths, ["big/a.log", "big/deep/c.log"]);
    if common::sandboxed() {
        s.delete(&victims);
        assert!(!s.root.join("big/a.log").exists() && s.root.join("big/b.txt").exists());
    } else {
        s.app.deleted(&victims, Outcome { gone: victims.iter().map(|v| v.item).collect(), frees: 400 << 10, ..Outcome::default() }, Seen::default(), 0);
    }
    assert!(s.names().is_empty() && s.show(100, 24).contains("Deleted 2 items, 400.0 KiB freed"));
    s.press("\x1b");
    assert_eq!(s.names(), ["big/", "mid/", ".hidden", "z"]);
}

#[test]
fn read_only_never_deletes() {
    let mut s = Screen::new("readonly", true);
    assert_eq!(s.press("*dy\n"), Action::None);
    assert!(s.names().iter().any(|n| n.ends_with('/')));
}

#[test]
fn a_changed_item_is_not_offered() {
    let mut s = Screen::new("changed", false);
    fs::remove_file(s.root.join("z")).unwrap();
    s.press("/z\nd");
    assert!(s.show(100, 24).contains("Cannot delete"));
}

#[test]
fn the_other_holder_is_named() {
    let mut s = Screen::new("about", false);
    fs::create_dir(s.root.join("copies")).unwrap();
    fs::hard_link(s.root.join("big/a.log"), s.root.join("copies/a")).unwrap();
    s.app = App::new(scan(&s.root, &Options::default(), &Progress::default()).unwrap(), false);
    assert!(s.app.wants_about());
    s.app.explain();
    assert!(!s.app.wants_about() && s.show(100, 24).contains("300.0 KiB with copies"));
    s.press("f");
    s.app.explain();
    assert!(s.show(100, 24).contains("300.0 KiB with big/a.log"));
    s.press("i");
    let text = s.show(100, 24);
    assert!(text.contains("Frees          0 B") && text.contains("Shared with    300.0 KiB  big/a.log"), "{text}");
}

#[test]
fn copies_are_listed_by_path() {
    let mut s = Screen::new("ties", false);
    for folder in ["y", "x", "w/v"] {
        fs::create_dir_all(s.root.join(folder)).unwrap();
        fs::write(s.root.join(folder).join("same.bin"), vec![1; 500 << 10]).unwrap();
    }
    s.app = App::new(scan(&s.root, &Options::default(), &Progress::default()).unwrap(), false);
    s.press("f/same\n");
    assert_eq!(s.names(), ["w/v/same.bin", "x/same.bin", "y/same.bin"]);
}

#[test]
fn help_scrolls_in_a_short_window() {
    let mut s = Screen::new("help", false);
    s.press("?l");
    assert!(!s.show(64, 14).contains("delete marked, or this one"));
    s.press("jjjjjjjjj");
    assert!(s.show(64, 14).contains("delete marked, or this one"));
    s.show(64, 14);
    s.press("k");
    assert!(!s.show(64, 14).contains("delete marked, or this one"), "scrolling past the end costs nothing");
}

#[test]
fn every_window_draws_at_every_size() {
    let mut s = Screen::new("sizes", false);
    for keys in ["", "?", "l", "l", "\x1b", "i", "\x1b", "*d", "\x1b", "/", "abc", "\x1b", "f", "cmgggg", "\x1b", "ll", "h"] {
        if !keys.is_empty() {
            s.press(keys);
        }
        for (w, h) in [(1, 1), (24, 8), (30, 8), (60, 12), (100, 24), (250, 70)] {
            s.show(w, h);
        }
    }
}

/// At every size of the window: `yes` counts only when the name, the size and the buttons
/// were on the screen.
#[test]
fn a_question_that_does_not_fit_cannot_be_answered() {
    let mut s = Screen::new("fit", false);
    let (mut answered, mut refused) = (0, 0);
    for (width, height) in (1..=90).step_by(7).flat_map(|w| (1..=30).map(move |h| (w, h))) {
        s.show(width, height);
        s.send(KeyCode::Char('d'));
        let complete = ["Delete big/?", " 600.0 KiB", "Frees", "  no  ", "  yes  "].iter().all(|w| s.show(width, height).contains(w));
        s.app.key(KeyEvent::from(KeyCode::Char('y')));
        s.show(width, height);
        let action = s.app.key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(matches!(action, Action::Delete(_)), complete, "{width}x{height}\n{}", s.show(width, height));
        *(if complete { &mut answered } else { &mut refused }) += 1;
        s.app.key(KeyEvent::from(KeyCode::Esc));
    }
    assert!(answered > 100 && refused > 100, "{answered} {refused}");
}

/// Two items never look the same in the question, however little room there is for them.
#[test]
fn the_question_tells_items_apart() {
    let mut s = Screen::new("apart", false);
    let r = s.root.clone();
    let old = "projects-archive-from-the-old-laptop-before-reinstall-2024";
    let pairs = [
        [format!("{old}/photos-original"), format!("{old}/cache")],
        ["models/llama-3-70b-instruct-q4".into(), "models/llama-3-70b-instruct-q8".into()],
        ["backup-of-database-of-the-shop-2024-01-15.tar.gz".into(), "backup-of-database-of-the-shop-2024-02-15.tar.gz".into()],
    ];
    for (n, name) in pairs.iter().flatten().enumerate() {
        let file = if name.ends_with("gz") { r.join(name) } else { r.join(name).join("x") };
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, vec![7; (100 + n) << 10]).unwrap();
    }
    s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    let mut looked = 0;
    for [a, b] in &pairs {
        // Marked in their folder, and asked about from above.
        let folder = a.split_once('/').map(|(folder, _)| folder);
        for name in folder.into_iter().chain(folder.is_none().then_some(&a[..])).chain(folder.is_none().then_some(&b[..])) {
            s.key(KeyCode::Home);
            while s.app.tree.name(s.app.selected().unwrap()) != name {
                s.press("j");
            }
            match folder {
                Some(_) => s.key(KeyCode::Right),
                None => s.press(" "),
            };
        }
        if folder.is_some() {
            s.press("  ");
            s.key(KeyCode::Left);
        }
        for (width, height) in (40..=110).step_by(5).flat_map(|w| [12, 20, 40].map(|h| (w, h))) {
            s.show(width, height);
            s.press("d");
            let text = s.show(width, height);
            if text.contains("  yes  ") && !text.contains("and 1 more") {
                let rows: Vec<&str> = text.lines().map(|l| l.trim_matches('"').trim()).collect();
                let joined: String = rows.iter().flat_map(|l| l.split("  ").filter(|part| !part.contains("iB"))).map(str::trim).collect();
                let end = |name: &str| name.rsplit(['/', '-']).next().unwrap().to_owned();
                let whole = |name: &str| joined.contains(name.rsplit('/').next().unwrap()) || joined.contains(&format!("{}/", end(name)));
                assert!(whole(a) && whole(b) || joined.contains("01-15") && joined.contains("02-15"), "{width}x{height} {a} {b}\n{text}");
                looked += 1;
            }
            s.press("\x1b");
        }
        s.press("\x1b");
    }
    assert!(looked > 100, "{looked}");
}

/// Two names that differ only where a short window would cut them.
#[test]
fn the_question_names_the_whole_file() {
    let mut s = Screen::new("whole", false);
    let names = ["original-master-footage-of-the-wedding.mov", "disposable-copy-footage-of-the-wedding.mov"];
    for n in names {
        fs::write(s.root.join(n), vec![7; 700 << 10]).unwrap();
    }
    s.app = App::new(scan(&s.root, &Options::default(), &Progress::default()).unwrap(), false);
    let mut seen = Vec::new();
    for _ in names {
        s.show(40, 20);
        s.press("d");
        let text = s.show(40, 20);
        // Put together again from the lines it was cut into.
        let joined: String = text.lines().map(|l| l.trim_matches('"').trim().split("  ").next().unwrap()).collect();
        seen.push(names.iter().position(|n| joined.contains(n)).unwrap_or_else(|| panic!("{text}")));
        s.press("\x1bj");
    }
    seen.sort();
    assert_eq!(seen, [0, 1]);
}

/// The other name or the other copy is gone by the time of the question.
#[test]
fn the_last_copy_is_not_said_to_stay() {
    let mut s = Screen::new("last", false);
    let r = s.root.clone();
    let new = |s: &mut Screen| s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    fs::create_dir(r.join("other")).unwrap();
    for rescan in [false, true] {
        fs::write(r.join("x"), vec![7; 900 << 10]).unwrap();
        fs::File::open(r.join("x")).unwrap().sync_all().unwrap();
        fs::hard_link(r.join("x"), r.join("other/y")).unwrap();
        new(&mut s);
        while s.app.tree.name(s.app.selected().unwrap()) != "x" {
            s.press("j");
        }
        s.press(if rescan { "d" } else { "d\x1b" });
        fs::remove_file(r.join("other/y")).unwrap();
        if rescan {
            // `yes` after the other name went: refused, since the question said it stays.
            let Action::Delete(victims) = s.press("l\n") else { panic!("nothing to delete") };
            s.delete(&victims);
            assert!(r.join("x").exists() && victims[0].path == Path::new("x"));
            let dir = s.app.tree.entry(s.app.tree.find("other").unwrap()).dir;
            let new = scan(&r.join("other"), &Options::default(), &Progress::default()).unwrap();
            let seen = look::after_rescan(&s.app.tree, dir, &new, 4, &Default::default());
            s.app.rescanned(dir, new, seen);
            assert_eq!(s.app.tree.frees(s.app.tree.find("x").unwrap()), (900 << 10, 0));
            s.press("\x1b");
        }
        s.press("d");
        while !s.show(100, 24).contains("Delete x?") {
            s.press("\x1bjd");
        }
        let text = s.show(100, 24);
        assert!( text.contains("Frees  900.0 KiB") && !text.contains("Stays"), "{text}");
        s.press("\x1b");
    }

    if !common::reflink(&r.join("x"), &r.join("other/copy")) {
        return;
    }
    new(&mut s);
    // Down to it: the other folder is as large, so either may be first.
    s.press("d");
    while !s.show(100, 24).contains("Delete x?") {
        s.press("\x1bjd");
    }
    let text = s.show(100, 24);
    assert!(text.contains("Stays  900.0 KiB, shared with other"), "{text}");
    s.press("\x1b");
    fs::remove_file(r.join("other/copy")).unwrap();
    s.press("d");
    let text = s.show(100, 24);
    assert!(text.contains("Frees  900.0 KiB") && !text.contains("Stays"), "{text}");
}

/// Not chosen by a key that came while the window was too small for the question.
#[test]
fn yes_is_not_chosen_unseen() {
    let mut s = Screen::new("unseen", false);
    s.show(100, 6);
    s.press("dl");
    s.show(100, 24);
    assert!(matches!(s.press("\n"), Action::None));
}

#[test]
fn already_gone_is_said_only_of_what_is_gone() {
    let mut s = Screen::new("gone", false);
    let Action::Delete(victims) = s.press("dl\n") else { panic!("nothing to delete") };
    let inside = s.app.tree.find("big/a.log").unwrap();
    let mut out = Outcome { missing: vec![inside], ..Outcome::default() };
    s.app.deleted(&victims, std::mem::take(&mut out), Seen::default(), 0);
    assert!(s.show(100, 24).contains("Nothing deleted"));
    let Action::Delete(victims) = s.press("dl\n") else { panic!("nothing to delete") };
    let out = Outcome { missing: vec![victims[0].item], ..Outcome::default() };
    s.app.deleted(&victims, out, Seen::default(), 0);
    assert!(s.show(100, 24).contains("Already gone"));
}

#[test]
fn deleting_the_folder_on_the_screen_goes_up() {
    if !common::sandboxed() {
        return;
    }
    let mut s = Screen::new("ghost", false);
    s.press(" kl");
    assert_eq!(s.names(), ["a.log", "b.txt", "deep/"], "inside big, which is marked");
    let Action::Delete(victims) = s.press("dy\n") else { panic!("nothing to delete") };
    s.delete(&victims);
    assert_eq!(s.names(), ["mid/", ".hidden", "z"]);
    assert!(s.show(100, 24).contains("Deleted big/, 600.0 KiB freed"));
    s.press("l");
    assert_eq!(s.names(), ["node_modules/"], "moving about still works");
}

/// One thing that cannot go does not hold up the others for good.
#[test]
fn what_cannot_go_loses_its_mark() {
    let mut s = Screen::new("unmark", false);
    fs::rename(s.root.join("z"), s.root.join("y")).unwrap();
    fs::write(s.root.join("z"), "new").unwrap();
    s.press("*d");
    let text = s.show(100, 24);
    assert!(text.contains("Cannot delete") && text.contains("z  changed since the scan") && text.contains("3 marked"), "{text}");
    s.press("\x1bd");
    assert!(s.show(100, 24).contains("Delete 3 items?"));
}

/// Folder and file marked together: the file goes with its folder and is not asked about.
#[test]
fn a_mark_inside_a_marked_folder_is_one_item() {
    let mut s = Screen::new("nested", false);
    s.press(" kl h");
    s.press("d");
    let text = s.show(100, 24);
    assert!(text.contains("Delete big/?") && !text.contains("a.log"), "{text}");
}

#[test]
fn a_partly_deleted_folder_is_said_so() {
    if !common::sandboxed() {
        return;
    }
    let mut s = Screen::new("partly", false);
    fs::write(s.root.join("big/deep/new"), "x").unwrap();
    let Action::Delete(victims) = s.press("dy\n") else { panic!("nothing to delete") };
    s.delete(&victims);
    let text = s.show(100, 24);
    assert!(text.contains("Not deleted") && text.contains("holds files made after the scan"), "{text}");
    assert!(text.contains("Deleted part of big/, 600.0 KiB freed"), "{text}");
    assert!(s.root.join("big/deep/new").exists() && !s.root.join("big/a.log").exists());
}

/// Folders in a subvolume are left out of the totals above it, not out of what was freed.
#[test]
fn what_a_subvolume_gives_back_is_said() {
    if !common::sandboxed() {
        return;
    }
    let mut s = Screen::new("sub", false);
    assert!(common::subvolume(&s.root.join("vol")));
    fs::write(s.root.join("vol/iso"), vec![7; 900 << 10]).unwrap();
    fs::File::open(s.root.join("vol/iso")).unwrap().sync_all().unwrap();
    s.app = App::new(scan(&s.root, &Options::default(), &Progress::default()).unwrap(), false);
    s.press("l");
    let Action::Delete(victims) = s.press("dy\n") else { panic!("nothing to delete") };
    s.delete(&victims);
    assert!(s.show(100, 24).contains("Deleted iso, 900.0 KiB freed"));
}

/// A scan goes on to other disks. What goes there makes no space on this one.
#[test]
fn free_space_is_that_of_the_same_disk() {
    let Some(r) = common::place_to_delete("screen-disks") else { return };
    let (scanned, other) = (r.join("scanned"), r.join("other"));
    fs::create_dir(&scanned).unwrap();
    fs::create_dir(&other).unwrap();
    if !common::mount(None, &scanned) {
        return;
    }
    fs::write(scanned.join("small"), [7; 5000]).unwrap();
    fs::create_dir(scanned.join("disk")).unwrap();
    assert!(common::mount(Some(&other), &scanned.join("disk")));
    // Enough to change the number wherever the unit is GiB.
    let big = fs::File::create(other.join("big")).unwrap();
    assert_eq!(unsafe { libc::posix_fallocate(big.as_raw_fd(), 0, 1 << 30) }, 0);
    drop(big);

    let tree = scan(&scanned, &Options { threads: 4, ..Options::default() }, &Progress::default()).unwrap();
    let mut s = Screen { app: App::new(tree, false), root: PathBuf::new(), size: (100, 24) };
    let line = |s: &mut Screen| s.show(100, 24).lines().next().unwrap().to_owned();
    s.key(KeyCode::Right);
    s.press(" ");
    assert!(line(&mut s).contains("MiB free") && !line(&mut s).contains("after"), "{}", line(&mut s));
    s.press("d");
    let text = s.show(100, 24);
    assert!(text.contains("Frees  1.0 GiB") && !text.contains("after"), "{text}");
    drop(s);
    common::unmount(&scanned.join("disk"));
    common::unmount(&scanned);
    fs::remove_dir_all(r).unwrap();
}
