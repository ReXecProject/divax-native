//! What compiling the game needs on this Mac, and where it is.
//!
//! The installer translates the game to Rust and compiles it here, so it needs:
//!
//! 1. Apple's developer tools (the linker and the macOS SDK): the Command Line Tools or Xcode.
//! 2. A Rust toolchain, at least [`MIN_RUST`]: one already on the Mac, or one `divaxctl setup`
//!    puts in `DivaX/Toolchain` (no administrator rights needed for that one).
//! 3. The DivaX runtime's source, which the generated code links against. The app carries it in
//!    `Contents/Resources/runtime`; setup copies it to `DivaX/Toolchain/runtime`.
//! 4. The runtime's crates from crates.io, fetched once by setup, so the build itself runs
//!    offline.
//!
//! The launcher checks [`Status`] when it opens and runs `divaxctl setup` if anything is missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::paths::Paths;

/// `divaxctl setup`'s steps, which it reports as `@progress <step> …`.
pub const SETUP_STEPS: &[&str] = &[
    "Apple developer tools",
    "Rust toolchain",
    "DivaX runtime",
    "Rust packages",
];

/// The oldest Rust that builds DivaX (the workspace's `rust-version`).
pub const MIN_RUST: (u32, u32) = (1, 88);

/// A usable Rust toolchain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    pub cargo: PathBuf,
    /// `RUSTUP_HOME` and `CARGO_HOME` for a toolchain in `DivaX/Toolchain`; empty otherwise.
    pub env: Vec<(&'static str, PathBuf)>,
    /// `cargo --version`'s `major.minor.patch`.
    pub version: String,
}

impl Toolchain {
    /// `cargo` with this toolchain's environment and a PATH that finds its tools and Apple's,
    /// also when the launcher was started from Finder.
    pub fn cargo(&self) -> Command {
        let mut command = Command::new(&self.cargo);
        for (key, value) in &self.env {
            command.env(key, value);
        }
        command.env("PATH", search_path(self.cargo.parent()));
        command
    }

    /// Whether this toolchain is the one in `DivaX/Toolchain`.
    pub fn is_own(&self) -> bool {
        !self.env.is_empty()
    }
}

/// `RUSTUP_HOME` and `CARGO_HOME` of the toolchain setup installs.
pub fn own_homes(paths: &Paths) -> (PathBuf, PathBuf) {
    (
        paths.components.join("rustup"),
        paths.components.join("cargo"),
    )
}

/// A PATH with `first`, the usual Rust locations and the system's tools.
pub fn search_path(first: Option<&Path>) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut parts: Vec<String> = first.map(|p| p.display().to_string()).into_iter().collect();
    parts.extend([
        format!("{home}/.cargo/bin"),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        "/usr/bin".into(),
        "/bin".into(),
        "/usr/sbin".into(),
        "/sbin".into(),
    ]);
    if let Ok(path) = std::env::var("PATH") {
        parts.push(path);
    }
    parts.join(":")
}

/// The Rust toolchain to build with: the one in `DivaX/Toolchain` first, then one already on the
/// Mac, if it is at least [`MIN_RUST`].
pub fn find(paths: &Paths) -> Option<Toolchain> {
    let (rustup_home, cargo_home) = own_homes(paths);
    let own = cargo_home.join("bin/cargo");
    let mut candidates = vec![(
        own,
        vec![("RUSTUP_HOME", rustup_home), ("CARGO_HOME", cargo_home)],
    )];
    let mut system = Vec::new();
    if let Some(c) = std::env::var_os("CARGO") {
        system.push(PathBuf::from(c));
    }
    if let Some(home) = std::env::var_os("CARGO_HOME") {
        system.push(PathBuf::from(home).join("bin/cargo"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        system.push(PathBuf::from(home).join(".cargo/bin/cargo"));
    }
    if let Some(path) = std::env::var_os("PATH") {
        system.extend(std::env::split_paths(&path).map(|p| p.join("cargo")));
    }
    system.push("/opt/homebrew/bin/cargo".into());
    system.push("/usr/local/bin/cargo".into());
    candidates.extend(system.into_iter().map(|c| (c, Vec::new())));
    candidates
        .into_iter()
        .filter(|(cargo, _)| cargo.is_file())
        .find_map(|(cargo, env)| {
            let mut tc = Toolchain {
                cargo,
                env,
                version: String::new(),
            };
            let out = tc.cargo().arg("--version").output().ok()?;
            let text = String::from_utf8_lossy(&out.stdout);
            tc.version = text.split_whitespace().nth(1)?.to_string();
            (out.status.success() && new_enough(&tc.version)).then_some(tc)
        })
}

/// Whether `major.minor.patch` is at least [`MIN_RUST`].
pub fn new_enough(version: &str) -> bool {
    let mut parts = version.split(['.', '-']).map(|p| p.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= MIN_RUST,
        _ => false,
    }
}

/// Whether Apple's developer tools (linker, SDK) are installed. Asks `xcrun` only once a
/// developer folder is selected, so this never opens Apple's install prompt.
pub fn developer_tools() -> bool {
    if !cfg!(target_os = "macos") {
        return true;
    }
    let selected = Command::new("/usr/bin/xcode-select")
        .arg("-p")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
    let Some(dir) = selected.filter(|d| d.is_dir()) else {
        return false;
    };
    // The linker and the SDK, from the selected folder (Command Line Tools or Xcode).
    let tool = |name: &str| {
        Command::new("/usr/bin/xcrun")
            .arg("-f")
            .arg(name)
            .env("DEVELOPER_DIR", &dir)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    tool("clang") && tool("ld")
}

/// The runtime source carried by the app (`Contents/Resources/runtime`), if this is the app.
pub fn bundled_runtime() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.parent()?.join("Resources/runtime");
    dir.join("Cargo.toml").is_file().then_some(dir)
}

/// The workspace these programs were built from, when they run from it (development).
fn development_runtime() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    root.join("crates/divax-rt/Cargo.toml")
        .is_file()
        .then(|| root.canonicalize().ok())
        .flatten()
}

/// The runtime source to build against: `DIVAX_RUNTIME`, else the copy in `DivaX/Toolchain`,
/// else (outside the app) the workspace these programs were built from.
pub fn runtime_source(paths: &Paths) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("DIVAX_RUNTIME") {
        return Some(PathBuf::from(dir));
    }
    let copied = paths.components.join("runtime");
    if copied.join("Cargo.toml").is_file() && runtime_current(paths) {
        return Some(copied);
    }
    if bundled_runtime().is_none() {
        return development_runtime();
    }
    None
}

