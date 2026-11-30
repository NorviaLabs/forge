//! OS-level confinement for agent-spawned processes.
//!
//! This is the *enforcement* half of the permission model. The other half,
//! whether the user is asked at all, lives in `forge-governance` and never
//! reaches a process.
//!
//! This crate depends on nothing else in the workspace, so every crate that
//! starts a process, including the ones at the bottom of the graph that run
//! git for Forge itself, can confine it with the same policy.
//!
//! Confinement is applied **at spawn**. A process that started unsandboxed
//! stays unsandboxed for its whole life.
//!
//! Scope (macOS Seatbelt):
//!
//! * reads: the whole disk except a deny-list (credentials, shell history,
//!   the user's own folders, application state, the per-user temp tree,
//!   mounted volumes). The session's own trees are reopened.
//! * writes: the workspace, the granted session scratch directory, and the
//!   shared tool cache.
//! * network: denied. Egress exists only via the proxy, and only when a
//!   grant created it.

pub mod git;

use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Why a host cannot confine a process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unavailable {
    /// No implementation for this operating system yet.
    UnsupportedPlatform,
    /// The mechanism exists for this platform but is not installed.
    MissingDependency(&'static str),
    /// The mechanism exists but applying it failed — typically because Forge
    /// itself already runs inside another confinement layer, and a process
    /// cannot enter a second sandbox.
    CannotApply,
}

pub fn temp_env(policy: &SandboxPolicy) -> Vec<(&'static str, &Path)> {
    match policy.session_tmp.as_deref() {
        Some(path) => vec![("TMPDIR", path), ("TMP", path), ("TEMP", path)],
        None => Vec::new(),
    }
}

/// Environment additions shared by pipe and PTY shell spawns.
pub fn shell_env(policy: &SandboxPolicy) -> Vec<(String, OsString)> {
    #[allow(unused_mut)]
    let mut env = temp_env(policy)
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.as_os_str().to_os_string()))
        .collect::<Vec<_>>();

    #[cfg(target_os = "macos")]
    if let Some(session_tmp) = policy.session_tmp.as_deref() {
        if let Some(bin_dir) = ensure_mktemp_wrapper(session_tmp) {
            let mut path = vec![bin_dir];
            if let Some(existing) = env::var_os("PATH") {
                path.extend(env::split_paths(&existing));
            }
            if let Ok(path) = env::join_paths(path) {
                env.push(("PATH".into(), path));
            }
        }
    }

    env
}

#[cfg(target_os = "macos")]
fn ensure_mktemp_wrapper(session_tmp: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    // macOS mktemp ignores TMPDIR when no template is supplied. Keep the
    // compatibility helper inside the already-granted scratch directory so
    // this does not turn the host temp tree into a writable root.
    let bin_dir = session_tmp.join(".forge-bin");
    std::fs::create_dir_all(&bin_dir).ok()?;
    let wrapper = bin_dir.join("mktemp");
    if !wrapper.exists() {
        std::fs::write(
            &wrapper,
            "#!/bin/sh\nif [ \"$#\" -eq 0 ]; then\n    exec /usr/bin/mktemp \"$TMPDIR/tmp.XXXXXXXXXX\"\nfi\nif [ \"$#\" -eq 1 ] && [ \"$1\" = \"-d\" ]; then\n    exec /usr/bin/mktemp -d \"$TMPDIR/tmp.XXXXXXXXXX\"\nfi\nexec /usr/bin/mktemp \"$@\"\n",
        )
        .ok()?;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).ok()?;
    }
    wrapper.is_file().then_some(bin_dir)
}

/// The small, read-only part of a user's toolchain that a shell command may
/// need. The rest of the home directory remains outside the sandbox.
#[derive(Debug, Default)]
struct HostRuntimeAccess {
    read_paths: Vec<PathBuf>,
    executable_paths: Vec<PathBuf>,
    rustup_home: Option<PathBuf>,
}

fn configured_home(name: &str, default: Option<PathBuf>) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .or(default)
        .filter(|path| path.is_absolute())
}

fn is_unscoped_runtime_root(path: &Path) -> bool {
    ["/", "/home", "/root", "/Users"]
        .iter()
        .any(|root| path == Path::new(root))
}

fn add_existing_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !path.is_absolute()
        || is_unscoped_runtime_root(&path)
        || !path.exists()
        || paths.iter().any(|existing| existing == &path)
    {
        return;
    }
    paths.push(path.clone());
    if let Ok(canonical) = path.canonicalize() {
        if !paths.iter().any(|existing| existing == &canonical) {
            paths.push(canonical);
        }
    }
}

fn add_existing_executable(access: &mut HostRuntimeAccess, path: PathBuf) {
    add_existing_path(&mut access.executable_paths, path);
}

fn path_is_under(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn add_rustup_shims(access: &mut HostRuntimeAccess, cargo_bin: &Path) {
    let rustup = cargo_bin.join("rustup");
    let Ok(rustup_target) = rustup.canonicalize() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(cargo_bin) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink()
            && path
                .canonicalize()
                .is_ok_and(|target| target == rustup_target)
        {
            add_existing_executable(access, path);
        }
    }
}

fn find_executable(name: &str, workspace_root: Option<&Path>) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    find_executable_in_path(name, path.as_os_str(), workspace_root)
}

fn find_executable_in_path(
    name: &str,
    path: &OsStr,
    workspace_root: Option<&Path>,
) -> Option<PathBuf> {
    let (candidate, relative) = env::split_paths(path)
        .filter_map(|directory| {
            let relative = directory.is_relative();
            if directory.is_absolute() {
                Some((directory.join(name), relative))
            } else {
                workspace_root.map(|root| (root.join(directory).join(name), relative))
            }
        })
        .find(|(candidate, _)| candidate.is_file())?;
    let canonical = candidate.canonicalize().ok()?;
    if relative && !workspace_root.is_some_and(|root| path_is_under(&canonical, root)) {
        return None;
    }
    Some(candidate)
}

fn command_segments(command: &str) -> impl Iterator<Item = &str> {
    command
        .split([';', '\n', '|', '&', '(', ')'])
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
}

fn leading_executable(command: &str) -> Option<&str> {
    command
        .split_whitespace()
        .find(|token| !token.contains('='))
}

fn discover_command_executables(command: &str, workspace_root: &Path) -> Vec<PathBuf> {
    let workspace_root = workspace_root.canonicalize().ok();
    let mut paths = Vec::new();
    for segment in command_segments(command) {
        let Some(token) = leading_executable(segment) else {
            continue;
        };
        let candidate = Path::new(token);
        let path = if candidate.is_absolute() {
            candidate.is_file().then(|| candidate.to_path_buf())
        } else if candidate.components().count() > 1 {
            // A path containing a separator is resolved by the shell relative
            // to the working directory, not through PATH. A path that leaves
            // the workspace is intentionally not added here: commands may
            // use relative paths for in-workspace scripts, but this helper
            // must not turn `../outside/tool` into a host-runtime exception.
            workspace_root.as_ref().and_then(|workspace_root| {
                workspace_root
                    .join(candidate)
                    .canonicalize()
                    .ok()
                    .filter(|path| path_is_under(path, workspace_root))
            })
        } else {
            find_executable(token, workspace_root.as_deref())
        };
        if let Some(path) = path {
            add_existing_path(&mut paths, path);
        }
    }
    paths
}

fn discover_host_runtime_access(command: &str, workspace_root: &Path) -> HostRuntimeAccess {
    let mut access = HostRuntimeAccess::default();
    let home = env::var_os("HOME").map(PathBuf::from);
    let cargo_home = configured_home("CARGO_HOME", home.clone().map(|path| path.join(".cargo")));
    let rustup_home = configured_home("RUSTUP_HOME", home.map(|path| path.join(".rustup")));

    // Resolve only the executable at the start of each shell command segment.
    // This keeps a user-writable PATH directory from becoming a general
    // read/exec allowlist while supporting any installed CLI, not just the
    // commands used by the regression tests.
    let command_paths = discover_command_executables(command, workspace_root);
    for path in &command_paths {
        add_existing_executable(&mut access, path.clone());
    }

    // Rustup installs a family of symlink shims in Cargo's bin directory. A
    // cargo build can invoke rustc/rustdoc through those shims even when the
    // original command named only cargo. Select the shims by their common
    // Rustup target rather than by a fixed command-name list; unrelated files
    // in the same directory remain outside the profile.
    let cargo_bin = cargo_home.as_deref().map(|home| home.join("bin"));
    let uses_rustup = command_paths.iter().any(|path| {
        cargo_bin
            .as_deref()
            .is_some_and(|bin| path_is_under(path, bin))
            || rustup_home
                .as_deref()
                .is_some_and(|home| path_is_under(path, home))
    });
    if uses_rustup {
        if let Some(rustup_home) = rustup_home.filter(|home| home.exists()) {
            add_existing_path(&mut access.read_paths, rustup_home.clone());
            if let Some(cargo_bin) = cargo_bin.as_deref() {
                add_rustup_shims(&mut access, cargo_bin);
            }
            access.rustup_home = Some(rustup_home);
        }
    }
    access
}

impl Unavailable {
    /// Short reason for logs and tests.
    pub fn reason(&self) -> String {
        match self {
            Self::UnsupportedPlatform => {
                "no sandbox on this platform — Forge runs on macOS only".into()
            }
            Self::MissingDependency(what) => format!("sandbox unavailable: {what} not found"),
            Self::CannotApply => {
                "sandbox unavailable: this host refused to apply confinement".into()
            }
        }
    }
}

