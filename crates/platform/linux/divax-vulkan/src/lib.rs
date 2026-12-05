//! Draws captured GXM frames ([`divax_gfx::stream`]) on the GPU with Vulkan: the Linux sibling
//! of `divax-metal`, with the same API, so `divax-gpu` can hand either to the game window.
//!
//! Shaders are the game's own, translated to WGSL by [`divax_gfx::wgsl`] and compiled to SPIR-V
//! by naga (`shader.rs`). The device needs Vulkan 1.3 (dynamic rendering and extended dynamic
//! state); everything older uses the software renderer.
//!
//! - `context.rs`: the instance, device and queue, shared by the renderer and the window.
//! - `layer.rs`: the window's surface and swapchain ([`WindowLayer`]).
//! - `renderer.rs`: frames → command buffers ([`Renderer`]).

#[cfg(target_os = "linux")]
mod context;
#[cfg(target_os = "linux")]
mod layer;
#[cfg(target_os = "linux")]
mod renderer;
#[cfg(target_os = "linux")]
mod shader;
pub use divax_gfx::shader_cache;

#[cfg(target_os = "linux")]
pub use layer::{WindowLayer, on_presented, present_latency, stay_awake};
#[cfg(target_os = "linux")]
pub use renderer::{Outcome, Renderer, last_waits};
