//! Saved scans: written and read again, exchanged with ncdu, damaged, and compared.

mod common;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use trdu::saved::{self, Since};
use trdu::scan::{Options, Progress, scan};
use trdu::tree::{ROOT, Tree, flag};
use trdu::ui::{Action, App};

fn put(path: &Path, kib: usize) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![b'x'; kib << 10]).unwrap();
    fs::File::open(path).unwrap().sync_all().unwrap();
}

/// Hard links, one with a name outside, copies that share data, and names of all kinds.
fn sample(name: &str) -> PathBuf {
    let all = common::place(name);
    let root = all.join("scanned");
    put(&root.join("big/a.log"), 300);
    put(&root.join("big/deep/er/b"), 200);
    put(&root.join("mid/c"), 100);
    put(&root.join("tiny"), 0);
    common::reflink(&root.join("big/a.log"), &root.join("mid/copy"));
    common::reflink(&root.join("mid/c"), &all.join("outside"));
    fs::hard_link(root.join("big/deep/er/b"), root.join("mid/link")).unwrap();
    put(&root.join("half"), 50);
    fs::hard_link(root.join("half"), all.join("half")).unwrap();
    std::os::unix::fs::symlink("nowhere", root.join("arrow")).unwrap();
    fs::create_dir(root.join("empty")).unwrap();
    for odd in [&b"a \"quoted\" \\ name"[..], b"line\nbreak\ttab\x01\x7f", b"no utf-8 \xff\xfe", "höhe 漢字 🙂".as_bytes(), b"]},{["] {
        put(&root.join("odd").join(OsStr::from_bytes(odd)), 5);
    }
    root
}

fn scanned(root: &Path) -> Tree {
    scan(root, &Options { threads: 4, ..Options::default() }, &Progress::default()).unwrap()
}

/// All that is shown of each item, by its path.
fn all(tree: &Tree) -> BTreeMap<PathBuf, String> {
    let mut dirs = vec![ROOT];
    let mut out = BTreeMap::from([(PathBuf::new(), format!("{:?}", tree.total()))]);
    while let Some(dir) = dirs.pop() {
        for (i, e) in tree.children(dir) {
            let below = if e.is_dir() { format!("{:?}", tree.dirs[e.dir as usize].totals) } else { String::new() };
            // For what is hidden in the inode the sign is of no use to anybody.
            let said = (tree.disk(e), tree.apparent(e), tree.frees(i), tree.at_most(i), e.mtime, e.flags & !flag::REPLACED);
            out.insert(tree.path(i), format!("{said:?} {below}"));
            if e.is_dir() {
                dirs.push(e.dir);
            }
        }
    }
    out
}

fn json(tree: &Tree) -> Vec<u8> {
    let mut out = Vec::new();
    saved::write(tree, &mut out).unwrap();
    out
}

#[test]
fn what_was_saved_comes_back() {
    let tree = scanned(&sample("saved-again"));
    let again = saved::read(&json(&tree)).unwrap();
    assert_eq!(again.root, tree.root);
    let (before, after) = (all(&tree), all(&again));
    assert!(before.len() > 15);
    for (path, said) in &before {
        assert_eq!(after.get(path), Some(said), "{path:?}");
    }
    assert_eq!(before.len(), after.len());
    // And once more, from the one that was read.
    assert_eq!(all(&saved::read(&json(&again)).unwrap()), before);
}

fn ncdu(args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    let mut c = Command::new("ncdu").args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let mut to = c.stdin.take().unwrap();
    let input = input.to_owned();
    let writer = std::thread::spawn(move || to.write_all(&input));
    let out = c.wait_with_output().unwrap();
    let _ = writer.join();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    Some(out.stdout)
}

/// Sizes by path, as ncdu has them too: without what only trdu knows.
fn sizes(tree: &Tree) -> BTreeMap<PathBuf, (u64, u64, bool)> {
    let mut dirs = vec![ROOT];
    let mut out = BTreeMap::new();
    while let Some(dir) = dirs.pop() {
        for (i, e) in tree.children(dir) {
            match e.is_dir() {
                true => dirs.push(e.dir),
                false => _ = out.insert(tree.path(i), (e.disk, e.apparent, e.has(flag::HARD_LINK))),
            }
        }
    }
    out
}