/// Whether this host can confine a spawned process.
///
/// The supported CLI treats `Err` as "do not start". `wrap_shell_command`
/// still returns `None` here so a caller that reaches spawn without a
/// sandbox cannot run the command unconfined.
pub fn availability() -> Result<(), Unavailable> {
    if cfg!(target_os = "macos") {
        return if !Path::new("/usr/bin/sandbox-exec").exists() {
            Err(Unavailable::MissingDependency("sandbox-exec"))
        } else if seatbelt_applicable() {
            Ok(())
        } else {
            Err(Unavailable::CannotApply)
        };
    }
    Err(Unavailable::UnsupportedPlatform)
}

/// Whether the kernel actually lets us apply a Seatbelt profile.
///
/// `/usr/bin/sandbox-exec` existing says nothing about whether
/// `sandbox_apply` succeeds: when Forge itself runs inside another
/// confinement layer (a CI sandbox, an agent harness), entering a second
/// sandbox fails with `Operation not permitted`. Probed once and cached —
/// a host does not change its mind mid-process.
fn seatbelt_applicable() -> bool {
    static APPLICABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *APPLICABLE.get_or_init(|| {
        std::process::Command::new("/usr/bin/sandbox-exec")
            .arg("-p")
            .arg("(version 1)\n(allow default)\n")
            .arg("/usr/bin/true")
            .stdin(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    })
}

/// Whether an app can be offered to the host while it runs confined: the
/// app binds its own loopback port and the Seatbelt profile allows only that
/// one.
pub fn ingress_supported() -> bool {
    cfg!(target_os = "macos")
}

/// Proxy environment for a confined command, when egress is granted.
///
/// Points at the egress proxy's loopback port. These variables are a
/// convenience for well-behaved clients, not the boundary — the boundary is
/// that the Seatbelt profile allows no other route out.
pub fn egress_env(policy: &SandboxPolicy) -> Vec<(String, String)> {
    let Some(port) = policy.egress_proxy_port else {
        return Vec::new();
    };
    let url = format!("http://127.0.0.1:{port}");
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .into_iter()
    .map(|name| (name.to_string(), url.clone()))
    .collect()
}

/// What a confined process may touch.
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    workspace_root: PathBuf,
    /// A single writable scratch directory, if the caller provides one.
    ///
    /// Deliberately *not* the whole of `$TMPDIR`. On macOS that is
    /// `/var/folders/<…>/T`, a per-user tree shared by every process; allowing
    /// it wholesale would make "writes outside the workspace are denied" false
    /// for a large part of the filesystem.
    session_tmp: Option<PathBuf>,
    /// Loopback port of the egress proxy, when domain-filtered network access
    /// is granted. `None` denies the network outright.
    egress_proxy_port: Option<u16>,
    /// Unix socket the egress proxy also serves on, for clients told to send
    /// plain requests there. Optional: the loopback port is the main route.
    egress_socket: Option<PathBuf>,
    /// When true, the whole git dir is writable, hooks and config included
    /// (see [`Self::with_git_open`]). Default is false: a bare policy keeps
    /// git read-only.
    git_writable: bool,
    /// Git administrative directories that live *outside* the workspace root
    /// because the workspace is a linked worktree (`git worktree add`) — the
    /// shape a managed session lives in. Resolved from the workspace's `.git`
    /// link file when a git spawn opts into writable `.git`. Without that
    /// grant they stay outside the sandbox entirely.
    linked_git_dirs: Vec<PathBuf>,
    /// Read-only user runtime directories needed by the selected command.
    /// This is opt-in on the policy so low-level callers that build a stricter
    /// profile keep the old boundary; shell spawns opt in through
    /// [`Self::with_command_access`].
    toolchain_read_paths: Vec<PathBuf>,
    /// Individual executables (not whole PATH directories) that are selected
    /// by a shell command and live outside the system runtime paths.
    toolchain_executable_paths: Vec<PathBuf>,
    /// The host Rustup state needed by a selected Rust toolchain. It is never
    /// made writable by the sandbox.
    rustup_home: Option<PathBuf>,
    /// Whether the workspace root is writable. True for every shell spawn;
    /// a long-lived MCP server can opt into a read-only workspace through
    /// [`Self::with_read_only_workspace`].
    workspace_writable: bool,
    /// The user's home directory, which the read deny-list is built from.
    /// `None` (no `HOME`) leaves no home-relative rule to write.
    home: Option<PathBuf>,
    /// Further loopback ports the process may connect to, besides the egress
    /// proxy: the SSH broker a confined git speaks to.
    extra_loopback_ports: Vec<u16>,
    /// Further directories the process may read and write: where a new
    /// worktree is created, or one being removed.
    extra_write_paths: Vec<PathBuf>,
    /// A Forge-owned directory for package-manager caches, writable and kept
    /// across sessions. See [`Self::with_tool_cache`].
    tool_cache: Option<PathBuf>,
    /// The loopback port of a server the process runs and offers to the
    /// host. See [`Self::with_ingress`].
    ingress_port: Option<u16>,
}

/// Whether `dir` may be granted to sandboxed commands for writing (D5,
/// D8): `Err` says why not.
///
/// Never a directory whose contents something later runs outside the
/// sandbox, holds credentials or holds Forge's own configuration: not the
/// home directory or anything above it, no `PATH` directory, no launch
/// agents, no credential store, no system directory, and no directory
/// containing one of those.
pub fn grantable_write_dir(dir: &Path) -> Result<PathBuf, String> {
    let dir = dir
        .canonicalize()
        .map_err(|error| format!("{} cannot be resolved: {error}", dir.display()))?;
    if !dir.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| resolved(&home));
    let mut protected: Vec<PathBuf> = [
        "/System",
        "/usr",
        "/bin",
        "/sbin",
        "/etc",
        "/private/etc",
        "/Library",
        "/Applications",
        "/opt",
    ]
    .iter()
    .map(|path| resolved(Path::new(path)))
    .collect();
    if let Some(path) = env::var_os("PATH") {
        protected.extend(
            env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| resolved(&dir)),
        );
    }
    if let Some(home) = &home {
        if dir == *home || home.starts_with(&dir) {
            return Err("the home directory and the directories above it are never granted".into());
        }
        protected.extend(HOME_SECRETS.iter().map(|name| resolved(&home.join(name))));
        for name in [
            "Library/LaunchAgents",
            "Library/Application Support/forge",
            "Library/Preferences",
            ".config/forge",
            ".local/bin",
            ".cargo/bin",
            "bin",
        ] {
            protected.push(resolved(&home.join(name)));
        }
    }
    if let Some(hit) = protected
        .iter()
        .find(|protected| dir.starts_with(protected) || protected.starts_with(&dir))
    {
        return Err(format!(
            "{} is or contains {}, which is never granted to sandboxed commands",
            dir.display(),
            hit.display()
        ));
    }
    Ok(dir)
}

/// Locations under the home directory that hold credentials or shell
/// history. A confined process can never read them, whatever it was asked to
/// run: reading one and sending it out is the attack the sandbox exists to
/// stop, and no build needs them.
const HOME_SECRETS: &[&str] = &[
    ".ssh",
    ".aws",
    ".azure",
    ".gnupg",
    ".kube",
    ".oci",
    ".fly",
    ".wrangler",
    ".1password",
    ".password-store",
    ".age",
    ".docker/config.json",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".my.cnf",
    ".mylogin.cnf",
    ".boto",
    ".s3cfg",
    ".vault-token",
    ".git-credentials",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".gem/credentials",
    ".m2/settings-security.xml",
    ".terraform.d/credentials.tfrc.json",
    ".config/git/credentials",
    ".config/gh",
    ".config/gcloud",
    ".config/op",
    ".config/hub",
    ".config/sops",
    ".config/age",
    ".config/doctl",
    ".config/stripe",
    ".config/configstore",
    ".local/share/keyrings",
    ".zsh_history",
    ".zsh_sessions",
    ".bash_history",
    ".python_history",
    ".node_repl_history",
    ".psql_history",
    ".mysql_history",
    ".lesshst",
];

/// The user's own files. Nothing a toolchain needs lives here, and a
/// workspace inside one of them is reopened by the workspace rule.
const HOME_PERSONAL: &[&str] = &[
    "Documents",
    "Desktop",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
];

/// `~/Library` is application state: keychains, browser profiles, mail,
/// messages, cloud storage, and Forge's own credential store. It is denied
/// as a whole, except the parts toolchains install into or cache under.
const LIBRARY_READABLE: &[&str] = &[
    "Caches",
    "Developer",
    "Android",
    "Java",
    "Python",
    "pnpm",
    "org.swift.swiftpm",
    "Fonts",
];

/// One entry of the read deny-list: `path` and everything below it, except
/// the `except` subtrees.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadDeny {
    path: PathBuf,
    except: Vec<PathBuf>,
}

