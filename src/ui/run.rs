//! The event loop, and the work done while the screen stays alive.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::cursor::position;
use ratatui::crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::draw::{SOFT, moving, window};
use super::{Action, App};
use crate::delete::{self, Answer, Base, Victim, reason};
use crate::look;
use crate::scan::{self, Options, scan, scan_at};
use crate::sys;
use crate::saved::Since;
use crate::text;
use crate::trash::{self, Moved};
use crate::tree::{Item, ROOT, Tree};

/// Often enough to look alive, rarely enough to cost nothing.
const TICK: Duration = Duration::from_millis(80);
/// crossterm looks at the terminal only when it is given some time.
const GLANCE: Duration = Duration::from_millis(1);
/// Keys of one paste or of a held key come closer together than this.
const QUIET: Duration = Duration::from_millis(40);
/// Longest wait for an answer of the terminal, which may be far away.
const FAR: Duration = Duration::from_secs(2);

/// Scans `path` and browses it until the user quits.
///
/// Read-only once is without deleting, twice also without a shell. Without `simple` the view is
/// the one used last, and at first the simple one.
pub fn run(path: &Path, saved: Option<Tree>, since: Option<Since>, opt: &Options, read_only: u8, simple: Option<bool>) -> io::Result<()> {
    let mut terminal = open_terminal()?;
    // After a crash too.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        hook(info);
    }));
    let result = start(&mut terminal, path, saved, since, opt, read_only, simple);
    // The terminal may be gone, which is no reason to crash.
    let _ = close_terminal();
    if result.is_err() {
        // Dropped, it would print to the closed terminal and panic.
        std::mem::forget(terminal);
    }
    match result {
        // Stopping the first scan is a way to quit.
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(()),
        other => other,
    }
}

/// Pasted text comes marked as such, so it is never taken for keys.
fn open_terminal() -> io::Result<DefaultTerminal> {
    let terminal = ratatui::try_init()?;
    execute!(io::stdout(), EnableBracketedPaste)?;
    Ok(terminal)
}

fn close_terminal() -> io::Result<()> {
    let marked = execute!(io::stdout(), DisableBracketedPaste);
    ratatui::try_restore().and(marked)
}

/// Where the view used last is kept.
fn view_file() -> Option<PathBuf> {
    Some(sys::user_folder("XDG_STATE_HOME", ".local/state")?.join("trdu/view"))
}

/// Without a place for it the next start is simple again, which is no reason to complain.
fn remember(simple: bool) {
    let write = |file: PathBuf| {
        std::fs::create_dir_all(file.parent().unwrap_or(&file))?;
        let mut file = plain_file(&file, OpenOptions::new().write(true).create(true))?;
        file.set_len(0)?;
        file.write_all(if simple { b"simple\n" } else { b"advanced\n" })
    };
    let _ = view_file().map(write);
}

fn last_view() -> Option<String> {
    let mut view = String::new();
    plain_file(&view_file()?, OpenOptions::new().read(true)).ok()?.take(16).read_to_string(&mut view).ok()?;
    Some(view)
}

/// Fails for anything but a regular file: a link would lead to another one, a pipe never answers.
fn plain_file(path: &Path, how: &mut OpenOptions) -> io::Result<File> {
    let file = how.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    if file.metadata()?.is_file() { Ok(file) } else { Err(io::ErrorKind::Unsupported.into()) }
}

fn start(terminal: &mut DefaultTerminal, path: &Path, saved: Option<Tree>, since: Option<Since>, opt: &Options, read_only: u8, simple: Option<bool>) -> io::Result<()> {
    let mut app = match saved {
        Some(tree) => App::of_saved(tree),
        None => App::new(work_shown(terminal, None, whole(path), "q quit", |p| scan(path, opt, p))?, read_only > 0),
    };
    app.shell &= read_only < 2;
    if let Some(since) = since {
        app.compare(since);
    }
    app.show_simple(simple.unwrap_or_else(|| last_view().is_none_or(|view| view.trim() != "advanced")));
    browse(terminal, &mut app, opt)?;
    // Freeing millions of entries one by one only delays the exit.
    std::mem::forget(app);
    Ok(())
}

