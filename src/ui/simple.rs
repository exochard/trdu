//! The simple view: what takes space, and what a delete of it gives back. A size, a name, and a
//! thin bar as long as the size.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Widget, Wrap};

use super::draw::{BOLD, Chosen, Keys, LINES, PLAIN, SOFT, TRASH_KEYS, back, bar, cursor, halves, right, sized, weight, width, window};
use super::{App, Dialog, Rest, shelf};
use crate::delete::Victim;
use crate::text;
use crate::tree::{Item, ROOT, Share, Together, flag};

const KEYS: Keys = &[
    ("↑  ↓", "move"),
    ("→  Enter", "open"),
    ("←", "back"),
    ("Space", "mark"),
    ("d", "trash or delete"),
    ("z", "undo a move to the trash"),
    ("T", "open the trash"),
    ("/", "filter"),
    ("Esc", "clear filter, then marks"),
    ("r", "scan again"),
    ("v", "advanced"),
    ("q", "quit"),
];
const SIGNS: [(&str, Color, &str); 5] = [
    (LINES[0], Color::Blue, "frees"),
    (LINES[1], Color::Blue, "may free"),
    (LINES[2], Color::Indexed(245), "stays, shared with other files"),
    ("*", Color::Red, "marked"),
    ("≤ ≥", Color::Reset, "at most, at least"),
];

/// Where the names start.
const NAME: u16 = 14;

/// How a row is divided. A width of 0 is a column that is not there.
struct Columns {
    name_width: u16,
    bar: u16,
    bar_width: u16,
    note_width: u16,
}

/// The bars start at the same place in every folder without notes.
fn columns(width: u16, bars: bool, notes: bool) -> Columns {
    let note_width = match width {
        80.. if notes => 22,
        46.. if notes => 17,
        40.. if notes => 11,
        _ => 0,
    };
    let left = width.saturating_sub(NAME + 1 + if notes { note_width + 2 } else { 0 });
    if !bars || left < 40 {
        return Columns { name_width: left, bar: 0, bar_width: 0, note_width };
    }
    let name_width = (left * 2 / 5).max(24);
    Columns { name_width, bar: NAME + name_width + 2, bar_width: left - name_width - 2, note_width }
}

fn list_in(area: Rect) -> Rect {
    let y = area.y + window_from(area);
    Rect { y, height: area.bottom().saturating_sub(y + 2), ..area }
}

/// The first line below the path.
fn window_from(area: Rect) -> u16 {
    if area.height > 11 { 2 } else { 1 }
}

pub(super) fn window_in(area: Rect) -> Rect {
    let y = area.y + window_from(area);
    Rect { y, height: area.bottom().saturating_sub(y + 1), ..area }
}

/// Rows that fit.
pub(super) fn page(area: Rect) -> usize {
    list_in(area).height.max(1) as usize
}

fn keys(trash: bool) -> Keys {
    if trash { TRASH_KEYS } else { KEYS }
}

pub(super) fn help_length(trash: bool) -> usize {
    keys(trash).len() + 2 + SIGNS.len()
}

/// What comes back, in the longest words there is room for.
fn frees_in(columns: u16, frees: u64, maybe: u64) -> String {
    let short = text::frees(frees, maybe);
    let all = [format!("frees {}", back(frees, maybe)), format!("frees {short}")];
    all.into_iter().find(|said| width(said) <= columns).unwrap_or(short)
}

/// Writes a note at the right end of a row, its number as clear as the size.
fn note(buf: &mut Buffer, row: Rect, y: u16, said: &str) {
    let area = Rect { width: row.width - 1, ..row };
    right(buf, area, y, row.x, said, SOFT);
    let number = said.strip_prefix("frees ").unwrap_or(said);
    if number.starts_with(|c: char| c.is_ascii_digit() || "≤≥+-".contains(c)) {
        right(buf, area, y, row.x, number, PLAIN.fg(Color::Reset));
    }
}

