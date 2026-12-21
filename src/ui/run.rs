//! The event loop, and the work done while the screen stays alive.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::draw::window;
use super::{Action, App};
use crate::delete::{self, Answer, Base, Victim, reason};
use crate::scan::{self, Options, scan, scan_at};
use crate::sys;
use crate::text;
use crate::tree::{Item, ROOT, Tree};

/// Often enough to look alive, rarely enough to cost nothing.
const TICK: Duration = Duration::from_millis(80);
/// crossterm looks at the terminal only when it is given some time.
const GLANCE: Duration = Duration::from_millis(1);
/// Keys of one paste or of a held key come closer together than this.
const QUIET: Duration = Duration::from_millis(40);

/// Scans `path` and browses it until the user quits.
///
/// Read-only once is without deleting, twice also without a shell.
pub fn run(path: &Path, opt: &Options, read_only: u8) -> io::Result<()> {
    let mut terminal = open_terminal()?;
    // After a crash too.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        hook(info);
    }));
    let result = browse(&mut terminal, path, opt, read_only);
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

fn browse(terminal: &mut DefaultTerminal, path: &Path, opt: &Options, read_only: u8) -> io::Result<()> {
    let mut app = App::new(scan_shown(terminal, None, path, |p| scan(path, opt, p))?, read_only > 0);
    app.shell = read_only < 2;
    loop {
        terminal.draw(|f| app.draw(f))?;
        if app.wants_about() && !pending(TICK)? {
            app.explain();
            continue;
        }
        let asked = app.asks();
        // btrfs gives deleted space back some seconds later.
        while !pending(Duration::from_secs(1))? {
            if app.space_changed() {
                terminal.draw(|f| app.draw(f))?;
            }
        }
        let action = match event::read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => app.key(k),
            Event::Paste(text) => {
                app.paste(&text);
                Action::None
            }
            _ => Action::None,
        };
        if app.asks() && !asked {
            terminal.draw(|f| app.draw(f))?;
            // What was typed before the question could be read is no answer to it.
            typed_before()?;
        }
        match action {
            Action::None => {}
            Action::Quit => break,
            Action::Rescan(dir) => rescan(terminal, &mut app, dir, opt)?,
            Action::Delete(victims) => delete_shown(terminal, &mut app, victims)?,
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
    // Freeing millions of entries one by one only delays the exit.
    std::mem::forget(app);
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

/// Takes every key that was on its way when a question appeared, until none comes any more.
fn typed_before() -> io::Result<Vec<KeyEvent>> {
    let mut keys = Vec::new();
    loop {
        let more = pressed(QUIET)?;
        if more.is_empty() {
            return Ok(keys);
        }
        keys.extend(more);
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
    let (path, whole) = (app.tree.full_path(dir), app.tree.root.clone());
    let new = folder.and_then(|at| scan_shown(terminal, Some(app), &path, |p| scan_at(at, path.clone(), &whole, opt, p)));
    match new {
        Ok(new) => app.rescanned(dir, new),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Err(e),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => app.message = Some("Scan stopped".into()),
        Err(e) => app.message = Some(format!("Cannot scan: {}", reason(&e))),
    }
    Ok(())
}

fn scan_shown(terminal: &mut DefaultTerminal, app: Option<&App>, path: &Path, scan: impl FnOnce(&scan::Progress) -> io::Result<Tree> + Send) -> io::Result<Tree> {
    let p = scan::Progress::default();
    let root = std::fs::canonicalize(path).map(|r| text::name(r.as_os_str())).unwrap_or_default();
    std::thread::scope(|s| {
        let job = s.spawn(|| scan(&p));
        let start = Instant::now();
        let mut watch = || {
            while !job.is_finished() {
                if pressed(pause(start))?.iter().any(stops) {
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
                        app.window_in(area)
                    });
                    let at = p.at.lock().map(|at| text::name(at.as_os_str())).unwrap_or_default();
                    let at = at.strip_prefix(&root).unwrap_or(&at).trim_start_matches('/');
                    let lines = vec![
                        Line::raw(text::keep_end(&root, 64)),
                        Line::default(),
                        Line::raw(format!("{}, {}", text::items(p.items.load(Ordering::Relaxed)), text::size(p.bytes.load(Ordering::Relaxed)))),
                        Line::raw(text::keep_ends(at, 64)),
                    ];
                    window(f.buffer_mut(), area, "Scanning", if app.is_none() { "q quit" } else { "q stop" }, Color::Reset, lines);
                })?;
            }
            Ok(())
        };
        let watched: io::Result<()> = watch();
        if watched.is_err() {
            p.stop.store(true, Ordering::Relaxed);
        }
        let tree = job.join().unwrap_or_else(|_| Err(io::Error::other("the scanner crashed")));
        watched.and(tree)
    })
}

const ANSWERS: [(Answer, &str); 3] = [(Answer::Stop, "stop"), (Answer::Skip, "skip"), (Answer::SkipAll, "skip all")];

fn delete_shown(terminal: &mut DefaultTerminal, app: &mut App, victims: Vec<Victim>) -> io::Result<()> {
    let items: Vec<Item> = victims.iter().map(|v| v.item).collect();
    if app.keeper_is_gone(&items) {
        return Ok(());
    }
    let p = delete::Progress::default();
    let base = Base::new(&app.tree);
    let (screen, tree) = (&*app, &app.tree);
    let (tell, told) = mpsc::channel();
    let (reply, replies) = mpsc::channel();
    let (out, known) = std::thread::scope(|s| {
        let job = s.spawn(|| {
            let (tell, replies) = (tell, replies);
            // Without an answer nothing more is deleted.
            let mut ask = |path: &Path, why: &str| match tell.send((path.to_owned(), why.to_owned())) {
                Ok(()) => replies.recv().unwrap_or(Answer::Stop),
                Err(_) => Answer::Stop,
            };
            base.remove(tree, &victims, &p, &mut ask)
        });
        let start = Instant::now();
        let mut asking: Option<(PathBuf, String, usize)> = None;
        let (mut known, mut visible, mut fresh) = (0, false, false);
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
                    (visible, fresh) = (false, true);
                }
                if asking.is_none() && start.elapsed() < TICK {
                    continue;
                }
                terminal.draw(|f| {
                    screen.paint(f);
                    let area = screen.window_in(f.area());
                    visible = area.height >= 7 && area.width >= 40;
                    match &asking {
                        None => {
                            let line = Line::raw(text::items(p.removed.load(Ordering::Relaxed)));
                            window(f.buffer_mut(), area, "Deleting", "q stop", Color::Red, vec![line]);
                        }
                        Some((path, why, n)) => {
                            let choices = ANSWERS.iter().enumerate().map(|(i, (_, name))| {
                                let on = if i == *n { Modifier::REVERSED | Modifier::BOLD } else { Modifier::empty() };
                                Span::styled(format!("  {name}  "), Style::new().add_modifier(on))
                            });
                            let lines = vec![
                                Line::raw(text::keep_ends(&text::name(path.as_os_str()), 60)),
                                Line::styled(why.clone(), Style::new().fg(Color::Red)),
                                Line::raw(format!("{} deleted so far", text::items(p.removed.load(Ordering::Relaxed)))),
                                Line::default(),
                                Line::from(choices.collect::<Vec<_>>()),
                            ];
                            window(f.buffer_mut(), area, "Cannot delete", "Esc stop", Color::Red, lines);
                        }
                    }
                })?;
                // What was typed before the question could be read is no answer, except a stop.
                if std::mem::take(&mut fresh) && typed_before()?.iter().any(stops) {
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
    app.deleted(&victims, out, known);
    Ok(())
}
