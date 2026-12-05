//! The login item: a standard `LaunchAgent` that starts koma's agent at
//! login, written without a framework.
//!
//! macOS offers several ways to start an app at login; the one that needs
//! neither a helper bundle nor a privileged API is a per-user
//! `~/Library/LaunchAgents` plist. koma writes one small file, asks
//! `launchctl` (best effort: a sandboxed or headless session may refuse)
//! to load it, and removes it again when the setting is turned off. At the
//! next login launchd reads it even if `launchctl` was unavailable now.
//!
//! The plist is generated from the running executable's path and escaped
//! properly, so a koma installed under a path with `&` or `<` still works.
//! The pure `*_at` functions take the directory to write to, which is how
//! the unit tests exercise generation and cleanup without touching the
//! user's real login items.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use crate::config;

/// The LaunchAgent's label, also the plist's filename stem and what
/// `launchctl` lists.
pub const LABEL: &str = "com.blueberrycongee.koma";

/// The user's `~/Library/LaunchAgents` directory.
pub fn launch_agents_dir() -> PathBuf {
    config::home_dir()
        .map(|home| home.join("Library").join("LaunchAgents"))
        .unwrap_or_else(|| PathBuf::from("Library/LaunchAgents"))
}

/// The plist's path in the user's LaunchAgents directory.
pub fn plist_path() -> PathBuf {
    plist_path_in(&launch_agents_dir())
}

/// The plist's path in `directory`.
pub fn plist_path_in(directory: &Path) -> PathBuf {
    directory.join(format!("{LABEL}.plist"))
}

