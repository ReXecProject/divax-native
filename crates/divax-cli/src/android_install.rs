//! `divaxctl install --android`: the installed game, compiled for arm64 Android with the NDK,
//! packed into an APK ([`crate::apk`]) and installed on a phone over adb, with the game's files
//! copied to the app's folder on the phone's shared storage.
//!
//! Nothing runs on the phone but the game: the PC compiles it.

use crate::apk;
use divax_core::Paths;
use divax_core::game::{GameId, Layout};
use divax_core::toolchain::{self, Toolchain};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

const TARGET: &str = "aarch64-linux-android";
/// Android 9.
const MIN_SDK: u32 = 28;
/// Android 17.
const TARGET_SDK: u32 = 37;
/// Google's Android SDK repository index (NDK and platform-tools with checksums).
const REPO_BASE: &str = "https://dl.google.com/android/repository/";
const REPO_XML: &str = "https://dl.google.com/android/repository/repository2-3.xml";

fn progress(fraction: f32, text: &str) {
    println!("@progress 5 {:.3} {text}", fraction.clamp(0.0, 1.0));
}

/// Whether `dir` is an unpacked Android NDK root.
fn is_ndk_root(dir: &Path) -> bool {
    dir.join("toolchains/llvm/prebuilt").is_dir()
}

/// The NDK: `ANDROID_NDK_HOME`, `ANDROID_NDK_ROOT`, DivaX's own `Toolchain/android-ndk`,
/// `ANDROID_HOME/ndk/<newest>`, or the newest `android-ndk-*` in `~/Android`.
fn find_ndk(paths: &Paths) -> Option<PathBuf> {
    for var in ["ANDROID_NDK_HOME", "ANDROID_NDK_ROOT", "ANDROID_NDK"] {
        if let Some(p) = std::env::var_os(var).map(PathBuf::from).filter(|p| is_ndk_root(p)) {
            return Some(p);
        }
    }
    let own = paths.components.join("android-ndk");
    if is_ndk_root(&own) {
        return Some(own);
    }
    let mut roots = vec![own];
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(p) = std::env::var_os(var) {
            roots.push(PathBuf::from(p).join("ndk"));
        }
    }
    if let Some(home) = std::env::home_dir() {
        roots.push(home.join("Android"));
        roots.push(home.join("Android/Sdk/ndk"));
        roots.push(home.join("Library/Android/sdk/ndk"));
        roots.push(home.join("AppData/Local/Android/Sdk/ndk"));
    }
    let mut found: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| std::fs::read_dir(r).ok())
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_ndk_root(p))
        .collect();
    found.sort();
    found.pop()
}

/// adb: DivaX's own `Toolchain/platform-tools`, `ANDROID_HOME/platform-tools`,
/// `~/Android/platform-tools`, else from PATH.
fn find_adb(paths: &Paths) -> Option<PathBuf> {
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    let mut dirs = vec![paths.components.join("platform-tools")];
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(p) = std::env::var_os(var) {
            dirs.push(PathBuf::from(p).join("platform-tools"));
        }
    }
    if let Some(home) = std::env::home_dir() {
        dirs.push(home.join("Android/platform-tools"));
        dirs.push(home.join("Android/Sdk/platform-tools"));
        dirs.push(home.join("Library/Android/sdk/platform-tools"));
        dirs.push(home.join("AppData/Local/Android/Sdk/platform-tools"));
    }
    if let Some(path) = dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file()) {
        return Some(path);
    }
    std::env::split_paths(&toolchain::search_path(None))
        .map(|d| d.join(exe))
        .find(|p| p.is_file())
}

/// Host OS tag as Google's `repository2-3.xml` spells it.
fn repo_host_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macosx",
        "windows" => "windows",
        _ => "linux",
    }
}

/// One downloadable archive parsed from `repository2-3.xml`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RepoArchive {
    version: (u32, u32, u32),
    url: String,
    checksum: String,
}

/// Text inside the first `<tag ...>value</tag>` within `xml`.
fn xml_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let mut pos = 0;
    while let Some(rel) = xml[pos..].find(&open) {
        let start = pos + rel + open.len();
        let rest = &xml[start..];
        let next = rest.as_bytes().first().copied();
        if !matches!(next, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')) {
            pos = start;
            continue;
        }
        let gt = rest.find('>')?;
        let body = &rest[gt + 1..];
        let close = format!("</{tag}>");
        let end = body.find(&close)?;
        return Some(body[..end].trim());
    }
    None
}

