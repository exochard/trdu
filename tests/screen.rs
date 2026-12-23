//! Drives the screen with keys and reads it back as text.

mod common;

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::{Color, Modifier};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use trdu::delete::{Answer, Base, Outcome, Victim};
use trdu::look::{self, Seen};
use trdu::scan::{Options, Progress, scan};
use trdu::trash::{self, Bins};
use trdu::ui::{Action, App};

struct Screen {
    app: App,
    root: PathBuf,
    size: (u16, u16),
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
        let _ = fs::remove_dir_all(self.root.with_extension("data"));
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
        let mut app = App::new(tree, read_only);
        app.bins = Bins::new(Some(root.with_extension("data")));
        Self { app, root, size: (100, 24) }
    }
    fn press(&mut self, keys: &str) -> Action {
        keys.chars().map(|c| self.key(match c { '\n' => KeyCode::Enter, '\x1b' => KeyCode::Esc, '\t' => KeyCode::Tab, c => KeyCode::Char(c) })).last().unwrap()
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
    /// What the program does after `delete`.
    fn delete(&mut self, victims: &[Victim]) {
        let out = Base::new(&self.app.tree).remove(&self.app.tree, victims, &Default::default(), &mut |_, _| Answer::Skip);
        let seen = look::after_change(&self.app.tree, &out.gone, &[], 4);
        self.app.changed(&out.gone, Vec::new(), seen);
        self.app.deleted(victims, out, 0);
    }
    fn show(&mut self, width: u16, height: u16) -> String {
        self.size = (width, height);
        let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
        t.draw(|f| self.app.draw(f)).unwrap();
        t.backend().to_string()
    }
    /// The answer that the question gives: what comes back, what does not, and the buttons.
    fn answer(&mut self) -> Vec<String> {
        let text = self.show(100, 40);
        let lines = text.lines().map(|l| l.trim_matches('"').trim().to_owned());
        lines.filter(|l| ["Frees  ", "Trash  ", "Stays  ", "Open   ", "Locked ", "no"].iter().any(|w| l.starts_with(w))).collect()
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

/// The colour a name has in the last strip.
fn strip_color(s: &mut Screen, block: &str) -> Color {
    let mut t = Terminal::new(TestBackend::new(100, 24)).unwrap();
    t.draw(|f| s.app.draw(f)).unwrap();
    let buf = t.backend().buffer();
    let line = |y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>();
    let find = |y: u16| line(y).split_once(block).map(|(before, _)| buf[(before.chars().count() as u16, y)].fg);
    (0..6).filter_map(find).find(|c| *c != Color::Reset).unwrap()
}

/// The scanned folder keeps its place on the disk, however small it is.
#[test]
fn the_first_strip_names_the_folder() {
    let mut s = Screen::new("own", false);
    for width in 24..200 {
        let text = s.show(width, 24);
        let strip = text.lines().nth(1).unwrap();
        if width < 40 {
            assert!(!strip.contains("more"), "{width}: {strip}");
            continue;
        }
        assert!(strip.contains("other") && strip.contains("scr") && strip.contains("free") && !strip.contains("more"), "{width}: {strip}");
    }
}

/// Also on a disk with next to nothing on it.
#[test]
fn the_first_strip_names_the_folder_on_an_empty_disk() {
    let Some(at) = common::place_to_delete("screen-empty-disk") else { return };
    let folder = at.join("scanned-folder");
    fs::create_dir(&folder).unwrap();
    if !common::mount(None, &folder) {
        return;
    }
    fs::write(folder.join("x"), [7; 5000]).unwrap();
    let mut s = Screen { app: App::new(scan(&folder, &Options::default(), &Progress::default()).unwrap(), false), root: PathBuf::new(), size: (100, 24) };
    for width in 24..200 {
        let text = s.show(width, 24);
        let strip = text.lines().nth(1).unwrap();
        assert!(!strip.contains("more") && (width < 40 || strip.contains("sc")), "{width}: {strip}");
    }
    drop(s);
    common::unmount(&folder);
    fs::remove_dir_all(at).unwrap();
}

/// Red says what goes, wherever the cursor is, until it is gone.
#[test]
fn what_goes_is_red() {
    let mut s = Screen::new("red", false);
    let (here, red) = (Color::Blue, Color::Red);
    assert_eq!(strip_color(&mut s, "big"), here);
    s.press("d");
    assert_eq!(strip_color(&mut s, "big"), red);
    let Action::Delete(victims) = s.press("y\n") else { panic!("nothing to delete") };
    assert_eq!(strip_color(&mut s, "big"), red, "while it is deleted");
    s.delete(&victims);
    assert_eq!(strip_color(&mut s, "mid"), here);
    s.press(" k");
    assert_eq!(strip_color(&mut s, "mid"), red, "marked under the cursor");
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
        let gone: Vec<_> = victims.iter().map(|v| v.item).collect();
        s.app.changed(&gone, Vec::new(), Seen::default());
        s.app.deleted(&victims, Outcome { gone, frees: 400 << 10, ..Outcome::default() }, 0);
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
    assert!(!s.show(64, 14).contains("open the trash"));
    s.press("jjjjjjjjj");
    assert!(s.show(64, 14).contains("open the trash"));
    s.show(64, 14);
    s.press("k");
    assert!(!s.show(64, 14).contains("open the trash"), "scrolling past the end costs nothing");
}

#[test]
fn every_window_draws_at_every_size() {
    let mut s = Screen::new("sizes", false);
    for keys in ["", "?", "l", "l", "\x1b", "i", "\x1b", "*d", "\x1b", "/", "abc", "\x1b", "f", "cmgggg", "\x1b", "ll", "h"] {
        if !keys.is_empty() {
            s.press(keys);
        }
        for simple in [true, false] {
            s.app.show_simple(simple);
            for (w, h) in [(1, 1), (24, 8), (30, 8), (39, 9), (40, 11), (60, 12), (84, 27), (100, 28), (250, 70)] {
                s.show(w, h);
            }
        }
    }
}

/// At every size of the window: an answer counts only when the name, the size and the buttons
/// were on the screen.
#[test]
fn a_question_that_does_not_fit_cannot_be_answered() {
    let mut s = Screen::new("fit", false);
    for simple in [true, false] {
        s.app.show_simple(simple);
        fits_or_is_not_answered(&mut s);
    }
}

fn fits_or_is_not_answered(s: &mut Screen) {
    let (mut answered, mut refused) = (0, 0);
    for (width, height) in (1..=90).step_by(7).flat_map(|w| (1..=30).map(move |h| (w, h))) {
        s.show(width, height);
        s.send(KeyCode::Char('d'));
        let text = s.show(width, height);
        let complete = ["Delete big/?", "Frees", "when emptied", "  no  ", "  trash  ", "  delete  "].iter().all(|w| text.contains(w));
        // Its size, and the sums below.
        assert_eq!(text.matches(" 600.0 KiB").count(), if complete { 3 } else { 0 }, "{width}x{height}\n{text}");
        s.app.key(KeyEvent::from(KeyCode::Char('y')));
        s.show(width, height);
        let action = s.app.key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(matches!(action, Action::Delete(_)), complete, "{width}x{height}\n{}", s.show(width, height));
        *(if complete { &mut answered } else { &mut refused }) += 1;
        s.app.key(KeyEvent::from(KeyCode::Esc));
    }
    assert!(answered > 100 && refused > 100, "{answered} {refused}");
}

/// Many items, and one with a very long name: what is not on the screen is counted, and without
/// the buttons there is no answer.
#[test]
fn a_question_is_complete_at_every_size() {
    let mut s = Screen::new("complete", false);
    let r = s.root.clone();
    fs::remove_dir_all(r.join("big")).unwrap();
    let long = format!("{}-the-end", "0123456789".repeat(20));
    fs::write(r.join(&long), vec![7; 900 << 10]).unwrap();
    for n in 10..26 {
        fs::write(r.join(format!("item-{n}")), vec![7; (200 + n) << 10]).unwrap();
    }
    s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    // One item, and then the sixteen below it.
    for many in [false, true] {
        if many {
            s.key(KeyCode::Home);
            s.press("j                ");
        }
        for simple in [true, false] {
            s.app.show_simple(simple);
            let (mut answered, mut refused) = (0, 0);
            for (width, height) in (36..=130).step_by(5).flat_map(|w| (6..=44).step_by(2).map(move |h| (w, h))) {
                s.show(width, height);
                s.send(KeyCode::Char('d'));
                let text = s.show(width, height);
                s.app.key(KeyEvent::from(KeyCode::Char('y')));
                s.show(width, height);
                let action = s.app.key(KeyEvent::from(KeyCode::Enter));
                if !matches!(action, Action::Delete(_)) {
                    s.app.key(KeyEvent::from(KeyCode::Esc));
                    assert!(text.contains("Window too small"), "{width}x{height}\n{text}");
                    refused += 1;
                    continue;
                }
                answered += 1;
                assert!(["Frees  ", "  no  ", "  delete  "].iter().all(|w| text.contains(w)), "{width}x{height}\n{text}");
                if many {
                    let more = text.split_once("and ").map_or(0, |(_, more)| more.split(' ').next().unwrap().parse().unwrap());
                    assert_eq!(text.matches("item-").count() + more, 16, "{width}x{height}\n{text}");
                } else {
                    let body = text.lines().filter(|l| !l.contains("Delete ")).collect::<String>().replace("900.0 KiB", "");
                    assert!(body.split(['"', ' ']).collect::<String>().contains(&long), "{width}x{height}\n{text}");
                }
            }
            assert!(answered > 100 && refused > 20, "{answered} {refused}");
        }
    }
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
        for simple in [true, false] {
            s.app.show_simple(simple);
            for (width, height) in (40..=110).step_by(5).flat_map(|w| [12, 20, 40].map(|h| (w, h))) {
                s.show(width, height);
                s.press("d");
                let text = s.show(width, height);
                if text.contains("  delete  ") && !text.contains("and 1 more") {
                    let rows: Vec<&str> = text.lines().map(|l| l.trim_matches('"').trim()).collect();
                    let joined: String = rows.iter().flat_map(|l| l.split("  ").filter(|part| !part.contains("iB") && !part.trim().starts_with("frees "))).map(str::trim).collect();
                    let end = |name: &str| name.rsplit(['/', '-']).next().unwrap().to_owned();
                    let whole = |name: &str| joined.contains(name.rsplit('/').next().unwrap()) || joined.contains(&format!("{}/", end(name)));
                    assert!(whole(a) && whole(b) || joined.contains("01-15") && joined.contains("02-15"), "{width}x{height} {a} {b}\n{text}");
                    looked += 1;
                }
                s.press("\x1b");
            }
        }
        s.app.show_simple(false);
        s.press("\x1b");
    }
    assert!(looked > 200, "{looked}");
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
    for simple in [false, true] {
        s.app.show_simple(simple);
        s.press("kk");
        let mut seen = Vec::new();
        for _ in names {
            s.show(40, 20);
            s.press("d");
            let text = s.show(40, 20);
            // Put together again from the lines it was cut into.
            let part = |l: &str| {
                let l = l.trim_matches('"').trim();
                l.strip_prefix("700.0 KiB ").unwrap_or(l).trim().split("  ").next().unwrap().to_owned()
            };
            let joined: String = text.lines().map(part).collect();
            seen.push(names.iter().position(|n| joined.contains(n)).unwrap_or_else(|| panic!("{text}")));
            s.press("\x1bj");
        }
        seen.sort();
        assert_eq!(seen, [0, 1]);
    }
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
            // `delete` after the other name went: refused, since the question said it stays.
            let Action::Delete(victims) = s.press("y\n") else { panic!("nothing to delete") };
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
fn no_answer_is_chosen_unseen() {
    let mut s = Screen::new("unseen", false);
    for key in ["l", "y", "t"] {
        s.show(100, 6);
        s.press("d");
        s.press(key);
        s.show(100, 24);
        assert!(matches!(s.press("\n"), Action::None), "{key}");
    }
}

#[test]
fn already_gone_is_said_only_of_what_is_gone() {
    let mut s = Screen::new("gone", false);
    let Action::Delete(victims) = s.press("dy\n") else { panic!("nothing to delete") };
    let inside = s.app.tree.find("big/a.log").unwrap();
    let mut out = Outcome { missing: vec![inside], ..Outcome::default() };
    s.app.deleted(&victims, std::mem::take(&mut out), 0);
    assert!(s.show(100, 24).contains("Nothing deleted"));
    let Action::Delete(victims) = s.press("dy\n") else { panic!("nothing to delete") };
    let out = Outcome { missing: vec![victims[0].item], ..Outcome::default() };
    s.app.deleted(&victims, out, 0);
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

/// The simple view hides columns and keys, never a part of the question.
#[test]
fn the_question_says_the_same_in_both_views() {
    let mut s = Screen::new("same", false);
    let r = s.root.clone();
    for (n, kib) in [("one", 500), ("two", 400)] {
        fs::write(r.join("big").join(n), vec![n.len() as u8; kib << 10]).unwrap();
        fs::File::open(r.join("big").join(n)).unwrap().sync_all().unwrap();
    }
    fs::hard_link(r.join("big/one"), r.join("mid/also")).unwrap();
    let _held = fs::File::open(r.join("big/two")).unwrap();
    common::reflink(&r.join("big/a.log"), &r.join("mid/copy"));
    s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    // One item, two that share, and everything.
    for keys in ["k", "  ", "*"] {
        s.press(keys);
        let mut answers = Vec::new();
        for simple in [false, true] {
            s.app.show_simple(simple);
            s.press("d");
            answers.push(s.answer());
            let Action::Delete(victims) = s.press("y\n") else { panic!("not answered: {:?}", answers.last()) };
            answers.last_mut().unwrap().push(format!("{:?}", victims.iter().map(|v| &v.path).collect::<Vec<_>>()));
        }
        assert_eq!(answers[0], answers[1], "{keys:?}");
        assert!(answers[0].len() >= 3 && answers[0].iter().any(|l| l.starts_with("Open   400.0 KiB")), "{:?}", answers[0]);
        s.app.show_simple(false);
    }
}

/// Another view of the same list.
#[test]
fn switching_the_view_keeps_the_place() {
    let mut s = Screen::new("switch", false);
    let state = |s: &Screen| (s.app.selected().map(|i| s.app.tree.path(i)), s.app.tree.root.clone());
    // Marks in the folder, and a selection further down in the order of the other view.
    s.press("n j");
    let (before, names) = (state(&s), s.names());
    s.press("v");
    assert_eq!(state(&s), before);
    let text = s.show(100, 24);
    assert!(text.contains("1 marked") && !text.contains("Modified"), "{text}");
    s.press("v");
    assert_eq!((state(&s), s.names()), (before, names), "by name again, as it was");

    // In a folder, with a filter.
    s.press("n");
    s.press("s");
    while !s.show(100, 24).contains("a.log") {
        s.press("gg");
        s.key(KeyCode::Home);
        s.key(KeyCode::Right);
    }
    s.press("/log\n");
    let before = state(&s);
    s.press("v");
    let text = s.show(100, 24);
    assert!(text.contains("log, ") && text.contains("found") && text.contains("a.log") && !text.contains("b.txt"), "{text}");
    assert_eq!(state(&s), before);
}

/// Files that start with a dot take space too. The other view may hide them, but not the one
/// that is selected.
#[test]
fn the_simple_view_hides_no_file() {
    let mut s = Screen::new("dot", false);
    s.press("e");
    assert!(!s.show(100, 24).contains(".hidden"));
    s.press("v");
    assert!(s.show(100, 24).contains(".hidden"));
    s.press("v");
    assert!(!s.show(100, 24).contains(".hidden"), "hidden again");
    s.press("vjj");
    assert!(s.app.tree.name(s.app.selected().unwrap()) == ".hidden");
    s.press("v");
    assert!(s.app.tree.name(s.app.selected().unwrap()) == ".hidden");
}

/// Keys of what the simple view does not show change nothing there, unseen.
#[test]
fn keys_of_the_other_view_say_so() {
    let mut s = Screen::new("keys", false);
    s.press("v");
    // Without the line at the top: other programs change the free space.
    let list = |s: &mut Screen| s.show(100, 24).split_once('\n').unwrap().1.to_owned();
    let before = list(&mut s);
    for key in "iDfnsFCMtagucmeb*".chars() {
        assert!(matches!(s.press(&key.to_string()), Action::None), "{key}");
        assert!(s.show(100, 24).contains("v advanced"), "{key}");
        s.press("k");
        assert_eq!(list(&mut s), before, "{key}");
    }
}

/// What is hidden is not listed, and still there.
#[test]
fn a_folder_with_hidden_things_is_not_empty() {
    let mut s = Screen::new("not-empty", false);
    fs::rename(s.root.join("mid/node_modules"), s.root.join("mid/.modules")).unwrap();
    s.app = App::new(scan(&s.root, &Options::default(), &Progress::default()).unwrap(), false);
    s.press("ej");
    let text = s.show(220, 24);
    assert!(text.contains("1 hidden") && !text.contains("Empty"), "{text}");
}

/// A row of the simple view, and its bar: a line and a colour for every half cell.
fn row_and_bar(s: &mut Screen, name: &str) -> (String, Vec<(char, Color)>) {
    let mut t = Terminal::new(TestBackend::new(100, 24)).unwrap();
    t.draw(|f| s.app.draw(f)).unwrap();
    let buf = t.backend().buffer();
    let row = |y: u16| (0..100).map(|x| buf[(x, y)].symbol().to_owned()).collect::<String>();
    let y = (2..23).find(|y| row(*y).contains(name)).unwrap();
    let halves = |x: u16| {
        let (line, n) = match buf[(x, y)].symbol() {
            "━" => ('━', 2),
            "╸" => ('━', 1),
            "╍" => ('╍', 2),
            "─" => ('─', 2),
            "╴" => ('─', 1),
            _ => (' ', 0),
        };
        std::iter::repeat_n((line, buf[(x, y)].fg), n)
    };
    (row(y), (0..100).flat_map(halves).collect())
}

#[test]
fn a_simple_bar_is_as_long_as_its_size_and_red_when_it_goes() {
    let mut s = Screen::new("bar", false);
    s.press("v ");
    let mut bar = |name: &str, color: Color| {
        let (_, bar) = row_and_bar(&mut s, name);
        assert!(bar.iter().all(|half| *half == ('━', color)), "{name} {bar:?}");
        bar.len()
    };
    let whole = bar("big/", Color::Red);
    assert!(whole > 80, "{whole}");
    assert_eq!(bar("mid/", Color::Blue), (whole as f64 * 80. / 600.).round() as usize);
    assert_eq!(bar(".hidden", Color::Blue), (whole as f64 * 50. / 600.).round() as usize);
}

/// One item far larger than the rest, at many widths: rows stay together, only the cursor has a
/// ground, no number is there twice, and what is in the selected folder stands beside the list
/// where there is room.
#[test]
fn the_layout_follows_the_window() {
    let mut s = Screen::new("wide", false);
    fs::write(s.root.join("big/huge"), vec![7; 40 << 20]).unwrap();
    fs::File::open(s.root.join("big/huge")).unwrap().sync_all().unwrap();
    s.app = App::new(scan(&s.root, &Options::default(), &Progress::default()).unwrap(), false);
    for (simple, width) in [true, false].into_iter().flat_map(|simple| (40..=300).step_by(13).map(move |w| (simple, w))) {
        s.app.show_simple(simple);
        let mut t = Terminal::new(TestBackend::new(width, 50)).unwrap();
        t.draw(|f| s.app.draw(f)).unwrap();
        let buf = t.backend().buffer();
        let row = |y: u16| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>();
        let first = (2..50).find(|y| row(*y).contains("big/")).unwrap();
        for (y, name) in (first..).zip(["big/", "mid/", ".hidden", "z"]) {
            let all = row(y);
            let list = all.split(['│', '┌', '└']).next().unwrap();
            assert!(list.contains(&format!(" {name}")), "{name}: {all}");
            assert!((0..width).all(|x| buf[(x, y)].bg == Color::Reset));
            let reversed = (0..width).filter(|x| buf[(*x, y)].modifier.contains(Modifier::REVERSED)).count();
            assert_eq!(reversed, if y == first { name.len() + 2 } else { 0 }, "{all}");
            assert!(!simple || list.matches("iB").count() == 1, "{all}");
        }
        // The frame says whose contents these are.
        let wide = width >= if simple { 140 } else { 200 };
        assert_eq!((row(first).contains("┌ big/ ─"), row(first + 1).contains("huge")), (wide, wide), "{simple} {width}");
    }
}

/// The screens of a scanned folder at many sizes. The tests of the trash have its own.
#[test]
fn no_window_is_too_small_to_draw() {
    let mut s = Screen::new("sizes", false);
    for simple in [true, false] {
        s.app.show_simple(simple);
        for keys in ["k", "?", "\x1bd", "\x1bG", "?", "\x1bd", "\x1b/z", "\n", "\x1b", "D", "\x1bi", "\x1bf", "\x1bGl"] {
            s.press(keys);
            if keys == "\x1bGl" {
                s.key(KeyCode::Home);
                s.press("l");
            }
            for (width, height) in (1..=300).step_by(9).flat_map(|w| (1..=40).step_by(3).map(move |h| (w, h))) {
                s.show(width, height);
            }
        }
        s.press("hh");
    }
}

/// A scan goes on to other disks. The free space is that of the disk on the screen, and what goes
/// on another one makes no space there.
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
    assert!(line(&mut s).contains("MiB free"));
    s.app.show_simple(true);
    assert!(line(&mut s).contains("MiB free"));
    s.key(KeyCode::Right);
    assert!(line(&mut s).contains("iB free") && !line(&mut s).contains("MiB free"), "{}", line(&mut s));
    s.press(" ");
    assert!(line(&mut s).ends_with("after \""), "{}", line(&mut s));
    s.app.show_simple(false);
    assert!(line(&mut s).contains("MiB free") && !line(&mut s).contains("after"), "{}", line(&mut s));
    s.app.show_simple(true);
    s.key(KeyCode::Left);
    assert!(line(&mut s).contains("MiB free") && !line(&mut s).contains("after"), "{}", line(&mut s));
    s.press("d");
    let text = s.show(100, 24);
    assert!(text.contains("Delete disk/big?") && text.contains("Frees  1.0 GiB") && !text.contains("after"), "{text}");
    // One item here and one there.
    s.press("\x1b");
    s.key(KeyCode::Home);
    while s.app.tree.name(s.app.selected().unwrap()) != "small" {
        s.press("j");
    }
    s.press(" ");
    for simple in [true, false] {
        s.app.show_simple(simple);
        let text = s.show(100, 24);
        assert!(text.contains("2 marked") && !text.contains("after"), "{text}");
    }
    drop(s);
    common::unmount(&scanned.join("disk"));
    common::unmount(&scanned);
    fs::remove_dir_all(r).unwrap();
}

/// What the simple view paints says the same as its numbers.
#[test]
fn simple_shades_are_what_comes_back() {
    let mut s = Screen::new("shades", false);
    let r = s.root.clone();
    fs::remove_dir_all(r.join("big")).unwrap();
    for n in ["one", "two"] {
        fs::create_dir(r.join(n)).unwrap();
    }
    fs::write(r.join("one/x"), vec![7; 900 << 10]).unwrap();
    fs::File::open(r.join("one/x")).unwrap().sync_all().unwrap();
    fs::hard_link(r.join("one/x"), r.join("two/y")).unwrap();
    s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    s.app.show_simple(true);
    let only = |bar: &[(char, Color)], line: char| !bar.is_empty() && bar.iter().all(|half| half.0 == line);

    // All of it stays with the other name.
    for name in ["one/", "two/"] {
        let (row, bar) = row_and_bar(&mut s, name);
        assert!(row.trim_end().ends_with("frees 0 B") && only(&bar, '─'), "{row} {bar:?}");
    }
    s.press("jj");
    let (row, bar) = row_and_bar(&mut s, "mid/");
    assert!(!row.contains("frees") && only(&bar, '━'), "{row} {bar:?}");

    // One of two names frees nothing, both free everything. Their rows still say what each frees.
    s.press("kk d");
    assert!(s.show(100, 24).contains("Frees  0 B"));
    s.press("\x1b d");
    let text = s.show(100, 24);
    assert!(text.contains("Frees  900.0 KiB") && text.matches("frees 0 to 900.0 KiB").count() == 2, "{text}");
    s.press("\x1b");
    let (row, bar) = row_and_bar(&mut s, "two/");
    assert!(row.contains("frees 0 to 900.0 KiB") && only(&bar, '╍'), "it does not stay: {row} {bar:?}");
    // The smallest file is too small for a bar, and still says that it is marked.
    s.press("\x1b");
    s.key(KeyCode::End);
    s.press(" ");
    let (row, _) = row_and_bar(&mut s, " z ");
    assert!(row.starts_with('*'), "{row}");
}

/// Notes get shorter in a narrow window. They never go, neither in the list nor in the question.
#[test]
fn a_note_is_there_at_every_width() {
    let mut s = Screen::new("notes", false);
    let r = s.root.clone();
    for (name, kib) in [("held", 200), ("plain", 300)] {
        fs::write(r.join(name), vec![7; kib << 10]).unwrap();
        fs::File::open(r.join(name)).unwrap().sync_all().unwrap();
    }
    fs::hard_link(r.join("held"), r.join("mid/other")).unwrap();
    s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    s.app.show_simple(true);
    while s.app.tree.name(s.app.selected().unwrap()) != "held" {
        s.press("j");
    }
    s.press("  d");
    for asked in [true, false] {
        for width in 40..=130 {
            let text = s.show(width, 30);
            let row = text.lines().find(|l| l.contains("KiB  held")).unwrap_or_else(|| panic!("{width}\n{text}"));
            assert_eq!(row.matches(" 0 B").count(), 1, "{asked} {width}: {row}");
        }
        s.press("\x1b");
    }
}

/// With several items, each row knows what is locked in it and what stays with files outside.
#[test]
fn every_row_of_the_question_is_true() {
    use std::os::unix::fs::PermissionsExt;
    let mut s = Screen::new("rows", false);
    let r = s.root.clone();
    fs::remove_dir_all(r.join("big")).unwrap();
    for (name, kib) in [("copy-1", 900), ("kept-1", 800), ("lock/x", 700), ("free", 600)] {
        fs::create_dir_all(r.join(name).parent().unwrap()).unwrap();
        fs::write(r.join(name), vec![7; kib << 10]).unwrap();
        fs::File::open(r.join(name)).unwrap().sync_all().unwrap();
    }
    fs::hard_link(r.join("copy-1"), r.join("copy-2")).unwrap();
    fs::hard_link(r.join("kept-1"), r.join("mid/kept-2")).unwrap();
    fs::set_permissions(r.join("lock"), fs::Permissions::from_mode(0o500)).unwrap();
    s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    s.app.show_simple(true);
    // copy-1, copy-2, mid with kept-2, kept-1, lock, free
    while s.app.tree.name(s.app.selected().unwrap()) != "mid" {
        s.press(" ");
    }
    s.press("j   d");
    let mut t = Terminal::new(TestBackend::new(100, 40)).unwrap();
    t.draw(|f| s.app.draw(f)).unwrap();
    fs::set_permissions(r.join("lock"), fs::Permissions::from_mode(0o700)).unwrap();
    let buf = t.backend().buffer();
    let row = |y: u16| (0..100).map(|x| buf[(x, y)].symbol().to_owned()).collect::<String>();
    let rows: String = (0..40).map(|y| row(y) + "\n").collect();
    // What differs from the size is said.
    for (name, frees) in [("copy-1", "frees 0 to 900.0 KiB"), ("copy-2", "frees 0 to 900.0 KiB"), ("kept-1", "frees 0 B"), ("lock/", "frees 0 B"), ("free", "free")] {
        let y = (4..40).find(|y| row(*y).contains(&format!(" KiB  {name}"))).unwrap_or_else(|| panic!("{name}\n{rows}"));
        assert!(row(y).trim_end().ends_with(frees), "{name}\n{rows}");
    }
    assert!(rows.contains("Frees  1.5 MiB") && rows.contains("Stays  800.0 KiB") && rows.contains("Locked 700.0 KiB"), "{rows}");
}

/// The selection stays on a file in a hidden folder, and in a list that is cut.
#[test]
fn switching_the_view_keeps_the_file_in_a_flat_list() {
    let mut s = Screen::new("flat-view", false);
    let r = s.root.clone();
    fs::create_dir(r.join(".cache")).unwrap();
    fs::write(r.join(".cache/huge"), vec![7; 900 << 10]).unwrap();
    s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    let at = |s: &Screen| s.app.tree.path(s.app.selected().unwrap());
    s.press("ef");
    assert!(!s.show(100, 24).contains("huge"));
    s.press("v");
    s.key(KeyCode::Home);
    assert_eq!(at(&s), Path::new(".cache/huge"));
    s.press("v");
    assert_eq!(at(&s), Path::new(".cache/huge"));

    // Of more files than a flat list has, sorted by name the largest is not among them.
    let many = r.join("many");
    fs::create_dir(&many).unwrap();
    (0..10_001).for_each(|n| fs::write(many.join(format!("a{n:05}")), "x").unwrap());
    fs::write(many.join("zzz"), vec![7; 1 << 20]).unwrap();
    s.app = App::new(scan(&many, &Options::default(), &Progress::default()).unwrap(), false);
    s.press("nfv");
    s.key(KeyCode::Home);
    assert_eq!(at(&s), Path::new("zzz"));
    s.press("v");
    assert_eq!(at(&s), Path::new("zzz"));
    assert!(s.show(100, 24).contains("zzz"));
}

/// The names in a question without the sizes, and all lines of one name together.
fn names_asked_about(text: &str) -> String {
    let rows = text.lines().map(|l| l.trim_matches('"').trim());
    rows.flat_map(|l| l.split("  ").filter(|part| !part.contains("iB") && !part.trim().starts_with("frees "))).map(str::trim).collect()
}

/// Two folders with the same names in them: the question says which one it is about, or it cannot
/// be answered.
#[test]
fn the_question_says_in_which_folder() {
    let mut s = Screen::new("where", false);
    let r = s.root.clone();
    let folder = "client-bravo/website-production";
    for (client, kib) in [("client-alpha/website-production", 800), (folder, 900)] {
        fs::create_dir_all(r.join(client)).unwrap();
        fs::write(r.join(client).join("database.sql"), vec![7; kib << 10]).unwrap();
        fs::write(r.join(client).join("other.sql"), vec![7; 100 << 10]).unwrap();
    }
    s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    s.press("ll/>1K !cache !node_modules !dist\n");
    let mut answered = 0;
    for (keys, name) in [("k", "database.sql"), ("  ", "other.sql")] {
        s.press(keys);
        for simple in [true, false] {
            s.app.show_simple(simple);
            for (width, height) in (40..=120).step_by(4).flat_map(|w| [10, 14, 20, 30].map(|h| (w, h))) {
                s.show(width, height);
                s.press("d");
                let text = s.show(width, height);
                if text.contains("  delete  ") {
                    let names = names_asked_about(&text);
                    // The other view starts every name at the scanned folder.
                    let whole = if simple { names.contains(&format!("{}/{folder}", r.display())) } else { keys == "  " || names.contains(folder) };
                    assert!(whole, "{width}x{height}\n{text}");
                    assert!(names.contains(name) || text.contains("and 1 more"), "{width}x{height}\n{text}");
                    answered += 1;
                }
                s.press("\x1b");
            }
        }
    }
    assert!(answered > 200, "{answered}");
}

/// Marked in two folders, the names start at the scanned one, and so does the line at the top.
#[test]
fn names_in_a_question_start_where_the_first_line_says() {
    use std::os::unix::fs::PermissionsExt;
    let mut s = Screen::new("start", false);
    let r = s.root.clone();
    fs::hard_link(r.join("big/deep/c.log"), r.join("big/kept")).unwrap();
    fs::write(r.join("big/deep/own"), vec![7; 50 << 10]).unwrap();
    fs::set_permissions(r.join("big/deep"), fs::Permissions::from_mode(0o500)).unwrap();
    s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    // mid/node_modules and big/deep, asked about in big.
    s.press("jlj h");
    s.key(KeyCode::Home);
    s.press("ljj ");
    assert!(s.show(100, 24).contains("2 marked"));
    for simple in [true, false] {
        s.app.show_simple(simple);
        s.press("d");
        let text = s.show(100, 24);
        assert!(text.contains(&format!("{}", r.display())), "{text}");
        let all = trdu::text::size(s.app.tree.total().disk);
        assert!(!simple || text.lines().next().unwrap().contains(&format!("\" {}  {all} ", r.display())), "{text}");
        assert!(text.contains("mid/node_modules/") && text.contains("big/deep/"), "{text}");
        assert!(text.contains("shared with big/kept") && text.contains("KiB, big/deep "), "{text}");
        s.press("\x1b");
    }
    fs::set_permissions(r.join("big/deep"), fs::Permissions::from_mode(0o700)).unwrap();
}

/// Where the other view has room for a whole name, the simple one takes more lines for it.
#[test]
fn the_simple_question_cuts_no_name_without_need() {
    let mut s = Screen::new("cut", false);
    let r = s.root.clone();
    let names = ["2019-summer-in-greece-ORIGINALS", "2023-summer-in-sicily-copies"].map(|n| format!("holiday-photos-from-the-camera-of-anna-{n}.zip"));
    for (n, kib) in names.iter().zip([900, 800]) {
        fs::write(r.join(n), vec![7; kib << 10]).unwrap();
        fs::File::open(r.join(n)).unwrap().sync_all().unwrap();
    }
    // Beside this one stands what it frees.
    fs::hard_link(r.join(&names[1]), r.join("mid/kept")).unwrap();
    s.app = App::new(scan(&r, &Options::default(), &Progress::default()).unwrap(), false);
    s.press("  ");
    for (width, height) in (40..=120).step_by(4).flat_map(|w| [20, 24, 30].map(|h| (w, h))) {
        let asked = [false, true].map(|simple| {
            s.app.show_simple(simple);
            s.show(width, height);
            s.press("d");
            let text = s.show(width, height);
            s.press("\x1b");
            text
        });
        for n in &names {
            assert!(names_asked_about(&asked[1]).contains(n) || !names_asked_about(&asked[0]).contains(n), "{width}x{height}\n{}", asked[1]);
        }
    }
}

impl Screen {
    /// What the program does after `trash`.
    fn trashed(&mut self, victims: &[Victim]) {
        let (out, moved) = self.app.bins.take(&self.app.tree, victims, &Default::default(), &mut |_, _| Answer::Skip);
        let paths: Vec<_> = moved.iter().flat_map(|m| [m.from.clone(), m.path(), m.note()]).collect();
        let (gone, new) = trash::changes(&self.app.tree, &paths, &Options::default(), &Progress::default());
        let seen = look::after_change(&self.app.tree, &gone, &new, 4);
        self.app.changed(&gone, new, seen);
        self.app.trashed(victims, out, moved, 0);
    }
    /// The trash as the key `T` shows it.
    fn trash(&self) -> App {
        let contents = self.app.bins.contents(&self.app.tree, &Options::default(), &Progress::default()).unwrap();
        App::of_trash(contents, &self.app, None)
    }
    /// Moves the selected item to the trash with the keys.
    fn throw(&mut self) {
        let Action::Trash(victims) = self.press("dt\n") else { panic!("nothing to move: {}", self.show(100, 24)) };
        self.trashed(&victims);
    }
    /// The button that is chosen.
    fn chosen(&mut self) -> String {
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        t.draw(|f| self.app.draw(f)).unwrap();
        let buf = t.backend().buffer();
        let on = |x: u16, y: u16| buf[(x, y)].modifier.contains(Modifier::REVERSED) || buf[(x, y)].bg == Color::Red;
        let lines = (0..30).map(|y| (0..100).filter(|x| on(*x, y)).map(|x| buf[(x, y)].symbol()).collect::<String>().trim().to_owned());
        lines.filter(|l| ["no", "trash", "delete"].contains(&l.as_str())).collect()
    }
}

#[test]
fn the_question_offers_the_trash() {
    let mut s = Screen::new("offer", false);
    // Enough to be seen in the free space.
    let more = fs::File::create(s.root.join("big/more")).unwrap();
    assert_eq!(unsafe { libc::posix_fallocate(more.as_raw_fd(), 0, 3 << 30) }, 0);
    more.sync_all().unwrap();
    drop(more);
    s.app.rescanned(0, scan(&s.root, &Options::default(), &Progress::default()).unwrap(), Seen::default());
    for simple in [true, false] {
        s.app.show_simple(simple);
        s.press("d");
        let answer = s.answer();
        assert_eq!(answer, ["Frees  3.0 GiB", "Trash  0 B, 3.0 GiB when emptied", "no       trash       delete"]);
        // `no` at first, and no way from one end to the other without the keys for it.
        let mut seen = vec![s.chosen()];
        for key in ["h", "l", "l", "l", "h", "\t", "\t", "\t", "y", "t"] {
            s.press(key);
            seen.push(s.chosen());
        }
        assert_eq!(seen, ["no", "no", "trash", "delete", "delete", "trash", "delete", "no", "trash", "delete", "trash"]);
        // A move adds nothing to the free space.
        let after = |s: &mut Screen| s.show(100, 24).contains(" after");
        assert!(!after(&mut s) && s.press("l") == Action::None && after(&mut s));
        s.press("\x1b  ");
        assert!(s.show(100, 24).contains("2 marked"));
        s.press("dt");
        assert!(!after(&mut s) && matches!(s.press("\n"), Action::Trash(v) if v.len() == 2));
        assert!(!after(&mut s) && !s.show(100, 24).contains("marked"), "nor while it is under way");
        s.app.changed(&[], Vec::new(), Seen::default());
        s.key(KeyCode::Home);
        s.press("dt");
        assert!(matches!(s.press("\n"), Action::Trash(v) if v.len() == 1));
        s.app.changed(&[], Vec::new(), Seen::default());
        s.press("dl");
        assert_eq!(s.press("n"), Action::None);
        assert!(!s.show(100, 24).contains("Delete big/?"));
    }
}

/// Where there is no trash the question says why. Its answer keeps its place and does nothing, or
/// the keys that mean it elsewhere would delete.
#[test]
fn without_a_trash_there_is_no_such_answer() {
    if !common::sandboxed() {
        return;
    }
    let mut s = Screen::new("no-trash", false);
    fs::set_permissions(s.root.join("mid/node_modules"), fs::Permissions::from_mode(0o500)).unwrap();
    for simple in [true, false] {
        s.app.show_simple(simple);
        s.press("d");
        s.press("\x1b");
        s.key(KeyCode::Home);
        s.press("jd");
        let answer = s.answer();
        assert!(answer.contains(&"Trash  none, mid/node_modules/x locked".into()) && answer.contains(&"no       trash       delete".into()), "{answer:?}");
        s.press("t");
        assert_eq!(s.chosen(), "no");
        assert_eq!(s.press("l\n"), Action::None);
        assert_eq!(s.chosen(), "trash", "the question is still there");
        s.press("l");
        assert_eq!(s.chosen(), "delete");
        s.press("t");
        assert_eq!(s.chosen(), "delete");
        assert!(matches!(s.press("\n"), Action::Delete(v) if v.len() == 1));
    }
    fs::set_permissions(s.root.join("mid/node_modules"), fs::Permissions::from_mode(0o700)).unwrap();
}

/// Two things that were at the same place, and what a move says.
#[test]
fn the_question_knows_what_is_in_the_trash_already() {
    if !common::sandboxed() {
        return;
    }
    let mut s = Screen::new("in-trash", false);
    s.app.bins = Bins::new(Some(s.root.join("mid")));
    fs::hard_link(s.root.join("big/a.log"), s.root.join("again")).unwrap();
    s.app.rescanned(0, scan(&s.root, &Options::default(), &Progress::default()).unwrap(), Seen::default());
    for simple in [true, false] {
        s.app.show_simple(simple);
        s.key(KeyCode::Home);
        let on = |s: &Screen| s.app.tree.name(s.app.selected().unwrap()) == "again";
        (0..4).for_each(|_| drop((!on(&s)).then(|| s.press("j"))));
        assert!(on(&s));
        s.throw();
        s.key(KeyCode::Home);
        s.press("d");
        let answer = s.answer();
        assert!(answer.contains(&"Frees  300.0 KiB".into()) && answer.contains(&"Trash  0 B, 300.0 to 600.0 KiB when emptied".into()), "{answer:?}");
        assert!(s.show(40, 16).contains("0 B, ≤ 600.0 KiB when emptied"), "{}", s.show(40, 16));
        s.press("\x1b");
        let Action::PutBack(moved, _) = s.press("z") else { panic!("nothing to undo") };
        moved[0].put_back().unwrap();
        s.app.rescanned(0, scan(&s.root, &Options::default(), &Progress::default()).unwrap(), Seen::default());
    }
}

/// Of two from the same place the question has the names and the dates, however narrow it is.
#[test]
fn a_folder_that_went_twice_is_named_in_the_question() {
    if !common::sandboxed() {
        return;
    }
    let mut s = Screen::new("went-twice", false);
    let (name, trash) = ("renders-of-the-final-cut-take-two", s.root.with_extension("data").join("Trash"));
    for n in 1..=2 {
        fs::create_dir_all(trash.join("info")).unwrap();
        fs::create_dir_all(trash.join(format!("files/{name}.{n}"))).unwrap();
        fs::write(trash.join(format!("files/{name}.{n}/f")), vec![7; 900 << 10]).unwrap();
        fs::write(trash.join(format!("info/{name}.{n}.trashinfo")), format!("[Trash Info]\nPath={}\nDeletionDate=2026-12-0{n}T10:07:33\n", s.root.join("some/more/folders").join(name).display())).unwrap();
    }
    for simple in [true, false] {
        let mut t = Screen { app: s.trash(), root: PathBuf::from("/nothing"), size: (80, 14) };
        t.app.show_simple(simple);
        s.app.show_simple(simple);
        t.press("e");
        let mut asked = 0;
        for (width, height) in (56..=140).step_by(4).flat_map(|w| [10, 12, 14, 30].map(|h| (w, h))) {
            let text = t.show(width, height);
            if !text.contains("  delete  ") {
                continue;
            }
            asked += 1;
            // Long names go on in the next line.
            let said: String = text.replace("900.0 KiB", "").chars().filter(|c| !c.is_whitespace() && *c != '"').collect();
            let shown = if text.contains("and 1 more") { 1 } else { 2 };
            assert_eq!((said.matches("take-two/").count(), said.matches("2026-12-0").count()), (shown, shown), "{width}x{height}\n{text}");
        }
        assert!(asked > 60, "{asked}");
    }
}

/// Something changed at the last moment, and something new had its place already.
#[test]
fn what_could_not_be_moved_back_is_said_and_can_be_undone() {
    if !common::sandboxed() {
        return;
    }
    let mut s = Screen::new("stuck", false);
    for simple in [true, false] {
        s.app.show_simple(simple);
        let Action::Trash(victims) = s.press("dt\n") else { panic!("nothing to move") };
        let (mut out, moved) = s.app.bins.take(&s.app.tree, &victims, &Default::default(), &mut |_, _| Answer::Skip);
        out.gone.clear();
        out.kept = vec![("big".into(), "changed since the scan, in the trash now".into())];
        out.kept_count = 3;
        s.app.trashed(&victims, out, moved.clone(), 0);
        let text = s.show(100, 24);
        assert!(["Not moved", "changed since the scan, in the trash now", "Moved big/ to the trash, 0 B freed"].iter().all(|w| text.contains(w)), "{text}");
        let small = s.show(44, 16);
        assert!(small.contains("changed since the scan, in the trash now"), "{small}");
        let low = s.show(44, 8);
        assert!(low.contains("and 2 more") && low.contains("Moved big/ to the trash"), "what became of it matters most: {low}");
        s.show(100, 24);
        s.press("\x1b");
        assert!(matches!(s.press("z"), Action::PutBack(m, _) if m == moved));
        moved[0].put_back().unwrap();
    }
}

/// Two of the same name in the trash, one of them shared: when each went is what tells them apart,
/// so there is no answer without it.
#[test]
fn the_question_shows_when_each_of_two_went() {
    if !common::sandboxed() {
        return;
    }
    let mut s = Screen::new("twins", false);
    let again = |s: &mut Screen| {
        s.app.rescanned(0, scan(&s.root, &Options::default(), &Progress::default()).unwrap(), Seen::default());
        s.key(KeyCode::Home);
        while s.app.tree.name(s.app.selected().unwrap()) != ".hidden" {
            s.press("j");
        }
        s.throw();
    };
    fs::hard_link(s.root.join(".hidden"), s.root.join("mid/kept")).unwrap();
    again(&mut s);
    fs::write(s.root.join(".hidden"), vec![7; 90 << 10]).unwrap();
    fs::File::open(s.root.join(".hidden")).unwrap().sync_all().unwrap();
    again(&mut s);
    let notes = s.root.with_extension("data").join("Trash/info");
    for (note, time) in notes.read_dir().unwrap().zip(["09:14:33", "13:05:33"]) {
        let text = format!("[Trash Info]\nPath={}\nDeletionDate=2026-12-01T{time}\n", s.root.join(".hidden").display());
        fs::write(note.unwrap().path(), text).unwrap();
    }
    for simple in [true, false] {
        s.app.show_simple(simple);
        let mut t = Screen { app: s.trash(), root: PathBuf::from("/nothing"), size: (100, 30) };
        t.press("*d");
        let mut asked = 0;
        for width in 24..=130 {
            let text = t.show(width, 30);
            if text.contains("  delete  ") {
                asked += 1;
                assert!(text.contains("2026-12-01 09:14") && text.contains("2026-12-01 13:05"), "{width}\n{text}");
            }
        }
        assert!(asked >= 90, "{asked}");
    }
}

#[test]
fn the_trash_says_what_was_where() {
    if !common::sandboxed() {
        return;
    }
    let mut s = Screen::new("shelf", false);
    s.press("jj");
    s.throw();
    let text = s.show(100, 24);
    assert!(text.contains("Moved .hidden to the trash, 0 B freed") && text.contains("z undo") && !s.names().contains(&".hidden".into()), "{text}");
    let small = s.show(40, 14);
    assert!(small.contains(" Trashed .hidden, 0 B freed   ") && small.contains("z undo"), "{small}");
    s.show(100, 24);
    s.press("j");
    assert!(!s.show(100, 24).contains("z undo"), "it is about the last thing that was done");
    fs::write(s.root.join(".hidden"), vec![7; 90 << 10]).unwrap();
    fs::File::open(s.root.join(".hidden")).unwrap().sync_all().unwrap();
    s.app.rescanned(0, scan(&s.root, &Options::default(), &Progress::default()).unwrap(), Seen::default());
    s.key(KeyCode::Home);
    s.press("jj");
    assert_eq!(s.app.tree.name(s.app.selected().unwrap()), "mid");
    s.press("k");
    s.throw();
    s.key(KeyCode::Home);
    s.throw();

    let folder = s.root.display().to_string();
    let files = s.root.with_extension("data").join("Trash/files");
    let date = |name: &str, date: &str| {
        let note = format!("[Trash Info]\nPath={}\nDeletionDate={date}\n", s.root.join(".hidden").display());
        fs::write(files.with_file_name(format!("info/{name}.trashinfo")), note).unwrap();
    };
    let twin = files.read_dir().unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).find(|n| n.starts_with(".hidden") && n != ".hidden").unwrap();
    for (simple, same_minute) in [(true, true), (true, false), (false, false), (false, true)] {
        date(".hidden", "2026-12-01T10:07:33");
        date(&twin, if same_minute { "2026-12-01T10:07:34" } else { "2026-12-01T10:08:33" });
        s.app.show_simple(simple);
        let mut t = Screen { app: s.trash(), root: PathBuf::from("/nothing"), size: (140, 30) };
        let text = t.show(140, 30);
        let rows: Vec<&str> = text.lines().filter(|l| l.contains(&folder)).collect();
        assert!(rows.len() == 3 && rows[0].contains(&format!("big/     {folder} ")) && rows[1].contains("92.0 KiB") && rows[2].contains("52.0 KiB"), "{text}");
        // The day has a column in the advanced view.
        let time = |row: &str| row.split(&format!(".hidden  {folder}  ")).nth(1).unwrap().trim_matches(['"', ' ']).to_owned();
        // With seconds if they went in the same minute.
        let length = if simple { 11 } else { 0 } + if same_minute { 8 } else { 5 };
        assert!(rows[1..].iter().all(|r| time(r).len() == length), "{text}");
        assert!(!rows[0].trim_matches(['"', ' ']).ends_with(|c: char| c.is_ascii_digit() && !folder.ends_with(c)), "only what looks the same needs its date");
        assert!(text.contains("Trash") && text.contains("z put back  d delete  e empty  Esc back   ? help"));

        // The way out of the trash is the last to go in a small window, and nothing is cut in two.
        for (width, keys) in [(80, "z put back  d delete  e empty  Esc back   ? help"), (48, "z put back  d delete  Esc back   ? help"), (40, "z put back  Esc back   ? help")] {
            let last = t.show(width, 16).lines().last().unwrap().trim_matches(['"', ' ']).to_owned();
            assert!(last.ends_with(keys) && ["", "On disk 744.0 KiB   7 items"].contains(&last[..last.len() - keys.len()].trim_end()), "{width}: {last}");
        }
        t.show(140, 30);

        // The question names where it was. Nothing in the trash goes there again, and the keys that
        // mean that elsewhere do nothing.
        t.press("d");
        let text = t.show(140, 30);
        assert!(text.contains("Delete big/ from the trash?") && text.contains(&format!("{folder}/big/")), "{text}");
        assert!(t.answer().ends_with(&["Frees  600.0 KiB".into(), "no       trash       delete".into()]));
        t.press("t");
        assert_eq!(t.chosen(), "no");
        assert!(t.press("l\n") == Action::None && t.chosen() == "trash");
        t.press("l");
        assert_eq!(t.chosen(), "delete");
        t.press("\x1b");
        assert!(matches!(t.press("e"), Action::None));
        assert!(t.show(140, 30).contains("Empty the trash, 3 items?"));
        assert!(matches!(t.press("y\n"), Action::Delete(v) if v.len() == 3));

        // Keys of the list that mean nothing here do nothing.
        let mut t = Screen { app: s.trash(), root: PathBuf::from("/nothing"), size: (140, 30) };
        // Without the lines about the disk: other tests change the free space.
        let below = |t: &mut Screen| t.show(140, 30).lines().skip(2).collect::<String>();
        let before = below(&mut t);
        for key in ["l", "\n", "/", "f", "D", "b"] {
            assert_eq!(t.press(key), Action::None);
            assert_eq!(below(&mut t), before, "{key:?}");
        }
        for (key, twice) in [("h", "\x1b"), ("q", "T")] {
            assert!(t.press(key) == Action::Back && t.press(twice) == Action::Back);
        }
        assert!(matches!(t.press("jz"), Action::PutBack(m, _) if m.len() == 1 && m[0].from == s.root.join(".hidden")));
        assert!(matches!(t.press("*z"), Action::PutBack(m, out) if m.len() == 3 && out == Outcome::default()));
        for (w, h) in [(1, 1), (24, 8), (30, 8), (39, 9), (40, 11), (60, 12), (84, 27), (100, 28), (250, 70)] {
            for keys in ["", "?", "\x1b", "i", "\x1b", "d", "\x1b", "*d", "\x1b"] {
                if !keys.is_empty() {
                    t.press(keys);
                }
                t.show(w, h);
            }
        }
    }
    // One without a note does not keep the others, and it is named in full.
    date(&twin, "2026-12-01T10:08:33");
    let mut t = Screen { app: s.trash(), root: PathBuf::from("/nothing"), size: (140, 30) };
    t.app.show_simple(true);
    let text = t.show(140, 30);
    assert!(text.lines().any(|l| l.trim_matches(['"', ' ']).ends_with("  2026-12-01 10:07")), "{text}");
    // Where not all of the list is on the screen, the last line says so.
    let more: Vec<PathBuf> = (0..9).map(|n| files.join(format!("more{n}"))).collect();
    more.iter().for_each(|f| fs::write(f, "x").unwrap());
    let mut t = Screen { app: s.trash(), root: PathBuf::from("/nothing"), size: (140, 30) };
    for simple in [true, false] {
        t.app.show_simple(simple);
        assert!(!t.show(60, 40).contains(" of 12"));
        for (w, h) in [(60, 12), (100, 12), (140, 12)] {
            assert!(t.show(w, h).contains("\" 1 of 12"), "{}", t.show(w, h));
            // With something marked, that is what the line begins with.
            t.press(" ");
            let last = t.show(w, h).lines().last().unwrap().to_owned();
            assert!(last.contains("1 marked") && (w < 100 || last.contains("2 of 12   z put back  d delete")), "{last}");
            t.press("k ");
            assert!(!t.show(w, h).contains("marked"), "{}", t.show(w, h));
            t.key(KeyCode::Home);
        }
    }
    more.iter().for_each(|f| fs::remove_file(f).unwrap());
    fs::write(files.join("unknown"), vec![7; 700 << 10]).unwrap();
    let mut t = Screen { app: s.trash(), root: PathBuf::from("/nothing"), size: (140, 30) };
    assert_eq!(t.press("z"), Action::None);
    let text = t.show(140, 30);
    assert!(text.contains(&format!(" {}/unknown  folder unknown", files.display())), "{text}");
    assert!(matches!(t.press("\n*z"), Action::PutBack(m, out) if m.len() == 3 && out.kept_count == 1));
    // `e` is about all of them, whatever is marked.
    t.press("\x1b");
    let mut t = Screen { app: s.trash(), root: PathBuf::from("/nothing"), size: (140, 30) };
    t.press(" e");
    assert!(t.show(140, 30).contains("Empty the trash, 4 items?"));
    t.press("\x1b");
    assert!(!t.show(140, 30).contains("marked"));
    // One that no delete touches does not keep the others there for ever.
    if common::subvolume(&files.join("sub")) {
        let mut t = Screen { app: s.trash(), root: PathBuf::from("/nothing"), size: (140, 30) };
        t.press("e");
        assert!(t.show(140, 30).contains("btrfs subvolume or dataset"));
        t.press("\nd");
        assert!(t.show(140, 30).contains("Delete 4 items from the trash?"), "{}", t.show(140, 30));
        fs::remove_dir(files.join("sub")).unwrap();
    }
    s.app.bins = Bins::new(None);
    let mut t = Screen { app: s.trash(), root: PathBuf::from("/nothing"), size: (100, 24) };
    assert!(t.show(100, 24).contains("Empty") && !t.show(100, 24).contains("free"));
    assert!(["z", "d", "e"].iter().all(|k| t.press(k) == Action::None && t.show(100, 24).contains("Empty")));
}
