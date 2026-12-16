//! A frame's draws as plain data. Addresses are guest addresses; the bytes they point at are
//! captured separately (vertex/index ranges, uniform buffers, textures) when a frame is dumped.

use serde::{Deserialize, Serialize};

/// A colour surface as `sceGxmColorSurfaceInit` describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ColorSurface {
    /// `SceGxmColorFormat` (raw).
    pub format: u32,
    /// Linear (0), tiled (1 << 26?) or swizzled, raw `SceGxmColorSurfaceType`.
    pub surface_type: u32,
    pub scale_mode: u32,
    pub output_register_size: u32,
    pub width: u32,
    pub height: u32,
    pub stride_pixels: u32,
    pub data: u32,
}

/// Mask off swizzle bits (`0x0030_0000`) to obtain `SceGxmColorBaseFormat`.
pub fn base_surface_format(format: u32) -> u32 {
    format & 0xF180_0000
}

/// Whether `format` is a floating-point color surface backed by `RGBA16Float` on the host.
pub fn is_half_surface(format: u32) -> bool {
    matches!(
        base_surface_format(format),
        0x0100_0000 | 0xF000_0000 | 0x0080_0000 | 0x2100_0000 | 0x1080_0000
    )
}

/// Whether `format` is an RGB-only GXM color surface with no stored alpha channel (alpha reads as 1).
pub fn is_rgb_only_surface(format: u32) -> bool {
    matches!(base_surface_format(format), 0x1000_0000 | 0x3000_0000)
}

/// A depth/stencil surface as `sceGxmDepthStencilSurfaceInit` describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DepthSurface {
    pub format: u32,
    pub surface_type: u32,
    pub stride_samples: u32,
    pub depth_data: u32,
    pub stencil_data: u32,
}

/// One vertex attribute as given to the shader patcher (`SceGxmVertexAttribute`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribute {
    pub stream: u16,
    pub offset: u16,
    /// `SceGxmAttributeFormat`: U8, S8, U16, S16, U8N, S8N, U16N, S16N, F16, F32, untyped.
    pub format: u8,
    pub components: u8,
    /// The program's attribute register (`resource_index`).
    pub register: u16,
}

/// One vertex stream (`SceGxmVertexStream`): stride and index source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamLayout {
    pub stride: u16,
    /// Index source: 0 = index, 1 = instance (`SCE_GXM_INDEX_SOURCE_*`).
    pub index_source: u16,
}

/// A patched vertex program: the GXP and how its attributes are fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VertexProgram {
    pub gxp: u32,
    pub hash: u64,
    /// Shared: every draw with the program carries it, so a copy is a reference count.
    pub attributes: std::sync::Arc<[Attribute]>,
    pub streams: std::sync::Arc<[StreamLayout]>,
}

/// `SceGxmBlendInfo`: colour mask, colour/alpha functions, the four factors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blend {
    pub color_mask: u8,
    pub color_func: u8,
    pub alpha_func: u8,
    pub color_src: u8,
    pub color_dst: u8,
    pub alpha_src: u8,
    pub alpha_dst: u8,
}

impl Blend {
    /// From the packed 32-bit `SceGxmBlendInfo`.
    pub fn from_word(w: u32) -> Self {
        Self {
            color_mask: w as u8,
            color_func: ((w >> 8) & 0xF) as u8,
            alpha_func: ((w >> 12) & 0xF) as u8,
            color_src: ((w >> 16) & 0xF) as u8,
            color_dst: ((w >> 20) & 0xF) as u8,
            alpha_src: ((w >> 24) & 0xF) as u8,
            alpha_dst: ((w >> 28) & 0xF) as u8,
        }
    }
}

/// A patched fragment program: the GXP, its output format and blending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FragmentProgram {
    pub gxp: u32,
    pub hash: u64,
    /// `SceGxmOutputRegisterFormat`.
    pub output_format: u32,
    pub msaa: u32,
    pub blend: Option<Blend>,
}

