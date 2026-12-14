//! Direct3D 12 (with automatic Direct3D 11 fallback) renderer for Windows: draws captured GXM
//! frames on the GPU, as `divax-metal` (macOS) and `divax-vulkan` (Linux / Android) do.
//!
//! - [`hlsl`]: the console's shaders, from the shared WGSL to HLSL SM 5.1 (D3D12) and SM 5.0
//!   (D3D11), checked on every platform.
//! - `compile`: HLSL to DXBC with `d3dcompiler_47.dll` (Windows).
//! - `context` / `layer` / `renderer`: Direct3D 12 backend (Windows).
//! - `d3d11`: Direct3D 11 fallback backend when Direct3D 12 is unavailable or `DIVAX_D3D=11` is
//!   set (Windows).

pub mod hlsl;

#[cfg(windows)]
mod compile;
#[cfg(windows)]
mod context;
#[cfg(all(windows, not(target_vendor = "uwp")))]
mod d3d11;
#[cfg(windows)]
mod layer;
#[cfg(windows)]
mod renderer;

#[cfg(windows)]
pub use compile::compile;
#[cfg(windows)]
pub use context::adapter_info;
#[cfg(windows)]
pub use context::reset as reset_context;
#[cfg(all(windows, not(target_vendor = "uwp")))]
pub use d3d11::adapter_info as adapter_info_d3d11;
#[cfg(windows)]
pub use layer::{on_presented, present_latency, stay_awake};
#[cfg(windows)]
pub use renderer::{Completed, Outcome, last_waits};

/// Pure Direct3D 12 on Xbox One UWP: no Direct3D 11 fallback, no `d3d11.dll` import, zero branch
/// dispatch.
#[cfg(all(windows, target_vendor = "uwp"))]
mod dispatch {
    use crate::{layer, renderer};
    use divax_engine::raster::Store;
    use divax_engine::stream::Frame;
    use raw_window_handle::HasWindowHandle;
    use std::path::Path;

    pub fn api_name() -> &'static str {
        "Direct3D 12"
    }

    pub struct WindowLayer(layer::WindowLayer);

    impl WindowLayer {
        /// # Safety
        /// `window` must outlive the layer.
        pub unsafe fn attach(window: &impl HasWindowHandle) -> Result<Self, String> {
            // SAFETY: caller upholds window lifetime.
            unsafe { layer::WindowLayer::attach(window) }.map(Self)
        }

        pub fn resize(&self, width: u32, height: u32) {
            self.0.resize(width, height);
        }

        pub fn set_scale_factor(&self, scale: f64) {
            self.0.set_scale_factor(scale);
        }

        pub fn set_vsync(&self, on: bool) {
            self.0.set_vsync(on);
        }

        pub fn reset_swapchain(&mut self) {
            self.0.reset_swapchain();
        }
    }

    pub struct Renderer(Box<renderer::Renderer>);

    impl Renderer {
        pub fn new() -> Result<Self, String> {
            renderer::Renderer::new().map(Box::new).map(Self)
        }

        pub fn api_name(&self) -> &'static str {
            "Direct3D 12"
        }

        pub fn can_read_guest(&self) -> bool {
            self.0.can_read_guest()
        }

        pub fn set_guest(
            &mut self,
            base: *mut u8,
            size: usize,
            version: fn(u32, u32, u64) -> u64,
        ) -> Result<(), String> {
            self.0.set_guest(base, size, version)
        }

        pub fn has_guest(&self) -> bool {
            self.0.has_guest()
        }

        pub fn gpu_seconds(&self) -> Option<f32> {
            self.0.gpu_seconds()
        }

        pub fn on_completed(&mut self, f: renderer::Completed) {
            self.0.on_completed(f);
        }

        pub fn scale(&self) -> u32 {
            self.0.scale()
        }

        pub fn scale_q(&self) -> u32 {
            self.0.scale_q()
        }

        pub fn set_scale(&mut self, scale: u32) {
            self.0.set_scale(scale);
        }

        pub fn set_scale_q(&mut self, scale_q: u32) {
            self.0.set_scale_q(scale_q);
        }

        pub fn device_name(&self) -> String {
            self.0.device_name()
        }

        pub fn set_shader_cache(&mut self, dir: &Path) {
            self.0.set_shader_cache(dir);
        }

        pub fn warm(&mut self, seed: &str, progress: impl FnMut(usize, usize)) -> usize {
            self.0.warm(seed, progress)
        }

        pub fn warm_with(&mut self, seed: &str, mut progress: impl FnMut(&mut Self, usize, usize)) -> usize {
            let mut counts = Vec::new();
            let n = self.0.warm(seed, |done, all| counts.push((done, all)));
            for (done, all) in counts {
                progress(self, done, all);
            }
            n
        }

        pub fn render(&mut self, frame: &Frame, store: &dyn Store) -> renderer::Outcome {
            self.0.render(frame, store)
        }

        pub fn render_and_present(
            &mut self,
            frame: &Frame,
            store: &dyn Store,
            display_address: u32,
            layer: &mut WindowLayer,
        ) -> (renderer::Outcome, Result<(), String>) {
            self.0.render_and_present(frame, store, display_address, &mut layer.0)
        }

        pub fn surfaces(&self) -> Vec<u32> {
            self.0.surfaces()
        }

        pub fn read(&mut self, address: u32) -> Result<(u32, u32, Vec<u8>), String> {
            self.0.read(address)
        }

        pub fn present(&mut self, address: u32, layer: &mut WindowLayer) -> Result<(), String> {
            self.0.present(address, &mut layer.0)
        }

        pub fn finish(&mut self) {
            self.0.finish();
        }

        pub fn forget_surfaces(&mut self) {
            self.0.forget_surfaces();
        }

        pub fn set_overlay(&mut self, overlay: Option<std::sync::Arc<divax_engine::Overlay>>) {
            self.0.set_overlay(overlay);
        }

        pub fn max_units() -> u32 {
            renderer::Renderer::max_units()
        }
    }
}

