//! Which items are on the screen, and in what order.

use std::cmp::{Ordering, Reverse};

use super::App;
use crate::tree::{Entry, Item, ROOT};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sort {
    Name,
    Size,
    Frees,
    Items,
    Date,
}

/// A folder on the way from the scanned one to the one on the screen.
pub(crate) struct Level {
    pub dir: u32,
    pub blocks: Vec<Block>,
}

/// Something in it, the largest first.
pub(crate) struct Block {
    pub item: Item,
    pub size: u64,
}

/// Length of the list of largest files.
const FLAT_ROWS: usize = 10_000;

impl App {
    pub(crate) fn size(&self, e: &Entry) -> u64 {
        if self.apparent && !self.simple { self.tree.apparent(e) } else { self.tree.disk(e) }
    }

    pub(crate) fn item_count(&self, e: &Entry) -> u64 {
        if e.is_dir() { self.tree.dirs[e.dir as usize].totals.items as u64 } else { 0 }
    }

    fn wanted(&self, i: Item, e: &Entry) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let name = self.tree.name(i).as_bytes();
        (self.show_hidden || self.simple || !name.starts_with(b"."))
            && (self.filter.is_empty() || self.filter.matches(name, self.size(e), self.now.saturating_sub(e.mtime as u64)))
    }

    pub(crate) fn list(&mut self) {
        let mut rows = if self.shelf.is_some() { self.on_the_shelf() } else if self.flat { self.below() } else { self.tree.children(self.dir).filter(|(i, e)| self.wanted(*i, e)).map(|(i, _)| i).collect() };
        self.more = 0;
        self.grown = match &self.since {
            Some(since) if !self.flat && self.shelf.is_none() => since.grown(&self.tree, self.dir),
            _ => Default::default(),
        };
        if self.flat && rows.len() > FLAT_ROWS {
            self.more = rows.len() - FLAT_ROWS;
            rows.select_nth_unstable_by(FLAT_ROWS, |a, b| self.order(*a, *b));
            rows.truncate(FLAT_ROWS);
        }
        // The place in the tree differs from scan to scan, the path does not.
        rows.sort_unstable_by(|a, b| self.order(*a, *b).then_with(|| self.tree.path(*a).cmp(&self.tree.path(*b))));
        self.rows = rows;
        self.measure();
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        self.levels = self.way_here();
        self.sum_up();
    }

    /// See `App::of_rows`.
    pub(super) fn measure(&mut self) {
        let largest = self.rows.iter().map(|i| self.tree.disk(self.tree.entry(*i))).max().unwrap_or(0);
        self.of_rows = (largest, self.rows.iter().any(|i| self.has_note(*i)));
    }

    fn way_here(&self) -> Vec<Level> {
        let mut way = vec![self.dir];
        while let Some(dir) = way.last().filter(|d| **d != ROOT) {
            way.push(self.tree.dirs[*dir as usize].parent);
        }
        let block = |(item, e): (Item, &Entry)| Block { item, size: self.size(e) };
        let level = |dir: u32| {
            let mut blocks: Vec<Block> = match &self.shelf {
                Some(_) => self.rows.iter().map(|i| block((*i, self.tree.entry(*i)))).collect(),
                None => self.tree.children(dir).map(block).collect(),
            };
            blocks.sort_unstable_by(|a, b| b.size.cmp(&a.size).then_with(|| self.tree.name(a.item).cmp(self.tree.name(b.item))));
            Level { dir, blocks }
        };
        way.into_iter().rev().map(level).collect()
    }

    /// Files at any depth. A folder whose name was asked for is one result, and what is
    /// inside it is not listed again.
    fn below(&self) -> Vec<Item> {
        let folders = self.filter.names_something();
        let mut inside = vec![false; self.tree.dirs.len()];
        inside[self.dir as usize] = true;
        let mut rows = Vec::new();
        for dir in self.dir..self.tree.dirs.len() as u32 {
            // A parent always comes before its folders.
            if !inside[dir as usize] {
                continue;
            }
            for (i, e) in self.tree.children(dir) {
                if e.is_dir() {
                    if folders && self.wanted(i, e) {
                        rows.push(i);
                    } else {
                        inside[e.dir as usize] = self.show_hidden || self.simple || !self.tree.name(i).as_encoded_bytes().starts_with(b".");
                    }
                } else if self.wanted(i, e) {
                    rows.push(i);
                }
            }
        }
        rows
    }

    /// Is it shown how much the rows have grown?
    pub(super) fn compares(&self) -> bool {
        self.since.is_some() && !self.flat && self.shelf.is_none()
    }

    pub(super) fn grew(&self, i: Item) -> i64 {
        self.grown.0.get(&i).copied().unwrap_or(0)
    }

    /// Nothing says how much each file of the long list has grown, so that is by size then.
    pub(super) fn sorted(&self) -> Sort {
        if self.since.is_some() && !self.compares() && self.sort == Sort::Frees { Sort::Size } else { self.sort }
    }

    fn order(&self, a: Item, b: Item) -> Ordering {
        let (x, y) = (self.tree.entry(a), self.tree.entry(b));
        let (sort, reverse, dirs_first) = if self.simple { (if self.compares() { Sort::Frees } else { Sort::Size }, false, false) } else { (self.sorted(), self.reverse, self.dirs_first) };
        let by = match sort {
            Sort::Name => Ordering::Equal,
            Sort::Size => self.size(y).cmp(&self.size(x)),
            Sort::Frees if self.compares() => self.grew(b).cmp(&self.grew(a)).then_with(|| self.size(y).cmp(&self.size(x))),
            Sort::Frees => self.tree.frees(b).cmp(&self.tree.frees(a)),
            Sort::Items => self.item_count(y).cmp(&self.item_count(x)),
            Sort::Date => match &self.shelf {
                Some(shelf) => shelf.deleted(b).cmp(shelf.deleted(a)),
                None => y.mtime.cmp(&x.mtime),
            },
        };
        let by = by.then_with(|| match &self.shelf {
            Some(shelf) => shelf.names.get(&a).cmp(&shelf.names.get(&b)),
            None => self.tree.name(a).cmp(self.tree.name(b)),
        });
        let by = if reverse { by.reverse() } else { by };
        let first = if dirs_first { Reverse(x.is_dir()).cmp(&Reverse(y.is_dir())) } else { Ordering::Equal };
        first.then(by)
    }
}
