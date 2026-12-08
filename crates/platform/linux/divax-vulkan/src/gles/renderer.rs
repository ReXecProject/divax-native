//! OpenGL ES 3.0 fallback renderer for Android: draws captured GXM frames using EGL 1.4 and
//! OpenGL ES 3.0 when Vulkan is unavailable (or `DIVAX_GLES=1` is set).

use super::ffi::{self, EGLConfig, EGLContext, EGLDisplay, EGLSurface, Egl, GLenum, GLint, GLsizei, GLuint, Gl};
use super::shader::{
    self, INFO_UBO_VEC4S, MEM_TEX_WIDTH, SA_UBO_VEC4S, TEX_MEM_BINDING, UBO_FINFO_BINDING,
    UBO_FSA_BINDING, UBO_VINFO_BINDING, UBO_VSA_BINDING,
};
use crate::layer::WindowLayer as VkLayer;
use crate::renderer::{Completed, Outcome, Overlay, visible_rects};
use divax_gfx::gxp::{Category, Kind, Program};
use divax_gfx::raster::{Store, secondary_attributes, surface_life};
use divax_gfx::screen::{scale_coord, scale_dim};
use divax_gfx::shader_cache::{ShaderCache, Variant};
use divax_gfx::stream::{Blend, ColorSurface, Draw, Frame, Scene, Texture, VertexProgram};
use divax_gfx::texture;
use divax_gfx::usse::exec::Code;
use divax_gfx::wgsl::{self, MAX_UNITS, fragment_info, vertex_info};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

const CACHED_TEXTURES: usize = 1024;
const DEFAULT_MAX_TEXTURE_BYTES: usize = 256 << 20;
const RAW_ALIGN: usize = 16;

fn note(outcome: &mut Outcome, text: String) {
    *outcome.notes.entry(text).or_default() += 1;
}

/// Probe result for EGL + OpenGL ES 3.0 availability on this device.
pub struct GlesProbe {
    pub egl: Egl,
    pub gl: Gl,
    pub display: EGLDisplay,
    pub config: EGLConfig,
}

// SAFETY: EGLDisplay and EGLConfig are opaque process-wide handles created after `eglInitialize`.
unsafe impl Send for GlesProbe {}
unsafe impl Sync for GlesProbe {}

static PROBE: OnceLock<Result<GlesProbe, String>> = OnceLock::new();

