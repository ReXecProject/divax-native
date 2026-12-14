//! `divaxctl install --android`: pack an installed game into a signed APK.
//!
//! Everything Android-specific about packaging lives here (the APK writer in
//! [`apk`], the adaptive icon in `android_icon`, the build in `android_install`),
//! so the shared installer in `divax-cli` carries no Android code.

pub mod apk;
mod android_icon;
mod android_install;

/// `install --android`: build the installed game as a signed arm64 APK.
pub fn command(args: &[String]) -> std::process::ExitCode {
    android_install::command(args)
}
