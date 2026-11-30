//! Development plumbing: "Rebuild and install" builds the app from its source
//! tree, puts the result at `/Applications/Forge.app` and relaunches it from
//! there, all from inside the running app. Run from a build in `target/`, it
//! installs the app; run from the installed copy, it replaces itself.
//!
//! Only debug builds do anything. A release build answers `devtool_status`
//! with `available: false` and the action refuses at runtime: a release app
//! that can overwrite itself with a build from an arbitrary source tree on
//! disk is a footgun, and the page uses the same answer to hide the entries.
//! The gate is a runtime check rather than two `#[cfg]`-selected modules, so
//! the command set is identical in every build and the IPC allowlist, the
//! isolation hook and the handler cannot drift apart.
//!
//! The action runs child processes and reports their output as
//! `devtool_progress` events, because a cold build takes minutes and an IPC
//! call that waited for it would look like a hang.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use tauri::{AppHandle, Emitter};

/// What the page needs to decide whether to show the dev entries.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevtoolStatus {
    /// False in every release build; the action then refuses.
    pub available: bool,
    /// The tree a rebuild would build, when one can be found.
    pub source_root: Option<String>,
    /// Where the running bundle is, when it is a bundle at all.
    pub bundle: Option<String>,
    /// Whether the running app is the installed copy.
    pub installed: bool,
    /// The profile a rebuild would produce, `debug` or `release`.
    pub profile: String,
    /// True while a rebuild is in flight.
    pub busy: bool,
    /// Why the action cannot run, when it cannot.
    pub problem: Option<String>,
}

/// One line of build output, or a stage change.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevtoolProgress {
    /// `building`, `installing`, `rebuilt`, `failed`.
    pub stage: String,
    pub message: String,
}

const REFUSED: &str = "This is a release build; it cannot rebuild itself.";

/// Set while a rebuild runs: two cargo builds on one target directory block
/// each other, and two swaps into `/Applications` can interleave.
static BUSY: AtomicBool = AtomicBool::new(false);

fn available() -> bool {
    cfg!(debug_assertions)
}

/// The tree the running app was built from. Every rebuild records it, so the
/// copy in `/Applications` still knows where its source lives.
fn marker_path() -> Option<PathBuf> {
    forge_storage::forge_data_dir().map(|base| base.join("devtool-source-root"))
}

fn recorded_source_root() -> Option<PathBuf> {
    let text = std::fs::read_to_string(marker_path()?).ok()?;
    let root = PathBuf::from(text.trim());
    root.join("crates/forge-desktop/tauri.conf.json")
        .is_file()
        .then_some(root)
}

/// The checkout a binary in `target/<profile>/` was built from.
fn guessed_source_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .find(|dir| dir.join("crates/forge-desktop/tauri.conf.json").is_file())
        .map(Path::to_path_buf)
}

fn source_root() -> Option<PathBuf> {
    recorded_source_root().or_else(guessed_source_root)
}

/// The running `.app`, when there is one: `.../Forge.app/Contents/MacOS/...`.
fn running_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let contents = exe.parent()?.parent()?;
    if contents.file_name()? != "Contents" {
        return None;
    }
    contents.parent().map(Path::to_path_buf)
}

/// Where an install copies the bundle: the system Applications folder, where
/// Finder and Launchpad look for apps. `~/Applications` is never written to,
/// but a copy there is still recognised as an install (see `install_dirs`).
fn install_target() -> PathBuf {
    PathBuf::from("/Applications")
}

/// Folders that count as an install location when detecting the running copy.
fn install_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join("Applications"));
    }
    dirs.push(PathBuf::from("/Applications"));
    dirs
}

fn is_installed(bundle: &Path) -> bool {
    install_dirs().iter().any(|dir| bundle.starts_with(dir))
}

/// The profile a rebuild produces: always the running app's own.
///
/// The dev entries exist only in a debug build, so rebuilding as a release
/// would hand back an app without them, unable to rebuild itself again.
fn build_profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

fn bundle_path(root: &Path, profile: &str) -> PathBuf {
    root.join(format!("target/{profile}/bundle/macos/Forge.app"))
}

/// A LaunchServices launch inherits almost nothing: `PATH` is the system
/// default, so a `cargo` installed by rustup in `~/.cargo/bin` is invisible.
/// Every child gets this instead. The caller's own entries come last, so a
/// version-manager shim the operator chose still wins over a stale copy.
fn tool_path() -> std::ffi::OsString {
    let mut entries: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        entries.push(home.join(".cargo/bin"));
        entries.push(home.join(".local/bin"));
    }
    entries.extend(
        ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"]
            .iter()
            .map(PathBuf::from),
    );
    if let Some(path) = std::env::var_os("PATH") {
        entries.extend(std::env::split_paths(&path));
    }
    std::env::join_paths(entries).unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default())
}

fn child(program: &str) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.env("PATH", tool_path());
    command
}

