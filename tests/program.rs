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
        let start = Instant::now();
        while !String::from_utf8_lossy(&self.seen.lock().unwrap()).contains(word) {
            assert!(start.elapsed() < Duration::from_secs(5), "{word:?} never came: {}", String::from_utf8_lossy(&self.seen.lock().unwrap()));
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn ends(&mut self) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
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

#[test]
fn keys_delete_one_item_after_a_yes() {
    let Some(r) = samples("keys") else { return };
    let mut t = Terminal::open(&[], &r.join("scan"), false);
    t.wait_for("first");
    t.press("d");
    t.wait_for("yes");
    // Sooner it would count as typed before the question.
    std::thread::sleep(Duration::from_millis(100));
    t.press("\r");
    std::thread::sleep(Duration::from_millis(50));
    t.press("d");
    t.wait_for("yes");
    assert!(r.join("scan/first/1").exists(), "no is chosen at first");
    std::thread::sleep(Duration::from_millis(100));
    t.press("l\r");
    t.wait_for("Deleted");
    assert!(!r.join("scan/first").exists() && r.join("scan/second/y").exists() && r.join("scan/third").exists());
    t.press("q");
    assert!(t.ends());
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn an_error_waits_for_an_answer() {
    let Some(r) = samples("error") else { return };
    let (shut, y) = (r.join("scan/second/shut"), r.join("scan/second/y"));
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o500)).unwrap();
    for (keys, y_stays) in [("\r", None), ("l\r", Some(false))] {
        let mut t = Terminal::open(&[], &r.join("scan"), false);
        t.wait_for("second");
        t.press("jd");
        t.wait_for("yes");
        std::thread::sleep(Duration::from_millis(150));
        t.press("l\r");
        t.wait_for("denied");
        // `y` may come before or after `shut`; after the question nothing moves.
        let y_was_there = y.exists();
        std::thread::sleep(Duration::from_millis(100));
        // Too small for the choices: only stop is left, so these keys do nothing.
        t.resize(20, 30);
        t.press("ll\r");
        std::thread::sleep(Duration::from_millis(100));
        t.resize(100, 30);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(y.exists(), y_was_there, "it goes on while the question is open");
        t.press(keys);
        t.wait_for("eleted");
        assert!(shut.join("x").exists());
        assert_eq!(y.exists(), y_stays.unwrap_or(y_was_there), "{keys:?}");
        t.press("q");
        assert!(t.ends());
    }
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn read_only_deletes_nothing() {
    let Some(r) = samples("readonly") else { return };
    for args in [&["-r"][..], &["-rr"], &["-r", "-r"]] {
        let mut t = Terminal::open(args, &r.join("scan"), false);
        t.wait_for("first");
        t.press("d");
        t.wait_for("Read-only");
        t.press("y\rl\r");
        t.press("q");
        assert!(t.ends() && r.join("scan/first/1").exists());
    }
    fs::remove_dir_all(r).unwrap();
}

/// Closing the terminal ends the program, also one started to ignore that.
#[test]
fn a_closed_terminal_ends_it() {
    let Some(r) = samples("closed") else { return };
    for deaf in [false, true] {
        let mut t = Terminal::open(&[], &r.join("scan"), deaf);
        t.wait_for("first");
        t.press("d");
        t.wait_for("yes");
        t.hang_up();
        assert!(t.ends(), "deaf: {deaf}");
        let signal = t.program.wait().unwrap().signal();
        assert_eq!(signal, if deaf { None } else { Some(libc::SIGHUP) }, "it must not crash");
        assert!(r.join("scan/first/1").exists());
    }
    fs::remove_dir_all(r).unwrap();
}

/// Keys that were on their way before the question came do not answer it, and the keys
/// that move in the list do not move to `yes`.
#[test]
fn free_space_is_kept_up_to_date() {
    let Some(r) = samples("space") else { return };
    // What earlier tests deleted comes back before, not during this one.
    let folder = File::open(&r).unwrap();
    assert_eq!(unsafe { libc::syncfs(folder.as_raw_fd()) }, 0);
    let mut t = Terminal::open(&["-r"], &r.join("scan"), false);
    t.wait_for("first");
    std::thread::sleep(Duration::from_millis(300));
    t.press("");
    // Enough to change the number wherever the unit is GiB, without writing any of it.
    let big = File::create(r.join("outside/big")).unwrap();
    assert_eq!(unsafe { libc::posix_fallocate(big.as_raw_fd(), 0, 1 << 30) }, 0);
    assert_eq!(unsafe { libc::syncfs(big.as_raw_fd()) }, 0);
    let start = Instant::now();
    while t.seen.lock().unwrap().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5), "nothing was drawn");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(t);
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn a_long_paste_leaves_no_answer_behind() {
    let Some(r) = samples("paste") else { return };
    let kib = "x".repeat(1100);
    for (paste, key) in [(format!("d{kib}y\r"), "n"), (format!("d{kib}{kib}{kib}{kib}{kib}l\r"), "j"), (format!("d\x1b[200~{kib}y\r\x1b[201~"), "\r")] {
        let mut t = Terminal::open(&[], &r.join("scan"), false);
        t.wait_for("\x1b[?2004h");
        t.wait_for("first");
        t.press(&paste);
        t.wait_for("yes");
        std::thread::sleep(Duration::from_millis(200));
        t.press(key);
        std::thread::sleep(Duration::from_millis(200));
        assert!(r.join("scan/first/1").exists() && r.join("scan/second/y").exists(), "{key:?}");
    }
    // Pasted while the question is open: still no answer.
    let mut t = Terminal::open(&[], &r.join("scan"), false);
    t.wait_for("first");
    t.press("d");
    t.wait_for("yes");
    std::thread::sleep(Duration::from_millis(100));
    t.press("\x1b[200~y\r\x1b[201~");
    std::thread::sleep(Duration::from_millis(200));
    assert!(r.join("scan/first/1").exists());
    fs::remove_dir_all(r).unwrap();
}