/// Parse Google's `repository2-3.xml` for the newest stable archive matching `host_os`:
/// either `ndk` (`path="ndk;..."`) or `platform-tools` (`path="platform-tools"`).
fn find_repo_archive(xml: &str, want_ndk: bool, host_os: &str) -> Option<RepoArchive> {
    let mut best: Option<(bool, RepoArchive)> = None;
    let mut cursor = xml;
    while let Some(start) = cursor.find("<remotePackage ") {
        let after = &cursor[start..];
        let Some(end) = after.find("</remotePackage>") else {
            break;
        };
        let block = &after[..end + "</remotePackage>".len()];
        cursor = &after[end + "</remotePackage>".len()..];

        let Some(path_start) = block.find("path=\"") else {
            continue;
        };
        let path_rest = &block[path_start + 6..];
        let Some(path_end) = path_rest.find('"') else {
            continue;
        };
        let path = &path_rest[..path_end];

        let version = if want_ndk {
            let Some(ver) = path.strip_prefix("ndk;") else {
                continue;
            };
            let mut nums = ver.split('.').filter_map(|n| n.parse::<u32>().ok());
            let major = nums.next()?;
            let minor = nums.next().unwrap_or(0);
            let micro = nums.next().unwrap_or(0);
            (major, minor, micro)
        } else {
            if path != "platform-tools" {
                continue;
            }
            let rev = xml_text(block, "revision").unwrap_or("");
            (
                xml_text(rev, "major").and_then(|s| s.parse().ok()).unwrap_or(0),
                xml_text(rev, "minor").and_then(|s| s.parse().ok()).unwrap_or(0),
                xml_text(rev, "micro").and_then(|s| s.parse().ok()).unwrap_or(0),
            )
        };

        // Skip preview/beta packages.
        if block.contains("<preview>") {
            continue;
        }
        let stable = block.contains("ref=\"channel-0\"");

        // Find the `<archive>` whose `<host-os>` matches `host_os`.
        let mut arch_cursor = block;
        let mut matched: Option<RepoArchive> = None;
        while let Some(as_) = arch_cursor.find("<archive>") {
            let a_after = &arch_cursor[as_..];
            let Some(ae) = a_after.find("</archive>") else {
                break;
            };
            let ablock = &a_after[..ae + "</archive>".len()];
            arch_cursor = &a_after[ae + "</archive>".len()..];
            if xml_text(ablock, "host-os") != Some(host_os) {
                continue;
            }
            if let Some(bits) = xml_text(ablock, "host-bits")
                && bits != "64"
            {
                continue;
            }
            let Some(complete) = xml_text(ablock, "complete") else {
                continue;
            };
            let Some(raw_url) = xml_text(complete, "url") else {
                continue;
            };
            let Some(checksum) = xml_text(complete, "checksum") else {
                continue;
            };
            let url = if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
                raw_url.to_string()
            } else {
                format!("{REPO_BASE}{raw_url}")
            };
            matched = Some(RepoArchive {
                version,
                url,
                checksum: checksum.to_ascii_lowercase(),
            });
            break;
        }
        let Some(candidate) = matched else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((b_stable, b_arch)) => (stable, candidate.version) > (*b_stable, b_arch.version),
        };
        if replace {
            best = Some((stable, candidate));
        }
    }
    best.map(|(_, a)| a)
}

/// FIPS 180-4 SHA-1 digest of `file` as 40 lowercase hex digits (streamed so large NDK zips stay
/// light on RAM).
fn sha1_file(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finish_hex())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    use sha2::Digest;
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

struct Sha1 {
    h: [u32; 5],
    len: u64,
    buf: [u8; 64],
    used: usize,
}

