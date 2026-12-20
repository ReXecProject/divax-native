//! Draws captured GXM frames ([`divax_engine::stream`]) on the GPU with Vulkan (Linux and
//! Android), with automatic OpenGL ES 3.0 fallback on Android when Vulkan is unavailable (or
//! `DIVAX_GLES=1` is set).
//!
//! Shaders are the game's own, translated to WGSL by [`divax_engine::wgsl`] and compiled to SPIR-V
//! (Vulkan) or GLSL ES 3.00 (OpenGL ES 3.0) by naga.

#[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
mod context;

pub use context::video_decode_supported;
pub use context::{Context as VulkanContext, adapter_name, shared as vulkan_context};
mod fast;
#[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
mod heap;
#[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
pub mod gles;
#[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
mod layer;
#[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
mod renderer;
#[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
mod shader;
pub use divax_engine::shader_cache;

#[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
pub use layer::{on_presented, present_latency, stay_awake};
#[cfg(any(target_os = "linux", target_os = "android", windows, target_os = "macos"))]
pub use renderer::{Outcome, Overlay, frame_stats, last_waits};

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub use layer::WindowLayer;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub use renderer::Renderer;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub fn api_name() -> &'static str {
    "Vulkan"
}

#[cfg(target_os = "android")]
mod dispatch {
    use crate::{context, gles, layer, renderer};
    use divax_engine::raster::Store;
    use divax_engine::stream::Frame;
    use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
    use std::path::Path;
    use std::sync::{Arc, OnceLock};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BackendKind {
        Vulkan,
        Gles,
    }

    static CHOSEN: OnceLock<Result<BackendKind, String>> = OnceLock::new();

    /// Pick Vulkan when available (unless `DIVAX_GLES=1`), else fall back to OpenGL ES 3.0.
    fn choose() -> Result<BackendKind, String> {
        CHOSEN
            .get_or_init(|| {
                if std::env::var_os("DIVAX_GLES").is_some_and(|v| v != "0") {
                    gles::probe()?;
                    eprintln!("[gpu] using OpenGL ES 3.0 (DIVAX_GLES=1)");
                    return Ok(BackendKind::Gles);
                }
                match context::get() {
                    Ok(_) => Ok(BackendKind::Vulkan),
                    Err(evk) => {
                        if std::env::var_os("DIVAX_VULKAN").is_some_and(|v| v != "0") {
                            return Err(evk);
                        }
                        match gles::probe() {
                            Ok(_) => {
                                eprintln!(
                                    "[gpu] Vulkan unavailable ({evk}); falling back to OpenGL ES 3.0"
                                );
                                Ok(BackendKind::Gles)
                            }
                            Err(egles) => Err(format!("Vulkan ({evk}); OpenGL ES 3.0 ({egles})")),
                        }
                    }
                }
            })
            .clone()
    }

