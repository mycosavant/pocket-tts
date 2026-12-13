//! Names the commit built, for `pocket-speak version` and the reader's
//! state: `POCKET_SPEAK_COMMIT` from the environment if set (a build from a
//! tarball), else `git rev-parse --short HEAD`, with `-dirty` when `git
//! status` shows changes to tracked files, else `unknown`.
//!
//! Reruns when HEAD moves (its file, the branch's ref, packed refs) or a
//! source file of this crate changes. A change elsewhere in the tree (the
//! engine, say) is not seen until one of those does, so `-dirty` is as of
//! the last time this ran.

use std::path::PathBuf;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    println!("cargo:rerun-if-env-changed=POCKET_SPEAK_COMMIT");
    println!("cargo:rerun-if-changed=src");
    if let Ok(commit) = std::env::var("POCKET_SPEAK_COMMIT") {
        println!("cargo:rustc-env=POCKET_SPEAK_COMMIT={commit}");
        return;
    }
    // A worktree's HEAD lives in its own git dir; branches in the common one.
    for path in ["HEAD", "packed-refs"] {
        if let Some(file) = git(&["rev-parse", "--git-path", path]) {
            println!("cargo:rerun-if-changed={}", absolute(&file).display());
        }
    }
    if let Some(head) = git(&["symbolic-ref", "-q", "HEAD"])
        && let Some(file) = git(&["rev-parse", "--git-path", &head])
    {
        println!("cargo:rerun-if-changed={}", absolute(&file).display());
    }
    let commit = match git(&["rev-parse", "--short=7", "HEAD"]) {
        Some(commit) => {
            let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
                .is_some_and(|s| !s.is_empty());
            if dirty {
                format!("{commit}-dirty")
            } else {
                commit
            }
        }
        None => "unknown".into(),
    };
    println!("cargo:rustc-env=POCKET_SPEAK_COMMIT={commit}");
}

/// Git prints paths relative to the current directory (the crate's).
fn absolute(path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    }
}
