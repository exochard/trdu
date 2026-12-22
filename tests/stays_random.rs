//! Copies, links and overwrites at random, before the question about a delete and after it.
//! Every block of 4 KiB has a number of its own, so what is left can be told by reading it.
//! No file has one block only: btrfs keeps those in its tables when compressed, and copies them.
//! Runs only in the sandbox.

mod common;

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

use trdu::delete::{Answer, Base, Progress, Victim};
use trdu::look;
use trdu::scan::{Options, scan};
use trdu::tree::Item;

const BLOCK: u64 = 4096;

struct World {
    top: PathBuf,
    dice: u64,
    /// The number of the next new block.
    next: u64,
    names: u32,
    /// Files that some program has open.
    open: Vec<File>,
}

impl World {
    fn roll(&mut self, n: usize) -> usize {
        self.dice ^= self.dice << 13;
        self.dice ^= self.dice >> 7;
        self.dice ^= self.dice << 17;
        (self.dice >> 16) as usize % n.max(1)
    }
    fn files(&self) -> Vec<PathBuf> {
        let folders = ["scan/a", "scan/b", "scan/c", "outside"].map(|d| self.top.join(d));
        let mut all: Vec<PathBuf> = folders.iter().filter_map(|d| fs::read_dir(d).ok()).flatten().map(|e| e.unwrap().path()).collect();
        all.sort();
        all
    }
    fn pick(&mut self) -> Option<PathBuf> {
        let all = self.files();
        (!all.is_empty()).then(|| all[self.roll(all.len())].clone())
    }
    fn place(&mut self) -> PathBuf {
        let folder = ["scan/a", "scan/b", "scan/c", "outside"][self.roll(4)];
        self.names += 1;
        self.top.join(folder).join(self.names.to_string())
    }
    fn write(&mut self, f: &File, from: usize, blocks: usize) {
        for n in from..from + blocks {
            self.next += 1;
            let data: Vec<u8> = self.next.to_le_bytes().iter().copied().cycle().take(BLOCK as usize).collect();
            f.write_all_at(&data, n as u64 * BLOCK).unwrap();
        }
        // Not always on the disk by the time somebody looks.
        if self.roll(2) == 0 {
            f.sync_all().unwrap();
        }
    }
    /// One thing that any other program could do.
    fn change(&mut self) {
        let new = self.place();
        let (Some(old), what) = (self.pick(), self.roll(11)) else {
            let blocks = 2 + self.roll(11);
            return self.write(&File::create(&new).unwrap(), 0, blocks);
        };
        let blocks = (fs::metadata(&old).unwrap().len() / BLOCK) as usize;
        match what {
            0 | 1 => {
                let blocks = 2 + self.roll(11);
                self.write(&File::create(&new).unwrap(), 0, blocks);
            }
            2..=4 => clone(&File::open(&old).unwrap(), &File::create(&new).unwrap(), 0, 0, 0),
            5 => fs::hard_link(&old, &new).unwrap(),
            6 | 7 => {
                let from = self.roll(blocks);
                let count = 1 + self.roll(blocks - from);
                self.write(&File::options().write(true).open(&old).unwrap(), from, count);
            }
            8 => fs::remove_file(&old).unwrap(),
            9 => fs::rename(&old, &new).unwrap(),
            _ => {
                // A part of one file is shared with another place, as programs that look for
                // equal data do.
                let to = self.pick().unwrap();
                let from = self.roll(blocks);
                let count = 1 + self.roll(blocks - from);
                let at = self.roll(4);
                if to != old && fs::metadata(&to).unwrap().len() / BLOCK > at as u64 {
                    clone(&File::open(&old).unwrap(), &File::options().write(true).open(&to).unwrap(), from as u64, count as u64, at as u64);
                }
            }
        }
        if self.roll(12) == 0 && let Some(f) = self.pick() {
            self.open.push(File::open(f).unwrap());
        }
    }
}