pub fn probe() -> Result<&'static GlesProbe, String> {
    PROBE
        .get_or_init(|| unsafe {
            let egl = Egl::load()?;
            let gl = Gl::load()?;
            let display = (egl.get_display)(ffi::EGL_DEFAULT_DISPLAY);
            if display == ffi::EGL_NO_DISPLAY {
                return Err("eglGetDisplay failed".into());
            }
            let (mut major, mut minor) = (0, 0);
            if (egl.initialize)(display, &mut major, &mut minor) == ffi::EGL_FALSE {
                return Err(format!("eglInitialize failed (0x{:x})", (egl.get_error)()));
            }
            let attribs = [
                ffi::EGL_SURFACE_TYPE,
                ffi::EGL_WINDOW_BIT | ffi::EGL_PBUFFER_BIT,
                ffi::EGL_RENDERABLE_TYPE,
                ffi::EGL_OPENGL_ES3_BIT,
                ffi::EGL_RED_SIZE,
                8,
                ffi::EGL_GREEN_SIZE,
                8,
                ffi::EGL_BLUE_SIZE,
                8,
                ffi::EGL_ALPHA_SIZE,
                8,
                ffi::EGL_NONE,
            ];
            let mut config: EGLConfig = std::ptr::null_mut();
            let mut num = 0;
            if (egl.choose_config)(display, attribs.as_ptr(), &mut config, 1, &mut num) == ffi::EGL_FALSE
                || num < 1
                || config.is_null()
            {
                return Err("no OpenGL ES 3.0 EGLConfig available".into());
            }
            Ok(GlesProbe {
                egl,
                gl,
                display,
                config,
            })
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Window surface layer for OpenGL ES 3.0.
///
/// The `EGLSurface` is created lazily on the renderer thread because EGL contexts are affine to
/// the thread that draws into them.
pub struct WindowLayerGles {
    window: *mut c_void,
    surface: Option<(EGLSurface, *mut c_void)>,
    size: AtomicU64,
    vsync: AtomicBool,
    applied_vsync: Option<bool>,
}

// SAFETY: the caller keeps `ANativeWindow` alive until the layer is dropped/replaced; only the
// renderer thread touches `surface`.
unsafe impl Send for WindowLayerGles {}

impl WindowLayerGles {
    /// # Safety
    /// `window` must outlive the layer.
    pub unsafe fn attach(window: &(impl HasWindowHandle + HasDisplayHandle)) -> Result<Self, String> {
        let _ = window.display_handle();
        let handle = window.window_handle().map_err(|e| e.to_string())?;
        let RawWindowHandle::AndroidNdk(h) = handle.as_raw() else {
            return Err("not an Android window".into());
        };
        probe()?;
        Ok(Self {
            window: h.a_native_window.as_ptr(),
            surface: None,
            size: AtomicU64::new(0),
            vsync: AtomicBool::new(true),
            applied_vsync: None,
        })
    }

    pub fn resize(&self, width: u32, height: u32) {
        self.size
            .store(u64::from(width) << 32 | u64::from(height), Ordering::Relaxed);
    }

    pub fn set_vsync(&self, on: bool) {
        self.vsync.store(on, Ordering::Relaxed);
    }

    fn ensure(&mut self, probe: &GlesProbe) -> Result<Option<(EGLSurface, u32, u32)>, String> {
        let size = self.size.load(Ordering::Relaxed);
        let (mut w, mut h) = ((size >> 32) as u32, size as u32);
        if self.surface.is_none_or(|(_, win)| win != self.window) {
            if let Some((old, _)) = self.surface.take() {
                // SAFETY: `old` belongs to `probe.display`.
                unsafe { (probe.egl.destroy_surface)(probe.display, old) };
            }
            let attribs = [ffi::EGL_NONE];
            // SAFETY: `self.window` is a live `ANativeWindow*`.
            let s = unsafe {
                (probe.egl.create_window_surface)(probe.display, probe.config, self.window, attribs.as_ptr())
            };
            if s == ffi::EGL_NO_SURFACE {
                return Err(format!("eglCreateWindowSurface failed (0x{:x})", unsafe {
                    (probe.egl.get_error)()
                }));
            }
            self.surface = Some((s, self.window));
            self.applied_vsync = None;
        }
        let surface = self.surface.expect("set above").0;
        if w == 0 || h == 0 {
            let (mut sw, mut sh) = (0, 0);
            // SAFETY: live EGLSurface.
            unsafe {
                (probe.egl.query_surface)(probe.display, surface, ffi::EGL_WIDTH, &mut sw);
                (probe.egl.query_surface)(probe.display, surface, ffi::EGL_HEIGHT, &mut sh);
            }
            w = sw.max(0) as u32;
            h = sh.max(0) as u32;
        }
        if w == 0 || h == 0 {
            return Ok(None);
        }
        Ok(Some((surface, w, h)))
    }
}

impl Drop for WindowLayerGles {
    fn drop(&mut self) {
        if let (Ok(probe), Some((surface, _))) = (probe(), self.surface.take()) {
            // SAFETY: destroying owned EGLSurface on its display.
            unsafe {
                let _ = (probe.egl.destroy_surface)(probe.display, surface);
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct VertexKey {
    hash: u64,
    layout: Vec<u32>,
}

impl VertexKey {
    fn new(v: &VertexProgram) -> Self {
        let mut layout = Vec::new();
        for a in &v.attributes {
            layout.extend([
                u32::from(a.stream),
                u32::from(a.offset),
                u32::from(a.format) << 8 | u32::from(a.components),
                u32::from(a.register),
            ]);
        }
        layout.push(u32::MAX);
        for s in &v.streams {
            layout.push(u32::from(s.stride) << 16 | u32::from(s.index_source));
        }
        Self {
            hash: v.hash,
            layout,
        }
    }
}

struct Parsed {
    program: Program,
    primary: Code,
    secondary: Code,
    sampler_units: Vec<u32>,
    cubes: u32,
}

struct CompiledStage {
    shader: GLuint,
    sa_words: u32,
    streams: Vec<u32>,
    stage: shader::GlslStage,
}

struct LinkedProgram {
    program: GLuint,
    v_streams: Vec<u32>,
    v_sa_words: u32,
    f_sa_words: u32,
}

struct GlesTexture {
    id: GLuint,
    target: GLenum,
}

struct ColorTarget {
    desc: ColorSurface,
    tex: GLuint,
    fbo: GLuint,
    width: u32,
    height: u32,
    half: bool,
    drawn: u64,
}

type Rect = [usize; 4];
const EVERYWHERE: Rect = [0, 0, usize::MAX, usize::MAX];

fn union(a: Option<Rect>, b: Rect) -> Option<Rect> {
    Some(match a {
        None => b,
        Some(a) => [
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[2].max(b[2]),
            a[3].max(b[3]),
        ],
    })
}

#[derive(Default)]
struct BatchData {
    words: Vec<u32>,
    blobs: HashMap<u64, usize>,
    indices: Vec<u8>,
}

impl BatchData {
    fn clear(&mut self) {
        self.words.clear();
        self.blobs.clear();
        self.indices.clear();
    }

    /// Append bytes at a 16-byte (`RAW_ALIGN`) boundary; returns `(byte_offset, byte_len)`.
    fn alloc_bytes(&mut self, bytes: &[u8]) -> (usize, usize) {
        let word_align = RAW_ALIGN / 4;
        let aligned_words = self.words.len().next_multiple_of(word_align);
        self.words.resize(aligned_words, 0);
        let byte_off = aligned_words * 4;
        let need_words = bytes.len().div_ceil(4).max(4);
        let old = self.words.len();
        self.words.resize(old + need_words, 0);
        // SAFETY: `self.words[old..]` has `need_words * 4 >= bytes.len()` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.words.as_mut_ptr().add(old).cast::<u8>(),
                bytes.len(),
            );
        }
        (byte_off, need_words * 4)
    }

    fn alloc_indices(&mut self, bytes: &[u8], align: usize) -> usize {
        let aligned = self.indices.len().next_multiple_of(align.max(4));
        self.indices.resize(aligned, 0);
        let at = self.indices.len();
        self.indices.extend_from_slice(bytes);
        at
    }
}

struct Ready {
    program: GLuint,
    vsa: Vec<u32>,
    fsa: Vec<u32>,
    vinfo: [u32; vertex_info::LEN],
    finfo: [u32; fragment_info::LEN],
    textures: Vec<(u32, GLuint, GLenum, GLuint)>,
    blend: Option<Blend>,
    cull: u32,
    depth: Option<(u32, bool)>,
    scissor: [i32; 4],
    index_offset: usize,
    index_type: GLenum,
    index_count: i32,
}

struct Data<'a> {
    draw: &'a Draw,
    store: &'a dyn Store,
}

impl Data<'_> {
    fn find(&self, address: u32, size: u32) -> Option<(u64, usize)> {
        self.draw
            .data
            .iter()
            .filter_map(|b| {
                let at = address.checked_sub(b.address)?;
                (at.checked_add(size)? <= b.size).then_some((b.size - at, b.hash, at as usize))
            })
            .max_by_key(|&(left, ..)| left)
            .map(|(_, hash, at)| (hash, at))
    }

    fn bytes(&self, address: u32, size: u32) -> Option<Vec<u8>> {
        let (hash, at) = self.find(address, size)?;
        let blob = self.store.blob(hash)?;
        blob.get(at..at + size as usize).map(<[u8]>::to_vec)
    }
}

struct ShowPrograms {
    show: GLuint,
    back: GLuint,
    over: GLuint,
    sampler: GLuint,
}

pub struct RendererGles {
    probe: &'static GlesProbe,
    context: EGLContext,
    pbuffer: EGLSurface,
    vao: GLuint,
    ubo_vsa: GLuint,
    ubo_vinfo: GLuint,
    ubo_fsa: GLuint,
    ubo_finfo: GLuint,
    mem_tex: GLuint,
    mem_tex_rows: u32,
    idx_buf: GLuint,
    scale_q: u32,
    front_face: GLenum,
    frame: usize,
    device: String,
    surfaces: HashMap<u32, ColorTarget>,
    depths: HashMap<(u32, u32), GLuint>,
    copies: HashMap<(u32, u32, u32, u32), ColorTarget>,
    stale: HashMap<(u32, u32, u32, u32), Option<Rect>>,
    textures: HashMap<(u64, Texture), (GlesTexture, u64, usize)>,
    texture_bytes: usize,
    max_texture_bytes: usize,
    parsed: HashMap<u64, Arc<Parsed>>,
    vstages: HashMap<VertexKey, Arc<CompiledStage>>,
    fstages: HashMap<(u64, u32), Arc<CompiledStage>>,
    programs: HashMap<(VertexKey, (u64, u32)), LinkedProgram>,
    samplers: HashMap<(bool, u32, u32), GLuint>,
    show: Option<ShowPrograms>,
    overlay: Option<Arc<Overlay>>,
    overlay_tex: Option<(Arc<Overlay>, GLuint, Vec<[u32; 4]>)>,
    pic_tex: GLuint,
    batch_data: BatchData,
    shader_cache: Option<ShaderCache>,
    completed: Option<Completed>,
}

fn blend_factor(code: u8, alpha: bool) -> Option<GLenum> {
    Some(match code {
        0 => ffi::GL_ZERO,
        1 => ffi::GL_ONE,
        2 if alpha => ffi::GL_SRC_ALPHA,
        2 => ffi::GL_SRC_COLOR,
        3 if alpha => ffi::GL_ONE_MINUS_SRC_ALPHA,
        3 => ffi::GL_ONE_MINUS_SRC_COLOR,
        4 => ffi::GL_SRC_ALPHA,
        5 => ffi::GL_ONE_MINUS_SRC_ALPHA,
        6 if alpha => ffi::GL_DST_ALPHA,
        6 => ffi::GL_DST_COLOR,
        7 if alpha => ffi::GL_ONE_MINUS_DST_ALPHA,
        7 => ffi::GL_ONE_MINUS_DST_COLOR,
        8 => ffi::GL_DST_ALPHA,
        9 => ffi::GL_ONE_MINUS_DST_ALPHA,
        10 => ffi::GL_SRC_ALPHA_SATURATE,
        _ => return None,
    })
}

fn blend_func(func: u8, src: u8, dst: u8, alpha: bool) -> Option<(GLenum, GLenum, GLenum)> {
    let op = match func {
        1 => ffi::GL_FUNC_ADD,
        2 => ffi::GL_FUNC_SUBTRACT,
        3 => ffi::GL_FUNC_REVERSE_SUBTRACT,
        4 => ffi::GL_MIN,
        5 => ffi::GL_MAX,
        _ => return Some((ffi::GL_FUNC_ADD, ffi::GL_ONE, ffi::GL_ZERO)),
    };
    if matches!(func, 4 | 5) {
        return Some((op, ffi::GL_ONE, ffi::GL_ONE));
    }
    Some((op, blend_factor(src, alpha)?, blend_factor(dst, alpha)?))
}

fn compare(func: u32) -> GLenum {
    match func >> 22 {
        0 => ffi::GL_NEVER,
        1 => ffi::GL_LESS,
        2 => ffi::GL_EQUAL,
        3 => ffi::GL_LEQUAL,
        4 => ffi::GL_GREATER,
        5 => ffi::GL_NOTEQUAL,
        6 => ffi::GL_GEQUAL,
        _ => ffi::GL_ALWAYS,
    }
}

impl RendererGles {
    pub fn new() -> Result<Self, String> {
        let probe = probe()?;
        let ctx_attribs = [ffi::EGL_CONTEXT_CLIENT_VERSION, 3, ffi::EGL_NONE];
        let pbuf_attribs = [ffi::EGL_WIDTH, 1, ffi::EGL_HEIGHT, 1, ffi::EGL_NONE];
        // SAFETY: EGL calls on initialized display and chosen config.
        let (context, pbuffer) = unsafe {
            let ctx = (probe.egl.create_context)(
                probe.display,
                probe.config,
                ffi::EGL_NO_CONTEXT,
                ctx_attribs.as_ptr(),
            );
            if ctx == ffi::EGL_NO_CONTEXT {
                return Err(format!("eglCreateContext failed (0x{:x})", (probe.egl.get_error)()));
            }
            let pbuf =
                (probe.egl.create_pbuffer_surface)(probe.display, probe.config, pbuf_attribs.as_ptr());
            if pbuf == ffi::EGL_NO_SURFACE {
                let _ = (probe.egl.destroy_context)(probe.display, ctx);
                return Err("eglCreatePbufferSurface failed".into());
            }
            if (probe.egl.make_current)(probe.display, pbuf, pbuf, ctx) == ffi::EGL_FALSE {
                let _ = (probe.egl.destroy_surface)(probe.display, pbuf);
                let _ = (probe.egl.destroy_context)(probe.display, ctx);
                return Err("eglMakeCurrent failed".into());
            }
            (ctx, pbuf)
        };
        let gl = &probe.gl;
        let renderer_str = gl.string(ffi::GL_RENDERER);
        let version_str = gl.string(ffi::GL_VERSION);
        let device = if renderer_str.is_empty() {
            "OpenGL ES 3.0 GPU".to_string()
        } else if version_str.is_empty() {
            renderer_str
        } else {
            format!("{renderer_str} ({version_str})")
        };
        let mut vao = 0;
        let mut ubos = [0u32; 4];
        let mut mem_tex = 0;
        let mut idx_buf = 0;
        // SAFETY: active GLES 3.0 context on current thread.
        unsafe {
            (gl.gen_vertex_arrays)(1, &mut vao);
            (gl.bind_vertex_array)(vao);
            (gl.gen_buffers)(4, ubos.as_mut_ptr());
            (gl.gen_buffers)(1, &mut idx_buf);
            (gl.gen_textures)(1, &mut mem_tex);
            (gl.active_texture)(ffi::GL_TEXTURE0 + TEX_MEM_BINDING);
            (gl.bind_texture)(ffi::GL_TEXTURE_2D, mem_tex);
            (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_MIN_FILTER, ffi::GL_NEAREST);
            (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_MAG_FILTER, ffi::GL_NEAREST);
            (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_WRAP_S, ffi::GL_CLAMP_TO_EDGE);
            (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_WRAP_T, ffi::GL_CLAMP_TO_EDGE);
            (gl.pixel_storei)(ffi::GL_UNPACK_ALIGNMENT, 1);
            (gl.pixel_storei)(ffi::GL_PACK_ALIGNMENT, 1);
        }
        // See winding note: `ADJUST_COORDINATE_SPACE` negates clip Y in FBOs, so Vita/Metal CCW
        // vertices appear CW in OpenGL NDC.
        let front_face = if std::env::var("DIVAX_FRONT_FACE").is_ok_and(|v| v == "cw") {
            ffi::GL_CCW
        } else {
            ffi::GL_CW
        };
        Ok(Self {
            probe,
            context,
            pbuffer,
            vao,
            ubo_vsa: ubos[0],
            ubo_vinfo: ubos[1],
            ubo_fsa: ubos[2],
            ubo_finfo: ubos[3],
            mem_tex,
            mem_tex_rows: 0,
            idx_buf,
            scale_q: 4,
            front_face,
            frame: 0,
            device,
            surfaces: HashMap::new(),
            depths: HashMap::new(),
            copies: HashMap::new(),
            stale: HashMap::new(),
            textures: HashMap::new(),
            texture_bytes: 0,
            max_texture_bytes: DEFAULT_MAX_TEXTURE_BYTES,
            parsed: HashMap::new(),
            vstages: HashMap::new(),
            fstages: HashMap::new(),
            programs: HashMap::new(),
            samplers: HashMap::new(),
            show: None,
            overlay: None,
            overlay_tex: None,
            pic_tex: 0,
            batch_data: BatchData::default(),
            shader_cache: None,
            completed: None,
        })
    }

    fn make_offscreen_current(&self) {
        // SAFETY: `self.pbuffer` and `self.context` are live on `self.probe.display`.
        unsafe {
            let _ = (self.probe.egl.make_current)(
                self.probe.display,
                self.pbuffer,
                self.pbuffer,
                self.context,
            );
            (self.probe.gl.bind_vertex_array)(self.vao);
        }
    }

    pub fn can_read_guest(&self) -> bool {
        false
    }

    pub fn set_guest(&mut self, _: *mut u8, _: usize, _: fn(u32, u32, u64) -> u64) -> Result<(), String> {
        Err("OpenGL ES 3.0 copies frame data".into())
    }

    pub fn has_guest(&self) -> bool {
        false
    }

    pub fn gpu_seconds(&self) -> Option<f32> {
        None
    }

    pub fn on_completed(&mut self, f: Completed) {
        self.completed = Some(f);
    }

    pub fn scale(&self) -> u32 {
        (self.scale_q / 4).max(1)
    }

    pub fn scale_q(&self) -> u32 {
        self.scale_q
    }

    pub fn set_scale(&mut self, scale: u32) {
        self.set_scale_q(scale.clamp(1, 8) * 4);
    }

    pub fn set_scale_q(&mut self, scale_q: u32) {
        let scale_q = scale_q.clamp(4, 32);
        if scale_q != self.scale_q {
            self.finish();
            self.destroy_surfaces();
            self.scale_q = scale_q;
        }
    }

    pub fn device_name(&self) -> String {
        self.device.clone()
    }

    pub fn set_shader_cache(&mut self, dir: &std::path::Path) {
        self.shader_cache = Some(ShaderCache::open(dir));
    }

    pub fn warm(&mut self, seed: &str, mut progress: impl FnMut(usize, usize)) -> usize {
        self.warm_with(seed, |_, done, all| progress(done, all))
    }

    pub fn warm_with(&mut self, seed: &str, mut progress: impl FnMut(&mut Self, usize, usize)) -> usize {
        let Some(cache) = self.shader_cache.take() else {
            return 0;
        };
        self.make_offscreen_current();
        let variants = cache.variants(seed);
        let store = cache.store();
        let mut ready = 0;
        for (i, v) in variants.iter().enumerate() {
            let parsed = self
                .parsed(v.vertex.hash, &store)
                .and_then(|vs| Ok((vs, self.parsed(v.fragment, &store)?)));
            if let Ok((vs, fs)) = parsed
                && fs.program.kind == Kind::Fragment
                && self.link_program(v, (&vs, &fs)).is_ok()
            {
                ready += 1;
            }
            progress(self, i + 1, variants.len());
        }
        self.shader_cache = Some(cache);
        ready
    }

    fn parsed(&mut self, hash: u64, store: &dyn Store) -> Result<Arc<Parsed>, String> {
        if let Some(p) = self.parsed.get(&hash) {
            return Ok(p.clone());
        }
        let bytes = store.program(hash).ok_or("no program")?;
        let program = Program::parse(&bytes).map_err(|e| e.to_string())?;
        let primary = Code::decode(&program.primary, false).map_err(|e| e.to_string())?;
        let secondary = Code::decode(&program.secondary, true).map_err(|e| e.to_string())?;
        let mut sampler_units: Vec<u32> = program
            .parameters
            .iter()
            .filter(|p| p.category == Category::Sampler)
            .map(|p| p.resource_index)
            .collect();
        sampler_units.sort_unstable();
        sampler_units.dedup();
        let cubes = program.cubes();
        let made = Arc::new(Parsed {
            program,
            primary,
            secondary,
            sampler_units,
            cubes,
        });
        self.parsed.insert(hash, made.clone());
        Ok(made)
    }

    fn compile_gl_shader(&self, kind: GLenum, source: &str) -> Result<GLuint, String> {
        let gl = &self.probe.gl;
        let csrc = ffi::c_str(source);
        // SAFETY: active GLES context; `csrc` lives across `glShaderSource`.
        unsafe {
            let id = (gl.create_shader)(kind);
            if id == 0 {
                return Err("glCreateShader failed".into());
            }
            let ptr = csrc.as_ptr();
            let len = source.len() as GLint;
            (gl.shader_source)(id, 1, &ptr, &len);
            (gl.compile_shader)(id);
            let mut status = 0;
            (gl.get_shaderiv)(id, ffi::GL_COMPILE_STATUS, &mut status);
            if status == 0 {
                let mut log_len = 0;
                (gl.get_shaderiv)(id, ffi::GL_INFO_LOG_LENGTH, &mut log_len);
                let mut buf = vec![0u8; log_len.max(1) as usize];
                let mut written = 0;
                (gl.get_shader_info_log)(id, buf.len() as GLint, &mut written, buf.as_mut_ptr().cast());
                buf.truncate(written.max(0) as usize);
                (gl.delete_shader)(id);
                return Err(format!("gles compile: {}", String::from_utf8_lossy(&buf)));
            }
            Ok(id)
        }
    }

    fn link_gl_program(
        &self,
        vs_id: GLuint,
        fs_id: GLuint,
        v_stage: &shader::GlslStage,
        f_stage: &shader::GlslStage,
    ) -> Result<GLuint, String> {
        let gl = &self.probe.gl;
        // SAFETY: active GLES context; compiled shaders attached and linked.
        unsafe {
            let prog = (gl.create_program)();
            if prog == 0 {
                return Err("glCreateProgram failed".into());
            }
            (gl.attach_shader)(prog, vs_id);
            (gl.attach_shader)(prog, fs_id);
            (gl.link_program)(prog);
            let mut status = 0;
            (gl.get_programiv)(prog, ffi::GL_LINK_STATUS, &mut status);
            if status == 0 {
                let mut log_len = 0;
                (gl.get_programiv)(prog, ffi::GL_INFO_LOG_LENGTH, &mut log_len);
                let mut buf = vec![0u8; log_len.max(1) as usize];
                let mut written = 0;
                (gl.get_program_info_log)(prog, buf.len() as GLint, &mut written, buf.as_mut_ptr().cast());
                buf.truncate(written.max(0) as usize);
                (gl.delete_program)(prog);
                return Err(format!("gles link: {}", String::from_utf8_lossy(&buf)));
            }
            (gl.use_program)(prog);
            let bind_ubo = |name: Option<&str>, binding: u32| {
                let Some(name) = name else { return };
                let cname = ffi::c_str(name);
                let idx = (gl.get_uniform_block_index)(prog, cname.as_ptr());
                if idx != ffi::GL_INVALID_INDEX {
                    (gl.uniform_block_binding)(prog, idx, binding);
                }
            };
            bind_ubo(v_stage.sa_block.as_deref(), UBO_VSA_BINDING);
            bind_ubo(v_stage.info_block.as_deref(), UBO_VINFO_BINDING);
            bind_ubo(f_stage.sa_block.as_deref(), UBO_FSA_BINDING);
            bind_ubo(f_stage.info_block.as_deref(), UBO_FINFO_BINDING);
            for (uname, unit) in v_stage.textures.iter().chain(&f_stage.textures) {
                let cname = ffi::c_str(uname);
                let loc = (gl.get_uniform_location)(prog, cname.as_ptr());
                if loc >= 0 {
                    (gl.uniform1i)(loc, *unit as GLint);
                }
            }
            Ok(prog)
        }
    }

    fn link_program(&mut self, v: &Variant, (vs, fs): (&Parsed, &Parsed)) -> Result<GLuint, String> {
        let vkey = VertexKey::new(&v.vertex);
        let fkey = (v.fragment, v.natural);
        let pkey = (vkey.clone(), fkey);
        if let Some(p) = self.programs.get(&pkey) {
            return Ok(p.program);
        }
        let vstage = match self.vstages.get(&vkey) {
            Some(s) => s.clone(),
            None => {
                let info = wgsl::vertex(&vs.program, &vs.primary, &v.vertex)?;
                let stage = shader::translate(&info.source, "vmain", naga::ShaderStage::Vertex, true)?;
                let shader = self.compile_gl_shader(ffi::GL_VERTEX_SHADER, &stage.source)?;
                let s = Arc::new(CompiledStage {
                    shader,
                    sa_words: info.sa_words,
                    streams: info.streams,
                    stage,
                });
                self.vstages.insert(vkey.clone(), s.clone());
                s
            }
        };
        let fstage = match self.fstages.get(&fkey) {
            Some(s) => s.clone(),
            None => {
                let info = wgsl::fragment(&fs.program, &fs.primary, v.natural)?;
                let stage = shader::translate(&info.source, "fmain", naga::ShaderStage::Fragment, true)?;
                let shader = self.compile_gl_shader(ffi::GL_FRAGMENT_SHADER, &stage.source)?;
                let s = Arc::new(CompiledStage {
                    shader,
                    sa_words: info.sa_words,
                    streams: info.streams,
                    stage,
                });
                self.fstages.insert(fkey, s.clone());
                s
            }
        };
        let program = self.link_gl_program(vstage.shader, fstage.shader, &vstage.stage, &fstage.stage)?;
        self.programs.insert(
            pkey,
            LinkedProgram {
                program,
                v_streams: vstage.streams.clone(),
                v_sa_words: vstage.sa_words,
                f_sa_words: fstage.sa_words,
            },
        );
        Ok(program)
    }

    fn sampler(&mut self, t: &Texture) -> GLuint {
        let key = (t.mag_filter != 0, t.u_addr, t.v_addr);
        if let Some(&s) = self.samplers.get(&key) {
            return s;
        }
        let gl = &self.probe.gl;
        let wrap = |mode| match mode {
            0 => ffi::GL_REPEAT,
            1 => ffi::GL_MIRRORED_REPEAT,
            _ => ffi::GL_CLAMP_TO_EDGE,
        };
        let filter = if key.0 { ffi::GL_LINEAR } else { ffi::GL_NEAREST };
        let mut s = 0;
        // SAFETY: active GLES 3.0 context.
        unsafe {
            (gl.gen_samplers)(1, &mut s);
            (gl.sampler_parameteri)(s, ffi::GL_TEXTURE_MIN_FILTER, filter);
            (gl.sampler_parameteri)(s, ffi::GL_TEXTURE_MAG_FILTER, filter);
            (gl.sampler_parameteri)(s, ffi::GL_TEXTURE_WRAP_S, wrap(key.1));
            (gl.sampler_parameteri)(s, ffi::GL_TEXTURE_WRAP_T, wrap(key.2));
            (gl.sampler_parameteri)(s, ffi::GL_TEXTURE_WRAP_R, ffi::GL_CLAMP_TO_EDGE);
        }
        self.samplers.insert(key, s);
        s
    }

    fn create_target_fbo(&self, width: u32, height: u32, want_half: bool) -> Result<(GLuint, GLuint, bool), String> {
        let gl = &self.probe.gl;
        let (w, h) = (width.max(1) as GLsizei, height.max(1) as GLsizei);
        for try_half in if want_half { [true, false].as_slice() } else { [false].as_slice() } {
            let (internal, ty) = if *try_half {
                (ffi::GL_RGBA16F as GLint, ffi::GL_HALF_FLOAT)
            } else {
                (ffi::GL_RGBA8 as GLint, ffi::GL_UNSIGNED_BYTE)
            };
            let mut tex = 0;
            let mut fbo = 0;
            // SAFETY: active GLES 3.0 context.
            unsafe {
                (gl.gen_textures)(1, &mut tex);
                (gl.bind_texture)(ffi::GL_TEXTURE_2D, tex);
                (gl.tex_image_2d)(
                    ffi::GL_TEXTURE_2D,
                    0,
                    internal,
                    w,
                    h,
                    0,
                    ffi::GL_RGBA,
                    ty,
                    std::ptr::null(),
                );
                (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_MIN_FILTER, ffi::GL_LINEAR);
                (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_MAG_FILTER, ffi::GL_LINEAR);
                (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_WRAP_S, ffi::GL_CLAMP_TO_EDGE);
                (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_WRAP_T, ffi::GL_CLAMP_TO_EDGE);
                (gl.gen_framebuffers)(1, &mut fbo);
                (gl.bind_framebuffer)(ffi::GL_FRAMEBUFFER, fbo);
                (gl.framebuffer_texture_2d)(
                    ffi::GL_FRAMEBUFFER,
                    ffi::GL_COLOR_ATTACHMENT0,
                    ffi::GL_TEXTURE_2D,
                    tex,
                    0,
                );
                if (gl.check_framebuffer_status)(ffi::GL_FRAMEBUFFER) == ffi::GL_FRAMEBUFFER_COMPLETE {
                    (gl.disable)(ffi::GL_SCISSOR_TEST);
                    (gl.color_mask)(ffi::GL_TRUE, ffi::GL_TRUE, ffi::GL_TRUE, ffi::GL_TRUE);
                    (gl.clear_color)(0.0, 0.0, 0.0, 0.0);
                    (gl.clear)(ffi::GL_COLOR_BUFFER_BIT);
                    return Ok((tex, fbo, *try_half));
                }
                (gl.delete_framebuffers)(1, &fbo);
                (gl.delete_textures)(1, &tex);
            }
        }
        Err("GLES framebuffer incomplete".into())
    }

    fn depth_texture(&mut self, width: u32, height: u32) -> GLuint {
        let key = (width.max(1), height.max(1));
        if let Some(&d) = self.depths.get(&key) {
            return d;
        }
        let gl = &self.probe.gl;
        let mut tex = 0;
        // SAFETY: active GLES 3.0 context.
        unsafe {
            (gl.gen_textures)(1, &mut tex);
            (gl.bind_texture)(ffi::GL_TEXTURE_2D, tex);
            (gl.tex_image_2d)(
                ffi::GL_TEXTURE_2D,
                0,
                ffi::GL_DEPTH_COMPONENT24 as GLint,
                key.0 as GLsizei,
                key.1 as GLsizei,
                0,
                ffi::GL_DEPTH_COMPONENT,
                ffi::GL_UNSIGNED_INT,
                std::ptr::null(),
            );
            (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_MIN_FILTER, ffi::GL_NEAREST);
            (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_MAG_FILTER, ffi::GL_NEAREST);
        }
        self.depths.insert(key, tex);
        tex
    }

    fn uploaded(&mut self, t: &Texture, data: &Data) -> Result<(GLuint, GLenum), String> {
        let size = texture::top_level_size(t).map_err(|e| e.to_string())?;
        let hash = data
            .find(t.data, size)
            .filter(|(_, at)| *at == 0)
            .ok_or("no texture data")?
            .0;
        let now = self.frame as u64;
        if let Some(found) = self.textures.get_mut(&(hash, *t)) {
            found.1 = now;
            return Ok((found.0.id, found.0.target));
        }
        let bytes = data.bytes(t.data, size).ok_or("no texture data")?;
        let base = t.format >> 24;
        let cube = t.is_cube();
        if cube && t.width != t.height {
            return Err("cube face is not square".into());
        }
        let (internal, ty, raw) = if base == texture::F16X4 {
            (
                ffi::GL_RGBA16F as GLint,
                ffi::GL_HALF_FLOAT,
                texture::decode_f16x4(t, &bytes).map_err(|e| e.to_string())?,
            )
        } else {
            (
                ffi::GL_RGBA8 as GLint,
                ffi::GL_UNSIGNED_BYTE,
                texture::decode_rgba8(t, &bytes).map_err(|e| e.to_string())?,
            )
        };
        let faces = if cube { 6 } else { 1 };
        let face_bytes = raw.len() / faces;
        let target = if cube {
            ffi::GL_TEXTURE_CUBE_MAP
        } else {
            ffi::GL_TEXTURE_2D
        };
        let gl = &self.probe.gl;
        let mut id = 0;
        // SAFETY: active GLES 3.0 context; `raw` lives across `glTexImage2D`.
        unsafe {
            (gl.gen_textures)(1, &mut id);
            (gl.bind_texture)(target, id);
            (gl.tex_parameteri)(target, ffi::GL_TEXTURE_MIN_FILTER, ffi::GL_LINEAR);
            (gl.tex_parameteri)(target, ffi::GL_TEXTURE_MAG_FILTER, ffi::GL_LINEAR);
            (gl.tex_parameteri)(target, ffi::GL_TEXTURE_WRAP_S, ffi::GL_CLAMP_TO_EDGE);
            (gl.tex_parameteri)(target, ffi::GL_TEXTURE_WRAP_T, ffi::GL_CLAMP_TO_EDGE);
            for f in 0..faces {
                let face_target = if cube {
                    ffi::GL_TEXTURE_CUBE_MAP_POSITIVE_X + f as u32
                } else {
                    ffi::GL_TEXTURE_2D
                };
                (gl.tex_image_2d)(
                    face_target,
                    0,
                    internal,
                    t.width as GLsizei,
                    t.height as GLsizei,
                    0,
                    ffi::GL_RGBA,
                    ty,
                    raw[f * face_bytes..].as_ptr().cast(),
                );
            }
        }
        let tex_bytes = raw.len();
        self.texture_bytes += tex_bytes;
        if self.texture_bytes > self.max_texture_bytes || self.textures.len() >= CACHED_TEXTURES {
            let mut order: Vec<((u64, Texture), u64, usize)> = self
                .textures
                .iter()
                .map(|(&k, v)| (k, v.1, v.2))
                .collect();
            order.sort_by_key(|x| x.1);
            let target_bytes = self.max_texture_bytes * 3 / 4;
            let target_count = CACHED_TEXTURES * 3 / 4;
            for (k, _, b) in order {
                if self.texture_bytes <= target_bytes && self.textures.len() < target_count {
                    break;
                }
                if let Some((old, _, _)) = self.textures.remove(&k) {
                    // SAFETY: active GLES context.
                    unsafe { (gl.delete_textures)(1, &old.id) };
                    self.texture_bytes = self.texture_bytes.saturating_sub(b);
                }
            }
        }
        self.textures.insert(
            (hash, *t),
            (
                GlesTexture { id, target },
                now,
                tex_bytes,
            ),
        );
        Ok((id, target))
    }

    fn bound(
        &mut self,
        t: &Texture,
        target: u32,
        data: &Data,
        copied: &mut HashMap<(u32, u32, u32), GLuint>,
    ) -> Result<(GLuint, GLenum), String> {
        let Some(s) = self.surfaces.get(&t.data) else {
            return self.uploaded(t, data);
        };
        if t.data != target && (t.width, t.height) == (s.desc.width, s.desc.height) {
            return Ok((s.tex, ffi::GL_TEXTURE_2D));
        }
        let (src_fbo, desc, half) = (s.fbo, s.desc, s.half);
        let key = (t.data, t.width, t.height);
        if let Some(&c) = copied.get(&key) {
            return Ok((c, ffi::GL_TEXTURE_2D));
        }
        let full = (t.data, t.width, t.height, desc.format);
        let (copy_tex, copy_fbo) = match self.copies.get(&full) {
            Some(c) => (c.tex, c.fbo),
            None => {
                self.stale.insert(full, Some(EVERYWHERE));
                let (cw, ch) = (
                    scale_dim(t.width, self.scale_q),
                    scale_dim(t.height, self.scale_q),
                );
                let (tex, fbo, h) = self.create_target_fbo(cw, ch, half)?;
                self.copies.insert(
                    full,
                    ColorTarget {
                        desc,
                        tex,
                        fbo,
                        width: cw,
                        height: ch,
                        half: h,
                        drawn: 0,
                    },
                );
                (tex, fbo)
            }
        };
        let (width, height) = (
            scale_dim(t.width.min(desc.width), self.scale_q) as usize,
            scale_dim(t.height.min(desc.height), self.scale_q) as usize,
        );
        let Some([x0, y0, x1, y1]) = self.stale.get(&full).copied().unwrap_or(Some(EVERYWHERE))
        else {
            copied.insert(key, copy_tex);
            return Ok((copy_tex, ffi::GL_TEXTURE_2D));
        };
        self.stale.insert(full, None);
        let (x1, y1) = (x1.min(width), y1.min(height));
        if x0 < x1 && y0 < y1 {
            let gl = &self.probe.gl;
            // SAFETY: both FBOs are complete and live; coordinates lie inside both.
            unsafe {
                (gl.disable)(ffi::GL_SCISSOR_TEST);
                (gl.bind_framebuffer)(ffi::GL_READ_FRAMEBUFFER, src_fbo);
                (gl.bind_framebuffer)(ffi::GL_DRAW_FRAMEBUFFER, copy_fbo);
                (gl.blit_framebuffer)(
                    x0 as GLint,
                    y0 as GLint,
                    x1 as GLint,
                    y1 as GLint,
                    x0 as GLint,
                    y0 as GLint,
                    x1 as GLint,
                    y1 as GLint,
                    ffi::GL_COLOR_BUFFER_BIT,
                    ffi::GL_NEAREST as GLenum,
                );
            }
        }
        copied.insert(key, copy_tex);
        Ok((copy_tex, ffi::GL_TEXTURE_2D))
    }

    fn target(&mut self, desc: ColorSurface, frame: u64) -> Result<(GLuint, u32, u32), String> {
        if let Some(s) = self.surfaces.get_mut(&desc.data)
            && (s.desc.width, s.desc.height, s.desc.format)
                == (desc.width, desc.height, desc.format)
        {
            s.drawn = frame;
            s.desc = desc;
            return Ok((s.fbo, s.width, s.height));
        }
        if let Some(old) = self.surfaces.remove(&desc.data) {
            let gl = &self.probe.gl;
            // SAFETY: deleting superseded FBO and texture.
            unsafe {
                (gl.delete_framebuffers)(1, &old.fbo);
                (gl.delete_textures)(1, &old.tex);
            }
        }
        let (w, h) = (
            scale_dim(desc.width, self.scale_q),
            scale_dim(desc.height, self.scale_q),
        );
        let (tex, fbo, half) = self.create_target_fbo(w, h, desc.format != 0)?;
        self.touched(desc.data, EVERYWHERE);
        self.surfaces.insert(
            desc.data,
            ColorTarget {
                desc,
                tex,
                fbo,
                width: w,
                height: h,
                half,
                drawn: frame,
            },
        );
        Ok((fbo, w, h))
    }

    fn touched(&mut self, address: u32, rect: Rect) {
        for (key, stale) in &mut self.stale {
            if key.0 == address {
                *stale = union(*stale, rect);
            }
        }
    }

    fn samples_surface(&mut self, draw: &Draw, surface: u32, store: &dyn Store) -> bool {
        let Some(fp) = &draw.fragment else {
            return false;
        };
        let Ok(fs) = self.parsed(fp.hash, store) else {
            return false;
        };
        fs.sampler_units.iter().any(|&unit| {
            draw.textures
                .iter()
                .any(|(u, t)| *u == unit && t.data == surface)
        })
    }

    fn stage_blob(&mut self, data: &Data, address: u32, size: u32, what: &str) -> Result<(usize, usize), String> {
        let missing = || format!("no {what} data");
        let (hash, at) = data.find(address, size).ok_or_else(missing)?;
        if let Some(&base) = self.batch_data.blobs.get(&hash) {
            return Ok((base + at, self.batch_data.words.len() * 4 - (base + at)));
        }
        let bytes = data.store.blob(hash).ok_or_else(missing)?;
        let (base, len) = self.batch_data.alloc_bytes(&bytes);
        self.batch_data.blobs.insert(hash, base);
        Ok((base + at, len.saturating_sub(at)))
    }

    fn stage_indices(&mut self, data: &Data) -> Result<(usize, GLenum, i32), String> {
        let draw = data.draw;
        let wide = draw.index_format != 0;
        let unit = if wide { 4 } else { 2 };
        let size = draw.index_count * unit;
        let bytes = data.bytes(draw.indices, size).ok_or("no index data")?;
        if draw.primitive >> 26 == 0 {
            let count = (draw.index_count / 3 * 3) as i32;
            let ty = if wide {
                ffi::GL_UNSIGNED_INT
            } else {
                ffi::GL_UNSIGNED_SHORT
            };
            let at = self.batch_data.alloc_indices(&bytes, unit as usize);
            return Ok((at, ty, count));
        }
        let index: Vec<u32> = if wide {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| u32::from_le_bytes(*b))
                .collect()
        } else {
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u32::from(u16::from_le_bytes(*b)))
                .collect()
        };
        let mut list = Vec::with_capacity(index.len() * 12);
        for i in 2..index.len() {
            let tri = match draw.primitive >> 26 {
                3 if i % 2 == 0 => [index[i - 2], index[i - 1], index[i]],
                3 => [index[i - 1], index[i - 2], index[i]],
                4 => [index[0], index[i - 1], index[i]],
                other => return Err(format!("primitive type {other}")),
            };
            list.extend(tri.iter().flat_map(|v| v.to_le_bytes()));
        }
        let count = (list.len() / 4) as i32;
        let at = self.batch_data.alloc_indices(&list, 4);
        Ok((at, ffi::GL_UNSIGNED_INT, count))
    }

    fn ready(
        &mut self,
        data: &Data,
        scene: &Scene,
        copied: &mut HashMap<(u32, u32, u32), GLuint>,
        outcome: &mut Outcome,
    ) -> Result<Option<Ready>, String> {
        let (draw, desc) = (data.draw, scene.color);
        let vp = draw.vertex.as_ref().ok_or("no vertex program")?;
        let fp = draw.fragment.as_ref().ok_or("no fragment program")?;
        let view = draw.state.viewport;
        if !view.enabled {
            return Err("no viewport".into());
        }
        let (mut left, mut top, mut right, mut bottom) = (0, 0, desc.width, desc.height);
        match draw.state.region_clip {
            (0x8000_0000, [x0, y0, x1, y1]) => {
                left = x0;
                top = y0;
                right = right.min(x1.saturating_add(1));
                bottom = bottom.min(y1.saturating_add(1));
            }
            (0, _) => {}
            (mode, _) => return Err(format!("region clip mode 0x{mode:x}")),
        }
        if left >= right || top >= bottom || draw.index_count < 3 {
            return Ok(None);
        }
        let vs = self.parsed(vp.hash, data.store)?;
        let fs = self.parsed(fp.hash, data.store)?;
        if fs.program.kind != Kind::Fragment {
            return Err("not a fragment program".into());
        }
        let mut textures = Vec::with_capacity(fs.sampler_units.len());
        let mut natural = 0;
        for &unit in &fs.sampler_units {
            let t = draw
                .textures
                .iter()
                .find(|(u, _)| *u == unit)
                .map(|(_, t)| *t)
                .ok_or(format!("texture unit {unit} is empty"))?;
            let (tex, target) = self
                .bound(&t, desc.data, data, copied)
                .map_err(|e| format!("texture {unit}: {e}"))?;
            if t.format >> 24 == texture::F16X4 {
                natural |= 1 << unit;
            }
            if (fs.cubes >> unit & 1 != 0) != t.is_cube() {
                return Err(format!("texture {unit}: cube expectation does not match"));
            }
            textures.push((unit, tex, target, self.sampler(&t)));
        }
        let depth = scene.depth.is_some();
        let variant = Variant {
            vertex: vp.clone(),
            fragment: fp.hash,
            natural,
            blend: fp.blend,
            format: desc.format,
            depth,
            fixed: None,
        };
        if let Some(cache) = &mut self.shader_cache {
            cache.record(&variant, data.store);
        }
        let was_cached = self
            .programs
            .contains_key(&(VertexKey::new(&variant.vertex), (variant.fragment, variant.natural)));
        let program = self.link_program(&variant, (&vs, &fs))?;
        if !was_cached {
            outcome.compiled += 1;
        }
        let pkey = (VertexKey::new(&variant.vertex), (variant.fragment, variant.natural));
        let (v_streams, v_sa_words, f_sa_words) = {
            let lp = self.programs.get(&pkey).expect("linked above");
            (lp.v_streams.clone(), lp.v_sa_words, lp.f_sa_words)
        };

        let mut attributes = |parsed: &Parsed, (address, size): (u32, u32)| {
            let size = size & !3;
            if size == 0 {
                let (at, _) = self.batch_data.alloc_bytes(&[0; 16]);
                let sa = secondary_attributes(&parsed.program, &parsed.secondary, &[])?;
                return Ok::<_, String>((sa, at, 0));
            }
            let uniforms = data.bytes(address, size).ok_or("no uniform data")?;
            let sa = secondary_attributes(&parsed.program, &parsed.secondary, &uniforms)?;
            let (at, _) = self.stage_blob(data, address, size, "uniform")?;
            Ok((sa, at, size / 4))
        };
        let (vertex_sa, vat, vwords) = attributes(&vs, draw.vertex_uniforms)?;
        let (fragment_sa, fat, fwords) = attributes(&fs, draw.fragment_uniforms)?;
        if !vat.is_multiple_of(4) || !fat.is_multiple_of(4) {
            return Err("uniforms at an unaligned address".into());
        }
        let mut streams = Vec::with_capacity(v_streams.len());
        for &s in &v_streams {
            let address = draw
                .vertex_streams
                .iter()
                .find(|(i, _)| *i == s)
                .map(|(_, address)| *address)
                .ok_or("stream not bound")?;
            let (at, _) = self.stage_blob(data, address, 1, "vertex")?;
            streams.push((s, at as u32));
        }
        let mut vinfo = [0u32; vertex_info::LEN];
        vinfo[vertex_info::OFFSET..vertex_info::OFFSET + 3]
            .copy_from_slice(&view.offset.map(f32::to_bits));
        vinfo[vertex_info::SCALE..vertex_info::SCALE + 3]
            .copy_from_slice(&view.scale.map(f32::to_bits));
        vinfo[vertex_info::SIZE] = (desc.width as f32).to_bits();
        vinfo[vertex_info::SIZE + 1] = (desc.height as f32).to_bits();
        vinfo[vertex_info::WORDS] = vwords;
        vinfo[vertex_info::UB_BASE] = (vat / 4) as u32;
        for (s, byte_off) in &streams {
            vinfo[vertex_info::STREAM_BASE + *s as usize] = *byte_off;
        }
        let mut finfo = [0u32; fragment_info::LEN];
        finfo[fragment_info::WORDS] = fwords;
        finfo[fragment_info::INV_SCALE] = (4.0 / self.scale_q as f32).to_bits();
        finfo[fragment_info::UB_BASE] = (fat / 4) as u32;
        let sa_vlen = (v_sa_words.max(4) as usize).min(SA_UBO_VEC4S * 4);
        let sa_flen = (f_sa_words.max(4) as usize).min(SA_UBO_VEC4S * 4);
        let (index_offset, index_type, index_count) = self.stage_indices(data)?;
        let sx0 = scale_coord(left, self.scale_q) as i32;
        let sy0 = scale_coord(top, self.scale_q) as i32;
        let sx1 = scale_dim(right, self.scale_q) as i32;
        let sy1 = scale_dim(bottom, self.scale_q) as i32;
        Ok(Some(Ready {
            program,
            vsa: vertex_sa[..sa_vlen].to_vec(),
            fsa: fragment_sa[..sa_flen].to_vec(),
            vinfo,
            finfo,
            textures,
            blend: fp.blend,
            cull: draw.state.cull_mode.min(3),
            depth: depth.then_some((draw.state.depth_func, draw.state.depth_write)),
            scissor: [sx0, sy0, sx1 - sx0, sy1 - sy0],
            index_offset,
            index_type,
            index_count,
        }))
    }

    fn upload_batch_memory(&mut self) {
        let gl = &self.probe.gl;
        let w = MEM_TEX_WIDTH as usize;
        let rows = self.batch_data.words.len().div_ceil(w).max(1);
        self.batch_data.words.resize(rows * w, 0);
        let rows = rows as u32;
        // SAFETY: active GLES 3.0 context; `self.batch_data.words` has `rows * w` `u32`s.
        unsafe {
            (gl.active_texture)(ffi::GL_TEXTURE0 + TEX_MEM_BINDING);
            (gl.bind_texture)(ffi::GL_TEXTURE_2D, self.mem_tex);
            (gl.bind_sampler)(TEX_MEM_BINDING, 0);
            if rows > self.mem_tex_rows {
                let cap_rows = rows.next_power_of_two().max(16);
                (gl.tex_image_2d)(
                    ffi::GL_TEXTURE_2D,
                    0,
                    ffi::GL_R32UI as GLint,
                    MEM_TEX_WIDTH as GLsizei,
                    cap_rows as GLsizei,
                    0,
                    ffi::GL_RED_INTEGER,
                    ffi::GL_UNSIGNED_INT,
                    std::ptr::null(),
                );
                self.mem_tex_rows = cap_rows;
            }
            (gl.tex_sub_image_2d)(
                ffi::GL_TEXTURE_2D,
                0,
                0,
                0,
                MEM_TEX_WIDTH as GLsizei,
                rows as GLsizei,
                ffi::GL_RED_INTEGER,
                ffi::GL_UNSIGNED_INT,
                self.batch_data.words.as_ptr().cast(),
            );
            (gl.bind_buffer)(ffi::GL_ELEMENT_ARRAY_BUFFER, self.idx_buf);
            if !self.batch_data.indices.is_empty() {
                (gl.buffer_data)(
                    ffi::GL_ELEMENT_ARRAY_BUFFER,
                    self.batch_data.indices.len() as isize,
                    self.batch_data.indices.as_ptr().cast(),
                    ffi::GL_STREAM_DRAW,
                );
            }
        }
    }

    fn upload_ubo(&self, buf: GLuint, binding: u32, words: &[u32], total_vec4s: usize) {
        let mut padded = vec![0u32; total_vec4s * 4];
        let copy = words.len().min(padded.len());
        padded[..copy].copy_from_slice(&words[..copy]);
        let gl = &self.probe.gl;
        // SAFETY: active GLES 3.0 context; `padded` is `total_vec4s * 16` bytes.
        unsafe {
            (gl.bind_buffer_base)(ffi::GL_UNIFORM_BUFFER, binding, buf);
            (gl.buffer_data)(
                ffi::GL_UNIFORM_BUFFER,
                (padded.len() * 4) as isize,
                padded.as_ptr().cast(),
                ffi::GL_STREAM_DRAW,
            );
        }
    }

    fn encode_pass(
        &mut self,
        fbo: GLuint,
        (w, h): (u32, u32),
        depth_tex: Option<GLuint>,
        first: bool,
        batch: &[Ready],
    ) {
        let gl = &self.probe.gl;
        // SAFETY: active GLES 3.0 context; `fbo` and `depth_tex` are valid.
        unsafe {
            (gl.bind_framebuffer)(ffi::GL_FRAMEBUFFER, fbo);
            (gl.framebuffer_texture_2d)(
                ffi::GL_FRAMEBUFFER,
                ffi::GL_DEPTH_ATTACHMENT,
                ffi::GL_TEXTURE_2D,
                depth_tex.unwrap_or(0),
                0,
            );
            (gl.viewport)(0, 0, w as GLsizei, h as GLsizei);
            if first && depth_tex.is_some() {
                (gl.disable)(ffi::GL_SCISSOR_TEST);
                (gl.depth_mask)(ffi::GL_TRUE);
                (gl.clear_depthf)(1.0);
                (gl.clear)(ffi::GL_DEPTH_BUFFER_BIT);
            }
            if batch.is_empty() {
                return;
            }
            (gl.enable)(ffi::GL_SCISSOR_TEST);
            (gl.front_face)(self.front_face);
        }
        self.upload_batch_memory();
        for r in batch {
            if r.index_count <= 0 {
                continue;
            }
            self.upload_ubo(self.ubo_vsa, UBO_VSA_BINDING, &r.vsa, SA_UBO_VEC4S);
            self.upload_ubo(self.ubo_vinfo, UBO_VINFO_BINDING, &r.vinfo, INFO_UBO_VEC4S);
            self.upload_ubo(self.ubo_fsa, UBO_FSA_BINDING, &r.fsa, SA_UBO_VEC4S);
            self.upload_ubo(self.ubo_finfo, UBO_FINFO_BINDING, &r.finfo, INFO_UBO_VEC4S);
            // SAFETY: active GLES 3.0 context; all UBOs, textures, samplers, and IBO are bound.
            unsafe {
                (gl.use_program)(r.program);
                (gl.scissor)(r.scissor[0], r.scissor[1], r.scissor[2], r.scissor[3]);
                match r.cull {
                    1 => {
                        (gl.enable)(ffi::GL_CULL_FACE);
                        (gl.cull_face)(ffi::GL_BACK);
                    }
                    2 => {
                        (gl.enable)(ffi::GL_CULL_FACE);
                        (gl.cull_face)(ffi::GL_FRONT);
                    }
                    _ => (gl.disable)(ffi::GL_CULL_FACE),
                }
                match r.depth {
                    Some((func, write)) => {
                        (gl.enable)(ffi::GL_DEPTH_TEST);
                        (gl.depth_func)(compare(func));
                        (gl.depth_mask)(if write { ffi::GL_TRUE } else { ffi::GL_FALSE });
                    }
                    None => {
                        (gl.disable)(ffi::GL_DEPTH_TEST);
                        (gl.depth_mask)(ffi::GL_FALSE);
                    }
                }
                if let Some(b) = r.blend {
                    (gl.enable)(ffi::GL_BLEND);
                    let (cop, cs, cd) =
                        blend_func(b.color_func, b.color_src, b.color_dst, false)
                            .unwrap_or((ffi::GL_FUNC_ADD, ffi::GL_ONE, ffi::GL_ZERO));
                    let (aop, as_, ad) =
                        blend_func(b.alpha_func, b.alpha_src, b.alpha_dst, true)
                            .unwrap_or((ffi::GL_FUNC_ADD, ffi::GL_ONE, ffi::GL_ZERO));
                    (gl.blend_equation_separate)(cop, aop);
                    (gl.blend_func_separate)(cs, cd, as_, ad);
                    let flag = |bit: u8| if b.color_mask & bit != 0 { ffi::GL_TRUE } else { ffi::GL_FALSE };
                    (gl.color_mask)(flag(2), flag(4), flag(8), flag(1));
                } else {
                    (gl.disable)(ffi::GL_BLEND);
                    (gl.color_mask)(ffi::GL_TRUE, ffi::GL_TRUE, ffi::GL_TRUE, ffi::GL_TRUE);
                }
                for &(unit, tex, target, samp) in &r.textures {
                    (gl.active_texture)(ffi::GL_TEXTURE0 + unit);
                    (gl.bind_texture)(target, tex);
                    (gl.bind_sampler)(unit, samp);
                }
                (gl.draw_elements)(
                    ffi::GL_TRIANGLES,
                    r.index_count,
                    r.index_type,
                    r.index_offset as *const c_void,
                );
            }
        }
        unsafe {
            (gl.disable)(ffi::GL_SCISSOR_TEST);
            (gl.color_mask)(ffi::GL_TRUE, ffi::GL_TRUE, ffi::GL_TRUE, ffi::GL_TRUE);
            (gl.depth_mask)(ffi::GL_TRUE);
        }
    }

    fn reach(batch: &[Ready]) -> Option<Rect> {
        batch.iter().fold(None, |acc, r| {
            let s = r.scissor;
            union(
                acc,
                [
                    s[0] as usize,
                    s[1] as usize,
                    (s[0] + s[2]) as usize,
                    (s[1] + s[3]) as usize,
                ],
            )
        })
    }

    fn scene(
        &mut self,
        frame: &Frame,
        scene: &Scene,
        store: &dyn Store,
        outcome: &mut Outcome,
    ) -> Result<(), String> {
        let desc = scene.color;
        if desc.width == 0 || desc.height == 0 {
            return Err("no colour surface".into());
        }
        let (fbo, tw, th) = self.target(desc, frame.index)?;
        let depth_tex = scene.depth.is_some().then(|| {
            self.depth_texture(
                scale_dim(desc.width, self.scale_q),
                scale_dim(desc.height, self.scale_q),
            )
        });
        let mut copied = HashMap::new();
        let mut batch = Vec::new();
        let mut first = true;
        self.batch_data.clear();
        for draw in &scene.draws {
            if !batch.is_empty() && self.samples_surface(draw, desc.data, store) {
                if let Some(rect) = Self::reach(&batch) {
                    self.touched(desc.data, rect);
                }
                self.encode_pass(fbo, (tw, th), depth_tex, first, &batch);
                first = false;
                batch.clear();
                self.batch_data.clear();
                copied.clear();
            }
            let data = Data { draw, store };
            match self.ready(&data, scene, &mut copied, outcome) {
                Ok(r) => {
                    outcome.draws += 1;
                    batch.extend(r);
                }
                Err(e) => note(outcome, e),
            }
        }
        if let Some(rect) = Self::reach(&batch) {
            self.touched(desc.data, rect);
        }
        if first || !batch.is_empty() {
            self.encode_pass(fbo, (tw, th), depth_tex, first, &batch);
        }
        self.batch_data.clear();
        Ok(())
    }

    pub fn render(&mut self, frame: &Frame, store: &dyn Store) -> Outcome {
        self.make_offscreen_current();
        let expired: Vec<u32> = self
            .surfaces
            .iter()
            .filter(|&(_, s)| frame.index.saturating_sub(s.drawn) > surface_life())
            .map(|(&k, _)| k)
            .collect();
        let gl = &self.probe.gl;
        for k in expired {
            if let Some(s) = self.surfaces.remove(&k) {
                // SAFETY: active GLES 3.0 context.
                unsafe {
                    (gl.delete_framebuffers)(1, &s.fbo);
                    (gl.delete_textures)(1, &s.tex);
                }
            }
        }
        self.frame += 1;
        let mut outcome = Outcome::default();
        for scene in &frame.scenes {
            if let Err(e) = self.scene(frame, scene, store, &mut outcome) {
                note(&mut outcome, e);
            }
        }
        if let Some(f) = self.completed {
            f(frame.index);
        }
        outcome
    }

    pub fn render_and_present(
        &mut self,
        frame: &Frame,
        store: &dyn Store,
        display_address: u32,
        layer: &mut WindowLayerGles,
    ) -> (Outcome, Result<(), String>) {
        let outcome = self.render(frame, store);
        let shown = self.present(display_address, layer);
        (outcome, shown)
    }

    pub fn surfaces(&self) -> Vec<u32> {
        self.surfaces.keys().copied().collect()
    }

    pub fn read(&mut self, address: u32) -> Result<(u32, u32, Vec<u8>), String> {
        let s = self.surfaces.get(&address).ok_or("no surface")?;
        let (fbo, w, h, half) = (s.fbo, s.width, s.height, s.half);
        self.make_offscreen_current();
        let gl = &self.probe.gl;
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        // SAFETY: `fbo` is complete and `pixels` matches `w * h * (8 or 4)`.
        unsafe {
            (gl.bind_framebuffer)(ffi::GL_READ_FRAMEBUFFER, fbo);
            if half {
                let mut buf = vec![0u8; (w * h * 8) as usize];
                (gl.read_pixels)(
                    0,
                    0,
                    w as GLsizei,
                    h as GLsizei,
                    ffi::GL_RGBA,
                    ffi::GL_HALF_FLOAT,
                    buf.as_mut_ptr().cast(),
                );
                for p in buf.as_chunks::<8>().0 {
                    for c in 0..3 {
                        let v = texture::half(u16::from_le_bytes([p[2 * c], p[2 * c + 1]]));
                        rgb.push((v.clamp(0.0, 1.0) * 255.0).round() as u8);
                    }
                }
            } else {
                let mut buf = vec![0u8; (w * h * 4) as usize];
                (gl.read_pixels)(
                    0,
                    0,
                    w as GLsizei,
                    h as GLsizei,
                    ffi::GL_RGBA,
                    ffi::GL_UNSIGNED_BYTE,
                    buf.as_mut_ptr().cast(),
                );
                for p in buf.as_chunks::<4>().0 {
                    rgb.extend_from_slice(&p[..3]);
                }
            }
        }
        Ok((w, h, rgb))
    }

    pub fn set_overlay(&mut self, overlay: Option<Arc<Overlay>>) {
        self.overlay = overlay;
    }

    fn show_programs(&mut self) -> Result<&ShowPrograms, String> {
        if self.show.is_none() {
            let vstage = shader::translate(wgsl::SHOW, "vshow", naga::ShaderStage::Vertex, false)?;
            let vs = self.compile_gl_shader(ffi::GL_VERTEX_SHADER, &vstage.source)?;
            let build = |entry: &str| -> Result<GLuint, String> {
                let fstage = shader::translate(wgsl::SHOW, entry, naga::ShaderStage::Fragment, false)?;
                let fs = self.compile_gl_shader(ffi::GL_FRAGMENT_SHADER, &fstage.source)?;
                let prog = self.link_gl_program(vs, fs, &vstage, &fstage);
                // SAFETY: `fs` is attached and no longer needed on its own.
                unsafe { (self.probe.gl.delete_shader)(fs) };
                prog
            };
            let show = build("fshow")?;
            let back = build("fback")?;
            let over = build("fover")?;
            let gl = &self.probe.gl;
            let mut sampler = 0;
            // SAFETY: active GLES 3.0 context; `vs` already linked into all three programs.
            unsafe {
                (gl.delete_shader)(vs);
                (gl.gen_samplers)(1, &mut sampler);
                (gl.sampler_parameteri)(sampler, ffi::GL_TEXTURE_MIN_FILTER, ffi::GL_LINEAR);
                (gl.sampler_parameteri)(sampler, ffi::GL_TEXTURE_MAG_FILTER, ffi::GL_LINEAR);
                (gl.sampler_parameteri)(sampler, ffi::GL_TEXTURE_WRAP_S, ffi::GL_CLAMP_TO_EDGE);
                (gl.sampler_parameteri)(sampler, ffi::GL_TEXTURE_WRAP_T, ffi::GL_CLAMP_TO_EDGE);
            }
            self.show = Some(ShowPrograms {
                show,
                back,
                over,
                sampler,
            });
        }
        Ok(self.show.as_ref().expect("set above"))
    }

    fn overlay_texture(&mut self) -> Option<(GLuint, u32, u32, Vec<[u32; 4]>)> {
        let Some(overlay) = self.overlay.clone() else {
            if let Some((_, tex, _)) = self.overlay_tex.take() {
                unsafe { (self.probe.gl.delete_textures)(1, &tex) };
            }
            return None;
        };
        if let Some((shown, tex, rects)) = &self.overlay_tex
            && Arc::ptr_eq(shown, &overlay)
        {
            return Some((*tex, shown.width, shown.height, rects.clone()));
        }
        let (w, h) = (overlay.width.max(1), overlay.height.max(1));
        if overlay.pixels.len() < (w * h * 4) as usize {
            return None;
        }
        if let Some((_, old, _)) = self.overlay_tex.take() {
            unsafe { (self.probe.gl.delete_textures)(1, &old) };
        }
        let gl = &self.probe.gl;
        let mut tex = 0;
        // SAFETY: active GLES 3.0 context; `overlay.pixels` has at least `w * h * 4` bytes.
        unsafe {
            (gl.gen_textures)(1, &mut tex);
            (gl.bind_texture)(ffi::GL_TEXTURE_2D, tex);
            (gl.tex_image_2d)(
                ffi::GL_TEXTURE_2D,
                0,
                ffi::GL_RGBA8 as GLint,
                w as GLsizei,
                h as GLsizei,
                0,
                ffi::GL_RGBA,
                ffi::GL_UNSIGNED_BYTE,
                overlay.pixels.as_ptr().cast(),
            );
            (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_MIN_FILTER, ffi::GL_LINEAR);
            (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_MAG_FILTER, ffi::GL_LINEAR);
            (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_WRAP_S, ffi::GL_CLAMP_TO_EDGE);
            (gl.tex_parameteri)(ffi::GL_TEXTURE_2D, ffi::GL_TEXTURE_WRAP_T, ffi::GL_CLAMP_TO_EDGE);
        }
        let rects = visible_rects(&overlay);
        self.overlay_tex = Some((overlay, tex, rects.clone()));
        Some((tex, w, h, rects))
    }

    pub fn present(&mut self, address: u32, layer: &mut WindowLayerGles) -> Result<(), String> {
        let encoded = crate::layer::monotonic_ns();
        let game = self
            .surfaces
            .get(&address)
            .map(|s| (s.tex, f64::from(s.desc.width), f64::from(s.desc.height)));
        let Some((surface, ww, wh)) = layer.ensure(self.probe)? else {
            return Ok(());
        };
        // SAFETY: `surface` and `self.context` are live on `self.probe.display`.
        unsafe {
            if (self.probe.egl.make_current)(self.probe.display, surface, surface, self.context)
                == ffi::EGL_FALSE
            {
                return Err(format!("eglMakeCurrent window failed (0x{:x})", (self.probe.egl.get_error)()));
            }
            (self.probe.gl.bind_vertex_array)(self.vao);
        }
        let vsync = layer.vsync.load(Ordering::Relaxed);
        if layer.applied_vsync != Some(vsync) {
            // SAFETY: current surface & context are bound on this thread.
            unsafe {
                let _ = (self.probe.egl.swap_interval)(self.probe.display, i32::from(vsync));
            }
            layer.applied_vsync = Some(vsync);
        }
        self.show_programs()?;
        let overlay = self.overlay_texture();
        let show = self.show.as_ref().expect("set above");
        let gl = &self.probe.gl;
        let (ww_f, wh_f) = (f64::from(ww), f64::from(wh));
        // SAFETY: active GLES 3.0 context bound to window `surface` (FBO 0).
        unsafe {
            (gl.bind_framebuffer)(ffi::GL_FRAMEBUFFER, 0);
            (gl.disable)(ffi::GL_CULL_FACE);
            (gl.disable)(ffi::GL_DEPTH_TEST);
            (gl.depth_mask)(ffi::GL_FALSE);
            (gl.disable)(ffi::GL_BLEND);
            (gl.disable)(ffi::GL_SCISSOR_TEST);
            (gl.color_mask)(ffi::GL_TRUE, ffi::GL_TRUE, ffi::GL_TRUE, ffi::GL_TRUE);
            (gl.viewport)(0, 0, ww as GLsizei, wh as GLsizei);
            (gl.clear_color)(0.0, 0.0, 0.0, 1.0);
            (gl.clear)(ffi::GL_COLOR_BUFFER_BIT);
            if let Some((tex, gw, gh)) = game {
                (gl.active_texture)(ffi::GL_TEXTURE0);
                (gl.bind_texture)(ffi::GL_TEXTURE_2D, tex);
                (gl.bind_sampler)(0, show.sampler);
                let fit = divax_gfx::screen::fit();
                let rect = divax_gfx::screen::place(fit, (gw, gh), (ww_f, wh_f));
                if fit == divax_gfx::screen::Fit::Ambient {
                    let bars = divax_gfx::screen::bars(rect, (ww_f, wh_f));
                    if !bars.is_empty() {
                        let [zx, zy, zw, zh] =
                            divax_gfx::screen::place(divax_gfx::screen::Fit::Zoom, (gw, gh), (ww_f, wh_f));
                        let gl_zy = wh_f - (zy + zh);
                        (gl.viewport)(zx as GLint, gl_zy as GLint, zw as GLsizei, zh as GLsizei);
                        (gl.enable)(ffi::GL_SCISSOR_TEST);
                        (gl.use_program)(show.back);
                        for [bx, by, bw, bh] in bars {
                            let gl_by = wh as i32 - (by + bh) as i32;
                            (gl.scissor)(bx as GLint, gl_by, bw as GLsizei, bh as GLsizei);
                            (gl.draw_arrays)(ffi::GL_TRIANGLES, 0, 3);
                        }
                        (gl.disable)(ffi::GL_SCISSOR_TEST);
                    }
                }
                let gl_ry = wh_f - (rect[1] + rect[3]);
                (gl.viewport)(
                    rect[0] as GLint,
                    gl_ry as GLint,
                    rect[2] as GLsizei,
                    rect[3] as GLsizei,
                );
                (gl.use_program)(show.show);
                (gl.draw_arrays)(ffi::GL_TRIANGLES, 0, 3);
            }
            if let Some((tex, tw, th, rects)) = overlay {
                (gl.active_texture)(ffi::GL_TEXTURE0);
                (gl.bind_texture)(ffi::GL_TEXTURE_2D, tex);
                (gl.bind_sampler)(0, show.sampler);
                (gl.viewport)(0, 0, ww as GLsizei, wh as GLsizei);
                (gl.enable)(ffi::GL_BLEND);
                (gl.blend_equation_separate)(ffi::GL_FUNC_ADD, ffi::GL_FUNC_ADD);
                (gl.blend_func_separate)(
                    ffi::GL_ONE,
                    ffi::GL_ONE_MINUS_SRC_ALPHA,
                    ffi::GL_ONE,
                    ffi::GL_ONE_MINUS_SRC_ALPHA,
                );
                (gl.enable)(ffi::GL_SCISSOR_TEST);
                (gl.use_program)(show.over);
                let (sx, sy) = (ww_f / f64::from(tw), wh_f / f64::from(th));
                let edge = |v: u32, s: f64, limit: f64| (f64::from(v) * s).round().clamp(0.0, limit) as i32;
                for [x0, y0, x1, y1] in rects {
                    let sx0 = edge(x0, sx, ww_f);
                    let sy0 = edge(y0, sy, wh_f);
                    let sx1 = edge(x1, sx, ww_f);
                    let sy1 = edge(y1, sy, wh_f);
                    if sx1 > sx0 && sy1 > sy0 {
                        (gl.scissor)(sx0, wh as i32 - sy1, sx1 - sx0, sy1 - sy0);
                        (gl.draw_arrays)(ffi::GL_TRIANGLES, 0, 3);
                    }
                }
                (gl.disable)(ffi::GL_SCISSOR_TEST);
                (gl.disable)(ffi::GL_BLEND);
            }
            if (self.probe.egl.swap_buffers)(self.probe.display, surface) == ffi::EGL_FALSE {
                return Err(format!("eglSwapBuffers failed (0x{:x})", (self.probe.egl.get_error)()));
            }
        }
        VkLayer::shown(encoded);
        Ok(())
    }

    pub fn present_picture(
        &mut self,
        layer: &mut WindowLayerGles,
        draw: impl FnOnce(u32, u32) -> Vec<u8>,
    ) -> Result<(), String> {
        let encoded = crate::layer::monotonic_ns();
        let Some((surface, ww, wh)) = layer.ensure(self.probe)? else {
            return Ok(());
        };
        let pixels = draw(ww, wh);
        if pixels.len() < (ww * wh * 4) as usize {
            return Ok(());
        }
        // SAFETY: bind window surface and context.
        unsafe {
            if (self.probe.egl.make_current)(self.probe.display, surface, surface, self.context)
                == ffi::EGL_FALSE
            {
                return Err("eglMakeCurrent window failed".into());
            }
            (self.probe.gl.bind_vertex_array)(self.vao);
        }
        self.show_programs()?;
        let show = self.show.as_ref().expect("set above");
        let gl = &self.probe.gl;
        if self.pic_tex == 0 {
            unsafe { (gl.gen_textures)(1, &mut self.pic_tex) };
        }
        // SAFETY: active GLES 3.0 context; `pixels` has `ww * wh * 4` bytes.
        unsafe {
            (gl.active_texture)(ffi::GL_TEXTURE0);
            (gl.bind_texture)(ffi::GL_TEXTURE_2D, self.pic_tex);
            (gl.bind_sampler)(0, show.sampler);
            (gl.tex_image_2d)(
                ffi::GL_TEXTURE_2D,
                0,
                ffi::GL_RGBA8 as GLint,
                ww as GLsizei,
                wh as GLsizei,
                0,
                ffi::GL_RGBA,
                ffi::GL_UNSIGNED_BYTE,
                pixels.as_ptr().cast(),
            );
            (gl.bind_framebuffer)(ffi::GL_FRAMEBUFFER, 0);
            (gl.disable)(ffi::GL_CULL_FACE);
            (gl.disable)(ffi::GL_DEPTH_TEST);
            (gl.disable)(ffi::GL_BLEND);
            (gl.disable)(ffi::GL_SCISSOR_TEST);
            (gl.viewport)(0, 0, ww as GLsizei, wh as GLsizei);
            (gl.use_program)(show.over);
            (gl.draw_arrays)(ffi::GL_TRIANGLES, 0, 3);
            let _ = (self.probe.egl.swap_buffers)(self.probe.display, surface);
        }
        VkLayer::shown(encoded);
        Ok(())
    }

    pub fn finish(&mut self) {
        self.make_offscreen_current();
        // SAFETY: active GLES 3.0 context.
        unsafe { (self.probe.gl.finish)() };
    }

    pub fn forget_surfaces(&mut self) {
        self.destroy_surfaces();
    }

    fn destroy_surfaces(&mut self) {
        self.make_offscreen_current();
        let gl = &self.probe.gl;
        for (_, s) in self.surfaces.drain() {
            // SAFETY: active GLES 3.0 context.
            unsafe {
                (gl.delete_framebuffers)(1, &s.fbo);
                (gl.delete_textures)(1, &s.tex);
            }
        }
        for (_, d) in self.depths.drain() {
            unsafe { (gl.delete_textures)(1, &d) };
        }
        for (_, c) in self.copies.drain() {
            unsafe {
                (gl.delete_framebuffers)(1, &c.fbo);
                (gl.delete_textures)(1, &c.tex);
            }
        }
        self.stale.clear();
    }

    pub fn max_units() -> u32 {
        MAX_UNITS
    }
}