/// `path` as the kernel will see it: resolved when it exists (Seatbelt
/// matches the resolved path, so a rule on an unresolved one never applies),
/// as written when it does not.
fn resolved(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// As [`resolved`], for a path whose tail may not exist yet: the deepest
/// existing ancestor is resolved and the rest appended.
fn resolved_lenient(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            return missing
                .iter()
                .rev()
                .fold(canonical, |path, part| path.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

impl SandboxPolicy {
    /// The default policy for an agent-spawned process in `workspace_root`.
    pub fn for_workspace(workspace_root: impl AsRef<Path>) -> Self {
        let workspace_root = workspace_root.as_ref().to_path_buf();
        let linked_git_dirs = linked_worktree_git_dirs(&workspace_root);
        Self {
            workspace_root,
            session_tmp: None,
            egress_proxy_port: None,
            egress_socket: None,
            git_writable: false,
            linked_git_dirs,
            toolchain_read_paths: Vec::new(),
            toolchain_executable_paths: Vec::new(),
            rustup_home: None,
            workspace_writable: true,
            home: env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute()),
            tool_cache: None,
            extra_write_paths: Vec::new(),
            extra_loopback_ports: Vec::new(),
            ingress_port: None,
        }
    }

    /// Offer a server the process runs on loopback `port` to the host: the
    /// profile lets it bind and accept on that one port, and nothing else on
    /// loopback becomes reachable.
    pub fn with_ingress(mut self, port: u16) -> Self {
        self.ingress_port = (port != 0).then_some(port);
        self
    }

    /// Open the whole git dir for writing, hooks and config included.
    ///
    /// Safe only because nothing unconfined runs git on this repository:
    /// a hook or a config key naming a program runs inside the same sandbox
    /// as whatever wrote it.
    pub fn with_git_open(mut self) -> Self {
        self.git_writable = true;
        self
    }

    /// Also let the process connect to `port` on loopback. For a service
    /// Forge itself runs for this process; never a way onto the network.
    pub fn with_loopback_port(mut self, port: u16) -> Self {
        if port != 0 && !self.extra_loopback_ports.contains(&port) {
            self.extra_loopback_ports.push(port);
        }
        self
    }

    /// Also let the process read and write `path`, which need not exist yet.
    pub fn with_write_path(mut self, path: impl AsRef<Path>) -> Self {
        let path = resolved_lenient(path.as_ref());
        if !is_unscoped_runtime_root(&path) && !self.extra_write_paths.contains(&path) {
            self.extra_write_paths.push(path);
        }
        self
    }

    /// Build the read deny-list against `home` instead of `$HOME`.
    pub fn with_home(mut self, home: impl AsRef<Path>) -> Self {
        self.home = Some(home.as_ref().to_path_buf());
        self
    }

    /// Make `dir` writable and point package managers' caches at it (see
    /// [`Self::toolchain_env`]).
    ///
    /// The user's own caches (`~/.cargo/registry`, `~/.npm`) stay read-only:
    /// what is unpacked there is compiled and run later, outside the
    /// sandbox, so a confined process that could write them could plant code
    /// that runs unconfined. A cache only confined processes use has no such
    /// reader, and keeping it across sessions means a dependency is fetched
    /// once, not once per session.
    pub fn with_tool_cache(mut self, dir: impl AsRef<Path>) -> Self {
        self.tool_cache = Some(dir.as_ref().to_path_buf());
        self
    }

    pub fn tool_cache(&self) -> Option<&Path> {
        self.tool_cache.as_deref()
    }

    /// What a confined process may not read: credentials, the user's own
    /// files, application state, other processes' temp files, mounted
    /// volumes. Everything else on the disk is readable, so any installed
    /// toolchain works without being named.
    fn read_denies(&self) -> Vec<ReadDeny> {
        let mut denies = Vec::new();
        let mut push = |path: PathBuf, except: Vec<PathBuf>| {
            let entry = ReadDeny {
                path: resolved(&path),
                except: except.iter().map(|path| resolved(path)).collect(),
            };
            if !denies.contains(&entry) {
                denies.push(entry);
            }
        };
        if let Some(home) = &self.home {
            for name in HOME_SECRETS.iter().chain(HOME_PERSONAL) {
                push(home.join(name), Vec::new());
            }
            let library = home.join("Library");
            push(
                library.clone(),
                LIBRARY_READABLE
                    .iter()
                    .map(|name| library.join(name))
                    .collect(),
            );
        }
        // The per-user temp tree is shared by every process the user runs.
        // Only the session's own scratch directory inside it is reopened.
        let temp = env::temp_dir();
        if temp.is_absolute() && !is_unscoped_runtime_root(&resolved(&temp)) {
            push(temp, Vec::new());
        }
        push(PathBuf::from("/Volumes"), Vec::new());
        denies
    }

    /// The default location of the shared tool cache:
    /// `~/Library/Caches/forge/sandbox`. `None` without a home directory or
    /// when it cannot be created.
    pub fn default_tool_cache() -> Option<PathBuf> {
        let home = env::var_os("HOME").map(PathBuf::from)?;
        if !home.is_absolute() {
            return None;
        }
        let dir = home.join("Library/Caches/forge/sandbox");
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir)
    }

    /// Mount the workspace read-only: the process can read it but cannot
    /// create, modify or delete anything under it. A granted session scratch
    /// directory stays writable.
    pub fn with_read_only_workspace(mut self) -> Self {
        self.workspace_writable = false;
        self
    }

    pub fn workspace_writable(&self) -> bool {
        self.workspace_writable
    }

    /// Add the read-only runtime paths selected from the host environment and
    /// the exact executables named by this shell command. Resolving the
    /// command from the host `PATH` avoids a fixed binary list: any installed
    /// tool can work without exposing unrelated home directories.
    pub fn with_command_access(self, command: &str) -> Self {
        let access = discover_host_runtime_access(command, &self.workspace_root);
        Self {
            toolchain_read_paths: access.read_paths,
            toolchain_executable_paths: access.executable_paths,
            rustup_home: access.rustup_home,
            ..self
        }
    }

    /// Also let the process read and run one executable file, such as
    /// Forge's own binary, whose helper subcommands (the git proxy, the SSH
    /// and signing brokers) run inside the sandbox. On Linux `/home` is
    /// masked, so a Forge installed under it is otherwise not there at all.
    /// Call after [`Self::with_command_access`], which replaces this list.
    pub fn with_executable(mut self, path: impl AsRef<Path>) -> Self {
        add_existing_path(
            &mut self.toolchain_executable_paths,
            path.as_ref().to_path_buf(),
        );
        self
    }

    /// Child environment that sends package managers' writes to the tool
    /// cache (or, without one, to the session scratch directory). No
    /// environment is changed for an unconfined retry, which should use the
    /// user's normal configuration.
    pub fn toolchain_env(&self) -> Vec<(String, String)> {
        let mut env = Vec::new();
        let Some(base) = self
            .tool_cache
            .clone()
            .or_else(|| self.session_tmp.as_ref().map(|tmp| tmp.join("tool-cache")))
        else {
            return env;
        };
        for (name, relative) in [
            ("CARGO_HOME", "cargo"),
            ("npm_config_cache", "npm"),
            ("npm_config_store_dir", "pnpm-store"),
            ("YARN_CACHE_FOLDER", "yarn"),
            ("BUN_INSTALL_CACHE_DIR", "bun"),
            ("PIP_CACHE_DIR", "pip"),
            ("UV_CACHE_DIR", "uv"),
            ("UV_TOOL_DIR", "uv-tools"),
            ("UV_PYTHON_INSTALL_DIR", "uv-python"),
            ("GOMODCACHE", "go/mod"),
            ("GOCACHE", "go/build"),
            ("XDG_CACHE_HOME", "xdg"),
        ] {
            let dir = base.join(relative);
            let _ = std::fs::create_dir_all(&dir);
            env.push((name.to_string(), dir.to_string_lossy().into_owned()));
        }
        // Cargo reads its user configuration from `CARGO_HOME`, which no
        // longer is `~/.cargo`. Link the user's config in so registries,
        // aliases and build settings still apply. Credentials are separate
        // files and stay behind.
        if let Some(home) = &self.home {
            let link = base.join("cargo/config.toml");
            let config = home.join(".cargo/config.toml");
            if config.is_file() && std::fs::symlink_metadata(&link).is_err() {
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink(&config, &link);
            }
        }
        if let Some(npmrc) = self.sanitized_npmrc() {
            env.push((
                "NPM_CONFIG_USERCONFIG".to_string(),
                npmrc.to_string_lossy().into_owned(),
            ));
        }
        if let Some(rustup_home) = &self.rustup_home {
            env.push((
                "RUSTUP_HOME".to_string(),
                rustup_home.to_string_lossy().into_owned(),
            ));
        }
        env
    }

    /// `~/.npmrc` usually holds a registry token, so it is on the deny-list,
    /// and npm fails outright when it cannot read its user config. Give npm a
    /// copy in the session scratch directory with the credential lines
    /// removed: registry and proxy settings survive, tokens do not enter the
    /// sandbox.
    fn sanitized_npmrc(&self) -> Option<PathBuf> {
        let source = self.home.as_ref()?.join(".npmrc");
        let body = std::fs::read_to_string(source).ok()?;
        let kept: String = body
            .lines()
            .filter(|line| {
                let key = line.split('=').next().unwrap_or("").to_ascii_lowercase();
                !(key.contains("auth") || key.contains("token") || key.contains("password"))
            })
            .flat_map(|line| [line, "\n"])
            .collect();
        let target = self.session_tmp.as_ref()?.join("npmrc");
        std::fs::write(&target, kept).ok()?;
        Some(target)
    }

    /// Permit reading (and mapping executables from) the directory tree at
    /// `path`, for a caller-chosen location outside the default profile — an
    /// MCP server's install directory or a package-manager cache.
    ///
    /// Refused (`Err` with the reason) when `path` is relative, is a broad
    /// root (`/`, `/home`, `/Users`, `/root`), or is the home directory or
    /// one of its ancestors: those would expose `~/.ssh` and every other
    /// secret under `$HOME`, which must stay unreadable. A path that does
    /// not exist is accepted and contributes nothing.
    pub fn with_read_path(self, path: &Path) -> Result<Self, String> {
        let home = env::var_os("HOME").map(PathBuf::from);
        self.with_read_path_under_home(path, home.as_deref())
    }

    fn with_read_path_under_home(
        mut self,
        path: &Path,
        home: Option<&Path>,
    ) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err(format!("`{}` is not an absolute path", path.display()));
        }
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if is_unscoped_runtime_root(path) || is_unscoped_runtime_root(&canonical) {
            return Err(format!("`{}` is too broad to expose", path.display()));
        }
        if let Some(home) = home.filter(|home| home.is_absolute()) {
            let canonical_home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
            if home.starts_with(path) || canonical_home.starts_with(&canonical) {
                return Err(format!(
                    "`{}` would expose the whole home directory",
                    path.display()
                ));
            }
        }
        add_existing_path(&mut self.toolchain_read_paths, path.to_path_buf());
        Ok(self)
    }

    /// Grant one writable scratch directory. Callers that need a toolchain to
    /// have somewhere to write should create a session-scoped directory and
    /// point `TMPDIR` at it, rather than widening the policy.
    pub fn with_session_tmp(mut self, dir: impl AsRef<Path>) -> Self {
        self.session_tmp = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Permit outbound traffic to the egress proxy on loopback, and nothing
    /// else.
    ///
    /// This is what turns the allowlist from advice into enforcement. Setting
    /// `HTTPS_PROXY` alone is not a boundary — a process free to open sockets
    /// ignores it and connects directly. Denying every outbound destination
    /// *except* the proxy's port is what leaves it no other route, so the
    /// proxy's domain decision becomes the only decision available.
    pub fn with_egress_proxy(mut self, port: u16) -> Self {
        self.egress_proxy_port = Some(port);
        self
    }

    pub fn egress_proxy_port(&self) -> Option<u16> {
        self.egress_proxy_port
    }

    /// Let the confined process connect to the egress proxy's Unix socket,
    /// named exactly in the profile, for clients that send plain requests
    /// there instead of doing TLS themselves. Seatbelt refuses every other
    /// `AF_UNIX` connect.
    pub fn with_egress_socket(mut self, path: impl AsRef<Path>) -> Self {
        self.egress_socket = Some(path.as_ref().to_path_buf());
        self
    }

    pub fn egress_socket(&self) -> Option<&Path> {
        self.egress_socket.as_deref()
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Paths that stay read-only even though they sit inside the writable
    /// root, resolved against `root`.
    fn readonly_subpaths_of(root: &Path, git_writable: bool) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if !git_writable {
            paths.push(root.join(".git"));
        }
        paths.push(root.join(".forge"));
        paths
    }
}

