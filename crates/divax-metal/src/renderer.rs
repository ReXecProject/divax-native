//! The renderer.

use crate::WindowLayer;
use divax_gfx::gxp::{Category, Kind, Program};
use divax_gfx::msl::{self, Function};
use divax_gfx::raster::{SURFACE_LIFE, Store, secondary_attributes};
use divax_gfx::stream::{Blend, ColorSurface, Draw, Frame, Scene, Texture, VertexProgram};
use divax_gfx::texture;
use divax_gfx::usse::exec::Code;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;

type Object<T> = Retained<ProtocolObject<T>>;
type Tex = Object<dyn MTLTexture>;

/// What rendering a frame did.
#[derive(Default)]
pub struct Outcome {
    /// What was skipped or approximated, with how often.
    pub notes: BTreeMap<String, usize>,
    pub draws: usize,
    /// Shaders and pipelines compiled for it.
    pub compiled: usize,
}

/// A parsed program with its decoded instructions and precomputed sampler info.
struct Parsed {
    program: Program,
    primary: Code,
    secondary: Code,
    sampler_units: Vec<u32>,
    cubes: u32,
}

/// A compiled function and what it reads.
struct Compiled {
    function: Object<dyn MTLFunction>,
    info: Function,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct VertexKey {
    hash: u64,
    /// Attributes and streams, as plain numbers.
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

#[derive(Clone, PartialEq, Eq, Hash)]
struct PipelineKey {
    vertex: VertexKey,
    fragment: (u64, u32),
    blend: Option<[u8; 7]>,
    format: u32,
    depth: bool,
}

/// A colour surface.
struct Target {
    desc: ColorSurface,
    texture: Tex,
    /// The last frame that drew to it.
    drawn: u64,
}

/// Memory for one frame's buffers, reused when the GPU is done with that frame.
#[derive(Default)]
struct Arena {
    chunks: Vec<(Object<dyn MTLBuffer>, usize)>,
    current: usize,
    busy: Option<Object<dyn MTLCommandBuffer>>,
    /// Blobs already in it, by hash.
    blobs: HashMap<u64, (Object<dyn MTLBuffer>, usize)>,
}

const CHUNK: usize = 8 << 20;
/// Frames the CPU may be ahead of the GPU (triple buffered).
const IN_FLIGHT: usize = 3;
const CACHED_TEXTURES: usize = 1024;
const DEFAULT_MAX_TEXTURE_BYTES: usize = 256 << 20;
const DEFAULT_MAX_STATIC_BYTES: usize = 64 << 20;
const LOW_END_MAX_TEXTURE_BYTES: usize = 128 << 20;
const LOW_END_MAX_STATIC_BYTES: usize = 32 << 20;
const STATIC_BUFFER_THRESHOLD: usize = 4096;

struct CachedTex {
    texture: Tex,
    used: u64,
    bytes: usize,
}

struct StaticBuf {
    buffer: Object<dyn MTLBuffer>,
    used: u64,
    size: usize,
}

/// What the shader's `View` is.
#[repr(C)]
#[derive(Clone, Copy)]
struct View {
    offset: [f32; 3],
    scale: [f32; 3],
    size: [f32; 2],
    words: u32,
}

/// Fragment buffer 1 (`FragInfo` in MSL).
#[repr(C)]
#[derive(Clone, Copy)]
struct FragInfo {
    words: u32,
    inv_scale: f32,
}

/// A draw ready to encode.
struct Ready {
    pipeline: Object<dyn MTLRenderPipelineState>,
    vertex: Rc<Compiled>,
    fragment: Rc<Compiled>,
    vertex_sa: [u32; 256],
    fragment_sa: [u32; 256],
    view: View,
    vertex_uniforms: (Object<dyn MTLBuffer>, usize, u32),
    fragment_uniforms: (Object<dyn MTLBuffer>, usize, u32),
    streams: Vec<(u32, Object<dyn MTLBuffer>, usize)>,
    textures: Vec<(u32, Tex, Object<dyn MTLSamplerState>)>,
    depth: Option<Object<dyn MTLDepthStencilState>>,
    cull: MTLCullMode,
    scissor: MTLScissorRect,
    indices: (Object<dyn MTLBuffer>, usize, MTLIndexType, usize),
}

pub struct Renderer {
    device: Object<dyn MTLDevice>,
    queue: Object<dyn MTLCommandQueue>,
    programs: HashMap<u64, Result<Rc<Parsed>, String>>,
    vertex: HashMap<VertexKey, Result<Rc<Compiled>, String>>,
    fragment: HashMap<(u64, u32), Result<Rc<Compiled>, String>>,
    pipelines: HashMap<PipelineKey, Result<Object<dyn MTLRenderPipelineState>, String>>,
    depth_states: HashMap<(u32, bool), Object<dyn MTLDepthStencilState>>,
    samplers: HashMap<(bool, u32, u32), Object<dyn MTLSamplerState>>,
    textures: HashMap<(u64, Texture), CachedTex>,
    texture_bytes: usize,
    max_texture_bytes: usize,
    static_buffers: HashMap<(u64, usize), StaticBuf>,
    seen_static: HashSet<(u64, usize)>,
    static_bytes: usize,
    max_static_bytes: usize,
    /// Copies of surfaces a scene samples at another size or while drawing to them.
    copies: HashMap<(u32, u32, u32, u32), Tex>,
    depths: HashMap<(u32, u32), Tex>,
    surfaces: BTreeMap<u32, Target>,
    arenas: [Arena; IN_FLIGHT],
    frame: usize,
    scale: u32,
    show: Option<Object<dyn MTLRenderPipelineState>>,
}

fn note(outcome: &mut Outcome, text: String) {
    *outcome.notes.entry(text).or_default() += 1;
}

/// The Metal format a colour surface is kept in.
fn surface_format(format: u32) -> Option<MTLPixelFormat> {
    match format {
        0 => Some(MTLPixelFormat::RGBA8Unorm),
        0x0100_0000 => Some(MTLPixelFormat::RGBA16Float),
        _ => None,
    }
}

fn blend_factor(code: u8) -> Option<MTLBlendFactor> {
    Some(match code {
        0 => MTLBlendFactor::Zero,
        1 => MTLBlendFactor::One,
        2 => MTLBlendFactor::SourceColor,
        3 => MTLBlendFactor::OneMinusSourceColor,
        4 => MTLBlendFactor::SourceAlpha,
        5 => MTLBlendFactor::OneMinusSourceAlpha,
        6 => MTLBlendFactor::DestinationColor,
        7 => MTLBlendFactor::OneMinusDestinationColor,
        8 => MTLBlendFactor::DestinationAlpha,
        9 => MTLBlendFactor::OneMinusDestinationAlpha,
        10 => MTLBlendFactor::SourceAlphaSaturated,
        _ => return None,
    })
}

/// The operation and its factors; none means the source as it is.
fn blend_func(
    func: u8,
    src: u8,
    dst: u8,
) -> Option<(MTLBlendOperation, MTLBlendFactor, MTLBlendFactor)> {
    let op = match func {
        1 => MTLBlendOperation::Add,
        2 => MTLBlendOperation::Subtract,
        3 => MTLBlendOperation::ReverseSubtract,
        4 => MTLBlendOperation::Min,
        5 => MTLBlendOperation::Max,
        _ => {
            return Some((
                MTLBlendOperation::Add,
                MTLBlendFactor::One,
                MTLBlendFactor::Zero,
            ));
        }
    };
    Some((op, blend_factor(src)?, blend_factor(dst)?))
}

fn compare(func: u32) -> MTLCompareFunction {
    match func >> 22 {
        0 => MTLCompareFunction::Never,
        1 => MTLCompareFunction::Less,
        2 => MTLCompareFunction::Equal,
        3 => MTLCompareFunction::LessEqual,
        4 => MTLCompareFunction::Greater,
        5 => MTLCompareFunction::NotEqual,
        6 => MTLCompareFunction::GreaterEqual,
        _ => MTLCompareFunction::Always,
    }
}

fn bytes_of<T: Copy>(v: &T) -> NonNull<c_void> {
    NonNull::from(v).cast()
}

impl Arena {
    /// Wait until the GPU is done with it and start over.
    fn reset(&mut self) {
        if let Some(b) = self.busy.take() {
            b.waitUntilCompleted();
        }
        self.blobs.clear();
        self.current = 0;
        for (_, used) in &mut self.chunks {
            *used = 0;
        }
    }

    fn alloc(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        data: &[u8],
    ) -> Result<(Object<dyn MTLBuffer>, usize), String> {
        // Uniform reads are whole words; leave room after the last one.
        let size = data.len().next_multiple_of(4).max(16);
        while let Some((buffer, used)) = self.chunks.get_mut(self.current) {
            let at = used.next_multiple_of(256);
            if at + size <= buffer.length() {
                *used = at + size;
                // SAFETY: shared memory of `length` bytes; the range was just checked, and the GPU
                // is not reading it (the arena was reset after its last frame completed).
                unsafe {
                    let to = buffer.contents().as_ptr().cast::<u8>().add(at);
                    std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len());
                }
                return Ok((buffer.clone(), at));
            }
            self.current += 1;
        }
        let buffer = device
            .newBufferWithLength_options(size.max(CHUNK), MTLResourceOptions::StorageModeShared)
            .ok_or("GPU belleği ayrılamadı")?;
        self.chunks.push((buffer, 0));
        self.current = self.chunks.len() - 1;
        self.alloc(device, data)
    }
}

/// The data of a draw.
struct Data<'a> {
    draw: &'a Draw,
    store: &'a dyn Store,
}

