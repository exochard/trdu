//! Drawing. At the top a strip for every folder on the way here, each one the blue part
//! of the strip above it, enlarged. Below them the list.
//!
//! The colours are those the terminal has for blue and red, so they suit its ground: blue is where
//! you are, red is what a delete takes. What a bar says is in its line, not in its colour.

use std::collections::HashSet;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Widget};

use super::{App, Choice, Dialog, Graph, Rest, Sort, shelf, simple};
use crate::delete::Victim;
use crate::text;
use crate::tree::{Entry, Item, ROOT, Together, Totals, Tree, flag};

pub(super) type Keys = &'static [(&'static str, &'static str)];
const HELP: [(&str, Keys); 5] = [
    (
        "Browse",
        &[
            ("↑ k  ↓ j", "up, down"),
            ("→ l  Enter", "open"),
            ("← h  <", "back"),
            ("PgUp PgDn", "page up, down"),
            ("Home  End G", "first, last"),
            ("", ""),
            ("s", "sort by size on disk"),
            ("F", "sort by Frees"),
            ("n", "sort by name"),
            ("C", "sort by items"),
            ("M", "sort by modified"),
            ("t", "folders first"),
        ],
    ),
    (
        "Find and delete",
        &[
            ("f", "all files below, by size"),
            ("/", "filter"),
            ("", "  cache         in the name"),
            ("", "  *.iso         name pattern"),
            ("", "  >100M  <1G    larger, smaller than"),
            ("", "  >30d  <2w     older, newer than (h d w y)"),
            ("", "  !word         not in the name"),
            ("Esc", "clear filter, then marks"),
            ("", ""),
            ("Space", "mark"),
            ("*", "mark all"),
            ("d", "trash or delete marked, or this one"),
            ("z", "undo a move to the trash"),
            ("T", "open the trash"),
        ],
    ),
    (
        "View",
        &[
            ("u", "show Frees"),
            ("c", "show items"),
            ("m", "show modified"),
            ("e", "show hidden files"),
            ("g", "graph, percent, both, none"),
            ("a", "on disk, apparent size"),
            ("v", "simple view"),
            ("i", "details"),
            ("D", "size, used, free"),
            ("r", "rescan"),
            ("b", "shell here"),
            ("q", "quit"),
        ],
    ),
    SIGNS,
    (
        "About",
        &[
            ("trdu", concat!("True Disk Usage ", env!("CARGO_PKG_VERSION"))),
            ("", ""),
            ("ncdu", "by Yorhel, dev.yorhel.nl/ncdu"),
            ("", "The keys and the rules for deleting are ncdu's."),
        ],
    ),
];
const SIGNS: (&str, Keys) = (
        "Signs",
        &[
            ("blue", "the way here"),
            ("red", "marked, or about to go"),
            ("━  ╍  ─", "bar: frees, may free, stays shared"),
            ("≤  ≥", "at most, at least"),
            ("", "shared data counts in each folder, once in the total"),
            ("*", "marked"),
            ("H  S", "hard link, shared data"),
            ("@", "symlink, socket, device"),
            ("e", "empty folder"),
            (">", "other mount, not counted"),
            ("!  .", "unreadable, unreadable inside"),
        ],
);
pub(super) const TRASH_KEYS: Keys = &[
    ("↑  ↓", "move"),
    ("Space", "mark"),
    ("*", "mark all"),
    ("z", "put back marked, or this one"),
    ("d", "delete marked, or this one"),
    ("e", "empty the trash"),
    ("r", "scan again"),
    ("v", "other view"),
    ("Esc", "back"),
];

/// The help pages of the advanced view.
pub(super) fn help_of(trash: bool) -> &'static [(&'static str, Keys)] {
    if trash { &[("Trash", TRASH_KEYS), SIGNS] } else { &HELP }
}

/// Text that steps back but still has to be read.
pub(super) const SOFT: Style = Style::new().fg(Color::Indexed(245));
pub(super) const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
pub(super) const PLAIN: Style = Style::new();
/// Lines of a strip and of a bar: where you are, what a delete takes, and all else.
const HERE: Style = BOLD.fg(Color::Blue);
const GOES: Style = BOLD.fg(Color::Red);
const REST: Style = SOFT;
/// A bar, from left to right: frees, may free, stays.
pub(super) const LINES: [&str; 3] = ["━", "╍", "─"];

const MIB: u64 = 1 << 20;

/// Small sizes step back.
pub(super) fn weight(bytes: u64) -> Style {
    if bytes < MIB { SOFT } else { PLAIN.fg(Color::Reset) }
}

/// The length of a bar in half cells.
pub(super) fn halves(size: u64, most: u64, width: u16) -> u16 {
    ((size as f64 / most.max(1) as f64 * width as f64 * 2.).round() as u16).min(width * 2)
}

/// A line as long as a size, to half a cell.
pub(super) fn bar(buf: &mut Buffer, (x, y): (u16, u16), width: u16, (size, frees, maybe): (u64, u64, u64), most: u64, color: Color) {
    let full = halves(size, most, width);
    let (certain, likely) = (halves(frees, most, width), halves(frees + maybe, most, width));
    for at in (0..full).step_by(2) {
        let part = if at < certain { 0 } else if at < likely { 1 } else { 2 };
        let line = if at + 1 < full { LINES[part] } else { ["╸", "╸", "╴"][part] };
        buf.set_string(x + at / 2, y, line, if part == 2 { SOFT } else { PLAIN.fg(color) });
    }
}

/// The cursor: the name in reverse, in the colour of what it is, with a cell on either side.
pub(super) fn cursor(buf: &mut Buffer, y: u16, (from, to): (u16, u16), goes: bool) {
    let style = (if goes { GOES } else { HERE }).add_modifier(Modifier::REVERSED);
    buf.set_style(Rect { x: from - 1, y, width: to + 1 - (from - 1), height: 1 }.intersection(buf.area), style);
}

/// A size at the right end of its column, its `≤` or `≥` in grey right before it.
pub(super) fn sized(buf: &mut Buffer, x: u16, y: u16, columns: u16, shown: &str, style: Style) {
    let number = shown.trim_start_matches(['≤', '≥', ' ']);
    let at = x + columns - width(shown);
    buf.set_string(at, y, shown, SOFT);
    buf.set_string(x + columns - width(number), y, number, style);
}

/// What comes back, in words that need no sign: `4.2 to 5.3 GiB`.
pub(super) fn back(certain: u64, maybe: u64) -> String {
    let most = certain + maybe;
    if text::matters(certain, most) { text::range(certain, most) } else { text::size(certain) }
}