    pub fn api_name() -> &'static str {
        match choose() {
            Ok(BackendKind::Gles) => "OpenGL ES 3.0",
            _ => "Vulkan",
        }
    }

    pub enum WarmRenderer<'a> {
        Vulkan(&'a mut renderer::Renderer),
        Gles(&'a mut gles::RendererGles),
    }

    impl WarmRenderer<'_> {
        pub fn finish(&mut self) {
            match self {
                Self::Vulkan(r) => r.finish(),
                Self::Gles(r) => r.finish(),
            }
        }

        pub fn present_picture(
            &mut self,
            layer: &mut WindowLayer,
            draw: impl FnOnce(u32, u32) -> Vec<u8>,
        ) -> Result<(), String> {
            match (self, layer) {
                (Self::Vulkan(r), WindowLayer::Vulkan(l)) => r.present_picture(l, draw),
                (Self::Gles(r), WindowLayer::Gles(l)) => r.present_picture(l, draw),
                _ => Err("window layer does not match GPU backend".into()),
            }
        }
    }

    pub enum WindowLayer {
        Vulkan(layer::WindowLayer),
        Gles(gles::WindowLayerGles),
    }

    impl WindowLayer {
        /// # Safety
        /// `window` must outlive the layer.
        pub unsafe fn attach(window: &(impl HasWindowHandle + HasDisplayHandle)) -> Result<Self, String> {
            match choose()? {
                // SAFETY: caller upholds window lifetime.
                BackendKind::Vulkan => unsafe { layer::WindowLayer::attach(window) }.map(Self::Vulkan),
                // SAFETY: caller upholds window lifetime.
                BackendKind::Gles => unsafe { gles::WindowLayerGles::attach(window) }.map(Self::Gles),
            }
        }

        pub fn resize(&self, width: u32, height: u32) {
            match self {
                Self::Vulkan(l) => l.resize(width, height),
                Self::Gles(l) => l.resize(width, height),
            }
        }

        pub fn set_scale_factor(&self, _scale: f64) {}

        pub fn set_vsync(&self, on: bool) {
            match self {
                Self::Vulkan(l) => l.set_vsync(on),
                Self::Gles(l) => l.set_vsync(on),
            }
        }
    }

    pub enum Renderer {
        Vulkan(Box<renderer::Renderer>),
        Gles(Box<gles::RendererGles>),
    }

    impl Renderer {
        pub fn new() -> Result<Self, String> {
            match choose()? {
                BackendKind::Vulkan => renderer::Renderer::new().map(Box::new).map(Self::Vulkan),
                BackendKind::Gles => gles::RendererGles::new().map(Box::new).map(Self::Gles),
            }
        }

        pub fn can_read_guest(&self) -> bool {
            match self {
                Self::Vulkan(r) => r.can_read_guest(),
                Self::Gles(r) => r.can_read_guest(),
            }
        }

        pub fn set_guest(
            &mut self,
            base: *mut u8,
            size: usize,
            version: fn(u32, u32, u64) -> u64,
        ) -> Result<(), String> {
            match self {
                Self::Vulkan(r) => r.set_guest(base, size, version),
                Self::Gles(r) => r.set_guest(base, size, version),
            }
        }

        pub fn has_guest(&self) -> bool {
            match self {
                Self::Vulkan(r) => r.has_guest(),
                Self::Gles(r) => r.has_guest(),
            }
        }

        pub fn gpu_seconds(&self) -> Option<f32> {
            match self {
                Self::Vulkan(r) => r.gpu_seconds(),
                Self::Gles(r) => r.gpu_seconds(),
            }
        }

        pub fn on_completed(&mut self, f: renderer::Completed) {
            match self {
                Self::Vulkan(r) => r.on_completed(f),
                Self::Gles(r) => r.on_completed(f),
            }
        }

        pub fn scale(&self) -> u32 {
            match self {
                Self::Vulkan(r) => r.scale(),
                Self::Gles(r) => r.scale(),
            }
        }

        pub fn scale_q(&self) -> u32 {
            match self {
                Self::Vulkan(r) => r.scale_q(),
                Self::Gles(r) => r.scale_q(),
            }
        }

        pub fn set_scale(&mut self, scale: u32) {
            match self {
                Self::Vulkan(r) => r.set_scale(scale),
                Self::Gles(r) => r.set_scale(scale),
            }
        }

        pub fn set_scale_q(&mut self, scale_q: u32) {
            match self {
                Self::Vulkan(r) => r.set_scale_q(scale_q),
                Self::Gles(r) => r.set_scale_q(scale_q),
            }
        }

        pub fn device_name(&self) -> String {
            match self {
                Self::Vulkan(r) => r.device_name(),
                Self::Gles(r) => r.device_name(),
            }
        }

        pub fn set_shader_cache(&mut self, dir: &Path) {
            match self {
                Self::Vulkan(r) => r.set_shader_cache(dir),
                Self::Gles(r) => r.set_shader_cache(dir),
            }
        }

        pub fn warm(&mut self, seed: &str, progress: impl FnMut(usize, usize)) -> usize {
            match self {
                Self::Vulkan(r) => r.warm(seed, progress),
                Self::Gles(r) => r.warm(seed, progress),
            }
        }

        pub fn warm_with(
            &mut self,
            seed: &str,
            mut progress: impl FnMut(&mut WarmRenderer<'_>, usize, usize),
        ) -> usize {
            match self {
                Self::Vulkan(r) => r.warm_with(seed, |inner, done, all| {
                    let mut w = WarmRenderer::Vulkan(inner);
                    progress(&mut w, done, all);
                }),
                Self::Gles(r) => r.warm_with(seed, |inner, done, all| {
                    let mut w = WarmRenderer::Gles(inner);
                    progress(&mut w, done, all);
                }),
            }
        }

        pub fn render(&mut self, frame: &Frame, store: &dyn Store) -> renderer::Outcome {
            match self {
                Self::Vulkan(r) => r.render(frame, store),
                Self::Gles(r) => r.render(frame, store),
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
                (Self::Vulkan(r), WindowLayer::Vulkan(l)) => {
                    r.render_and_present(frame, store, display_address, l)
                }
                (Self::Gles(r), WindowLayer::Gles(l)) => {
                    r.render_and_present(frame, store, display_address, l)
                }
                _ => (
                    renderer::Outcome::default(),
                    Err("window layer does not match GPU backend".into()),
                ),
            }
        }

        pub fn surfaces(&self) -> Vec<u32> {
            match self {
                Self::Vulkan(r) => r.surfaces(),
                Self::Gles(r) => r.surfaces(),
            }
        }

        pub fn read(&mut self, address: u32) -> Result<(u32, u32, Vec<u8>), String> {
            match self {
                Self::Vulkan(r) => r.read(address),
                Self::Gles(r) => r.read(address),
            }
        }

        pub fn set_overlay(&mut self, overlay: Option<Arc<renderer::Overlay>>) {
            match self {
                Self::Vulkan(r) => r.set_overlay(overlay),
                Self::Gles(r) => r.set_overlay(overlay),
            }
        }

        pub fn present(&mut self, address: u32, layer: &mut WindowLayer) -> Result<(), String> {
            match (self, layer) {
                (Self::Vulkan(r), WindowLayer::Vulkan(l)) => r.present(address, l),
                (Self::Gles(r), WindowLayer::Gles(l)) => r.present(address, l),
                _ => Err("window layer does not match GPU backend".into()),
            }
        }

        pub fn present_picture(
            &mut self,
            layer: &mut WindowLayer,
            draw: impl FnOnce(u32, u32) -> Vec<u8>,
        ) -> Result<(), String> {
            match (self, layer) {
                (Self::Vulkan(r), WindowLayer::Vulkan(l)) => r.present_picture(l, draw),
                (Self::Gles(r), WindowLayer::Gles(l)) => r.present_picture(l, draw),
                _ => Err("window layer does not match GPU backend".into()),
            }
        }

        pub fn finish(&mut self) {
            match self {
                Self::Vulkan(r) => r.finish(),
                Self::Gles(r) => r.finish(),
            }
        }

        pub fn forget_surfaces(&mut self) {
            match self {
                Self::Vulkan(r) => r.forget_surfaces(),
                Self::Gles(r) => r.forget_surfaces(),
            }
        }

        pub fn max_units() -> u32 {
            renderer::Renderer::max_units()
        }
    }
}

#[cfg(target_os = "android")]
pub use dispatch::{Renderer, WarmRenderer, WindowLayer, api_name};