impl Data<'_> {
    /// The blob holding `address`, and the offset in it.
    fn find(&self, address: u32, size: u32) -> Option<(u64, usize)> {
        self.draw.data.iter().find_map(|b| {
            let at = address.checked_sub(b.address)?;
            (at.checked_add(size)? <= b.size).then_some((b.hash, at as usize))
        })
    }
}

/// Fill a texture with zeros.
fn black(
    texture: &ProtocolObject<dyn MTLTexture>,
    commands: &ProtocolObject<dyn MTLCommandBuffer>,
) -> Result<(), String> {
    let pass = MTLRenderPassDescriptor::new();
    // SAFETY: attachment 0 always exists.
    let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    color.setTexture(Some(texture));
    color.setLoadAction(MTLLoadAction::Clear);
    color.setClearColor(MTLClearColor {
        red: 0.0,
        green: 0.0,
        blue: 0.0,
        alpha: 0.0,
    });
    color.setStoreAction(MTLStoreAction::Store);
    commands
        .renderCommandEncoderWithDescriptor(&pass)
        .ok_or("temizleme kodlayıcısı yok")?
        .endEncoding();
    Ok(())
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        let device = MTLCreateSystemDefaultDevice().ok_or("Metal aygıtı yok")?;
        let queue = device.newCommandQueue().ok_or("Metal kuyruğu yok")?;
        Ok(Self {
            device,
            queue,
            programs: HashMap::new(),
            vertex: HashMap::new(),
            fragment: HashMap::new(),
            pipelines: HashMap::new(),
            depth_states: HashMap::new(),
            samplers: HashMap::new(),
            textures: HashMap::new(),
            texture_bytes: 0,
            max_texture_bytes: DEFAULT_MAX_TEXTURE_BYTES,
            static_buffers: HashMap::new(),
            seen_static: HashSet::new(),
            static_bytes: 0,
            max_static_bytes: DEFAULT_MAX_STATIC_BYTES,
            copies: HashMap::new(),
            depths: HashMap::new(),
            surfaces: BTreeMap::new(),
            arenas: Default::default(),
            frame: 0,
            scale: 1,
            show: None,
        })
    }

    /// Tune GPU cache budgets for low-memory / entry-level Macs.
    pub fn set_low_end(&mut self, low_end: bool) {
        if low_end {
            self.max_texture_bytes = LOW_END_MAX_TEXTURE_BYTES;
            self.max_static_bytes = LOW_END_MAX_STATIC_BYTES;
        } else {
            self.max_texture_bytes = DEFAULT_MAX_TEXTURE_BYTES;
            self.max_static_bytes = DEFAULT_MAX_STATIC_BYTES;
        }
    }

    /// Current internal render scale (`1..=6`).
    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// Set the internal render scale (`1..=6`), reallocating render targets on change.
    pub fn set_scale(&mut self, scale: u32) {
        let scale = scale.clamp(1, 6);
        if self.scale != scale {
            self.scale = scale;
            self.surfaces.clear();
            self.depths.clear();
            self.copies.clear();
        }
    }

    pub fn device_name(&self) -> String {
        self.device.name().to_string()
    }

    /// Compile MSL; the function `name` of it.
    pub fn compile(&self, source: &str, name: &str) -> Result<Object<dyn MTLFunction>, String> {
        let options = MTLCompileOptions::new();
        // As the interpreter computes: no reordering, and NaN and infinity kept.
        options.setMathMode(MTLMathMode::Safe);
        let library = self
            .device
            .newLibraryWithSource_options_error(&NSString::from_str(source), Some(&options))
            .map_err(|e| format!("gölgelendirici: {}", e.localizedDescription()))?;
        library
            .newFunctionWithName(&NSString::from_str(name))
            .ok_or_else(|| format!("{name} yok"))
    }

    fn parsed(&mut self, hash: u64, store: &dyn Store) -> Result<Rc<Parsed>, String> {
        if let Some(p) = self.programs.get(&hash) {
            return p.clone();
        }
        let bytes = store.program(hash).ok_or("program yok")?;
        let parse = || -> Result<Rc<Parsed>, String> {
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
            Ok(Rc::new(Parsed {
                program,
                primary,
                secondary,
                sampler_units,
                cubes,
            }))
        };
        let p = parse();
        self.programs.insert(hash, p.clone());
        p
    }

    fn texture(
        &self,
        format: MTLPixelFormat,
        width: u32,
        height: u32,
        usage: MTLTextureUsage,
        storage: MTLStorageMode,
    ) -> Result<Tex, String> {
        // SAFETY: plain sizes; Metal validates them.
        let d = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format,
                width.max(1) as usize,
                height.max(1) as usize,
                false,
            )
        };
        d.setUsage(usage);
        d.setStorageMode(storage);
        self.device
            .newTextureWithDescriptor(&d)
            .ok_or_else(|| "GPU dokusu ayrılamadı".to_string())
    }

    fn sampler(&mut self, t: &Texture) -> Result<Object<dyn MTLSamplerState>, String> {
        let key = (t.mag_filter != 0, t.u_addr, t.v_addr);
        if let Some(s) = self.samplers.get(&key) {
            return Ok(s.clone());
        }
        let d = MTLSamplerDescriptor::new();
        let filter = if key.0 {
            MTLSamplerMinMagFilter::Linear
        } else {
            MTLSamplerMinMagFilter::Nearest
        };
        d.setMinFilter(filter);
        d.setMagFilter(filter);
        let wrap = |mode| match mode {
            0 => MTLSamplerAddressMode::Repeat,
            1 => MTLSamplerAddressMode::MirrorRepeat,
            _ => MTLSamplerAddressMode::ClampToEdge,
        };
        d.setSAddressMode(wrap(key.1));
        d.setTAddressMode(wrap(key.2));
        let s = self
            .device
            .newSamplerStateWithDescriptor(&d)
            .ok_or("örnekleyici yok")?;
        self.samplers.insert(key, s.clone());
        Ok(s)
    }

    /// A texture in memory, decoded (or raw-unswizzled for BC1/BC2/BC3) and uploaded.
    fn uploaded(&mut self, t: &Texture, data: &Data) -> Result<Tex, String> {
        let size = texture::top_level_size(t).map_err(|e| e.to_string())?;
        let (hash, at) = data
            .find(t.data, size)
            .filter(|(_, at)| *at == 0)
            .ok_or("doku verisi yok")?;
        let now = self.frame as u64;
        if let Some(found) = self.textures.get_mut(&(hash, *t)) {
            found.used = now;
            return Ok(found.texture.clone());
        }
        let bytes = data.store.blob(hash).ok_or("doku verisi yok")?;
        let slice = &bytes[at..];
        let base = t.format >> 24;
        let swiz = (t.format >> 12) & 7;
        let cube = t.is_cube();
        let faces = if cube { 6 } else { 1 };
        let hw_bc = if swiz == 0
            && t.width >= 4
            && t.height >= 4
            && t.width.is_multiple_of(4)
            && t.height.is_multiple_of(4)
        {
            match base {
                texture::UBC1 => Some((MTLPixelFormat::BC1_RGBA, 8usize)),
                texture::UBC2 => Some((MTLPixelFormat::BC2_RGBA, 16usize)),
                texture::UBC3 => Some((MTLPixelFormat::BC3_RGBA, 16usize)),
                _ => None,
            }
        } else {
            None
        };
        let (format, raw, row) = if let Some((fmt, block_bytes)) = hw_bc {
            let raw = texture::unswizzle_bc(t, slice).map_err(|e| e.to_string())?;
            let row = (t.width as usize / 4) * block_bytes;
            (fmt, raw, row)
        } else if base == texture::F16X4 {
            let raw = texture::decode_f16x4(t, slice).map_err(|e| e.to_string())?;
            let row = t.width as usize * 8;
            (MTLPixelFormat::RGBA16Float, raw, row)
        } else {
            let raw = texture::decode_rgba8(t, slice).map_err(|e| e.to_string())?;
            let row = t.width as usize * 4;
            (MTLPixelFormat::RGBA8Unorm, raw, row)
        };
        let made = if cube {
            // SAFETY: a plain size; Metal validates it.
            let d = unsafe {
                MTLTextureDescriptor::textureCubeDescriptorWithPixelFormat_size_mipmapped(
                    format,
                    t.width as usize,
                    false,
                )
            };
            d.setUsage(MTLTextureUsage::ShaderRead);
            d.setStorageMode(MTLStorageMode::Shared);
            if t.width != t.height {
                return Err("küp yüzü kare değil".into());
            }
            self.device
                .newTextureWithDescriptor(&d)
                .ok_or("GPU dokusu ayrılamadı")?
        } else {
            self.texture(
                format,
                t.width,
                t.height,
                MTLTextureUsage::ShaderRead,
                MTLStorageMode::Shared,
            )?
        };
        let tex_bytes = raw.len();
        let face = tex_bytes / faces;
        for (slice_idx, pixels) in raw.chunks_exact(face.max(1)).enumerate() {
            // SAFETY: `pixels` holds the whole first level of the texture or of one face.
            unsafe {
                made.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                    region(t.width, t.height),
                    0,
                    slice_idx,
                    NonNull::new(pixels.as_ptr().cast_mut())
                        .ok_or("boş doku")?
                        .cast(),
                    row,
                    face,
                );
            }
        }
        self.texture_bytes += tex_bytes;
        if self.texture_bytes > self.max_texture_bytes || self.textures.len() >= CACHED_TEXTURES {
            let mut order: Vec<((u64, Texture), u64, usize)> = self
                .textures
                .iter()
                .map(|(&k, v)| (k, v.used, v.bytes))
                .collect();
            order.sort_by_key(|x| x.1);
            let target_bytes = self.max_texture_bytes * 3 / 4;
            let target_count = CACHED_TEXTURES * 3 / 4;
            for (k, _, b) in order {
                if self.texture_bytes <= target_bytes && self.textures.len() < target_count {
                    break;
                }
                if self.textures.remove(&k).is_some() {
                    self.texture_bytes = self.texture_bytes.saturating_sub(b);
                }
            }
        }
        self.textures.insert(
            (hash, *t),
            CachedTex {
                texture: made.clone(),
                used: now,
                bytes: tex_bytes,
            },
        );
        Ok(made)
    }

    /// What a texture binding samples: a surface drawn earlier when there is one at its address
    /// (copied if its size differs, or if it is the one being drawn to), else its memory.
    fn bound(
        &mut self,
        t: &Texture,
        target: u32,
        data: &Data,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        copied: &mut HashMap<(u32, u32, u32), Tex>,
    ) -> Result<Tex, String> {
        let Some(s) = self.surfaces.get(&t.data) else {
            return self.uploaded(t, data);
        };
        if t.data != target && (t.width, t.height) == (s.desc.width, s.desc.height) {
            return Ok(s.texture.clone());
        }
        let (source, desc) = (s.texture.clone(), s.desc);
        // One copy per scene: everything it samples is as it was when the scene began.
        let key = (t.data, t.width, t.height);
        if let Some(c) = copied.get(&key) {
            return Ok(c.clone());
        }
        let full = (t.data, t.width, t.height, desc.format);
        let copy = match self.copies.get(&full) {
            Some(c) => c.clone(),
            None => {
                let c = self.texture(
                    source.pixelFormat(),
                    t.width * self.scale,
                    t.height * self.scale,
                    MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
                    MTLStorageMode::Private,
                )?;
                // The copy may be larger than the surface.
                black(&c, commands)?;
                self.copies.insert(full, c.clone());
                c
            }
        };
        let blit = commands
            .blitCommandEncoder()
            .ok_or("kopya kodlayıcısı yok")?;
        // SAFETY: the region lies inside both textures.
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &source, 0, 0, MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize {
                    width: (t.width.min(desc.width) * self.scale) as usize,
                    height: (t.height.min(desc.height) * self.scale) as usize,
                    depth: 1,
                },
                &copy, 0, 0, MTLOrigin { x: 0, y: 0, z: 0 },
            );
        }
        blit.endEncoding();
        copied.insert(key, copy.clone());
        Ok(copy)
    }

    fn pipeline(
        &mut self,
        key: PipelineKey,
        vertex: &Compiled,
        fragment: &Compiled,
        blend: Option<Blend>,
        outcome: &mut Outcome,
    ) -> Result<Object<dyn MTLRenderPipelineState>, String> {
        if let Some(p) = self.pipelines.get(&key) {
            return p.clone();
        }
        outcome.compiled += 1;
        let build = || -> Result<Object<dyn MTLRenderPipelineState>, String> {
            let d = MTLRenderPipelineDescriptor::new();
            d.setVertexFunction(Some(&vertex.function));
            d.setFragmentFunction(Some(&fragment.function));
            // SAFETY: attachment 0 always exists.
            let c = unsafe { d.colorAttachments().objectAtIndexedSubscript(0) };
            c.setPixelFormat(surface_format(key.format).ok_or("yüzey biçimi")?);
            if key.depth {
                d.setDepthAttachmentPixelFormat(MTLPixelFormat::Depth32Float);
            }
            if let Some(b) = blend {
                let mut mask = MTLColorWriteMask::empty();
                for (bit, channel) in [
                    (1, MTLColorWriteMask::Alpha),
                    (2, MTLColorWriteMask::Red),
                    (4, MTLColorWriteMask::Green),
                    (8, MTLColorWriteMask::Blue),
                ] {
                    if b.color_mask & bit != 0 {
                        mask |= channel;
                    }
                }
                c.setWriteMask(mask);
                let none = || "karıştırma çarpanı".to_string();
                let (op, s, dst) =
                    blend_func(b.color_func, b.color_src, b.color_dst).ok_or_else(none)?;
                c.setRgbBlendOperation(op);
                c.setSourceRGBBlendFactor(s);
                c.setDestinationRGBBlendFactor(dst);
                let (op, s, dst) =
                    blend_func(b.alpha_func, b.alpha_src, b.alpha_dst).ok_or_else(none)?;
                c.setAlphaBlendOperation(op);
                c.setSourceAlphaBlendFactor(s);
                c.setDestinationAlphaBlendFactor(dst);
                c.setBlendingEnabled(true);
            }
            self.device
                .newRenderPipelineStateWithDescriptor_error(&d)
                .map_err(|e| format!("işlem hattı: {}", e.localizedDescription()))
        };
        let p = build();
        self.pipelines.insert(key, p.clone());
        p
    }

    fn blob(
        &mut self,
        data: &Data,
        address: u32,
        size: u32,
        what: &str,
    ) -> Result<(Object<dyn MTLBuffer>, usize), String> {
        let missing = || format!("{what} verisi yok");
        let (hash, at) = data.find(address, size).ok_or_else(missing)?;
        let frame_idx = self.frame % IN_FLIGHT;
        if let Some((b, offset)) = self.arenas[frame_idx].blobs.get(&hash) {
            return Ok((b.clone(), offset + at));
        }
        let bytes = data.store.blob(hash).ok_or_else(missing)?;
        let len = bytes.len();
        if len >= STATIC_BUFFER_THRESHOLD {
            let now = self.frame as u64;
            let key = (hash, len);
            if let Some(sb) = self.static_buffers.get_mut(&key) {
                sb.used = now;
                return Ok((sb.buffer.clone(), at));
            }
            // Only promote buffers seen on at least two draws/frames so dynamic per-frame vertex
            // or uniform buffers stream through the ring arena without thrashing static caches.
            let first_seen = self.seen_static.insert(key);
            if self.seen_static.len() > 2048 {
                self.seen_static.clear();
            }
            if !first_seen {
                let buf = self
                    .device
                    .newBufferWithLength_options(len.max(16), MTLResourceOptions::StorageModeShared)
                    .ok_or("GPU belleği ayrılamadı")?;
                // SAFETY: shared buffer of `len` bytes just allocated; copy `bytes` into it.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        buf.contents().as_ptr().cast::<u8>(),
                        len,
                    );
                }
                self.static_bytes += len;
                if self.static_bytes > self.max_static_bytes {
                    let mut order: Vec<((u64, usize), u64, usize)> = self
                        .static_buffers
                        .iter()
                        .map(|(&k, v)| (k, v.used, v.size))
                        .collect();
                    order.sort_by_key(|x| x.1);
                    let target = self.max_static_bytes * 3 / 4;
                    for (k, _, sz) in order {
                        if self.static_bytes <= target {
                            break;
                        }
                        if self.static_buffers.remove(&k).is_some() {
                            self.static_bytes = self.static_bytes.saturating_sub(sz);
                        }
                    }
                }
                self.static_buffers.insert(
                    key,
                    StaticBuf {
                        buffer: buf.clone(),
                        used: now,
                        size: len,
                    },
                );
                return Ok((buf, at));
            }
        }
        let arena = &mut self.arenas[frame_idx];
        let (b, offset) = arena.alloc(&self.device, &bytes)?;
        arena.blobs.insert(hash, (b.clone(), offset));
        Ok((b, offset + at))
    }

    fn upload(&mut self, data: &[u8]) -> Result<(Object<dyn MTLBuffer>, usize), String> {
        self.arenas[self.frame % IN_FLIGHT].alloc(&self.device, data)
    }

    /// A draw's indices as a triangle list.
    fn indices(
        &mut self,
        data: &Data,
    ) -> Result<(Object<dyn MTLBuffer>, usize, MTLIndexType, usize), String> {
        let draw = data.draw;
        let wide = draw.index_format != 0;
        let size = draw.index_count * if wide { 4 } else { 2 };
        if draw.primitive >> 26 == 0 {
            let (b, at) = self.blob(data, draw.indices, size, "indeks")?;
            let ty = if wide {
                MTLIndexType::UInt32
            } else {
                MTLIndexType::UInt16
            };
            return Ok((b, at, ty, draw.index_count as usize / 3 * 3));
        }
        let missing = "indeks verisi yok";
        let (hash, at) = data.find(draw.indices, size).ok_or(missing)?;
        let bytes = data.store.blob(hash).ok_or(missing)?;
        let bytes = &bytes[at..at + size as usize];
        let index: Vec<u32> = if wide {
            let words = bytes.as_chunks::<4>().0;
            words.iter().map(|b| u32::from_le_bytes(*b)).collect()
        } else {
            let halves = bytes.as_chunks::<2>().0;
            halves
                .iter()
                .map(|b| u32::from(u16::from_le_bytes(*b)))
                .collect()
        };
        let mut list: Vec<u8> = Vec::with_capacity(index.len() * 12);
        for i in 2..index.len() {
            let tri = match draw.primitive >> 26 {
                3 if i % 2 == 0 => [index[i - 2], index[i - 1], index[i]],
                3 => [index[i - 1], index[i - 2], index[i]],
                4 => [index[0], index[i - 1], index[i]],
                other => return Err(format!("ilkel türü {other}")),
            };
            list.extend(tri.iter().flat_map(|v| v.to_le_bytes()));
        }
        let count = list.len() / 4;
        let (b, at) = self.upload(&list)?;
        Ok((b, at, MTLIndexType::UInt32, count))
    }

    fn ready(
        &mut self,
        data: &Data,
        scene: &Scene,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        copied: &mut HashMap<(u32, u32, u32), Tex>,
        outcome: &mut Outcome,
    ) -> Result<Option<Ready>, String> {
        let (draw, desc) = (data.draw, scene.color);
        let vp = draw.vertex.as_ref().ok_or("köşe programı yok")?;
        let fp = draw.fragment.as_ref().ok_or("parça programı yok")?;
        let view = draw.state.viewport;
        if !view.enabled {
            return Err("görünüm alanı yok".into());
        }
        // The drawable rectangle: the surface, and the clip region when everything outside goes.
        let (mut left, mut top, mut right, mut bottom) = (0, 0, desc.width, desc.height);
        match draw.state.region_clip {
            (0x8000_0000, [x0, y0, x1, y1]) => {
                left = x0;
                top = y0;
                right = right.min(x1.saturating_add(1));
                bottom = bottom.min(y1.saturating_add(1));
            }
            (0, _) => {}
            (mode, _) => return Err(format!("bölge kırpma kipi 0x{mode:x}")),
        }
        if left >= right || top >= bottom || draw.index_count < 3 {
            return Ok(None);
        }
        let vs = self.parsed(vp.hash, data.store)?;
        let fs = self.parsed(fp.hash, data.store)?;
        if fs.program.kind != Kind::Fragment {
            return Err("parça programı değil".into());
        }
        // The textures the fragment program names (precomputed in `Parsed`).
        let mut textures = Vec::with_capacity(fs.sampler_units.len());
        let mut natural = 0;
        for &unit in &fs.sampler_units {
            let t = draw
                .textures
                .iter()
                .find(|(u, _)| *u == unit)
                .map(|(_, t)| *t)
                .ok_or(format!("doku birimi {unit} boş"))?;
            let bound = self
                .bound(&t, desc.data, data, commands, copied)
                .map_err(|e| format!("doku {unit}: {e}"))?;
            if t.format >> 24 == texture::F16X4 {
                natural |= 1 << unit;
            }
            if (fs.cubes >> unit & 1 != 0) != t.is_cube() {
                return Err(format!("doku {unit}: küp beklentisi uyuşmuyor"));
            }
            textures.push((unit, bound, self.sampler(&t)?));
        }
        let vertex_key = VertexKey::new(vp);
        let vertex = match self.vertex.get(&vertex_key) {
            Some(f) => f.clone(),
            None => {
                outcome.compiled += 1;
                let f = msl::vertex(&vs.program, &vs.primary, vp).and_then(|info| {
                    let function = self.compile(&info.source, "vmain")?;
                    Ok(Rc::new(Compiled { function, info }))
                });
                self.vertex.insert(vertex_key.clone(), f.clone());
                f
            }
        }
        .map_err(|e| format!("köşe {:016x}: {e}", vp.hash))?;
        let fragment_key = (fp.hash, natural);
        let fragment = match self.fragment.get(&fragment_key) {
            Some(f) => f.clone(),
            None => {
                outcome.compiled += 1;
                let f = msl::fragment(&fs.program, &fs.primary, natural).and_then(|info| {
                    let function = self.compile(&info.source, "fmain")?;
                    Ok(Rc::new(Compiled { function, info }))
                });
                self.fragment.insert(fragment_key, f.clone());
                f
            }
        }
        .map_err(|e| format!("parça {:016x}: {e}", fp.hash))?;
        let key = PipelineKey {
            vertex: vertex_key,
            fragment: fragment_key,
            blend: fp.blend.map(|b| {
                [
                    b.color_mask,
                    b.color_func,
                    b.alpha_func,
                    b.color_src,
                    b.color_dst,
                    b.alpha_src,
                    b.alpha_dst,
                ]
            }),
            format: desc.format,
            depth: scene.depth.is_some(),
        };
        let pipeline = self.pipeline(key, &vertex, &fragment, fp.blend, outcome)?;
        type PreparedAttributes = ([u32; 256], (Object<dyn MTLBuffer>, usize, u32));
        let mut attributes =
            |parsed: &Parsed, (address, size): (u32, u32)| -> Result<PreparedAttributes, String> {
                let size = size & !3;
                if size == 0 {
                    let (b, at) = self.upload(&[0; 16])?;
                    let sa = secondary_attributes(&parsed.program, &parsed.secondary, &[])?;
                    return Ok((sa, (b, at, 0)));
                }
                let missing = "uniform verisi yok";
                let (hash, at) = data.find(address, size).ok_or(missing)?;
                let bytes = data.store.blob(hash).ok_or(missing)?;
                let uniforms = &bytes[at..at + size as usize];
                let sa = secondary_attributes(&parsed.program, &parsed.secondary, uniforms)?;
                let (b, at) = self.blob(data, address, size, "uniform")?;
                Ok((sa, (b, at, size / 4)))
            };
        let (vertex_sa, vertex_uniforms) = attributes(&vs, draw.vertex_uniforms)?;
        let (fragment_sa, fragment_uniforms) = attributes(&fs, draw.fragment_uniforms)?;
        let mut stream_mask = 0u16;
        let mut extra_streams = BTreeSet::new();
        for a in &vp.attributes {
            let s = u32::from(a.stream);
            if s < 16 {
                stream_mask |= 1u16 << s;
            } else {
                extra_streams.insert(s);
            }
        }
        let mut streams =
            Vec::with_capacity(stream_mask.count_ones() as usize + extra_streams.len());
        let mut attach_stream = |stream: u32| -> Result<(), String> {
            let address = draw
                .vertex_streams
                .iter()
                .find(|(i, _)| *i == stream)
                .map(|(_, address)| *address)
                .ok_or("akış bağlı değil")?;
            let (b, at) = self.blob(data, address, 1, "köşe")?;
            streams.push((stream, b, at));
            Ok(())
        };
        while stream_mask != 0 {
            let s = stream_mask.trailing_zeros();
            attach_stream(s)?;
            stream_mask &= stream_mask - 1;
        }
        for s in extra_streams {
            attach_stream(s)?;
        }
        let depth = if scene.depth.is_some() {
            let key = (draw.state.depth_func, draw.state.depth_write);
            let state = match self.depth_states.get(&key) {
                Some(s) => s.clone(),
                None => {
                    let d = MTLDepthStencilDescriptor::new();
                    d.setDepthCompareFunction(compare(key.0));
                    d.setDepthWriteEnabled(key.1);
                    let s = self
                        .device
                        .newDepthStencilStateWithDescriptor(&d)
                        .ok_or("derinlik durumu")?;
                    self.depth_states.insert(key, s.clone());
                    s
                }
            };
            Some(state)
        } else {
            None
        };
        let indices = self.indices(data)?;
        Ok(Some(Ready {
            pipeline,
            vertex,
            fragment,
            vertex_sa,
            fragment_sa,
            view: View {
                offset: view.offset,
                scale: view.scale,
                size: [desc.width as f32, desc.height as f32],
                words: vertex_uniforms.2,
            },
            vertex_uniforms,
            fragment_uniforms,
            streams,
            textures,
            depth,
            // Clockwise on screen is the back face for 1, the front for 2.
            cull: match draw.state.cull_mode {
                1 => MTLCullMode::Back,
                2 => MTLCullMode::Front,
                _ => MTLCullMode::None,
            },
            scissor: MTLScissorRect {
                x: (left * self.scale) as usize,
                y: (top * self.scale) as usize,
                width: ((right - left) * self.scale) as usize,
                height: ((bottom - top) * self.scale) as usize,
            },
            indices,
        }))
    }

    fn target(
        &mut self,
        desc: ColorSurface,
        frame: u64,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<Tex, String> {
        let format =
            surface_format(desc.format).ok_or(format!("yüzey biçimi 0x{:08x}", desc.format))?;
        if let Some(s) = self.surfaces.get_mut(&desc.data)
            && (s.desc.width, s.desc.height, s.desc.format)
                == (desc.width, desc.height, desc.format)
        {
            s.drawn = frame;
            s.desc = desc;
            return Ok(s.texture.clone());
        }
        let texture = self.texture(
            format,
            desc.width * self.scale,
            desc.height * self.scale,
            MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
            MTLStorageMode::Private,
        )?;
        // Now, not at its first draw: the scene may sample it before.
        black(&texture, commands)?;
        let made = Target {
            desc,
            texture: texture.clone(),
            drawn: frame,
        };
        self.surfaces.insert(desc.data, made);
        Ok(texture)
    }

    /// Render every scene of a frame.
    pub fn render(&mut self, frame: &Frame, store: &dyn Store) -> Outcome {
        autoreleasepool(|_| {
            let mut outcome = Outcome::default();
            self.surfaces
                .retain(|_, s| frame.index.saturating_sub(s.drawn) <= SURFACE_LIFE);
            self.frame += 1;
            self.arenas[self.frame % IN_FLIGHT].reset();
            let Some(commands) = self.queue.commandBuffer() else {
                note(&mut outcome, "komut tamponu yok".into());
                return outcome;
            };
            for scene in &frame.scenes {
                if let Err(e) = self.scene(frame, scene, store, &commands, &mut outcome) {
                    note(&mut outcome, e);
                }
            }
            commands.commit();
            self.arenas[self.frame % IN_FLIGHT].busy = Some(commands);
            outcome
        })
    }

    /// Render every scene of a frame and present `display_address` on `layer` in one command
    /// buffer to avoid split submission overhead on macOS / low-end GPUs.
    pub fn render_and_present(
        &mut self,
        frame: &Frame,
        store: &dyn Store,
        display_address: u32,
        layer: &WindowLayer,
    ) -> (Outcome, Result<(), String>) {
        autoreleasepool(|_| {
            let mut outcome = Outcome::default();
            self.surfaces
                .retain(|_, s| frame.index.saturating_sub(s.drawn) <= SURFACE_LIFE);
            self.frame += 1;
            self.arenas[self.frame % IN_FLIGHT].reset();
            let Some(commands) = self.queue.commandBuffer() else {
                note(&mut outcome, "komut tamponu yok".into());
                return (outcome, Err("komut tamponu yok".into()));
            };
            for scene in &frame.scenes {
                if let Err(e) = self.scene(frame, scene, store, &commands, &mut outcome) {
                    note(&mut outcome, e);
                }
            }
            let shown = self.encode_present(display_address, layer, &commands);
            commands.commit();
            self.arenas[self.frame % IN_FLIGHT].busy = Some(commands);
            (outcome, shown)
        })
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

    fn encode_pass(
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        target: &ProtocolObject<dyn MTLTexture>,
        depth: Option<&ProtocolObject<dyn MTLTexture>>,
        first: bool,
        last: bool,
        inv_scale: f32,
        batch: &[Ready],
    ) -> Result<(), String> {
        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: attachment 0 always exists.
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color.setTexture(Some(target));
        color.setStoreAction(MTLStoreAction::Store);
        // A surface keeps what was drawn to it before.
        color.setLoadAction(MTLLoadAction::Load);
        if let Some(texture) = depth {
            // The background depth is 1.
            let d = pass.depthAttachment();
            d.setTexture(Some(texture));
            d.setLoadAction(if first {
                MTLLoadAction::Clear
            } else {
                MTLLoadAction::Load
            });
            d.setClearDepth(1.0);
            d.setStoreAction(if last {
                MTLStoreAction::DontCare
            } else {
                MTLStoreAction::Store
            });
        }
        let e = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or("çizim kodlayıcısı yok")?;
        e.setFrontFacingWinding(MTLWinding::CounterClockwise);
        // Geometry in front of the near plane must go: clamped instead, what passes behind the
        // camera becomes screen-sized triangles over everything.
        e.setDepthClipMode(MTLDepthClipMode::Clip);
        for r in batch {
            e.setRenderPipelineState(&r.pipeline);
            if let Some(d) = &r.depth {
                e.setDepthStencilState(Some(d));
            }
            e.setCullMode(r.cull);
            e.setScissorRect(r.scissor);
            // SAFETY: the pointers live across the call and the lengths are theirs; buffers are
            // kept alive by the arena until the GPU is done.
            unsafe {
                let words = (r.vertex.info.sa_words.max(4) * 4) as usize;
                e.setVertexBytes_length_atIndex(bytes_of(&r.vertex_sa), words, 0);
                e.setVertexBytes_length_atIndex(bytes_of(&r.view), size_of::<View>(), 1);
                let (b, at, _) = &r.vertex_uniforms;
                e.setVertexBuffer_offset_atIndex(Some(b), *at, 2);
                for (stream, b, at) in &r.streams {
                    let index = (msl::STREAM_BUFFERS + stream) as usize;
                    e.setVertexBuffer_offset_atIndex(Some(b), *at, index);
                }
                let words = (r.fragment.info.sa_words.max(4) * 4) as usize;
                e.setFragmentBytes_length_atIndex(bytes_of(&r.fragment_sa), words, 0);
                let (b, at, count) = &r.fragment_uniforms;
                let finfo = FragInfo {
                    words: *count,
                    inv_scale,
                };
                e.setFragmentBytes_length_atIndex(bytes_of(&finfo), size_of::<FragInfo>(), 1);
                e.setFragmentBuffer_offset_atIndex(Some(b), *at, 2);
                for (unit, t, s) in &r.textures {
                    e.setFragmentTexture_atIndex(Some(t), *unit as usize);
                    e.setFragmentSamplerState_atIndex(Some(s), *unit as usize);
                }
                let (b, at, ty, count) = &r.indices;
                if *count != 0 {
                    e.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset(
                        MTLPrimitiveType::Triangle,
                        *count,
                        *ty,
                        b,
                        *at,
                    );
                }
            }
        }
        e.endEncoding();
        Ok(())
    }

    fn scene(
        &mut self,
        frame: &Frame,
        scene: &Scene,
        store: &dyn Store,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        outcome: &mut Outcome,
    ) -> Result<(), String> {
        let desc = scene.color;
        if desc.width == 0 || desc.height == 0 {
            return Err("renk yüzeyi yok".into());
        }
        if desc.surface_type != 0 {
            note(outcome, format!("yüzey düzeni 0x{:x}", desc.surface_type));
        }
        if desc.scale_mode != 0 {
            note(outcome, "yaklaşık: çoklu örnekleme küçültmesi yok".into());
        }
        let target = self.target(desc, frame.index, commands)?;
        let depth = if scene.depth.is_some() {
            let key = (desc.width * self.scale, desc.height * self.scale);
            let texture = match self.depths.get(&key) {
                Some(d) => d.clone(),
                None => {
                    let d = self.texture(
                        MTLPixelFormat::Depth32Float,
                        desc.width * self.scale,
                        desc.height * self.scale,
                        MTLTextureUsage::RenderTarget,
                        MTLStorageMode::Private,
                    )?;
                    self.depths.insert(key, d.clone());
                    d
                }
            };
            Some(texture)
        } else {
            None
        };
        let inv_scale = 1.0 / self.scale as f32;
        let mut copied = HashMap::new();
        let mut batch = Vec::new();
        let mut first = true;
        for draw in &scene.draws {
            // If a draw samples the surface being drawn into after earlier draws wrote to it, flush
            // the current render pass first so the blit in `bound` captures those writes.
            if !batch.is_empty() && self.samples_surface(draw, desc.data, store) {
                Self::encode_pass(
                    commands,
                    &target,
                    depth.as_deref(),
                    first,
                    false,
                    inv_scale,
                    &batch,
                )?;
                first = false;
                batch.clear();
                copied.clear();
            }
            let data = Data { draw, store };
            match self.ready(&data, scene, commands, &mut copied, outcome) {
                Ok(r) => {
                    outcome.draws += 1;
                    batch.extend(r);
                }
                Err(e) => note(outcome, e),
            }
            if draw
                .textures
                .iter()
                .any(|(_, t)| t.mip_count > 1 && t.mip_filter != 0)
            {
                note(outcome, "yaklaşık: mip zinciri kullanılmıyor".into());
            }
        }
        if first || !batch.is_empty() {
            Self::encode_pass(
                commands,
                &target,
                depth.as_deref(),
                first,
                true,
                inv_scale,
                &batch,
            )?;
        }
        Ok(())
    }

    /// The surfaces there are.
    pub fn surfaces(&self) -> Vec<u32> {
        self.surfaces.keys().copied().collect()
    }

    /// A surface's visible part as 8-bit RGB: width, height, rows.
    pub fn read(&self, address: u32) -> Result<(u32, u32, Vec<u8>), String> {
        let s = self.surfaces.get(&address).ok_or("yüzey yok")?;
        let (w, h) = (s.desc.width * self.scale, s.desc.height * self.scale);
        let half = s.desc.format != 0;
        let row = w as usize * if half { 8 } else { 4 };
        let buffer = self
            .device
            .newBufferWithLength_options(row * h as usize, MTLResourceOptions::StorageModeShared)
            .ok_or("GPU belleği ayrılamadı")?;
        let commands = self.queue.commandBuffer().ok_or("komut tamponu yok")?;
        let blit = commands
            .blitCommandEncoder()
            .ok_or("kopya kodlayıcısı yok")?;
        // SAFETY: the buffer holds `h` rows of `row` bytes.
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                &s.texture, 0, 0, MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize { width: w as usize, height: h as usize, depth: 1 },
                &buffer, 0, row, row * h as usize,
            );
        }
        blit.endEncoding();
        commands.commit();
        commands.waitUntilCompleted();
        // SAFETY: the GPU is done writing the whole buffer.
        let bytes = unsafe {
            std::slice::from_raw_parts(buffer.contents().as_ptr().cast::<u8>(), row * h as usize)
        };
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        if half {
            for p in bytes.as_chunks::<8>().0 {
                for c in 0..3 {
                    let v = texture::half(u16::from_le_bytes([p[2 * c], p[2 * c + 1]]));
                    rgb.push((v.clamp(0.0, 1.0) * 255.0).round() as u8);
                }
            }
        } else {
            for p in bytes.as_chunks::<4>().0 {
                rgb.extend_from_slice(&p[..3]);
            }
        }
        Ok((w, h, rgb))
    }

    fn encode_present(
        &mut self,
        address: u32,
        layer: &WindowLayer,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<(), String> {
        let s = self.surfaces.get(&address).ok_or("yüzey yok")?;
        let (texture, w, h) = (
            s.texture.clone(),
            f64::from(s.desc.width),
            f64::from(s.desc.height),
        );
        if self.show.is_none() {
            self.show = Some(self.show_pipeline()?);
        }
        let Some(drawable) = layer.next() else {
            return Ok(());
        };
        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: attachment 0 always exists.
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        let onto = objc2_quartz_core::CAMetalDrawable::texture(&*drawable);
        color.setTexture(Some(&onto));
        color.setLoadAction(MTLLoadAction::Clear);
        color.setStoreAction(MTLStoreAction::Store);
        let e = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or("çizim kodlayıcısı yok")?;
        let (ww, wh) = layer.size();
        let scale = (ww / w).min(wh / h);
        let (fw, fh) = ((w * scale).floor(), (h * scale).floor());
        e.setViewport(MTLViewport {
            originX: ((ww - fw) / 2.0).floor(),
            originY: ((wh - fh) / 2.0).floor(),
            width: fw,
            height: fh,
            znear: 0.0,
            zfar: 1.0,
        });
        if let Some(show) = &self.show {
            e.setRenderPipelineState(show);
        }
        // SAFETY: three vertices, no buffers.
        unsafe {
            e.setFragmentTexture_atIndex(Some(&texture), 0);
            e.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
        e.endEncoding();
        commands.presentDrawable(ProtocolObject::from_ref(&*drawable));
        Ok(())
    }

    /// Show surface `address` in a window, its shape kept.
    pub fn present(&mut self, address: u32, layer: &WindowLayer) -> Result<(), String> {
        autoreleasepool(|_| {
            let commands = self.queue.commandBuffer().ok_or("komut tamponu yok")?;
            self.encode_present(address, layer, &commands)?;
            commands.commit();
            Ok(())
        })
    }

    fn show_pipeline(&self) -> Result<Object<dyn MTLRenderPipelineState>, String> {
        const SOURCE: &str = "#include <metal_stdlib>
using namespace metal;
struct O { float4 p [[position]]; float2 t; };
vertex O vshow(uint i [[vertex_id]]) {
  float2 t = float2((i << 1) & 2, i & 2);
  return { float4(t.x * 2 - 1, 1 - t.y * 2, 0, 1), t };
}
fragment float4 fshow(O in [[stage_in]], texture2d<float> x [[texture(0)]]) {
  constexpr sampler s(filter::linear, address::clamp_to_edge);
  return float4(x.sample(s, in.t).rgb, 1);
}";
        let d = MTLRenderPipelineDescriptor::new();
        let (vertex, fragment) = (
            self.compile(SOURCE, "vshow")?,
            self.compile(SOURCE, "fshow")?,
        );
        d.setVertexFunction(Some(&vertex));
        d.setFragmentFunction(Some(&fragment));
        // SAFETY: attachment 0 always exists.
        let c = unsafe { d.colorAttachments().objectAtIndexedSubscript(0) };
        c.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        self.device
            .newRenderPipelineStateWithDescriptor_error(&d)
            .map_err(|e| e.localizedDescription().to_string())
    }

    /// Wait until the GPU has done everything asked so far.
    pub fn finish(&mut self) {
        for a in &mut self.arenas {
            if let Some(b) = &a.busy {
                b.waitUntilCompleted();
            }
        }
    }
}

fn region(width: u32, height: u32) -> MTLRegion {
    MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: width as usize,
            height: height as usize,
            depth: 1,
        },
    }
}

impl Renderer {
    /// Drop every surface, as if nothing had been drawn.
    pub fn forget_surfaces(&mut self) {
        self.surfaces.clear();
    }
}