pub(super) fn width(s: &str) -> u16 {
    text::width(s) as u16
}

/// Writes at the right end of a row if `from` leaves room for it.
pub(super) fn right(buf: &mut Buffer, area: Rect, y: u16, from: u16, text: &str, style: Style) {
    let w = width(text);
    if from + 1 + w <= area.right() {
        buf.set_string(area.right() - w, y, text, style);
    }
}

/// The answer that is chosen, and whether there is a trash (`Dialog::Confirm`).
pub(super) type Chosen<'a> = (Choice, &'a Option<Result<Together, String>>);

/// How the screen is divided.
struct Parts {
    /// Strips to show, as positions in `App::levels`. `None` is the whole disk.
    strips: Vec<Option<usize>>,
    /// A free line above each strip but the first.
    gap: u16,
    list: Rect,
}

/// A block of a strip.
struct Part<'a> {
    name: std::borrow::Cow<'a, str>,
    size: u64,
    style: Style,
}

impl App {
    pub fn draw(&mut self, frame: &mut Frame) {
        self.space_changed();
        let area = frame.area();
        let list = self.parts(area).list;
        self.page = if self.simple { simple::page(area) } else { list.height.max(1) as usize };
        self.top = self.top.min(self.rows.len().saturating_sub(self.page));
        self.top = self.top.clamp((self.cursor + 1).saturating_sub(self.page), self.cursor);
        if let Some(Dialog::Help { page, top }) = &mut self.dialog {
            let (lines, room) = match self.simple {
                true => (simple::help_length(self.shelf.is_some()), simple::window_in(area).height.saturating_sub(2)),
                false => (help_of(self.shelf.is_some())[*page].1.len(), list.height),
            };
            *top = (*top).min(lines.saturating_sub(room as usize));
        }
        self.paint(frame);
    }

    /// The list, and beside it what is in the selected folder, if there is room for both.
    pub(super) fn split(&self, area: Rect) -> (Rect, Option<Rect>) {
        // Paths, and the folders that things in the trash were in, need all of it.
        if self.flat || self.shelf.is_some() || area.width < if self.simple { 140 } else { 200 } {
            return (area, None);
        }
        let inside = (area.width / 3).clamp(50, 64);
        let left = area.width - inside;
        (Rect { width: left, ..area }, Some(Rect { x: area.x + left, width: inside - 1, ..area }))
    }

    fn parts(&self, area: Rect) -> Parts {
        // Below the strips: a free line, the heads, the rows, who shares, the totals.
        // A window needs more lines than a list can do with.
        let least = if self.dialog.is_some() { 13 } else { 3 };
        let room = area.height.saturating_sub(4 + (area.height / 3).max(least)) as usize;
        let disk = self.space.is_some() as usize;
        let all: Vec<Option<usize>> = (0..disk).map(|_| None).chain((0..self.levels.len()).map(Some)).collect();
        let fit = room / 2;
        let strips = match all.len() {
            n if n <= fit => all,
            // The disk and the nearest folders matter most.
            n if fit >= 3 => all[..1].iter().chain(&all[n + 1 - fit..]).copied().collect(),
            n => all[n - fit.min(n)..].to_vec(),
        };
        let gap = (strips.len() * 3 <= room + 1) as u16;
        let n = strips.len() as u16;
        let used = if n == 0 { 1 } else { n * 2 + (n - 1) * gap };
        let y = area.y + used + 1 + (area.height > 11) as u16;
        Parts { strips, gap, list: Rect { y, height: area.bottom().saturating_sub(y + 2), ..self.split(area).0 } }
    }

    /// Where a window goes: from the strips to the last line, or everywhere if that is low.
    pub(crate) fn window_in(&self, area: Rect) -> Rect {
        let list = self.parts(area).list;
        let below = if self.simple { simple::window_in(self.split(area).0) } else { Rect { y: list.y - 1, height: list.height + 2, ..list } };
        if below.height < 7 { self.split(area).0 } else { below }
    }

    /// Draws without moving anything, so it also works while a delete reads the tree.
    pub(crate) fn paint(&self, frame: &mut Frame) {
        self.asked.set(false);
        let area = frame.area();
        if area.height < 8 || area.width < 24 {
            frame.render_widget("Window too small", frame.area());
            return;
        }
        if self.simple {
            self.paint_simple(frame, area);
        } else {
            let buf = frame.buffer_mut();
            let parts = self.parts(area);
            self.strips(buf, area, &parts);
            let list = parts.list;
            if self.dialog.is_some() {
                // Everything between the strips and the last line.
                self.dialog(buf, Rect { y: list.y - 1, height: list.height + 2, ..list });
            } else {
                self.heads(buf, list);
                self.rows_in(buf, list);
                self.beside(buf, area, list);
                self.about_line(buf, Rect { y: area.bottom() - 2, height: 1, ..area });
            }
            self.footer(buf, area);
        }
        if self.typing && self.dialog.is_none() {
            let x = 9 + width(&self.line);
            frame.set_cursor_position((x.min(area.right() - 1), area.bottom() - 1));
        }
    }

    fn strips(&self, buf: &mut Buffer, area: Rect, parts: &Parts) {
        let inner = Rect { x: area.x + 1, width: area.width - 2, ..area };
        let mut y = area.y;
        let current = self.levels.len() - 1;
        if parts.strips.is_empty() {
            self.title(buf, inner, y, current, true);
        }
        let mut above = None;
        for at in &parts.strips {
            match at {
                None => self.disk(buf, inner, y),
                Some(n) => {
                    let follows = *n == 0 || above == Some(Some(n - 1));
                    self.title(buf, inner, y, *n, !follows);
                    self.strip(buf, Rect { y: y + 1, height: 1, ..inner }, &self.blocks(*n), if inner.width < 40 { 3 } else { 7 });
                }
            }
            above = Some(*at);
            y += 2 + parts.gap;
        }
    }