/// How a list was left.
#[derive(PartialEq)]
enum Left {
    Quit,
    Back,
    /// To be read again.
    Again,
}

/// Shows a list and does what the keys say until the user leaves it.
fn browse(terminal: &mut DefaultTerminal, app: &mut App, opt: &Options) -> io::Result<Left> {
    let mut asked = false;
    loop {
        terminal.draw(|f| app.draw(f))?;
        // What was typed before the question could be read is no answer to it.
        if app.asked.get() && !asked {
            typed_before(terminal)?;
        }
        asked = app.asked.get();
        if app.wants_about() && !pending(TICK)? {
            app.explain();
            continue;
        }
        // btrfs gives deleted space back some seconds later.
        while !pending(Duration::from_secs(1))? {
            if app.space_changed() {
                terminal.draw(|f| app.draw(f))?;
            }
        }
        let action = match event::read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                let before = app.simple;
                let action = app.key(k);
                if app.simple != before && !app.read_only {
                    remember(app.simple);
                }
                action
            }
            Event::Paste(text) => {
                app.paste(&text);
                Action::None
            }
            _ => Action::None,
        };
        match action {
            Action::None => {}
            Action::Quit => return Ok(Left::Quit),
            Action::Back => return Ok(Left::Back),
            Action::Rescan(_) if app.shelf.is_some() => return Ok(Left::Again),
            Action::Rescan(dir) => rescan(terminal, app, dir, opt)?,
            Action::Look(victims) => look_shown(terminal, app, victims, opt)?,
            Action::Delete(victims) => delete_shown(terminal, app, victims, false, opt)?,
            Action::Trash(victims) => delete_shown(terminal, app, victims, true, opt)?,
            Action::PutBack(moved, refused) => put_back_shown(terminal, app, moved, refused, opt)?,
            Action::OpenTrash => {
                if trash_shown(terminal, app, opt)? == Left::Quit {
                    return Ok(Left::Quit);
                }
            }
            Action::Shell(dir) => {
                close_terminal()?;
                let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
                let ran = Command::new(shell).current_dir(dir).status();
                *terminal = open_terminal()?;
                if let Err(e) = ran {
                    app.message = Some(format!("No shell: {e}"));
                }
            }
        }
    }
}

/// Shows what is in the trash, and then what became of the list.
fn trash_shown(terminal: &mut DefaultTerminal, app: &mut App, opt: &Options) -> io::Result<Left> {
    let (mut touched, mut last): (Vec<PathBuf>, Option<App>) = (Vec::new(), None);
    let left = loop {
        let (bins, tree) = (&app.bins, &app.tree);
        let contents = match work_shown(terminal, Some(app), "Trash".into(), "q stop", |p| bins.contents(tree, opt, p)) {
            Ok(contents) => contents,
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Err(e),
            Err(e) => {
                app.message = Some(if e.kind() == io::ErrorKind::Interrupted { "Scan stopped".into() } else { format!("Cannot scan: {}", reason(&e)) });
                break Left::Back;
            }
        };
        let mut trash = App::of_trash(contents, app, last.as_ref());
        let left = browse(terminal, &mut trash, opt)?;
        touched.extend(trash.shelf.iter_mut().flat_map(|shelf| shelf.touched.drain(..)));
        if app.simple != trash.simple {
            app.show_simple(trash.simple);
        }
        if left != Left::Again {
            break left;
        }
        last = Some(trash);
    };
    if left == Left::Back && !touched.is_empty() {
        let tree = &app.tree;
        let (gone, new, seen) = work_shown(terminal, Some(app), whole(&tree.root), "", |p| Ok(look_at(tree, &touched, opt, p)))?;
        app.changed(&gone, new, seen);
    }
    Ok(left)
}

