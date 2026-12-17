//! Draws captured GXM frames ([`divax_engine::stream`]) on the GPU with Metal. Shaders are the game's
//! own, translated by [`divax_engine::msl`]; the result is compared with the software renderer
//! ([`divax_engine::raster`]), whose rules it follows. Draws it cannot do are skipped and reported.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod fast;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod layer;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod renderer;
pub use divax_engine::shader_cache;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use divax_engine::Overlay;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use layer::{WindowLayer, on_presented, present_latency, set_present_paused, stay_awake};
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use renderer::{Outcome, Renderer, last_waits};
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub type WarmRenderer<'a> = &'a mut Renderer;
