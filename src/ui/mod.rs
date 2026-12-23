//! The interactive screen: ncdu's layout and keys, with filters, marks and a list of
//! the largest files.

mod draw;
mod list;
mod run;
mod shelf;
mod simple;

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::delete::{Base, Outcome, Victim, reason};
use crate::filter::Filter;
use crate::look::Seen;
use crate::saved::Since;
use crate::text;
use crate::sys::Space;
use crate::trash::{Bins, Moved};
use crate::tree::{Item, Paths, ROOT, Share, Together, Tree, flag};
use crate::volume::{self, Volume};
pub use list::Sort;
pub use run::run;
use shelf::Shelf;

/// What the event loop has to do after a key.
#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Quit,
    /// Look at these again (`look::before_delete`), then ask about them (`App::ask`).
    Look(Vec<Victim>),
    Delete(Vec<Victim>),
    /// Move these to the trash (`App::trashed`).
    Trash(Vec<Victim>),
    /// Move these back to where they were (`App::back_again`). It is known already that others
    /// have to stay.
    PutBack(Vec<Moved>, Outcome),
    OpenTrash,
    /// Leave the trash.
    Back,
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
    /// `trash` is what they free once it is emptied, or why they cannot be moved there. In the trash
    /// there is no such answer.
    Confirm { victims: Vec<Victim>, sum: Together, each: Vec<Share>, choice: Choice, trash: Option<Result<Together, String>>, rest: Rest },
    /// What stayed, and what was done.
    Kept { title: &'static str, out: Outcome, done: String },
}

/// The answers to the question, as they stand on the screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Choice {
    No,
    Trash,
    Delete,
}

impl Choice {
    /// Without a trash, and in it, that answer keeps its place, or the keys for it would mean
    /// `delete`.
    pub const ALL: [Choice; 3] = [Choice::No, Choice::Trash, Choice::Delete];

