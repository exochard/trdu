//! The simple view: what takes space, and what a delete of it gives back. Every name stands on
//! a block as long as its size.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::draw::{BOLD, Chosen, Keys, PLAIN, SOFT, TRASH_KEYS, back, right, sized, width, window};
use super::{App, Dialog, Rest, shelf};
use crate::delete::Victim;
use crate::text;
use crate::tree::{Item, ROOT, Share, Together, flag};

/// Ground and text for data that comes back, that may come back, and that stays.
type Shades = [Style; 3];
const fn shade(ground: u8, text: u8) -> Style {
    Style::new().bg(Color::Indexed(ground)).fg(Color::Indexed(text))
}
const REST: Shades = [shade(250, 16), shade(244, 16), shade(238, 252)];
const HERE: Shades = [shade(220, 16), shade(136, 16), shade(94, 231)];
const GOES: Shades = [shade(160, 231), shade(88, 231), shade(52, 231)];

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
/// The shades from left to right as in a block that is not selected, selected, and marked.
const SIGNS: [([(&str, Style); 3], &str); 6] = [
    ([("   ", REST[0]), ("   ", HERE[0]), ("   ", GOES[0])], "comes back"),
    ([("   ", REST[1]), ("   ", HERE[1]), ("   ", GOES[1])], "may come back"),
    ([("   ", REST[2]), ("   ", HERE[2]), ("   ", GOES[2])], "stays"),
    ([("   ", PLAIN), ("   ", HERE[0]), ("   ", PLAIN)], "selected"),
    ([("*  ", MARK), ("   ", PLAIN), ("   ", GOES[0])], "marked"),
    ([("≤", PLAIN), ("  ", PLAIN), ("≥     ", PLAIN)], "at most, at least"),
];
const MARK: Style = BOLD.fg(Color::Red);

/// Where the list is and how it is divided.
struct Parts {
    list: Rect,
    /// Lines from one row to the next.
    step: u16,
    frees_width: u16,
    block: u16,
}

/// A free line between the rows takes the look of one shape from the blocks, where there is room.
fn parts(area: Rect, rows: usize) -> Parts {
    let below = area.y + window_from(area);
    let step = if area.height >= 28 || (below + 3) as usize + 2 * rows < area.bottom() as usize { 2 } else { 1 };
    let y = below + step;
    let list = Rect { y, height: area.bottom().saturating_sub(y + 2), ..area };
    let (frees_width, block) = columns(area.width);
    Parts { list, step, frees_width, block }
}

/// Where "Frees" starts.
const FREES: u16 = 14;