impl App {
    pub(super) fn paint_simple(&self, frame: &mut Frame, area: Rect) {
        let buf = frame.buffer_mut();
        self.path_line(buf, area);
        match &self.dialog {
            None => {
                let list = list_in(self.split(area).0);
                self.simple_rows(buf, list);
                self.beside(buf, area, list);
            }
            Some(Dialog::Help { top, .. }) => help(buf, window_in(area), *top, self.shelf.is_some()),
            Some(Dialog::Confirm { victims, sum, each, choice, trash, rest }) => self.simple_question(buf, window_in(area), (victims, each), sum, (*choice, trash), rest),
            Some(_) => self.dialog(buf, window_in(area)),
        }
        self.simple_footer(buf, area);
    }

    /// The folder that the names of a question start from: this one, if all of them are in it.
    pub(super) fn names_from(&self, victims: &[Victim]) -> u32 {
        let here = self.tree.dir_path(self.dir);
        if self.shelf.is_none() && victims.iter().all(|v| v.path.starts_with(&here)) { self.dir } else { ROOT }
    }

    /// The path in the first line, if there is no room for all of it there.
    fn long_path(&self, columns: u16) -> Option<String> {
        (text::width(&self.path_shown()) > columns as usize).then(|| self.path_shown())
    }

    fn path_shown(&self) -> String {
        if self.shelf.is_some() { "Trash".into() } else { text::name(self.tree.full_path(self.space_of()).as_os_str()) }
    }

    /// Where this is, how large, and how much is free. A question needs the whole path, and what
    /// was looked for has no part in it.
    fn path_line(&self, buf: &mut Buffer, area: Rect) {
        let area = Rect { x: area.x + 1, width: area.width - 2, height: 1, ..area };
        let (dir, asks) = (self.space_of(), matches!(self.dialog, Some(Dialog::Confirm { .. })));
        let t = self.totals_of(dir);
        let (mut size, (free, style)) = (text::disk(t.disk, t.at_most), self.free_after());
        if self.compares() && self.grown.1 != 0 {
            size = format!("{size}  {}", text::grown(self.grown.1));
        }
        let found = match self.note() {
            note if note.is_empty() || asks => String::new(),
            // The list says that too.
            note => format!("   {}", note.trim_end_matches(", 0 found")),
        };
        // What was looked for matters more than the free space, and that more than half a path.
        let path = self.path_shown();
        let all = area.width as usize;
        if asks && text::width(&path) + 2 + text::width(&size) > all {
            size.clear();
        }
        let taken = if size.is_empty() { 0 } else { text::width(&size) + text::width(&found) + 2 };
        let (now, after) = free.split_once(", ").unwrap_or((&free, ""));
        let after = after.replace("after", "free after");
        let fits = |free: &&str, path: usize| taken + path + 2 + text::width(free) <= all;
        // Before the path gets shorter, the free space does.
        let part = if asks { text::width(&path) } else if found.is_empty() { text::width(&path).min(16) } else { all };
        let short = [&after, now].into_iter().find(|free| !free.is_empty() && fits(free, part));
        let free = [&free, &after, now].into_iter().find(|free| fits(free, text::width(&path))).or(short).unwrap_or_default();
        let room = all.saturating_sub(taken + if free.is_empty() { 0 } else { text::width(free) + 2 });
        let (x, _) = buf.set_stringn(area.x, area.y, text::keep_end(&path, room), room, BOLD);
        let rest = |x: u16| area.right().saturating_sub(x) as usize;
        let (x, _) = buf.set_stringn(x + 2, area.y, size, rest(x + 2), SOFT);
        let (x, _) = buf.set_stringn(x, area.y, found, rest(x), PLAIN);
        right(buf, area, area.y, x, free, style);
    }

