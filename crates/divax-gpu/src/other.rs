//! Systems with no GPU backend: [`Renderer::new`] fails, so the window falls back to the
//! software renderer.

use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Outcome {
    pub notes: BTreeMap<String, usize>,
    pub draws: usize,
    pub compiled: usize,
}

pub struct WindowLayer;

impl WindowLayer {
    /// # Safety
    /// Nothing is kept; never fails unsafely.
    pub unsafe fn attach(_window: &(impl HasWindowHandle + HasDisplayHandle)) -> Result<Self, String> {
        Err("no GPU renderer on this platform yet".into())
    }
    pub fn resize(&self, _width: u32, _height: u32) {}
    pub fn set_scale_factor(&self, _scale: f64) {}
    pub fn set_vsync(&self, _on: bool) {}
}

pub struct Renderer;

impl Renderer {
    pub fn new() -> Result<Self, String> {
        Err("no GPU renderer on this platform yet".into())
    }
    pub fn set_overlay(&mut self, _overlay: Option<std::sync::Arc<divax_engine::Overlay>>) {}
}

pub fn on_presented(_f: fn(f64)) {}

pub fn present_latency() -> Option<f64> {
    None
}

pub fn stay_awake() {}
