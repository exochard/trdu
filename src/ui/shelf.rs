//! The trash as a list: what is in it, where that was, and since when it is there.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use super::App;
use crate::delete::Base;
use crate::text;
use crate::trash::{Bin, Contents, Moved, Note};
use crate::tree::{Item, Together, Tree};

pub(crate) struct Shelf {
    /// The folders with what is in the trash.
    bins: Vec<(u32, Bin)>,
    notes: HashMap<Item, Note>,
    /// What `name` says, for sorting.
    pub names: HashMap<Item, (String, String)>,
    /// Those that were at the same place as another one. They are told apart by their date.
    twins: HashSet<Item>,
    /// Two of them went in the same minute.
    seconds: bool,
    /// Whole paths where something came or went, here and where it was.
    pub touched: Vec<PathBuf>,
    /// All of it.
    pub sum: Together,
    pub items: u64,
}

impl Shelf {
    /// What of the trash this belongs to.
    pub fn holding(&self, tree: &Tree, i: Item) -> Item {
        self.bins.iter().map(|(dir, _)| tree.child_holding(*dir, i)).find(|i| self.notes.contains_key(i)).unwrap_or(i)
    }

    pub fn deleted(&self, i: Item) -> &str {
        self.notes.get(&i).map_or("", |note| &note.deleted)
    }

    /// The folder of the first trash.
    pub fn first(&self) -> Option<u32> {
        self.bins.first().map(|(dir, _)| *dir)
    }

    /// Where this was, or the thing in the trash that it is in. `None` if nobody knows.
    pub fn was(&self, tree: &Tree, i: Item) -> Option<PathBuf> {
        let thing = self.holding(tree, i);
        let below = tree.path(i).strip_prefix(tree.path(thing)).ok()?.to_owned();
        let from = self.notes.get(&thing)?.from.clone()?;
        Some(from.iter().chain(below.iter()).collect())
    }

    pub fn path(&self, tree: &Tree, i: Item) -> String {
        self.was(tree, i).map_or_else(|| text::name(tree.name(i)), |path| text::name(path.as_os_str()))
    }

    /// Its name, and the folder it was in.
    pub fn name(&self, tree: &Tree, i: Item) -> (String, String) {
        match self.was(tree, i) {
            Some(path) => (text::name(path.file_name().unwrap_or_default()), text::name(path.parent().unwrap_or(&path).as_os_str())),
            None => (text::name(tree.name(i)), "folder unknown".into()),
        }
    }

    /// `  2026-12-22 13:05` for one of two that were at the same place, or without the day if that is
    /// on the screen already.
    pub fn when(&self, i: Item, day: bool) -> String {
        let when = self.deleted(i).replace('T', " ");
        let when = when.get(..if self.seconds { 19 } else { 16 }).unwrap_or_default();
        let when = if day { when } else { when.split(' ').nth(1).unwrap_or_default() };
        if self.twins.contains(&i) { format!("  {when}") } else { String::new() }
    }
}

impl App {
    /// The trash, in the same view as `from`, and with all else as it was `before` another look.
    pub fn of_trash(contents: Contents, from: &App, before: Option<&App>) -> Self {
        let Contents { tree, bins, notes } = contents;
        let mut app = Self::new(tree, from.read_only);
        let mut at: HashMap<Option<&PathBuf>, Vec<Item>> = HashMap::new();
        notes.iter().filter(|(_, note)| note.from.is_some()).for_each(|(i, note)| at.entry(note.from.as_ref()).or_default().push(*i));
        let twins: Vec<Vec<Item>> = at.into_values().filter(|items| items.len() > 1).collect();
        let minutes = |items: &Vec<Item>| items.iter().filter_map(|i| notes[i].deleted.get(..16)).collect::<Vec<_>>();
        let seconds = twins.iter().map(minutes).any(|all| all.iter().collect::<HashSet<_>>().len() < all.len());
        let twins = twins.into_iter().flatten().collect();
        let mut shelf = Shelf { bins, notes, names: HashMap::new(), twins, seconds, touched: Vec::new(), sum: Together::default(), items: 0 };
        shelf.names = shelf.notes.keys().map(|i| (*i, shelf.name(&app.tree, *i))).collect();
        app.shelf = Some(shelf);
        app.bins = from.bins.clone();
        app.shell = false;
        app.simple = from.simple;
        if let Some(b) = before {
            (app.sort, app.reverse, app.dirs_first, app.apparent, app.graph) = (b.sort, b.reverse, b.dirs_first, b.apparent, b.graph);
            (app.show_frees, app.show_items, app.show_date) = (b.show_frees, b.show_items, b.show_date);
        }
        app.list();
        app.cursor = before.map_or(0, |b| b.cursor).min(app.rows.len().saturating_sub(1));
        app.refresh_space();
        app
    }