    fn simple_rows(&self, buf: &mut Buffer, list: Rect) {
        if self.rows.is_empty() {
            buf.set_string(list.x + NAME, list.y, if self.filter.is_empty() { "Empty" } else { "No matches" }, SOFT);
            return;
        }
        let (c, most) = (self.simple_columns(list.width), self.of_rows.0);
        let visible: Vec<(usize, Item)> = self.rows.iter().copied().enumerate().skip(self.top).take(self.page).collect();
        let paths = if self.flat {
            text::keep_apart(&visible.iter().map(|(_, i)| self.path_here(*i)).collect::<Vec<_>>(), c.name_width.saturating_sub(1) as usize)
        } else {
            Vec::new()
        };
        let end = list.x + NAME + c.name_width;
        let folders = self.folders_at(list.x + NAME, end);
        for (at, ((n, i), y)) in visible.into_iter().zip(list.y..list.bottom()).enumerate() {
            let name = paths.get(at).cloned().unwrap_or_else(|| self.short_name(i, self.name_room(i, &c, most)));
            let x = self.simple_row(buf, Rect { y, height: 1, ..list }, (i, &name), &c, most, n == self.cursor);
            let end = if self.has_note(i) { end } else { list.right() - 1 };
            self.was_in(buf, (x + 2, folders), y, end, i, true);
        }
    }

    /// Returns where its name ends.
    fn simple_row(&self, buf: &mut Buffer, row: Rect, (i, name): (Item, &str), c: &Columns, most: u64, here: bool) -> u16 {
        let (e, y, (frees, maybe)) = (self.tree.entry(i), row.y, self.frees_here(i));
        let goes = self.marks.contains(&i) || self.goes.contains(&i);
        let size = self.tree.disk(e);
        if goes {
            buf.set_string(row.x, y, "*", BOLD.fg(Color::Red));
        }
        sized(buf, row.x + 1, y, 11, &text::disk(size, self.tree.at_most(i)), weight(size));
        bar(buf, (row.x + c.bar, y), c.bar_width, (size, frees, maybe), most, if goes { Color::Red } else { Color::Blue });
        let style = if e.is_dir() { BOLD } else { PLAIN };
        let style = if goes { style.fg(Color::Red) } else { style };
        let slash = if e.is_dir() { "/" } else { "" };
        let (x, _) = buf.set_stringn(row.x + NAME, y, format!("{name}{slash}"), (row.width - NAME) as usize, style);
        let said = match text::grown(self.grew(i)) {
            grew if !grew.is_empty() && c.note_width > 0 => grew,
            _ => self.remark(i, (frees, maybe), c.note_width),
        };
        note(buf, row, y, &said);
        if here {
            cursor(buf, y, (row.x + NAME, x), goes);
        }
        x
    }