    /// Name and size of a folder on the way here. `whole` writes its path from the root.
    fn title(&self, buf: &mut Buffer, area: Rect, y: u16, n: usize, whole: bool) {
        let level = &self.levels[n];
        let t = self.totals_of(level.dir);
        let mut size = if self.apparent { text::size(t.apparent) } else { text::disk(t.disk, t.at_most) };
        if n + 1 == self.levels.len() && self.compares() && self.grown.1 != 0 {
            size = format!("{size}  {}", text::grown(self.grown.1));
        }
        let note = if n + 1 == self.levels.len() { self.note() } else { String::new() };
        let room = (area.width as usize).saturating_sub(text::width(&size) + text::width(&note) + 4);
        let name = match n {
            _ if self.shelf.is_some() => "Trash".into(),
            0 => text::name(self.tree.root.as_os_str()),
            _ if whole => text::name(self.tree.dir_path(level.dir).as_os_str()),
            _ => self.tree.item_of(level.dir).map_or(String::new(), |i| text::name(self.tree.name(i))),
        };
        let (x, _) = buf.set_stringn(area.x, y, text::keep_end(&name, room), room, BOLD);
        buf.set_stringn(x + 2, y, size, (area.right().saturating_sub(x + 2)) as usize, SOFT);
        right(buf, area, y, x + 12, &note, PLAIN);
    }

    /// All that is in a folder, or in the trash.
    pub(super) fn totals_of(&self, dir: u32) -> Totals {
        let Some(shelf) = &self.shelf else { return self.tree.dirs[dir as usize].totals };
        let sum = |of: fn(&Tree, Item) -> u64| self.rows.iter().map(|i| of(&self.tree, *i)).sum::<u64>();
        let at_most = sum(|tree, i| tree.at_most(i)).min(shelf.sum.disk);
        let errors = |i: &Item| self.tree.dirs.get(self.tree.entry(*i).dir as usize).map_or(0, |d| d.totals.errors);
        Totals { disk: shelf.sum.disk, frees: shelf.sum.frees, maybe: shelf.sum.maybe, at_most, apparent: sum(|tree, i| tree.apparent(tree.entry(i))), items: shelf.items as u32, errors: self.rows.iter().map(errors).sum(), ..Totals::default() }
    }

    /// What the list is narrowed or widened to.
    pub(super) fn note(&self) -> String {
        let found = text::count((self.rows.len() + self.more) as u64);
        match (self.flat, self.filter.is_empty()) {
            (_, false) if !self.typing => format!("filter {}, {found} found", text::keep_end(&self.line, 30)),
            (true, _) => format!("all files, {found}"),
            _ => String::new(),
        }
    }

    /// The first strip: the whole filesystem with this scan in it.
    fn disk(&self, buf: &mut Buffer, area: Rect, y: u16) {
        let Some(space) = self.space else { return };
        let (free, style) = self.free_after();
        let device = self.tree.mount(self.space_of()).map_or("", |m| m.source.rsplit('/').next().unwrap_or_default());
        let (x, _) = buf.set_stringn(area.x, y, device, area.width as usize / 2, BOLD);
        buf.set_string(x + 2, y, text::size(space.size), SOFT);
        right(buf, area, y, x + 12, &free, style);

        let name = match &self.shelf {
            Some(_) => "Trash".into(),
            None => text::name(self.tree.root.file_name().unwrap_or(self.tree.root.as_os_str())),
        };
        // All three stay visible with their names, however little one of them is.
        let part = |name: String, size: u64, style| {
            let columns = width(&name).min(area.width / 4).max(5) + 4;
            let least = (space.size as f64 * columns as f64 / area.width as f64) as u64;
            Part { name: name.into(), size: size.max(least), style }
        };
        let blocks = [
            part("other".into(), space.used.saturating_sub(self.here.1), REST),
            part(name, self.here.1, HERE),
            part("free".into(), space.free + space.reserved, PLAIN),
        ];
        self.strip(buf, Rect { y: y + 1, height: 1, ..area }, &blocks, 2);
    }

    /// Free space, now and after a delete of what is marked or asked about.
    pub(super) fn free_after(&self) -> (String, Style) {
        let Some(space) = self.space else { return Default::default() };
        let disk = |dir: u32| self.tree.dirs[dir as usize].filesystem;
        let on = |i: &Item| if self.tree.entry(*i).is_dir() { self.tree.entry(*i).dir } else { i.dir };
        let same = |i: &Item| disk(on(i)) == disk(self.space_of());
        // What goes on another disk makes no space on this one.
        let (sum, counts) = match &self.dialog {
            // A move makes none at all.
            Some(Dialog::Confirm { choice: Choice::Trash, .. }) => (Together::default(), false),
            None if self.moves => (Together::default(), false),
            Some(Dialog::Confirm { sum, victims, .. }) => (*sum, victims.iter().all(|v| same(&v.item))),
            _ => (self.marked, self.marks.iter().all(same)),
        };
        let (frees, maybe) = if counts { (sum.frees, sum.maybe) } else { (0, 0) };
        let now = text::size(space.free);
        let least = space.free + frees;
        let range = self.simple && text::matters(frees, frees + maybe);
        let after = if range { text::range(least, least + maybe) } else { text::size(least) };
        if now != after { (format!("{now} free, {after} after"), PLAIN) } else { (format!("{now} free"), SOFT) }
    }

