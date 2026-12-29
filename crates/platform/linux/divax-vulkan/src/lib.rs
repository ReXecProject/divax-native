//! Draws captured GXM frames ([`divax_engine::stream`]) on the GPU with Vulkan (Linux,
//! Windows, and macOS via KosmicKrisp).
//!
//! Shaders are the game's own, translated to WGSL by [`divax_engine::wgsl`] and compiled to SPIR-V
//! by naga.

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod context;

pub use context::video_decode_supported;
pub use context::{Context as VulkanContext, adapter_name, shared as vulkan_context};
mod fast;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod heap;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod layer;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod renderer;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod shader;
pub use divax_engine::shader_cache;

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub use layer::{on_presented, present_latency, stay_awake};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub use renderer::{Outcome, Overlay, frame_stats, last_waits};

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub use layer::WindowLayer;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub use renderer::Renderer;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub fn api_name() -> &'static str {
    "Vulkan"
}
