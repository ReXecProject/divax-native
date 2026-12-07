//! Draws captured GXM frames ([`divax_gfx::stream`]) on the GPU with Metal. Shaders are the game's
//! own, translated by [`divax_gfx::msl`]; the result is compared with the software renderer
//! ([`divax_gfx::raster`]), whose rules it follows. Draws it cannot do are skipped and reported.

#[cfg(target_os = "macos")]
mod layer;
#[cfg(target_os = "macos")]
mod renderer;
pub use divax_gfx::shader_cache;

#[cfg(target_os = "macos")]
pub use layer::{WindowLayer, on_presented, present_latency, stay_awake};
#[cfg(target_os = "macos")]
pub use renderer::{Outcome, Renderer};
