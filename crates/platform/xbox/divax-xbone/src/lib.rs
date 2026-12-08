//! Xbox One UWP (`xbone`) architecture module for DivaX Native.
//!
//! Targets pure Xbox One hardware (AMD Jaguar `btver2` x86-64 CPU, pure Direct3D 12 GPU,
//! 1080p @ 60 FPS TV output) inside a signed UWP `.msix` package for Xbox Dev Mode.
//!
//! - [`bindings`]: dedicated Xbox One controller binding profile (`LT`/`RT` -> Star/Double Star, `B` -> Circle).
//! - [`manifest`]: generates the Xbox One UWP `AppxManifest.xml`.
//! - [`icons`]: generates all MSIX tile, store, and splash PNG assets from the project logo.
//! - `core_app` (UWP only): WinRT `CoreApplication` / `CoreWindow` lifecycle, edge-to-edge 1080p
//!   TV bounds (`ApplicationViewBoundsMode::UseCoreWindow`), `DisplayRequest`, `RawWindowHandle::WinRt`,
//!   and `InstalledLocation` / `LocalFolder` discovery.
//! - `log` (UWP only): panic and diagnostic output to `LocalFolder\Logs\xbone.log` and
//!   `OutputDebugStringW`.

pub mod bindings;
pub mod icons;
pub mod manifest;

#[cfg(target_vendor = "uwp")]
pub mod core_app;
#[cfg(target_vendor = "uwp")]
pub mod log;

/// Rust target triple for Xbox One UWP builds.
pub const TARGET_TRIPLE: &str = "x86_64-uwp-windows-msvc";

/// LLVM target CPU matching Xbox One's AMD Jaguar (SSE4.2, AVX, F16C, BMI1, LZCNT, MOVBE, AES;
/// excludes AVX2 / FMA / BMI2 which are unsupported on Xbox One).
pub const TARGET_CPU: &str = "btver2";

/// Explicit LLVM CPU target features for Xbox One AMD Jaguar (`btver2`).
pub const TARGET_FEATURES: &str = "+sse4.2,+avx,+f16c,+bmi1,+lzcnt,+movbe,+popcnt,-avx2,-fma";

/// Worker thread budget for parallel shader/asset compilation on Xbox One (two 4-core Jaguar
/// clusters with 6 cores available to UWP titles).
pub const WORKER_THREADS: usize = 4;

/// Target TV output width in physical pixels (1080p).
pub const TARGET_WIDTH: u32 = 1920;

/// Target TV output height in physical pixels (1080p).
pub const TARGET_HEIGHT: u32 = 1080;

/// Default internal Vita render scale on Xbox One: 2× (`1920 × 1088`), pixel-matched to 1080p.
pub const TARGET_SCALE: u32 = 2;

/// Target frame rate on Xbox One TV output (60 Hz VSync).
pub const TARGET_FPS: u32 = 60;

/// Default package publisher subject (must match the self-signed MSIX code-signing certificate).
pub const DEFAULT_PUBLISHER: &str = "CN=DivaX Native";

/// Package display name shown on Xbox Home / Dev Home.
pub const DISPLAY_NAME: &str = "DivaX Native";

/// Executable file name placed in the MSIX root.
pub const EXECUTABLE_NAME: &str = "divax.exe";

/// Background hex color used for Xbox One tiles and splash screen (matches DivaX dark theme).
pub const THEME_BG_HEX: &str = "#0E0F13";
