//! The interactive screen: ncdu's layout and keys, with filters, marks and a list of
//! the largest files.

mod draw;
mod list;
mod run;
mod simple;

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::delete::{Base, Outcome, Victim, reason};
use crate::filter::Filter;
use crate::look::Seen;
use crate::text;
use crate::sys::Space;
use crate::tree::{Item, ROOT, Together, Tree, flag};
use crate::volume::{self, Volume};
pub use list::Sort;
pub use run::run;

/// What the event loop has to do after a key.
#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Quit,
    /// Look at these again (`look::before_delete`), then ask about them (`App::ask`).
    Look(Vec<Victim>),
    Delete(Vec<Victim>),
    /// Read this directory again.
    Rescan(u32),
    Shell(PathBuf),
}

pub(crate) enum Dialog {
    Help { page: usize, top: usize },
    Info,
    /// The filesystem of this folder, and what the scan found on it (`Tree::on_filesystem`).
    Disk { volume: Volume, here: (u64, u64) },
    /// `sum` is of what can go. `rest` is what does not come back with it, and because of whom.
    Confirm { victims: Vec<Victim>, sum: Together, each: Vec<Share>, yes: bool, rest: Rest },
    /// What could not be deleted, and what was.
    Kept { out: Outcome, done: String },
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Graph {
    Bar,
    Percent,
    Both,
    Off,
}

/// What comes back of one of several items.
#[derive(Clone, Copy, Default)]
pub(crate) struct Share {
    /// If it goes alone, see `Tree::frees`.
    pub frees: u64,
    pub maybe: u64,
    /// If all of them go: with the last copy, data goes that stays with each one of them.
    pub with_all: u64,
}

/// What deleting one item leaves on the disk, and who uses it.
pub(crate) struct About {
    pub item: Item,
    stays: u64,
    /// Other users and how much each of them shares, the largest first.
    pub with: Vec<(String, u64)>,
    /// Shared with something the scan did not see.
    unseen: u64,
}

impl About {
    /// `1.4 GiB with other/file and 8 more`, the path shortened to fit.
    pub fn shared(&self, columns: usize) -> String {
        // Below a block it is noise.
        let unseen = if self.unseen < 4096 { String::new() } else { format!("{} outside this scan", text::size(self.unseen)) };
        let Some((name, _)) = self.with.first() else { return unseen };
        let end = if unseen.is_empty() { more(self.with.len()) } else { format!("{}, {unseen}", more(self.with.len())) };
        let start = format!("{} with ", text::size(self.stays));
        let room = columns.saturating_sub(start.len() + end.len()).max(12);
        format!("{start}{}{end}", text::keep_ends(name, room))
    }
}

/// What a delete does not give back: how much, and a name.
#[derive(Default)]
pub struct Rest {
    /// Other files use it.
    pub shared: (u64, String),
    /// Programs have it open.
    pub open: (u64, String),
    /// It cannot be removed from the folder it is in.
    pub locked: (u64, String),
}

/// ` and 8 more` after the first of `n`.
fn more(n: usize) -> String {
    if n > 1 { format!(" and {} more", text::count(n as u64 - 1)) } else { String::new() }
}

pub struct App {
    pub tree: Tree,
    pub(crate) dir: u32,
    pub(crate) rows: Vec<Item>,
    /// The folders from the scanned one to this one.
    pub(crate) levels: Vec<list::Level>,
    /// Rows that match but are beyond the length of the list of largest files.
    pub(crate) more: usize,
    pub(crate) cursor: usize,
    pub(crate) top: usize,
    /// Rows that fit on the screen, known after the first drawing.
    pub(crate) page: usize,
    pub(crate) sort: Sort,
    pub(crate) reverse: bool,
    pub(crate) dirs_first: bool,
    pub(crate) apparent: bool,
    pub(crate) show_frees: bool,
    pub(crate) show_items: bool,
    pub(crate) show_date: bool,
    pub(crate) show_hidden: bool,
    pub(crate) graph: Graph,
    /// Every file below this folder in one list.
    pub(crate) flat: bool,
    pub(crate) line: String,
    pub(crate) typing: bool,
    pub(crate) filter: Filter,
    pub(crate) marks: BTreeSet<Item>,
    pub(crate) marked: Together,
    /// Of more than one marked item, what goes of it with the others (`Share::with_all`).
    pub(crate) with_all: HashMap<Item, u64>,
    /// What is being deleted right now.
    pub(crate) goes: Vec<Item>,
    pub(crate) dialog: Option<Dialog>,
    pub(crate) message: Option<String>,
    pub(crate) space: Option<Space>,
    /// What the scan found on the same filesystem.
    pub(crate) here: u64,
    /// The selected item, looked at closely while no key is pressed.
    pub(crate) about: Option<About>,
    pub(crate) read_only: bool,
    /// The view with only the essentials. It draws the same list, always by size.
    pub(crate) simple: bool,
    /// `b` may start a shell.
    pub(crate) shell: bool,
    /// The question about a delete is on the screen, complete.
    pub(crate) asked: Cell<bool>,
    /// Seconds since 1970, for the age of files.
    pub(crate) now: u64,
}

impl App {
    pub fn new(tree: Tree, read_only: bool) -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut app = Self {
            tree,
            dir: ROOT,
            rows: Vec::new(),
            levels: Vec::new(),
            more: 0,
            cursor: 0,
            top: 0,
            page: 20,
            sort: Sort::Size,
            reverse: false,
            dirs_first: false,
            apparent: false,
            show_frees: true,
            show_items: true,
            show_date: true,
            show_hidden: true,
            graph: Graph::Off,
            flat: false,
            line: String::new(),
            typing: false,
            filter: Filter::default(),
            marks: BTreeSet::new(),
            marked: Together::default(),
            with_all: HashMap::new(),
            goes: Vec::new(),
            dialog: None,
            message: None,
            space: None,
            here: 0,
            about: None,
            read_only,
            simple: false,
            shell: true,
            asked: Cell::new(false),
            now,
        };
        app.refresh_space();
        app.list();
        app
    }