/// A texture bound to a fragment sampler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct Texture {
    /// `SceGxmTextureFormat` (raw).
    pub format: u32,
    /// Linear (0), swizzled, tiled, cube, linear strided: `SceGxmTextureType >> 29`.
    pub texture_type: u32,
    pub data: u32,
    pub width: u32,
    pub height: u32,
    /// Bytes per row for linear strided textures, else 0.
    pub stride: u32,
    pub mip_count: u32,
    pub min_filter: u32,
    pub mag_filter: u32,
    pub mip_filter: u32,
    pub u_addr: u32,
    pub v_addr: u32,
    pub palette: u32,
}

/// `sceGxmSetViewport`: offsets and scales per axis.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct Viewport {
    pub enabled: bool,
    pub offset: [f32; 3],
    pub scale: [f32; 3],
}

/// Fixed-function state of a draw (front face where front/back differ).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub viewport: Viewport,
    /// Region clip mode and rectangle (inclusive).
    pub region_clip: (u32, [u32; 4]),
    pub cull_mode: u32,
    pub two_sided: bool,
    pub depth_func: u32,
    pub depth_write: bool,
    pub polygon_mode: u32,
}

impl Default for State {
    /// Vita `sceGxmCreateContext` defaults: `SCE_GXM_DEPTH_FUNC_ALWAYS` and depth write enabled.
    fn default() -> Self {
        Self {
            viewport: Viewport::default(),
            region_clip: (0, [0; 4]),
            cull_mode: 0,
            two_sided: false,
            depth_func: 0x01C0_0000,
            depth_write: true,
            polygon_mode: 0,
        }
    }
}

/// One `sceGxmDraw`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Draw {
    pub vertex: Option<VertexProgram>,
    pub fragment: Option<FragmentProgram>,
    /// Vertex stream base addresses by stream index.
    pub vertex_streams: Vec<(u32, u32)>,
    /// `SceGxmPrimitiveType` and `SceGxmIndexFormat` (raw), index data and count.
    pub primitive: u32,
    pub index_format: u32,
    pub indices: u32,
    pub index_count: u32,
    /// Default uniform buffers this draw consumes (vertex, fragment): address and size.
    pub vertex_uniforms: (u32, u32),
    pub fragment_uniforms: (u32, u32),
    /// Fragment textures by sampler index.
    pub textures: Vec<(u32, Texture)>,
    pub state: State,
    /// The memory this draw reads, when the frame was dumped with its data.
    pub data: Vec<Blob>,
}

/// Guest memory at the time of a draw: `size` bytes at `address`, stored as `blobs/<hash>.bin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blob {
    pub address: u32,
    pub size: u32,
    pub hash: u64,
}

/// One `sceGxmBeginScene` … `sceGxmEndScene`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Scene {
    pub color: ColorSurface,
    pub depth: Option<DepthSurface>,
    pub draws: Vec<Draw>,
}

/// Everything drawn between two display-queue entries.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Frame {
    pub index: u64,
    pub scenes: Vec<Scene>,
    /// The surface the game asked to show when the frame ended.
    pub displayed: u32,
}

impl Frame {
    pub fn draw_count(&self) -> usize {
        self.scenes.iter().map(|s| s.draws.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_matches_vita_depth_defaults() {
        let s = State::default();
        assert_eq!(s.depth_func, 0x01C0_0000);
        assert!(s.depth_write);
        assert!(is_rgb_only_surface(0x1000_0000));
        assert!(is_half_surface(0x0100_0000));
        assert!(!is_half_surface(0x1000_0000));
    }

    #[test]
    fn blend_word_unpacks() {
        // mask 0xF, add/add, src alpha / one minus src alpha for colour, one/zero for alpha.
        let w = 0x0F | (6 << 16) | (7 << 20) | (1 << 24);
        let b = Blend::from_word(w);
        assert_eq!(
            (
                b.color_mask,
                b.color_src,
                b.color_dst,
                b.alpha_src,
                b.alpha_dst
            ),
            (0xF, 6, 7, 1, 0)
        );
    }
}