impl Sha1 {
    fn new() -> Self {
        Self {
            h: [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0],
            len: 0,
            buf: [0; 64],
            used: 0,
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len += data.len() as u64;
        if self.used > 0 {
            let take = (64 - self.used).min(data.len());
            self.buf[self.used..self.used + take].copy_from_slice(&data[..take]);
            self.used += take;
            data = &data[take..];
            if self.used == 64 {
                let block = self.buf;
                self.compress(&block);
                self.used = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().expect("64 bytes");
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.used = data.len();
        }
    }

    fn finish_hex(mut self) -> String {
        let bits = self.len * 8;
        self.update(&[0x80]);
        if self.used > 56 {
            let pad = 64 - self.used;
            self.update(&[0u8; 64][..pad]);
        }
        let pad = 56 - self.used;
        self.update(&[0u8; 56][..pad]);
        self.update(&bits.to_be_bytes());
        self.h.iter().map(|w| format!("{w:08x}")).collect()
    }
}

fn verify_checksum(file: &Path, expected: &str) -> Result<(), String> {
    let actual = match expected.len() {
        40 => sha1_file(file)?,
        64 => sha256_file(file)?,
        _ => return Err(format!("Unexpected checksum length in repository index ({})", expected.len())),
    };
    if actual != expected {
        return Err("Downloaded Android tool did not match Google's published checksum.".into());
    }
    Ok(())
}

/// Extract a `.zip` (all platforms) or `.dmg` (macOS) archive into `dest`.
fn extract_archive(archive: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let name = archive.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if cfg!(target_os = "macos") && name.ends_with(".dmg") {
        let mount = dest.with_extension("mnt");
        let _ = std::fs::create_dir_all(&mount);
        let attached = Command::new("hdiutil")
            .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
            .arg(&mount)
            .arg(archive)
            .status()
            .map_err(|e| format!("Could not run hdiutil: {e}"))?;
        if !attached.success() {
            return Err("Could not mount the Android NDK disk image.".into());
        }
        let copied = (|| -> Result<(), String> {
            let root = locate_ndk_root(&mount)
                .ok_or_else(|| "Mounted Android NDK image had no toolchain.".to_string())?;
            divax_core::game::copy_tree(&root, dest)
                .map(|_| ())
                .map_err(|e| e.to_string())
        })();
        let _ = Command::new("hdiutil").args(["detach", "-quiet"]).arg(&mount).status();
        let _ = std::fs::remove_dir_all(&mount);
        return copied;
    }

    let ok = if cfg!(target_os = "macos") {
        Command::new("ditto")
            .args(["-x", "-k"])
            .arg(archive)
            .arg(dest)
            .status()
            .is_ok_and(|s| s.success())
            || Command::new("unzip")
                .args(["-q", "-o"])
                .arg(archive)
                .arg("-d")
                .arg(dest)
                .status()
                .is_ok_and(|s| s.success())
    } else if cfg!(windows) {
        Command::new("tar")
            .arg("-xf")
            .arg(archive)
            .arg("-C")
            .arg(dest)
            .status()
            .is_ok_and(|s| s.success())
            || Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &format!(
                        "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
                        archive.display().to_string().replace('\'', "''"),
                        dest.display().to_string().replace('\'', "''"),
                    ),
                ])
                .status()
                .is_ok_and(|s| s.success())
    } else {
        Command::new("unzip")
            .args(["-q", "-o"])
            .arg(archive)
            .arg("-d")
            .arg(dest)
            .status()
            .is_ok_and(|s| s.success())
            || Command::new("bsdtar")
                .arg("-xf")
                .arg(archive)
                .arg("-C")
                .arg(dest)
                .status()
                .is_ok_and(|s| s.success())
            || Command::new("python3")
                .args(["-m", "zipfile", "-e"])
                .arg(archive)
                .arg(dest)
                .status()
                .is_ok_and(|s| s.success())
    };
    if ok {
        Ok(())
    } else {
        Err(format!("Could not unpack {}.", archive.display()))
    }
}

/// Find an NDK root inside `dir` (itself, one child directory down, or inside a macOS `.app`).
fn locate_ndk_root(dir: &Path) -> Option<PathBuf> {
    if is_ndk_root(dir) {
        return Some(dir.to_path_buf());
    }
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        if is_ndk_root(&p) {
            return Some(p);
        }
        let app_ndk = p.join("Contents/NDK");
        if is_ndk_root(&app_ndk) {
            return Some(app_ndk);
        }
    }
    None
}

