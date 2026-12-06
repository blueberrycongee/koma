//! Compile-time provenance for `koma --version` and `koma-helper --version`.
//!
//! The commit is read once, at build time, and baked into both Mach-Os as a
//! string constant. Nothing runs and no memory is reserved at launch. A build
//! from a source archive without `.git` reports `unknown` rather than failing.
//!
//! The `rerun-if-changed` lines are deliberately narrow: Cargo would otherwise
//! rescan the whole package on every build, and invalidating on every source
//! edit is already handled by rustc. Only a moved HEAD or branch tip changes
//! the reported SHA.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    println!("cargo:rerun-if-changed=build.rs");
    // A source edit must be able to turn the `-dirty` marker on even when no
    // commit has moved HEAD. Watching `src` reruns this tiny script, not the
    // dependency graph; rustc was going to rebuild the crate anyway.
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");

    // Watch HEAD and the ref it points at. A branch checkout or a commit moves
    // one of them; `.git/index` and the worktree are intentionally not watched
    // so staging a change does not force a rebuild.
    if let Some(git_dir) = git(&root, &["rev-parse", "--absolute-git-dir"]).map(PathBuf::from) {
        let head = git_dir.join("HEAD");
        println!("cargo:rerun-if-changed={}", head.display());
        if let Ok(contents) = fs::read_to_string(&head) {
            if let Some(reference) = contents.strip_prefix("ref: ") {
                println!(
                    "cargo:rerun-if-changed={}",
                    git_dir.join(reference.trim()).display()
                );
            }
        }
    }

    let sha = git(&root, &["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let dirty = git(&root, &["status", "--porcelain"])
        .map(|status| !status.is_empty())
        .unwrap_or(false);

    println!("cargo:rustc-env=KOMA_GIT_SHA={sha}");
    println!("cargo:rustc-env=KOMA_GIT_DIRTY={}", u8::from(dirty));
}
