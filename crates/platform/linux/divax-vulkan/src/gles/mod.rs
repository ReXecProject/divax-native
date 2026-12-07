//! OpenGL ES 3.0 fallback renderer for Android: used automatically when Vulkan is unavailable
//! (or when `DIVAX_GLES=1` is set on Android).

#[cfg(target_os = "android")]
pub mod ffi;
#[cfg(target_os = "android")]
pub mod renderer;
pub mod shader;

#[cfg(target_os = "android")]
pub use renderer::{RendererGles, WindowLayerGles, probe};
