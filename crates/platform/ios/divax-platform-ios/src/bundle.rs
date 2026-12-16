use std::path::Path;

pub fn place_macos_app(
    _app: &Path,
    _bin_dir: &Path,
    _built: &Path,
    _version: &str,
) -> Result<(), String> {
    Err("macOS bundle helper unavailable on iOS".into())
}
