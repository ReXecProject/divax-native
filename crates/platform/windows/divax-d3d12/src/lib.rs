//! Direct3D 12 renderer for Windows: draws captured GXM frames on the GPU, as `divax-metal`
//! (macOS) and `divax-vulkan` (Linux) do.
//!
//! - [`hlsl`]: the console's shaders, from the shared WGSL to HLSL (checked on every platform).
//! - `compile`: HLSL to DXBC with `d3dcompiler_47.dll` (Windows).
//! - `context`: the adapter, device, queue and fence (Windows).
//! - `layer`: a window's flip-model swapchain, its frame-latency wait, VSync and tearing
//!   (Windows).
//! - `renderer`: the renderer API the game window uses (Windows).

pub mod hlsl;

#[cfg(windows)]
mod compile;
#[cfg(windows)]
mod context;
#[cfg(windows)]
mod layer;
#[cfg(windows)]
mod renderer;

#[cfg(windows)]
pub use compile::compile;
#[cfg(windows)]
pub use context::adapter_info;
#[cfg(windows)]
pub use layer::{WindowLayer, on_presented, present_latency, stay_awake};
#[cfg(windows)]
pub use renderer::{Outcome, Renderer, last_waits};
