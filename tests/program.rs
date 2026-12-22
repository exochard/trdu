//! Drives the program itself through a terminal: real keys, real deletes. Runs only in the
//! sandbox.

mod common;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Longer than anything takes on a busy machine.
const LONG: Duration = Duration::from_secs(20);

struct Terminal {
    keys: Option<File>,
    seen: Arc<Mutex<Vec<u8>>>,
    program: Child,
    closed: Arc<AtomicBool>,
    /// How long an answer of the terminal takes, in milliseconds.
    far: Arc<AtomicU64>,
    /// Typed right before the next answer.
    typed: Arc<Mutex<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        let _ = self.program.kill();
        let _ = self.program.wait();
    }
}

impl Terminal {
    /// `deaf` programs do not hear that their terminal is gone.
    fn open(args: &[&str], folder: &Path, deaf: bool) -> Self {
        let (mut ours, mut theirs) = (0, 0);
        let size = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
        assert_eq!(unsafe { libc::openpty(&raw mut ours, &raw mut theirs, std::ptr::null_mut(), std::ptr::null(), &raw const size) }, 0);
        for fd in [ours, theirs] {
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        let (ours, theirs) = unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) };
        let mut c = Command::new(env!("CARGO_BIN_EXE_trdu"));
        c.args(args).arg(folder).env("TERM", "xterm-256color").env("SHELL", "/bin/true");
        c.env("XDG_STATE_HOME", folder.with_file_name("state")).env("XDG_DATA_HOME", folder.with_file_name("data"));
        c.stdin(Stdio::from(theirs.try_clone().unwrap())).stdout(Stdio::from(theirs.try_clone().unwrap())).stderr(Stdio::from(theirs));
        unsafe {
            c.pre_exec(move || {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY, 0);
                if deaf {
                    libc::signal(libc::SIGHUP, libc::SIG_IGN);
                }
                Ok(())
            });
        }
        let program = c.spawn().unwrap();
        let (seen, closed) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicBool::new(false)));
        let (far, typed) = (Arc::new(AtomicU64::new(0)), Arc::new(Mutex::new(Vec::new())));
        let (mut from, to, stop, wait, before) = (ours.try_clone().unwrap(), seen.clone(), closed.clone(), far.clone(), typed.clone());
        let reader = std::thread::spawn(move || {
            let (mut part, mut last) = ([0; 4096], String::new());
            let mut p = libc::pollfd { fd: from.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            while !stop.load(Ordering::Relaxed) {
                if unsafe { libc::poll(&raw mut p, 1, 20) } > 0 {
                    let Ok(n @ 1..) = from.read(&mut part) else { break };
                    to.lock().unwrap().extend_from_slice(&part[..n]);
                    // Where is the cursor? Where it was moved to last.
                    last.push_str(&String::from_utf8_lossy(&part[..n]));
                    while let Some((drawn, rest)) = last.split_once("\x1b[6n") {
                        let place = drawn.rsplit("\x1b[").find_map(|code| code.strip_suffix('H')).unwrap().to_owned();
                        last = format!("\x1b[{place}H{rest}");
                        std::thread::sleep(Duration::from_millis(wait.load(Ordering::Relaxed)));
                        let mut answer = std::mem::take(&mut *before.lock().unwrap());
                        answer.extend(format!("\x1b[{place}R").bytes());
                        let _ = from.write_all(&answer);
                    }
                }
            }
        });
        Self { keys: Some(ours), seen, program, closed, far, typed, reader: Some(reader) }
    }
    fn press(&mut self, keys: &str) {
        self.seen.lock().unwrap().clear();
        self.keys.as_mut().unwrap().write_all(keys.as_bytes()).unwrap();
    }
    fn resize(&mut self, columns: u16, rows: u16) {
        let size = libc::winsize { ws_row: rows, ws_col: columns, ws_xpixel: 0, ws_ypixel: 0 };
        assert_eq!(unsafe { libc::ioctl(self.keys.as_ref().unwrap().as_raw_fd(), libc::TIOCSWINSZ, &raw const size) }, 0);
        std::thread::sleep(Duration::from_millis(200));
    }
    /// Closes our end of the line.
    fn hang_up(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        self.reader.take().unwrap().join().unwrap();
        self.keys = None;
    }
    /// Waits for one word: the program sends only what changed, so spaces are skipped.
    fn wait_for(&self, word: &str) {
        self.wait_for_one(&[word]);
    }
    /// The same for the first of these words. Returns which.
    fn wait_for_one(&self, words: &[&str]) -> usize {
        let start = Instant::now();
        loop {
            let seen = String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned();
            if let Some(n) = words.iter().position(|word| seen.contains(word)) {
                return n;
            }
            assert!(start.elapsed() < LONG, "{words:?} never came: {seen}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    /// Waits until the program waits for keys, however busy the machine is. What is typed sooner
    /// after a question came up is no answer to it.
    fn idle(&self) {
        let (status, start) = (format!("/proc/{}/status", self.program.id()), Instant::now());
        let (mut slept, mut since, mut first) = (0, Instant::now(), None);
        // Its short waits are of up to 80 ms, and few when a question comes up. While it asks about
        // an error it has no longer ones.
        while since.elapsed() < Duration::from_millis(120) && slept < first.unwrap_or(slept) + 12 {
            assert!(start.elapsed() < LONG, "it never waits for keys");
            std::thread::sleep(Duration::from_millis(5));
            let status = fs::read_to_string(&status).unwrap_or_default();
            let field = |name: &str| status.lines().find_map(|l| l.strip_prefix(name)).unwrap_or_default().trim().to_owned();
            // How often it went to sleep. Between two equal numbers it did nothing.
            let sleeps: u64 = field("voluntary_ctxt_switches:").parse().unwrap_or(0);
            if sleeps != slept || !field("State:").starts_with('S') {
                (slept, since) = (sleeps, Instant::now());
            }
            first.get_or_insert(sleeps);
        }
    }
    fn ends(&mut self) -> bool {
        let start = Instant::now();
        while start.elapsed() < LONG {
            if self.program.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

fn samples(name: &str) -> Option<PathBuf> {
    let r = common::place_to_delete(name)?;
    for (file, kib) in [("scan/first/1", 300), ("scan/first/2", 200), ("scan/second/shut/x", 100), ("scan/second/y", 100), ("scan/third", 20), ("outside/keep", 1)] {
        let path = r.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![7; kib * 1024]).unwrap();
        File::open(&path).unwrap().sync_all().unwrap();
    }
    Some(r)
}

/// Runs a test in both views, each with its own samples.
fn in_both_views(name: &str, test: impl Fn(&str, &Path) + Sync) {
    let run = |view| {
        let Some(r) = samples(&format!("{name}{view}")) else { return };
        test(view, &r);
        fs::remove_dir_all(r).unwrap();
    };
    std::thread::scope(|s| {
        s.spawn(|| run("--simple"));
        run("--advanced");
    });
}

#[test]
fn keys_delete_one_item_after_an_answer() {
    in_both_views("keys", |view, r| {
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        t.press("d");
        t.wait_for("delete");
        answer(&mut t, "\r");
        answer(&mut t, "d");
        t.wait_for("delete");
        assert!(r.join("scan/first/1").exists(), "no is chosen at first");
        answer(&mut t, "y\r");
        t.wait_for("Deleted");
        assert!(!r.join("scan/first").exists() && r.join("scan/second/y").exists() && r.join("scan/third").exists());
        t.press("q");
        assert!(t.ends());
    });
}

#[test]
fn an_error_waits_for_an_answer() {
    in_both_views("error", |view, r| {
        let (shut, y) = (r.join("scan/second/shut"), r.join("scan/second/y"));
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o500)).unwrap();
        for (keys, y_stays) in [("\r", None), ("l\r", Some(false))] {
            let mut t = Terminal::open(&[view], &r.join("scan"), false);
            t.wait_for("help");
            t.press("jd");
            t.wait_for("delete");
            answer(&mut t, "y\r");
            t.wait_for("denied");
            // `y` may come before or after `shut`; after the question nothing moves.
            let y_was_there = y.exists();
            t.idle();
            // Too small for the choices: only stop is left, so these keys do nothing.
            t.resize(20, 30);
            answer(&mut t, "ll\r");
            t.idle();
            t.resize(100, 30);
            t.idle();
            assert_eq!(y.exists(), y_was_there, "it goes on while the question is open");
            t.press(keys);
            t.wait_for("eleted");
            assert!(shut.join("x").exists());
            assert_eq!(y.exists(), y_stays.unwrap_or(y_was_there), "{keys:?}");
            t.press("q");
            assert!(t.ends());
        }
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
    });
}

#[test]
fn read_only_deletes_nothing() {
    in_both_views("readonly", |view, r| {
        for args in [&[view, "-r"][..], &[view, "-rr"], &["-r", view, "-r"]] {
            let mut t = Terminal::open(args, &r.join("scan"), false);
            t.wait_for("help");
            t.press("d");
            t.wait_for("Read-only");
            t.press("y\rl\r");
            // Not even which view was used last.
            t.press("vq");
            assert!(t.ends() && r.join("scan/first/1").exists());
            assert!(!r.join("state").exists());
        }
    });
}

/// Closing the terminal ends the program, also one started to ignore that.
#[test]
fn a_closed_terminal_ends_it() {
    in_both_views("closed", |view, r| {
        for deaf in [false, true] {
            let mut t = Terminal::open(&[view], &r.join("scan"), deaf);
            t.wait_for("help");
            t.press("d");
            t.wait_for("delete");
            t.hang_up();
            assert!(t.ends(), "deaf: {deaf}");
            let signal = t.program.wait().unwrap().signal();
            assert_eq!(signal, if deaf { None } else { Some(libc::SIGHUP) }, "it must not crash");
            assert!(r.join("scan/first/1").exists());
        }
    });
}

/// Keys that were on their way before the question came do not answer it, and the keys
/// that move in the list do not move to another answer.
#[test]
fn free_space_is_kept_up_to_date() {
    in_both_views("space", |view, r| {
        // What earlier tests deleted comes back before, not during this one.
        let folder = File::open(r).unwrap();
        assert_eq!(unsafe { libc::syncfs(folder.as_raw_fd()) }, 0);
        let mut t = Terminal::open(&[view, "-r"], &r.join("scan"), false);
        t.wait_for("help");
        std::thread::sleep(Duration::from_millis(300));
        t.press("");
        let big = File::create(r.join("outside/big")).unwrap();
        // Enough to change the number wherever the unit is GiB, without writing any of it. More
        // than once, because another test can give back as much in the same second.
        let drawn = (0..6).any(|gib| {
            assert_eq!(unsafe { libc::posix_fallocate(big.as_raw_fd(), gib << 30, 1 << 30) }, 0);
            assert_eq!(unsafe { libc::syncfs(big.as_raw_fd()) }, 0);
            (0..100).any(|_| {
                std::thread::sleep(Duration::from_millis(20));
                !t.seen.lock().unwrap().is_empty()
            })
        });
        assert!(drawn, "nothing was drawn");
        drop(t);
    });
}

#[test]
fn a_long_paste_leaves_no_answer_behind() {
    in_both_views("paste", |view, r| {
        let kib = "x".repeat(1100);
        for (paste, key) in [(format!("d{kib}y\r"), "n"), (format!("d{kib}{kib}{kib}{kib}{kib}l\r"), "j"), (format!("d\x1b[200~{kib}y\r\x1b[201~"), "\r")] {
            let mut t = Terminal::open(&[view], &r.join("scan"), false);
            t.wait_for("\x1b[?2004h");
            t.wait_for("help");
            t.press(&paste);
            t.wait_for("delete");
            answer(&mut t, key);
            t.idle();
            assert!(r.join("scan/first/1").exists() && r.join("scan/second/y").exists(), "{key:?}");
        }
        // Pasted while the question is open: still no answer.
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        t.press("d");
        t.wait_for("delete");
        answer(&mut t, "\x1b[200~y\r\x1b[201~");
        t.idle();
        assert!(r.join("scan/first/1").exists());
    });
}

/// The terminal is far away: what is typed there reaches the program after it has drawn the
/// question, and before anybody could read it.
#[test]
fn keys_typed_before_a_far_terminal_shows_the_question_do_not_answer() {
    in_both_views("far", |view, r| {
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        t.far.store(500, Ordering::Relaxed);
        t.press("d");
        std::thread::sleep(Duration::from_millis(250));
        t.keys.as_mut().unwrap().write_all(b"y\r").unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(r.join("scan/first/1").exists(), "nobody saw the question");
        // Now it is there, and the same keys answer it.
        t.press("y\r");
        t.wait_for("Deleted");
        assert!(!r.join("scan/first").exists());
    });
}

/// An answer that takes too long is no answer to the next question.
#[test]
fn a_late_answer_does_not_count_for_the_next_question() {
    in_both_views("late", |view, r| {
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        t.far.store(2500, Ordering::Relaxed);
        t.press("d");
        std::thread::sleep(Duration::from_millis(2200));
        t.press("n");
        std::thread::sleep(Duration::from_millis(600));
        t.far.store(500, Ordering::Relaxed);
        t.press("d");
        std::thread::sleep(Duration::from_millis(250));
        t.press("y\r");
        std::thread::sleep(Duration::from_millis(900));
        assert!(r.join("scan/first/1").exists(), "nobody saw the question");
        t.press("y\r");
        t.wait_for("Deleted");
    });
}

/// A window that was too small for the question is made larger.
#[test]
fn a_question_that_comes_into_view_later_is_no_older_than_that() {
    in_both_views("grown", |view, r| {
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        t.resize(38, 30);
        t.press("d");
        std::thread::sleep(Duration::from_millis(200));
        t.far.store(500, Ordering::Relaxed);
        t.resize(100, 30);
        t.press("y\r");
        std::thread::sleep(Duration::from_millis(700));
        assert!(r.join("scan/first/1").exists(), "nobody saw the question");
        t.press("y\r");
        t.wait_for("Deleted");
    });
}

/// The question comes up in the middle of a paste or of an arrow key.
#[test]
fn what_the_question_cuts_in_two_is_no_answer() {
    in_both_views("cut", |view, r| {
        for (start, end) in [("d\x1b[200~hello", " world\r\x1b[201~"), ("d\x1b[", "B"), ("d\x1b[200~l\r", "l\r\x1b[201~l\r")] {
            let mut t = Terminal::open(&[view], &r.join("scan"), false);
            t.wait_for("help");
            t.far.store(100, Ordering::Relaxed);
            t.typed.lock().unwrap().extend(end.bytes());
            t.press(start);
            t.wait_for("delete");
            t.idle();
            assert!(r.join("scan/first/1").exists(), "{end:?}");
            t.press("n");
            answer(&mut t, "q");
            assert!(t.ends(), "it does not hear any key after {end:?}");
        }
    });
}

/// One that never answers is waited for a short time.
#[test]
fn a_terminal_that_does_not_answer_can_delete() {
    in_both_views("mute", |view, r| {
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        t.far.store(60_000, Ordering::Relaxed);
        t.press("d");
        std::thread::sleep(Duration::from_millis(2300));
        t.keys.as_mut().unwrap().write_all(b"y\r").unwrap();
        let start = Instant::now();
        while r.join("scan/first").exists() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
    });
}

/// A held key goes on while the question comes up. None of that is an answer.
#[test]
fn keys_that_keep_coming_do_not_answer() {
    in_both_views("held", |view, r| {
        let mut rounds = 0;
        for _ in 0..30 {
            if rounds == 3 {
                break;
            }
            let mut t = Terminal::open(&[view], &r.join("scan"), false);
            t.wait_for("help");
            t.press("d");
            let (mut last, mut longest) = (Instant::now(), Duration::ZERO);
            for key in "l\r".repeat(60).chars() {
                t.keys.as_mut().unwrap().write_all(&[key as u8]).unwrap();
                std::thread::sleep(Duration::from_millis(2));
                longest = longest.max(last.elapsed());
                last = Instant::now();
            }
            // On a busy machine this test can be held up itself, and then it proves nothing.
            if longest < Duration::from_millis(30) {
                rounds += 1;
                assert!(r.join("scan/first/1").exists(), "{longest:?}");
            } else if !r.join("scan/first").exists() {
                fs::remove_dir_all(r).unwrap();
                samples(&format!("held{view}"));
            }
        }
        assert!(rounds > 0, "this machine is too busy for this test");
    });
}

#[test]
fn typing_ahead_deletes_nothing() {
    in_both_views("ahead", |view, r| {
        for keys in ["dj\r", "dk\r", "d\x1b[B\r", "dl\r", "dy\r", "dt\r", "d\t\r"] {
            let mut t = Terminal::open(&[view], &r.join("scan"), false);
            t.wait_for("help");
            t.press(keys);
            t.wait_for("delete");
            t.idle();
            assert!(r.join("scan/first/1").exists() && r.join("scan/second/y").exists(), "{keys:?}");
            t.press("j\r");
            t.idle();
            assert!(r.join("scan/first/1").exists(), "{keys:?}");
        }
    });
}

/// Presses keys once the program waits for them.
fn answer(t: &mut Terminal, keys: &str) {
    t.idle();
    t.press(keys);
}

#[test]
fn a_move_to_the_trash_is_undone() {
    in_both_views("undo", |view, r| {
        let (files, info) = (r.join("data/Trash/files"), r.join("data/Trash/info"));
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        for name in ["first", "second"] {
            t.press("d");
            t.wait_for("trash");
            // The second answer, after `no`.
            answer(&mut t, "l\r");
            t.wait_for("Moved");
            t.wait_for("undo");
            assert!(!r.join("scan").join(name).exists() && files.join(name).exists() && info.join(format!("{name}.trashinfo")).exists());
        }
        // The last one first. Another one with its name is not replaced, and does not stand in the
        // way of the move before.
        fs::create_dir(r.join("scan/second")).unwrap();
        fs::write(r.join("scan/second/new"), vec![7; 700 << 10]).unwrap();
        t.press("z");
        t.wait_for("there");
        assert!(files.join("second/y").exists() && !r.join("scan/second/y").exists());
        answer(&mut t, "\r");
        // And it is listed.
        t.wait_for("700.0");
        answer(&mut t, "z");
        t.wait_for("back");
        assert!(r.join("scan/first/1").exists() && files.join("second/y").exists());
        fs::remove_dir_all(r.join("scan/second")).unwrap();
        answer(&mut t, "z");
        t.wait_for("second");
        assert!(r.join("scan/second/shut/x").exists() && fs::read_dir(&info).unwrap().count() == 0);
        answer(&mut t, "z");
        t.wait_for("hing to undo");
        t.press("q");
        assert!(t.ends());
    });
}

#[test]
fn the_trash_gives_back_and_is_emptied() {
    in_both_views("empty", |view, r| {
        let (files, info) = (r.join("data/Trash/files"), r.join("data/Trash/info"));
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        t.press("  d");
        t.wait_for("trash");
        answer(&mut t, "t\r");
        t.wait_for("Moved");
        assert!(files.join("first").exists() && files.join("second").exists() && r.join("scan/third").exists());
        t.press("T");
        t.wait_for("back");
        // The largest first.
        answer(&mut t, "jz");
        t.wait_for("back");
        assert!(r.join("scan/second/y").exists() && files.join("first").exists());
        // Another look at the trash, and at nothing else.
        fs::write(files.join("dropped"), "x").unwrap();
        answer(&mut t, "r");
        t.wait_for("dropped");
        fs::remove_file(files.join("dropped")).unwrap();
        answer(&mut t, "r");
        t.idle();
        // The view goes with the user, there and back.
        let other = if view == "--simple" { "advanced\n" } else { "simple\n" };
        answer(&mut t, "v");
        t.idle();
        assert_eq!(fs::read_to_string(r.join("state/trdu/view")).unwrap(), other);
        // One key means something in one of the two only.
        answer(&mut t, "\x1b");
        t.idle();
        t.press("s");
        t.idle();
        assert_eq!(String::from_utf8_lossy(&t.seen.lock().unwrap()).contains("advanced"), other == "simple\n");
        answer(&mut t, "vT");
        t.wait_for("empty");
        // What is typed before the question is there does not empty it.
        answer(&mut t, "ey\r");
        t.wait_for("delete");
        t.idle();
        assert!(files.join("first/1").exists());
        t.press("\r");
        answer(&mut t, "e");
        t.wait_for("delete");
        answer(&mut t, "y\r");
        t.wait_for("Deleted");
        assert!(fs::read_dir(&files).unwrap().count() == 0 && fs::read_dir(&info).unwrap().count() == 0);
        // The list from before knows what is back and that nothing is left to undo.
        answer(&mut t, "\x1b");
        t.wait_for("second");
        answer(&mut t, "z");
        t.wait_for("hing to undo");
        answer(&mut t, "\x1b[Hd");
        t.wait_for("delete");
        answer(&mut t, "y\r");
        t.wait_for("Deleted");
        assert!(!r.join("scan/second").exists() && r.join("scan/third").exists());
        t.press("q");
        assert!(t.ends());
    });
}

/// A folder and something that was in it come back together, whichever is listed first.
#[test]
fn a_folder_comes_back_before_what_was_in_it() {
    in_both_views("nested", |view, r| {
        for (name, from, file) in [("inner", "new/inner", "x"), ("new", "new", "y")] {
            fs::create_dir_all(r.join("data/Trash/files").join(name)).unwrap();
            fs::create_dir_all(r.join("data/Trash/info")).unwrap();
            fs::write(r.join("data/Trash/files").join(name).join(file), vec![7; if name == "inner" { 90 << 10 } else { 4 << 10 }]).unwrap();
            fs::write(r.join(format!("data/Trash/info/{name}.trashinfo")), format!("[Trash Info]\nPath={}\nDeletionDate=2026-12-01T10:00:00\n", r.join("scan").join(from).display())).unwrap();
        }
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        t.press("T");
        t.wait_for("inner");
        answer(&mut t, "*z");
        t.wait_for("back");
        assert!(r.join("scan/new/y").exists() && r.join("scan/new/inner/x").exists());
        answer(&mut t, "\x1b");
        t.wait_for("new");
        t.press("q");
        assert!(t.ends());
    });
}

/// Another program writes into a folder that is on its way, and puts something else in its place:
/// what is in the trash cannot go back, and the list has what is there now.
#[test]
fn what_changed_on_the_way_is_said() {
    in_both_views("stuck", |view, r| {
        let (doc, trash) = (r.join("scan/doc"), r.join("data/Trash"));
        fs::remove_dir_all(r.join("scan")).unwrap();
        fs::write(r.join("third"), vec![7; 300 << 10]).unwrap();
        for _ in 0..20 {
            // All of them are looked at again once they are in the trash, which takes a moment.
            let parts: Vec<String> = (0..300).map(|n| n.to_string()).collect();
            parts.iter().for_each(|n| fs::create_dir_all(doc.join(n)).unwrap());
            let mut t = Terminal::open(&[view], &r.join("scan"), false);
            t.wait_for("help");
            t.press("d");
            t.wait_for("trash");
            let said = std::thread::scope(|s| {
                s.spawn(|| {
                    let start = Instant::now();
                    while fs::hard_link(r.join("third"), &doc).is_err() && start.elapsed() < LONG {}
                    parts.iter().for_each(|n| drop(fs::write(trash.join("files/doc").join(n).join("new"), "new")));
                });
                answer(&mut t, "t\r");
                t.wait_for_one(&["in the trash now", "Moved"])
            });
            if said == 0 {
                assert!(doc.is_file() && trash.join("files/doc").is_dir());
                answer(&mut t, "\r");
                t.wait_for("300.0");
                answer(&mut t, "z");
                t.wait_for("there now");
                return;
            }
            // Too late. Another try, without the program.
            drop(t);
            fs::remove_file(&doc).unwrap();
            fs::remove_dir_all(r.join("data")).unwrap();
        }
        panic!("it never happened");
    });
}

/// Something that is gone already may have made place for another one with its name.
#[test]
fn the_note_of_the_next_one_stays() {
    in_both_views("next-note", |view, r| {
        let trash = r.join("data/Trash");
        for part in ["files", "info"] {
            fs::create_dir_all(trash.join(part)).unwrap();
        }
        fs::write(trash.join("files/old"), "x").unwrap();
        fs::write(trash.join("info/old.trashinfo"), "[Trash Info]\nPath=/old\n").unwrap();
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        t.press("T");
        t.wait_for("back");
        answer(&mut t, "d");
        t.wait_for("delete");
        fs::remove_file(trash.join("files/old")).unwrap();
        fs::write(trash.join("info/old.trashinfo"), "[Trash Info]\nPath=/next\n").unwrap();
        answer(&mut t, "y\r");
        t.wait_for("lready gone");
        assert!(trash.join("info/old.trashinfo").exists());
        t.press("\x03");
        assert!(t.ends());
    });
}

/// With `-r` one can look into the trash, and that is all.
#[test]
fn read_only_leaves_the_trash_alone() {
    in_both_views("trash-readonly", |view, r| {
        fs::create_dir_all(r.join("data/Trash/files/old")).unwrap();
        fs::create_dir(r.join("data/Trash/info")).unwrap();
        fs::write(r.join("data/Trash/files/old/x"), "x").unwrap();
        fs::write(r.join("data/Trash/info/old.trashinfo"), format!("[Trash Info]\nPath={}\nDeletionDate=2026-12-01T10:00:00\n", r.join("scan/old").display())).unwrap();
        for args in [&[view, "-r"][..], &[view, "-rr"]] {
            let mut t = Terminal::open(args, &r.join("scan"), false);
            t.wait_for("help");
            for key in ["d", "z"] {
                t.press(key);
                t.wait_for("Read-only");
                t.press("t\ry\r\x1b");
                t.idle();
            }
            t.press("T");
            t.wait_for("back");
            for key in ["z", "d", "e"] {
                answer(&mut t, "j");
                t.press(key);
                t.wait_for("Read-only");
                t.press("y\r");
            }
            t.press("\x03");
            assert!(t.ends());
            assert!(r.join("data/Trash/files/old/x").exists() && r.join("data/Trash/info/old.trashinfo").exists() && r.join("scan/first/1").exists());
            assert!(!r.join("scan/old").exists() && !r.join("state").exists());
        }
    });
}

/// A folder that cannot go as a whole is asked about, and the rest goes.
#[test]
fn what_cannot_be_moved_is_said() {
    in_both_views("trash-error", |view, r| {
        let mut t = Terminal::open(&[view], &r.join("scan"), false);
        t.wait_for("help");
        t.press("  d");
        t.wait_for("trash");
        t.idle();
        fs::write(r.join("scan/first/new"), "new").unwrap();
        t.press("t\r");
        t.wait_for("holds");
        assert!(r.join("scan/second").exists(), "it waits for an answer");
        answer(&mut t, "l\r");
        t.wait_for("Moved");
        assert!(r.join("scan/first/1").exists() && !r.join("scan/second").exists() && r.join("data/Trash/files/second/y").exists());
        t.press("q");
        assert!(t.ends());
    });
}

/// The first start is simple. After that the view used last comes back, unless an option names
/// one, and then only for that run.
#[test]
fn the_view_used_last_comes_back() {
    let Some(r) = samples("view") else { return };
    let kept = || fs::read_to_string(r.join("state/trdu/view")).ok();
    let start = |args: &[&str], keys: &str| {
        let mut t = Terminal::open(args, &r.join("scan"), false);
        t.wait_for("help");
        let advanced = String::from_utf8_lossy(&t.seen.lock().unwrap()).contains("Modified");
        t.press(&format!("{keys}q"));
        assert!(t.ends());
        advanced
    };
    assert!(!start(&[], "jj"));
    assert_eq!(kept(), None, "nobody chose a view yet");
    assert!(start(&["--advanced"], ""));
    assert_eq!(kept(), None);
    assert!(!start(&[], "v"));
    assert_eq!(kept().as_deref(), Some("advanced\n"));
    assert!(!start(&["--simple"], "j"));
    assert!(start(&[], "?v"), "an option is for one run");
    assert_eq!(kept().as_deref(), Some("simple\n"));
    assert!(!start(&[], ""));
    // Only a file of its own is read and written, not what somebody put in its place.
    let (view, keep) = (r.join("state/trdu/view"), r.join("outside/keep"));
    fs::remove_file(&view).unwrap();
    std::os::unix::fs::symlink(&keep, &view).unwrap();
    assert!(!start(&[], "v"));
    assert_eq!(fs::read(&keep).unwrap(), vec![7; 1024]);
    fs::remove_file(&view).unwrap();
    let pipe = std::ffi::CString::new(view.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    assert!(!start(&[], "v"), "and trdu does not wait for one");
    // No place to keep it: that is no error.
    fs::remove_dir_all(r.join("state")).unwrap();
    fs::write(r.join("state"), "").unwrap();
    assert!(!start(&[], "vvv"));
    fs::remove_dir_all(r).unwrap();
}