#[test]
fn ncdu_opens_it_and_the_other_way_round() {
    let root = sample("saved-ncdu");
    let tree = scanned(&root);
    let Some(back) = ncdu(&["-f", "-", "-o", "-"], &json(&tree)) else {
        assert!(std::env::var_os("TRDU_TEST_ALL").is_none(), "ncdu is not installed");
        return;
    };
    assert_eq!(sizes(&saved::read(&back).unwrap()), sizes(&tree));

    for extended in [&["-0", "-o", "-"][..], &["-0", "-e", "-o", "-"]] {
        let own = ncdu(&[extended, &[root.to_str().unwrap()]].concat(), b"").unwrap();
        let theirs = saved::read(&own).unwrap();
        let (theirs, ours) = (sizes(&theirs), sizes(&tree));
        assert_eq!(theirs.keys().collect::<Vec<_>>(), ours.keys().collect::<Vec<_>>());
        assert!(theirs.iter().all(|(path, t)| t.1 == ours[path].1 && t.2 == ours[path].2));
    }
}

/// A file that was cut off, or changed anywhere, is refused or read. It crashes nothing.
#[test]
fn a_damaged_file_is_no_crash() {
    let whole = json(&scanned(&sample("saved-damaged")));
    let end = whole.trim_ascii_end().len();
    for n in 0..end {
        assert!(saved::read(&whole[..n]).is_err(), "cut at {n}");
    }
    let draw = |tree: Tree| {
        let mut app = App::of_saved(tree);
        for simple in [true, false] {
            app.show_simple(simple);
            Terminal::new(TestBackend::new(150, 20)).unwrap().draw(|f| app.draw(f)).unwrap();
        }
    };
    let mut read = 0;
    for at in 0..end {
        for with in *b"0\"[]{},:\\9x\0" {
            let mut other = whole.clone();
            other[at] = with;
            if let Ok(tree) = saved::read(&other) {
                read += 1;
                // Each takes a while.
                if read % 40 == 0 {
                    draw(tree);
                }
            }
        }
    }
    assert!(read > 1000, "{read}");

    let deep = 200_000;
    let mut nested = br#"[1,2,{},[{"name":"/x"}"#.to_vec();
    (0..deep).for_each(|_| nested.extend_from_slice(br#",[{"name":"d","dsize":4096}"#));
    nested.extend(std::iter::repeat_n(b']', deep + 2));
    let tree = saved::read(&nested).unwrap();
    assert_eq!(tree.total().disk, deep as u64 * 4096);
    let mut skipped = br#"[1,2,{"a":"#.to_vec();
    skipped.extend(std::iter::repeat_n(b'[', deep));
    assert!(saved::read(&skipped).is_err());
    for (bad, why) in [
        (&br#"[2,0,{},[{"name":"/x"}]]"#[..], "newer format"),
        (br#"[1,2,{},[{"name":"/x"},{"name":"a/b"}]]"#, "no file can have"),
        (br#"[1,2,{},[{"name":"/x"},{"name":"a","dsize":99999999999999999999}]]"#, "damaged"),
        (b"\xbfncduEX1", "binary format"),
        (b"\x28\xb5\x2f\xfd", "zstd"),
        (b"hello", "not a saved scan"),
        (br#"[1,2,{},[{"name":"/x"}]] and more"#, "damaged"),
        (br#"[1,2,{},[{"name":"/x"},{"name":"a","dsize":9000000000000000000},{"name":"b","dsize":9000000000000000000}]]"#, "no disk has"),
    ] {
        let said = saved::read(bad).err().unwrap().to_string();
        assert!(said.contains(why), "{said}");
    }
}

#[test]
fn an_old_file_stays_until_the_new_one_is_whole() {
    let root = sample("saved-file");
    let tree = scanned(&root);
    let folder = root.with_file_name("files");
    fs::create_dir(&folder).unwrap();
    let (file, link) = (folder.join("scan.json"), folder.join("link"));
    fs::write(&file, "old").unwrap();
    std::os::unix::fs::symlink(&file, &link).unwrap();
    saved::save(&tree, &link).unwrap();
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(all(&saved::load(&file).unwrap()), all(&tree));
    assert_eq!(folder.read_dir().unwrap().count(), 2, "nothing is left over");
    assert!(saved::save(&tree, &folder.join("no/where")).is_err());
    assert!(saved::save(&tree, &folder).is_err());
    saved::save(&tree, Path::new("/dev/null")).unwrap();
}

fn show(app: &mut App, width: u16) -> String {
    let mut t = Terminal::new(TestBackend::new(width, 24)).unwrap();
    t.draw(|f| app.draw(f)).unwrap();
    t.backend().to_string()
}

fn press(app: &mut App, keys: &str) -> Action {
    keys.chars().map(|c| app.key(KeyEvent::from(KeyCode::Char(c)))).last().unwrap()
}

/// What grew most is first, in both views and in every folder. What is gone is in the sum.
#[test]
fn what_grew_is_first() {
    let root = common::place("saved-since").join("scanned");
    for (file, kib) in [("big/same", 900), ("logs/old/a", 40), ("logs/gone", 80), ("less", 200)] {
        put(&root.join(file), kib);
    }
    let old = json(&scanned(&root));
    put(&root.join("logs/old/a"), 340);
    put(&root.join("new/x"), 100);
    put(&root.join("less"), 60);
    fs::remove_file(root.join("logs/gone")).unwrap();
    let now = scanned(&root);
    let since = |root: &Path| Since::new(saved::read(&old).unwrap(), root);

    let (by, sum) = since(&root).unwrap().grown(&now, ROOT);
    let by: BTreeMap<_, _> = by.into_iter().map(|(i, by)| (now.name(i).to_str().unwrap().to_owned(), by >> 10)).collect();
    assert_eq!((by["big"], by["logs"], by["less"]), (0, 220, -140));
    assert!(by["new"] >= 100, "with its folder");
    assert_eq!(sum >> 10, by.values().sum::<i64>());

    let mut app = App::new(now, false);
    app.compare(since(&root).unwrap());
    let first = |app: &App| app.tree.name(app.selected().unwrap()).to_str().unwrap().to_owned();
    for simple in [true, false] {
        app.show_simple(simple);
        app.key(KeyEvent::from(KeyCode::Home));
        assert_eq!(first(&app), "logs", "{simple}");
        let text = show(&mut app, 120);
        assert!(["+220.0 KiB", "-140.0 KiB", "scanned  "].iter().all(|w| text.contains(w)), "{text}");
        let row = text.lines().find(|l| l.contains(" big/")).unwrap();
        assert!(!row.contains('+') && !row.contains("KiB  -"), "{row}");
        press(&mut app, "l");
        assert_eq!(first(&app), "old");
        assert!(show(&mut app, 120).contains("+300.0 KiB"));
        press(&mut app, "h");
    }
    // The question is about what a delete frees.
    app.show_simple(true);
    app.key(KeyEvent::from(KeyCode::Home));
    let Action::Look(victims) = press(&mut app, "d") else { panic!("nothing to ask") };
    assert_eq!(victims.len(), 1);

    // A folder below the one that was saved, one beside it, and one that was not there.
    let logs = scanned(&root.join("logs"));
    assert_eq!(since(&logs.root).unwrap().grown(&logs, ROOT).1 >> 10, 220);
    assert!(since(root.parent().unwrap()).err().unwrap().to_string().contains("a scan of"));
    assert!(since(&root.join("new")).err().unwrap().to_string().contains("was not there"));
}

/// Nothing on the disk belongs to a scan that was saved, so nothing is done with it.
#[test]
fn a_saved_scan_is_only_looked_at() {
    let root = sample("saved-look");
    let mut app = App::of_saved(saved::read(&json(&scanned(&root))).unwrap());
    for simple in [true, false] {
        app.show_simple(simple);
        let text = show(&mut app, 160);
        assert!(text.contains("big/") && !text.contains("iB free"), "{text}");
        for key in "dzTrbD *".chars() {
            assert!(matches!(press(&mut app, &key.to_string()), Action::None), "{key}");
            assert!(show(&mut app, 160).contains("Saved scan"), "{key}");
        }
        press(&mut app, "l");
        press(&mut app, "h");
    }
    assert!(!app.wants_about());
}

/// A sparse file can seem larger than any disk.
#[test]
fn huge_sparse_files_can_be_saved() {
    let root = common::place("saved-sparse").join("scanned");
    fs::create_dir(&root).unwrap();
    for n in 0..12 {
        // Not every filesystem has room for such a number.
        if fs::File::create(root.join(n.to_string())).unwrap().set_len(1 << 60).is_err() {
            return;
        }
    }
    put(&root.join("real"), 100);
    let tree = scanned(&root);
    let again = saved::read(&json(&tree)).unwrap();
    assert_eq!(again.total().disk, tree.total().disk);
    let mut app = App::of_saved(again);
    press(&mut app, "a");
    assert!(show(&mut app, 220).contains("real"));
}

/// Mounts and what a pattern left out, as ncdu saves them.
#[test]
fn what_ncdu_left_out_is_named() {
    let file = br#"[1,2,{},[{"name":"/x"},[{"name":"mnt","excluded":"otherfs"}],[{"name":"skip","excluded":"pattern"}],{"name":"f","dsize":4096}]]"#;
    let mut tree = saved::read(file).unwrap();
    for _ in 0..2 {
        let text = show(&mut App::of_saved(saved::read(&json(&tree)).unwrap()), 100);
        let mut app = App::of_saved(tree);
        app.show_simple(true);
        let simple = show(&mut app, 100);
        let row = |name: &str| simple.lines().find(|l| l.contains(name)).unwrap().to_owned();
        assert!(row(" mnt").contains("other mount") && row(" skip").contains("excluded") && !text.is_empty(), "{simple}");
        tree = saved::read(&json(&app.tree)).unwrap();
    }
}

#[test]
fn saving_keeps_rights_and_links() {
    use std::os::unix::fs::PermissionsExt;
    let root = sample("saved-rights");
    let tree = scanned(&root);
    let file = root.with_file_name("scan.json");
    saved::save(&tree, &file).unwrap();
    for mode in [0o600, 0o640] {
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
        saved::save(&tree, &file).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, mode);
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(saved::save(&tree, &file).is_err(), "it is not to be written");
    let link = root.with_file_name("link");
    std::os::unix::fs::symlink(root.with_file_name("not-mounted/scan.json"), &link).unwrap();
    assert!(saved::save(&tree, &link).unwrap_err().to_string().contains("leads nowhere"));
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
}

/// What is on this disk now has nothing to do with it.
#[test]
fn a_saved_scan_does_not_ask_the_disk() {
    let root = sample("saved-disk");
    let mut app = App::of_saved(saved::read(&json(&scanned(&root))).unwrap());
    for simple in [true, false] {
        app.show_simple(simple);
        while app.tree.name(app.selected().unwrap()) != "arrow" {
            app.key(KeyEvent::from(KeyCode::Down));
        }
        let text = show(&mut app, 220);
        assert!(text.contains("symlink, socket") && !text.contains("nowhere"), "{text}");
        app.key(KeyEvent::from(KeyCode::Home));
    }
}

/// The long list has no growth, so it is by size, also with a file that frees nothing.
#[test]
fn the_list_of_all_files_is_by_size_when_comparing() {
    let root = common::place("saved-flat").join("scanned");
    for (name, kib) in [("large", 900), ("d/middle", 500), ("small", 100)] {
        put(&root.join(name), kib);
    }
    fs::hard_link(root.join("large"), root.with_file_name("outside")).unwrap();
    let old = json(&scanned(&root));
    let mut app = App::new(scanned(&root), true);
    app.compare(Since::new(saved::read(&old).unwrap(), &root).unwrap());
    app.show_simple(true);
    let text = show(&mut app, 120);
    assert!(text.contains("frees 0 B"), "nothing grew, so there is room for that: {text}");
    app.show_simple(false);
    press(&mut app, "f");
    let text = show(&mut app, 120);
    let at = |name: &str| text.rfind(name).unwrap_or_else(|| panic!("{text}"));
    assert!(at(" large") < at("middle") && at("middle") < at(" small"), "{text}");
}

fn trdu(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_trdu")).args(args).stdin(Stdio::null()).output().unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
}

/// One command shows what grew and saves the scan for the next time.
#[test]
fn the_same_file_is_compared_with_and_saved() {
    let root = sample("saved-weekly");
    let (file, folder) = (root.with_file_name("week.json"), root.to_str().unwrap());
    let file = file.to_str().unwrap();
    assert_eq!(trdu(&["-o", file, folder]), (true, String::new(), String::new()));
    put(&root.join("new"), 300);
    let (done, said, _) = trdu(&["--since", file, "-o", file, folder]);
    assert!(done && said.contains("+300.0 KiB since then"), "{said}");
    let (_, said, _) = trdu(&["--since", file, folder]);
    assert!(said.contains("0 B since then"), "{said}");

    let out = Command::new(env!("CARGO_BIN_EXE_trdu")).args(["-o", "-", folder]).output().unwrap();
    assert_eq!(all(&saved::read(&out.stdout).unwrap()), all(&scanned(&root)));
    assert!(!trdu(&["-o", "-", "--since", file, folder]).0);
    let (done, _, error) = trdu(&["-f", "bad\x1b]0;title\x07"]);
    assert!(!done && !error.contains('\x1b'), "{error:?}");
}