    fn blocks(&self, n: usize) -> Vec<Part<'_>> {
        let level = &self.levels[n];
        let here = match self.levels.get(n + 1) {
            Some(next) => self.tree.item_of(next.dir),
            None if self.shelf.is_some() => self.selected(),
            None => self.selected().map(|i| self.tree.child_holding(level.dir, i)),
        };
        let goes: HashSet<Item> = match &self.dialog {
            Some(Dialog::Confirm { victims, .. }) => victims.iter().map(|v| v.item).collect(),
            _ => self.goes.iter().copied().collect(),
        };
        let style = |i: Item| match () {
            _ if self.marks.contains(&i) || goes.contains(&i) => GOES,
            _ if Some(i) == here => HERE,
            _ => REST,
        };
        level.blocks.iter().map(|b| Part { name: self.name_of(b.item).into(), size: b.size, style: style(b.item) }).collect()
    }

    /// Its name alone. In the trash it is the one it had.
    pub(super) fn name_of(&self, i: Item) -> String {
        self.shelf.as_ref().map_or_else(|| text::name(self.tree.name(i)), |shelf| shelf.name(&self.tree, i).0)
    }

    /// Names side by side, each with a line as long as its part of the sum.
    /// The ones too narrow for `least` columns of their names share the last block, which has room for its own.
    fn strip(&self, buf: &mut Buffer, area: Rect, blocks: &[Part], least: u16) {
        let sum: u64 = blocks.iter().map(|b| b.size).sum();
        if sum == 0 {
            return;
        }
        let column = |v: u64| (v as f64 / sum as f64 * area.width as f64).round() as u16;
        let starts: Vec<u16> = blocks.iter().scan(0, |before, b| Some(column(std::mem::replace(before, *before + b.size)))).collect();
        let needs = |name: &str| width(name).min(least) + 1;
        let label = |n: usize| if n + 1 == blocks.len() { blocks[n].name.to_string() } else { format!("{} more", text::count((blocks.len() - n) as u64)) };
        let last = |n: usize| starts[n].min(area.width.saturating_sub(needs(&label(n))));
        let fits = |n: usize, end: u16| end.saturating_sub(starts[n] + 1) >= needs(&blocks[n].name);
        // The first of those in the last block.
        let mut n = (0..blocks.len() - 1).find(|n| !fits(*n, starts[n + 1])).unwrap_or(blocks.len() - 1);
        while n > 0 && !fits(n - 1, last(n)) {
            n -= 1;
        }
        for (at, b) in blocks[..n].iter().enumerate() {
            let end = if at + 1 == n { last(n) } else { starts[at + 1] };
            Self::block(buf, area, starts[at], end - 1, b);
        }
        let rest = &blocks[n..];
        // The way here or red shows also when it is one of many.
        let style = [GOES, HERE].into_iter().find(|s| rest.iter().any(|b| b.style == *s)).unwrap_or(rest[0].style);
        let all = Part { name: label(n).into(), size: 0, style };
        Self::block(buf, area, last(n), area.width, &all);
    }

    fn block(buf: &mut Buffer, area: Rect, from: u16, to: u16, b: &Part) {
        let room = to.saturating_sub(from) as usize;
        let name = if text::width(&b.name) <= room { b.name.to_string() } else { text::keep_start(&b.name, room) };
        let (x, _) = buf.set_stringn(area.x + from, area.y, name, room, b.style);
        // Free space has none.
        let line = match b.style {
            PLAIN => " ",
            REST => LINES[2],
            _ => LINES[0],
        };
        for x in x + 1..area.x + to {
            buf.set_string(x, area.y, line, b.style.remove_modifier(Modifier::BOLD));
        }
    }

    fn heads(&self, buf: &mut Buffer, list: Rect) {
        let c = self.columns(list.width);
        let mut head = |x: u16, columns: u16, name: &str, sort: Sort| {
            let active = self.sorted() == sort;
            let up = self.reverse != (sort == Sort::Name);
            let arrow = if !active { "" } else if up { "↑ " } else { "↓ " };
            let label = format!("{arrow}{name}");
            buf.set_stringn(list.x + x + columns.saturating_sub(width(&label)), list.y - 1, label, columns as usize, if active { BOLD } else { SOFT });
        };
        head(c.size, 11, if self.apparent { "Apparent" } else { "On disk" }, Sort::Size);
        if c.frees > 0 {
            head(c.frees, 12, if self.compares() { "Grew" } else { "Frees" }, Sort::Frees);
        }
        if c.items > 0 {
            head(c.items, 7, "Items", Sort::Items);
        }
        if c.date > 0 {
            head(c.date, 10, if self.shelf.is_some() { "Deleted" } else { "Modified" }, Sort::Date);
        }
        if self.sort == Sort::Name {
            head(c.name, 6, "Name", Sort::Name);
        }
    }

    /// Where each column starts; 0 for one that is off or does not fit.
    fn columns(&self, width: u16) -> Columns {
        let mut c = Columns { size: 3, ..Columns::default() };
        let mut x = 14;
        // Names keep room, and paths more of it.
        let names = if self.flat { 50 } else { 20 };
        let mut left = width.saturating_sub(x + 1 + names);
        let left = &mut left;
        let fits = |left: &mut u16, on: bool, columns: u16| {
            let fits = on && columns + 1 < *left;
            *left -= if fits { columns + 2 } else { 0 };
            if fits { columns } else { 0 }
        };
        // The bar takes what the numbers leave.
        let frees = fits(left, self.show_frees && !self.apparent, 12);
        let percent = fits(left, matches!(self.graph, Graph::Percent | Graph::Both), 6);
        // In the trash, the folders matter more.
        let room = self.shelf.is_none() || *left >= 30;
        let items = fits(left, self.show_items && !self.flat && room, 7);
        let date = fits(left, self.show_date, 10);
        let most = if *left >= 10 { (width / 6).clamp(8, 24).min(*left - 3) + 2 } else { 0 };
        let bar = fits(left, matches!(self.graph, Graph::Bar | Graph::Both), most);
        c.bar_width = bar.saturating_sub(2);
        let mut place = |columns: u16| {
            let at = x + 1;
            x += if columns > 0 { columns + 2 } else { 0 };
            if columns > 0 { at } else { 0 }
        };
        (c.frees, c.percent, c.bar, c.items, c.date) = (place(frees), place(percent), place(bar), place(items), place(date));
        c.name = x + 2;
        c
    }

    fn rows_in(&self, buf: &mut Buffer, area: Rect) {
        if self.rows.is_empty() {
            let text = if self.filter.is_empty() { "Empty" } else { "No matches" };
            buf.set_string(area.x + 3, area.y, text, SOFT);
            return;
        }
        let mut c = self.columns(area.width);
        c.folder = self.folders_at(area.x + c.name, area.right());
        let largest = self.rows.iter().map(|r| self.size(self.tree.entry(*r))).max().unwrap_or(0).max(1);
        let here = self.totals_of(self.dir);
        let whole = if self.apparent { here.apparent } else { here.disk }.max(1);
        let visible: Vec<(usize, Item)> = self.rows.iter().copied().enumerate().skip(self.top).take(area.height as usize).collect();
        let paths = if self.flat {
            let room = (area.width - c.name) as usize;
            text::keep_apart(&visible.iter().map(|(_, i)| self.path_here(*i)).collect::<Vec<_>>(), room.saturating_sub(1))
        } else {
            Vec::new()
        };
        for (((n, i), y), at) in visible.into_iter().zip(area.y..).zip(0..) {
            let row = Rect { y, height: 1, ..area };
            self.one_row(buf, row, (i, n == self.cursor), &c, (largest, whole), paths.get(at));
        }
    }

    fn one_row(&self, buf: &mut Buffer, area: Rect, (i, here): (Item, bool), c: &Columns, (largest, whole): (u64, u64), path: Option<&String>) {
        let (e, y) = (self.tree.entry(i), area.y);
        let size = self.size(e);
        let frees = self.tree.frees(i);
        let marked = self.marks.contains(&i);
        if marked {
            buf.set_string(area.x, y, "*", BOLD.fg(Color::Red));
        }
        let (sign, style) = self.sign(e);
        buf.set_string(area.x + 1, y, sign, style);

        let shown = if self.apparent { text::size(size) } else { text::disk(size, self.tree.at_most(i)) };
        sized(buf, area.x + c.size, y, 11, &shown, weight(size));
        if c.frees > 0 {
            let (certain, maybe) = frees;
            let grew = self.grew(i);
            match self.compares() {
                true => sized(buf, area.x + c.frees, y, 12, &text::grown(grew), weight(grew.unsigned_abs())),
                false => sized(buf, area.x + c.frees, y, 12, &text::frees(certain, maybe), weight(if certain == 0 { maybe } else { certain })),
            }
        }
        if c.percent > 0 {
            buf.set_string(area.x + c.percent, y, format!("{:>5.1}%", size as f64 * 100.0 / whole as f64), SOFT);
        }
        if c.bar > 0 {
            let (certain, maybe) = if self.apparent { (size, 0) } else { frees };
            bar(buf, (area.x + c.bar, y), c.bar_width, (size, certain, maybe), largest, if marked { Color::Red } else { Color::Blue });
        }
        if c.items > 0 && e.is_dir() {
            buf.set_string(area.x + c.items, y, format!("{:>7}", text::count(self.item_count(e))), SOFT);
        }
        if c.date > 0 {
            let date = self.shelf.as_ref().map_or_else(|| text::date(e.mtime), |shelf| shelf.deleted(i).chars().take(10).collect());
            buf.set_string(area.x + c.date, y, date, SOFT);
        }

        let x = area.x + c.name;
        let room = (area.right() - x) as usize;
        let style = match e {
            _ if marked => BOLD.fg(Color::Red),
            e if e.is_dir() => BOLD,
            e if e.has(flag::SPECIAL) => SOFT,
            _ => Style::new(),
        };
        if let Some(path) = path {
            let (folder, name) = path.rfind('/').map_or(("", path.as_str()), |at| path.split_at(at + 1));
            let (x, _) = buf.set_stringn(x, y, folder, room, SOFT);
            let slash = if e.is_dir() { "/" } else { "" };
            let (end, _) = buf.set_stringn(x, y, format!("{name}{slash}"), (area.right() - x) as usize, style);
            if here {
                cursor(buf, y, (x, end), marked);
            }
        } else {
            let slash = if e.is_dir() { "/" } else { "" };
            let (end, _) = buf.set_stringn(x, y, format!("{}{slash}", text::keep_both(&self.name_of(i), room.saturating_sub(slash.len()))), room, style);
            if here {
                cursor(buf, y, (x, end), marked);
            }
            self.was_in(buf, (end + 2, c.folder), y, area.right() - 1, i, c.date == 0);
        }
    }

    /// Where the folders start in the trash, so that they are below each other. A long name goes on
    /// beyond that.
    pub(super) fn folders_at(&self, names: u16, right: u16) -> u16 {
        let rows = self.rows.iter().skip(self.top).take(self.page.max(1)).filter(|_| self.shelf.is_some());
        let widest = rows.map(|i| width(&self.name_of(*i)) + self.tree.entry(*i).is_dir() as u16).max().unwrap_or(0);
        names + widest.min(right.saturating_sub(names) / 2) + 2
    }

    /// In the trash, the folder that an item was in, if there is room for it: at the second place, or
    /// right after the name. `day` as for `Shelf::when`. Returns where the line goes on.
    pub(super) fn was_in(&self, buf: &mut Buffer, (after, below): (u16, u16), y: u16, right: u16, i: Item, day: bool) -> u16 {
        let Some(shelf) = &self.shelf else { return after };
        let x = if right.saturating_sub(below) >= 16 { below.max(after) } else { after };
        let room = right.saturating_sub(x) as usize;
        let (folder, when) = (shelf.name(&self.tree, i).1, shelf.when(i, day));
        // Where one of the two has to go it is the folder: the date is there because it is the same.
        let left = room.saturating_sub(text::width(&when));
        let short = text::keep_ends(&folder, left);
        let said = match when.trim_start() {
            // Less than that says nothing, and neither does a part of a name.
            _ if left >= 8 && (short == folder || short.starts_with('/') || short.starts_with("…/")) => short + &when,
            time if room >= time.len() => time.to_owned(),
            time if day && room >= 10 => time[..10].to_owned(),
            _ => return x,
        };
        buf.set_stringn(x, y, said, room, SOFT).0 + 2
    }

    /// ncdu's column of single characters.
    fn sign(&self, e: &Entry) -> (&'static str, Style) {
        let bad = BOLD.fg(Color::Red);
        let below = if e.is_dir() { self.tree.dirs[e.dir as usize].totals } else { Default::default() };
        if e.has(flag::UNREADABLE) || (below.errors > 0 && below.items == 0) {
            ("!", bad)
        } else if below.errors > 0 {
            (".", bad)
        } else if e.has(flag::SKIPPED) {
            (">", SOFT)
        } else if e.has(flag::HARD_LINK) {
            ("H", SOFT)
        } else if e.has(flag::SHARED) {
            ("S", SOFT)
        } else if e.has(flag::SPECIAL) {
            ("@", SOFT)
        } else if e.is_dir() && below.items == 0 {
            ("e", SOFT)
        } else {
            (" ", SOFT)
        }
    }

    /// The selected item in words: its path in the long list, and who shares its data.
    fn about_line(&self, buf: &mut Buffer, area: Rect) {
        let Some(i) = self.selected() else { return };
        // Only where the row had to shorten it.
        let row = area.width.saturating_sub(self.columns(area.width).name + 2);
        let path = self.flat && width(&self.path_here(i)) > row;
        let room = if path { area.width as usize / 2 } else { area.width as usize };
        let about = self.about.as_ref().filter(|a| a.item == i).map_or(String::new(), |a| a.shared(room.saturating_sub(12)));
        let mut x = area.x + 1;
        if path {
            let room = (area.width as usize).saturating_sub(13 + text::width(&about));
            x = buf.set_stringn(x, area.y, text::keep_ends(&self.path_here(i), room), room, SOFT).0 + 2;
        }
        if x < area.right() {
            if !about.is_empty() {
                x = buf.set_stringn(x, area.y, "Shared  ", (area.right() - x) as usize, SOFT).0;
            }
            buf.set_stringn(x, area.y, &about, (area.right() - x) as usize, Style::new());
        }
    }

    fn footer(&self, buf: &mut Buffer, area: Rect) {
        let (y, area) = (area.bottom() - 1, Rect { x: area.x + 1, width: area.width - 2, ..area });
        if self.typing {
            return self.typed(buf, area, y);
        }
        let t = self.totals_of(self.dir);
        let size = if self.apparent { format!("Apparent size {}", text::size(t.apparent)) } else { format!("On disk {}", text::disk(t.disk, t.at_most)) };
        // Said only where it is another number than the one before it.
        let frees = text::frees(t.frees, t.maybe);
        let more = (!self.apparent && !size.ends_with(&format!(" {frees}"))).then(|| format!("Frees {frees}"));
        let bad = (t.errors > 0).then(|| format!("{} unreadable", text::count(t.errors as u64)));
        let place = self.place().filter(|_| self.shelf.is_some());
        let mut totals: Vec<String> = [place.clone(), Some(size), more, Some(text::items(t.items as u64))].into_iter().flatten().collect();
        // Only whole ones. The size of the trash is in the line above the list too.
        let keys = if self.shelf.is_some() && self.dialog.is_none() { width(shelf::keys_of(self)[0]) + 3 } else { 0 };
        let joined = |totals: &[String]| totals.iter().chain(&bad).map(String::as_str).collect::<Vec<_>>().join("   ");
        while !totals.is_empty() && width(&joined(&totals)) + keys > area.width {
            totals.pop();
        }
        // What was just done or marked matters more than the totals.
        let (said, style) = match &self.message {
            Some(m) => (self.said(m, area.width as usize), BOLD),
            None if !self.marks.is_empty() && !self.moves => (format!("{} marked, frees {}", text::count(self.marks.len() as u64), text::frees(self.marked.frees, self.marked.maybe)), PLAIN),
            None if totals.is_empty() && bad.is_none() => (self.place().unwrap_or_default(), SOFT),
            None => (joined(&totals), SOFT),
        };
        let (end, _) = buf.set_stringn(area.x, y, said, area.width as usize, style);
        let all = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect();
        let keys: Vec<String> = match () {
            // While something is asked, they are not for the list.
            _ if self.shelf.is_some() && self.dialog.is_some() => Vec::new(),
            _ if self.shelf.is_some() => shelf::keys(self, place.filter(|_| self.message.is_some() || !self.marks.is_empty())),
            _ if self.said_undo() => all(&["z undo  T trash   trdu  ? help", "z undo  T trash   ? help", "z undo   ? help", "z undo"]),
            _ => all(&["trdu  ? help", "? help"]),
        };
        let fits = |keys: &&String| end + 3 + width(keys) <= area.right();
        right(buf, area, y, end + 2, keys.iter().find(fits).map_or("", |keys| keys), SOFT);
    }

    /// The message as far as there is room for it, and for the key that undoes what it is about.
    pub(super) fn said(&self, message: &str, room: usize) -> String {
        match &self.just_moved {
            Some(short) if text::width(message) + "   z undo  T trash   ? help".len() > room => text::keep_both(short, room.saturating_sub(9)),
            _ => text::keep_both(message, room),
        }
    }

    /// `3 of 12`, if not all of the list is on the screen.
    pub(super) fn place(&self) -> Option<String> {
        let all = self.rows.len() + self.more;
        (self.rows.len() > self.page).then(|| format!("{} of {}", text::exact(self.cursor as u64 + 1), text::exact(all as u64)))
    }

    /// Is the message about something `z` would undo?
    pub(super) fn said_undo(&self) -> bool {
        self.just_moved.is_some() && self.message.is_some()
    }

    /// The last line while a filter is typed.
    pub(super) fn typed(&self, buf: &mut Buffer, area: Rect, y: u16) {
        let end = buf.set_stringn(area.x, y, "Filter  ", area.width as usize, BOLD).0;
        let end = buf.set_stringn(end, y, &self.line, area.right().saturating_sub(end) as usize, PLAIN).0;
        let found = (self.rows.len() + self.more) as u64;
        let found = if self.line.is_empty() || found == 0 { String::new() } else { format!("{} found   ", text::count(found)) };
        right(buf, area, y, end, &format!("{found}Enter apply   Esc clear"), SOFT);
    }

    pub(super) fn dialog(&self, buf: &mut Buffer, area: Rect) {
        let label = |name: &str, value: String| Line::from(vec![Span::styled(format!("{name:<13}  "), SOFT), Span::raw(value)]);
        match self.dialog.as_ref() {
            Some(Dialog::Help { page, top }) => {
                let pages = help_of(self.shelf.is_some());
                let (title, keys) = pages[*page];
                let line = |(k, what): &(&str, &str)| {
                    let (key, style) = match *k {
                        "blue" => ("━━━", HERE),
                        "red" => ("━━━", GOES),
                        k => (k, BOLD),
                    };
                    let pad = " ".repeat(11_usize.saturating_sub(text::width(key)));
                    Line::from(vec![Span::styled(key.to_owned(), style), Span::raw(format!("{pad}  {what}"))])
                };
                // Every page is as tall as the tallest, so the window stays in place.
                let tallest = pages.iter().map(|(_, k)| k.len()).max().unwrap_or(0);
                let blank = std::iter::repeat_n(&("", ""), tallest - keys.len());
                let scroll = if keys.len() + 2 > area.height as usize { "j k scroll  " } else { "" };
                let corner = format!("{}/{}  h l page  {scroll}Esc close", page + 1, pages.len());
                window(buf, area, title, &corner, Color::Reset, keys.iter().chain(blank).skip(*top).map(line).collect());
            }
            Some(Dialog::Info) => {
                let Some(i) = self.selected() else { return };
                window(buf, area, "Details", "Esc close", Color::Reset, self.details(i, 68, label));
            }
            Some(Dialog::Disk { volume, here: (disk, at_most) }) => {
                let row = |name: &str, value: String| Line::from(vec![Span::styled(format!("{name:<16}  "), SOFT), Span::raw(value)]);
                let s = &volume.space;
                let mut lines = vec![row("Size", text::size(s.size)), row("Used", text::size(s.used)), row("Free", text::size(s.free))];
                if s.reserved > 0 {
                    lines.push(row("Reserved", text::size(s.reserved)));
                }
                lines.push(Line::default());
                lines.push(row("In this scan", text::disk(*disk, *at_most)));
                if volume.metadata > 0 {
                    lines.push(row("Metadata", text::size(volume.metadata)));
                }
                if let Some((program, _)) = volume.holders.first().filter(|_| volume.held > 0) {
                    let sign = if volume.partly { "≥ " } else { "" };
                    let more = if volume.holders.len() > 1 { format!(" and {} more", volume.holders.len() - 1) } else { String::new() };
                    lines.push(row("Deleted but open", format!("{sign}{}  {program}{more}", text::size(volume.held))));
                }
                let rest = s.used.saturating_sub(disk + volume.metadata + volume.held);
                if rest > 0 {
                    lines.push(row("Not in this scan", text::frees(rest, *at_most)));
                }
                let mount = self.tree.mount(self.dir);
                let title = mount.map_or(String::new(), |m| format!("{}  {}", m.source, m.fstype));
                window(buf, area, &title, "Esc close", Color::Reset, lines);
            }
            Some(Dialog::Confirm { victims, sum, choice, trash, rest, .. }) => self.question(buf, area, victims, sum, (*choice, trash), rest),
            Some(Dialog::Kept { title, out, done }) => {
                let shown = (area.height as usize).saturating_sub(5).clamp(1, 12);
                let room = (area.width as usize).saturating_sub(2);
                let (mut lines, mut listed) = (Vec::new(), 0);
                for (path, why) in &out.kept {
                    let (path, why) = (text::name(path.as_os_str()), Span::styled(format!("  {why}"), Style::new().fg(Color::Red)));
                    // The reason gets a line of its own if the path needs all of the first one.
                    let left = room.saturating_sub(text::width(&why.content));
                    let apart = text::width(&path) > left && shown > 1;
                    if listed > 0 && lines.len() + 1 + apart as usize > shown {
                        break;
                    }
                    listed += 1;
                    if apart {
                        lines.extend([Line::raw(text::keep_ends(&path, room)), Line::from(why)]);
                    } else {
                        lines.push(Line::from(vec![Span::raw(text::keep_ends(&path, left.max(16))), why]));
                    }
                }
                if out.kept_count > listed {
                    lines.push(Line::raw(format!("and {} more", text::exact(out.kept_count - listed))));
                }
                // Without a result nothing was tried yet.
                let rest = match self.marks.len() as u64 {
                    0 => "Nothing deleted".into(),
                    n => format!("Nothing deleted, {} still marked", text::exact(n)),
                };
                lines.push(Line::default());
                lines.push(Line::raw(if done.is_empty() { rest } else { done.clone() }));
                window(buf, area, title, "Esc close", Color::Red, lines);
            }
            None => {}
        }
    }

    /// An item in a question, named from the folder `from`, and when it went if two in the trash
    /// have that name.
    pub(super) fn asked_name(&self, v: &Victim, from: u32) -> (String, String) {
        let slash = if self.tree.entry(v.item).is_dir() { "/" } else { "" };
        let when = self.shelf.as_ref().map_or(String::new(), |shelf| shelf.when(v.item, true));
        (format!("{}{slash}", self.path_from(from, v.item)), when)
    }

    /// What is asked about things in the trash.
    pub(super) fn asked_in_trash(&self, victims: &[Victim]) -> Option<String> {
        self.shelf.as_ref()?;
        let slash = |i: Item| if self.tree.entry(i).is_dir() { "/" } else { "" };
        Some(match victims {
            [one] => format!("Delete {}{} from the trash?", text::keep_both(&self.name_of(one.item), 30), slash(one.item)),
            all if all.len() == self.rows.len() => format!("Empty the trash, {} items?", text::exact(all.len() as u64)),
            some => format!("Delete {} items from the trash?", text::exact(some.len() as u64)),
        })
    }

    /// Asks before a delete. An answer counts only while every line of this is on the screen.
    fn question(&self, buf: &mut Buffer, area: Rect, victims: &[Victim], sum: &Together, choice: Chosen, rest: &Rest) {
        let paths: Vec<(String, String)> = victims.iter().map(|v| self.asked_name(v, ROOT)).collect();
        let longest = paths.iter().take(8).map(|(path, when)| width(path) + width(when)).max().unwrap_or(0);
        let columns = (longest + 16).clamp(64, 110).min(area.width);
        let room = columns.saturating_sub(4) as usize;
        let answer = self.answer(sum, rest, choice, room);
        // What has to be there: the names, the sizes, the buttons and the frame.
        // Frees, a free line and the buttons are in every answer.
        let extra = answer.len() - 3;
        let left = (area.height as usize).saturating_sub(6 + extra);
        let names = text::in_full(&paths, (room.saturating_sub(12).max(1), room.saturating_sub(12).max(1)), left, text::keep_ends);
        let shown = if victims.len() == 1 { left.min(1) } else { text::fitting_in(&names[..victims.len().min(8)], left) };
        let taken: usize = names[..shown].iter().map(Vec::len).sum();
        let spare = (area.height as usize).saturating_sub(taken + (victims.len() > shown) as usize + extra + 4);

        let mut lines = Vec::new();
        if spare >= 3 && self.shelf.is_none() {
            lines.push(Line::styled(text::keep_end(&text::name(self.tree.root.as_os_str()), room), SOFT));
        }
        for (v, name) in victims.iter().zip(&names).take(shown) {
            let size = text::disk(self.tree.disk(self.tree.entry(v.item)), self.tree.at_most(v.item));
            let gap = room.saturating_sub(text::width(&name[0]) + text::width(&size));
            lines.push(Line::from(vec![Span::styled(name[0].clone(), BOLD), Span::raw(" ".repeat(gap)), Span::raw(size)]));
            lines.extend(name[1..].iter().map(|part| Line::styled(part.clone(), BOLD)));
        }
        if victims.len() > shown {
            lines.push(Line::raw(format!("and {} more", text::exact((victims.len() - shown) as u64))));
        }
        if spare >= 2 {
            lines.push(Line::default());
        }
        lines.extend(answer.into_iter().enumerate().filter(|(n, _)| spare >= 1 || *n != extra + 1).map(|(_, line)| line));
        if shown == 0 || lines.len() + 2 > area.height as usize || area.width < 40 {
            window(buf, area, "Delete", "Esc", Color::Red, vec![Line::raw("Window too small")]);
            return;
        }
        let title = self.asked_in_trash(victims).unwrap_or_else(|| match &paths[..] {
            [(one, _)] => format!("Delete {}?", text::keep_ends(one, room.saturating_sub(24))),
            _ => format!("Delete {} items?", text::exact(victims.len() as u64)),
        });
        self.asked.set(true);
        window(buf, area, &title, "Esc cancel", Color::Red, lines);
    }

    /// The end of the question, the same in both views: what comes back, at once and from the trash,
    /// what does not and why, a free line, and the buttons.
    pub(super) fn answer(&self, sum: &Together, rest: &Rest, (choice, trash): Chosen, room: usize) -> Vec<Line<'static>> {
        // The value of the chosen answer stands out.
        let (now, later) = if choice == Choice::Trash { (PLAIN, BOLD) } else { (BOLD, PLAIN) };
        let mut lines = vec![Line::from(vec![Span::styled("Frees  ", SOFT), Span::styled(back(sum.frees, sum.maybe), now)])];
        if let Some(trash) = trash {
            let said = match trash {
                Ok(later) => {
                    let said = format!("0 B, {} when emptied", back(later.frees, later.maybe));
                    // The end of it matters most.
                    if text::width(&said) + 7 <= room { said } else { format!("0 B, ≤ {} when emptied", text::size(later.frees + later.maybe)) }
                }
                Err(why) => text::keep_both(&format!("none, {why}"), room.saturating_sub(7)),
            };
            lines.push(Line::from(vec![Span::styled("Trash  ", SOFT), Span::styled(said, later)]));
        }
        for (label, by, (size, name)) in [("Stays  ", ", shared with ", &rest.shared), ("Open   ", ", ", &rest.open), ("Locked ", ", ", &rest.locked)] {
            if *size > 0 {
                let name = if name.is_empty() { String::new() } else { format!("{by}{}", text::keep_ends(name, room.saturating_sub(30))) };
                lines.push(Line::from(vec![Span::styled(label, SOFT), Span::raw(format!("{}{name}", text::size(*size)))]));
            }
        }
        let on = Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD);
        let danger = GOES.add_modifier(Modifier::REVERSED);
        let mut buttons = Vec::new();
        for c in Choice::ALL {
            let (name, style) = match c {
                Choice::No => ("  no  ", on),
                Choice::Trash => ("  trash  ", on),
                Choice::Delete => ("  delete  ", danger),
            };
            let style = match (c == choice, c.is_there(trash)) {
                (true, true) => style,
                (true, false) => SOFT.add_modifier(Modifier::REVERSED),
                (false, true) if c == Choice::Delete => PLAIN.fg(Color::Red),
                (false, true) => PLAIN,
                (false, false) => SOFT,
            };
            buttons.extend([Span::styled(name, style), Span::raw("   ")]);
        }
        buttons.pop();
        lines.push(Line::default());
        lines.push(Line::from(buttons));
        lines
    }

    pub(super) fn details(&self, i: Item, columns: usize, label: impl Fn(&str, String) -> Line<'static>) -> Vec<Line<'static>> {
        let e = self.tree.entry(i);
        let exact = |v: u64| if v < 1000 { text::size(v) } else { format!("{}  ({} bytes)", text::size(v), text::exact(v)) };
        let path = self.tree.full_path(i.dir);
        let kind = match e {
            e if e.is_dir() => "folder".to_owned(),
            e if e.has(flag::EXCLUDED) => "excluded".into(),
            e if e.has(flag::SKIPPED) => "other mount".into(),
            // The one that is there now may be another.
            e if e.has(flag::SPECIAL) && self.saved => "symlink, socket, pipe or device".into(),
            e if e.has(flag::SPECIAL) => match std::fs::read_link(path.join(self.tree.name(i))) {
                Ok(to) => format!("symlink to {}", text::name(to.as_os_str())),
                Err(_) => "socket, pipe or device".into(),
            },
            e if e.has(flag::HARD_LINK) => "hard link".into(),
            _ => "file".into(),
        };
        let mut lines = vec![
            label("Name", self.name_of(i)),
            label("Location", text::keep_end(&self.shelf.as_ref().map_or_else(|| text::name(path.as_os_str()), |shelf| shelf.name(&self.tree, i).1), 54)),
            label("Type", kind),
            label("Modified", text::date(e.mtime)),
        ];
        if let Some(shelf) = &self.shelf {
            lines.push(label("Deleted", shelf.deleted(i).replace('T', " ")));
        }
        if e.is_dir() {
            lines.push(label("Items", text::exact(self.item_count(e))));
        }
        lines.push(Line::default());
        let disk = self.tree.disk(e);
        let least = disk.saturating_sub(self.tree.at_most(i));
        lines.push(label("On disk", if text::matters(least, disk) { text::range(least, disk) } else { exact(disk) }));
        let (frees, maybe) = self.tree.frees(i);
        lines.push(label("Frees", if text::matters(frees, frees + maybe) { text::range(frees, frees + maybe) } else { exact(frees) }));
        lines.push(label("Apparent size", exact(self.tree.apparent(e))));
        if e.is_dir() {
            let t = &self.tree.dirs[e.dir as usize].totals;
            if t.du != t.disk {
                lines.push(label("du", exact(t.du)));
            }
            if t.errors > 0 {
                lines.push(label("Unreadable", text::items(t.errors as u64)));
            }
        }
        if let Some(about) = self.about.as_ref().filter(|a| a.item == i) {
            let mut name = "Shared with";
            for (path, size) in about.with.iter().take(4) {
                if name == "Shared with" {
                    lines.push(Line::default());
                }
                lines.push(label(name, format!("{:>9}  {}", text::size(*size), text::keep_ends(path, columns.saturating_sub(26)))));
                name = "";
            }
            if about.with.len() > 4 {
                lines.push(label("", format!("{:>9}  and {} more", "", text::count(about.with.len() as u64 - 4))));
            }
        }
        lines
    }
}