/// Find the NDK, or download and unpack the latest stable NDK from Google into
/// `paths.components/android-ndk`.
fn ensure_ndk(paths: &Paths) -> Result<PathBuf, String> {
    if let Some(ndk) = find_ndk(paths) {
        return Ok(ndk);
    }
    progress(0.05, "fetching Android NDK index");
    eprintln!("no Android NDK found; downloading the latest stable NDK from Google");
    let xml = crate::setup::download_text(REPO_XML)?;
    let arch = find_repo_archive(&xml, true, repo_host_os()).ok_or_else(|| {
        format!(
            "Could not find a stable Android NDK for {} in Google's repository index.",
            repo_host_os()
        )
    })?;
    let ver = format!("{}.{}.{}", arch.version.0, arch.version.1, arch.version.2);
    let filename = arch.url.rsplit('/').next().unwrap_or("android-ndk.zip");
    let work = paths.components.join("android-ndk.partial");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let archive = work.join(filename);
    progress(0.10, &format!("downloading Android NDK {ver}"));
    eprintln!("downloading {filename}");
    if let Err(e) = crate::setup::download(&arch.url, &archive) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(e);
    }
    progress(0.28, "verifying Android NDK checksum");
    if let Err(e) = verify_checksum(&archive, &arch.checksum) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(e);
    }
    progress(0.32, &format!("unpacking Android NDK {ver}"));
    eprintln!("unpacking {filename}");
    let extracted = work.join("extracted");
    if let Err(e) = extract_archive(&archive, &extracted) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(e);
    }
    let Some(root) = locate_ndk_root(&extracted) else {
        let _ = std::fs::remove_dir_all(&work);
        return Err("Unpacked Android NDK did not contain toolchains/llvm/prebuilt.".into());
    };
    let dest = paths.components.join("android-ndk");
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&root, &dest)
        .or_else(|_| divax_core::game::copy_tree(&root, &dest).map(|_| ()))
        .map_err(|e| format!("{}: {e}", dest.display()))?;
    let _ = std::fs::remove_dir_all(&work);
    if is_ndk_root(&dest) {
        eprintln!("installed Android NDK {ver} into {}", dest.display());
        Ok(dest)
    } else {
        Err(format!("Android NDK installation at {} is incomplete.", dest.display()))
    }
}

/// Find `adb`, or download Google's Android platform-tools into `paths.components/platform-tools`.
fn ensure_adb(paths: &Paths) -> Result<PathBuf, String> {
    if let Some(adb) = find_adb(paths) {
        return Ok(adb);
    }
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    progress(0.82, "downloading Android platform-tools (adb)");
    eprintln!("adb not found; downloading Google's platform-tools");
    let xml = crate::setup::download_text(REPO_XML)?;
    let arch = find_repo_archive(&xml, false, repo_host_os()).ok_or_else(|| {
        format!(
            "Could not find Android platform-tools for {} in Google's repository index.",
            repo_host_os()
        )
    })?;
    let filename = arch.url.rsplit('/').next().unwrap_or("platform-tools.zip");
    let work = paths.components.join("platform-tools.partial");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let archive = work.join(filename);
    if let Err(e) = crate::setup::download(&arch.url, &archive) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(e);
    }
    if let Err(e) = verify_checksum(&archive, &arch.checksum) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(e);
    }
    let extracted = work.join("extracted");
    if let Err(e) = extract_archive(&archive, &extracted) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(e);
    }
    let src = if extracted.join("platform-tools").join(exe).is_file() {
        extracted.join("platform-tools")
    } else if extracted.join(exe).is_file() {
        extracted.clone()
    } else {
        let _ = std::fs::remove_dir_all(&work);
        return Err("Unpacked platform-tools did not contain adb.".into());
    };
    let dest = paths.components.join("platform-tools");
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&src, &dest)
        .or_else(|_| divax_core::game::copy_tree(&src, &dest).map(|_| ()))
        .map_err(|e| format!("{}: {e}", dest.display()))?;
    let _ = std::fs::remove_dir_all(&work);
    let adb = dest.join(exe);
    #[cfg(unix)]
    if adb.is_file() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&adb, std::fs::Permissions::from_mode(0o755));
    }
    if adb.is_file() {
        Ok(adb)
    } else {
        Err(format!("{} was not found after unpacking platform-tools.", adb.display()))
    }
}