fn report(app: &AppHandle, stage: &str, message: impl Into<String>) {
    let _ = app.emit(
        "devtool_progress",
        DevtoolProgress {
            stage: stage.into(),
            message: message.into(),
        },
    );
}

/// Run a command, streaming each output line to the page. Returns whether it
/// exited zero.
fn run_streaming(app: &AppHandle, stage: &str, command: &mut std::process::Command) -> bool {
    use std::io::{BufRead, BufReader};
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            report(app, stage, format!("could not start: {error}"));
            return false;
        }
    };
    let readers: Vec<Box<dyn BufRead + Send>> = [
        child
            .stdout
            .take()
            .map(|out| Box::new(BufReader::new(out)) as Box<dyn BufRead + Send>),
        child
            .stderr
            .take()
            .map(|err| Box::new(BufReader::new(err)) as Box<dyn BufRead + Send>),
    ]
    .into_iter()
    .flatten()
    .collect();
    let handles: Vec<_> = readers
        .into_iter()
        .map(|reader| {
            let app = app.clone();
            let stage = stage.to_string();
            std::thread::spawn(move || {
                for line in reader.lines().map_while(Result::ok) {
                    report(&app, &stage, line);
                }
            })
        })
        .collect();
    for handle in handles {
        let _ = handle.join();
    }
    child.wait().map(|status| status.success()).unwrap_or(false)
}

/// A sibling of `target` with `suffix`, in the same folder so a rename is
/// atomic and never crosses volumes.
fn sibling(target: &Path, suffix: &str) -> PathBuf {
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Forge.app".into());
    target.with_file_name(format!(".{name}.{suffix}-{}", std::process::id()))
}

/// Put a copy of `source` at `target` without ever leaving `target` missing
/// or half-written.
///
/// The copy goes to a staging sibling first; only a complete copy is renamed
/// into place, and the old bundle is moved aside rather than deleted until
/// the swap has succeeded. Any failure leaves the old bundle where it was.
fn replace_bundle(
    app: &AppHandle,
    stage: &str,
    source: &Path,
    target: &Path,
) -> Result<(), String> {
    let staging = sibling(target, "new");
    let previous = sibling(target, "old");
    let _ = std::fs::remove_dir_all(&staging);
    let _ = std::fs::remove_dir_all(&previous);
    // `ditto` preserves the signature that `cp -R` can drop.
    let mut copy = child("ditto");
    copy.arg(source).arg(&staging);
    if !run_streaming(app, stage, &mut copy) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!("could not copy the bundle to {}", target.display()));
    }
    swap_into_place(&staging, &previous, target)
}

/// Rename `staging` to `target`, keeping any existing `target` at `previous`
/// until the rename succeeds, and restoring it when it does not.
fn swap_into_place(staging: &Path, previous: &Path, target: &Path) -> Result<(), String> {
    let had_previous = target.exists();
    if had_previous {
        std::fs::rename(target, previous).map_err(|error| {
            let _ = std::fs::remove_dir_all(staging);
            format!("could not move {} aside: {error}", target.display())
        })?;
    }
    if let Err(error) = std::fs::rename(staging, target) {
        if had_previous {
            let _ = std::fs::rename(previous, target);
        }
        let _ = std::fs::remove_dir_all(staging);
        return Err(format!(
            "could not put the new bundle at {}: {error}",
            target.display()
        ));
    }
    if had_previous {
        let _ = std::fs::remove_dir_all(previous);
    }
    Ok(())
}

/// Rebuild from the recorded source tree and relaunch the result.
async fn rebuild(app: AppHandle) -> Result<String, String> {
    if !available() {
        return Err(REFUSED.into());
    }
    let root = source_root()
        .ok_or_else(|| "No source tree found. Run the app from a checkout first".to_string())?;
    if BUSY.swap(true, Ordering::SeqCst) {
        return Err("A rebuild is already running".into());
    }
    let result = build_and_relaunch(&app, &root);
    BUSY.store(false, Ordering::SeqCst);
    result
}

fn record_source_root(root: &Path) {
    if let Some(path) = marker_path() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, root.display().to_string());
    }
}

fn build_and_relaunch(app: &AppHandle, root: &Path) -> Result<String, String> {
    let profile = build_profile();
    report(
        app,
        "building",
        format!("Building {profile} in {}", root.display()),
    );
    // The Tauri CLI is not a workspace dependency, so `npx` resolves it the
    // way the README's build command does.
    let mut command = child("npx");
    command
        .arg("-y")
        .arg("@tauri-apps/cli@2")
        .arg("build")
        .arg("--bundles")
        .arg("app")
        .current_dir(root.join("crates/forge-desktop"));
    if profile == "debug" {
        command.arg("--debug");
    }
    if !run_streaming(app, "building", &mut command) {
        report(
            app,
            "failed",
            "The build failed; the running app was left alone.",
        );
        return Err("build failed".into());
    }
    let built = bundle_path(root, profile);
    if !built.is_dir() {
        report(app, "failed", "The build produced no Forge.app.");
        return Err("build produced no bundle".into());
    }
    // Record the tree before the swap, so the installed copy can rebuild
    // itself even when this is its first install.
    record_source_root(root);
    let target = install_target().join("Forge.app");
    report(
        app,
        "installing",
        format!("Installing to {}", target.display()),
    );
    if let Err(error) = replace_bundle(app, "installing", &built, &target) {
        report(
            app,
            "failed",
            format!("{error}; the installed app was left alone."),
        );
        return Err(error);
    }
    report(app, "rebuilt", "Built and installed. Relaunching.");
    launch(app, &target);
    Ok(target.display().to_string())
}

