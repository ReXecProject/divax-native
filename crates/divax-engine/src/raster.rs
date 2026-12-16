//! The software reference renderer: executes a captured frame (`stream::Frame` with its data) with
//! the USSE interpreter, one fragment at a time. Slow and simple on purpose: it is what a GPU
//! backend is compared with. Draws it cannot do are skipped and reported, and so are the known
//! approximations (no mip chain, no multisampling): see [`Outcome::notes`].

use crate::gxp::{self, Category, Kind, ParamType, Program};
use crate::stream::{Blend, ColorSurface, Draw, Frame, Texture};
use crate::texture::{self, Image};
use crate::usse::exec::{self, Code, Fault, Machine, Outside};
use crate::usse::{Bank, Type};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// A colour surface being drawn to: RGBA values as its format stores them.
#[derive(Debug, Clone)]
pub struct Surface {
    pub desc: ColorSurface,
    pub texels: Vec<[f32; 4]>,
    /// The last frame that drew to it.
    pub drawn: u64,
}

impl Surface {
    /// Its visible part as 8-bit RGB: width, height, rows.
    pub fn rgb8(&self) -> (u32, u32, Vec<u8>) {
        let (w, h) = (
            self.desc.width.min(self.desc.stride_pixels),
            self.desc.height,
        );
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for t in &self.texels[(y * self.desc.stride_pixels) as usize..][..w as usize] {
                rgb.extend(
                    t[..3]
                        .iter()
                        .map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8),
                );
            }
        }
        (w, h, rgb)
    }
}

/// What rendering a frame produced.
#[derive(Default)]
pub struct Outcome {
    /// What was skipped or could not be done, with how often.
    pub notes: BTreeMap<String, usize>,
    /// Draws executed, vertices run and fragments shaded.
    pub draws: usize,
    pub vertices: usize,
    pub fragments: usize,
}

/// Where the frame's programs and memory come from.
pub trait Store {
    fn program(&self, hash: u64) -> Option<Arc<Vec<u8>>>;
    fn blob(&self, hash: u64) -> Option<Arc<Vec<u8>>>;
}

/// The memory a draw reads.
#[derive(Default)]
struct Memory {
    /// Address, contents' hash, contents.
    ranges: Vec<(u32, u64, Arc<Vec<u8>>)>,
}

impl Memory {
    fn bytes(&self, address: u32, len: u32) -> Option<&[u8]> {
        self.ranges.iter().find_map(|(base, _, data)| {
            let at = address.checked_sub(*base)? as usize;
            data.get(at..at.checked_add(len as usize)?)
        })
    }