/// The NDK's clang for `TARGET` at API `MIN_SDK`.
fn ndk_clang(ndk: &Path) -> Result<(PathBuf, PathBuf), String> {
    let prebuilt = ndk.join("toolchains/llvm/prebuilt");
    let host = std::fs::read_dir(&prebuilt)
        .map_err(|e| format!("{}: {e}", prebuilt.display()))?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("bin").is_dir())
        .ok_or_else(|| format!("{} holds no toolchain", prebuilt.display()))?;
    let bin = host.join("bin");
    let suffix = if cfg!(windows) { ".cmd" } else { "" };
    let clang = bin.join(format!("{TARGET}{MIN_SDK}-clang{suffix}"));
    if !clang.is_file() {
        return Err(format!("{} is missing", clang.display()));
    }
    let ar = bin.join(if cfg!(windows) { "llvm-ar.exe" } else { "llvm-ar" });
    Ok((clang, ar))
}

/// Whether rustc has the standard library for `TARGET`. If not, rustup adds it; a toolchain
/// without rustup (DivaX's own copy) gets the published `rust-std` archive, checked against its
/// SHA-256, unpacked into its sysroot.
fn ensure_target(tc: &Toolchain) -> Result<(), String> {
    let sysroot = tc
        .rustc()
        .args(["--print", "sysroot"])
        .output()
        .map_err(|e| format!("Could not run rustc: {e}"))?;
    let sysroot = PathBuf::from(String::from_utf8_lossy(&sysroot.stdout).trim());
    let rustlib = sysroot.join("lib/rustlib");
    let has = || rustlib.join(TARGET).join("lib").is_dir();
    if has() {
        return Ok(());
    }
    eprintln!("adding Rust's {TARGET} standard library");
    let rustup = tc.cargo.with_file_name(if cfg!(windows) { "rustup.exe" } else { "rustup" });
    if rustup.is_file() {
        let mut command = Command::new(&rustup);
        for (k, v) in &tc.env {
            command.env(k, v);
        }
        let _ = command.args(["target", "add", TARGET]).status();
        return if has() {
            Ok(())
        } else {
            Err(format!("rustup could not add {TARGET} (`rustup target add {TARGET}`)"))
        };
    }
    let version = tc
        .rustc()
        .arg("--version")
        .output()
        .map_err(|e| format!("Could not run rustc: {e}"))?;
    let version = String::from_utf8_lossy(&version.stdout)
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_string();
    if version.is_empty() || version.contains('-') {
        return Err(format!("Rust {version} has no published {TARGET} library to add"));
    }
    let name = format!("rust-std-{version}-{TARGET}");
    let url = format!("https://static.rust-lang.org/dist/{name}.tar.gz");
    let work = sysroot.join(format!("{name}.partial"));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let archive = work.join(format!("{name}.tar.gz"));
    crate::setup::download(&url, &archive)?;
    let expected = crate::setup::download_text(&format!("{url}.sha256"))?;
    let expected = expected.split_whitespace().next().unwrap_or_default().to_lowercase();
    let actual: String = {
        use sha2::Digest;
        let bytes = std::fs::read(&archive).map_err(|e| e.to_string())?;
        sha2::Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect()
    };
    if expected.len() != 64 || actual != expected {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("{name} did not match its published checksum"));
    }
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&work)
        .status()
        .map_err(|e| format!("Could not run tar: {e}"))?;
    let unpacked = work
        .join(&name)
        .join(format!("rust-std-{TARGET}/lib/rustlib/{TARGET}"));
    if !status.success() || !unpacked.is_dir() {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("Could not unpack {name}"));
    }
    std::fs::rename(&unpacked, rustlib.join(TARGET))
        .map_err(|e| format!("{}: {e}", rustlib.display()))?;
    let _ = std::fs::remove_dir_all(&work);
    if has() {
        Ok(())
    } else {
        Err(format!("Rust has no {TARGET} standard library"))
    }
}

