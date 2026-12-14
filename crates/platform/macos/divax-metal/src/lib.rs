//! Draws captured GXM frames ([`divax_engine::stream`]) on the GPU with Metal. Shaders are the game's
//! own, translated by [`divax_engine::msl`]; the result is compared with the software renderer
//! ([`divax_engine::raster`]), whose rules it follows. Draws it cannot do are skipped and reported.

#[cfg(target_os = "macos")]
mod layer;
#[cfg(target_os = "macos")]
mod renderer;
pub use divax_engine::shader_cache;

#[cfg(target_os = "macos")]
pub use divax_engine::Overlay;
#[cfg(target_os = "macos")]
pub use layer::{WindowLayer, on_presented, present_latency, stay_awake};
#[cfg(target_os = "macos")]
pub use renderer::{Outcome, Renderer};
