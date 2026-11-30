//! Finding an installed Chromium-family browser.
//!
//! Forge does not ship or download a browser. It uses one the user already
//! has: the program named in `[browser] executable`, or the first known
//! Chromium-family app in `/Applications`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::Serialize;
use thiserror::Error;

/// A browser Forge knows how to drive, by display name and program name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserCandidate {
    pub name: &'static str,
    pub program: &'static str,
}

/// macOS candidates, in order of preference: each app bundle's executable.
// shortcut: `/Applications` only, add `~/Applications` when users ask.
pub const MACOS_CANDIDATES: &[BrowserCandidate] = &[
    BrowserCandidate {
        name: "Google Chrome",
        program: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    },
    BrowserCandidate {
        name: "Chromium",
        program: "/Applications/Chromium.app/Contents/MacOS/Chromium",
    },
    BrowserCandidate {
        name: "Brave",
        program: "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    },
    BrowserCandidate {
        name: "Microsoft Edge",
        program: "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    },
    BrowserCandidate {
        name: "Vivaldi",
        program: "/Applications/Vivaldi.app/Contents/MacOS/Vivaldi",
    },
];

/// The candidates for the running operating system.
pub fn candidates() -> &'static [BrowserCandidate] {
    if cfg!(target_os = "macos") {
        MACOS_CANDIDATES
    } else {
        &[]
    }
}

/// A browser that was found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FoundBrowser {
    /// Display name ("Google Chrome"), or the file name for a configured
    /// program Forge does not recognise.
    pub name: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DiscoveryError {
    #[error("the configured browser `{0}` was not found or is not executable")]
    ConfiguredMissing(String),
    #[error("no Chrome-family browser found; install one of: {0}")]
    NoneFound(String),
}

/// Find the browser to drive: `configured` when set (a path, or a program
/// name looked up on `path_var`), otherwise the first candidate on
/// `path_var`.
pub fn discover(
    configured: Option<&str>,
    path_var: Option<&OsStr>,
) -> Result<FoundBrowser, DiscoveryError> {
    if let Some(configured) = configured.map(str::trim).filter(|value| !value.is_empty()) {
        let as_path = Path::new(configured);
        let found = if as_path.is_absolute() {
            is_executable(as_path).then(|| as_path.to_path_buf())
        } else {
            find_on_path(configured, path_var)
        };
        return found
            .map(|path| FoundBrowser {
                name: display_name(&path),
                path,
            })
            .ok_or_else(|| DiscoveryError::ConfiguredMissing(configured.to_string()));
    }
    discover_all(path_var)
        .into_iter()
        .next()
        .ok_or_else(|| DiscoveryError::NoneFound(install_hint()))
}

/// `Google Chrome, Chromium, Brave, …` without repeats.
fn install_hint() -> String {
    let mut names: Vec<&str> = Vec::new();
    for candidate in candidates() {
        if !names.contains(&candidate.name) {
            names.push(candidate.name);
        }
    }
    names.join(", ")
}

/// The display name of a browser program: the candidate's name when the
/// file is a known program, otherwise its file name.
fn display_name(path: &Path) -> String {
    let file = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    candidates()
        .iter()
        .find(|candidate| Path::new(candidate.program).file_name() == Some(OsStr::new(&file)))
        .map(|candidate| candidate.name.to_string())
        .unwrap_or(file)
}

/// A candidate's program: an absolute app-bundle executable, or a name on
/// `PATH`.
fn candidate_path(candidate: &BrowserCandidate, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let program = Path::new(candidate.program);
    if program.is_absolute() {
        return is_executable(program).then(|| program.to_path_buf());
    }
    find_on_path(candidate.program, path_var)
}

fn find_on_path(program: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path_var?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

/// Every candidate found on `path_var`, one entry per distinct program
/// path, for the settings screen.
pub fn discover_all(path_var: Option<&OsStr>) -> Vec<FoundBrowser> {
    let mut found: Vec<FoundBrowser> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for candidate in candidates() {
        let Some(path) = candidate_path(candidate, path_var) else {
            continue;
        };
        // Two candidates may resolve to one program: list it once.
        let real = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.contains(&real) {
            continue;
        }
        seen.push(real);
        found.push(FoundBrowser {
            name: candidate.name.to_string(),
            path,
        });
    }
    found
}

/// Whether `path` is an executable regular file.
pub(crate) fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    fn fake_program(dir: &Path, name: &str, executable: bool) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        let mode = if executable { 0o755 } else { 0o644 };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn the_configured_program_wins_as_a_path_or_a_name() {
        let dir = tempdir().unwrap();
        fake_program(dir.path(), "Google Chrome", true);
        let custom = fake_program(dir.path(), "my-browser", true);
        let path = std::env::join_paths([dir.path()]).unwrap();

        let by_path = discover(Some(custom.to_str().unwrap()), Some(&path)).unwrap();
        assert_eq!(by_path.path, custom);
        assert_eq!(by_path.name, "my-browser");

        let by_name = discover(Some("my-browser"), Some(&path)).unwrap();
        assert_eq!(by_name.path, custom);

        if cfg!(target_os = "macos") {
            let known = discover(Some("Google Chrome"), Some(&path)).unwrap();
            assert_eq!(known.name, "Google Chrome");
        }
    }

    /// A configured browser that is missing, or not executable, is an error,
    /// not a silent fallback to some other browser.
    #[test]
    fn a_missing_configured_program_is_an_error() {
        let dir = tempdir().unwrap();
        let plain = fake_program(dir.path(), "not-a-program", false);
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(
            discover(Some("/nowhere/chrome"), Some(&path)),
            Err(DiscoveryError::ConfiguredMissing("/nowhere/chrome".into()))
        );
        let plain = plain.to_str().unwrap();
        assert_eq!(
            discover(Some(plain), Some(&path)),
            Err(DiscoveryError::ConfiguredMissing(plain.into()))
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_looks_in_the_applications_folder() {
        let programs: Vec<&str> = candidates().iter().map(|c| c.program).collect();
        assert_eq!(
            programs[0],
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
        );
        assert!(programs
            .iter()
            .all(|program| program.starts_with("/Applications/")));
        // The display name comes from the bundle executable, not the file name.
        assert_eq!(
            display_name(Path::new(
                "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"
            )),
            "Brave"
        );
        let chrome = Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
        let found = discover(Some(chrome.to_str().unwrap()), None);
        if chrome.exists() {
            assert_eq!(found.unwrap().name, "Google Chrome");
        } else {
            assert!(matches!(found, Err(DiscoveryError::ConfiguredMissing(_))));
        }
    }
}