#[cfg(all(windows, not(target_vendor = "uwp")))]
mod dispatch {
    use crate::{context, d3d11, layer, renderer};
    use divax_engine::raster::Store;
    use divax_engine::stream::Frame;
    use raw_window_handle::HasWindowHandle;
    use std::path::Path;
    use std::sync::OnceLock;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BackendKind {
        D3d12,
        D3d11,
    }

    static CHOSEN: OnceLock<Result<BackendKind, String>> = OnceLock::new();

    /// Pick Direct3D 12 when available (unless `DIVAX_D3D=11`), else fall back to Direct3D 11.
    fn choose() -> Result<BackendKind, String> {
        CHOSEN
            .get_or_init(|| {
                let forced = std::env::var("DIVAX_D3D").ok();
                if forced.as_deref() == Some("11") {
                    d3d11::get()?;
                    eprintln!("[d3d] using Direct3D 11 (DIVAX_D3D=11)");
                    return Ok(BackendKind::D3d11);
                }
                match context::get() {
                    Ok(_) => Ok(BackendKind::D3d12),
                    Err(e12) => {
                        if forced.as_deref() == Some("12") {
                            return Err(e12);
                        }
                        match d3d11::get() {
                            Ok(cx11) => {
                                eprintln!(
                                    "[d3d] Direct3D 12 unavailable ({e12}); falling back to Direct3D 11 ({})",
                                    cx11.name
                                );
                                Ok(BackendKind::D3d11)
                            }
                            Err(e11) => Err(format!("Direct3D 12 ({e12}); Direct3D 11 ({e11})")),
                        }
                    }
                }
            })
            .clone()
    }