    pub fn is_there(self, trash: &Option<Result<Together, String>>) -> bool {
        self != Choice::Trash || matches!(trash, Some(Ok(_)))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Graph {
    Bar,
    Percent,
    Both,
    Off,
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
    /// `Share::with_all` of more than one marked item.
    pub(crate) with_all: HashMap<Item, u64>,
    /// What is being deleted right now.
    pub(crate) goes: Vec<Item>,
    /// Something is moved to the trash or back right now, which frees nothing.
    pub(crate) moves: bool,
    pub(crate) dialog: Option<Dialog>,
    pub(crate) message: Option<String>,
    /// The message in short, if it is about a move that `z` undoes.
    pub(crate) just_moved: Option<String>,
    pub(crate) space: Option<Space>,
    /// What the scan found on the same filesystem, and which one that is.
    pub(crate) here: (u32, u64),
    /// The selected item, looked at closely while no key is pressed.
    pub(crate) about: Option<About>,
    pub(crate) read_only: bool,
    /// The view with only the essentials. It draws the same list, always by size.
    pub(crate) simple: bool,
    /// The size of the largest row, and whether one of them frees less than its size.
    pub(crate) of_rows: (u64, bool),
    /// The scan to compare with, and how much the rows and their folder have grown since.
    pub(crate) since: Option<Since>,
    pub(crate) grown: (HashMap<Item, i64>, i64),
    /// This scan was saved, by whom and where nobody knows. It is only looked at.
    pub(crate) saved: bool,
    /// `b` may start a shell.
    pub(crate) shell: bool,
    pub bins: Bins,
    /// What was moved to the trash, the last at the end.
    pub(crate) undo: Vec<Vec<Moved>>,
    /// Set if this is the trash.
    pub(crate) shelf: Option<Shelf>,
    /// The question about a delete is on the screen, complete.
    pub(crate) asked: Cell<bool>,
    /// Seconds since 1970, for the age of files.
    pub(crate) now: u64,
}

impl App {
    pub fn new(tree: Tree, read_only: bool) -> Self {
        Self::of(tree, read_only, false)
    }

    /// Of a scan that was saved. It is only looked at, and the disk is not asked about anything.
    pub fn of_saved(tree: Tree) -> Self {
        Self::of(tree, true, true)
    }

    fn of(tree: Tree, read_only: bool, saved: bool) -> Self {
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
            of_rows: (0, false),
            since: None,
            grown: Default::default(),
            saved,
            goes: Vec::new(),
            moves: false,
            dialog: None,
            message: None,
            just_moved: None,
            space: None,
            here: (u32::MAX, 0),
            about: None,
            read_only,
            simple: false,
            shell: !saved,
            bins: Bins::of_user(),
            undo: Vec::new(),
            shelf: None,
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
        self.path_from(self.dir, i)
    }

    /// In the trash it is where something was.
    pub(crate) fn path_from(&self, dir: u32, i: Item) -> String {
        if let Some(shelf) = &self.shelf {
            return shelf.path(&self.tree, i);
        }
        let (path, from) = (self.tree.path(i), self.tree.dir_path(dir));
        text::name(path.strip_prefix(&from).unwrap_or(&path).as_os_str())
    }

    /// True while the selected item shares data and nobody has looked up with whom.
    pub fn wants_about(&self) -> bool {
        !self.simple && !self.saved && self.selected().is_some_and(|i| self.about.as_ref().is_none_or(|a| a.item != i))
    }

    pub fn explain(&mut self) {
        let Some(item) = self.selected() else { return };
        let (frees, maybe) = self.tree.frees(item);
        let stays = self.tree.disk(self.tree.entry(item)).saturating_sub(frees + maybe);
        let (with, unseen) = if stays + maybe > 0 { self.used_by(&[item], self.dir) } else { Default::default() };
        self.about = Some(About { item, stays, with, unseen });
    }

    /// Who else uses the data of these items, as seen from this folder. Names start at `from`.
    fn used_by(&self, items: &[Item], from: u32) -> (Vec<(String, u64)>, u64) {
        let (who, unseen) = self.tree.holders(items, |u| match &self.shelf {
            Some(shelf) => shelf.holding(&self.tree, u),
            None if self.flat => u,
            None => self.tree.child_holding(self.dir, u),
        });
        let name = |i: Item| {
            let mut path = self.path_from(from, i);
            // A copy with the same name is told apart by its folder.
            let twin = items.iter().any(|of| self.tree.name(*of) == self.tree.name(i));
            let folder = path.rfind('/').map(|at| at + 1).filter(|_| twin);
            path.truncate(folder.unwrap_or(path.len()));
            path
        };
        (who.into_iter().map(|(i, size)| (name(i), size)).collect(), unseen)
    }

    /// The free space on the screen is that of the disk this folder is on. The advanced view
    /// shows the disk of the scanned folder, and the trash that of the selected item.
    pub(crate) fn space_of(&self) -> u32 {
        match &self.dialog {
            Some(Dialog::Confirm { victims, .. }) if self.shelf.is_some() => victims[0].item.dir,
            _ if self.shelf.is_some() => self.selected().map(|i| i.dir).or(self.shelf.as_ref().and_then(Shelf::first)).unwrap_or(ROOT),
            _ if !self.simple => ROOT,
            Some(Dialog::Confirm { victims, .. }) => self.names_from(victims),
            _ => self.dir,
        }
    }

    /// Looks at the free space again. True if the screen now shows another number.
    pub(crate) fn space_changed(&mut self) -> bool {
        use std::os::unix::ffi::OsStrExt;
        if self.saved {
            self.space = None;
            return false;
        }
        let path = std::ffi::CString::new(self.tree.full_path(self.space_of()).as_os_str().as_bytes()).ok();
        // Without any trash there is no disk to speak of.
        let nowhere = self.shelf.as_ref().is_some_and(|shelf| shelf.first().is_none());
        let new = path.filter(|_| !nowhere).and_then(|p| crate::sys::space(&p));
        let filesystem = self.tree.dirs[self.space_of() as usize].filesystem;
        if self.here.0 != filesystem {
            self.here = (filesystem, self.tree.on_filesystem(filesystem).0);
        }
        let old = std::mem::replace(&mut self.space, new);
        old.map(|s| text::size(s.free)) != new.map(|s| text::size(s.free))
    }

    fn refresh_space(&mut self) {
        self.here.0 = u32::MAX;
        self.space_changed();
    }

    pub fn key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        (self.message, self.just_moved) = (None, None);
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
        let pages = if self.simple { 1 } else { draw::help_of(self.shelf.is_some()).len() };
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
            Dialog::Confirm { choice, trash, victims, .. } => match key {
                KeyCode::Char('n') => self.dialog = None,
                // Not j and k: they move in the list, and may still be on their way. And what
                // cannot be read cannot be agreed to.
                KeyCode::Char('h' | 'l' | 'y' | 't') | KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::Enter if !self.asked.get() => {}
                KeyCode::Char('h' | 'l') | KeyCode::Left | KeyCode::Right | KeyCode::Tab => {
                    let all = Choice::ALL;
                    let at = all.iter().position(|c| c == choice).unwrap_or(0);
                    *choice = match key {
                        KeyCode::Tab => all[(at + 1) % all.len()],
                        KeyCode::Char('h') | KeyCode::Left => all[at.saturating_sub(1)],
                        _ => all[(at + 1).min(all.len() - 1)],
                    };
                }
                KeyCode::Char('y') => *choice = Choice::Delete,
                KeyCode::Char('t') if Choice::Trash.is_there(trash) => *choice = Choice::Trash,
                KeyCode::Enter if !choice.is_there(trash) => {}
                KeyCode::Enter if *choice != Choice::No => {
                    let (victims, choice) = (std::mem::take(victims), *choice);
                    self.dialog = None;
                    (self.goes, self.moves) = (victims.iter().map(|v| v.item).collect(), choice == Choice::Trash);
                    return if choice == Choice::Trash { Action::Trash(victims) } else { Action::Delete(victims) };
                }
                KeyCode::Enter => self.dialog = None,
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

    /// Shows what grew since an older scan, that first.
    pub fn compare(&mut self, since: Since) {
        self.since = Some(since);
        self.sort = Sort::Frees;
        self.list();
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
            self.measure();
            self.select(i);
        }
    }

    fn list_key(&mut self, key: KeyEvent) -> Action {
        if self.shelf.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('q' | 'h' | '<' | 'T') => return Action::Back,
                KeyCode::Char('z') => return self.put_back(),
                KeyCode::Char('e') => {
                    // Marked or not.
                    self.set_marks(BTreeSet::new());
                    return self.ask_delete(self.rows.clone());
                }
                KeyCode::Right | KeyCode::Enter | KeyCode::Char('l' | '/' | 'f' | 'D' | 'b') => return Action::None,
                KeyCode::Char('*') if self.simple => {
                    self.mark_all();
                    return Action::None;
                }
                _ => {}
            }
        }
        if self.saved && matches!(key.code, KeyCode::Delete | KeyCode::Char('d' | 'z' | 'T' | 'r' | 'b' | 'D' | ' ' | '*')) {
            self.message = Some("Saved scan".into());
            return Action::None;
        }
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
            KeyCode::Char('*') => self.mark_all(),
            KeyCode::Char('d') | KeyCode::Delete => return self.ask_delete(self.chosen()),
            KeyCode::Char('T') => return Action::OpenTrash,
            KeyCode::Char('z') if self.read_only => self.message = Some("Read-only mode".into()),
            KeyCode::Char('z') => {
                // Somebody else may have emptied the trash.
                self.undo.iter_mut().for_each(|moved| moved.retain(Moved::is_there));
                self.undo.retain(|moved| !moved.is_empty());
                match self.undo.pop() {
                    Some(last) => return Action::PutBack(last, Outcome::default()),
                    None => self.message = Some("Nothing to undo".into()),
                }
            }
            KeyCode::Char('r') => return Action::Rescan(self.dir),
            KeyCode::Char('b') if !self.shell => self.message = Some("Read-only mode".into()),
            KeyCode::Char('b') => return Action::Shell(self.tree.full_path(self.dir)),
            _ => {}
        }
        Action::None
    }

    fn mark_all(&mut self) {
        let mut marks = std::mem::take(&mut self.marks);
        if self.rows.iter().all(|r| marks.contains(r)) {
            marks.retain(|m| !self.rows.contains(m));
        } else {
            marks.extend(&self.rows);
        }
        self.set_marks(marks);
    }

    /// What is marked, or the selected item.
    fn chosen(&self) -> Vec<Item> {
        if self.marks.is_empty() { self.selected().into_iter().collect() } else { self.marks.iter().copied().collect() }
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
        self.with_all = if items.len() < 2 { HashMap::new() } else { outer.iter().copied().zip(self.tree.each(&outer, &outer).iter().map(|s| s.with_all)).collect() };
        self.marks = marks;
    }

    /// Checks that these still are what was scanned.
    fn ask_delete(&mut self, items: Vec<Item>) -> Action {
        if self.read_only {
            self.message = Some("Read-only mode".into());
            return Action::None;
        }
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
                    refused.keep(self.place_of(item), reason(&e));
                    self.marks.remove(&item);
                }
            }
        }
        if refused.kept_count > 0 {
            // `e` marks nothing, and the next `d` is about what can go.
            if self.shelf.is_some() && self.marks.is_empty() {
                self.marks = victims.iter().map(|v| v.item).collect();
            }
            self.refuse(refused);
            return Action::None;
        }
        if victims.is_empty() { Action::None } else { Action::Look(victims) }
    }

    /// The next `d` asks about the rest.
    fn refuse(&mut self, refused: Outcome) {
        self.set_marks(self.marks.clone());
        self.dialog = Some(Dialog::Kept { title: "Cannot delete", out: refused, done: String::new() });
    }

    /// Asks about a delete, with what the new look at the files found.
    pub fn ask(&mut self, victims: Vec<Victim>, mut seen: Seen) {
        let locked = std::mem::take(&mut seen.locked);
        self.tree.update(&[], Vec::new(), seen);
        let there = |v: &Victim| !self.tree.entry(v.item).has(flag::GONE);
        let (mut victims, gone): (Vec<Victim>, Vec<Victim>) = victims.into_iter().partition(there);
        let mut refused = Outcome::default();
        for v in gone {
            self.marks.remove(&v.item);
            refused.keep(self.place_of(v.item), "changed since the scan".into());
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
        let from = if self.simple { self.names_from(&victims) } else { ROOT };
        let with = if shared > 0 { self.used_by(&items, from).0 } else { Vec::new() };
        let goes = self.tree.without(&items, &locked);
        let sum = self.tree.together(&goes);
        let (open, files) = self.tree.open(&goes);
        let programs = if open > 0 { volume::programs_with(&files.iter().map(|i| self.tree.identity(*i)).map(|(dev, ino, _)| (dev, ino)).collect()) } else { Vec::new() };
        let folders: BTreeSet<Item> = locked.iter().filter_map(|i| self.tree.item_of(i.dir)).collect();
        let held = if locked.is_empty() { 0 } else { (all.frees + all.maybe).saturating_sub(sum.frees + sum.maybe) };
        let rest = Rest {
            shared: (shared, first(with.into_iter().map(|(name, _)| name).collect())),
            open: (open, first(programs)),
            locked: (held, first(folders.into_iter().map(|i| self.path_from(from, i)).filter(|name| !name.is_empty()).collect())),
        };
        if !self.marks.is_empty() {
            self.marked = sum;
        }
        let each = self.tree.each(&items, &goes);
        let offer = || self.bins.offer(&self.tree, &items, &locked).map(|()| self.bins.once_emptied(&self.tree, &items, sum));
        let trash = self.shelf.is_none().then(offer);
        self.dialog = Some(Dialog::Confirm { sum, victims, each, choice: Choice::No, trash, rest });
    }

    /// Paths in a message start at the scanned folder, but there is none for the trash.
    pub(crate) fn whole_in_trash(&self, path: &Path) -> PathBuf {
        if self.shelf.is_some() { self.tree.root.join(path) } else { path.to_owned() }
    }

    /// The path of an item in a message. In the trash it is where it was.
    fn place_of(&self, i: Item) -> PathBuf {
        self.shelf.as_ref().and_then(|shelf| shelf.was(&self.tree, i)).unwrap_or_else(|| self.whole_in_trash(&self.tree.path(i)))
    }

    /// Notes that something came or went. `new` is what `trash::changes` found, and `seen` is of
    /// `look::after_change`.
    pub fn changed(&mut self, gone: &[Item], new: Vec<(u32, Tree)>, seen: Seen) {
        self.tree.update(gone, new, seen);
        self.list_the_rest();
    }

    /// Says what was deleted, after `changed`. The user already knows about the first `known`
    /// things that stayed.
    pub fn deleted(&mut self, victims: &[Victim], out: Outcome, known: u64) {
        let done = if !out.gone.is_empty() {
            let open = if out.open > 0 { format!(", {} open", text::size(out.open)) } else { String::new() };
            format!("Deleted {}, {} freed{open}", self.what_went(victims, &out.gone), text::frees(out.frees, out.maybe))
        } else if victims.iter().all(|v| out.missing.contains(&v.item)) {
            "Already gone".into()
        } else {
            "Nothing deleted".into()
        };
        self.say("Not deleted", out, done, known);
    }

    /// Says what was moved to the trash, after `changed`. `known` as in `deleted`.
    pub fn trashed(&mut self, victims: &[Victim], out: Outcome, moved: Vec<Moved>, known: u64) {
        // Also what changed on the way and could not be moved back.
        let there: HashSet<&Path> = moved.iter().map(|m| &*m.from).collect();
        let went: Vec<Item> = victims.iter().filter(|v| there.contains(&*self.tree.root.join(&v.path))).map(|v| v.item).collect();
        let mut done = "Nothing moved".to_owned();
        if !moved.is_empty() {
            let what = self.what_went(victims, &went);
            done = format!("Moved {what} to the trash, 0 B freed");
            self.just_moved = Some(format!("Trashed {what}, 0 B freed"));
            self.undo.push(moved);
        }
        self.say("Not moved", out, done, known);
    }

    /// Says what is back where it was, after `changed`. What is in `out` is not.
    pub fn back_again(&mut self, back: &[Moved], out: Outcome) {
        let mut listed = Paths::new(&self.tree);
        let items: HashSet<Item> = back.iter().filter_map(|m| listed.listed(&m.from)).collect();
        if let Some(at) = self.rows.iter().position(|i| items.contains(i)) {
            self.cursor = at;
        }
        let all = back.len() as u64 + out.kept_count;
        let done = match back {
            [] => "Still in the trash".into(),
            _ if out.kept_count > 0 => format!("Put back {} of {} items", text::exact(back.len() as u64), text::exact(all)),
            [m] => format!("Put back {}{}", text::name(m.from.file_name().unwrap_or_default()), if m.identity.is_folder() { "/" } else { "" }),
            _ => format!("Put back {} items", text::exact(back.len() as u64)),
        };
        self.say("Not put back", out, done, 0);
    }

    /// Lists again after something went. The selection stays where it was, or goes to the next
    /// item that is left.
    fn list_the_rest(&mut self) {
        self.goes.clear();
        self.moves = false;
        let next = self.rows.iter().skip(self.cursor).chain(self.rows[..self.cursor.min(self.rows.len())].iter().rev());
        let next = next.copied().find(|i| !self.tree.dirs[i.dir as usize].gone && !self.tree.entry(*i).has(flag::GONE));
        self.about = None;
        self.set_marks(BTreeSet::new());
        let dir = self.tree.nearest(self.dir);
        if dir != self.dir {
            (self.dir, self.cursor, self.top) = (dir, 0, 0);
        }
        self.list();
        if let Some(i) = next {
            self.select(i);
        }
        self.refresh_space();
    }

    /// The name of the only item, or how many of them went.
    fn what_went(&self, victims: &[Victim], gone: &[Item]) -> String {
        let gone: HashSet<Item> = gone.iter().copied().collect();
        let went = victims.iter().filter(|v| gone.contains(&v.item)).count();
        match victims {
            [v] => {
                let slash = if v.identity.is_folder() { "/" } else { "" };
                let part = if went == 0 { "part of " } else { "" };
                format!("{part}{}{slash}", text::name(self.place_of(v.item).file_name().unwrap_or_default()))
            }
            _ if went == victims.len() => format!("{} items", text::exact(went as u64)),
            _ => format!("{} of {} items", text::exact(went as u64), text::exact(victims.len() as u64)),
        }
    }

    fn say(&mut self, title: &'static str, mut out: Outcome, done: String, known: u64) {
        out.kept.iter_mut().for_each(|(path, _)| *path = self.whole_in_trash(path));
        if out.kept_count > known {
            self.dialog = Some(Dialog::Kept { title, out, done });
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
