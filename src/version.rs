//! `--version` / `-V`, shared by the launcher and the helper.
//!
//! Both entry points call [`requested`] before initialising logging, AppKit or
//! anything else, so a version query is a `write(2)` and an `exit(2)` — no
//! window server connection, no helper spawn. The values are compile-time
//! constants from `Cargo.toml` and `build.rs`.

/// True when the command line asks for the version (`--version` or `-V`).
pub fn requested() -> bool {
    std::env::args()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
}

/// Prints `koma X.Y.Z (sha)` or `koma-helper X.Y.Z (sha)`.
///
/// A build from a modified worktree gets a `-dirty` suffix so a local binary is
/// never mistaken for the tagged commit.
pub fn print(binary: &str) {
    let dirty = if env!("KOMA_GIT_DIRTY") == "1" {
        "-dirty"
    } else {
        ""
    };
    println!(
        "{binary} {} ({}{dirty})",
        env!("CARGO_PKG_VERSION"),
        env!("KOMA_GIT_SHA")
    );
}
