use std::fmt::Write as _;
use std::io::{IsTerminal, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use lexopt::prelude::*;
use trdu::scan::{Options, Progress, scan};
use trdu::text;
use trdu::tree::{ROOT, Tree, flag};

const HELP: &str = "\
Usage: trdu [options] [folder]

  -x, --one-file-system  do not enter other mounts
  -r, --read-only        no delete, no trash; -rr: no shell either
      --simple           only the essentials
      --advanced         every column and key; v switches
  -p, --plain            print a list and exit
  -n, --lines <n>        length of that list (default 20)
      --no-shared        count shared data every time, as du does (faster)
  -j, --threads <n>      scanner threads (default 64)
  -h, --help
  -V, --version";

struct Args {
    path: PathBuf,
    lines: usize,
    plain: bool,
    read_only: u8,
    /// Without it the view used last.
    simple: Option<bool>,
    scan: Options,
}

fn args() -> Result<Option<Args>, lexopt::Error> {
    let mut a = Args { path: ".".into(), lines: 20, plain: false, read_only: 0, simple: None, scan: Options::default() };
    let mut p = lexopt::Parser::from_env();
    while let Some(arg) = p.next()? {
        match arg {
            Short('p') | Long("plain") => a.plain = true,
            Short('n') | Long("lines") => (a.lines, a.plain) = (p.value()?.parse()?, true),
            Short('r') | Long("read-only") => a.read_only = a.read_only.saturating_add(1),
            Long("simple") => a.simple = Some(true),
            Long("advanced") => a.simple = Some(false),
            Short('x') | Long("one-file-system") => a.scan.one_mount = true,
            Long("no-shared") => a.scan.extents = false,
            Short('j') | Long("threads") => a.scan.threads = p.value()?.parse()?,
            Short('h') | Long("help") => {
                println!("{HELP}");
                return Ok(None);
            }
            Short('V') | Long("version") => {
                println!("trdu {}\nKeys and rules for deleting from ncdu by Yorhel, https://dev.yorhel.nl/ncdu", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            Value(v) => a.path = v.into(),
            other => return Err(other.unexpected()),
        }
    }
    Ok(Some(a))
}

fn main() -> ExitCode {
    let a = match args() {
        Ok(Some(a)) => a,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("trdu: {e}. Try --help.");
            return ExitCode::from(2);
        }
    };
    let screen = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    let done = if a.plain || !screen { print(&a) } else { trdu::ui::run(&a.path, &a.scan, a.read_only, a.simple) };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Not `eprintln`, which panics when the terminal is gone.
            let _ = writeln!(std::io::stderr(), "trdu: cannot scan {}: {e}", a.path.display());
            ExitCode::FAILURE
        }
    }
}

fn print(a: &Args) -> std::io::Result<()> {
    let start = Instant::now();
    let tree = scan(&a.path, &a.scan, &Progress::default())?;
    let text = report(&tree, a, start.elapsed().as_secs_f64());
    // A closed pipe, as with `trdu | head`, is not an error worth reporting.
    let _ = std::io::stdout().write_all(text.as_bytes());
    let _ = std::io::stdout().flush();
    // Freeing millions of entries one by one only delays the exit.
    std::mem::forget(tree);
    Ok(())
}

fn report(tree: &Tree, a: &Args, seconds: f64) -> String {
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let paint = |code: &str, s: String| if color { format!("\x1b[{code}m{s}\x1b[0m") } else { s };
    let mut out = String::new();
    let total = *tree.total();

    let mut items: Vec<_> = tree.children(ROOT).collect();
    items.sort_unstable_by_key(|(_, e)| std::cmp::Reverse(tree.disk(e)));
    let _ = writeln!(out, "{}", paint("2", format!("{:>11} {:>11}", "On disk", "Frees")));
    for (i, e) in items.iter().take(a.lines) {
        let disk = text::disk(tree.disk(e), tree.at_most(*i));
        let frees = tree.frees(*i);
        let frees = text::frees(frees.0, frees.1);
        let name = text::name(tree.name(*i));
        let name = if e.is_dir() { paint("1", format!("{name}/")) } else { name };
        let note = if e.has(flag::SKIPPED) { "  other mount" } else { "" };
        let _ = writeln!(out, "{disk:>11} {}  {name}{note}", paint("2", format!("{frees:>11}")));
    }
    if items.len() > a.lines {
        let _ = writeln!(out, "{:>25}{} more", "", items.len() - a.lines);
    }

    let _ = writeln!(out, "\n{} on disk, {}, {seconds:.2} s", paint("1", text::size(total.disk)), text::items(total.items as u64));
    if total.du > total.disk + total.disk / 100 {
        let _ = writeln!(out, "{} in du", text::size(total.du));
    }
    if total.at_most > 0 {
        let _ = writeln!(out, "{} compressed or unchecked, counted in full", text::size(total.at_most));
    }
    if total.errors > 0 {
        let _ = writeln!(out, "{} unreadable", text::items(total.errors as u64));
    }
    out
}