/// The stamp the app's runtime source carries (`STAMP`): which build of DivaX it belongs to.
pub fn stamp(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("STAMP"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Whether the copy in `DivaX/Toolchain/runtime` is the app's (always, outside the app).
pub fn runtime_current(paths: &Paths) -> bool {
    match bundled_runtime() {
        Some(bundled) => {
            let copied = paths.components.join("runtime");
            copied.join("Cargo.toml").is_file() && stamp(&copied) == stamp(&bundled)
        }
        None => true,
    }
}

/// The marker setup leaves once the runtime's crates are fetched.
fn fetched_marker(paths: &Paths) -> PathBuf {
    paths.components.join("fetched")
}

/// What the marker says for `runtime`: its path and its lock file's length.
fn fetch_key(runtime: &Path) -> String {
    let lock = std::fs::metadata(runtime.join("Cargo.lock")).map_or(0, |m| m.len());
    format!("{}\n{lock}\n", runtime.display())
}

/// Note that the crates of `runtime` are fetched.
pub fn mark_fetched(paths: &Paths, runtime: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.components)?;
    std::fs::write(fetched_marker(paths), fetch_key(runtime))
}

/// Whether the crates of `runtime` were fetched.
pub fn fetched(paths: &Paths, runtime: &Path) -> bool {
    std::fs::read_to_string(fetched_marker(paths)).is_ok_and(|t| t == fetch_key(runtime))
}

/// Everything at once, for the launcher.
#[derive(Debug, Clone)]
pub struct Status {
    pub developer_tools: bool,
    pub rust: Option<Toolchain>,
    pub runtime: Option<PathBuf>,
    pub fetched: bool,
}

impl Status {
    pub fn check(paths: &Paths) -> Self {
        let runtime = runtime_source(paths);
        Self {
            developer_tools: developer_tools(),
            rust: find(paths),
            fetched: runtime.as_deref().is_some_and(|r| fetched(paths, r)),
            runtime,
        }
    }

    /// Per step of [`SETUP_STEPS`]: done, and what to show.
    pub fn steps(&self) -> [(bool, String); 4] {
        [
            (
                self.developer_tools,
                if self.developer_tools {
                    "installed"
                } else {
                    "missing"
                }
                .into(),
            ),
            match &self.rust {
                Some(tc) => (
                    true,
                    format!(
                        "Rust {} ({})",
                        tc.version,
                        if tc.is_own() { "DivaX" } else { "this Mac" }
                    ),
                ),
                None => (false, "missing (1.88 or later needed)".into()),
            },
            (
                self.runtime.is_some(),
                if self.runtime.is_some() {
                    "ready"
                } else {
                    "missing"
                }
                .into(),
            ),
            (
                self.fetched,
                if self.fetched {
                    "downloaded"
                } else {
                    "not downloaded"
                }
                .into(),
            ),
        ]
    }

    pub fn ready(&self) -> bool {
        self.developer_tools && self.rust.is_some() && self.runtime.is_some() && self.fetched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_major_and_minor() {
        assert!(new_enough("1.88.0"));
        assert!(new_enough("1.91.1"));
        assert!(new_enough("2.0.0"));
        assert!(!new_enough("1.87.9"));
        assert!(!new_enough("1.90.0-nightly") || new_enough("1.90.0"));
        assert!(!new_enough("junk"));
    }

    #[test]
    fn the_fetch_marker_follows_the_runtime() {
        let root = std::env::temp_dir().join(format!("divax-fetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::from_root(&root);
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("Cargo.lock"), "a").unwrap();
        assert!(!fetched(&paths, &runtime));
        mark_fetched(&paths, &runtime).unwrap();
        assert!(fetched(&paths, &runtime));
        std::fs::write(runtime.join("Cargo.lock"), "ab").unwrap();
        assert!(
            !fetched(&paths, &runtime),
            "a changed lock file needs a new fetch"
        );
        std::fs::remove_dir_all(&root).ok();
    }
}
