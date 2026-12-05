//! The renderer API the game window uses, as `divax-vulkan`'s and `divax-metal`'s.
//!
//! Its draw path is written and measured on a Windows machine. Until then [`Renderer::new`]
//! says so and the window draws with the software renderer, as it always has on Windows; the
//! pieces under it are in place and checked here: the device ([`crate::context`]), the
//! swapchain ([`crate::layer`]), the shaders ([`crate::hlsl`] and [`crate::compile`], every
//! cached shader through `divaxctl gpu-check`).
//!
//! The plan, the same design as the other two backends:
//! - Root signature: one table of SRVs `t0`–`t39` (vertex streams and uniform blocks as raw
//!   buffers, then textures), the sampler heap table (`s0`, space 1) and the sampler-index buffer
//!   (`t0`, space 2), as [`crate::hlsl`] lays them out.
//! - Pipeline state objects per variant (programs, blend, depth, surface format), kept in an
//!   `ID3D12PipelineLibrary` in the shader cache.
//! - Per frame, an upload arena (three frames in flight) for copied frame data, or with
//!   `ID3D12Device3::OpenExistingHeapFromAddress` the game's memory itself as placed buffers
//!   (zero copy, as Metal's no-copy buffer) — measured before it is the default, as on Vulkan.
//! - A fence value per frame tells the frame pacer the moment a frame is done.

use divax_gfx::raster::Store;
use divax_gfx::stream::Frame;
use std::collections::BTreeMap;
use std::convert::Infallible;

use crate::layer::WindowLayer;

#[derive(Default)]
pub struct Outcome {
    pub notes: BTreeMap<String, usize>,
    pub draws: usize,
    pub compiled: usize,
}

/// Called with a frame's index once the GPU is done with it.
pub type Completed = fn(u64);

/// No value exists until the draw path does: every method below is unreachable, and the types
/// keep the window's code compiling on Windows.
pub struct Renderer {
    never: Infallible,
}

/// The last frame's waits in ms (for the GPU, for the swapchain).
pub fn last_waits() -> (f32, f32) {
    (0.0, 0.0)
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        crate::context::get()?;
        Err("the Direct3D 12 draw path is not written yet".into())
    }
    pub fn can_read_guest(&self) -> bool {
        match self.never {}
    }
    pub fn set_guest(
        &mut self,
        _base: *mut u8,
        _size: usize,
        _version: fn(u32, u32, u64) -> u64,
    ) -> Result<(), String> {
        match self.never {}
    }
    pub fn has_guest(&self) -> bool {
        match self.never {}
    }
    pub fn gpu_seconds(&self) -> Option<f32> {
        match self.never {}
    }
    pub fn on_completed(&mut self, _f: Completed) {
        match self.never {}
    }
    pub fn set_low_end(&mut self, _low_end: bool) {
        match self.never {}
    }
    pub fn scale(&self) -> u32 {
        match self.never {}
    }
    pub fn set_scale(&mut self, _scale: u32) {
        match self.never {}
    }
    pub fn device_name(&self) -> String {
        match self.never {}
    }
    pub fn set_shader_cache(&mut self, _dir: &std::path::Path) {
        match self.never {}
    }
    pub fn warm(&mut self, _seed: &str, _progress: impl FnMut(usize, usize)) -> usize {
        match self.never {}
    }
    pub fn render(&mut self, _frame: &Frame, _store: &dyn Store) -> Outcome {
        match self.never {}
    }
    pub fn render_and_present(
        &mut self,
        _frame: &Frame,
        _store: &dyn Store,
        _display_address: u32,
        _layer: &mut WindowLayer,
    ) -> (Outcome, Result<(), String>) {
        match self.never {}
    }
    pub fn present(&mut self, _address: u32, _layer: &mut WindowLayer) -> Result<(), String> {
        match self.never {}
    }
    pub fn surfaces(&self) -> Vec<u32> {
        match self.never {}
    }
    pub fn read(&mut self, _address: u32) -> Result<(u32, u32, Vec<u8>), String> {
        match self.never {}
    }
    pub fn finish(&mut self) {
        match self.never {}
    }
    pub fn forget_surfaces(&mut self) {
        match self.never {}
    }
}