    /// In a wide window, a frame with what is in the selected folder, the largest first, or with what
    /// a file is. It steps back behind the list, and its title is the name under the cursor.
    pub(super) fn beside(&self, buf: &mut Buffer, area: Rect, list: Rect) {
        let (Some(pane), Some(i)) = (self.split(area).1, self.selected()) else { return };
        let frame = Rect { y: list.y, height: list.height, ..pane };
        if frame.height < 4 {
            return;
        }
        Block::bordered().border_style(SOFT).render(frame, buf);
        let e = self.tree.entry(i);
        let slash = if e.is_dir() { "/" } else { "" };
        let shown = |i: Item| {
            let size = self.size(self.tree.entry(i));
            if self.apparent && !self.simple { text::size(size) } else { text::disk(size, self.tree.at_most(i)) }
        };
        let size = format!(" {} ", shown(i));
        let room = (frame.width - 8).saturating_sub(width(&size)) as usize;
        let title = format!(" {}{slash} ", text::keep_both(&self.name_of(i), room));
        buf.set_string(frame.x + 1, frame.y, title, BOLD.fg(if self.marks.contains(&i) || self.goes.contains(&i) { Color::Red } else { Color::Blue }));
        right(buf, Rect { width: frame.width - 2, ..frame }, frame.y, frame.x, &size, SOFT);

        let inner = Rect { x: frame.x + 2, y: frame.y + 1, width: frame.width - 4, height: frame.height - 2 };
        if !e.is_dir() {
            let label = |name: &str, value: String| Line::from(vec![Span::styled(format!("{name:<13}  "), SOFT), Span::raw(value)]);
            // The name is in the title, and the folder in the first line of the screen.
            let lines: Vec<Line> = self.details(i, inner.width as usize, label).into_iter().skip(2).collect();
            Paragraph::new(lines).wrap(Wrap { trim: false }).render(inner, buf);
            return;
        }
        let errors = self.tree.dirs[e.dir as usize].totals.errors;
        if errors > 0 {
            let said = format!(" {} unreadable ", text::count(errors as u64));
            right(buf, Rect { width: frame.width - 2, ..frame }, frame.bottom() - 1, frame.x, &said, SOFT);
        }
        let hidden = |i: Item| !self.show_hidden && !self.simple && self.tree.name(i).as_encoded_bytes().starts_with(b".");
        let mut inside: Vec<(u64, Item)> = self.tree.children(e.dir).filter(|(i, _)| !hidden(*i)).map(|(i, e)| (self.size(e), i)).collect();
        if inside.is_empty() {
            let hidden = self.tree.children(e.dir).count();
            if hidden > 0 {
                buf.set_string(inner.x, inner.y, format!("{} hidden", text::count(hidden as u64)), SOFT);
            } else if errors == 0 {
                buf.set_string(inner.x, inner.y, "Empty", SOFT);
            }
            return;
        }
        let (all, room) = (inside.len(), inner.height as usize);
        let by_size = |a: &(u64, Item), b: &(u64, Item)| b.0.cmp(&a.0).then(a.1.at.cmp(&b.1.at));
        if all > room {
            inside.select_nth_unstable_by(room, by_size);
            inside.truncate(room);
        }
        inside.sort_unstable_by(by_size);
        if all > room {
            // One line says how many more there are.
            inside.truncate(room - 1);
            let more = format!("{} more", text::count((all - inside.len()) as u64));
            buf.set_string(inner.x + 13, inner.bottom() - 1, more, SOFT);
        }
        for ((_, i), y) in inside.into_iter().zip(inner.y..) {
            let slash = if self.tree.entry(i).is_dir() { "/" } else { "" };
            let name = text::keep_both(&text::name(self.tree.name(i)), inner.width as usize - 13 - slash.len());
            sized(buf, inner.x, y, 11, &shown(i), SOFT);
            buf.set_string(inner.x + 13, y, format!("{name}{slash}"), SOFT);
        }
    }

    /// What it frees, and what may follow because all that share it are marked.
    fn frees_here(&self, i: Item) -> (u64, u64) {
        let (frees, maybe) = self.tree.frees(i);
        (frees, maybe.max(self.with_all.get(&i).map_or(0, |all| all.saturating_sub(frees))))
    }

    /// In the trash the folders have the place of the bars.
    fn simple_columns(&self, width: u16) -> Columns {
        // There the folder and the date come first.
        let notes = self.of_rows.1 && (self.shelf.is_none() || width >= 64);
        columns(width, self.shelf.is_none(), notes)
    }

    /// A long name goes on where there is no bar.
    fn name_room(&self, i: Item, c: &Columns, most: u64) -> u16 {
        if self.flat || halves(self.tree.disk(self.tree.entry(i)), most, c.bar_width) > 0 {
            return c.name_width;
        }
        let bar = if c.bar_width > 0 { c.bar_width + 2 } else { 0 };
        let note = if c.note_width > 0 && !self.has_note(i) { c.note_width + 2 } else { 0 };
        c.name_width + bar + note
    }

    fn whole_name(&self, i: Item) -> String {
        if self.shelf.is_some() { self.name_of(i) } else { self.path_here(i) }
    }

    /// Did the row have to shorten the name?
    fn is_short(&self, i: Item, width: u16) -> bool {
        let room = self.name_room(i, &self.simple_columns(width), self.of_rows.0);
        text::width(&self.whole_name(i)) + (self.flat || self.tree.entry(i).is_dir()) as usize > room as usize
    }

    /// The name without its slash, as far as there is room for both.
    fn short_name(&self, i: Item, room: u16) -> String {
        text::keep_both(&self.name_of(i), (room as usize).saturating_sub(self.tree.entry(i).is_dir() as usize))
    }