/// What became of these whole paths, for `App::changed`.
fn look_at(tree: &Tree, paths: &[PathBuf], opt: &Options, p: &scan::Progress) -> (Vec<Item>, Vec<(u32, Tree)>, look::Seen) {
    let (gone, new) = trash::changes(tree, paths, opt, p);
    let seen = look::after_change(tree, &gone, &new, opt.threads);
    (gone, new, seen)
}

/// Moves things back out of the trash, folders before what was in them.
fn put_back_shown(terminal: &mut DefaultTerminal, app: &mut App, mut moved: Vec<Moved>, mut out: delete::Outcome, opt: &Options) -> io::Result<()> {
    app.moves = true;
    let (tree, in_trash) = (&app.tree, app.shelf.is_some());
    let (back, left, out, touched, (gone, new, seen)) = work_shown(terminal, Some(app), "Trash".into(), "", |p| {
        let (mut back, mut left, mut touched) = (Vec::new(), Vec::new(), Vec::new());
        moved.sort_by_key(|m| m.from.components().count());
        for m in moved {
            match m.put_back() {
                Ok(()) => {
                    touched.extend([m.path(), m.note(), m.from.clone()]);
                    back.push(m);
                }
                Err(e) => {
                    // Something else can be there now.
                    touched.push(m.from.clone());
                    out.keep(m.from.clone(), reason(&e));
                    left.push(m);
                }
            }
        }
        // The trash lists nothing but what is in it.
        let paths: Vec<PathBuf> = if in_trash { back.iter().map(Moved::path).collect() } else { touched.clone() };
        let found = look_at(tree, &paths, opt, p);
        Ok((back, left, out, touched, found))
    })?;
    app.changed(&gone, new, seen);
    app.touch(&touched);
    if !in_trash && !left.is_empty() {
        // The next `z` is about the move before.
        app.undo.insert(0, left);
    }
    app.back_again(&back, out);
    Ok(())
}