    /// Notes what was done in the trash, for the list this was opened from.
    pub fn touch(&mut self, paths: &[PathBuf]) {
        self.shelf.iter_mut().for_each(|shelf| shelf.touched.extend_from_slice(paths));
    }

    /// Everything in the trash.
    pub(super) fn on_the_shelf(&self) -> Vec<Item> {
        let shelf = self.shelf.iter().flat_map(|shelf| &shelf.bins);
        shelf.flat_map(|(dir, _)| self.tree.children(*dir).map(|(i, _)| i)).collect()
    }

    pub(super) fn sum_up(&mut self) {
        if self.shelf.is_none() {
            return;
        }
        let (sum, items) = (self.tree.together(&self.rows), self.rows.iter().map(|i| 1 + self.item_count(self.tree.entry(*i))).sum());
        if let Some(shelf) = &mut self.shelf {
            (shelf.sum, shelf.items) = (sum, items);
        }
    }

    /// The marked items, or the selected one, if they still are what was listed.
    pub(super) fn put_back(&mut self) -> super::Action {
        if self.read_only {
            self.message = Some("Read-only mode".into());
            return super::Action::None;
        }
        let (base, mut back) = (Base::new(&self.tree), Vec::new());
        let mut refused = crate::delete::Outcome::default();
        let Some(shelf) = &self.shelf else { return super::Action::None };
        for i in self.chosen() {
            let bin = shelf.bins.iter().find(|(dir, _)| *dir == i.dir).map(|(_, bin)| bin);
            let from = shelf.notes.get(&i).and_then(|note| note.from.clone());
            match (base.identify(&self.tree, i, &self.tree.path(i)), bin, from) {
                (Ok(identity), Some(bin), Some(from)) => back.push(Moved { bin: bin.clone(), name: self.tree.name(i).to_owned(), from, identity }),
                (Err(e), ..) => refused.keep(self.place_of(i), crate::delete::reason(&e)),
                _ => refused.keep(self.place_of(i), "folder unknown".into()),
            }
        }
        if !back.is_empty() {
            return super::Action::PutBack(back, refused);
        }
        if refused.kept_count > 0 {
            self.say("Not put back", refused, "Still in the trash".into(), 0);
        }
        super::Action::None
    }
}

/// Keys that mean something in the trash, for the end of a line: as many as fit. Those that lead out
/// of it, for the things in it and for the user, are dropped last. `place` comes before them.
pub(super) fn keys(app: &App, place: Option<String>) -> Vec<String> {
    let place = place.map_or(String::new(), |place| place + "   ");
    keys_of(app).iter().flat_map(|keys| [format!("{place}{keys}"), keys.to_string()]).collect()
}

pub(super) fn keys_of(app: &App) -> &'static [&'static str] {
    if app.read_only || app.rows.is_empty() { &["Esc back   ? help", "? help"] } else { &["z put back  d delete  e empty  Esc back   ? help", "z put back  d delete  Esc back   ? help", "z put back  Esc back   ? help", "Esc back   ? help", "? help"] }
}
