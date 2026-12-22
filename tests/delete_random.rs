//! Deletes at random from folders that change at random, or moves to the trash, and compares every
//! single name on the disk before and after. Runs only in the sandbox.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};

use trdu::delete::{Answer, Base, Progress, Victim};
use trdu::scan::{Options, scan};
use trdu::trash::{self, Bins};
use trdu::tree::Tree;

struct Dice(u64);

impl Dice {
    fn roll(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n.max(1)
    }
    fn pick<'a, T>(&mut self, from: &'a [T]) -> Option<&'a T> {
        from.get(self.roll(from.len()))
    }
}

/// Every name below a folder with the file it stands for. Links are not followed.
fn names(of: &Path) -> BTreeMap<PathBuf, (u64, u64, bool)> {
    let mut found = BTreeMap::new();
    let mut open = vec![of.to_owned()];
    while let Some(dir) = open.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let path = e.unwrap().path();
            let m = fs::symlink_metadata(&path).unwrap();
            found.insert(path.clone(), (m.dev(), m.ino(), m.is_dir()));
            if m.is_dir() {
                open.push(path);
            }
        }
    }
    found
}

/// Fills a folder with files, folders, hard links and symlinks that lead out of it.
fn fill(root: &Path, outside: &Path, d: &mut Dice) {
    let mut dirs = vec![root.to_owned()];
    let mut files: Vec<PathBuf> = Vec::new();
    for n in 0..10 + d.roll(30) {
        let path = d.pick(&dirs).unwrap().join(format!("n{n}"));
        match d.roll(8) {
            0..3 => {
                fs::create_dir(&path).unwrap();
                dirs.push(path);
            }
            3 if !files.is_empty() => fs::hard_link(d.pick(&files).unwrap(), &path).unwrap(),
            4 => symlink(outside, &path).unwrap(),
            _ => {
                fs::write(&path, format!("{n}")).unwrap();
                files.push(path);
            }
        }
    }
}

/// btrfs counts a small file twice for a moment while it writes it out. Two scans can only be
/// compared if that is over.
fn write_out(folder: &Path) {
    unsafe { libc::syncfs(fs::File::open(folder).unwrap().as_raw_fd()) };
}

/// Changes one thing, as another program could between the scan and the delete.
fn change(root: &Path, outside: &Path, spare: &Path, n: usize, d: &mut Dice) {
    let all = names(root);
    let dirs: Vec<&PathBuf> = all.iter().filter(|(_, m)| m.2).map(|(p, _)| p).collect();
    let files: Vec<&PathBuf> = all.iter().filter(|(_, m)| !m.2).map(|(p, _)| p).collect();
    let any: Vec<&PathBuf> = all.keys().collect();
    let new = spare.join(format!("new{n}"));
    let old = spare.join(format!("old{n}"));
    match (d.roll(9), d.pick(&dirs), d.pick(&files), d.pick(&any)) {
        (0, Some(dir), ..) => fs::write(dir.join(format!("later{n}")), "later").unwrap(),
        (1, _, Some(file), _) => {
            fs::write(&new, "other").unwrap();
            fs::rename(&new, file).unwrap();
        }
        (2, _, Some(file), _) => {
            fs::rename(file, &old).unwrap();
            fs::create_dir(file).unwrap();
            fs::write(file.join("precious"), "x").unwrap();
        }
        (3, Some(dir), ..) => {
            fs::rename(dir, &old).unwrap();
            symlink(outside, dir).unwrap();
        }
        // The same names again, in a new folder with new files.
        (4, Some(dir), ..) => {
            fs::rename(dir, &old).unwrap();
            fs::create_dir(dir).unwrap();
            for e in fs::read_dir(&old).unwrap() {
                fs::write(dir.join(e.unwrap().file_name()), "twin").unwrap();
            }
        }
        (5, _, _, Some(any)) => fs::rename(any, any.with_file_name(format!("moved{n}"))).unwrap(),
        (6, _, Some(file), _) => fs::remove_file(file).unwrap(),
        (7, _, Some(file), _) if !file.is_symlink() => fs::write(file, "longer than it was").unwrap(),
        (8, ..) if outside.is_dir() && d.roll(4) == 0 => {
            fs::rename(root, &old).unwrap();
            if d.roll(2) == 0 { symlink(outside, root).unwrap() } else { fs::rename(outside, root).unwrap() }
        }
        _ => {}
    }
}

fn ask(tree: &Tree, d: &mut Dice) -> Vec<Victim> {
    let mut all = Vec::new();
    for dir in 0..tree.dirs.len() as u32 {
        all.extend(tree.children(dir).map(|(i, _)| i));
    }
    let mut marks: Vec<_> = (0..1 + d.roll(4)).filter_map(|_| d.pick(&all).copied()).collect();
    marks.sort_unstable();
    marks.dedup();
    let base = Base::new(tree);
    let victim = |item| {
        let path = tree.path(item);
        Some(Victim { item, identity: base.identify(tree, item, &path).ok()?, path })
    };
    tree.outermost(&marks).into_iter().filter_map(victim).collect()
}