/// Compile the generated workspace's `divax-android` crate; returns `libdivax.so`.
fn build(tc: &Toolchain, layout: &Layout, ndk: &Path, jobs: u32) -> Result<PathBuf, String> {
    let manifest = layout.workspace.join("Cargo.toml");
    if !layout.workspace.join("divax-android/Cargo.toml").is_file() {
        return Err(
            "This game was compiled by an older DivaX: run `divaxctl install --rebuild` first."
                .into(),
        );
    }
    ensure_target(tc)?;
    let (clang, ar) = ndk_clang(ndk)?;
    let paths = Paths::resolve();
    let settings =
        toolchain::BuildSettings::new(&paths, tc, toolchain::runtime_source(&paths).as_deref());
    let upper = TARGET.to_uppercase().replace('-', "_");
    let lower = TARGET.replace('-', "_");
    let mut command = tc.cargo();
    command.arg("build");
    // The vendored crates only: the rest of the settings are for the PC's own build.
    command.args(&settings.args);
    command
        .args(["--release", "--offline", "-p", "divax-android", "--target", TARGET, "-j"])
        .arg(jobs.max(1).to_string())
        .arg("--manifest-path")
        .arg(&manifest)
        .env(format!("CARGO_TARGET_{upper}_LINKER"), &clang)
        .env(format!("CC_{lower}"), &clang)
        .env(format!("AR_{lower}"), &ar)
        // 16 KiB pages (Android 15 and later) as well as 4 KiB ones.
        .env(
            format!("CARGO_TARGET_{upper}_RUSTFLAGS"),
            "-C link-arg=-Wl,-z,max-page-size=16384",
        )
        .env("CARGO_PROFILE_RELEASE_STRIP", "debuginfo")
        // As the PC's game build: thin LTO where the PC has the memory (`DIVAX_LTO` to choose).
        .env("CARGO_PROFILE_RELEASE_LTO", toolchain::game_lto())
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS");
    eprintln!("compiling the game for Android (arm64, LTO {})", toolchain::game_lto());
    let status = command
        .status()
        .map_err(|e| format!("Could not start cargo: {e}"))?;
    if !status.success() {
        return Err("The Android build failed.".into());
    }
    let lib = layout
        .workspace
        .join("target")
        .join(TARGET)
        .join("release/libdivax.so");
    if lib.is_file() {
        Ok(lib)
    } else {
        Err(format!("{} was not built", lib.display()))
    }
}

struct Adb {
    exe: PathBuf,
    serial: Option<String>,
}

impl Adb {
    fn command(&self) -> Command {
        let mut c = Command::new(&self.exe);
        if let Some(s) = &self.serial {
            c.args(["-s", s]);
        }
        c
    }