    fn u32(&self, address: u32) -> Option<u32> {
        let b = self.bytes(address, 4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

pub(crate) fn type_of(p: ParamType) -> Option<Type> {
    Some(match p {
        ParamType::F32 => Type::F32,
        ParamType::F16 => Type::F16,
        ParamType::C10 => Type::C10,
        ParamType::U32 => Type::U32,
        ParamType::S32 => Type::I32,
        ParamType::U16 => Type::U16,
        ParamType::S16 => Type::I16,
        ParamType::U8 => Type::U8,
        ParamType::S8 => Type::I8,
        _ => return None,
    })
}

/// A texture a program samples.
struct Bound {
    image: Arc<Image>,
    linear: bool,
    wrap: [u32; 2],
    natural: Type,
}

impl Bound {
    fn sample(&self, c: [f32; 3]) -> [f32; 4] {
        if self.image.cube {
            return self.image.sample_cube(c, self.linear);
        }
        self.image.sample(c[0], c[1], self.linear, self.wrap)
    }
}

/// What a running program can reach: its default uniform buffer and its textures.
struct World<'a> {
    uniforms: &'a [u8],
    textures: &'a HashMap<u32, Bound>,
    /// SA register of a dependent sampler's first word → texture unit.
    samplers: HashMap<u16, u32>,
}

/// Buffer pointers in SA are offsets from this base, so a negative start stays in range.
pub(crate) const POINTER_BASE: u32 = 0x1000_0000;

impl Outside for World<'_> {
    fn load(&self, address: u32) -> Option<u32> {
        let at = address.checked_sub(POINTER_BASE)? as usize;
        let b = self.uniforms.get(at..at + 4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn sample(&self, register: u16, coord: [f32; 3]) -> Option<([f32; 4], Type)> {
        let bound = self.textures.get(self.samplers.get(&register)?)?;
        Some((bound.sample(coord), bound.natural))
    }
}

/// A program, decoded, with the part of its registers every invocation starts from.
struct Stage {
    program: Program,
    primary: Code,
    start: Machine,
    samplers: HashMap<u16, u32>,
}

impl Stage {
    fn new(bytes: &[u8], uniforms: &[u8], textures: &HashMap<u32, Bound>) -> Result<Self, String> {
        let program = Program::parse(bytes).map_err(|e| e.to_string())?;
        let decode = |words, secondary| Code::decode(words, secondary).map_err(|e| e.to_string());
        let primary = decode(&program.primary, false)?;
        let secondary = decode(&program.secondary, true)?;
        let samplers: HashMap<u16, u32> = dependent_samplers(&program).into_iter().collect();
        let start = prepare(&program, &secondary, uniforms, textures, &samplers)?;
        Ok(Self {
            program,
            primary,
            start,
            samplers,
        })
    }
}

/// SA register of each dependent sampler's first word → texture unit.
pub(crate) fn dependent_samplers(program: &Program) -> BTreeMap<u16, u32> {
    let data_base = program
        .container(gxp::CONTAINER_DATA)
        .map_or(0, |c| c.base_sa);
    // Only the first of a sampler's four words names it.
    program
        .dependent_samplers
        .iter()
        .filter(|(layout, _)| layout % 4 == 0)
        .map(|(layout, sa)| (data_base + sa, u32::from(layout / 4)))
        .collect()
}

/// The registers every invocation starts from: SA filled from the uniform buffer, literals and
/// pointers, then the secondary program run (it depends on nothing per vertex or fragment).
fn prepare(
    program: &Program,
    secondary: &Code,
    uniforms: &[u8],
    textures: &HashMap<u32, Bound>,
    samplers: &HashMap<u16, u32>,
) -> Result<Machine, String> {
    let mut m = Machine::default();
    let word = |i: usize| {
        uniforms
            .get(4 * i..4 * i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    // The first words of the default buffer live in registers when it has a container.
    let in_registers = program
        .container(gxp::DEFAULT_BUFFER)
        .map(|c| (usize::from(c.base_sa), usize::from(c.size)));
    if let Some((base, size)) = in_registers {
        for i in 0..size {
            if let (Some(v), Some(slot)) = (word(i), m.sa.get_mut(base + i)) {
                *slot = v;
            }
        }
    }
    let data_base = program
        .container(gxp::CONTAINER_DATA)
        .map_or(0, |c| u32::from(c.base_sa));
    for b in &program.buffers {
        if b.buffer != gxp::DEFAULT_BUFFER {
            return Err(format!("buffer {} is not supported", b.buffer));
        }
        let at = (data_base + u32::from(b.sa_offset)) as usize;
        if let Some(slot) = m.sa.get_mut(at) {
            *slot = POINTER_BASE.wrapping_add_signed(b.base);
        }
    }
    let literal_base = program
        .container(gxp::CONTAINER_LITERAL)
        .or(program.container(gxp::CONTAINER_DATA))
        .map(|c| u32::from(c.base_sa));
    if let Some(base) = literal_base {
        for (offset, value) in &program.literals {
            if let Some(slot) = m.sa.get_mut((base + offset) as usize) {
                *slot = *value;
            }
        }
    }
    let world = World {
        uniforms,
        textures,
        samplers: samplers.clone(),
    };
    exec::run(secondary, &mut m, &world).map_err(|e| format!("secondary: {e}"))?;
    Ok(m)
}

struct UniformWorld<'a>(&'a [u8]);

impl Outside for UniformWorld<'_> {
    fn load(&self, address: u32) -> Option<u32> {
        let at = address.checked_sub(POINTER_BASE)? as usize;
        let b = self.0.get(at..at + 4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn sample(&self, _: u16, _: [f32; 3]) -> Option<([f32; 4], Type)> {
        None
    }
}

fn fill_sa(sa: &mut [u32; 256], program: &Program, uniforms: &[u8]) -> Result<(), String> {
    let word = |i: usize| {
        uniforms
            .get(4 * i..4 * i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    if let Some(c) = program.container(gxp::DEFAULT_BUFFER) {
        let (base, size) = (usize::from(c.base_sa), usize::from(c.size));
        for i in 0..size {
            if let (Some(v), Some(slot)) = (word(i), sa.get_mut(base + i)) {
                *slot = v;
            }
        }
    }
    let data_base = program
        .container(gxp::CONTAINER_DATA)
        .map_or(0, |c| u32::from(c.base_sa));
    for b in &program.buffers {
        if b.buffer != gxp::DEFAULT_BUFFER {
            return Err(format!("buffer {} is not supported", b.buffer));
        }
        let at = (data_base + u32::from(b.sa_offset)) as usize;
        if let Some(slot) = sa.get_mut(at) {
            *slot = POINTER_BASE.wrapping_add_signed(b.base);
        }
    }
    let literal_base = program
        .container(gxp::CONTAINER_LITERAL)
        .or(program.container(gxp::CONTAINER_DATA))
        .map(|c| u32::from(c.base_sa));
    if let Some(base) = literal_base {
        for (offset, value) in &program.literals {
            if let Some(slot) = sa.get_mut((base + offset) as usize) {
                *slot = *value;
            }
        }
    }
    Ok(())
}

/// The secondary attributes a program's invocations start from, for a renderer that runs the
/// primary program elsewhere. An error if the secondary program leaves anything anywhere else, or
/// samples a texture.
pub fn secondary_attributes(
    program: &Program,
    secondary: &Code,
    uniforms: &[u8],
) -> Result<[u32; 256], String> {
    if secondary.0.is_empty() {
        let mut sa = [0u32; 256];
        fill_sa(&mut sa, program, uniforms)?;
        return Ok(sa);
    }
    // The result depends only on the program and the uniform bytes, and most draws repeat both
    // from the frame before (the same material with the same constants): those are not run again.
    let key = (
        std::ptr::from_ref(program) as usize,
        std::ptr::from_ref(secondary) as usize,
        secondary.0.len(),
        uniforms.len(),
        crate::fast_hash(uniforms),
    );
    let hit = SECONDARY.with(|c| c.borrow().get(&key).map(|sa| **sa));
    if let Some(sa) = hit {
        return Ok(sa);
    }
    let sa = run_secondary(program, secondary, uniforms)?;
    SECONDARY.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= SECONDARY_ENTRIES {
            c.clear();
        }
        c.insert(key, Box::new(sa));
    });
    Ok(sa)
}

/// Secondary-program results by (program, code, uniform length and hash). Programs live as long
/// as the renderer's cache of them, so their addresses name them; a renderer that drops one
/// clears the cache with [`forget_secondary`].
type SecondaryKey = (usize, usize, usize, usize, u64);
const SECONDARY_ENTRIES: usize = 4096;
thread_local! {
    static SECONDARY: std::cell::RefCell<HashMap<SecondaryKey, Box<[u32; 256]>>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Forget every cached secondary-program result (a renderer dropped parsed programs).
pub fn forget_secondary() {
    SECONDARY.with(|c| c.borrow_mut().clear());
}

fn run_secondary(program: &Program, secondary: &Code, uniforms: &[u8]) -> Result<[u32; 256], String> {
    let mut m = Machine::default();
    fill_sa(&mut m.sa, program, uniforms)?;
    let world = UniformWorld(uniforms);
    exec::run(secondary, &mut m, &world).map_err(|e| format!("secondary: {e}"))?;
    let elsewhere = [&m.temp, &m.pa, &m.out]
        .iter()
        .any(|b| b.iter().any(|v| *v != 0))
        || m.internal.iter().any(|v| *v != 0)
        || m.predicate.contains(&true);
    if elsewhere {
        return Err("the secondary program writes outside SA".into());
    }
    Ok(m.sa)
}

/// A vertex after its program: clip position and the varyings by fragment input id.
#[derive(Clone)]
struct Vertex {
    position: [f32; 4],
    varyings: Vec<[f32; 4]>,
}

/// Varying slots: colour 0, colour 1, fog, texture coordinates 0..9.
pub const SLOTS: usize = 13;
pub(crate) const SLOT_FOG: usize = 2;
pub(crate) const SLOT_TEXCOORD: usize = 3;

/// The slot a fragment input's id names.
fn slot_of(id: u32) -> Option<usize> {
    match id {
        0xA000 => Some(0),
        0xB000 => Some(1),
        0xC000 => Some(SLOT_FOG),
        id if id <= 0x9000 && id & 0xFFF == 0 => Some(SLOT_TEXCOORD + (id >> 12) as usize),
        _ => None,
    }
}

/// Vertex outputs in register order: position, colours, fog, texture coordinates.
fn read_outputs(program: &Program, m: &Machine) -> Vertex {
    let (vo1, vo2, _) = program.vertex_outputs.unwrap_or((0, 0, 0));
    let mut varyings = vec![[0f32, 0.0, 0.0, 1.0]; SLOTS];
    let mut at = 0usize;
    let mut take = |n: usize| {
        let v: [f32; 4] = std::array::from_fn(|i| {
            if i < n {
                f32::from_bits(m.out[at + i])
            } else if i == 3 {
                1.0
            } else {
                0.0
            }
        });
        at += n;
        v
    };
    let position = take(4);
    for (slot, bit) in [(0, 0x800u32), (1, 0x400)] {
        if vo1 & bit != 0 {
            varyings[slot] = take(4).map(|c| c.clamp(0.0, 1.0));
        }
    }
    if vo1 & 0x200 != 0 {
        varyings[SLOT_FOG] = take(2);
    }
    for i in 0..10 {
        let info = (vo2 >> (3 * i)) & 7;
        // Bit 0 is xy, bit 1 z, bit 2 w.
        let n = [0, 2, 1, 3, 1, 3, 2, 4][info as usize];
        if n != 0 {
            varyings[SLOT_TEXCOORD + i] = take(n);
        }
    }
    Vertex { position, varyings }
}

/// One fragment input: values copied or sampled into PA before the program runs.
pub(crate) enum Feed {
    /// A varying's first `count` components as `ty`.
    Varying {
        register: u32,
        slot: usize,
        count: usize,
        ty: Type,
    },
    /// Window position.
    Position {
        register: u32,
        count: usize,
        ty: Type,
    },
    /// A texture sampled at a texture coordinate, divided by component `divide` if given.
    Texel {
        register: u32,
        unit: u32,
        slot: usize,
        divide: Option<usize>,
        ty: Type,
    },
}

pub(crate) fn feeds(program: &Program) -> Result<Vec<Feed>, String> {
    let mut out = Vec::new();
    let mut register = 0;
    for input in &program.fragment_inputs {
        let info = input.info;
        if info & 0x4000_F000 != 0xF000 {
            let id = info & 0x4000_F000;
            if id & 0x4000_0000 != 0 {
                return Err("point-coordinate input".into());
            }
            let color = id == 0xA000 || id == 0xB000;
            let ty = match info & 0x3010_0000 {
                0x2000_0000 => Type::F16,
                0x1000_0000 => Type::C10,
                0x0010_0000 if color => Type::F32,
                _ if color => Type::U8,
                0 => Type::F32,
                _ => return Err(format!("input type 0x{info:08x}")),
            };
            let count = ((info >> 22) & 3) as usize + 1;
            out.push(if id == 0xD000 {
                Feed::Position {
                    register,
                    count,
                    ty,
                }
            } else {
                let slot = slot_of(id).ok_or(format!("input 0x{id:x}"))?;
                Feed::Varying {
                    register,
                    slot,
                    count,
                    ty,
                }
            });
            register += ((input.size >> 4) & 3) + 1;
        }
        let coord = info & 0x40F;
        if coord != 0xF {
            if coord == 0x400 {
                return Err("point-coordinate sampling".into());
            }
            let ty = match (input.component_info >> 4) & 3 {
                2 => Type::F16,
                3 => Type::F32,
                0 => Type::Sampler,
                other => return Err(format!("sample type {other}")),
            };
            let divide = match info & 0x300 {
                0x300 => Some(2),
                0x200 => Some(3),
                _ => None,
            };
            out.push(Feed::Texel {
                register,
                unit: input.resource_index,
                slot: SLOT_TEXCOORD + (coord as usize).min(9),
                divide,
                ty,
            });
            register += ((input.size >> 6) & 3) + 1;
        }
    }
    Ok(out)
}

fn lerp4(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

/// Clip a triangle to w > 0 (a little above, so division stays finite).
fn clip_w(tri: [Vertex; 3]) -> Vec<Vertex> {
    const NEAR: f32 = 1e-5;
    let mut out = Vec::with_capacity(4);
    for i in 0..3 {
        let (a, b) = (&tri[i], &tri[(i + 1) % 3]);
        let (da, db) = (a.position[3] - NEAR, b.position[3] - NEAR);
        if da > 0.0 {
            out.push(a.clone());
        }
        if (da > 0.0) != (db > 0.0) {
            let t = da / (da - db);
            out.push(Vertex {
                position: lerp4(a.position, b.position, t),
                varyings: a
                    .varyings
                    .iter()
                    .zip(&b.varyings)
                    .map(|(x, y)| lerp4(*x, *y, t))
                    .collect(),
            });
        }
    }
    out
}

/// A vertex in window space: x, y, depth, 1/w.
#[derive(Clone, Copy)]
struct Window {
    x: f32,
    y: f32,
    z: f32,
    inv_w: f32,
}

fn blend_factor(code: u8, src: [f32; 4], dst: [f32; 4], i: usize) -> f32 {
    match code {
        0 => 0.0,
        1 => 1.0,
        2 => src[i],
        3 => 1.0 - src[i],
        4 => src[3],
        5 => 1.0 - src[3],
        6 => dst[i],
        7 => 1.0 - dst[i],
        8 => dst[3],
        9 => 1.0 - dst[3],
        10 if i < 3 => src[3].min(1.0 - dst[3]),
        11 if i < 3 => dst[3].min(1.0 - src[3]),
        _ => 1.0,
    }
}

fn blend(b: &Blend, src: [f32; 4], dst: [f32; 4]) -> [f32; 4] {
    // Mask bits: alpha, red, green, blue.
    let written = [
        b.color_mask & 2,
        b.color_mask & 4,
        b.color_mask & 8,
        b.color_mask & 1,
    ];
    std::array::from_fn(|i| {
        if written[i] == 0 {
            return dst[i];
        }
        let (func, sf, df) = if i < 3 {
            (b.color_func, b.color_src, b.color_dst)
        } else {
            (b.alpha_func, b.alpha_src, b.alpha_dst)
        };
        let (s, d) = (
            src[i] * blend_factor(sf, src, dst, i),
            dst[i] * blend_factor(df, src, dst, i),
        );
        match func {
            1 => s + d,
            2 => s - d,
            3 => d - s,
            4 => src[i].min(dst[i]),
            5 => src[i].max(dst[i]),
            _ => src[i],
        }
    })
}

/// A value as the surface's format keeps it. `None` for formats not handled.
fn store_format(desc: &ColorSurface, v: [f32; 4]) -> Option<[f32; 4]> {
    let q8 = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() / 255.0;
    match crate::stream::base_surface_format(desc.format) {
        // 8-bit / packed UNORM surfaces (RGBA8 backing).
        0x0000_0000 | 0x4000_0000 | 0x5000_0000 | 0x6080_0000 | 0x8080_0000 | 0xB080_0000 => {
            Some(v.map(q8))
        }
        // RGB-only surfaces (U8U8U8 / U5U6U5) keep alpha = 1.0.
        0x1000_0000 | 0x3000_0000 => Some([q8(v[0]), q8(v[1]), q8(v[2]), 1.0]),
        // Floating-point surfaces (RGBA16Float backing).
        0x0100_0000 | 0xF000_0000 | 0x0080_0000 | 0x2100_0000 | 0x1080_0000 => {
            Some(v.map(|c| texture::half(exec::f32_to_half(c))))
        }
        _ => None,
    }
}

/// `SceGxmDepthFunc` in bits 22..24.
fn depth_passes(func: u32, z: f32, old: f32) -> bool {
    match func >> 22 {
        0 => false,
        1 => z < old,
        2 => z == old,
        3 => z <= old,
        4 => z > old,
        5 => z != old,
        6 => z >= old,
        _ => true,
    }
}

fn note(outcome: &mut Outcome, text: String) {
    *outcome.notes.entry(text).or_default() += 1;
}

/// Decoded textures by contents and description, kept between frames.
#[derive(Default)]
struct TextureCache(HashMap<(u64, Texture), Arc<Image>>);

/// Images kept before the cache starts over.
const CACHED_IMAGES: usize = 512;

impl TextureCache {
    fn get(&mut self, t: &Texture, memory: &Memory) -> Result<Arc<Image>, String> {
        let size = texture::top_level_size(t).map_err(|e| e.to_string())?;
        let missing = || "texture data not in the dump".to_string();
        let (_, hash, data) = memory
            .ranges
            .iter()
            .find(|(base, _, data)| *base == t.data && data.len() >= size as usize)
            .ok_or_else(missing)?;
        if let Some(image) = self.0.get(&(*hash, *t)) {
            return Ok(image.clone());
        }
        let image = Arc::new(texture::decode(t, data).map_err(|e| e.to_string())?);
        if self.0.len() >= CACHED_IMAGES {
            self.0.clear();
        }
        self.0.insert((*hash, *t), image.clone());
        Ok(image)
    }
}

/// A texture's image: a surface drawn earlier when one is there, else its memory.
fn bind(
    t: &Texture,
    memory: &Memory,
    surfaces: &BTreeMap<u32, Surface>,
    cache: &mut TextureCache,
) -> Result<Bound, String> {
    let image = if let Some(s) = surfaces.get(&t.data) {
        let stride = s.desc.stride_pixels;
        if t.width > stride || t.width * t.height > stride * s.desc.height.max(t.height) {
            return Err(format!(
                "surface texture {}x{} does not match",
                t.width, t.height
            ));
        }
        let mut texels = vec![[0f32; 4]; (t.width * t.height) as usize];
        for y in 0..t.height.min(s.desc.height) {
            let from = (y * stride) as usize;
            let to = (y * t.width) as usize;
            texels[to..to + t.width as usize]
                .copy_from_slice(&s.texels[from..from + t.width as usize]);
        }
        Arc::new(Image {
            width: t.width,
            height: t.height,
            cube: false,
            texels,
        })
    } else {
        cache.get(t, memory)?
    };
    Ok(Bound {
        image,
        linear: t.mag_filter != 0,
        wrap: [t.u_addr, t.v_addr],
        natural: if t.format >> 24 == texture::F16X4 {
            Type::F16
        } else {
            Type::U8
        },
    })
}

/// Fetch one vertex's attributes into PA.
fn fetch_vertex(
    m: &mut Machine,
    draw: &Draw,
    program: &Program,
    memory: &Memory,
    index: u32,
) -> Result<(), String> {
    let v = draw.vertex.as_ref().ok_or("no vertex program")?;
    for p in program
        .parameters
        .iter()
        .filter(|p| p.category == Category::Attribute)
    {
        let Some(a) = v
            .attributes
            .iter()
            .find(|a| u32::from(a.register) == p.resource_index)
        else {
            continue;
        };
        let ty = type_of(p.kind).ok_or("attribute type")?;
        let layout = v
            .streams
            .get(usize::from(a.stream))
            .ok_or("stream layout")?;
        let base = draw
            .vertex_streams
            .iter()
            .find(|(i, _)| *i == u32::from(a.stream))
            .map(|(_, address)| *address)
            .ok_or("stream not bound")?;
        // Instance sources repeat the first element for the single instance of sceGxmDraw.
        let n = if layout.index_source & 2 != 0 {
            0
        } else {
            index
        };
        let at = base + n * u32::from(layout.stride) + u32::from(a.offset);
        let mut values = [0.0, 0.0, 0.0, 1.0];
        for (i, value) in values
            .iter_mut()
            .enumerate()
            .take(usize::from(a.components.min(4)))
        {
            let i = i as u32;
            *value = match a.format {
                9 => f32::from_bits(memory.u32(at + 4 * i).ok_or("vertex data")?),
                8 => {
                    let b = memory.bytes(at + 2 * i, 2).ok_or("vertex data")?;
                    texture::half(u16::from_le_bytes([b[0], b[1]]))
                }
                0 | 1 | 4 | 5 => {
                    let b = memory.bytes(at + i, 1).ok_or("vertex data")?[0];
                    match a.format {
                        0 => f32::from(b),
                        1 => f32::from(b as i8),
                        4 => f32::from(b) / 255.0,
                        _ => (f32::from(b as i8) / 127.0).max(-1.0),
                    }
                }
                2 | 3 | 6 | 7 => {
                    let b = memory.bytes(at + 2 * i, 2).ok_or("vertex data")?;
                    let b = u16::from_le_bytes([b[0], b[1]]);
                    match a.format {
                        2 => f32::from(b),
                        3 => f32::from(b as i16),
                        6 => f32::from(b) / 65535.0,
                        _ => (f32::from(b as i16) / 32767.0).max(-1.0),
                    }
                }
                other => return Err(format!("attribute format {other}")),
            };
        }
        let count = usize::from(p.component_count.min(4));
        m.put(Bank::PrimAttr, p.resource_index, ty, &values[..count])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The triangles of a draw as vertex indices.
fn triangles(draw: &Draw, memory: &Memory) -> Result<Vec<[u32; 3]>, String> {
    let wide = draw.index_format != 0;
    let size = if wide { 4 } else { 2 };
    let bytes = memory
        .bytes(draw.indices, draw.index_count * size)
        .ok_or("index data not in the dump")?;
    let index: Vec<u32> = bytes
        .chunks_exact(size as usize)
        .map(|b| b.iter().rev().fold(0, |v, b| v << 8 | u32::from(*b)))
        .collect();
    Ok(match draw.primitive >> 26 {
        0 => index.as_chunks::<3>().0.to_vec(),
        // Strip and fan.
        3 => (2..index.len())
            .map(|i| {
                if i % 2 == 0 {
                    [index[i - 2], index[i - 1], index[i]]
                } else {
                    [index[i - 1], index[i - 2], index[i]]
                }
            })
            .collect(),
        4 => (2..index.len())
            .map(|i| [index[0], index[i - 1], index[i]])
            .collect(),
        other => return Err(format!("primitive type {other}")),
    })
}

/// Everything needed to shade a draw's fragments, shared by the worker threads.
struct Shading<'a> {
    stage: &'a Stage,
    feeds: &'a [Feed],
    world: World<'a>,
    blend: Option<Blend>,
    output: Type,
    output_register: u32,
    desc: ColorSurface,
    depth: Option<(u32, bool)>,
}

/// A triangle set up for rasterisation.
struct Setup {
    window: [Window; 3],
    varyings: [Vec<[f32; 4]>; 3],
    area: f32,
}

/// The neighbouring pixel's run, for `Dsx`/`Dsy`: loads and samples go to the base world;
/// a derivative evaluates the same fragment at the neighbouring pixel (extrapolating the
/// barycentric weights) up to the derivative instruction and subtracts ours — the quad
/// semantics the GPU backends get from `dpdx`/`dpdy`, so floor reflections and their ilk
/// execute in the software renderer instead of being skipped whole.
struct DerivativeWorld<'a> {
    base: &'a World<'a>,
    shading: &'a Shading<'a>,
    setup: &'a Setup,
    weights: [f32; 3],
    x: u32,
    y: u32,
    depth: usize,
}

impl Outside for DerivativeWorld<'_> {
    fn load(&self, address: u32) -> Option<u32> {
        self.base.load(address)
    }

    fn sample(&self, register: u16, coord: [f32; 3]) -> Option<([f32; 4], Type)> {
        self.base.sample(register, coord)
    }

    fn derivative(
        &self,
        machine: &Machine,
        operand: &crate::usse::Operand,
        shift: i32,
        lane: usize,
        is_x: bool,
        pc: usize,
    ) -> Result<f32, Fault> {
        if self.depth >= 8 {
            return Ok(0.0);
        }
        let [a, b, c] = self.setup.window;
        let area = self.setup.area;
        // Barycentric gradients: w0 = edge(b,c)/area, w1 = edge(c,a)/area, w2 = edge(a,b)/area.
        let grad = if is_x {
            [
                -(c.y - b.y) / area,
                -(a.y - c.y) / area,
                -(b.y - a.y) / area,
            ]
        } else {
            [
                (c.x - b.x) / area,
                (a.x - c.x) / area,
                (b.x - a.x) / area,
            ]
        };
        let weights = [
            self.weights[0] + grad[0],
            self.weights[1] + grad[1],
            self.weights[2] + grad[2],
        ];
        let (nx, ny) = if is_x {
            (self.x.saturating_add(1), self.y)
        } else {
            (self.x, self.y.saturating_add(1))
        };
        let mut neighbour = self.shading.prepare(self.setup, weights, nx, ny)?;
        let world = DerivativeWorld {
            base: self.base,
            shading: self.shading,
            setup: self.setup,
            weights,
            x: nx,
            y: ny,
            depth: self.depth + 1,
        };
        exec::run_until(&self.shading.stage.primary, &mut neighbour, &world, pc)?;
        Ok(neighbour.float(operand, lane, shift)? - machine.float(operand, lane, shift)?)
    }
}

impl Shading<'_> {
    /// A machine ready to run the fragment program at pixel (x, y) with these weights:
    /// the stage's start state plus this pixel's interpolated feeds.
    fn prepare(
        &self,
        t: &Setup,
        weights: [f32; 3],
        x: u32,
        y: u32,
    ) -> Result<Machine, Fault> {
        let inv_w: f32 = (0..3).map(|i| weights[i] * t.window[i].inv_w).sum();
        let varying = |slot: usize| -> [f32; 4] {
            std::array::from_fn(|c| {
                (0..3)
                    .map(|i| weights[i] * t.window[i].inv_w * t.varyings[i][slot][c])
                    .sum::<f32>()
                    / inv_w
            })
        };
        let mut m = self.stage.start.clone();
        for feed in self.feeds {
            match feed {
                Feed::Varying {
                    register,
                    slot,
                    count,
                    ty,
                } => {
                    let mut v = varying(*slot);
                    if *ty == Type::U8 {
                        v = v.map(|c| (c.clamp(0.0, 1.0) * 255.0).round_ties_even());
                    }
                    m.put(Bank::PrimAttr, *register, *ty, &v[..*count])?;
                }
                Feed::Position {
                    register,
                    count,
                    ty,
                } => {
                    let z: f32 = (0..3).map(|i| weights[i] * t.window[i].z).sum();
                    let v = [x as f32 + 0.5, y as f32 + 0.5, z, inv_w];
                    m.put(Bank::PrimAttr, *register, *ty, &v[..*count])?;
                }
                Feed::Texel {
                    register,
                    unit,
                    slot,
                    divide,
                    ty,
                } => {
                    let c = varying(*slot);
                    let q = divide.map_or(1.0, |i| c[i]);
                    let bound = self
                        .world
                        .textures
                        .get(unit)
                        .ok_or(Fault::Unsupported("unbound texture"))?;
                    let texel = bound.sample([c[0] / q, c[1] / q, c[2] / q]);
                    let ty = if *ty == Type::Sampler {
                        bound.natural
                    } else {
                        *ty
                    };
                    let texel = if ty == Type::U8 {
                        texel.map(|c| (c * 255.0).round_ties_even())
                    } else {
                        texel
                    };
                    m.put(Bank::PrimAttr, *register, ty, &texel)?;
                }
            }
        }
        Ok(m)
    }

    fn fragment(
        &self,
        t: &Setup,
        weights: [f32; 3],
        x: u32,
        y: u32,
    ) -> Result<Option<[f32; 4]>, Fault> {
        let mut m = self.prepare(t, weights, x, y)?;
        let world = DerivativeWorld {
            base: &self.world,
            shading: self,
            setup: t,
            weights,
            x,
            y,
            depth: 0,
        };
        exec::run(&self.stage.primary, &mut m, &world)?;
        if m.killed {
            return Ok(None);
        }
        let native = self.stage.program.flags & gxp::FLAG_NATIVECOLOR_USED != 0;
        let bank = if native { Bank::Output } else { Bank::PrimAttr };
        m.components(bank, self.output_register, self.output)
            .map(Some)
    }
}

/// Render a triangle's rows `rows` into their slice of the surface and depth buffer.
#[allow(clippy::too_many_arguments)]
fn raster_rows(
    s: &Shading,
    t: &Setup,
    (x0, x1): (u32, u32),
    rows: std::ops::Range<u32>,
    texels: &mut [[f32; 4]],
    depth: &mut [f32],
    shaded: &mut usize,
) -> Result<(), Fault> {
    let stride = s.desc.stride_pixels;
    let first = rows.start;
    let edge =
        |a: Window, b: Window, x: f32, y: f32| (b.x - a.x) * (y - a.y) - (b.y - a.y) * (x - a.x);
    // Shared edges belong to one triangle: top edges and left edges are inside.
    let owns = |a: Window, b: Window| {
        let (dx, dy) = ((b.x - a.x) * t.area.signum(), (b.y - a.y) * t.area.signum());
        dy < 0.0 || (dy == 0.0 && dx > 0.0)
    };
    let [a, b, c] = t.window;
    let inclusive = [owns(b, c), owns(c, a), owns(a, b)];
    for y in rows {
        for x in x0..x1 {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let w =
                [edge(b, c, px, py), edge(c, a, px, py), edge(a, b, px, py)].map(|v| v / t.area);
            if (0..3).any(|i| w[i] < 0.0 || (w[i] == 0.0 && !inclusive[i])) {
                continue;
            }
            let at = ((y - first) * stride + x) as usize;
            let z: f32 = (0..3).map(|i| w[i] * t.window[i].z).sum();
            if let Some((func, _)) = s.depth
                && !depth_passes(func, z, depth[at])
            {
                continue;
            }
            *shaded += 1;
            let Some(color) = s.fragment(t, w, x, y)? else {
                continue;
            };
            if let Some((_, true)) = s.depth {
                depth[at] = z;
            }
            let color = match &s.blend {
                Some(b) => blend(b, color, texels[at]),
                None => color,
            };
            texels[at] =
                store_format(&s.desc, color).ok_or(Fault::Unsupported("surface format"))?;
        }
    }
    Ok(())
}

impl Machine {
    /// Four components of `ty` from a register, as numbers (normalised integers as 0..1).
    fn components(&self, bank: Bank, register: u32, ty: Type) -> Result<[f32; 4], Fault> {
        let mut out = [0f32; 4];
        for (i, v) in out.iter_mut().enumerate() {
            *v = self.component(bank, register, i as u32, ty)?;
        }
        Ok(out)
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_one(
    draw: &Draw,
    target: &mut Surface,
    depth: &mut [f32],
    memory: &Memory,
    surfaces: &BTreeMap<u32, Surface>,
    store: &dyn Store,
    cache: &mut TextureCache,
    outcome_counts: &mut (usize, usize),
) -> Result<(), String> {
    let vp = draw.vertex.as_ref().ok_or("no vertex program")?;
    let fp = draw.fragment.as_ref().ok_or("no fragment program")?;
    let none = HashMap::new();
    let uniforms = |(address, size): (u32, u32)| -> Result<&[u8], String> {
        if size == 0 {
            return Ok(&[]);
        }
        memory
            .bytes(address, size)
            .ok_or("uniform data not in the dump".to_string())
    };
    let vertex_bytes = store
        .program(vp.hash)
        .ok_or("vertex program not in the dump")?;
    let fragment_bytes = store
        .program(fp.hash)
        .ok_or("fragment program not in the dump")?;
    let vs = Stage::new(&vertex_bytes, uniforms(draw.vertex_uniforms)?, &none)?;
    // Textures the fragment program names.
    let parsed = Program::parse(&fragment_bytes).map_err(|e| e.to_string())?;
    if parsed.kind != Kind::Fragment {
        return Err("not a fragment program".into());
    }
    if parsed.flags & gxp::FLAG_FRAGCOLOR_USED != 0 {
        return Err("programmable blending".into());
    }
    let mut textures = HashMap::new();
    let mut wanted: Vec<u32> = parsed
        .parameters
        .iter()
        .filter(|p| p.category == Category::Sampler)
        .map(|p| p.resource_index)
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    for unit in wanted {
        let t = draw
            .textures
            .iter()
            .find(|(u, _)| *u == unit)
            .map(|(_, t)| t)
            .ok_or(format!("texture unit {unit} is empty"))?;
        textures.insert(
            unit,
            bind(t, memory, surfaces, cache).map_err(|e| format!("texture {unit}: {e}"))?,
        );
    }
    let fs = Stage::new(
        &fragment_bytes,
        uniforms(draw.fragment_uniforms)?,
        &textures,
    )?;
    let feeds = feeds(&fs.program)?;
    let (output, _) = fs.program.fragment_output.ok_or("output type")?;
    let shading = Shading {
        stage: &fs,
        feeds: &feeds,
        world: World {
            uniforms: uniforms(draw.fragment_uniforms)?,
            textures: &textures,
            samplers: fs.samplers.clone(),
        },
        blend: fp.blend,
        output: type_of(output).ok_or("output type")?,
        output_register: u32::from(fs.program.fragment_output_start),
        desc: target.desc,
        depth: (!depth.is_empty()).then_some((draw.state.depth_func, draw.state.depth_write)),
    };
    if store_format(&target.desc, [0.0; 4]).is_none() {
        return Err(format!("surface format 0x{:08x}", target.desc.format));
    }

    // Vertices, each index once.
    let world = World {
        uniforms: uniforms(draw.vertex_uniforms)?,
        textures: &none,
        samplers: HashMap::new(),
    };
    let triangles = triangles(draw, memory)?;
    let mut cache: HashMap<u32, Vertex> = HashMap::new();
    for index in triangles.iter().flatten() {
        if !cache.contains_key(index) {
            let mut m = vs.start.clone();
            fetch_vertex(&mut m, draw, &vs.program, memory, *index)?;
            exec::run(&vs.primary, &mut m, &world).map_err(|e| format!("vertex: {e}"))?;
            outcome_counts.0 += 1;
            cache.insert(*index, read_outputs(&vs.program, &m));
        }
    }

    // The drawable rectangle: the surface, and the clip region when everything outside it goes.
    let (mut left, mut top) = (0u32, 0u32);
    let (mut right, mut bottom) = (target.desc.width, target.desc.height);
    match draw.state.region_clip {
        (0x8000_0000, [x0, y0, x1, y1]) => {
            left = left.max(x0);
            top = top.max(y0);
            right = right.min(x1.saturating_add(1));
            bottom = bottom.min(y1.saturating_add(1));
        }
        (0, _) => {}
        (0x4000_0000, _) => return Ok(()),
        (mode, _) => return Err(format!("region clip mode 0x{mode:x}")),
    }
    let view = draw.state.viewport;
    if !view.enabled {
        return Err("no viewport".into());
    }
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    for tri in &triangles {
        let clipped = clip_w(tri.map(|i| cache[&i].clone()));
        for i in 2..clipped.len() {
            let corners = [&clipped[0], &clipped[i - 1], &clipped[i]];
            let window = corners.map(|v| {
                let [x, y, z, w] = v.position;
                Window {
                    x: view.offset[0] + view.scale[0] * x / w,
                    y: view.offset[1] + view.scale[1] * y / w,
                    z: (view.offset[2] + view.scale[2] * z / w).clamp(0.0, 1.0),
                    inv_w: 1.0 / w,
                }
            });
            let [a, b, c] = window;
            let area = (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
            if area == 0.0 || !area.is_finite() {
                continue;
            }
            match draw.state.cull_mode {
                0 => {}
                // Clockwise on screen (y down) has positive area here.
                1 if area > 0.0 => continue,
                2 if area < 0.0 => continue,
                _ => {}
            }
            let bound = |lo: f32, hi: f32, min: u32, max: u32| {
                let lo = (lo.floor().max(0.0) as u32).max(min);
                let hi = (hi.ceil().max(0.0) as u32).min(max);
                (lo, hi.max(lo))
            };
            let xs = window.map(|w| w.x);
            let ys = window.map(|w| w.y);
            let min = |v: [f32; 3]| v.into_iter().fold(f32::INFINITY, f32::min);
            let max = |v: [f32; 3]| v.into_iter().fold(f32::NEG_INFINITY, f32::max);
            let (x0, x1) = bound(min(xs), max(xs), left, right);
            let (y0, y1) = bound(min(ys), max(ys), top, bottom);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let setup = Setup {
                window,
                varyings: corners.map(|v| v.varyings.clone()),
                area,
            };
            // Rows are shared out among threads; each owns its part of the surface.
            let stride = target.desc.stride_pixels as usize;
            let rows_each = ((y1 - y0) as usize).div_ceil(threads).max(1);
            let span = y0 as usize * stride..y1 as usize * stride;
            let mut empty: Vec<f32> = Vec::new();
            let results: Vec<(usize, Result<(), Fault>)> = std::thread::scope(|scope| {
                let mut depth_parts: Vec<&mut [f32]> = if depth.is_empty() {
                    let _ = &mut empty;
                    Vec::new()
                } else {
                    depth[span.clone()].chunks_mut(rows_each * stride).collect()
                };
                depth_parts.reverse();
                let mut handles = Vec::new();
                for (part, texels) in target.texels[span.clone()]
                    .chunks_mut(rows_each * stride)
                    .enumerate()
                {
                    let rows = y0 + (part * rows_each) as u32
                        ..(y0 + ((part + 1) * rows_each) as u32).min(y1);
                    let depth_part = depth_parts.pop().unwrap_or(&mut []);
                    let (shading, setup) = (&shading, &setup);
                    handles.push(scope.spawn(move || {
                        let mut shaded = 0;
                        let r = raster_rows(
                            shading,
                            setup,
                            (x0, x1),
                            rows,
                            texels,
                            depth_part,
                            &mut shaded,
                        );
                        (shaded, r)
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or((0, Err(Fault::Unsupported("a thread panicked"))))
                    })
                    .collect()
            });
            for (shaded, r) in results {
                outcome_counts.1 += shaded;
                r.map_err(|e| format!("fragment: {e}"))?;
            }
        }
    }
    Ok(())
}

/// How long a surface nothing draws to is kept, in seconds: after that its memory may be
/// something else.
const SURFACE_SECONDS: u64 = 4;
/// The game's frame rate in force (60, or a song's 120 or up to 240), which surfaces' ages are
/// counted in.
static FRAME_RATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(60);

/// Tell the renderers the game's frame rate now (60 in menus, the setting during songs).
pub fn set_frame_rate(fps: u32) {
    FRAME_RATE.store(u64::from(fps.max(30)), std::sync::atomic::Ordering::Relaxed);
}

/// Frames after which a surface nothing draws to is forgotten: [`SURFACE_SECONDS`] at the frame
/// rate in force (at least 240 frames), so a layer the game draws once and keeps showing
/// survives rate transitions without premature eviction.
pub fn surface_life() -> u64 {
    (SURFACE_SECONDS * FRAME_RATE.load(std::sync::atomic::Ordering::Relaxed)).clamp(240, 1920)
}

/// The renderer: what carries over from frame to frame.
#[derive(Default)]
pub struct Renderer {
    /// Surfaces by guest address.
    pub surfaces: BTreeMap<u32, Surface>,
    textures: TextureCache,
}

impl Renderer {
    /// Render every scene of a frame.
    pub fn render(&mut self, frame: &Frame, store: &dyn Store) -> Outcome {
        let mut outcome = Outcome::default();
        self.surfaces
            .retain(|_, s| frame.index.saturating_sub(s.drawn) <= surface_life());
        for scene in &frame.scenes {
            let desc = scene.color;
            if desc.stride_pixels == 0 || desc.height == 0 {
                note(&mut outcome, "no colour surface".into());
                continue;
            }
            if desc.surface_type != 0 {
                note(
                    &mut outcome,
                    format!("surface layout 0x{:x}", desc.surface_type),
                );
            }
            if desc.scale_mode != 0 {
                note(&mut outcome, "approximate: no multisample resolve".into());
            }
            // A surface keeps what was drawn to it before; a new one is black.
            let size = (desc.stride_pixels * desc.height) as usize;
            let mut target = match self.surfaces.remove(&desc.data) {
                Some(s) if s.texels.len() == size => Surface {
                    desc,
                    drawn: frame.index,
                    ..s
                },
                _ => Surface {
                    desc,
                    texels: vec![[0.0; 4]; size],
                    drawn: frame.index,
                },
            };
            // The background depth is 1.
            let mut depth = if scene.depth.is_some() {
                vec![1f32; size]
            } else {
                Vec::new()
            };
            for draw in &scene.draws {
                let mut memory = Memory::default();
                for b in &draw.data {
                    if let Some(bytes) = store.blob(b.hash) {
                        memory.ranges.push((b.address, b.hash, bytes));
                    }
                }
                let mut counts = (0, 0);
                let result = draw_one(
                    draw,
                    &mut target,
                    &mut depth,
                    &memory,
                    &self.surfaces,
                    store,
                    &mut self.textures,
                    &mut counts,
                );
                outcome.vertices += counts.0;
                outcome.fragments += counts.1;
                // Drawn, but not as the hardware would: only the top level of a mip chain is sampled.
                if draw
                    .textures
                    .iter()
                    .any(|(_, t)| t.mip_count > 1 && t.mip_filter != 0)
                {
                    note(
                        &mut outcome,
                        "approximate: the mip chain is not used".into(),
                    );
                }
                match result {
                    Ok(()) => outcome.draws += 1,
                    Err(e) => note(&mut outcome, e),
                }
            }
            self.surfaces.insert(desc.data, target);
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blending_is_source_over() {
        let b = Blend {
            color_mask: 14,
            color_func: 1,
            alpha_func: 1,
            color_src: 4,
            color_dst: 5,
            alpha_src: 1,
            alpha_dst: 1,
        };
        let out = blend(&b, [1.0, 0.0, 0.0, 0.25], [0.0, 0.0, 1.0, 0.5]);
        assert_eq!(out, [0.25, 0.0, 0.75, 0.5]);
    }

    #[test]
    fn clipping_keeps_the_visible_part() {
        let v = |x: f32, w: f32| Vertex {
            position: [x, 0.0, 0.0, w],
            varyings: vec![[x; 4]; SLOTS],
        };
        assert_eq!(clip_w([v(0.0, 1.0), v(1.0, 1.0), v(2.0, 1.0)]).len(), 3);
        assert_eq!(clip_w([v(0.0, 1.0), v(1.0, 1.0), v(2.0, -1.0)]).len(), 4);
        assert!(clip_w([v(0.0, -1.0), v(1.0, -1.0), v(2.0, -1.0)]).is_empty());
    }

    #[test]
    fn depth_functions() {
        assert!(depth_passes(0x01C0_0000, 2.0, 1.0));
        assert!(depth_passes(0x00C0_0000, 1.0, 1.0));
        assert!(!depth_passes(0x0040_0000, 1.0, 1.0));
        assert!(!depth_passes(0, 0.0, 1.0));
    }
}