/// Resolve the git administrative directories of a workspace whose `.git` is a
/// link file pointing elsewhere — a linked worktree, the shape a managed
/// session lives in. The object database and refs then sit in a gitdir outside
/// the sandbox root, so without this a confined `git status` cannot read them.
///
/// Returns the resolved, canonical directories that exist and lie outside the
/// workspace: the worktree's own gitdir and, when different, the shared common
/// dir. Empty for a normal repository (`.git` is a directory) or a
/// non-repository.
fn linked_worktree_git_dirs(workspace: &Path) -> Vec<PathBuf> {
    let gitlink = workspace.join(".git");
    let Ok(metadata) = std::fs::symlink_metadata(&gitlink) else {
        return Vec::new();
    };
    if metadata.file_type().is_dir() {
        return Vec::new();
    }
    let Ok(body) = std::fs::read_to_string(&gitlink) else {
        return Vec::new();
    };
    let Some(target) = body
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|line| !line.is_empty())
    else {
        return Vec::new();
    };
    let gitdir = if Path::new(target).is_absolute() {
        PathBuf::from(target)
    } else {
        workspace.join(target)
    };
    // The pointer is a file the confined process can rewrite, and what it
    // names becomes writable, so it is not believed on its own. Git lays a
    // linked worktree out as `<common>/worktrees/<name>`, holding a `gitdir`
    // file that names this worktree's `.git` back. A directory the process
    // cannot write cannot be made to carry that back-reference, so a pointer
    // redirected at one is refused; the common dir is taken from the layout,
    // never from the `commondir` file, which the process can also rewrite.
    let Ok(gitdir) = gitdir.canonicalize() else {
        return Vec::new();
    };
    let Ok(workspace) = workspace.canonicalize() else {
        return Vec::new();
    };
    let names_this_worktree = std::fs::read_to_string(gitdir.join("gitdir"))
        .ok()
        .and_then(|back| PathBuf::from(back.trim()).canonicalize().ok())
        .is_some_and(|back| back == workspace.join(".git"));
    let common = gitdir
        .parent()
        .filter(|parent| parent.file_name() == Some(OsStr::new("worktrees")))
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let granted = match (names_this_worktree, common) {
        (true, Some(common)) => vec![gitdir, common],
        // A submodule's git dir (`<super>/.git/modules/<name>`) names its
        // checkout through `core.worktree` instead. The same argument holds:
        // a directory the process cannot write cannot be made to carry it.
        _ if submodule_gitdir_names(&gitdir, &workspace) => vec![gitdir],
        _ => return Vec::new(),
    };
    let mut dirs = Vec::new();
    for canonical in granted {
        if canonical != workspace
            && !path_is_under(&canonical, &workspace)
            && !dirs.contains(&canonical)
        {
            dirs.push(canonical);
        }
    }
    dirs
}

/// Whether `gitdir`'s own config says its checkout is `workspace`
/// (`core.worktree`, written by git when it sets a submodule up).
fn submodule_gitdir_names(gitdir: &Path, workspace: &Path) -> bool {
    let Ok(config) = std::fs::read_to_string(gitdir.join("config")) else {
        return false;
    };
    config
        .lines()
        .filter_map(|line| line.trim().strip_prefix("worktree"))
        .filter_map(|rest| rest.trim_start().strip_prefix('='))
        .map(|value| PathBuf::from(value.trim().trim_matches('"')))
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                gitdir.join(path)
            }
        })
        .any(|path| path.canonicalize().is_ok_and(|path| path == workspace))
}

/// Escape a path for an SBPL string literal.
///
/// Seatbelt profiles are s-expressions; a path containing `"` or `\` would
/// otherwise terminate the literal early and change the meaning of the
/// profile. Fails closed at the call site by returning `None` for a path that
/// is not valid UTF-8, rather than confining a process with a mangled rule.
fn sbpl_literal(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let mut out = String::with_capacity(raw.len() + 2);
    for ch in raw.chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    Some(out)
}