    fn run(&self, args: &[&str]) -> Result<String, String> {
        let out = self
            .command()
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Could not run {}: {e}", self.exe.display()))?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        if out.status.success() {
            Ok(text)
        } else {
            Err(format!(
                "adb {} failed: {}{}",
                args.join(" "),
                text.trim(),
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    fn shell(&self, line: &str) -> Result<String, String> {
        self.run(&["shell", line])
    }
}

/// Copy the game's files to `files/Game/<id>` in the app's folder. `adb push --sync` skips
/// files the phone already has, so a second install only sends what changed.
fn push_game(adb: &Adb, layout: &Layout, package: &str, id: &str) -> Result<(), String> {
    let files = format!("/sdcard/Android/data/{package}/files");
    let game = format!("{files}/Game/{id}");
    // The app makes its own folder when it starts, so it owns it (folders made by adb first
    // can be unreadable to the app on Android 11 and later).
    let exists = || -> Result<bool, String> {
        Ok(adb.shell(&format!("if [ -d {files} ]; then echo yes; fi"))?.trim() == "yes")
    };
    if !exists()? {
        adb.shell(&format!(
            "am start -W -n {package}/android.app.NativeActivity >/dev/null"
        ))?;
        let start = Instant::now();
        while !exists()? {
            if start.elapsed() > Duration::from_secs(15) {
                return Err(format!("{files} did not appear: start the app once on the phone"));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        adb.shell(&format!("am force-stop {package}"))?;
    }
    adb.shell(&format!("mkdir -p {game}/shaders"))?;
    let mut sends: Vec<(PathBuf, String)> = vec![
        (layout.exec.clone(), game.clone()),
        (layout.app0.clone(), game.clone()),
        (layout.manifest.clone(), game.clone()),
    ];
    // The shader cache, but not the PC's compiled pipelines.
    for name in ["programs", "variants.jsonl"] {
        let p = layout.shaders.join(name);
        if p.exists() {
            sends.push((p, format!("{game}/shaders")));
        }
    }
    for (from, to) in sends {
        eprintln!("copying {} to the phone", from.display());
        let status = adb
            .command()
            .args(["push", "--sync"])
            .arg(&from)
            .arg(&to)
            .stdin(Stdio::null())
            .status()
            .map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("Could not copy {} to the phone", from.display()));
        }
    }
    Ok(())
}

/// The installed game's title id.
fn title_id(layout: &Layout) -> String {
    let text = std::fs::read_to_string(&layout.manifest).unwrap_or_default();
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.trim_start().strip_prefix('=').map(str::trim))
            .map(|v| v.trim_matches('"').to_string())
    };
    field("title-id").unwrap_or_else(|| layout.game.spec().title_id.to_string())
}

fn install(args: &[String]) -> Result<(), String> {
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let paths = Paths::resolve();
    let game = match value("--game") {
        Some(raw) => GameId::parse(&raw)
            .ok_or_else(|| format!("Unknown game '{raw}' (expected divax, divaf2nd, or divaf)."))?,
        None => divax_core::Settings::load(&paths.config)
            .map(|s| s.library.selected_game)
            .unwrap_or(GameId::DivaX),
    };
    let layout = Layout::for_game(&paths, game);
    if !layout.exec.join("eboot.elf").is_file() {
        return Err(format!(
            "Install {} on this PC first (`divaxctl install --game {} --pkg … --license …`).",
            game.spec().title,
            game.spec().slug
        ));
    }
    let (label, id) = (game.spec().short_title, title_id(&layout));
    let package = format!("divax.game.{}", id.to_lowercase());
    let out = layout.workspace.join("android");
    let apk_path = out.join(format!("{package}.apk"));

    if !has("--no-build") {
        let tc = toolchain::find(&paths)
            .ok_or("No Rust toolchain: run DivaX's setup (`divaxctl setup`) first.")?;
        let ndk = ensure_ndk(&paths)?;
        eprintln!("NDK {}", ndk.display());
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
        let jobs = value("--jobs")
            .and_then(|v| v.parse().ok())
            .unwrap_or((cores / 2).max(1));
        progress(0.40, "compiling the game for Android (arm64)");
        let lib = build(&tc, &layout, &ndk, jobs)?;
        progress(0.75, "packing and signing APK");
        let manifest = apk::manifest_xml(&apk::Manifest {
            package: &package,
            label,
            version_code: 1,
            version_name: env!("CARGO_PKG_VERSION"),
            min_sdk: MIN_SDK,
            target_sdk: TARGET_SDK,
            lib_name: "divax",
            icon: Some(apk::ICON),
        });
        let (legacy, foreground) = crate::android_icon::pictures()?;
        let icon = apk::icon_resources(&package, &legacy, &foreground, crate::android_icon::BACKGROUND);
        let key = apk::signing_key(&paths.root.join("android-signing-key.der"))?;
        std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
        apk::write(
            &apk_path,
            &[
                apk::Entry {
                    name: "AndroidManifest.xml",
                    source: apk::Source::Bytes(&manifest),
                    align: 4,
                },
                apk::Entry {
                    name: "lib/arm64-v8a/libdivax.so",
                    source: apk::Source::File(&lib),
                    align: 16384,
                },
            ]
            .into_iter()
            .chain(icon.iter().map(|(name, bytes)| apk::Entry {
                name,
                source: apk::Source::Bytes(bytes),
                // Android 11 and later map `resources.arsc` from the package: stored, aligned.
                align: 4,
            }))
            .collect::<Vec<_>>(),
            &key,
        )
        .map_err(|e| format!("{}: {e}", apk_path.display()))?;
        eprintln!("wrote {}", apk_path.display());
        println!("@apk {}", apk_path.display());
    }
    if has("--no-phone") {
        progress(1.0, "APK built");
        return Ok(());
    }

    let adb = Adb {
        exe: ensure_adb(&paths)?,
        serial: value("--serial"),
    };
    progress(0.85, "checking connected phone");
    let state = adb.run(&["get-state"])?;
    if state.trim() != "device" {
        return Err(format!("The phone is {}: connect it and allow USB debugging.", state.trim()));
    }
    let sdk: u32 = adb
        .shell("getprop ro.build.version.sdk")?
        .trim()
        .parse()
        .unwrap_or(0);
    let abis = adb.shell("getprop ro.product.cpu.abilist")?;
    if sdk < MIN_SDK || !abis.contains("arm64-v8a") {
        return Err(format!(
            "This phone (Android API {sdk}, {}) cannot run it: it needs Android 9 and arm64.",
            abis.trim()
        ));
    }
    progress(0.88, "installing APK on the phone");
    eprintln!("installing on the phone");
    let path = apk_path.display().to_string();
    adb.run(&["install", "-r", "--no-incremental", &path])?;
    if !has("--no-data") {
        progress(0.92, "copying game files to the phone");
        push_game(&adb, &layout, &package, &id)?;
    }
    // A copy already running (one task) would only come to the front.
    adb.shell(&format!("am force-stop {package}"))?;
    adb.shell(&format!("am start -n {package}/android.app.NativeActivity"))?;
    eprintln!("started {package}; its log: adb logcat -s DivaX");
    progress(1.0, "installed on the phone");
    Ok(())
}

/// `divaxctl install --android [--serial <adb serial>] [--jobs N] [--no-build] [--no-data]
/// [--no-phone]`.
pub fn command(args: &[String]) -> ExitCode {
    match install(args) {
        Ok(()) => {
            println!("@done");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            println!("@error {}", error.lines().next().unwrap_or("unknown error"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_standard_vectors() {
        let hex = |s: &[u8]| {
            let mut h = Sha1::new();
            h.update(s);
            h.finish_hex()
        };
        assert_eq!(hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn repository_parser_picks_newest_stable_ndk_and_platform_tools() {
        let xml = r#"
        <sdk:sdk-repository>
          <remotePackage path="ndk;27.2.12479018">
            <channelRef ref="channel-0"/>
            <archives>
              <archive>
                <complete>
                  <size>647000000</size>
                  <checksum type="sha1">1111111111111111111111111111111111111111</checksum>
                  <url>android-ndk-r27c-linux.zip</url>
                </complete>
                <host-os>linux</host-os>
              </archive>
              <archive>
                <complete>
                  <size>650000000</size>
                  <checksum type="sha1">2222222222222222222222222222222222222222</checksum>
                  <url>android-ndk-r27c-darwin.zip</url>
                </complete>
                <host-os>macosx</host-os>
              </archive>
            </archives>
          </remotePackage>
          <remotePackage path="ndk;29.0.13113456">
            <revision><major>29</major><minor>0</minor><micro>13113456</micro><preview>1</preview></revision>
            <channelRef ref="channel-1"/>
            <archives>
              <archive>
                <complete>
                  <checksum type="sha1">3333333333333333333333333333333333333333</checksum>
                  <url>android-ndk-r29-beta1-linux.zip</url>
                </complete>
                <host-os>linux</host-os>
              </archive>
            </archives>
          </remotePackage>
          <remotePackage path="platform-tools">
            <revision><major>35</major><minor>0</minor><micro>2</micro></revision>
            <channelRef ref="channel-0"/>
            <archives>
              <archive>
                <complete>
                  <checksum>4444444444444444444444444444444444444444</checksum>
                  <url>platform-tools_r35.0.2-linux.zip</url>
                </complete>
                <host-os>linux</host-os>
              </archive>
            </archives>
          </remotePackage>
        </sdk:sdk-repository>
        "#;
        let linux_ndk = find_repo_archive(xml, true, "linux").unwrap();
        assert_eq!(linux_ndk.version, (27, 2, 12479018));
        assert_eq!(
            linux_ndk.url,
            "https://dl.google.com/android/repository/android-ndk-r27c-linux.zip"
        );
        let mac_ndk = find_repo_archive(xml, true, "macosx").unwrap();
        assert!(mac_ndk.url.ends_with("android-ndk-r27c-darwin.zip"));
        let pt = find_repo_archive(xml, false, "linux").unwrap();
        assert_eq!(pt.version, (35, 0, 2));
        assert!(pt.url.ends_with("platform-tools_r35.0.2-linux.zip"));
    }
}