    /// Is there something at the right end of its row?
    pub(super) fn has_note(&self, i: Item) -> bool {
        self.grew(i) != 0 || self.has_remark(i, self.tree.frees(i))
    }

    fn has_remark(&self, i: Item, (frees, _): (u64, u64)) -> bool {
        let e = self.tree.entry(i);
        e.has(flag::SKIPPED) || e.has(flag::UNREADABLE) || text::matters(frees, self.tree.disk(e))
    }

    /// What an item frees where that is not its size, or why it has none.
    fn remark(&self, i: Item, (frees, maybe): (u64, u64), columns: u16) -> String {
        let e = self.tree.entry(i);
        match () {
            _ if columns == 0 || !self.has_remark(i, (frees, maybe)) => String::new(),
            _ if e.has(flag::EXCLUDED) => "excluded".into(),
            _ if e.has(flag::SKIPPED) => "other mount".into(),
            _ if e.has(flag::UNREADABLE) => "unreadable".into(),
            _ => frees_in(columns, frees, maybe),
        }
    }

    /// The question of the other view, with a list like the one here. Everything it has to say is
    /// here too, and an answer counts only while all of that is on the screen.
    fn simple_question(&self, buf: &mut Buffer, area: Rect, (victims, each): (&[Victim], &[Share]), sum: &Together, choice: Chosen, rest: &Rest) {
        let from = self.names_from(victims);
        let name = |v: &Victim| self.asked_name(v, from);
        // Of a single item the lines below say it.
        let remarks = |columns| victims.iter().zip(each).map(move |(v, share)| self.remark(v.item, (share.frees, share.maybe.max(share.with_all.saturating_sub(share.frees))), if victims.len() > 1 { columns } else { 0 }));
        let c = columns(area.width, false, remarks(22).any(|remark| !remark.is_empty()));
        let room = c.name_width.max(1) as usize;
        let columns = area.width.saturating_sub(2);
        let end = self.answer(sum, rest, choice, columns as usize);
        let folder = self.long_path(columns).map_or(Vec::new(), |path| [text::wrap(&path, columns.max(1) as usize), vec![String::new()]].concat());
        // The title and a free line, the folder and one more if the first line has no room for it,
        // the names, a free line, and what comes of it.
        let free = (area.height as usize).saturating_sub(3 + folder.len() + end.len());
        let shorten = |name: &str, columns| if name.trim_end_matches('/').contains('/') { text::keep_ends(name, columns) } else { text::keep_both(name, columns) };
        // A note is only beside the first line of a name.
        let rest_room = area.width.saturating_sub(NAME + 1).max(1) as usize;
        let names = text::in_full(&victims.iter().map(name).collect::<Vec<_>>(), (room, rest_room), free, shorten);
        let all: usize = names.iter().map(Vec::len).sum();
        // One line says how many more there are.
        let shown = if all > free { text::fitting_in(&names, free.saturating_sub(1)) } else { names.len() };
        let fits = names[..shown].iter().all(|name| name.iter().enumerate().all(|(n, part)| text::width(part) <= if n == 0 { room } else { rest_room }));
        if shown == 0 || area.width < 40 || !fits {
            window(buf, area, "Delete", "Esc cancel", Color::Red, vec![Line::raw("Window too small")]);
            return;
        }
        let left = victims.len() - shown;
        let taken = names[..shown].iter().map(Vec::len).sum::<usize>() + (left > 0) as usize;
        let title = match victims {
            _ if self.shelf.is_some() => self.asked_in_trash(victims).unwrap_or_default(),
            [one] if text::width(&name(one).0) + 21 <= area.width as usize => format!("Delete {}?", name(one).0),
            [_] => "Delete 1 item?".into(),
            _ => format!("Delete {} items?", text::exact(victims.len() as u64)),
        };
        let top = folder.len() as u16;
        let folder = folder.into_iter().map(|part| Line::styled(part, SOFT));
        window(buf, area, &title, "Esc cancel", Color::Red, folder.chain(std::iter::repeat_n(Line::default(), taken + 1)).chain(end).collect());
        let mut y = area.y + 2 + top;
        for ((v, remark), name) in victims.iter().zip(remarks(c.note_width)).zip(&names).take(shown) {
            let size = self.tree.disk(self.tree.entry(v.item));
            sized(buf, area.x + 1, y, 11, &text::disk(size, self.tree.at_most(v.item)), weight(size));
            note(buf, area, y, &remark);
            for part in name {
                buf.set_stringn(area.x + NAME, y, part, rest_room, if self.tree.entry(v.item).is_dir() { BOLD } else { PLAIN });
                y += 1;
            }
        }
        if left > 0 {
            buf.set_string(area.x + NAME, y, format!("and {} more", text::exact(left as u64)), PLAIN);
        }
        self.asked.set(true);
    }