#[cfg(target_os = "macos")]
fn xcrun_cache_regex() -> Option<String> {
    let temp_dir = std::env::temp_dir().canonicalize().ok()?;
    let raw = temp_dir.to_str()?;
    let mut pattern = String::from("^");
    for ch in raw.chars() {
        if matches!(
            ch,
            '\\' | '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        ) {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push_str(r"/xcrun_db(-[A-Za-z0-9]+)?$");
    sbpl_literal(Path::new(&pattern))
}

/// One `(deny file-read* ...)` rule for a deny-list entry.
fn deny_read_rule(deny: &ReadDeny) -> Option<String> {
    let path = sbpl_literal(&deny.path)?;
    if deny.except.is_empty() {
        return Some(format!("(deny file-read* (subpath \"{path}\"))\n"));
    }
    let mut rule = format!("(deny file-read* (require-all (subpath \"{path}\")");
    for except in &deny.except {
        let except = sbpl_literal(except)?;
        rule.push_str(&format!(" (require-not (subpath \"{except}\"))"));
    }
    rule.push_str("))\n");
    Some(rule)
}

/// Build the Seatbelt profile for `policy`.
///
/// `deny default` first, so anything this function forgets to mention is
/// denied rather than allowed — the failure mode is a broken command, not a
/// silent hole.
///
/// **Every path is canonicalised first.** The kernel resolves symlinks before
/// matching, so a rule written against an unresolved path silently never
/// matches. On macOS `/var` is a symlink to `/private/var`, so a workspace
/// under `$TMPDIR` would keep its `(deny … "/var/…/.git")` rule while the
/// kernel checked `/private/var/…/.git` — the `.git` protection would appear
/// to be configured and simply not apply. That failure is invisible: the
/// sandbox still starts, still blocks other things, and only this rule is
/// dead. Canonicalisation failure returns `None`, which callers must treat as
/// "no sandbox" and therefore "ask the user".
///
/// Apple Event sending remains denied so confined commands cannot drive
/// unconfined GUI apps.
pub fn seatbelt_profile(policy: &SandboxPolicy) -> Option<String> {
    let canonical_root = policy.workspace_root.canonicalize().ok()?;
    let root = sbpl_literal(&canonical_root)?;
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-exec)\n\
         (allow process-fork)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow user-preference-read)\n\
         (allow signal (target same-sandbox))\n\
         (allow file-write-data \
           (literal \"/dev/null\") \
           (literal \"/dev/zero\") \
           (literal \"/dev/stdout\") \
           (literal \"/dev/stderr\") \
           (literal \"/dev/tty\") \
           (literal \"/dev/dtracehelper\"))\n\
         (allow file-ioctl (literal \"/dev/tty\") (literal \"/dev/dtracehelper\"))\n",
    );

    // Reads. The whole disk is readable except the deny-list: credentials,
    // the user's own files, application state, the shared temp tree, mounted
    // volumes. A toolchain installed anywhere therefore works without being
    // named, and nothing about the command being run decides what is
    // readable. Seatbelt matches the resolved path, so a symlink or a case
    // variant that leads into a denied tree is denied with it.
    //
    // In SBPL the last matching rule wins, so the order below is the policy:
    // allow everything, deny the list, reopen what this session owns, then
    // deny again whatever on the list sits inside a reopened tree.
    profile.push_str("(allow file-read* file-test-existence file-map-executable)\n");
    let denies = policy.read_denies();
    for deny in &denies {
        profile.push_str(&deny_read_rule(deny)?);
    }
    // Other projects' Forge state (session journals) is not this session's
    // to read; its own is reopened with the workspace below.
    profile.push_str("(deny file-read* (regex #\"/\\.forge/\"))\n");

    let mut reopened = vec![canonical_root.clone()];
    if let Some(tmp) = &policy.session_tmp {
        reopened.push(tmp.canonicalize().ok()?);
    }
    if let Some(cache) = &policy.tool_cache {
        reopened.push(cache.canonicalize().ok()?);
    }
    for path in &policy.toolchain_read_paths {
        reopened.push(path.canonicalize().ok()?);
    }
    reopened.extend(policy.linked_git_dirs.iter().cloned());
    reopened.extend(policy.extra_write_paths.iter().cloned());

    // A reopened tree inside a denied one (a workspace under `~/Documents`,
    // the scratch directory under the temp tree) is reached through denied
    // parents. Resolving a path stats each component, so the parents'
    // metadata, and only that, has to be visible.
    let mut ancestors: Vec<PathBuf> = Vec::new();
    for path in reopened
        .iter()
        .chain(denies.iter().flat_map(|deny| deny.except.iter()))
    {
        let mut parent = path.parent();
        while let Some(path) = parent {
            if ancestors.iter().any(|existing| existing == path) {
                break;
            }
            ancestors.push(path.to_path_buf());
            parent = path.parent();
        }
    }
    profile.push_str("(allow file-read-metadata");
    for path in &ancestors {
        let path = sbpl_literal(path)?;
        profile.push_str(&format!("\n  (literal \"{path}\")"));
    }
    profile.push_str(")\n");

    profile.push_str("(allow file-read* file-test-existence file-map-executable");
    for path in &reopened {
        let path = sbpl_literal(path)?;
        profile.push_str(&format!("\n  (subpath \"{path}\")"));
    }
    profile.push_str(")\n");

    #[cfg(target_os = "macos")]
    if policy.session_tmp.is_some() {
        if let Some(pattern) = xcrun_cache_regex() {
            profile.push_str(&format!(
                "(allow file-read* file-test-existence (regex #\"{pattern}\"))\n"
            ));
        }
    }

    // A workspace that contains a denied location (the home directory opened
    // as a project) must not reopen it.
    for deny in &denies {
        if reopened
            .iter()
            .any(|root| deny.path != *root && deny.path.starts_with(root))
        {
            profile.push_str(&deny_read_rule(deny)?);
        }
    }

    // Network. `deny network*` first so anything not named below is denied,
    // then — only when an egress proxy exists — one hole to its loopback port.
    // Order matters as ever: the allow must follow the deny to take effect.
    profile.push_str("(deny network*)\n");
    // An app offered to the host: it may listen on its own loopback port and
    // talk to itself there (some dev servers do). Nothing else on loopback
    // becomes reachable, and a bind to 0.0.0.0 is still denied, so the app
    // never leaves this machine.
    if let Some(port) = policy.ingress_port {
        profile.push_str(&format!(
            "(allow network-bind (local ip \"localhost:{port}\"))\n"
        ));
        profile.push_str(&format!(
            "(allow network-inbound (local ip \"localhost:{port}\"))\n"
        ));
        profile.push_str(&format!(
            "(allow network-outbound (remote ip \"localhost:{port}\"))\n"
        ));
    }
    if let Some(port) = policy.egress_proxy_port {
        profile.push_str(&format!(
            "(allow network-outbound (remote ip \"localhost:{port}\"))\n"
        ));
    }
    for port in &policy.extra_loopback_ports {
        profile.push_str(&format!(
            "(allow network-outbound (remote ip \"localhost:{port}\"))\n"
        ));
    }
    // The gateway's Unix socket, for a client that is told to send plain
    // requests there instead of doing TLS itself. Named exactly; no other
    // socket on the host becomes reachable.
    if let Some(socket) = policy.egress_socket.as_deref().filter(|path| path.exists()) {
        let mut paths = vec![socket.to_path_buf()];
        if let Ok(resolved) = socket.canonicalize() {
            if resolved != socket {
                paths.push(resolved);
            }
        }
        for path in paths {
            let literal = sbpl_literal(&path)?;
            profile.push_str(&format!(
                "(allow network-outbound (remote unix-socket (path-literal \"{literal}\")))\n"
            ));
        }
    }

    // Writable: the workspace (unless the policy mounts it read-only), and a
    // session scratch directory if one was granted. Nothing else — in
    // particular not all of `$TMPDIR`.
    let mut writable = Vec::new();
    if policy.workspace_writable {
        writable.push(format!(" (subpath \"{root}\")"));
    }
    if let Some(tmp) = &policy.session_tmp {
        let tmp = sbpl_literal(&tmp.canonicalize().ok()?)?;
        writable.push(format!(" (subpath \"{tmp}\")"));
    }
    if let Some(cache) = &policy.tool_cache {
        let cache = sbpl_literal(&cache.canonicalize().ok()?)?;
        writable.push(format!(" (subpath \"{cache}\")"));
    }
    // Linked-worktree metadata is always readable for repository discovery,
    // but only writable for commands that explicitly opt into Git writes.
    if policy.git_writable && policy.workspace_writable {
        for path in &policy.linked_git_dirs {
            let path = sbpl_literal(path)?;
            writable.push(format!(" (subpath \"{path}\")"));
        }
    }
    // An `(allow file-write*)` with no filter would allow *every* write, so a
    // policy with nothing writable must emit no allow rule at all.
    if !writable.is_empty() {
        profile.push_str("(allow file-write*");
        for filter in writable {
            profile.push_str(&filter);
        }
        profile.push_str(")\n");
    }

    #[cfg(target_os = "macos")]
    if policy.session_tmp.is_some() {
        if let Some(pattern) = xcrun_cache_regex() {
            // macOS developer tools create a small lookup cache in the host temp
            // root, ignoring TMPDIR. Permit only that generated namespace; the
            // rest of the shared temp tree remains outside the write boundary.
            profile.push_str(&format!("(allow file-write* (regex #\"{pattern}\"))\n"));
        }
    }

    // Carved back out *after* the allow, because in SBPL the last matching
    // rule wins. Ordering here is load-bearing: swap these two blocks and
    // `.git` becomes writable.
    //
    // Derived from the canonical root, not the configured one, for the same
    // reason the root itself is canonicalised.
    for path in SandboxPolicy::readonly_subpaths_of(&canonical_root, policy.git_writable) {
        let literal = sbpl_literal(&path)?;
        profile.push_str(&format!("(deny file-write* (subpath \"{literal}\"))\n"));
    }

    // Paths the caller named explicitly come last, so they hold even inside
    // a carve-out above: Forge keeps managed worktrees under `.forge/`, and
    // removing one has to delete it.
    if !policy.extra_write_paths.is_empty() {
        profile.push_str("(allow file-write*");
        for path in &policy.extra_write_paths {
            let path = sbpl_literal(path)?;
            profile.push_str(&format!(" (subpath \"{path}\")"));
        }
        profile.push_str(")\n");
    }

    Some(profile)
}

#[cfg(test)]
fn primary_file_read_rule(profile: &str) -> &str {
    let (_, rule) = profile
        .split_once("(allow file-read* file-test-existence file-map-executable\n")
        .expect("profile must contain a rule reopening the session's own trees");
    match rule.find("))") {
        Some(idx) => &rule[..idx + 1],
        None => rule,
    }
}

#[cfg(test)]
fn primary_file_write_rule(profile: &str) -> &str {
    let (_, rule) = profile
        .split_once("(allow file-write*")
        .expect("profile must contain a file-write rule");
    match rule.find("))") {
        Some(idx) => &rule[..idx + 1],
        None => rule,
    }
}

/// Rewrite a shell invocation so it runs confined.
///
/// Returns the program and arguments to spawn in place of the original. On a
/// host with no sandbox, or for a policy that cannot be expressed, returns
/// `None` — callers must then ask the user rather than spawning unconfined.
pub fn wrap_shell_command(
    shell: &str,
    command: &str,
    policy: &SandboxPolicy,
) -> Option<(String, Vec<String>)> {
    availability().ok()?;
    let profile = seatbelt_profile(policy)?;
    Some((
        "/usr/bin/sandbox-exec".to_string(),
        vec![
            "-p".to_string(),
            profile,
            shell.to_string(),
            "-c".to_string(),
            command.to_string(),
        ],
    ))
}

/// Rewrite an arbitrary argv so it runs confined — the non-shell counterpart
/// of [`wrap_shell_command`], used for long-lived processes such as MCP
/// servers that are launched by program and arguments rather than by a shell
/// command line.
///
/// The same profile applies: filesystem per `policy`, network denied except
/// the egress proxy the policy names. `program` is resolved through `PATH`
/// by the sandbox launcher (`sandbox-exec` `execvp`s it).
///
/// Returns `None` exactly when [`wrap_shell_command`] would: callers must not
/// fall back to spawning unconfined.
pub fn wrap_command(
    program: &str,
    args: &[String],
    policy: &SandboxPolicy,
) -> Option<(String, Vec<String>)> {
    availability().ok()?;
    let profile = seatbelt_profile(policy)?;
    let mut argv = vec!["-p".to_string(), profile, program.to_string()];
    argv.extend(args.iter().cloned());
    Some(("/usr/bin/sandbox-exec".to_string(), argv))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_paths_refuse_home_and_its_ancestors_but_accept_subdirectories() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join(".npm");
        std::fs::create_dir_all(&cache).unwrap();
        let policy = || SandboxPolicy::for_workspace(home.path().join("ws"));

        let accepted = policy()
            .with_read_path_under_home(&cache, Some(home.path()))
            .unwrap();
        assert!(accepted.toolchain_read_paths.contains(&cache));

        for refused in [
            home.path().to_path_buf(),
            home.path().parent().unwrap().to_path_buf(),
            PathBuf::from("/"),
            PathBuf::from("relative/dir"),
        ] {
            assert!(
                policy()
                    .with_read_path_under_home(&refused, Some(home.path()))
                    .is_err(),
                "{} must be refused",
                refused.display()
            );
        }

        let missing = policy()
            .with_read_path_under_home(&home.path().join("missing"), Some(home.path()))
            .unwrap();
        assert!(missing.toolchain_read_paths.is_empty());
    }

    #[test]
    fn a_read_path_is_readable_in_the_seatbelt_profile() {
        let dir = tempfile::tempdir().unwrap();
        let extra = dir.path().join("extra");
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let profile = seatbelt_profile(
            &SandboxPolicy::for_workspace(&workspace)
                .with_read_path_under_home(&extra, None)
                .unwrap(),
        )
        .unwrap();
        let canonical = extra.canonicalize().unwrap();
        assert!(
            primary_file_read_rule(&profile)
                .contains(&format!("(subpath \"{}\")", canonical.display())),
            "{profile}"
        );
        assert!(
            !primary_file_write_rule(&profile).contains(&canonical.display().to_string()),
            "a read path must not become writable: {profile}"
        );
    }

    /// A real directory, because the profile canonicalises and a path that
    /// does not exist cannot be resolved.
    fn workspace() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// A read-only workspace must drop the workspace from the write allow —
    /// and, with nothing else writable, emit no `(allow file-write*)` at all,
    /// because an unfiltered allow would permit every write on the host.
    #[test]
    fn read_only_workspace_profile_grants_no_workspace_writes() {
        let ws = workspace();
        let root = ws.path().canonicalize().unwrap();
        let root = root.to_str().unwrap();
        let policy = SandboxPolicy::for_workspace(ws.path()).with_read_only_workspace();
        assert!(!policy.workspace_writable());
        let profile = seatbelt_profile(&policy).unwrap();
        assert!(
            !profile.contains("(allow file-write*"),
            "nothing is writable, so no write allow may be emitted: {profile}"
        );
        assert!(
            primary_file_read_rule(&profile).contains(&format!("(subpath \"{root}\")")),
            "the workspace must stay readable"
        );
        assert!(profile.contains("(deny network*)"));

        let tmp = tempfile::tempdir().unwrap();
        let tmp_root = tmp.path().canonicalize().unwrap();
        let profile = seatbelt_profile(&policy.clone().with_session_tmp(tmp.path())).unwrap();
        let write = primary_file_write_rule(&profile);
        assert!(write.contains(tmp_root.to_str().unwrap()), "{write}");
        assert!(
            !write.contains(&format!("(subpath \"{root}\")")),
            "the workspace must not be writable: {write}"
        );
    }

    #[test]
    fn writable_workspace_is_the_default() {
        let ws = workspace();
        let root = ws.path().canonicalize().unwrap();
        let profile = seatbelt_profile(&SandboxPolicy::for_workspace(ws.path())).unwrap();
        assert!(primary_file_write_rule(&profile)
            .contains(&format!("(subpath \"{}\")", root.to_str().unwrap())));
    }

    /// The argv wrapper passes the program and its arguments through as
    /// separate elements after the profile — never joined into a shell line —
    /// and only the egress proxy port gets a network hole.
    #[test]
    #[cfg(target_os = "macos")]
    fn wrap_command_passes_argv_through_under_the_profile() {
        if availability().is_err() {
            return; // cannot confine on this host; nothing to assert
        }
        let ws = workspace();
        let policy = SandboxPolicy::for_workspace(ws.path())
            .with_read_only_workspace()
            .with_egress_proxy(4242);
        let args = vec!["--flag".to_string(), "a b; rm -rf /".to_string()];
        let (program, argv) = wrap_command("node", &args, &policy).unwrap();
        assert_eq!(program, "/usr/bin/sandbox-exec");
        assert_eq!(argv[0], "-p");
        assert_eq!(&argv[2..], ["node", "--flag", "a b; rm -rf /"]);
        let profile = &argv[1];
        assert!(profile.contains("(deny network*)"));
        assert!(profile.contains("(allow network-outbound (remote ip \"localhost:4242\"))"));
        assert!(!profile.contains("(allow file-write*"), "{profile}");
    }

    #[test]
    fn chained_segments_all_contribute_to_command_access() {
        // Every `;`-separated segment runs, so every segment's executable
        // must be discovered. Missing the second segment would leave the
        // sandbox profile blind to half the command.
        let ws = workspace();
        let first = ws.path().join("first-tool");
        let second = ws.path().join("second-tool");
        std::fs::write(&first, b"#!/bin/sh\n").unwrap();
        std::fs::write(&second, b"#!/bin/sh\n").unwrap();
        let found = discover_command_executables(
            &format!("{}; {}", first.display(), second.display()),
            ws.path(),
        );
        assert!(found.iter().any(|p| p == &first), "first segment missing");
        assert!(found.iter().any(|p| p == &second), "second segment missing");
    }

    #[test]
    fn policy_marks_git_and_forge_readonly() {
        let ws = workspace();
        let p = SandboxPolicy::for_workspace(ws.path());
        let readonly = |p: &SandboxPolicy| {
            SandboxPolicy::readonly_subpaths_of(&p.workspace_root, p.git_writable)
        };
        assert_eq!(
            readonly(&p),
            vec![ws.path().join(".git"), ws.path().join(".forge")]
        );
        // Opened, the whole git dir is writable, hooks and config included.
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();
        assert_eq!(
            readonly(&p.clone().with_git_open()),
            vec![ws.path().join(".forge")]
        );
    }

    /// A linked worktree — the shape a managed session lives in — keeps its
    /// object database in a gitdir outside the workspace root. Repository
    /// metadata is readable by default; only a Git spawn may write it.
    #[test]
    fn linked_worktree_metadata_is_readable_by_default_and_writable_for_git_spawns() {
        let repo = workspace();
        let gitdir = repo.path().join(".git/worktrees/session-1");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        std::fs::write(
            gitdir.join("gitdir"),
            format!("{}\n", ws.path().join(".git").display()),
        )
        .unwrap();

        let plain = SandboxPolicy::for_workspace(ws.path());
        assert!(
            plain
                .linked_git_dirs
                .contains(&gitdir.canonicalize().unwrap()),
            "repository discovery should read the linked worktree gitdir"
        );

        let policy = plain.clone().with_git_open();
        let gitdir = gitdir.canonicalize().unwrap();
        let common = repo.path().join(".git").canonicalize().unwrap();
        assert!(
            policy.linked_git_dirs.contains(&gitdir),
            "the worktree's own gitdir must be reached: {:?}",
            policy.linked_git_dirs
        );
        assert!(
            policy.linked_git_dirs.contains(&common),
            "the shared common dir must be reached: {:?}",
            policy.linked_git_dirs
        );
        let read_only = seatbelt_profile(&plain).unwrap();
        let read_rule = primary_file_read_rule(&read_only);
        let write_rule = primary_file_write_rule(&read_only);
        for dir in [&gitdir, &common] {
            let dir = dir.to_str().unwrap();
            assert!(read_rule.contains(&format!("(subpath \"{dir}\")")));
            assert!(!write_rule.contains(&format!("(subpath \"{dir}\")")));
        }
    }

    /// A normal repository keeps `.git` inside the workspace, so metadata
    /// outside the workspace is not added to its sandbox.
    #[test]
    fn a_normal_repository_adds_no_linked_git_dirs() {
        let ws = workspace();
        assert!(SandboxPolicy::for_workspace(ws.path())
            .with_git_open()
            .linked_git_dirs
            .is_empty());
    }

    #[test]
    fn seatbelt_profile_opens_linked_metadata_hooks_included() {
        let repo = workspace();
        let gitdir = repo.path().join(".git/worktrees/session-1");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        std::fs::write(
            gitdir.join("gitdir"),
            format!("{}\n", ws.path().join(".git").display()),
        )
        .unwrap();

        let policy = SandboxPolicy::for_workspace(ws.path()).with_git_open();
        let profile = seatbelt_profile(&policy).unwrap();
        let gitdir = gitdir.canonicalize().unwrap().to_str().unwrap().to_string();
        let common = repo
            .path()
            .join(".git")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let read_rule = primary_file_read_rule(&profile);
        let write_rule = primary_file_write_rule(&profile);
        for dir in [&gitdir, &common] {
            assert!(
                read_rule.contains(&format!("(subpath \"{dir}\")")),
                "git metadata must be readable: {dir}"
            );
            assert!(
                write_rule.contains(&format!("(subpath \"{dir}\")")),
                "git metadata must be writable for git spawns: {dir}"
            );
            let hooks = format!("(deny file-write* (subpath \"{dir}/hooks\"))");
            assert!(
                !profile.contains(&hooks),
                "an opened git dir has no hooks carve-out: {dir}"
            );
        }

        let plain_policy = SandboxPolicy::for_workspace(ws.path());
        let plain = seatbelt_profile(&plain_policy).unwrap();
        assert!(
            primary_file_read_rule(&plain).contains(&format!("(subpath \"{gitdir}\")")),
            "repository discovery needs the linked worktree gitdir readable"
        );
        assert!(
            !primary_file_write_rule(&plain).contains(&format!("(subpath \"{gitdir}\")")),
            "repository discovery must not make the linked worktree gitdir writable"
        );
    }

    #[test]
    fn profile_denies_by_default_and_denies_network() {
        let ws = workspace();
        let profile = seatbelt_profile(&SandboxPolicy::for_workspace(ws.path())).unwrap();
        assert!(profile.starts_with("(version 1)\n(deny default)"));
        assert!(profile.contains("(deny network*)"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_allows_only_the_xcrun_cache_namespace() {
        let ws = workspace();
        let scratch = workspace();
        let policy = SandboxPolicy::for_workspace(ws.path()).with_session_tmp(scratch.path());
        let profile = seatbelt_profile(&policy).unwrap();
        let pattern = xcrun_cache_regex().unwrap();
        let read_rule = format!("(allow file-read* file-test-existence (regex #\"{pattern}\"))");
        let write_rule = format!("(allow file-write* (regex #\"{pattern}\"))");

        assert!(profile.contains(&read_rule));
        assert!(profile.contains(&write_rule));
        let shared_temp = std::env::temp_dir().canonicalize().unwrap();
        assert!(!primary_file_write_rule(&profile)
            .contains(&format!("(subpath \"{}\")", shared_temp.display())));

        let plain = seatbelt_profile(&SandboxPolicy::for_workspace(ws.path())).unwrap();
        assert!(!plain.contains(&write_rule));
    }

    /// A home directory with the usual secret and personal locations, and a
    /// policy whose deny-list is built from it.
    fn home_fixture() -> (tempfile::TempDir, PathBuf) {
        let home = workspace();
        for dir in [
            ".ssh",
            ".aws",
            "Documents/proj",
            "Library/Caches",
            "Library/Keychains",
            ".cargo",
        ] {
            std::fs::create_dir_all(home.path().join(dir)).unwrap();
        }
        let canonical = home.path().canonicalize().unwrap();
        (home, canonical)
    }

    /// The whole disk is readable except the deny-list, so no toolchain has
    /// to be named. Credentials, the user's own files and application state
    /// are on the list; the parts of `~/Library` toolchains use are not.
    #[test]
    fn everything_is_readable_except_the_deny_list() {
        let ws = workspace();
        let (_home, home) = home_fixture();
        let policy = SandboxPolicy::for_workspace(ws.path()).with_home(&home);
        let profile = seatbelt_profile(&policy).unwrap();

        assert!(profile.contains("(allow file-read* file-test-existence file-map-executable)\n"));
        for denied in [
            ".ssh",
            ".aws",
            ".netrc",
            ".npmrc",
            ".zsh_history",
            "Documents",
            "Desktop",
        ] {
            assert!(
                profile.contains(&format!(
                    "(deny file-read* (subpath \"{}\"))",
                    home.join(denied).display()
                )),
                "{denied} must be unreadable: {profile}"
            );
        }
        let library = home.join("Library");
        assert!(
            profile.contains(&format!(
                "(deny file-read* (require-all (subpath \"{}\") (require-not (subpath \"{}\"))",
                library.display(),
                library.join("Caches").display()
            )),
            "~/Library is denied apart from the toolchain parts: {profile}"
        );
        assert!(
            !profile.contains(&format!("(subpath \"{}\")", home.join(".cargo").display())),
            "a toolchain directory is neither denied nor named"
        );
        assert!(profile.contains("(deny file-read* (subpath \"/Volumes\"))"));
    }

    /// Remote control keeps its certificate key, paired-device record and
    /// activity log in Forge's data directory (`~/Library/Application
    /// Support/forge/remote` on macOS). A confined command must not read it:
    /// `~/Library` is denied, and Application Support is never reopened.
    /// (On Linux the whole home tree is a tmpfs; see
    /// `network_is_unshared_and_user_homes_are_masked`.)
    #[test]
    fn the_remote_control_folder_is_unreadable() {
        let ws = workspace();
        let (_home, home) = home_fixture();
        let remote = home.join("Library/Application Support/forge/remote");
        std::fs::create_dir_all(&remote).unwrap();
        let profile =
            seatbelt_profile(&SandboxPolicy::for_workspace(ws.path()).with_home(&home)).unwrap();
        let library = home.join("Library");
        assert!(
            profile.contains(&format!(
                "(deny file-read* (require-all (subpath \"{}\")",
                library.display()
            )),
            "~/Library must be denied: {profile}"
        );
        let support = library.join("Application Support");
        assert!(
            !profile.contains(&format!("(subpath \"{}", support.display())),
            "Application Support (and the remote folder in it) must never be reopened: {profile}"
        );
        assert!(
            !LIBRARY_READABLE
                .iter()
                .any(|name| "Application Support".starts_with(name)),
            "no readable ~/Library entry may cover Application Support"
        );
    }

    /// A workspace inside a denied tree is readable; its denied parent is
    /// not, beyond the metadata needed to walk to it.
    #[test]
    fn a_workspace_inside_a_denied_tree_is_reopened() {
        let (_home, home) = home_fixture();
        let project = home.join("Documents/proj");
        let profile =
            seatbelt_profile(&SandboxPolicy::for_workspace(&project).with_home(&home)).unwrap();

        let deny = profile
            .find(&format!(
                "(deny file-read* (subpath \"{}\"))",
                home.join("Documents").display()
            ))
            .expect("Documents is denied");
        let reopen = profile
            .find(&format!("(subpath \"{}\")", project.display()))
            .expect("the workspace is reopened");
        assert!(reopen > deny, "the reopening rule must follow the deny");
        assert!(profile.contains(&format!(
            "(literal \"{}\")",
            home.join("Documents").display()
        )));
    }

    /// Opening the home directory as a project must not reopen what is on
    /// the deny-list inside it.
    #[test]
    fn a_workspace_containing_denied_locations_does_not_reopen_them() {
        let (_home, home) = home_fixture();
        let profile =
            seatbelt_profile(&SandboxPolicy::for_workspace(&home).with_home(&home)).unwrap();
        let reopen = profile
            .find("(allow file-read* file-test-existence file-map-executable\n")
            .unwrap();
        let ssh = format!(
            "(deny file-read* (subpath \"{}\"))",
            home.join(".ssh").display()
        );
        assert!(
            profile[reopen..].contains(&ssh),
            "~/.ssh must be denied again after the workspace allow: {profile}"
        );
    }

    /// What a command names decides nothing about what is readable. Naming
    /// a file as the "program" (`/path/secret; cat /path/secret`) used to
    /// add it to the read allow-list.
    #[test]
    fn a_file_named_by_the_command_is_not_added_to_the_profile() {
        let ws = workspace();
        let (_home, home) = home_fixture();
        let secret = home.join(".ssh/id_ed25519");
        std::fs::write(&secret, b"key").unwrap();

        let plain = SandboxPolicy::for_workspace(ws.path()).with_home(&home);
        let named = plain
            .clone()
            .with_command_access(&format!("{0}; cat {0}", secret.display()));
        assert_eq!(
            seatbelt_profile(&named).unwrap(),
            seatbelt_profile(&plain).unwrap()
        );
    }

    #[test]
    fn relative_command_paths_cannot_escape_the_workspace_allowlist() {
        let ws = workspace();
        let outside = workspace();
        let selected = outside.path().join("outside-cli");
        std::fs::write(&selected, b"#!/bin/sh\n").unwrap();

        let policy = SandboxPolicy::for_workspace(ws.path()).with_command_access(&format!(
            "../{}/outside-cli",
            outside.path().file_name().unwrap().to_string_lossy()
        ));
        let profile = seatbelt_profile(&policy).unwrap();
        assert!(
            !profile.contains(&format!("(literal \"{}\")", selected.display())),
            "a relative path outside the workspace must not become a runtime exception"
        );
    }

    #[test]
    fn relative_path_entries_cannot_escape_the_workspace_allowlist() {
        let ws = workspace();
        let outside = workspace();
        let selected = outside.path().join("outside-cli");
        std::fs::write(&selected, b"#!/bin/sh\n").unwrap();
        let root = ws.path().canonicalize().unwrap();
        let path = std::ffi::OsString::from(format!(
            "../{}",
            outside.path().file_name().unwrap().to_string_lossy()
        ));

        assert!(
            find_executable_in_path("outside-cli", path.as_os_str(), Some(&root)).is_none(),
            "a relative PATH entry outside the workspace must not become a runtime exception"
        );
    }

    #[test]
    fn runtime_access_never_reopens_a_filesystem_root() {
        let mut paths = Vec::new();
        add_existing_path(&mut paths, PathBuf::from("/"));
        assert!(
            paths.is_empty(),
            "runtime discovery must not allow `/` wholesale"
        );
    }

    #[test]
    fn package_caches_go_to_the_tool_cache_and_rustup_home_stays_host_state() {
        let ws = workspace();
        let scratch = workspace();
        let cache = workspace();
        let rustup_home = workspace();
        let (_home, home) = home_fixture();
        std::fs::write(home.join(".cargo/config.toml"), "[net]\n").unwrap();
        std::fs::write(
            home.join(".npmrc"),
            "registry=https://npm.example.test/\n//npm.example.test/:_authToken=secret\n_auth=abc\n",
        )
        .unwrap();
        let mut policy = SandboxPolicy::for_workspace(ws.path())
            .with_home(&home)
            .with_session_tmp(scratch.path())
            .with_tool_cache(cache.path());
        policy.rustup_home = Some(rustup_home.path().to_path_buf());

        let env = policy.toolchain_env();
        let value = |name: &str| {
            env.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| PathBuf::from(value))
        };
        assert_eq!(value("CARGO_HOME"), Some(cache.path().join("cargo")));
        assert_eq!(value("npm_config_cache"), Some(cache.path().join("npm")));
        assert_eq!(value("RUSTUP_HOME"), Some(rustup_home.path().to_path_buf()));
        assert!(cache.path().join("cargo").is_dir());
        assert_eq!(
            std::fs::read_to_string(cache.path().join("cargo/config.toml")).unwrap(),
            "[net]\n",
            "the user's cargo config is linked into the new CARGO_HOME"
        );

        let npmrc = std::fs::read_to_string(value("NPM_CONFIG_USERCONFIG").unwrap()).unwrap();
        assert_eq!(npmrc, "registry=https://npm.example.test/\n");

        // The cache is writable and readable; the user's own is not named.
        let profile = seatbelt_profile(&policy).unwrap();
        let cache = cache.path().canonicalize().unwrap();
        assert!(primary_file_write_rule(&profile)
            .contains(&format!("(subpath \"{}\")", cache.display())));

        // Without a tool cache the session scratch directory is used.
        let fallback = SandboxPolicy::for_workspace(ws.path())
            .with_home(&home)
            .with_session_tmp(scratch.path());
        assert!(fallback.toolchain_env().contains(&(
            "CARGO_HOME".to_string(),
            scratch
                .path()
                .join("tool-cache/cargo")
                .to_string_lossy()
                .into_owned()
        )));
    }

    #[test]
    fn profile_does_not_allow_apple_event_sending() {
        let ws = workspace();
        let profile = seatbelt_profile(&SandboxPolicy::for_workspace(ws.path())).unwrap();
        assert!(!profile.contains("(allow appleevent-send)"));
        assert!(profile.contains("(allow user-preference-read)"));
    }

    /// The bug this pins: `/var` is a symlink to `/private/var`, the kernel
    /// matches canonical paths, and a rule written against the unresolved path
    /// silently never fires. The sandbox still starts, so nothing looks wrong.
    #[test]
    fn every_rule_uses_canonical_paths() {
        let ws = workspace();
        let canonical = ws.path().canonicalize().unwrap();
        let profile = seatbelt_profile(&SandboxPolicy::for_workspace(ws.path())).unwrap();

        let canonical_str = canonical.to_str().unwrap();
        assert!(
            profile.contains(&format!("(subpath \"{canonical_str}\")")),
            "workspace rule must use the resolved path"
        );
        assert!(
            profile.contains(&format!(
                "(deny file-write* (subpath \"{canonical_str}/.git\"))"
            )),
            "the .git deny must use the resolved path or it never matches"
        );

        // And nothing may reference the unresolved spelling.
        if ws.path() != canonical {
            let unresolved = ws.path().to_str().unwrap();
            assert!(
                !profile.contains(&format!("(subpath \"{unresolved}\")")),
                "an unresolved path in the profile is a rule that never fires"
            );
        }
    }

    /// SBPL takes the last matching rule, so the read-only carve-outs must be
    /// emitted after the writable-root allow. Reversed, `.git` is writable and
    /// the recovery mechanism can delete itself.
    #[test]
    fn readonly_denies_come_after_the_writable_allow() {
        let ws = workspace();
        let canonical = ws.path().canonicalize().unwrap();
        let canonical = canonical.to_str().unwrap();
        let profile = seatbelt_profile(&SandboxPolicy::for_workspace(ws.path())).unwrap();

        let allow = profile
            .find(&format!("(allow file-write* (subpath \"{canonical}\")"))
            .unwrap();
        for carve in [".git", ".forge"] {
            let deny = profile
                .find(&format!(
                    "(deny file-write* (subpath \"{canonical}/{carve}\"))"
                ))
                .unwrap();
            assert!(allow < deny, "the {carve} deny must win over the allow");
        }
    }

    /// `$TMPDIR` on macOS is a shared per-user tree. Granting it wholesale
    /// would make "writes outside the workspace are denied" false for a large
    /// part of the filesystem, so a scratch dir is opt-in and scoped.
    #[test]
    fn no_temp_directory_is_writable_unless_granted() {
        let ws = workspace();
        let profile = seatbelt_profile(&SandboxPolicy::for_workspace(ws.path())).unwrap();
        assert!(!profile.contains("(allow file-write* (subpath \"/private/var/folders\")"));
        assert!(!profile.contains("(allow file-write* (subpath \"/private/tmp\")"));

        let scratch = workspace();
        let granted = seatbelt_profile(
            &SandboxPolicy::for_workspace(ws.path()).with_session_tmp(scratch.path()),
        )
        .unwrap();
        let scratch_canonical = scratch.path().canonicalize().unwrap();
        assert!(granted.contains(&format!(
            "(subpath \"{}\")",
            scratch_canonical.to_str().unwrap()
        )));
    }

    /// A path containing a quote must not be able to close the SBPL literal
    /// early and inject its own rules. Tested on the escaper directly, since
    /// such a path is awkward to create on every filesystem.
    #[test]
    fn quotes_and_backslashes_in_paths_are_escaped() {
        assert_eq!(
            sbpl_literal(Path::new("/ws/a\"b\\c")).unwrap(),
            "/ws/a\\\"b\\\\c"
        );
    }

    #[test]
    fn devices_needed_by_ordinary_shell_usage_are_writable() {
        let ws = workspace();
        let profile = seatbelt_profile(&SandboxPolicy::for_workspace(ws.path())).unwrap();
        for device in ["/dev/null", "/dev/stdout", "/dev/stderr"] {
            assert!(
                profile.contains(&format!("(literal \"{device}\")")),
                "{device} must be writable or redirects fail"
            );
        }
    }

    /// A workspace that cannot be resolved yields no profile, and callers must
    /// read that as "ask the user" rather than "run it anyway".
    #[test]
    fn an_unresolvable_workspace_produces_no_profile() {
        let missing = SandboxPolicy::for_workspace("/nonexistent/forge/workspace");
        assert!(seatbelt_profile(&missing).is_none());
        assert!(wrap_shell_command("/bin/bash", "echo hi", &missing).is_none());
    }

    #[test]
    fn unavailable_reasons_are_user_facing() {
        assert!(Unavailable::UnsupportedPlatform.reason().contains("macOS"));
        assert!(Unavailable::MissingDependency("sandbox-exec")
            .reason()
            .contains("sandbox-exec"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wrap_shell_command_produces_a_sandbox_exec_invocation() {
        if availability().is_err() {
            eprintln!("skipping: this host cannot confine processes");
            return;
        }
        let ws = workspace();
        let (program, args) = wrap_shell_command(
            "/bin/bash",
            "echo hi",
            &SandboxPolicy::for_workspace(ws.path()),
        )
        .unwrap();
        assert_eq!(program, "/usr/bin/sandbox-exec");
        assert_eq!(args[0], "-p");
        assert!(args[1].contains("(deny default)"));
        assert_eq!(&args[2..], &["/bin/bash", "-c", "echo hi"]);
    }
}

#[cfg(test)]
mod profile_env_tests {
    use super::*;

    fn workspace() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// An offered app may listen on its own loopback port and nothing else.
    #[test]
    fn the_seatbelt_profile_allows_only_the_ingress_port() {
        let ws = workspace();
        let policy = SandboxPolicy::for_workspace(ws.path()).with_ingress(5173);
        let profile = seatbelt_profile(&policy).expect("a profile with an ingress");
        let deny = profile.find("(deny network*)").unwrap();
        for rule in [
            r#"(allow network-bind (local ip "localhost:5173"))"#,
            r#"(allow network-inbound (local ip "localhost:5173"))"#,
            r#"(allow network-outbound (remote ip "localhost:5173"))"#,
        ] {
            let at = profile
                .find(rule)
                .unwrap_or_else(|| panic!("missing {rule}"));
            assert!(at > deny, "{rule} must follow the deny");
        }
        assert!(!profile.contains("localhost:5174"));
        assert!(
            !profile.contains(r#"(local ip "*:"#),
            "never every interface"
        );
        let plain = seatbelt_profile(&SandboxPolicy::for_workspace(ws.path())).unwrap();
        assert!(!plain.contains("network-bind"), "{plain}");
    }

    #[test]
    fn an_ingress_needs_a_port() {
        let ws = workspace();
        let policy = SandboxPolicy::for_workspace(ws.path()).with_ingress(0);
        let profile = seatbelt_profile(&policy).unwrap();
        assert!(!profile.contains("network-bind"), "{profile}");
    }

    /// The proxy variables point at the egress proxy's own loopback port.
    #[test]
    fn proxy_env_points_at_the_egress_port() {
        let ws = workspace();
        let policy = SandboxPolicy::for_workspace(ws.path()).with_egress_proxy(4321);
        let env = egress_env(&policy);
        assert_eq!(env.len(), 6);
        assert!(env
            .iter()
            .all(|(_, value)| value == "http://127.0.0.1:4321"));
    }

    #[test]
    fn no_egress_grant_means_no_proxy_env() {
        let ws = workspace();
        assert!(egress_env(&SandboxPolicy::for_workspace(ws.path())).is_empty());
    }

    #[test]
    fn session_temp_sets_all_standard_temp_variables() {
        let ws = workspace();
        let scratch = workspace();
        let policy = SandboxPolicy::for_workspace(ws.path()).with_session_tmp(scratch.path());
        let env = temp_env(&policy);

        assert_eq!(env.len(), 3);
        for name in ["TMPDIR", "TMP", "TEMP"] {
            assert!(env
                .iter()
                .any(|(key, value)| { *key == name && *value == scratch.path() }));
        }
    }

    /// A command's exit code and output come through the sandbox unchanged.
    #[test]
    fn exit_codes_and_output_are_unchanged() {
        if availability().is_err() {
            return; // this host cannot confine processes
        }
        let ws = workspace();
        let (program, args) = wrap_shell_command(
            "sh",
            "echo out; echo err >&2; exit 7",
            &SandboxPolicy::for_workspace(ws.path()),
        )
        .unwrap();
        let output = std::process::Command::new(program)
            .args(args)
            .current_dir(ws.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "out\n");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "err\n");
    }
}

#[cfg(test)]
mod grant_tests {
    use super::grantable_write_dir;
    use std::path::Path;

    #[test]
    fn only_ordinary_directories_can_be_granted_for_writing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(grantable_write_dir(dir.path()).is_ok());
        assert!(grantable_write_dir(&dir.path().join("missing")).is_err());
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(grantable_write_dir(&file).is_err());

        let home = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap();
        for refused in [
            Path::new("/"),
            Path::new("/usr/local"),
            Path::new("/etc"),
            home.as_path(),
            &home.join(".ssh"),
            &home.join("Library"),
            &home.join("Library/LaunchAgents"),
        ] {
            if refused.exists() {
                assert!(
                    grantable_write_dir(refused).is_err(),
                    "{} must be refused",
                    refused.display()
                );
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            for entry in std::env::split_paths(&path).filter(|entry| entry.is_dir()) {
                assert!(grantable_write_dir(&entry).is_err(), "{}", entry.display());
            }
        }
    }
}