    /// Name of the active Direct3D API (`"Direct3D 12"` or `"Direct3D 11"`).
    pub fn api_name() -> &'static str {
        match choose() {
            Ok(BackendKind::D3d11) => "Direct3D 11",
            _ => "Direct3D 12",
        }
    }

    /// Window swapchain layer for whichever Direct3D backend is active.
    pub enum WindowLayer {
        D3d12(layer::WindowLayer),
        D3d11(d3d11::WindowLayer11),
    }

    impl WindowLayer {
        /// # Safety
        /// `window` must outlive the layer.
        pub unsafe fn attach(window: &impl HasWindowHandle) -> Result<Self, String> {
            match choose()? {
                // SAFETY: caller upholds window lifetime.
                BackendKind::D3d12 => unsafe { layer::WindowLayer::attach(window) }.map(Self::D3d12),
                // SAFETY: caller upholds window lifetime.
                BackendKind::D3d11 => unsafe { d3d11::WindowLayer11::attach(window) }.map(Self::D3d11),
            }
        }

        pub fn resize(&self, width: u32, height: u32) {
            match self {
                Self::D3d12(l) => l.resize(width, height),
                Self::D3d11(l) => l.resize(width, height),
            }
        }

        pub fn set_scale_factor(&self, _scale: f64) {}

        pub fn set_vsync(&self, on: bool) {
            match self {
                Self::D3d12(l) => l.set_vsync(on),
                Self::D3d11(l) => l.set_vsync(on),
            }
        }

        pub fn reset_swapchain(&mut self) {
            match self {
                Self::D3d12(l) => l.reset_swapchain(),
                Self::D3d11(l) => l.reset_swapchain(),
            }
        }
    }

    /// GPU renderer: Direct3D 12 by default, automatically falling back to Direct3D 11.
    pub enum Renderer {
        D3d12(Box<renderer::Renderer>),
        D3d11(Box<d3d11::Renderer11>),
    }

    impl Renderer {
        pub fn new() -> Result<Self, String> {
            match choose()? {
                BackendKind::D3d12 => renderer::Renderer::new().map(Box::new).map(Self::D3d12),
                BackendKind::D3d11 => d3d11::Renderer11::new().map(Box::new).map(Self::D3d11),
            }
        }

        pub fn api_name(&self) -> &'static str {
            match self {
                Self::D3d12(_) => "Direct3D 12",
                Self::D3d11(_) => "Direct3D 11",
            }
        }

        pub fn can_read_guest(&self) -> bool {
            match self {
                Self::D3d12(r) => r.can_read_guest(),
                Self::D3d11(r) => r.can_read_guest(),
            }
        }

        pub fn set_guest(
            &mut self,
            base: *mut u8,
            size: usize,
            version: fn(u32, u32, u64) -> u64,
        ) -> Result<(), String> {
            match self {
                Self::D3d12(r) => r.set_guest(base, size, version),
                Self::D3d11(r) => r.set_guest(base, size, version),
            }
        }

        pub fn has_guest(&self) -> bool {
            match self {
                Self::D3d12(r) => r.has_guest(),
                Self::D3d11(r) => r.has_guest(),
            }
        }

        pub fn gpu_seconds(&self) -> Option<f32> {
            match self {
                Self::D3d12(r) => r.gpu_seconds(),
                Self::D3d11(r) => r.gpu_seconds(),
            }
        }

        pub fn on_completed(&mut self, f: renderer::Completed) {
            match self {
                Self::D3d12(r) => r.on_completed(f),
                Self::D3d11(r) => r.on_completed(f),
            }
        }

        pub fn scale(&self) -> u32 {
            match self {
                Self::D3d12(r) => r.scale(),
                Self::D3d11(r) => r.scale(),
            }
        }

        pub fn scale_q(&self) -> u32 {
            match self {
                Self::D3d12(r) => r.scale_q(),
                Self::D3d11(r) => r.scale_q(),
            }
        }

        pub fn set_scale(&mut self, scale: u32) {
            match self {
                Self::D3d12(r) => r.set_scale(scale),
                Self::D3d11(r) => r.set_scale(scale),
            }
        }

        pub fn set_scale_q(&mut self, scale_q: u32) {
            match self {
                Self::D3d12(r) => r.set_scale_q(scale_q),
                Self::D3d11(r) => r.set_scale_q(scale_q),
            }
        }

        pub fn device_name(&self) -> String {
            match self {
                Self::D3d12(r) => r.device_name(),
                Self::D3d11(r) => r.device_name(),
            }
        }

        pub fn set_shader_cache(&mut self, dir: &Path) {
            match self {
                Self::D3d12(r) => r.set_shader_cache(dir),
                Self::D3d11(r) => r.set_shader_cache(dir),
            }
        }

        pub fn warm(&mut self, seed: &str, progress: impl FnMut(usize, usize)) -> usize {
            match self {
                Self::D3d12(r) => r.warm(seed, progress),
                Self::D3d11(r) => r.warm(seed, progress),
            }
        }

        pub fn warm_with(&mut self, seed: &str, mut progress: impl FnMut(&mut Self, usize, usize)) -> usize {
            match self {
                Self::D3d12(_) => {
                    // Warm without nested borrow conflicts by using the non-borrowing hook.
                    let Self::D3d12(r) = self else { unreachable!() };
                    let mut counts = Vec::new();
                    let n = r.warm(seed, |done, all| counts.push((done, all)));
                    for (done, all) in counts {
                        progress(self, done, all);
                    }
                    n
                }
                Self::D3d11(_) => {
                    let Self::D3d11(r) = self else { unreachable!() };
                    let mut counts = Vec::new();
                    let n = r.warm(seed, |done, all| counts.push((done, all)));
                    for (done, all) in counts {
                        progress(self, done, all);
                    }
                    n
                }
            }
        }

        pub fn render(&mut self, frame: &Frame, store: &dyn Store) -> renderer::Outcome {
            match self {
                Self::D3d12(r) => r.render(frame, store),
                Self::D3d11(r) => r.render(frame, store),
            }
        }

        pub fn render_and_present(
            &mut self,
            frame: &Frame,
            store: &dyn Store,
            display_address: u32,
            layer: &mut WindowLayer,
        ) -> (renderer::Outcome, Result<(), String>) {
            match (self, layer) {
                (Self::D3d12(r), WindowLayer::D3d12(l)) => {
                    r.render_and_present(frame, store, display_address, l)
                }
                (Self::D3d11(r), WindowLayer::D3d11(l)) => {
                    r.render_and_present(frame, store, display_address, l)
                }
                _ => (
                    renderer::Outcome::default(),
                    Err("window layer does not match Direct3D backend".into()),
                ),
            }
        }

        pub fn surfaces(&self) -> Vec<u32> {
            match self {
                Self::D3d12(r) => r.surfaces(),
                Self::D3d11(r) => r.surfaces(),
            }
        }

        pub fn read(&mut self, address: u32) -> Result<(u32, u32, Vec<u8>), String> {
            match self {
                Self::D3d12(r) => r.read(address),
                Self::D3d11(r) => r.read(address),
            }
        }

        pub fn present(&mut self, address: u32, layer: &mut WindowLayer) -> Result<(), String> {
            match (self, layer) {
                (Self::D3d12(r), WindowLayer::D3d12(l)) => r.present(address, l),
                (Self::D3d11(r), WindowLayer::D3d11(l)) => r.present(address, l),
                _ => Err("window layer does not match Direct3D backend".into()),
            }
        }

        pub fn finish(&mut self) {
            match self {
                Self::D3d12(r) => r.finish(),
                Self::D3d11(r) => r.finish(),
            }
        }

        pub fn forget_surfaces(&mut self) {
            match self {
                Self::D3d12(r) => r.forget_surfaces(),
                Self::D3d11(r) => r.forget_surfaces(),
            }
        }

        pub fn set_overlay(&mut self, overlay: Option<std::sync::Arc<divax_engine::Overlay>>) {
            match self {
                Self::D3d12(r) => r.set_overlay(overlay),
                Self::D3d11(r) => r.set_overlay(overlay),
            }
        }

        pub fn max_units() -> u32 {
            renderer::Renderer::max_units()
        }
    }
}

#[cfg(windows)]
pub use dispatch::{Renderer, WindowLayer, api_name};