/// A line with a part of it going to and fro, for work whose end nobody knows.
pub(crate) fn moving(columns: u16, since: std::time::Duration, color: Color) -> Line<'static> {
    let (all, part) = (columns.min(60) as usize, columns.min(60) as usize / 5);
    // Slower at the ends.
    let at = (1. - (since.as_secs_f64() * 2.5).cos()) / 2.;
    let from = ((all - part) as f64 * at).round() as usize;
    let line = |n: usize, style: Style, line: &str| Span::styled(line.repeat(n), style);
    Line::from(vec![line(from, SOFT, LINES[2]), line(part, PLAIN.fg(color), LINES[0]), line(all - part - from, SOFT, LINES[2])])
}

/// Takes the place of the list: a title, how to leave, and the lines.
pub(crate) fn window(buf: &mut Buffer, area: Rect, title: &str, corner: &str, color: Color, lines: Vec<Line>) {
    Clear.render(area, buf);
    let inner = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
    let end = buf.set_stringn(inner.x, inner.y, title, inner.width as usize, BOLD.fg(color)).0;
    right(buf, inner, inner.y, end, corner, SOFT);
    Paragraph::new(lines).render(Rect { y: inner.y + 2, height: inner.height.saturating_sub(2), ..inner }, buf);
}

#[derive(Default)]
struct Columns {
    size: u16,
    frees: u16,
    percent: u16,
    bar: u16,
    bar_width: u16,
    items: u16,
    date: u16,
    name: u16,
    folder: u16,
}