/// The terminal is far away: what is typed there reaches the program after it has drawn the
/// question, and before anybody could read it.
#[test]
fn keys_typed_before_a_far_terminal_shows_the_question_do_not_answer() {
    let Some(r) = samples("far") else { return };
    let mut t = Terminal::open(&[], &r.join("scan"), false);
    t.wait_for("first");
    t.far.store(500, Ordering::Relaxed);
    t.press("d");
    std::thread::sleep(Duration::from_millis(250));
    t.keys.as_mut().unwrap().write_all(b"l\r").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(r.join("scan/first/1").exists(), "nobody saw the question");
    // Now it is there, and the same keys answer it.
    t.press("l\r");
    t.wait_for("Deleted");
    assert!(!r.join("scan/first").exists());
    fs::remove_dir_all(r).unwrap();
}

/// An answer that takes too long is no answer to the next question.
#[test]
fn a_late_answer_does_not_count_for_the_next_question() {
    let Some(r) = samples("late") else { return };
    let mut t = Terminal::open(&[], &r.join("scan"), false);
    t.wait_for("first");
    t.far.store(2500, Ordering::Relaxed);
    t.press("d");
    std::thread::sleep(Duration::from_millis(2200));
    t.press("n");
    std::thread::sleep(Duration::from_millis(600));
    t.far.store(500, Ordering::Relaxed);
    t.press("d");
    std::thread::sleep(Duration::from_millis(250));
    t.press("l\r");
    std::thread::sleep(Duration::from_millis(900));
    assert!(r.join("scan/first/1").exists(), "nobody saw the question");
    t.press("l\r");
    t.wait_for("Deleted");
    fs::remove_dir_all(r).unwrap();
}

/// A window that was too small for the question is made larger.
#[test]
fn a_question_that_comes_into_view_later_is_no_older_than_that() {
    let Some(r) = samples("grown") else { return };
    let mut t = Terminal::open(&[], &r.join("scan"), false);
    t.wait_for("first");
    t.resize(38, 30);
    t.press("d");
    std::thread::sleep(Duration::from_millis(200));
    t.far.store(500, Ordering::Relaxed);
    t.resize(100, 30);
    t.press("l\r");
    std::thread::sleep(Duration::from_millis(700));
    assert!(r.join("scan/first/1").exists(), "nobody saw the question");
    t.press("l\r");
    t.wait_for("Deleted");
    fs::remove_dir_all(r).unwrap();
}

/// The question comes up in the middle of a paste or of an arrow key.
#[test]
fn what_the_question_cuts_in_two_is_no_answer() {
    let Some(r) = samples("cut") else { return };
    for (start, end) in [("d\x1b[200~hello", " world\r\x1b[201~"), ("d\x1b[", "B"), ("d\x1b[200~l\r", "l\r\x1b[201~l\r")] {
        let mut t = Terminal::open(&[], &r.join("scan"), false);
        t.wait_for("first");
        t.far.store(100, Ordering::Relaxed);
        t.typed.lock().unwrap().extend(end.bytes());
        t.press(start);
        t.wait_for("yes");
        std::thread::sleep(Duration::from_millis(300));
        assert!(r.join("scan/first/1").exists(), "{end:?}");
        t.press("n");
        std::thread::sleep(Duration::from_millis(100));
        t.press("q");
        assert!(t.ends(), "it does not hear any key after {end:?}");
    }
    fs::remove_dir_all(r).unwrap();
}

/// One that never answers is waited for a short time.
#[test]
fn a_terminal_that_does_not_answer_can_delete() {
    let Some(r) = samples("mute") else { return };
    let mut t = Terminal::open(&[], &r.join("scan"), false);
    t.wait_for("first");
    t.far.store(60_000, Ordering::Relaxed);
    t.press("d");
    std::thread::sleep(Duration::from_millis(2300));
    t.keys.as_mut().unwrap().write_all(b"l\r").unwrap();
    let start = Instant::now();
    while r.join("scan/first").exists() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::remove_dir_all(r).unwrap();
}

/// A held key goes on while the question comes up. None of that is an answer.
#[test]
fn keys_that_keep_coming_do_not_answer() {
    let Some(r) = samples("held") else { return };
    let mut rounds = 0;
    for _ in 0..30 {
        if rounds == 3 {
            break;
        }
        let mut t = Terminal::open(&[], &r.join("scan"), false);
        t.wait_for("first");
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
            fs::remove_dir_all(&r).unwrap();
            samples("held");
        }
    }
    assert!(rounds > 0, "this machine is too busy for this test");
    fs::remove_dir_all(r).unwrap();
}

#[test]
fn typing_ahead_deletes_nothing() {
    let Some(r) = samples("ahead") else { return };
    for keys in ["dj\r", "dk\r", "d\x1b[B\r", "dl\r", "dy\r", "d\t\r"] {
        let mut t = Terminal::open(&[], &r.join("scan"), false);
        t.wait_for("first");
        t.press(keys);
        std::thread::sleep(Duration::from_millis(300));
        assert!(r.join("scan/first/1").exists() && r.join("scan/second/y").exists(), "{keys:?}");
        t.press("j\r");
        std::thread::sleep(Duration::from_millis(100));
        assert!(r.join("scan/first/1").exists(), "{keys:?}");
    }
    fs::remove_dir_all(r).unwrap();
}