/// Start a fresh copy with LaunchServices and end this process, so the window
/// closes cleanly instead of being torn down under the webview.
fn launch(app: &AppHandle, bundle: &Path) {
    let _ = child("open").arg("-n").arg(bundle).spawn();
    app.exit(0);
}

fn status() -> DevtoolStatus {
    let root = source_root();
    let bundle = running_bundle();
    let installed = bundle.as_deref().is_some_and(is_installed);
    let problem = if !available() {
        Some(REFUSED.to_string())
    } else if root.is_none() {
        Some("The source tree is unknown; run this from a checkout.".to_string())
    } else {
        None
    };
    DevtoolStatus {
        available: available(),
        source_root: root.map(|path| path.display().to_string()),
        bundle: bundle.as_ref().map(|path| path.display().to_string()),
        installed,
        profile: build_profile().to_string(),
        busy: BUSY.load(Ordering::SeqCst),
        problem,
    }
}

#[tauri::command]
pub async fn devtool_status() -> Result<DevtoolStatus, String> {
    Ok(status())
}

#[tauri::command]
pub async fn devtool_rebuild(app: AppHandle) -> Result<String, String> {
    rebuild(app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_root_is_found_from_this_checkout() {
        let root = guessed_source_root().expect("the test binary runs inside the checkout");
        assert!(root.join("crates/forge-desktop/tauri.conf.json").is_file());
        assert!(root.join("Cargo.toml").is_file());
    }

    #[test]
    fn the_tool_path_covers_cargo_and_the_system_bins() {
        let path = std::env::split_paths(&tool_path()).collect::<Vec<_>>();
        assert!(path.iter().any(|entry| entry.ends_with(".cargo/bin")));
        assert!(path.contains(&PathBuf::from("/usr/bin")));
    }

    #[test]
    fn a_rebuild_keeps_the_running_profile_so_the_dev_entries_survive() {
        // A debug app must rebuild as debug: a release build hides the menu
        // that would rebuild it again.
        assert_eq!(build_profile() == "debug", cfg!(debug_assertions));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("forge-devtool-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bundle_with(dir: &Path, name: &str, marker: &str) -> PathBuf {
        let bundle = dir.join(name);
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        std::fs::write(bundle.join("Contents/marker"), marker).unwrap();
        bundle
    }

    fn marker(bundle: &Path) -> String {
        std::fs::read_to_string(bundle.join("Contents/marker")).unwrap()
    }

    #[test]
    fn a_swap_replaces_the_old_bundle_and_leaves_nothing_behind() {
        let dir = scratch("swap");
        let target = bundle_with(&dir, "Forge.app", "old");
        let staging = bundle_with(&dir, ".Forge.app.new", "new");
        let previous = dir.join(".Forge.app.old");
        swap_into_place(&staging, &previous, &target).unwrap();
        assert_eq!(marker(&target), "new");
        assert!(!staging.exists() && !previous.exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_failed_swap_keeps_the_old_bundle() {
        let dir = scratch("failed-swap");
        let target = bundle_with(&dir, "Forge.app", "old");
        // No staged copy: the rename into place fails.
        let staging = dir.join(".Forge.app.new");
        let previous = dir.join(".Forge.app.old");
        assert!(swap_into_place(&staging, &previous, &target).is_err());
        assert_eq!(marker(&target), "old");
        assert!(!previous.exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_first_install_needs_no_old_bundle() {
        let dir = scratch("first");
        let target = dir.join("Forge.app");
        let staging = bundle_with(&dir, ".Forge.app.new", "new");
        swap_into_place(&staging, &dir.join(".Forge.app.old"), &target).unwrap();
        assert_eq!(marker(&target), "new");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn installs_go_to_the_system_applications_folder() {
        assert_eq!(install_target(), Path::new("/Applications"));
    }

    #[test]
    fn the_bundle_path_names_the_profile() {
        let root = Path::new("/repo");
        assert!(bundle_path(root, "debug").ends_with("target/debug/bundle/macos/Forge.app"));
        assert!(bundle_path(root, "release").ends_with("target/release/bundle/macos/Forge.app"));
    }

    #[test]
    fn this_build_reports_whether_it_offers_the_actions() {
        // The flag mirrors the build, so a release binary answers false and a
        // debug one answers true without the page having to know the rule.
        assert_eq!(status().available, cfg!(debug_assertions));
    }
}