/// `count` 0 is the whole file.
fn clone(from: &File, to: &File, start: u64, count: u64, at: u64) {
    let range = libc::file_clone_range { src_fd: from.as_raw_fd() as i64, src_offset: start * BLOCK, src_length: count * BLOCK, dest_offset: at * BLOCK };
    let done = unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONERANGE as _, &range) };
    // The same file under another name can overlap itself.
    assert!(done == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL), "{}", io::Error::last_os_error());
}

fn blocks_in(f: &File) -> BTreeSet<u64> {
    let mut block = [0; 8];
    (0..f.metadata().unwrap().len() / BLOCK).map(|n| {
        f.read_exact_at(&mut block, n * BLOCK).unwrap();
        u64::from_le_bytes(block)
    }).collect()
}

fn blocks<'a>(files: impl IntoIterator<Item = &'a PathBuf>) -> BTreeSet<u64> {
    files.into_iter().flat_map(|p| blocks_in(&File::open(p).unwrap())).collect()
}

#[test]
fn what_was_said_to_stay_stays_1() {
    rounds(1..101);
}
#[test]
fn what_was_said_to_stay_stays_2() {
    rounds(101..201);
}
#[test]
fn what_was_said_to_stay_stays_3() {
    rounds(201..301);
}
#[test]
fn what_was_said_to_stay_stays_4() {
    rounds(301..401);
}

fn rounds(numbers: std::ops::Range<u64>) {
    // More of them, on request.
    let times = std::env::var("TRDU_ROUNDS").map_or(1, |t| t.parse().unwrap());
    (0..times).for_each(|n| some_rounds(numbers.start + n * 400..numbers.end + n * 400));
}

