//! Where tests put their files.

use std::fs;
use std::path::{Path, PathBuf};

/// True where nothing but `/sandbox` can be written, see `sandbox/enter`.
pub fn sandboxed() -> bool {
    Path::new("/sandbox/.trdu-sandbox").exists()
}

/// A new folder for one test.
pub fn place(name: &str) -> PathBuf {
    let base = if sandboxed() { Path::new("/sandbox") } else { Path::new(env!("CARGO_TARGET_TMPDIR")) };
    let path = base.join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

/// As `place`, for a test that has trdu delete files. There is none outside the sandbox.
#[allow(dead_code)]
pub fn place_to_delete(name: &str) -> Option<PathBuf> {
    if sandboxed() {
        return Some(place(name));
    }
    assert!(std::env::var_os("TRDU_TEST_ALL").is_none(), "tests that delete need sandbox/enter and bubblewrap");
    eprintln!("skipped: not in the sandbox");
    None
}