/// 600 rounds in four parts that run at once.
#[test]
fn only_what_was_scanned_and_confirmed_goes_1() {
    rounds(1..151);
}
#[test]
fn only_what_was_scanned_and_confirmed_goes_2() {
    rounds(151..301);
}
#[test]
fn only_what_was_scanned_and_confirmed_goes_3() {
    rounds(301..451);
}
#[test]
fn only_what_was_scanned_and_confirmed_goes_4() {
    rounds(451..601);
}

fn rounds(numbers: std::ops::Range<u64>) {
    let Some(place) = common::place_to_delete(&format!("random-{}", numbers.start)) else { return };
    let options = Options { threads: 2, ..Options::default() };
    let (mut went, mut untouched) = (0, 0);
    for round in numbers {
        let d = &mut Dice(round.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let top = place.join(round.to_string());
        let (root, outside, spare) = (top.join("scan"), top.join("outside"), top.join("spare"));
        for dir in [&root, &outside, &spare] {
            fs::create_dir_all(dir).unwrap();
        }
        fill(&outside, &spare, d);
        fill(&root, &outside, d);
        if round % 3 == 0 {
            write_out(&root);
        }

        let mut tree = scan(&root, &options, &Default::default()).unwrap();
        let (scanned, everything) = (names(&root), names(&top));
        let changes = if round % 3 == 0 { 0 } else { 1 + d.roll(4) };
        let early = d.roll(changes + 1);
        (0..early).for_each(|n| if root.is_dir() && !root.is_symlink() { change(&root, &outside, &spare, n, d) });
        let victims = ask(&tree, d);
        (early..changes).for_each(|n| if root.is_dir() && !root.is_symlink() { change(&root, &outside, &spare, n, d) });

        let before = names(&top);
        let out = Base::new(&tree).remove(&tree, &victims, &Progress::default(), &mut |_, _| Answer::Skip);
        let after = names(&top);

        assert!(after.iter().all(|(p, m)| before.get(p) == Some(m)), "round {round}: something new appeared");
        let confirmed = |p: &Path| victims.iter().any(|v| p.starts_with(root.join(&v.path)));
        for (path, now) in before.iter().filter(|(p, _)| !after.contains_key(*p)) {
            assert!(confirmed(path), "round {round}: {path:?} was not confirmed");
            assert_eq!(scanned.get(path), Some(now), "round {round}: {path:?} is not what was scanned");
            went += 1;
        }
        // And everything goes that is as it was, in folders that are as they were.
        let same = |p: &Path| p.ancestors().take_while(|a| *a != root).all(|a| scanned.contains_key(a) && scanned.get(a) == before.get(a));
        // A file with a name that was not confirmed was said to stay, so a name of it is left.
        let of = |all: &dyn Fn(&Path) -> bool, id: &(u64, u64, bool)| everything.iter().filter(|(p, m)| *m == id && all(p)).count();
        let said_to_stay = |m: &(u64, u64, bool)| !m.2 && of(&|p| p.starts_with(&root) && confirmed(p), m) > 0 && of(&|_| true, m) > of(&|p| p.starts_with(&root) && confirmed(p), m);
        for m in before.values().filter(|m| said_to_stay(m)) {
            assert!(after.values().any(|a| a == m), "round {round}: the last name of {m:?} went");
        }
        let own_root = fs::symlink_metadata(&root).is_ok_and(|m| (m.dev(), m.ino()) == tree.identity_of_root());
        for (path, m) in before.iter().filter(|(p, m)| own_root && p.starts_with(&root) && confirmed(p) && !m.2 && same(p) && !said_to_stay(m)) {
            assert!(!after.contains_key(path), "round {round}: {path:?} {m:?} should be gone: {out:?}");
        }
        if changes == 0 {
            assert!(out.kept_count == 0 && out.missing.is_empty() && out.gone.len() == victims.len(), "round {round}: {out:?}");
            let seen = trdu::look::after_change(&tree, &out.gone, &[], 2);
            tree.update(&out.gone, Vec::new(), seen);
            let fresh = scan(&root, &options, &Default::default()).unwrap();
            assert_eq!((tree.total().items, tree.total().frees), (fresh.total().items, fresh.total().frees), "round {round}");
            untouched += 1;
        }
        fs::remove_dir_all(&top).unwrap();
    }
    assert!(went > 200 && untouched == 50, "{went} names went, {untouched} rounds without changes");
    fs::remove_dir_all(place).unwrap();
}

/// 300 rounds in two parts.
#[test]
fn what_goes_to_the_trash_is_whole_and_comes_back_1() {
    moves(1001..1151);
}
#[test]
fn what_goes_to_the_trash_is_whole_and_comes_back_2() {
    moves(1151..1301);
}

fn moves(numbers: std::ops::Range<u64>) {
    let Some(place) = common::place_to_delete(&format!("random-{}", numbers.start)) else { return };
    let options = Options { threads: 2, ..Options::default() };
    let (mut went, mut stayed, mut untouched) = (0, 0, 0);
    for round in numbers {
        let d = &mut Dice(round.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let top = place.join(round.to_string());
        let (root, outside, spare) = (top.join("scan"), top.join("outside"), top.join("spare"));
        for dir in [&root, &outside, &spare] {
            fs::create_dir_all(dir).unwrap();
        }
        fill(&outside, &spare, d);
        fill(&root, &outside, d);
        // If something takes the place of this folder, the trash is at the top of the mount.
        let data = if round % 2 == 0 { top.join("data") } else { root.join("home/data") };
        fs::create_dir_all(data.parent().unwrap()).unwrap();
        let bins = Bins::new(Some(data.clone()));
        write_out(&root);

        let mut tree = scan(&root, &options, &Default::default()).unwrap();
        let scanned = names(&root);
        let changes = if round % 3 == 0 { 0 } else { 1 + d.roll(4) };
        let early = d.roll(changes + 1);
        (0..early).for_each(|n| if root.is_dir() && !root.is_symlink() { change(&root, &outside, &spare, n, d) });
        let victims = ask(&tree, d);
        (early..changes).for_each(|n| if root.is_dir() && !root.is_symlink() { change(&root, &outside, &spare, n, d) });

        let before = names(&top);
        let (out, moved) = bins.take(&tree, &victims, &Progress::default(), &mut |_, _| Answer::Skip);
        let after = names(&top);

        assert_eq!(out.gone.len(), moved.len(), "round {round}");
        for m in &moved {
            assert!(victims.iter().any(|v| root.join(&v.path) == m.from), "round {round}: {m:?} was not confirmed");
        }
        let now = |p: &Path| moved.iter().find_map(|m| Some((m.path(), p.strip_prefix(&m.from).ok()?.to_owned()))).map_or(p.to_owned(), |(at, rest)| at.iter().chain(rest.iter()).collect());
        for (path, m) in &before {
            let there = fs::symlink_metadata(now(path)).ok().map(|m| (m.dev(), m.ino(), m.is_dir()));
            assert_eq!(there.as_ref(), Some(m), "round {round}: {path:?} is lost: {out:?}");
            if now(path) != *path {
                assert_eq!(scanned.get(path), Some(m), "round {round}: {path:?} is not what was scanned");
            }
        }
        // A note for each, and what the trash is made of.
        assert!(after.len() <= before.len() + moved.len() + 5, "round {round}: something new appeared");
        let own_root = fs::symlink_metadata(&root).is_ok_and(|m| (m.dev(), m.ino()) == tree.identity_of_root());
        let same = |p: &Path| scanned.get(p) == before.get(p);
        for v in &victims {
            let at = root.join(&v.path);
            let whole = before.keys().filter(|p| p.starts_with(&at)).all(|p| same(p)) && at.ancestors().take_while(|a| *a != root).all(same);
            let holds_trash = data.starts_with(&at);
            assert_eq!(moved.iter().any(|m| m.from == at), own_root && whole && !holds_trash, "round {round}: {at:?} {out:?}");
        }
        went += moved.len();
        stayed += out.kept_count;
        if changes == 0 {
            let paths: Vec<PathBuf> = moved.iter().flat_map(|m| [m.from.clone(), m.path(), m.note()]).collect();
            let mut update = |when: &str| {
                let (gone, new) = trash::changes(&tree, &paths, &options, &Default::default());
                let seen = trdu::look::after_change(&tree, &gone, &new, 2);
                tree.update(&gone, new, seen);
                let fresh = scan(&root, &options, &Default::default()).unwrap();
                assert_eq!((tree.total().items, tree.total().disk, tree.total().frees), (fresh.total().items, fresh.total().disk, fresh.total().frees), "round {round}, {when}");
            };
            update("there");
            moved.iter().rev().for_each(|m| m.put_back().unwrap());
            update("and back");
            untouched += 1;
        } else {
            moved.iter().rev().for_each(|m| m.put_back().unwrap());
        }
        let mut back = names(&top);
        back.retain(|p, _| before.contains_key(p) || !data.starts_with(p) && !p.starts_with(&data));
        assert_eq!(back, before, "round {round}: not as it was");
        fs::remove_dir_all(&top).unwrap();
    }
    assert!(went > 100 && stayed > 10 && untouched == 50, "{went} went, {stayed} stayed, {untouched} rounds without changes");
    fs::remove_dir_all(place).unwrap();
}