    pub fn selected(&self) -> Option<Item> {
        self.rows.get(self.cursor).copied()
    }

    /// Path below the folder on the screen.
    pub(crate) fn path_here(&self, i: Item) -> String {
        let (path, here) = (self.tree.path(i), self.tree.dir_path(self.dir));
        text::name(path.strip_prefix(&here).unwrap_or(&path).as_os_str())
    }

    /// True while the selected item shares data and nobody has looked up with whom.
    pub fn wants_about(&self) -> bool {
        !self.simple && self.selected().is_some_and(|i| self.about.as_ref().is_none_or(|a| a.item != i))
    }

    pub fn explain(&mut self) {
        let Some(item) = self.selected() else { return };
        let (frees, maybe) = self.tree.frees(item);
        let stays = self.tree.disk(self.tree.entry(item)).saturating_sub(frees + maybe);
        let (with, unseen) = if stays + maybe > 0 { self.used_by(&[item]) } else { Default::default() };
        self.about = Some(About { item, stays, with, unseen });
    }

    /// Who else uses the data of these items, as seen from this folder.
    fn used_by(&self, items: &[Item]) -> (Vec<(String, u64)>, u64) {
        let (who, unseen) = self.tree.holders(items, |u| if self.flat { u } else { self.tree.child_holding(self.dir, u) });
        let name = |i: Item| {
            let mut path = self.path_here(i);
            // A copy with the same name is told apart by its folder.
            let twin = items.iter().any(|of| self.tree.name(*of) == self.tree.name(i));
            let folder = path.rfind('/').map(|at| at + 1).filter(|_| twin);
            path.truncate(folder.unwrap_or(path.len()));
            path
        };
        (who.into_iter().map(|(i, size)| (name(i), size)).collect(), unseen)
    }

    /// The free space on the screen is that of the disk this folder is on. The advanced view
    /// shows the disk of the scanned folder.
    pub(crate) fn space_of(&self) -> u32 {
        match &self.dialog {
            _ if !self.simple => ROOT,
            Some(Dialog::Confirm { victims, .. }) => self.names_from(victims),
            _ => self.dir,
        }
    }