    fn simple_footer(&self, buf: &mut Buffer, area: Rect) {
        let list = self.split(area).0.width;
        let (y, area) = (area.bottom() - 1, Rect { x: area.x + 1, width: area.width - 2, ..area });
        if self.typing {
            return self.typed(buf, area, y);
        }
        if self.dialog.is_some() || !self.goes.is_empty() {
            return;
        }
        let errors = self.totals_of(self.dir).errors as u64;
        let (said, style) = match &self.message {
            Some(m) => (self.said(m, area.width as usize), BOLD),
            None if !self.marks.is_empty() && !self.moves => (format!("{} marked, frees {}", text::count(self.marks.len() as u64), back(self.marked.frees, self.marked.maybe)), PLAIN),
            // The whole name, where the row had no room for it.
            None if self.selected().is_some_and(|i| self.is_short(i, list)) => (self.selected().map_or(String::new(), |i| text::keep_both(&self.whole_name(i), area.width as usize)), SOFT),
            None if errors > 0 => (format!("{} unreadable", text::count(errors)), SOFT),
            None if self.shelf.is_some() => (self.place().unwrap_or_default(), SOFT),
            None => (String::new(), SOFT),
        };
        let (end, _) = buf.set_stringn(area.x, y, &said, area.width as usize, style);
        let place = self.place().map_or(String::new(), |place| place + "   ");
        let clear = if self.flat || !self.filter.is_empty() { "Esc clear   " } else { "" };
        let undo = if self.said_undo() { "z undo   " } else { "" };
        let trash = if undo.is_empty() { "" } else { "z undo  T trash   " };
        let mut keys = vec![format!("{place}{trash}{clear}? help"), format!("{trash}{clear}? help"), format!("{undo}{clear}? help"), format!("{undo}{clear}").trim_end().into()];
        if self.shelf.is_some() {
            let is_said = self.place().is_some_and(|place| place == said);
            keys = shelf::keys(self, self.place().filter(|_| !is_said));
        }
        let fits = |keys: &&String| end + 3 + width(keys) <= area.right();
        right(buf, area, y, end + 2, keys.iter().find(fits).map_or("", |keys| keys), SOFT);
    }
}

fn help(buf: &mut Buffer, area: Rect, top: usize, trash: bool) {
    let line = |key: Vec<Span<'static>>, what: &'static str| {
        let pad = 11_usize.saturating_sub(key.iter().map(|part| text::width(&part.content)).sum());
        Line::from_iter(key.into_iter().chain([Span::raw(" ".repeat(pad)), Span::raw(what)]))
    };
    let keys = keys(trash).iter().map(|(key, what)| line(vec![Span::styled(*key, BOLD)], what));
    let signs = SIGNS.iter().map(|(sign, color, what)| line(vec![Span::styled(if LINES.contains(sign) { sign.repeat(3) } else { sign.to_string() }, PLAIN.fg(*color))], what));
    let lines = keys.chain([Line::default(), Line::styled("Signs", BOLD)]).chain(signs).skip(top).collect();
    let corner = if help_length(trash) + 2 > area.height as usize { "↑ ↓ scroll  Esc close" } else { "Esc close" };
    window(buf, area, "Keys", corner, Color::Reset, lines);
}