/// The plist that starts `executable` at login.
///
/// `RunAtLoad` starts it once at load; `KeepAlive` is off so quitting koma
/// sticks (a menu-bar screenshot tool the user quit must stay quit).
/// `LimitLoadToSessionType` keeps a remote SSH login from starting a GUI
/// agent.
pub fn plist_contents(executable: &Path) -> String {
    let program = xml_escape(&executable.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{program}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// Writes the plist for `executable` into `directory` (atomically),
/// creating the directory if needed. Returns the plist's path.
pub fn enable_at(directory: &Path, executable: &Path) -> std::io::Result<PathBuf> {
    let path = plist_path_in(directory);
    config::atomic_write(&path, plist_contents(executable).as_bytes())?;
    Ok(path)
}

/// Removes the plist from `directory`: `Ok(true)` when one was removed,
/// `Ok(false)` when there was none (already disabled).
pub fn disable_at(directory: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(plist_path_in(directory)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the plist exists in `directory`.
pub fn is_enabled_at(directory: &Path) -> bool {
    plist_path_in(directory).is_file()
}

/// Turns the login item on for this executable. The plist is written even
/// if `launchctl` cannot load it now (it will be read at the next login);
/// a failed write is reported.
pub fn enable() -> Result<(), String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("cannot find koma's executable: {error}"))?;
    let directory = launch_agents_dir();
    let plist = enable_at(&directory, &executable).map_err(|error| {
        format!(
            "cannot write {}: {error}",
            plist_path_in(&directory).display()
        )
    })?;
    if let Err(error) = launchctl(&["load", "-w"], &plist) {
        // Already loaded is the normal repeated-enable case, and a session
        // without a GUI domain refuses loads; neither makes the setting
        // wrong.
        log::warn!(
            "launch_agent: launchctl could not load {}: {error}",
            plist.display()
        );
    }
    log::info!("launch_agent: enabled ({})", plist.display());
    Ok(())
}

/// Turns the login item off: unloads it (best effort) and removes the
/// plist. Removing one that is not there is success.
pub fn disable() -> Result<(), String> {
    let directory = launch_agents_dir();
    let plist = plist_path();
    if plist.is_file()
        && let Err(error) = launchctl(&["unload", "-w"], &plist)
    {
        log::warn!(
            "launch_agent: launchctl could not unload {}: {error}",
            plist.display()
        );
    }
    disable_at(&directory)
        .map_err(|error| format!("cannot remove {}: {error}", plist.display()))?;
    log::info!("launch_agent: disabled");
    Ok(())
}

/// Whether the login item's plist is installed.
pub fn is_enabled() -> bool {
    is_enabled_at(&launch_agents_dir())
}

/// Runs `/bin/launchctl <action> -w <plist>` and reports its failure text.
fn launchctl(args: &[&str], plist: &Path) -> Result<(), String> {
    let output = Command::new("/bin/launchctl")
        .args(args)
        .arg(plist)
        .output()
        .map_err(|error| format!("launchctl: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    Err(format!(
        "launchctl {} exited {}: {detail}",
        args.join(" "),
        output.status
    ))
}

/// Escapes text for an XML text node or attribute.
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };

    /// A unique empty directory under the system temp dir.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "koma-launch-agent-test-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create the test directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_plist_starts_the_agent_without_respawning_it() {
        let plist = plist_contents(Path::new("/Applications/koma.app/Contents/MacOS/koma"));
        assert!(plist.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(plist.contains("<!DOCTYPE plist PUBLIC"));
        assert!(plist.contains("<key>Label</key>"));
        assert!(plist.contains(&format!("<string>{LABEL}</string>")));
        assert!(plist.contains("<key>ProgramArguments</key>"));
        assert!(plist.contains("<string>/Applications/koma.app/Contents/MacOS/koma</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n    <false/>"));
        assert!(plist.contains("LimitLoadToSessionType"));
        assert!(plist.ends_with("</plist>\n"));
    }

    #[test]
    fn a_path_with_xml_characters_is_escaped() {
        let plist = plist_contents(Path::new("/tmp/a & b/<koma>/\"quoted\""));
        assert!(plist.contains("/tmp/a &amp; b/&lt;koma&gt;/&quot;quoted&quot;"));
        assert!(!plist.contains("/tmp/a & b"));
        assert_eq!(
            xml_escape("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
    }

    #[test]
    fn the_plist_sits_in_the_launch_agents_directory() {
        let directory = Path::new("/Users/tester/Library/LaunchAgents");
        assert_eq!(
            plist_path_in(directory),
            PathBuf::from("/Users/tester/Library/LaunchAgents/com.blueberrycongee.koma.plist")
        );
        assert_eq!(
            plist_path_in(directory).file_name().unwrap(),
            format!("{LABEL}.plist").as_str()
        );
    }

    #[test]
    fn enabling_writes_the_plist_and_disabling_removes_it() {
        let dir = TempDir::new("cycle");
        assert!(!is_enabled_at(dir.path()));
        let executable = Path::new("/usr/local/bin/koma");
        let plist = enable_at(dir.path(), executable).expect("enable");
        assert_eq!(plist, plist_path_in(dir.path()));
        assert!(is_enabled_at(dir.path()));
        assert_eq!(
            fs::read_to_string(&plist).expect("read"),
            plist_contents(executable)
        );
        // Enabling twice is idempotent.
        enable_at(dir.path(), executable).expect("enable again");
        assert!(is_enabled_at(dir.path()));
        // No temp files left beside it.
        let names: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from(format!("{LABEL}.plist"))]
        );

        assert!(disable_at(dir.path()).expect("disable"));
        assert!(!is_enabled_at(dir.path()));
        // Disabling twice is idempotent too.
        assert!(!disable_at(dir.path()).expect("disable again"));
    }

    #[test]
    fn enabling_creates_a_missing_directory() {
        let dir = TempDir::new("nested");
        let nested = dir.path().join("Library/LaunchAgents");
        let plist = enable_at(&nested, Path::new("/bin/koma")).expect("enable");
        assert!(plist.is_file());
        assert!(is_enabled_at(&nested));
        assert!(disable_at(&nested).expect("disable"));
        assert!(!is_enabled_at(&nested));
    }

    #[test]
    fn the_real_plist_path_is_the_documented_one() {
        if let Some(home) = config::home_dir() {
            assert_eq!(
                plist_path(),
                home.join("Library/LaunchAgents/com.blueberrycongee.koma.plist")
            );
            assert_eq!(launch_agents_dir(), home.join("Library/LaunchAgents"));
        }
    }
}