fn some_rounds(numbers: std::ops::Range<u64>) {
    let Some(place) = common::place_to_delete(&format!("stays-random-{}", numbers.start)) else { return };
    let (mut refused, mut shared, mut exact, mut vague) = (0, 0, 0, 0);
    let first = numbers.start;
    for round in numbers {
        let mut w = World { top: place.join(round.to_string()), dice: round.wrapping_mul(0x9E37_79B9_7F4A_7C15), next: 0, names: 0, open: Vec::new() };
        for d in ["scan/a", "scan/b", "scan/c", "outside"] {
            fs::create_dir_all(w.top.join(d)).unwrap();
        }
        // In every other round btrfs compresses what is written.
        let packed = round % 2 == 0;
        for d in ["scan/a", "scan/b", "scan/c", "outside"].iter().filter(|_| packed) {
            let d = File::open(w.top.join(d)).unwrap();
            assert_eq!(unsafe { libc::fsetxattr(d.as_raw_fd(), c"btrfs.compression".as_ptr(), c"zstd".as_ptr().cast(), 4, 0) }, 0);
        }
        (0..6 + w.roll(16)).for_each(|_| w.change());
        let root = w.top.join("scan");
        let mut tree = scan(&root, &Options { threads: 2, ..Options::default() }, &Default::default()).unwrap();
        let since = w.roll(4);
        (0..since).for_each(|_| w.change());

        // The question, about folders and files that are still there.
        let mut all: Vec<Item> = (0..tree.dirs.len() as u32).flat_map(|d| tree.children(d).map(|(i, _)| i).collect::<Vec<_>>()).collect();
        all.retain(|i| root.join(tree.path(*i)).exists());
        let mut chosen: Vec<Item> = (0..1 + w.roll(5)).filter_map(|_| all.get(w.roll(all.len())).copied()).collect();
        chosen.sort();
        chosen.dedup();
        let chosen = tree.outermost(&chosen);
        let seen = look::before_delete(&tree, &chosen, 2, &Default::default());
        tree.update(&[], Vec::new(), seen);
        let base = Base::new(&tree);
        let victims: Vec<Victim> = chosen.iter().filter_map(|i| {
            let path = tree.path(*i);
            Some(Victim { item: *i, identity: base.identify(&tree, *i, &path).ok()?, path })
        }).collect();
        let items: Vec<Item> = victims.iter().map(|v| v.item).collect();
        let sum = tree.together(&items);
        // What goes of one of them with the others is what the sum loses without it. Who keeps
        // compressed data is not always known for a part of it.
        for (i, each) in items.iter().zip(tree.each(&items, &items)) {
            let less = tree.together(&items.iter().copied().filter(|other| other != i).collect::<Vec<_>>());
            let own = (sum.frees + sum.maybe).saturating_sub(less.frees + less.maybe);
            assert!(each.with_all == own || packed && each.with_all > own, "round {round}: {} {own}", each.with_all);
            assert_eq!((each.frees, each.maybe), tree.frees(*i), "round {round}");
        }
        let listed: BTreeSet<PathBuf> = (0..tree.dirs.len() as u32).flat_map(|d| tree.children(d).map(|(i, _)| root.join(tree.path(i))).collect::<Vec<_>>()).collect();
        let (goes, stays): (Vec<PathBuf>, Vec<PathBuf>) = w.files().into_iter().partition(|p| listed.contains(p) && victims.iter().any(|v| p.starts_with(root.join(&v.path))));
        let asked = blocks(&goes);
        let promised: BTreeSet<u64> = asked.intersection(&blocks(stays.iter().filter(|p| listed.contains(*p)))).copied().collect();
        shared += !promised.is_empty() as u32;

        let changes = if round % 3 == 0 { 0 } else { 1 + w.roll(12) };
        (0..changes).for_each(|_| w.change());
        let before = blocks(&w.files());
        let out = Base::new(&tree).remove(&tree, &victims, &Progress::default(), &mut |_, _| Answer::Skip);
        let after = blocks(&w.files());

        let lost: BTreeSet<u64> = before.difference(&after).copied().collect();
        let broken: Vec<_> = lost.intersection(&promised).collect();
        // With `maybe`, the question said that nobody knows for some of it.
        assert!(broken.len() as u64 * BLOCK <= sum.maybe, "round {round}: said to stay and gone: {broken:?}\n{out:?}");
        // How long a compressed piece is as a whole is not known, and with it the sizes.
        let more = lost.intersection(&asked).count() as u64 * BLOCK;
        assert!(packed || more <= sum.frees + sum.maybe, "round {round}: {more} gone, and the question said {sum:?}\n{out:?}");
        let open: BTreeSet<u64> = w.open.iter().flat_map(blocks_in).collect();
        let freed = lost.difference(&open).count() as u64 * BLOCK;
        assert!(out.frees <= freed, "round {round}: {} freed, in truth {freed}: {out:?}", out.frees);
        // btrfs says what is shared, but not whether a file only shares it with itself.
        vague += (out.maybe > 0 && !packed) as u32;
        if changes == 0 {
            assert!(out.kept.iter().all(|(_, why)| why == "holds files made after the scan" || packed && why == "now the last copy") && out.missing.is_empty(), "round {round}: {out:?}");
            assert!((sum.frees <= freed || out.kept.iter().any(|(_, why)| why == "now the last copy")) && (packed || lost.len() as u64 * BLOCK <= sum.frees + sum.maybe), "round {round}: {sum:?}, in truth {freed} of {}", lost.len());
            exact += 1;
        }
        refused += out.kept.iter().any(|(_, why)| why == "now the last copy") as u32;
        // What the list says afterwards is what a new scan says.
        let gone = [&out.gone[..], &out.missing].concat();
        let seen = look::after_change(&tree, &gone, &[], 2);
        tree.update(&gone, Vec::new(), seen);
        if since + changes == 0 {
            let new = scan(&root, &Options { threads: 2, ..Options::default() }, &Default::default()).unwrap();
            for (i, _) in (0..tree.dirs.len() as u32).flat_map(|d| tree.children(d)) {
                let Some(n) = new.find(tree.path(i)) else { continue };
                assert!(tree.frees(i).0 <= new.frees(n).0 + new.frees(n).1, "round {round}: {:?} {:?} {:?}", tree.path(i), tree.frees(i), new.frees(n));
            }
        }
        fs::remove_dir_all(&w.top).unwrap();
    }
    assert!((refused > 0 || first > 400) && shared > 20 && exact > 30 && vague < 5, "from {first}: {refused} refused, {shared} with shared data, {exact} without changes, {vague} vague");
    fs::remove_dir_all(place).unwrap();
}