    /// Looks at the free space again. True if the screen now shows another number.
    pub(crate) fn space_changed(&mut self) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(self.tree.full_path(self.space_of()).as_os_str().as_bytes()).ok();
        let new = path.and_then(|p| crate::sys::space(&p));
        let old = std::mem::replace(&mut self.space, new);
        old.map(|s| text::size(s.free)) != new.map(|s| text::size(s.free))
    }

    fn refresh_space(&mut self) {
        self.space_changed();
        self.here = self.tree.on_filesystem(self.tree.dirs[ROOT as usize].filesystem).0;
    }

    pub fn key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        self.message = None;
        if self.dialog.is_some() {
            return self.dialog_key(key.code);
        }
        if self.typing {
            self.type_key(key);
            return Action::None;
        }
        self.list_key(key)
    }

    fn dialog_key(&mut self, key: KeyCode) -> Action {
        let Some(dialog) = &mut self.dialog else { return Action::None };
        let close = matches!(key, KeyCode::Esc | KeyCode::Char('q'));
        let pages = if self.simple { 1 } else { draw::HELP.len() };
        match dialog {
            Dialog::Help { page, top } => match key {
                KeyCode::Char('v') => {
                    self.dialog = None;
                    self.show_simple(!self.simple);
                }
                KeyCode::Char('l') | KeyCode::Right | KeyCode::Tab if pages > 1 => (*page, *top) = ((*page + 1) % pages, 0),
                KeyCode::Char('h') | KeyCode::Left if pages > 1 => (*page, *top) = ((*page + pages - 1) % pages, 0),
                // Drawing stops it at the last line.
                KeyCode::Char('j') | KeyCode::Down => *top += 1,
                KeyCode::Char('k') | KeyCode::Up => *top = top.saturating_sub(1),
                _ if close || matches!(key, KeyCode::Char('?') | KeyCode::Enter) => self.dialog = None,
                _ => {}
            },
            Dialog::Info => match key {
                _ if close || matches!(key, KeyCode::Char('i') | KeyCode::Enter) => self.dialog = None,
                // The window follows the selection.
                KeyCode::Char('j') | KeyCode::Down => self.step(1),
                KeyCode::Char('k') | KeyCode::Up => self.step(-1),
                _ => {}
            },
            Dialog::Disk { .. } => {
                if close || matches!(key, KeyCode::Char('D') | KeyCode::Enter) {
                    self.dialog = None;
                }
            }
            Dialog::Kept { .. } => {
                if close || matches!(key, KeyCode::Enter | KeyCode::Char(' ')) {
                    self.dialog = None;
                }
            }
            Dialog::Confirm { yes, victims, .. } => match key {
                // Not j and k: they move in the list, and may still be on their way.
                KeyCode::Char('h' | 'l') | KeyCode::Left | KeyCode::Right | KeyCode::Tab => *yes = self.asked.get() && !*yes,
                // What cannot be read cannot be agreed to.
                KeyCode::Enter | KeyCode::Char('y') if !self.asked.get() => {}
                KeyCode::Enter if *yes => {
                    let victims = std::mem::take(victims);
                    self.dialog = None;
                    self.goes = victims.iter().map(|v| v.item).collect();
                    return Action::Delete(victims);
                }
                KeyCode::Char('y') => *yes = true,
                KeyCode::Enter | KeyCode::Char('n') => self.dialog = None,
                _ if close => self.dialog = None,
                _ => {}
            },
        }
        Action::None
    }

    fn type_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter | KeyCode::Down | KeyCode::Up => {
                self.typing = false;
                return;
            }
            KeyCode::Esc => {
                self.typing = false;
                self.line.clear();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => self.line.clear(),
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let kept = self.line.trim_end().rfind(' ').map_or(0, |i| i + 1);
                self.line.truncate(kept);
            }
            KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => self.line.push(c),
            KeyCode::Backspace if self.line.pop().is_none() => self.typing = false,
            KeyCode::Backspace => {}
            _ => return,
        }
        self.filter = Filter::parse(&self.line);
        self.list();
    }

    /// Pasted text belongs in the filter and nowhere else.
    pub fn paste(&mut self, text: &str) {
        if self.typing {
            self.line.extend(text.chars().filter(|c| !c.is_control()));
            self.filter = Filter::parse(&self.line);
            self.list();
        }
    }

    /// Changes the view. The folder, the selected item, the marks and the filter stay.
    pub fn show_simple(&mut self, simple: bool) {
        self.simple = simple;
        // Hidden files are always listed in the simple view.
        let here = self.selected();
        self.show_hidden |= here.is_some_and(|i| self.path_here(i).split('/').any(|name| name.starts_with('.')));
        self.relist();
        // A very long flat list ends somewhere else in the other order.
        if let Some(i) = here.filter(|i| self.flat && self.more > 0 && self.selected() != Some(*i)) {
            self.rows.push(i);
            self.more -= 1;
            self.select(i);
        }
    }

    fn list_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Char('v') => self.show_simple(!self.simple),
            KeyCode::Char('i' | 'D' | 'f' | 'n' | 's' | 'F' | 'C' | 'M' | 't' | 'a' | 'g' | 'u' | 'c' | 'm' | 'e' | 'b' | '*') if self.simple => self.message = Some("v advanced".into()),
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('?') | KeyCode::F(1) => self.dialog = Some(Dialog::Help { page: 0, top: 0 }),
            KeyCode::Char('D') => {
                let filesystem = self.tree.dirs[self.dir as usize].filesystem;
                match Volume::read(&self.tree.full_path(self.dir), filesystem) {
                    Some(volume) => self.dialog = Some(Dialog::Disk { volume, here: self.tree.on_filesystem(filesystem) }),
                    None => self.message = Some("Folder not found".into()),
                }
            }
            KeyCode::Char('i') if self.selected().is_some() => self.dialog = Some(Dialog::Info),

            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::PageDown => self.step(self.page as isize),
            KeyCode::PageUp => self.step(-(self.page as isize)),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End | KeyCode::Char('G') => self.cursor = self.rows.len().saturating_sub(1),
            KeyCode::Right | KeyCode::Enter | KeyCode::Char('l') => self.open(),
            KeyCode::Left | KeyCode::Char('h' | '<') => self.up(),

            KeyCode::Char('n') => self.sort_by(Sort::Name),
            KeyCode::Char('s') => self.sort_by(Sort::Size),
            KeyCode::Char('F') => self.sort_by(Sort::Frees),
            KeyCode::Char('C') => self.sort_by(Sort::Items),
            KeyCode::Char('M') => self.sort_by(Sort::Date),
            KeyCode::Char('t') => {
                self.dirs_first = !self.dirs_first;
                self.relist();
            }

            KeyCode::Char('a') => {
                self.apparent = !self.apparent;
                self.relist();
            }
            KeyCode::Char('g') => {
                self.graph = match self.graph {
                    Graph::Bar => Graph::Percent,
                    Graph::Percent => Graph::Both,
                    Graph::Both => Graph::Off,
                    Graph::Off => Graph::Bar,
                }
            }
            KeyCode::Char('u') => self.show_frees = !self.show_frees,
            KeyCode::Char('c') => self.show_items = !self.show_items,
            KeyCode::Char('m') => self.show_date = !self.show_date,
            KeyCode::Char('e') => {
                self.show_hidden = !self.show_hidden;
                self.relist();
            }

            KeyCode::Char('/') => self.typing = true,
            KeyCode::Char('f') => {
                self.flat = !self.flat;
                (self.cursor, self.top) = (0, 0);
                self.list();
            }
            KeyCode::Esc if self.flat || !self.filter.is_empty() => {
                self.flat = false;
                self.clear_filter();
                self.relist();
            }
            KeyCode::Esc => self.set_marks(BTreeSet::new()),

            KeyCode::Char(' ') => {
                if let Some(i) = self.selected() {
                    let mut marks = std::mem::take(&mut self.marks);
                    if !marks.remove(&i) {
                        marks.insert(i);
                    }
                    self.set_marks(marks);
                    self.step(1);
                }
            }
            KeyCode::Char('*') => {
                let mut marks = std::mem::take(&mut self.marks);
                if self.rows.iter().all(|r| marks.contains(r)) {
                    marks.retain(|m| !self.rows.contains(m));
                } else {
                    marks.extend(&self.rows);
                }
                self.set_marks(marks);
            }
            KeyCode::Char('d') | KeyCode::Delete => return self.ask_delete(),
            KeyCode::Char('r') => return Action::Rescan(self.dir),
            KeyCode::Char('b') if !self.shell => self.message = Some("Read-only mode".into()),
            KeyCode::Char('b') => return Action::Shell(self.tree.full_path(self.dir)),
            _ => {}
        }
        Action::None
    }

    fn step(&mut self, by: isize) {
        let last = self.rows.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(by).min(last);
    }

    fn clear_filter(&mut self) {
        self.line.clear();
        self.filter = Filter::default();
    }

    fn open(&mut self) {
        let Some(i) = self.selected() else { return };
        let target = self.tree.entry(i).dir;
        if self.flat && target == crate::tree::NOT_A_DIR {
            // Show a file from the long list in its own folder.
            (self.flat, self.dir) = (false, i.dir);
            self.clear_filter();
            self.list();
            self.select(i);
        } else if target != crate::tree::NOT_A_DIR {
            self.flat = false;
            self.clear_filter();
            self.dir = target;
            (self.cursor, self.top) = (0, 0);
            self.list();
        }
    }

    fn up(&mut self) {
        if self.flat {
            self.flat = false;
            self.relist();
        } else if let Some(here) = self.tree.item_of(self.dir) {
            self.clear_filter();
            self.dir = here.dir;
            self.list();
            self.select(here);
        }
    }

    pub(crate) fn select(&mut self, i: Item) {
        self.cursor = self.rows.iter().position(|r| *r == i).unwrap_or(0);
    }

    fn sort_by(&mut self, sort: Sort) {
        (self.sort, self.reverse) = (sort, self.sort == sort && !self.reverse);
        self.relist();
    }

    /// Lists again and keeps the same item selected where it is still listed.
    fn relist(&mut self) {
        let at = self.selected();
        self.list();
        if let Some(i) = at {
            self.select(i);
        }
    }

    fn set_marks(&mut self, marks: BTreeSet<Item>) {
        let items: Vec<Item> = marks.iter().copied().collect();
        self.marked = if items.is_empty() { Together::default() } else { self.tree.together(&items) };
        let outer = self.tree.outermost(&items);
        self.with_all = if items.len() < 2 { HashMap::new() } else { outer.iter().copied().zip(self.tree.each(&outer, &outer)).collect() };
        self.marks = marks;
    }

    /// Checks that what is chosen still is what was scanned.
    fn ask_delete(&mut self) -> Action {
        if self.read_only {
            self.message = Some("Read-only mode".into());
            return Action::None;
        }
        let items: Vec<Item> = if self.marks.is_empty() { self.selected().into_iter().collect() } else { self.marks.iter().copied().collect() };
        let base = Base::new(&self.tree);
        if self.tree.set_apart(&base.mounted) {
            self.about = None;
            self.set_marks(self.marks.clone());
            self.relist();
        }
        let mut victims = Vec::new();
        let mut refused = Outcome::default();
        for item in self.tree.outermost(&items) {
            let path = self.tree.path(item);
            match base.identify(&self.tree, item, &path) {
                Ok(identity) => victims.push(Victim { item, path, identity }),
                Err(e) => {
                    refused.keep(path, reason(&e));
                    self.marks.remove(&item);
                }
            }
        }
        if refused.kept_count > 0 {
            self.refuse(refused);
            return Action::None;
        }
        if victims.is_empty() { Action::None } else { Action::Look(victims) }
    }

    /// The next `d` asks about the rest.
    fn refuse(&mut self, refused: Outcome) {
        self.set_marks(self.marks.clone());
        self.dialog = Some(Dialog::Kept { out: refused, done: String::new() });
    }

    /// Asks about a delete, with what the new look at the files found.
    pub fn ask(&mut self, victims: Vec<Victim>, mut seen: Seen) {
        let locked = std::mem::take(&mut seen.locked);
        self.tree.update(&[], seen);
        let there = |v: &Victim| !self.tree.entry(v.item).has(flag::GONE);
        let (mut victims, gone): (Vec<Victim>, Vec<Victim>) = victims.into_iter().partition(there);
        let mut refused = Outcome::default();
        for v in gone {
            self.marks.remove(&v.item);
            refused.keep(v.path, "changed since the scan".into());
        }
        self.about = None;
        self.set_marks(self.marks.clone());
        self.relist();
        if refused.kept_count > 0 {
            return self.refuse(refused);
        }
        victims.sort_by_key(|v| std::cmp::Reverse(self.tree.disk(self.tree.entry(v.item))));
        let items: Vec<Item> = victims.iter().map(|v| v.item).collect();
        let first = |names: Vec<String>| names.first().map_or(String::new(), |name| format!("{name}{}", more(names.len())));
        let all = self.tree.together(&items);
        let shared = all.disk.saturating_sub(all.frees + all.maybe);
        let with = if shared > 0 { self.used_by(&items).0 } else { Vec::new() };
        let goes = self.tree.without(&items, &locked);
        let sum = self.tree.together(&goes);
        let (open, files) = self.tree.open(&goes);
        let programs = if open > 0 { volume::programs_with(&files.iter().map(|i| self.tree.identity(*i)).map(|(dev, ino, _)| (dev, ino)).collect()) } else { Vec::new() };
        let folders: BTreeSet<Item> = locked.iter().filter_map(|i| self.tree.item_of(i.dir)).collect();
        let held = if locked.is_empty() { 0 } else { (all.frees + all.maybe).saturating_sub(sum.frees + sum.maybe) };
        let rest = Rest {
            shared: (shared, first(with.into_iter().map(|(name, _)| name).collect())),
            open: (open, first(programs)),
            locked: (held, first(folders.into_iter().map(|i| self.path_here(i)).filter(|name| !name.is_empty()).collect())),
        };
        if !self.marks.is_empty() {
            self.marked = sum;
        }
        let share = |(i, with_all): (&Item, u64)| {
            let dir = self.tree.entry(*i).dir;
            let has_locked = locked.contains(i) || self.tree.entry(*i).is_dir() && locked.iter().any(|l| self.tree.reached_from(dir, *l));
            let (frees, maybe) = if has_locked {
                let can = self.tree.together(&self.tree.without(&[*i], &locked));
                (can.frees, can.maybe)
            } else {
                self.tree.frees(*i)
            };
            Share { frees, maybe, with_all }
        };
        let each = items.iter().zip(self.tree.each(&items, &goes)).map(share).collect();
        self.dialog = Some(Dialog::Confirm { sum, victims, each, yes: false, rest });
    }

    /// Takes what was deleted out of the tree and says so. `seen` is what
    /// `look::after_delete` found. The user already knows about the first `known` things that
    /// stayed.
    pub fn deleted(&mut self, victims: &[Victim], out: Outcome, seen: Seen, known: u64) {
        self.goes.clear();
        self.tree.update(&[&out.gone[..], &out.missing].concat(), seen);

        // The selection stays where it was, or goes to the next item that is left.
        let next = self.rows.iter().skip(self.cursor).chain(self.rows[..self.cursor.min(self.rows.len())].iter().rev());
        let next = next.copied().find(|i| !self.tree.dirs[i.dir as usize].gone && !self.tree.entry(*i).has(flag::GONE));
        self.about = None;
        self.set_marks(BTreeSet::new());
        let dir = self.tree.nearest(self.dir);
        if dir != self.dir {
            (self.dir, self.cursor, self.top) = (dir, 0, 0);
        }
        self.refresh_space();
        self.list();
        if let Some(i) = next {
            self.select(i);
        }

        let gone: std::collections::HashSet<Item> = out.gone.iter().copied().collect();
        let went = victims.iter().filter(|v| gone.contains(&v.item)).count();
        let what = match victims {
            [v] => {
                let slash = if v.identity.is_folder() { "/" } else { "" };
                let part = if went == 0 { "part of " } else { "" };
                format!("{part}{}{slash}", text::name(v.path.file_name().unwrap_or_default()))
            }
            _ if went == victims.len() => format!("{} items", text::exact(went as u64)),
            _ => format!("{} of {} items", text::exact(went as u64), text::exact(victims.len() as u64)),
        };
        let done = if !out.gone.is_empty() {
            let open = if out.open > 0 { format!(", {} open", text::size(out.open)) } else { String::new() };
            format!("Deleted {what}, {} freed{open}", text::frees(out.frees, out.maybe))
        } else if victims.iter().all(|v| out.missing.contains(&v.item)) {
            "Already gone".into()
        } else {
            "Nothing deleted".into()
        };
        if out.kept_count > known {
            self.dialog = Some(Dialog::Kept { out, done });
        } else {
            self.message = Some(done);
        }
    }

    /// Puts a fresh scan of `dir` in place. `seen` is what `look::after_rescan` found.
    pub fn rescanned(&mut self, dir: u32, new: Tree, seen: Seen) {
        let name = self.selected().map(|i| self.tree.name(i).to_owned());
        self.tree.replace(dir, new, seen);
        self.dir = self.tree.nearest(self.dir);
        self.about = None;
        self.set_marks(BTreeSet::new());
        self.refresh_space();
        self.list();
        if let Some(at) = self.rows.iter().position(|r| Some(self.tree.name(*r)) == name.as_deref()) {
            self.cursor = at;
        }
    }
}
