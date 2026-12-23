use std::fmt::Write as _;
use std::io::{IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use lexopt::prelude::*;
use trdu::scan::{Options, Progress, scan};
use trdu::saved::{self, Since};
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
  -o <file>              save the scan as JSON, for -f, --since and ncdu -f
  -f <file>              open a scan saved by trdu or ncdu
      --since <file>     what grew since that scan was saved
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
    save: Option<PathBuf>,
    open: Option<PathBuf>,
    since: Option<PathBuf>,
}

fn args() -> Result<Option<Args>, lexopt::Error> {
    let mut a = Args { path: ".".into(), lines: 20, plain: false, read_only: 0, simple: None, scan: Options::default(), save: None, open: None, since: None };
    let mut p = lexopt::Parser::from_env();
    while let Some(arg) = p.next()? {
        match arg {
            Short('p') | Long("plain") => a.plain = true,
            Short('n') | Long("lines") => (a.lines, a.plain) = (p.value()?.parse()?, true),
            Short('o') => a.save = Some(p.value()?.into()),
            Short('f') => a.open = Some(p.value()?.into()),
            Long("since") => a.since = Some(p.value()?.into()),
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
    if a.save.as_deref() == Some(Path::new("-")) && (a.plain || a.since.is_some()) {
        return Err("-o - leaves no place for a list".into());
    }
    if a.open.is_some() && a.open == a.since && a.open.as_deref() == Some(Path::new("-")) {
        return Err("two scans from one pipe".into());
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
    match run(&a) {
        Ok(()) => ExitCode::SUCCESS,
        Err((what, e)) => {
            // Not `eprintln`, which panics when the terminal is gone.
            let _ = writeln!(std::io::stderr(), "trdu: cannot {what}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// What failed, and why.
type Failed = (String, std::io::Error);

fn run(a: &Args) -> Result<(), Failed> {
    let failed = |what: &str, path: &Path| {
        let what = format!("{what} {}", text::name(path.as_os_str()));
        move |e| (what, e)
    };
    let saved = match &a.open {
        Some(file) => Some(saved::load(file).map_err(failed("open", file))?),
        None => None,
    };
    let since = match &a.since {
        Some(file) => {
            let root = saved.as_ref().map_or_else(|| std::fs::canonicalize(&a.path), |tree| Ok(tree.root.clone())).map_err(failed("scan", &a.path))?;
            Some(saved::load(file).and_then(|old| Since::new(old, &root)).map_err(failed("compare with", file))?)
        }
        None => None,
    };
    let screen = std::io::stdout().is_terminal() && (std::io::stdin().is_terminal() || [&a.open, &a.since].iter().any(|f| f.as_deref() == Some(Path::new("-"))));
    if screen && !a.plain && a.save.is_none() {
        if !std::io::stdin().is_terminal() {
            // The scan came from there. The keys come from the terminal.
            trdu::sys::keys_from_terminal().map_err(failed("read keys from", Path::new("/dev/tty")))?;
        }
        let what = if saved.is_some() { "show" } else { "scan" };
        return trdu::ui::run(&a.path, saved, since, &a.scan, a.read_only, a.simple).map_err(failed(what, a.open.as_ref().unwrap_or(&a.path)));
    }
    let start = Instant::now();
    let tree = match saved {
        Some(tree) => tree,
        None => scan(&a.path, &a.scan, &Progress::default()).map_err(failed("scan", &a.path))?,
    };
    if a.save.is_none() || a.plain || since.is_some() {
        // A closed pipe, as with `trdu | head`, is not an error worth reporting.
        let _ = std::io::stdout().write_all(report(&tree, since.as_ref(), a, start.elapsed().as_secs_f64()).as_bytes());
        let _ = std::io::stdout().flush();
    }
    if let Some(file) = &a.save {
        match saved::save(&tree, file) {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe && file == Path::new("-") => {}
            done => done.map_err(failed("save", file))?,
        }
    }
    // Freeing millions of entries one by one only delays the exit.
    std::mem::forget((tree, since));
    Ok(())
}

fn report(tree: &Tree, since: Option<&Since>, a: &Args, seconds: f64) -> String {
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let paint = |code: &str, s: String| if color { format!("\x1b[{code}m{s}\x1b[0m") } else { s };
    let mut out = String::new();
    let total = *tree.total();

    let mut items: Vec<_> = tree.children(ROOT).collect();
    let grown = since.map(|since| since.grown(tree, ROOT));
    let grew = |i| grown.as_ref().map_or(0, |(of, _)| of.get(&i).copied().unwrap_or(0));
    items.sort_unstable_by_key(|(i, e)| std::cmp::Reverse((grew(*i), tree.disk(e))));
    let head = if grown.is_some() { format!("{:>11} {:>11} {:>11}", "On disk", "Frees", "Grew") } else { format!("{:>11} {:>11}", "On disk", "Frees") };
    let _ = writeln!(out, "{}", paint("2", head));
    for (i, e) in items.iter().take(a.lines) {
        let disk = text::disk(tree.disk(e), tree.at_most(*i));
        let frees = tree.frees(*i);
        let frees = text::frees(frees.0, frees.1);
        let name = text::name(tree.name(*i));
        let name = if e.is_dir() { paint("1", format!("{name}/")) } else { name };
        let note = if e.has(flag::EXCLUDED) { "  excluded" } else if e.has(flag::SKIPPED) { "  other mount" } else { "" };
        let grew = if grown.is_some() { format!(" {:>11}", text::grown(grew(*i))) } else { String::new() };
        let _ = writeln!(out, "{disk:>11} {}{grew}  {name}{note}", paint("2", format!("{frees:>11}")));
    }
    if items.len() > a.lines {
        let _ = writeln!(out, "{:>25}{} more", "", items.len() - a.lines);
    }

    let _ = writeln!(out, "\n{} on disk, {}, {seconds:.2} s", paint("1", text::size(total.disk)), text::items(total.items as u64));
    if let Some((_, all)) = &grown {
        let _ = writeln!(out, "{} since then", if *all == 0 { "0 B".into() } else { text::grown(*all) });
    }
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