/// Looks at the files again and asks about the delete.
fn look_shown(terminal: &mut DefaultTerminal, app: &mut App, victims: Vec<Victim>, opt: &Options) -> io::Result<()> {
    let items: Vec<Item> = victims.iter().map(|v| v.item).collect();
    let tree = &app.tree;
    let seen = work_shown(terminal, Some(app), whole(&tree.root), "q stop", |p| match look::before_delete(tree, &items, opt.threads, p) {
        _ if p.stop.load(Ordering::Relaxed) => Err(io::ErrorKind::Interrupted.into()),
        seen => Ok(seen),
    });
    match seen {
        Ok(seen) => app.ask(victims, seen),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Waits up to `time` for a key or a resize. crossterm is only asked about what is there
/// already, because its own waiting never ends once the terminal is closed.
fn pending(time: Duration) -> io::Result<bool> {
    sys::wait_for_key(Duration::ZERO)?;
    if event::poll(GLANCE)? {
        return Ok(true);
    }
    sys::wait_for_key(time)?;
    event::poll(GLANCE)
}

/// Keys pressed so far. Waits up to `wait` for the first one.
fn pressed(mut wait: Duration) -> io::Result<Vec<KeyEvent>> {
    let mut keys = Vec::new();
    while pending(wait)? {
        if let Event::Key(k) = event::read()?
            && k.kind != KeyEventKind::Release
        {
            keys.push(k);
        }
        wait = Duration::ZERO;
    }
    Ok(keys)
}

/// Takes every key that was on its way when a question appeared, until none comes any more. True
/// if one of them means stop.
///
/// The cursor is moved and the terminal asked where it is, right after the question was drawn.
/// What comes before the answer was typed before the question could be seen. An answer that
/// comes too late names the place of an earlier question.
fn typed_before(terminal: &mut DefaultTerminal) -> io::Result<bool> {
    static ASKED: AtomicU16 = AtomicU16::new(0);
    let (start, size) = (Instant::now(), terminal.size()?);
    let place = (ASKED.fetch_add(1, Ordering::Relaxed) % size.width.max(1), size.height.clamp(1, 2) - 1);
    terminal.set_cursor_position(place)?;
    while start.elapsed() < FAR && cursor()? != Some(place) {}
    let (mut stop, mut wait) = (false, Duration::ZERO);
    loop {
        let keys = pressed(wait)?;
        if keys.is_empty() && !wait.is_zero() {
            return Ok(stop);
        }
        stop |= keys.iter().any(stops);
        wait = QUIET;
    }
}

/// Where the terminal says the cursor is. `None` if it does not say.
fn cursor() -> io::Result<Option<(u16, u16)>> {
    let (tell, told) = mpsc::channel();
    // crossterm keeps the keys that come before the answer. Its waiting never ends once the
    // terminal is closed, so it does that on its own.
    std::thread::spawn(move || tell.send(position().ok()));
    loop {
        match told.recv_timeout(TICK) {
            Ok(place) => return Ok(place),
            Err(mpsc::RecvTimeoutError::Timeout) => sys::wait_for_key(Duration::ZERO)?,
            Err(_) => return Ok(None),
        }
    }
}

fn stops(k: &KeyEvent) -> bool {
    let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
    ctrl_c || matches!(k.code, KeyCode::Char('q') | KeyCode::Esc)
}

/// How long to wait for keys: short at first, so quick work ends at once.
fn pause(start: Instant) -> Duration {
    if start.elapsed() < TICK { Duration::from_millis(5) } else { TICK / 2 }
}

fn rescan(terminal: &mut DefaultTerminal, app: &mut App, dir: u32, opt: &Options) -> io::Result<()> {
    // Reached without symlinks, so the new scan is of the place the screen names. A folder
    // that was replaced, mounted over or unmounted is scanned with the one above it.
    let (dir, folder) = match Base::new(&app.tree).way(&app.tree, dir) {
        Ok((at, folder)) => (at, Ok(folder)),
        Err(_) => (ROOT, sys::walk_path(&app.tree.root)),
    };
    let (path, root) = (app.tree.full_path(dir), app.tree.root.clone());
    let tree = &app.tree;
    let new = folder.and_then(|at| {
        work_shown(terminal, Some(app), whole(&path), "q stop", |p| {
            let new = scan_at(at, path.clone(), &root, opt, p)?;
            let seen = look::after_rescan(tree, dir, &new, opt.threads, p);
            if p.stop.load(Ordering::Relaxed) { Err(io::ErrorKind::Interrupted.into()) } else { Ok((new, seen)) }
        })
    });
    match new {
        Ok((new, seen)) => app.rescanned(dir, new, seen),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Err(e),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => app.message = Some("Scan stopped".into()),
        Err(e) => app.message = Some(format!("Cannot scan: {}", reason(&e))),
    }
    Ok(())
}

fn whole(path: &Path) -> String {
    std::fs::canonicalize(path).map(|r| text::name(r.as_os_str())).unwrap_or_default()
}

/// Runs something that takes long, and shows how far it is and what it is about. `keys` are those
/// that stop it, if it can be stopped.
fn work_shown<T: Send>(terminal: &mut DefaultTerminal, app: Option<&App>, about: String, keys: &str, work: impl FnOnce(&scan::Progress) -> io::Result<T> + Send) -> io::Result<T> {
    let p = scan::Progress::default();
    std::thread::scope(|s| {
        let job = s.spawn(|| work(&p));
        let start = Instant::now();
        let mut watch = || {
            while !job.is_finished() {
                if pressed(pause(start))?.iter().any(stops) && !keys.is_empty() {
                    p.stop.store(true, Ordering::Relaxed);
                }
                if start.elapsed() < TICK {
                    continue;
                }
                p.locate.store(true, Ordering::Relaxed);
                terminal.draw(|f| {
                    let area = f.area();
                    let area = app.map_or(area, |app| {
                        app.paint(f);
                        // Also over what is beside the list.
                        Rect { width: area.width, ..app.window_in(area) }
                    });
                    let at = p.at.lock().map(|at| text::name(at.as_os_str())).unwrap_or_default();
                    let at = at.strip_prefix(&about).unwrap_or(&at).trim_start_matches('/');
                    let size = Some(p.bytes.load(Ordering::Relaxed)).filter(|bytes| *bytes > 0).map_or(String::new(), text::size);
                    let items = text::items(p.items.load(Ordering::Relaxed));
                    let columns = area.width.saturating_sub(2);
                    let mut lines = vec![moving(columns, start.elapsed(), Color::Blue), Line::default(), Line::raw(items), Line::styled(text::keep_ends(at, columns as usize), SOFT)];
                    // At the start the folder and its size are where they will be above the list.
                    let title = if app.is_none() {
                        lines[2].spans.insert(0, Span::raw("Scanning  "));
                        text::keep_end(&about, (columns as usize).saturating_sub(size.len() + keys.len() + 6))
                    } else {
                        lines[2].spans.push(Span::raw(if size.is_empty() { size.clone() } else { format!("   {size}") }));
                        "Scanning".into()
                    };
                    window(f.buffer_mut(), area, &title, keys, Color::Reset, lines);
                    if app.is_none() {
                        let x = area.x + 3 + text::width(&title) as u16;
                        f.buffer_mut().set_stringn(x, area.y, size, area.right().saturating_sub(x) as usize, SOFT);
                    }
                })?;
            }
            Ok(())
        };
        let watched: io::Result<()> = watch();
        if watched.is_err() {
            p.stop.store(true, Ordering::Relaxed);
        }
        let done = job.join().unwrap_or_else(|_| Err(io::Error::other("the scanner crashed")));
        watched.and(done)
    })
}

const ANSWERS: [(Answer, &str); 3] = [(Answer::Stop, "stop"), (Answer::Skip, "skip"), (Answer::SkipAll, "skip all")];

/// Deletes, or moves to the trash.
fn delete_shown(terminal: &mut DefaultTerminal, app: &mut App, victims: Vec<Victim>, to_trash: bool, opt: &Options) -> io::Result<()> {
    let p = delete::Progress::default();
    let base = Base::new(&app.tree);
    let (screen, tree, bins) = (&*app, &app.tree, &app.bins);
    let (tell, told) = mpsc::channel();
    let (reply, replies) = mpsc::channel();
    let done = AtomicBool::new(false);
    let ((out, moved, touched, found), known) = std::thread::scope(|s| {
        let job = s.spawn(|| {
            let (tell, replies) = (tell, replies);
            // Without an answer nothing more is deleted.
            let mut ask = |path: &Path, why: &str| match tell.send((path.to_owned(), why.to_owned())) {
                Ok(()) => replies.recv().unwrap_or(Answer::Stop),
                Err(_) => Answer::Stop,
            };
            let (out, moved) = if to_trash { bins.take(tree, &victims, &p, &mut ask) } else { (base.remove(tree, &victims, &p, &mut ask), Vec::new()) };
            // What is left is looked at again. Nothing goes any more.
            done.store(true, Ordering::Relaxed);
            let paths = victims.iter().map(|v| tree.root.join(&v.path));
            // The note of something that was missing already can be about the next one with its name.
            let gone: HashSet<Item> = out.gone.iter().copied().collect();
            let emptied = victims.iter().filter(|v| !to_trash && gone.contains(&v.item));
            let notes: Vec<PathBuf> = emptied.filter_map(|v| bins.forget(&tree.root.join(&v.path))).collect();
            // What changed on the way and could not be moved back has left something else there.
            let left: HashSet<PathBuf> = victims.iter().filter(|v| !gone.contains(&v.item)).map(|v| tree.root.join(&v.path)).collect();
            let swapped = moved.iter().filter(|m| left.contains(&m.from)).map(|m| m.from.clone());
            let new: Vec<PathBuf> = moved.iter().flat_map(|m| [m.path(), m.note()]).chain(swapped).chain(notes).collect();
            let (mut gone, new_there) = trash::changes(tree, &new, opt, &scan::Progress::default());
            gone.extend(out.gone.iter().chain(&out.missing));
            let seen = look::after_change(tree, &gone, &new_there, opt.threads);
            (out, moved, paths.chain(new).collect::<Vec<PathBuf>>(), (gone, new_there, seen))
        });
        let start = Instant::now();
        let mut asking: Option<(PathBuf, String, usize)> = None;
        let (mut known, mut visible) = (0, false);
        let mut watch = || {
            while !job.is_finished() {
                for k in pressed(pause(start))? {
                    match &mut asking {
                        None if stops(&k) => p.stop.store(true, Ordering::Relaxed),
                        None => {}
                        Some((.., n)) => match k.code {
                            KeyCode::Char('h') | KeyCode::Left => *n = n.saturating_sub(1),
                            // Only what is on the screen can be chosen, or stop.
                            KeyCode::Char('l') | KeyCode::Right if visible => *n = (*n + 1).min(ANSWERS.len() - 1),
                            _ if stops(&k) || (k.code == KeyCode::Enter && visible) => {
                                let _ = reply.send(if stops(&k) { Answer::Stop } else { ANSWERS[*n].0 });
                                asking = None;
                            }
                            _ => {}
                        },
                    }
                }
                if asking.is_none()
                    && let Ok((path, why)) = told.try_recv()
                {
                    asking = Some((path, why, 0));
                    known += 1;
                    visible = false;
                }
                if asking.is_none() && start.elapsed() < TICK {
                    continue;
                }
                let before = visible;
                terminal.draw(|f| {
                    screen.paint(f);
                    let area = Rect { width: f.area().width, ..screen.window_in(f.area()) };
                    visible = area.height >= 7 && area.width >= 40;
                    match &asking {
                        None => {
                            let line = Line::raw(text::items(p.removed.load(Ordering::Relaxed)));
                            let (title, corner, color) = match to_trash {
                                _ if done.load(Ordering::Relaxed) => ("Scanning", "", Color::Reset),
                                true => ("Moving", "q stop", Color::Reset),
                                false => ("Deleting", "q stop", Color::Red),
                            };
                            let line_color = if color == Color::Red { Color::Red } else { Color::Blue };
                            window(f.buffer_mut(), area, title, corner, color, vec![moving(area.width.saturating_sub(2), start.elapsed(), line_color), Line::default(), line]);
                        }
                        Some((path, why, n)) => {
                            let choices = ANSWERS.iter().enumerate().map(|(i, (_, name))| {
                                let on = if i == *n { Modifier::REVERSED | Modifier::BOLD } else { Modifier::empty() };
                                Span::styled(format!("  {name}  "), Style::new().add_modifier(on))
                            });
                            let mut lines = vec![Line::raw(text::keep_ends(&text::name(screen.whole_in_trash(path).as_os_str()), area.width.saturating_sub(2) as usize)), Line::styled(why.clone(), Style::new().fg(Color::Red))];
                            if !to_trash {
                                lines.push(Line::raw(format!("{} deleted so far", text::items(p.removed.load(Ordering::Relaxed)))));
                            }
                            lines.extend([Line::default(), Line::from(choices.collect::<Vec<_>>())]);
                            window(f.buffer_mut(), area, if to_trash { "Cannot move" } else { "Cannot delete" }, "Esc stop", Color::Red, lines);
                        }
                    }
                })?;
                // What was typed before the question could be read is no answer, except a stop.
                if asking.is_some() && visible && !before && typed_before(terminal)? {
                    let _ = reply.send(Answer::Stop);
                    asking = None;
                }
            }
            Ok(())
        };
        let watched: io::Result<()> = watch();
        if watched.is_err() {
            p.stop.store(true, Ordering::Relaxed);
        }
        drop(reply);
        let out = job.join().map_err(|_| io::Error::other("the delete crashed"));
        watched.and(out).map(|out| (out, known))
    })?;
    let (gone, new, seen) = found;
    app.changed(&gone, new, seen);
    app.touch(&touched);
    if to_trash { app.trashed(&victims, out, moved, known) } else { app.deleted(&victims, out, known) }
    Ok(())
}