/// How wide "Frees" is, and where the blocks start.
fn columns(width: u16) -> (u16, u16) {
    match width {
        64.. => (22, 38),
        52.. => (16, 32),
        40.. => (11, 26),
        _ => (0, 14),
    }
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
pub(super) fn page(area: Rect, rows: usize) -> usize {
    let p = parts(area, rows);
    p.list.height.div_ceil(p.step).max(1) as usize
}

fn keys(trash: bool) -> Keys {
    if trash { TRASH_KEYS } else { KEYS }
}

pub(super) fn help_length(trash: bool) -> usize {
    keys(trash).len() + 2 + SIGNS.len()
}

/// What comes back, as a range if there is room for one.
fn frees_in(columns: u16, frees: u64, maybe: u64) -> String {
    let range = back(frees, maybe);
    if width(&range) > columns { text::frees(frees, maybe) } else { range }
}

/// Paints the block behind the name of an item. `most` is as long as the row.
fn block(buf: &mut Buffer, area: Rect, (size, frees, maybe): (u64, u64, u64), most: u64, shades: Shades) {
    let columns = |v: u64| (v as f64 / most.max(1) as f64 * area.width as f64).round() as u16;
    let full = columns(size).min(area.width);
    let (certain, likely) = (columns(frees).min(full), columns(frees + maybe).min(full));
    for (from, to, style) in [(0, certain, shades[0]), (certain, likely, shades[1]), (likely, full, shades[2])] {
        buf.set_style(Rect { x: area.x + from, width: to - from, ..area }, style);
    }
}

impl App {
    pub(super) fn paint_simple(&self, frame: &mut Frame) {
        let area = frame.area();
        let buf = frame.buffer_mut();
        self.path_line(buf, area);
        match &self.dialog {
            None => self.simple_rows(buf, &parts(area, self.rows.len())),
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

    fn simple_rows(&self, buf: &mut Buffer, p: &Parts) {
        let list = p.list;
        let head = |buf: &mut Buffer, end: u16, name: &str| buf.set_string(list.x + end - width(name), list.y - p.step, name, SOFT);
        head(buf, 12, "On disk");
        if p.frees_width > 0 {
            head(buf, FREES + p.frees_width, "Frees");
        }
        if self.rows.is_empty() {
            buf.set_string(list.x + p.block + 1, list.y, if self.filter.is_empty() { "Empty" } else { "No matches" }, SOFT);
            return;
        }
        let most = self.rows.iter().map(|i| self.tree.disk(self.tree.entry(*i))).max().unwrap_or(0);
        let visible: Vec<(usize, Item)> = self.rows.iter().copied().enumerate().skip(self.top).take(self.page).collect();
        let room = list.width.saturating_sub(p.block + 3) as usize;
        let names: Vec<_> = if self.flat {
            text::keep_apart(&visible.iter().map(|(_, i)| self.path_here(*i)).collect::<Vec<_>>(), room)
        } else {
            // A file has no slash after its name.
            let short = |i: Item| text::keep_both(&self.name_of(i), room + !self.tree.entry(i).is_dir() as usize);
            visible.iter().map(|(_, i)| short(*i)).collect()
        };
        let folders = self.folders_at(list.x + p.block + 1, list.right() - 1);
        for (((n, i), name), y) in visible.into_iter().zip(names).zip((list.y..list.bottom()).step_by(p.step as usize)) {
            let (e, (frees, maybe)) = (self.tree.entry(i), self.tree.frees(i));
            let goes = self.marks.contains(&i) || self.goes.contains(&i);
            let (size, here) = (self.tree.disk(e), n == self.cursor);
            let strong = if size >= 1 << 30 || here { BOLD } else { PLAIN }.fg(Color::Reset);
            if goes {
                buf.set_string(list.x, y, "*", MARK);
            }
            sized(buf, list.x + 1, y, 11, &text::disk(size, self.tree.at_most(i)), strong);
            if p.frees_width > 0 {
                // What differs from the size stands out.
                sized(buf, list.x + FREES, y, p.frees_width, &frees_in(p.frees_width, frees, maybe), if frees == size { PLAIN.fg(Color::Reset) } else { strong });
            }
            let place = Rect { x: list.x + p.block, y, width: list.width.saturating_sub(p.block + 1), height: 1 };
            let slash = if e.is_dir() { "/" } else { "" };
            let style = if e.is_dir() || here || goes { BOLD } else { PLAIN };
            let (x, _) = buf.set_stringn(place.x + 1, y, format!("{name}{slash}"), room + 1, style);
            let x = self.was_in(buf, (x + 2, folders), y, place.right(), i, true);
            self.remark(buf, place, x, i);
            if here {
                // The selection is dark on every terminal, so its text has to be light. It ends
                // where the block starts, because this shade says "stays" there.
                for x in list.left()..place.left() {
                    let cell = &mut buf[(x, y)];
                    cell.bg = Color::Indexed(238);
                    cell.fg = match cell.fg {
                        Color::Reset => Color::Indexed(255),
                        Color::Indexed(245) => Color::Indexed(250),
                        other => other,
                    };
                }
            }
            let maybe = maybe.max(self.with_all.get(&i).map_or(0, |all| all.saturating_sub(frees)));
            block(buf, place, (size, frees, maybe), most, if goes { GOES } else if here { HERE } else { REST });
            if (goes || here) && size < most / place.width.max(1) as u64 {
                let part = if frees >= size / 2 { 0 } else if frees + maybe >= size / 2 { 1 } else { 2 };
                buf.set_style(Rect { width: 1, ..place }, if goes { GOES[part] } else { HERE[part] });
            }
        }
    }

    /// Why an item frees less than its size, or has none, if there is room for that.
    fn remark(&self, buf: &mut Buffer, place: Rect, x: u16, i: Item) {
        let (e, (frees, maybe)) = (self.tree.entry(i), self.tree.frees(i));
        let note = match () {
            _ if e.has(flag::SKIPPED) => "other mount",
            _ if e.has(flag::UNREADABLE) => "unreadable",
            _ if text::matters(frees + maybe, self.tree.disk(e)) => "shared",
            _ => "",
        };
        if x + width(note) <= place.right() {
            buf.set_string(x, place.y, note, SOFT);
        }
    }

    /// The question of the other view, with the names on blocks. Everything it has to say is
    /// here too, and an answer counts only while all of that is on the screen.
    fn simple_question(&self, buf: &mut Buffer, area: Rect, (victims, each): (&[Victim], &[Share]), sum: &Together, choice: Chosen, rest: &Rest) {
        let from = self.names_from(victims);
        let name = |v: &Victim| self.asked_name(v, from);
        // Names matter more than what each of them frees.
        let (frees_width, block_at) = if area.width >= 52 { columns(area.width) } else { (0, 14) };
        let place = Rect { x: area.x + block_at, width: area.width.saturating_sub(block_at + 1), height: 1, ..area };
        let room = place.width.saturating_sub(2).max(1) as usize;
        let columns = area.width.saturating_sub(2);
        let end = self.answer(sum, rest, choice, columns as usize);
        let folder = self.long_path(columns).map_or(Vec::new(), |path| [text::wrap(&path, columns.max(1) as usize), vec![String::new()]].concat());
        // The title and a free line, the folder and one more if the first line has no room for it,
        // the names, a free line, and what comes of it.
        let free = (area.height as usize).saturating_sub(3 + folder.len() + end.len());
        let shorten = |name: &str, columns| if name.trim_end_matches('/').contains('/') { text::keep_ends(name, columns) } else { text::keep_both(name, columns) };
        let names = text::in_full(&victims.iter().map(name).collect::<Vec<_>>(), room, free, shorten);
        let all: usize = names.iter().map(Vec::len).sum();
        // One line says how many more there are.
        let shown = if all > free { text::fitting_in(&names, free.saturating_sub(1)) } else { names.len() };
        if shown == 0 || area.width < 40 {
            window(buf, area, "Delete", "Esc cancel", Color::Red, vec![Line::raw("Window too small")]);
            return;
        }
        // Lines from one name to the next, as in the list.
        let gap = (all < free && all + shown <= free + 1) as usize;
        let left = victims.len() - shown;
        let taken = names[..shown].iter().map(Vec::len).sum::<usize>() + (shown - 1) * gap + (left > 0) as usize;
        // The names of the columns are on the free line, or have lines of their own.
        let head = if taken + 2 <= free { 2 } else { 0 };
        let title = match victims {
            _ if self.shelf.is_some() => self.asked_in_trash(victims).unwrap_or_default(),
            [one] if text::width(&name(one).0) + 21 <= area.width as usize => format!("Delete {}?", name(one).0),
            [_] => "Delete 1 item?".into(),
            _ => format!("Delete {} items?", text::exact(victims.len() as u64)),
        };
        let top = folder.len() as u16;
        let folder = folder.into_iter().map(|part| Line::styled(part, SOFT));
        window(buf, area, &title, "Esc cancel", Color::Red, folder.chain(std::iter::repeat_n(Line::default(), head + taken + 1)).chain(end).collect());
        let mut y = area.y + 1 + top + head as u16 / 2;
        buf.set_string(area.x + 12 - width("On disk"), y, "On disk", SOFT);
        if frees_width > 0 {
            buf.set_string(area.x + FREES + frees_width - width("Frees"), y, "Frees", SOFT);
        }

        // The largest is first.
        let most = self.tree.disk(self.tree.entry(victims[0].item));
        y = area.y + 2 + top + head as u16;
        for ((v, share), name) in victims.iter().zip(each).zip(&names).take(shown) {
            let size = self.tree.disk(self.tree.entry(v.item));
            sized(buf, area.x + 1, y, 11, &text::disk(size, self.tree.at_most(v.item)), PLAIN.fg(Color::Reset));
            if frees_width > 0 {
                sized(buf, area.x + FREES, y, frees_width, &frees_in(frees_width, share.frees, share.maybe), PLAIN.fg(Color::Reset));
            }
            for part in name {
                let place = Rect { y, ..place };
                let (x, _) = buf.set_stringn(place.x + 1, y, part, room, BOLD);
                if name.len() == 1 {
                    self.remark(buf, place, x + 2, v.item);
                }
                block(buf, place, (size, share.frees, share.with_all.saturating_sub(share.frees)), most, GOES);
                y += 1;
            }
            y += gap as u16;
        }
        if left > 0 {
            buf.set_string(place.x + 1, y, format!("and {} more", text::exact(left as u64)), PLAIN);
        }
        self.asked.set(true);
    }

    fn simple_footer(&self, buf: &mut Buffer, area: Rect) {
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
    let signs = SIGNS.iter().map(|(parts, what)| line(parts.iter().map(|(s, style)| Span::styled(*s, *style)).collect(), what));
    let lines = keys.chain([Line::default(), Line::styled("Signs", BOLD)]).chain(signs).skip(top).collect();
    let corner = if help_length(trash) + 2 > area.height as usize { "↑ ↓ scroll  Esc close" } else { "Esc close" };
    window(buf, area, "Keys", corner, Color::Reset, lines);
}