impl Drop for RendererGles {
    fn drop(&mut self) {
        self.make_offscreen_current();
        self.destroy_surfaces();
        let gl = &self.probe.gl;
        for (_, p) in self.programs.drain() {
            unsafe { (gl.delete_program)(p.program) };
        }
        for (_, s) in self.vstages.drain() {
            unsafe { (gl.delete_shader)(s.shader) };
        }
        for (_, s) in self.fstages.drain() {
            unsafe { (gl.delete_shader)(s.shader) };
        }
        for (_, s) in self.samplers.drain() {
            unsafe { (gl.delete_samplers)(1, &s) };
        }
        for (_, (t, _, _)) in self.textures.drain() {
            unsafe { (gl.delete_textures)(1, &t.id) };
        }
        if let Some(show) = self.show.take() {
            unsafe {
                (gl.delete_program)(show.show);
                (gl.delete_program)(show.back);
                (gl.delete_program)(show.over);
                (gl.delete_samplers)(1, &show.sampler);
            }
        }
        if let Some((_, tex, _)) = self.overlay_tex.take() {
            unsafe { (gl.delete_textures)(1, &tex) };
        }
        if self.pic_tex != 0 {
            unsafe { (gl.delete_textures)(1, &self.pic_tex) };
        }
        let ubos = [self.ubo_vsa, self.ubo_vinfo, self.ubo_fsa, self.ubo_finfo, self.idx_buf];
        unsafe {
            (gl.delete_textures)(1, &self.mem_tex);
            (gl.delete_buffers)(5, ubos.as_ptr());
            (gl.delete_vertex_arrays)(1, &self.vao);
            let _ = (self.probe.egl.make_current)(
                self.probe.display,
                ffi::EGL_NO_SURFACE,
                ffi::EGL_NO_SURFACE,
                ffi::EGL_NO_CONTEXT,
            );
            let _ = (self.probe.egl.destroy_surface)(self.probe.display, self.pbuffer);
            let _ = (self.probe.egl.destroy_context)(self.probe.display, self.context);
        }
        divax_gfx::shader_cache::flush_writes();
    }
}
