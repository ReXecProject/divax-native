//! Direct3D 11 fallback renderer for Windows: used automatically when the system's GPU or driver
//! does not support Direct3D 12 (or when `DIVAX_D3D=11` is set).
//!
//! Uses the exact same shared WGSL shaders (`divax_gfx::wgsl`) translated to HLSL Shader Model
//! 5.0 (`crate::hlsl::translate_sm50`) and compiled with `d3dcompiler_47.dll` (`vs_5_0` /
//! `ps_5_0`). All vertex streams, uniform blocks, and secondary attributes are bound as raw
//! `ByteAddressBuffer` SRVs (`t0`–`t22`), textures at `t24`–`t39`, and samplers directly at
//! `s0`–`s15` — no descriptor heaps, root signatures, or D3D12 runtime needed.

use crate::renderer::{Completed, Outcome};
use divax_gfx::gxp::{Category, Kind, Program};
use divax_gfx::raster::{Store, secondary_attributes, surface_life};
use divax_gfx::screen::{scale_coord, scale_dim};
use divax_gfx::shader_cache::{ShaderCache, Variant};
use divax_gfx::stream::{Blend, ColorSurface, Draw, Frame, Scene, Texture, VertexProgram};
use divax_gfx::texture;
use divax_gfx::usse::exec::Code;
use divax_gfx::wgsl::{
    self, FRAGMENT_BINDINGS, Function, MAX_UNITS, STREAM_BINDINGS, TEXTURE_BINDINGS, fragment_info,
    vertex_info,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL,
    D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_BUFFEREX,
    D3D_SRV_DIMENSION_TEXTURE2D, D3D_SRV_DIMENSION_TEXTURECUBE,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{IUnknown, Interface};

fn err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

fn note(outcome: &mut Outcome, text: String) {
    *outcome.notes.entry(text).or_default() += 1;
}

/// Raw SRV alignment: 16 bytes (`FirstElement` is in 4-byte `u32` elements).
const RAW_ALIGN: usize = 16;
const CACHED_TEXTURES: usize = 1024;
const DEFAULT_MAX_TEXTURE_BYTES: usize = 256 << 20;
const DEPTH_FORMAT: DXGI_FORMAT = DXGI_FORMAT_D32_FLOAT;
const SRV_SLOTS: usize = (TEXTURE_BINDINGS + MAX_UNITS) as usize;

/// Shared Direct3D 11 device and immediate context, created once on demand.
pub struct Context11 {
    pub factory: IDXGIFactory2,
    pub adapter: IDXGIAdapter1,
    pub device: ID3D11Device,
    pub immediate: ID3D11DeviceContext,
    pub name: String,
    pub feature_level: D3D_FEATURE_LEVEL,
}

// SAFETY: the renderer thread owns all device-context calls; device creation & swapchain
// queries happen sequentially or under DXGI's own synchronisation.
unsafe impl Send for Context11 {}
// SAFETY: as above.
unsafe impl Sync for Context11 {}

static CONTEXT: OnceLock<Result<Context11, String>> = OnceLock::new();

pub fn get() -> Result<&'static Context11, String> {
    CONTEXT
        .get_or_init(|| {
            // SAFETY: COM calls with valid arguments; failures are returned.
            unsafe { Context11::new() }
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub fn adapter_info() -> Result<String, String> {
    let cx = get()?;
    // SAFETY: plain query of a live adapter.
    let desc = unsafe { cx.adapter.GetDesc1() }.map_err(|e| e.to_string())?;
    let fl = match cx.feature_level {
        D3D_FEATURE_LEVEL_11_1 => "11.1",
        D3D_FEATURE_LEVEL_11_0 => "11.0",
        D3D_FEATURE_LEVEL_10_1 => "10.1",
        D3D_FEATURE_LEVEL_10_0 => "10.0",
        _ => "11.0",
    };
    Ok(format!(
        "{} · {} MiB video memory, {} MiB shared · feature level {fl}",
        cx.name,
        desc.DedicatedVideoMemory >> 20,
        desc.SharedSystemMemory >> 20,
    ))
}

impl Context11 {
    unsafe fn new() -> Result<Self, String> {
        let debug = std::env::var_os("DIVAX_D3D11_DEBUG").is_some_and(|v| v != "0");
        let levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        unsafe {
            let factory: IDXGIFactory2 =
                CreateDXGIFactory1().map_err(|e| format!("DXGI: {e}"))?;
            let wanted = std::env::var("DIVAX_GPU")
                .ok()
                .map(|w| w.to_ascii_lowercase());
            let mut chosen: Option<(IDXGIAdapter1, String, ID3D11Device, ID3D11DeviceContext, D3D_FEATURE_LEVEL)> = None;
            let flags = if debug {
                D3D11_CREATE_DEVICE_DEBUG
            } else {
                D3D11_CREATE_DEVICE_FLAG(0)
            };
            for i in 0.. {
                let Ok(adapter) = factory.EnumAdapters1(i) else {
                    break;
                };
                let Ok(desc) = adapter.GetDesc1() else {
                    continue;
                };
                if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    continue;
                }
                let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(128);
                let name = String::from_utf16_lossy(&desc.Description[..end]);
                if let Some(w) = &wanted
                    && !name.to_ascii_lowercase().contains(w)
                {
                    continue;
                }
                let mut device = None;
                let mut ctx = None;
                let mut fl = D3D_FEATURE_LEVEL_11_0;
                let base: IDXGIAdapter = adapter.cast().map_err(err("adapter"))?;
                if D3D11CreateDevice(
                    &base,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    flags,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    Some(&mut fl),
                    Some(&mut ctx),
                )
                .is_ok()
                    && let (Some(device), Some(ctx)) = (device, ctx)
                {
                    chosen = Some((adapter, name, device, ctx, fl));
                    break;
                }
            }
            // Fallback to default hardware adapter if adapter enumeration missed it.
            if chosen.is_none() && wanted.is_none() {
                let mut device = None;
                let mut ctx = None;
                let mut fl = D3D_FEATURE_LEVEL_11_0;
                if D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    flags,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    Some(&mut fl),
                    Some(&mut ctx),
                )
                .is_ok()
                    && let (Some(device), Some(ctx)) = (device, ctx)
                    && let Ok(dxgi_dev) = device.cast::<IDXGIDevice>()
                    && let Ok(base) = dxgi_dev.GetAdapter()
                    && let Ok(adapter) = base.cast::<IDXGIAdapter1>()
                {
                    let name = adapter
                        .GetDesc1()
                        .map(|d| {
                            let end = d.Description.iter().position(|&c| c == 0).unwrap_or(128);
                            String::from_utf16_lossy(&d.Description[..end])
                        })
                        .unwrap_or_else(|_| "Direct3D 11 GPU".into());
                    chosen = Some((adapter, name, device, ctx, fl));
                }
            }
            let (adapter, name, device, immediate, feature_level) =
                chosen.ok_or("no GPU with Direct3D 11")?;
            Ok(Self {
                factory,
                adapter,
                device,
                immediate,
                name,
                feature_level,
            })
        }
    }
}

pub(crate) struct Swapchain11 {
    pub chain: IDXGISwapChain1,
    pub rtv: ID3D11RenderTargetView,
    pub width: u32,
    pub height: u32,
    pub tearing: bool,
    pub flip: bool,
}

enum NativeWindow11 {
    Hwnd(HWND),
    CoreWindow(*mut core::ffi::c_void),
}

pub struct WindowLayer11 {
    window: NativeWindow11,
    pub(crate) swapchain: Option<Swapchain11>,
    size: AtomicU64,
    vsync: AtomicBool,
    stale: AtomicU32,
}

// SAFETY: moved to the renderer thread after attach; only one thread accesses it at a time.
unsafe impl Send for WindowLayer11 {}

impl WindowLayer11 {
    /// # Safety
    /// `window` must outlive the layer.
    pub unsafe fn attach(window: &impl HasWindowHandle) -> Result<Self, String> {
        let handle = window.window_handle().map_err(|e| e.to_string())?;
        let window = match handle.as_raw() {
            RawWindowHandle::Win32(h) => {
                NativeWindow11::Hwnd(HWND(h.hwnd.get() as *mut core::ffi::c_void))
            }
            RawWindowHandle::WinRt(h) => NativeWindow11::CoreWindow(h.core_window.as_ptr()),
            _ => return Err("not a Win32 or WinRT window".into()),
        };
        get()?;
        Ok(Self {
            window,
            swapchain: None,
            size: AtomicU64::new(0),
            vsync: AtomicBool::new(true),
            stale: AtomicU32::new(0),
        })
    }

    pub fn resize(&self, width: u32, height: u32) {
        self.size
            .store(u64::from(width) << 32 | u64::from(height), Ordering::Relaxed);
        self.stale.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_vsync(&self, on: bool) {
        if self.vsync.swap(on, Ordering::Relaxed) != on {
            self.stale.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn vsync(&self) -> bool {
        self.vsync.load(Ordering::Relaxed)
    }

    fn ensure(&mut self, cx: &Context11) -> Result<Option<&mut Swapchain11>, String> {
        let size = self.size.load(Ordering::Relaxed);
        let (width, height) = ((size >> 32) as u32, size as u32);
        if width == 0 || height == 0 {
            return Ok(None);
        }
        if let Some(s) = &self.swapchain
            && (s.width, s.height) == (width, height)
        {
            return Ok(self.swapchain.as_mut());
        }
        // SAFETY: COM calls on live objects.
        unsafe {
            if let Some(mut s) = self.swapchain.take() {
                cx.immediate.OMSetRenderTargets(None, None);
                drop(s.rtv);
                let flags = if s.tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
                } else {
                    DXGI_SWAP_CHAIN_FLAG(0)
                };
                s.chain
                    .ResizeBuffers(0, width, height, DXGI_FORMAT_B8G8R8A8_UNORM, flags)
                    .map_err(|e| format!("swapchain resize: {e}"))?;
                let back: ID3D11Texture2D = s.chain.GetBuffer(0).map_err(err("back buffer"))?;
                let mut rtv = None;
                cx.device
                    .CreateRenderTargetView(&back, None, Some(&mut rtv))
                    .map_err(err("back buffer RTV"))?;
                s.rtv = rtv.ok_or("back buffer RTV")?;
                (s.width, s.height) = (width, height);
                self.swapchain = Some(s);
                return Ok(self.swapchain.as_mut());
            }
            let is_core_window = matches!(self.window, NativeWindow11::CoreWindow(_));
            let tearing = !is_core_window && tearing11(cx);
            let make = |flip: bool, allow_tearing: bool| {
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: width,
                    Height: height,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: if flip { 3 } else { 2 },
                    Scaling: if is_core_window {
                        DXGI_SCALING_ASPECT_RATIO_STRETCH
                    } else {
                        DXGI_SCALING_STRETCH
                    },
                    SwapEffect: if flip {
                        DXGI_SWAP_EFFECT_FLIP_DISCARD
                    } else {
                        DXGI_SWAP_EFFECT_DISCARD
                    },
                    Flags: if flip && allow_tearing {
                        DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                    } else {
                        0
                    },
                    ..Default::default()
                };
                match self.window {
                    NativeWindow11::Hwnd(hwnd) => cx
                        .factory
                        .CreateSwapChainForHwnd(&cx.device, hwnd, &desc, None, None),
                    NativeWindow11::CoreWindow(ptr) => {
                        let core_win = IUnknown::from_raw_borrowed(&ptr).ok_or_else(|| {
                            windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER)
                        })?;
                        cx.factory
                            .CreateSwapChainForCoreWindow(&cx.device, core_win, &desc, None)
                    }
                }
            };
            let (chain, flip, actual_tearing) = match make(true, tearing) {
                Ok(c) => (c, true, tearing),
                Err(_) => match make(true, false) {
                    Ok(c) => (c, true, false),
                    Err(_) => (make(false, false).map_err(err("swapchain"))?, false, false),
                },
            };
            if let NativeWindow11::Hwnd(hwnd) = self.window {
                let _ = cx.factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            }
            let back: ID3D11Texture2D = chain.GetBuffer(0).map_err(err("back buffer"))?;
            let mut rtv = None;
            cx.device
                .CreateRenderTargetView(&back, None, Some(&mut rtv))
                .map_err(err("back buffer RTV"))?;
            let rtv = rtv.ok_or("back buffer RTV")?;
            eprintln!(
                "[d3d11] swapchain {width}x{height}, {}{}",
                if flip { "3 buffers, flip discard" } else { "2 buffers, discard" },
                if actual_tearing { ", tearing allowed" } else { "" }
            );
            self.swapchain = Some(Swapchain11 {
                chain,
                rtv,
                width,
                height,
                tearing: actual_tearing,
                flip,
            });
            Ok(self.swapchain.as_mut())
        }
    }

    fn present(&mut self, encoded: u64) -> Result<(), String> {
        let vsync = self.vsync();
        let s = self.swapchain.as_ref().ok_or("no swapchain")?;
        let (interval, flags) = if vsync {
            (1, DXGI_PRESENT(0))
        } else if s.flip && s.tearing {
            (0, DXGI_PRESENT_ALLOW_TEARING)
        } else {
            (0, DXGI_PRESENT(0))
        };
        // SAFETY: live swapchain.
        unsafe { s.chain.Present(interval, flags) }
            .ok()
            .map_err(|e| format!("present: {e}"))?;
        let mut stats = DXGI_FRAME_STATISTICS::default();
        // SAFETY: plain query.
        if unsafe { s.chain.GetFrameStatistics(&mut stats) }.is_ok() {
            crate::layer::record_presented(stats.SyncQPCTime as u64, encoded);
        }
        Ok(())
    }
}

fn tearing11(cx: &Context11) -> bool {
    let Ok(f5) = cx.factory.cast::<IDXGIFactory5>() else {
        return false;
    };
    let mut allow = windows::core::BOOL(0);
    // SAFETY: writes BOOL.
    unsafe {
        f5.CheckFeatureSupport(
            DXGI_FEATURE_PRESENT_ALLOW_TEARING,
            (&raw mut allow).cast(),
            std::mem::size_of_val(&allow) as u32,
        )
    }
    .is_ok()
        && allow.as_bool()
}

struct Image {
    texture: ID3D11Texture2D,
    srv: Option<ID3D11ShaderResourceView>,
    rtv: Option<ID3D11RenderTargetView>,
    dsv: Option<ID3D11DepthStencilView>,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
}

type Tex = Rc<Image>;

struct Target {
    desc: ColorSurface,
    texture: Tex,
    drawn: u64,
}

struct Parsed {
    program: Program,
    primary: Code,
    secondary: Code,
    sampler_units: Vec<u32>,
    cubes: u32,
}

struct CompiledVs {
    shader: ID3D11VertexShader,
    info: Function,
}

struct CompiledPs {
    shader: ID3D11PixelShader,
    info: Function,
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

/// CPU-side staging pool for one batch of draws, uploaded once with `Map(WRITE_DISCARD)`.
#[derive(Default)]
struct BatchData {
    raw: Vec<u8>,
    blobs: HashMap<u64, usize>,
    indices: Vec<u8>,
}

impl BatchData {
    fn clear(&mut self) {
        self.raw.clear();
        self.blobs.clear();
        self.indices.clear();
    }

    fn alloc_raw(&mut self, bytes: &[u8]) -> (usize, usize) {
        let aligned = self.raw.len().next_multiple_of(RAW_ALIGN);
        self.raw.resize(aligned, 0);
        let at = self.raw.len();
        self.raw.extend_from_slice(bytes);
        let padded = self.raw.len().next_multiple_of(4).max(at + 16);
        self.raw.resize(padded, 0);
        (at, padded - at)
    }

    fn alloc_indices(&mut self, bytes: &[u8], align: usize) -> usize {
        let aligned = self.indices.len().next_multiple_of(align.max(4));
        self.indices.resize(aligned, 0);
        let at = self.indices.len();
        self.indices.extend_from_slice(bytes);
        at
    }
}

/// Slice inside `BatchData::raw` (16-byte aligned start, length in bytes, plus byte remainder).
struct RawSlice {
    offset: usize,
    size: usize,
    rest: u32,
}

struct Ready {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    depth: ID3D11DepthStencilState,
    vertex_sa: (usize, usize),
    fragment_sa: (usize, usize),
    vertex_info: (usize, usize),
    fragment_info: (usize, usize),
    vertex_uniforms: RawSlice,
    fragment_uniforms: RawSlice,
    streams: Vec<(u32, RawSlice)>,
    textures: Vec<(u32, Tex, ID3D11SamplerState)>,
    scissor: RECT,
    index_offset: usize,
    index_format: DXGI_FORMAT,
    index_count: u32,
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
        Some(blob.get(at..at + size as usize)?.to_vec())
    }
}

struct ShowShaders {
    vs: ID3D11VertexShader,
    ps_show: ID3D11PixelShader,
    ps_back: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    depth: ID3D11DepthStencilState,
}

pub struct Renderer11 {
    cx: &'static Context11,
    scale_q: u32,
    front_ccw: bool,
    frame: usize,
    surfaces: HashMap<u32, Target>,
    depths: HashMap<(u32, u32), Tex>,
    copies: HashMap<(u32, u32, u32, u32), Tex>,
    stale: HashMap<(u32, u32, u32, u32), Option<Rect>>,
    textures: HashMap<(u64, Texture), (Tex, u64, usize)>,
    texture_bytes: usize,
    max_texture_bytes: usize,
    parsed: HashMap<u64, Rc<Parsed>>,
    vshaders: HashMap<VertexKey, Rc<CompiledVs>>,
    pshaders: HashMap<(u64, u32), Rc<CompiledPs>>,
    blends: HashMap<Option<[u8; 7]>, ID3D11BlendState>,
    rasters: HashMap<u32, ID3D11RasterizerState>,
    depth_states: HashMap<Option<(u32, bool)>, ID3D11DepthStencilState>,
    samplers: HashMap<(bool, u32, u32), ID3D11SamplerState>,
    show: Option<ShowShaders>,
    raw_buf: Option<(ID3D11Buffer, usize)>,
    idx_buf: Option<(ID3D11Buffer, usize)>,
    batch_data: BatchData,
    shader_cache: Option<ShaderCache>,
    dxbc_dir: Option<std::path::PathBuf>,
    completed: Option<Completed>,
}

fn surface_format(format: u32) -> Option<DXGI_FORMAT> {
    match format {
        0 => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
        0x0100_0000 => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        _ => None,
    }
}

fn blend_factor(code: u8, alpha: bool) -> Option<D3D11_BLEND> {
    Some(match code {
        0 => D3D11_BLEND_ZERO,
        1 => D3D11_BLEND_ONE,
        2 if alpha => D3D11_BLEND_SRC_ALPHA,
        2 => D3D11_BLEND_SRC_COLOR,
        3 if alpha => D3D11_BLEND_INV_SRC_ALPHA,
        3 => D3D11_BLEND_INV_SRC_COLOR,
        4 => D3D11_BLEND_SRC_ALPHA,
        5 => D3D11_BLEND_INV_SRC_ALPHA,
        6 if alpha => D3D11_BLEND_DEST_ALPHA,
        6 => D3D11_BLEND_DEST_COLOR,
        7 if alpha => D3D11_BLEND_INV_DEST_ALPHA,
        7 => D3D11_BLEND_INV_DEST_COLOR,
        8 => D3D11_BLEND_DEST_ALPHA,
        9 => D3D11_BLEND_INV_DEST_ALPHA,
        10 => D3D11_BLEND_SRC_ALPHA_SAT,
        _ => return None,
    })
}

fn blend_func(func: u8, src: u8, dst: u8, alpha: bool) -> Option<(D3D11_BLEND_OP, D3D11_BLEND, D3D11_BLEND)> {
    let op = match func {
        1 => D3D11_BLEND_OP_ADD,
        2 => D3D11_BLEND_OP_SUBTRACT,
        3 => D3D11_BLEND_OP_REV_SUBTRACT,
        4 => D3D11_BLEND_OP_MIN,
        5 => D3D11_BLEND_OP_MAX,
        _ => return Some((D3D11_BLEND_OP_ADD, D3D11_BLEND_ONE, D3D11_BLEND_ZERO)),
    };
    if matches!(func, 4 | 5) {
        return Some((op, D3D11_BLEND_ONE, D3D11_BLEND_ONE));
    }
    Some((op, blend_factor(src, alpha)?, blend_factor(dst, alpha)?))
}

fn compare(func: u32) -> D3D11_COMPARISON_FUNC {
    match func >> 22 {
        0 => D3D11_COMPARISON_NEVER,
        1 => D3D11_COMPARISON_LESS,
        2 => D3D11_COMPARISON_EQUAL,
        3 => D3D11_COMPARISON_LESS_EQUAL,
        4 => D3D11_COMPARISON_GREATER,
        5 => D3D11_COMPARISON_NOT_EQUAL,
        6 => D3D11_COMPARISON_GREATER_EQUAL,
        _ => D3D11_COMPARISON_ALWAYS,
    }
}

fn words_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn blend_key(b: Option<Blend>) -> Option<[u8; 7]> {
    b.map(|b| {
        [
            b.color_mask,
            b.color_func,
            b.alpha_func,
            b.color_src,
            b.color_dst,
            b.alpha_src,
            b.alpha_dst,
        ]
    })
}

impl Renderer11 {
    pub fn new() -> Result<Self, String> {
        let cx = get()?;
        let front_ccw = std::env::var_os("DIVAX_FRONT_CW").is_none_or(|v| v == "0");
        Ok(Self {
            cx,
            scale_q: 4,
            front_ccw,
            frame: 0,
            surfaces: HashMap::new(),
            depths: HashMap::new(),
            copies: HashMap::new(),
            stale: HashMap::new(),
            textures: HashMap::new(),
            texture_bytes: 0,
            max_texture_bytes: DEFAULT_MAX_TEXTURE_BYTES,
            parsed: HashMap::new(),
            vshaders: HashMap::new(),
            pshaders: HashMap::new(),
            blends: HashMap::new(),
            rasters: HashMap::new(),
            depth_states: HashMap::new(),
            samplers: HashMap::new(),
            show: None,
            raw_buf: None,
            idx_buf: None,
            batch_data: BatchData::default(),
            shader_cache: None,
            dxbc_dir: None,
            completed: None,
        })
    }

    pub fn can_read_guest(&self) -> bool {
        false
    }

    pub fn set_guest(
        &mut self,
        _: *mut u8,
        _: usize,
        _: fn(u32, u32, u64) -> u64,
    ) -> Result<(), String> {
        Err("Direct3D 11 copies frame data".into())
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
            self.surfaces.clear();
            self.depths.clear();
            self.copies.clear();
            self.stale.clear();
            self.scale_q = scale_q;
        }
    }

    pub fn device_name(&self) -> String {
        self.cx.name.clone()
    }

    pub fn set_shader_cache(&mut self, dir: &std::path::Path) {
        self.shader_cache = Some(ShaderCache::open(dir));
        self.dxbc_dir = Some(dir.join("d3d11"));
    }

    pub fn warm(&mut self, seed: &str, mut progress: impl FnMut(usize, usize)) -> usize {
        self.warm_with(seed, |_, done, all| progress(done, all))
    }

    pub fn warm_with(&mut self, seed: &str, mut progress: impl FnMut(&mut Self, usize, usize)) -> usize {
        let Some(cache) = self.shader_cache.take() else {
            return 0;
        };
        let variants = cache.variants(seed);
        let store = cache.store();
        let mut ready = 0;
        let mut outcome = Outcome::default();
        for (i, v) in variants.iter().enumerate() {
            let parsed = self
                .parsed(v.vertex.hash, &store)
                .and_then(|vs| Ok((vs, self.parsed(v.fragment, &store)?)));
            if let Ok((vs, fs)) = parsed
                && fs.program.kind == Kind::Fragment
                && self.shaders(v, (&vs, &fs), &mut outcome).is_ok()
            {
                ready += 1;
            }
            progress(self, i + 1, variants.len());
        }
        self.shader_cache = Some(cache);
        ready
    }

    fn parsed(&mut self, hash: u64, store: &dyn Store) -> Result<Rc<Parsed>, String> {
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
        let made = Rc::new(Parsed {
            program,
            primary,
            secondary,
            sampler_units,
            cubes,
        });
        self.parsed.insert(hash, made.clone());
        Ok(made)
    }

    fn compile(&self, source: &str, entry: &str, stage: naga::ShaderStage) -> Result<Vec<u8>, String> {
        let (hlsl, name) = crate::hlsl::translate_sm50(source, entry, stage)?;
        let profile = match stage {
            naga::ShaderStage::Vertex => "vs_5_0",
            _ => "ps_5_0",
        };
        let key = divax_gfx::hash64(format!("{profile}\n{name}\n{hlsl}").as_bytes());
        let file = self.dxbc_dir.as_ref().map(|d| d.join(format!("{key:016x}.dxbc")));
        if let Some(code) = file.as_ref().and_then(|f| std::fs::read(f).ok()) {
            return Ok(code);
        }
        let code = crate::compile::compile(&hlsl, &name, profile)?;
        if let Some(file) = file {
            let code = code.clone();
            divax_gfx::shader_cache::write_later(move || {
                if let Some(dir) = file.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let partial = file.with_extension("part");
                if std::fs::write(&partial, code).is_ok() {
                    let _ = std::fs::rename(&partial, &file);
                }
            });
        }
        Ok(code)
    }

    fn shaders(
        &mut self,
        v: &Variant,
        (vs, fs): (&Parsed, &Parsed),
        outcome: &mut Outcome,
    ) -> Result<(Rc<CompiledVs>, Rc<CompiledPs>), String> {
        let vkey = VertexKey::new(&v.vertex);
        let vertex = match self.vshaders.get(&vkey) {
            Some(c) => c.clone(),
            None => {
                let info = wgsl::vertex(&vs.program, &vs.primary, &v.vertex)?;
                let code = self.compile(&info.source, "vmain", naga::ShaderStage::Vertex)?;
                let mut shader = None;
                // SAFETY: valid DXBC bytecode.
                unsafe {
                    self.cx
                        .device
                        .CreateVertexShader(&code, None, Some(&mut shader))
                }
                .map_err(err("vertex shader"))?;
                let c = Rc::new(CompiledVs {
                    shader: shader.ok_or("vertex shader")?,
                    info,
                });
                self.vshaders.insert(vkey, c.clone());
                outcome.compiled += 1;
                c
            }
        };
        let fkey = (v.fragment, v.natural);
        let fragment = match self.pshaders.get(&fkey) {
            Some(c) => c.clone(),
            None => {
                let info = wgsl::fragment(&fs.program, &fs.primary, v.natural)?;
                let code = self.compile(&info.source, "fmain", naga::ShaderStage::Fragment)?;
                let mut shader = None;
                // SAFETY: valid DXBC bytecode.
                unsafe {
                    self.cx
                        .device
                        .CreatePixelShader(&code, None, Some(&mut shader))
                }
                .map_err(err("pixel shader"))?;
                let c = Rc::new(CompiledPs {
                    shader: shader.ok_or("pixel shader")?,
                    info,
                });
                self.pshaders.insert(fkey, c.clone());
                outcome.compiled += 1;
                c
            }
        };
        Ok((vertex, fragment))
    }

    fn blend_state(&mut self, blend: Option<Blend>) -> Result<ID3D11BlendState, String> {
        let key = blend_key(blend);
        if let Some(s) = self.blends.get(&key) {
            return Ok(s.clone());
        }
        let mut target = D3D11_RENDER_TARGET_BLEND_DESC {
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_ZERO,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_ZERO,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            ..Default::default()
        };
        if let Some(b) = blend {
            let mut mask = 0u8;
            for (bit, ch) in [
                (1, D3D11_COLOR_WRITE_ENABLE_ALPHA),
                (2, D3D11_COLOR_WRITE_ENABLE_RED),
                (4, D3D11_COLOR_WRITE_ENABLE_GREEN),
                (8, D3D11_COLOR_WRITE_ENABLE_BLUE),
            ] {
                if b.color_mask & bit != 0 {
                    mask |= ch.0 as u8;
                }
            }
            let none = || "blend factor".to_string();
            let (cop, cs, cd) = blend_func(b.color_func, b.color_src, b.color_dst, false).ok_or_else(none)?;
            let (aop, as_, ad) = blend_func(b.alpha_func, b.alpha_src, b.alpha_dst, true).ok_or_else(none)?;
            target = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                RenderTargetWriteMask: mask,
                SrcBlend: cs,
                DestBlend: cd,
                BlendOp: cop,
                SrcBlendAlpha: as_,
                DestBlendAlpha: ad,
                BlendOpAlpha: aop,
            };
        }
        let mut desc = D3D11_BLEND_DESC::default();
        desc.RenderTarget[0] = target;
        let mut state = None;
        // SAFETY: valid description.
        unsafe { self.cx.device.CreateBlendState(&desc, Some(&mut state)) }.map_err(err("blend state"))?;
        let state = state.ok_or("blend state")?;
        self.blends.insert(key, state.clone());
        Ok(state)
    }

    fn raster_state(&mut self, cull: u32) -> Result<ID3D11RasterizerState, String> {
        if let Some(s) = self.rasters.get(&cull) {
            return Ok(s.clone());
        }
        let desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: match cull {
                1 => D3D11_CULL_BACK,
                2 => D3D11_CULL_FRONT,
                _ => D3D11_CULL_NONE,
            },
            FrontCounterClockwise: self.front_ccw.into(),
            DepthClipEnable: true.into(),
            ScissorEnable: true.into(),
            ..Default::default()
        };
        let mut state = None;
        // SAFETY: valid description.
        unsafe { self.cx.device.CreateRasterizerState(&desc, Some(&mut state)) }
            .map_err(err("rasterizer state"))?;
        let state = state.ok_or("rasterizer state")?;
        self.rasters.insert(cull, state.clone());
        Ok(state)
    }

    fn depth_state(&mut self, depth: Option<(u32, bool)>) -> Result<ID3D11DepthStencilState, String> {
        if let Some(s) = self.depth_states.get(&depth) {
            return Ok(s.clone());
        }
        let (enable, write, func) = match depth {
            Some((f, w)) => (true, w, compare(f)),
            None => (false, false, D3D11_COMPARISON_ALWAYS),
        };
        let desc = D3D11_DEPTH_STENCIL_DESC {
            DepthEnable: enable.into(),
            DepthWriteMask: if write {
                D3D11_DEPTH_WRITE_MASK_ALL
            } else {
                D3D11_DEPTH_WRITE_MASK_ZERO
            },
            DepthFunc: func,
            ..Default::default()
        };
        let mut state = None;
        // SAFETY: valid description.
        unsafe { self.cx.device.CreateDepthStencilState(&desc, Some(&mut state)) }
            .map_err(err("depth stencil state"))?;
        let state = state.ok_or("depth stencil state")?;
        self.depth_states.insert(depth, state.clone());
        Ok(state)
    }

    fn sampler(&mut self, t: &Texture) -> Result<ID3D11SamplerState, String> {
        let key = (t.mag_filter != 0, t.u_addr, t.v_addr);
        if let Some(s) = self.samplers.get(&key) {
            return Ok(s.clone());
        }
        let wrap = |mode| match mode {
            0 => D3D11_TEXTURE_ADDRESS_WRAP,
            1 => D3D11_TEXTURE_ADDRESS_MIRROR,
            _ => D3D11_TEXTURE_ADDRESS_CLAMP,
        };
        let desc = D3D11_SAMPLER_DESC {
            Filter: if key.0 {
                D3D11_FILTER_MIN_MAG_MIP_LINEAR
            } else {
                D3D11_FILTER_MIN_MAG_MIP_POINT
            },
            AddressU: wrap(key.1),
            AddressV: wrap(key.2),
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: 0.0,
            ..Default::default()
        };
        let mut state = None;
        // SAFETY: valid description.
        unsafe { self.cx.device.CreateSamplerState(&desc, Some(&mut state)) }.map_err(err("sampler"))?;
        let state = state.ok_or("sampler")?;
        self.samplers.insert(key, state.clone());
        Ok(state)
    }

    fn target_image(&self, format: DXGI_FORMAT, width: u32, height: u32) -> Result<Tex, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        // SAFETY: plain texture and view creation.
        unsafe {
            let mut tex = None;
            self.cx
                .device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(err("render target"))?;
            let texture = tex.ok_or("render target")?;
            let mut rtv = None;
            self.cx
                .device
                .CreateRenderTargetView(&texture, None, Some(&mut rtv))
                .map_err(err("RTV"))?;
            let mut srv = None;
            self.cx
                .device
                .CreateShaderResourceView(&texture, None, Some(&mut srv))
                .map_err(err("SRV"))?;
            let rtv = rtv.ok_or("RTV")?;
            self.cx.immediate.ClearRenderTargetView(&rtv, &[0.0; 4]);
            Ok(Rc::new(Image {
                texture,
                srv,
                rtv: Some(rtv),
                dsv: None,
                format,
                width,
                height,
            }))
        }
    }

    fn depth_image(&self, width: u32, height: u32) -> Result<Tex, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DEPTH_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
            ..Default::default()
        };
        // SAFETY: plain texture and view creation.
        unsafe {
            let mut tex = None;
            self.cx
                .device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(err("depth texture"))?;
            let texture = tex.ok_or("depth texture")?;
            let mut dsv = None;
            self.cx
                .device
                .CreateDepthStencilView(&texture, None, Some(&mut dsv))
                .map_err(err("DSV"))?;
            Ok(Rc::new(Image {
                texture,
                srv: None,
                rtv: None,
                dsv,
                format: DEPTH_FORMAT,
                width,
                height,
            }))
        }
    }

    fn uploaded(&mut self, t: &Texture, data: &Data) -> Result<Tex, String> {
        let size = texture::top_level_size(t).map_err(|e| e.to_string())?;
        let hash = data
            .find(t.data, size)
            .filter(|(_, at)| *at == 0)
            .ok_or("no texture data")?
            .0;
        let now = self.frame as u64;
        if let Some(found) = self.textures.get_mut(&(hash, *t)) {
            found.1 = now;
            return Ok(found.0.clone());
        }
        let bytes = data.bytes(t.data, size).ok_or("no texture data")?;
        let base = t.format >> 24;
        let swiz = (t.format >> 12) & 7;
        let cube = t.is_cube();
        let faces = if cube { 6 } else { 1 };
        let hw_bc = (swiz == 0
            && t.width >= 4
            && t.height >= 4
            && t.width.is_multiple_of(4)
            && t.height.is_multiple_of(4))
        .then_some(match base {
            texture::UBC1 => Some((DXGI_FORMAT_BC1_UNORM, 8u32)),
            texture::UBC2 => Some((DXGI_FORMAT_BC2_UNORM, 16u32)),
            texture::UBC3 => Some((DXGI_FORMAT_BC3_UNORM, 16u32)),
            _ => None,
        })
        .flatten();
        let (format, row_pitch, raw) = if let Some((fmt, bpb)) = hw_bc {
            (
                fmt,
                (t.width / 4) * bpb,
                texture::unswizzle_bc(t, &bytes).map_err(|e| e.to_string())?,
            )
        } else if base == texture::F16X4 {
            (
                DXGI_FORMAT_R16G16B16A16_FLOAT,
                t.width * 8,
                texture::decode_f16x4(t, &bytes).map_err(|e| e.to_string())?,
            )
        } else {
            (
                DXGI_FORMAT_R8G8B8A8_UNORM,
                t.width * 4,
                texture::decode_rgba8(t, &bytes).map_err(|e| e.to_string())?,
            )
        };
        if cube && t.width != t.height {
            return Err("cube face is not square".into());
        }
        let face_bytes = raw.len() / faces;
        let mut init = Vec::with_capacity(faces);
        for f in 0..faces {
            init.push(D3D11_SUBRESOURCE_DATA {
                pSysMem: raw[f * face_bytes..].as_ptr().cast(),
                SysMemPitch: row_pitch,
                SysMemSlicePitch: face_bytes as u32,
            });
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: t.width,
            Height: t.height,
            MipLevels: 1,
            ArraySize: faces as u32,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            MiscFlags: if cube {
                D3D11_RESOURCE_MISC_TEXTURECUBE.0 as u32
            } else {
                0
            },
            ..Default::default()
        };
        // SAFETY: `init` points into `raw`, which lives across `CreateTexture2D`.
        let made = unsafe {
            let mut tex = None;
            self.cx
                .device
                .CreateTexture2D(&desc, Some(init.as_ptr()), Some(&mut tex))
                .map_err(err("texture"))?;
            let texture = tex.ok_or("texture")?;
            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: if cube {
                    D3D_SRV_DIMENSION_TEXTURECUBE
                } else {
                    D3D_SRV_DIMENSION_TEXTURE2D
                },
                Anonymous: if cube {
                    D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        TextureCube: D3D11_TEXCUBE_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                        },
                    }
                } else {
                    D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                        },
                    }
                },
            };
            let mut srv = None;
            self.cx
                .device
                .CreateShaderResourceView(&texture, Some(&srv_desc), Some(&mut srv))
                .map_err(err("texture SRV"))?;
            Rc::new(Image {
                texture,
                srv,
                rtv: None,
                dsv: None,
                format,
                width: t.width,
                height: t.height,
            })
        };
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
                if self.textures.remove(&k).is_some() {
                    self.texture_bytes = self.texture_bytes.saturating_sub(b);
                }
            }
        }
        self.textures.insert((hash, *t), (made.clone(), now, tex_bytes));
        Ok(made)
    }

    fn bound(
        &mut self,
        t: &Texture,
        target: u32,
        data: &Data,
        copied: &mut HashMap<(u32, u32, u32), Tex>,
    ) -> Result<Tex, String> {
        let Some(s) = self.surfaces.get(&t.data) else {
            return self.uploaded(t, data);
        };
        if t.data != target && (t.width, t.height) == (s.desc.width, s.desc.height) {
            return Ok(s.texture.clone());
        }
        let (source, desc) = (s.texture.clone(), s.desc);
        let key = (t.data, t.width, t.height);
        if let Some(c) = copied.get(&key) {
            return Ok(c.clone());
        }
        let full = (t.data, t.width, t.height, desc.format);
        let copy = match self.copies.get(&full) {
            Some(c) => c.clone(),
            None => {
                self.stale.insert(full, Some(EVERYWHERE));
                let c = self.target_image(
                    source.format,
                    scale_dim(t.width, self.scale_q),
                    scale_dim(t.height, self.scale_q),
                )?;
                self.copies.insert(full, c.clone());
                c
            }
        };
        let (width, height) = (
            scale_dim(t.width.min(desc.width), self.scale_q) as usize,
            scale_dim(t.height.min(desc.height), self.scale_q) as usize,
        );
        let Some([x0, y0, x1, y1]) = self.stale.get(&full).copied().unwrap_or(Some(EVERYWHERE))
        else {
            copied.insert(key, copy.clone());
            return Ok(copy);
        };
        self.stale.insert(full, None);
        let (x1, y1) = (x1.min(width), y1.min(height));
        if x0 < x1 && y0 < y1 {
            let region = D3D11_BOX {
                left: x0 as u32,
                top: y0 as u32,
                front: 0,
                right: x1 as u32,
                bottom: y1 as u32,
                back: 1,
            };
            // SAFETY: both textures live and region lies inside both.
            unsafe {
                self.cx.immediate.CopySubresourceRegion(
                    &copy.texture,
                    0,
                    x0 as u32,
                    y0 as u32,
                    0,
                    &source.texture,
                    0,
                    Some(&region),
                );
            }
        }
        copied.insert(key, copy.clone());
        Ok(copy)
    }

    fn target(&mut self, desc: ColorSurface, frame: u64) -> Result<Tex, String> {
        let format =
            surface_format(desc.format).ok_or(format!("surface format 0x{:08x}", desc.format))?;
        if let Some(s) = self.surfaces.get_mut(&desc.data)
            && (s.desc.width, s.desc.height, s.desc.format)
                == (desc.width, desc.height, desc.format)
        {
            s.drawn = frame;
            s.desc = desc;
            return Ok(s.texture.clone());
        }
        let texture = self.target_image(
            format,
            scale_dim(desc.width, self.scale_q),
            scale_dim(desc.height, self.scale_q),
        )?;
        self.touched(desc.data, EVERYWHERE);
        self.surfaces.insert(
            desc.data,
            Target {
                desc,
                texture: texture.clone(),
                drawn: frame,
            },
        );
        Ok(texture)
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
            return Ok((base + at, self.batch_data.raw.len() - (base + at)));
        }
        let bytes = data.store.blob(hash).ok_or_else(missing)?;
        let (base, len) = self.batch_data.alloc_raw(&bytes);
        self.batch_data.blobs.insert(hash, base);
        Ok((base + at, len.saturating_sub(at)))
    }

    fn raw_slice(offset: usize, size: usize) -> RawSlice {
        let aligned = offset / RAW_ALIGN * RAW_ALIGN;
        let rest = (offset - aligned) as u32;
        RawSlice {
            offset: aligned,
            size: (size + rest as usize).next_multiple_of(4).max(16),
            rest,
        }
    }

    fn stage_indices(&mut self, data: &Data) -> Result<(usize, DXGI_FORMAT, u32), String> {
        let draw = data.draw;
        let wide = draw.index_format != 0;
        let unit = if wide { 4 } else { 2 };
        let size = draw.index_count * unit;
        let bytes = data.bytes(draw.indices, size).ok_or("no index data")?;
        if draw.primitive >> 26 == 0 {
            let count = draw.index_count / 3 * 3;
            let format = if wide {
                DXGI_FORMAT_R32_UINT
            } else {
                DXGI_FORMAT_R16_UINT
            };
            let at = self.batch_data.alloc_indices(&bytes, unit as usize);
            return Ok((at, format, count));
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
        let count = (list.len() / 4) as u32;
        let at = self.batch_data.alloc_indices(&list, 4);
        Ok((at, DXGI_FORMAT_R32_UINT, count))
    }

    fn ready(
        &mut self,
        data: &Data,
        scene: &Scene,
        copied: &mut HashMap<(u32, u32, u32), Tex>,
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
            let bound = self
                .bound(&t, desc.data, data, copied)
                .map_err(|e| format!("texture {unit}: {e}"))?;
            if t.format >> 24 == texture::F16X4 {
                natural |= 1 << unit;
            }
            if (fs.cubes >> unit & 1 != 0) != t.is_cube() {
                return Err(format!("texture {unit}: cube expectation does not match"));
            }
            textures.push((unit, bound, self.sampler(&t)?));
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
        let (vertex, fragment) = self.shaders(&variant, (&vs, &fs), outcome)?;
        let blend = self.blend_state(fp.blend)?;
        let raster = self.raster_state(draw.state.cull_mode.min(3))?;
        let depth_state = self.depth_state(depth.then_some((draw.state.depth_func, draw.state.depth_write)))?;

        let mut attributes = |parsed: &Parsed, (address, size): (u32, u32)| {
            let size = size & !3;
            if size == 0 {
                let (at, len) = self.batch_data.alloc_raw(&[0; 16]);
                let sa = secondary_attributes(&parsed.program, &parsed.secondary, &[])?;
                return Ok::<_, String>((sa, at, len, 0));
            }
            let uniforms = data.bytes(address, size).ok_or("no uniform data")?;
            let sa = secondary_attributes(&parsed.program, &parsed.secondary, &uniforms)?;
            let (at, len) = self.stage_blob(data, address, size, "uniform")?;
            Ok((sa, at, len, size / 4))
        };
        let (vertex_sa, vat, vlen, vwords) = attributes(&vs, draw.vertex_uniforms)?;
        let (fragment_sa, fat, flen, fwords) = attributes(&fs, draw.fragment_uniforms)?;
        let vertex_uniforms = Self::raw_slice(vat, vlen);
        let fragment_uniforms = Self::raw_slice(fat, flen);
        if !vertex_uniforms.rest.is_multiple_of(4) || !fragment_uniforms.rest.is_multiple_of(4) {
            return Err("uniforms at an unaligned address".into());
        }
        let mut streams = Vec::with_capacity(vertex.info.streams.len());
        for &s in &vertex.info.streams {
            let address = draw
                .vertex_streams
                .iter()
                .find(|(i, _)| *i == s)
                .map(|(_, address)| *address)
                .ok_or("stream not bound")?;
            let (at, len) = self.stage_blob(data, address, 1, "vertex")?;
            streams.push((s, Self::raw_slice(at, len)));
        }
        let mut vinfo = [0u32; vertex_info::LEN];
        vinfo[vertex_info::OFFSET..vertex_info::OFFSET + 3]
            .copy_from_slice(&view.offset.map(f32::to_bits));
        vinfo[vertex_info::SCALE..vertex_info::SCALE + 3]
            .copy_from_slice(&view.scale.map(f32::to_bits));
        vinfo[vertex_info::SIZE] = (desc.width as f32).to_bits();
        vinfo[vertex_info::SIZE + 1] = (desc.height as f32).to_bits();
        vinfo[vertex_info::WORDS] = vwords;
        vinfo[vertex_info::UB_BASE] = vertex_uniforms.rest / 4;
        for (s, b) in &streams {
            vinfo[vertex_info::STREAM_BASE + *s as usize] = b.rest;
        }
        let mut finfo = [0u32; fragment_info::LEN];
        finfo[fragment_info::WORDS] = fwords;
        finfo[fragment_info::INV_SCALE] = (4.0 / self.scale_q as f32).to_bits();
        finfo[fragment_info::UB_BASE] = fragment_uniforms.rest / 4;
        let sa_vlen = (vertex.info.sa_words.max(4) as usize).min(256);
        let sa_flen = (fragment.info.sa_words.max(4) as usize).min(256);
        let vertex_sa = self.batch_data.alloc_raw(&words_bytes(&vertex_sa[..sa_vlen]));
        let fragment_sa = self.batch_data.alloc_raw(&words_bytes(&fragment_sa[..sa_flen]));
        let vertex_info = self.batch_data.alloc_raw(&words_bytes(&vinfo));
        let fragment_info = self.batch_data.alloc_raw(&words_bytes(&finfo));
        let (index_offset, index_format, index_count) = self.stage_indices(data)?;
        let q = self.scale_q;
        Ok(Some(Ready {
            vs: vertex.shader.clone(),
            ps: fragment.shader.clone(),
            blend,
            raster,
            depth: depth_state,
            vertex_sa,
            fragment_sa,
            vertex_info,
            fragment_info,
            vertex_uniforms,
            fragment_uniforms,
            streams,
            textures,
            scissor: RECT {
                left: scale_coord(left, q) as i32,
                top: scale_coord(top, q) as i32,
                right: scale_dim(right, q) as i32,
                bottom: scale_dim(bottom, q) as i32,
            },
            index_offset,
            index_format,
            index_count,
        }))
    }

    fn upload_dynamic(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        slot: &mut Option<(ID3D11Buffer, usize)>,
        bytes: &[u8],
        bind: D3D11_BIND_FLAG,
        misc: u32,
    ) -> Result<ID3D11Buffer, String> {
        let need = bytes.len().max(256).next_multiple_of(16);
        let rebuild = slot.as_ref().is_none_or(|(_, cap)| *cap < need);
        if rebuild {
            let cap = need.next_power_of_two().max(64 * 1024);
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: cap as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: bind.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: misc,
                StructureByteStride: 0,
            };
            let mut buf = None;
            // SAFETY: valid buffer desc.
            unsafe { device.CreateBuffer(&desc, None, Some(&mut buf)) }.map_err(err("dynamic buffer"))?;
            *slot = Some((buf.ok_or("dynamic buffer")?, cap));
        }
        let buf = slot.as_ref().expect("set above").0.clone();
        if !bytes.is_empty() {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: `buf` is dynamic and writable; `bytes.len() <= cap`.
            unsafe {
                ctx.Map(&buf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                    .map_err(err("map buffer"))?;
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.pData.cast(), bytes.len());
                ctx.Unmap(&buf, 0);
            }
        }
        Ok(buf)
    }

    fn make_raw_srv(
        device: &ID3D11Device,
        buf: &ID3D11Buffer,
        offset: usize,
        size: usize,
        total: usize,
    ) -> Result<ID3D11ShaderResourceView, String> {
        let avail = total.saturating_sub(offset);
        let len = size.min(avail).max(4);
        let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D_SRV_DIMENSION_BUFFEREX,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                BufferEx: D3D11_BUFFEREX_SRV {
                    FirstElement: (offset / 4) as u32,
                    NumElements: (len / 4).max(1) as u32,
                    Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32,
                },
            },
        };
        let mut srv = None;
        // SAFETY: `buf` is a raw-view buffer and `FirstElement + NumElements` fits inside it.
        unsafe { device.CreateShaderResourceView(buf, Some(&desc), Some(&mut srv)) }
            .map_err(err("raw SRV"))?;
        srv.ok_or_else(|| "raw SRV".into())
    }

    fn encode_pass(
        &mut self,
        target: &Image,
        depth: Option<&Image>,
        first: bool,
        batch: &[Ready],
    ) -> Result<(), String> {
        let ctx = &self.cx.immediate;
        let device = &self.cx.device;
        let empty_srvs: [Option<ID3D11ShaderResourceView>; SRV_SLOTS] = [const { None }; SRV_SLOTS];
        // SAFETY: unbind SRVs before setting render target so no hazard warning occurs.
        unsafe {
            ctx.PSSetShaderResources(0, Some(&empty_srvs));
            ctx.VSSetShaderResources(0, Some(&empty_srvs[..FRAGMENT_BINDINGS as usize]));
            let rtv = target.rtv.clone();
            let dsv = depth.and_then(|d| d.dsv.as_ref());
            if first && let Some(dsv) = dsv {
                ctx.ClearDepthStencilView(dsv, D3D11_CLEAR_DEPTH.0, 1.0, 0);
            }
            ctx.OMSetRenderTargets(Some(&[rtv]), dsv);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: target.width as f32,
                Height: target.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        }
        if batch.is_empty() {
            return Ok(());
        }
        let raw_total = self.batch_data.raw.len().max(16);
        let raw_buf = Self::upload_dynamic(
            device,
            ctx,
            &mut self.raw_buf,
            &self.batch_data.raw,
            D3D11_BIND_SHADER_RESOURCE,
            D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
        )?;
        let idx_buf = Self::upload_dynamic(
            device,
            ctx,
            &mut self.idx_buf,
            &self.batch_data.indices,
            D3D11_BIND_INDEX_BUFFER,
            0,
        )?;
        for r in batch {
            if r.index_count == 0 {
                continue;
            }
            let mut vs_srvs: [Option<ID3D11ShaderResourceView>; FRAGMENT_BINDINGS as usize] =
                [const { None }; FRAGMENT_BINDINGS as usize];
            vs_srvs[0] = Some(Self::make_raw_srv(device, &raw_buf, r.vertex_sa.0, r.vertex_sa.1, raw_total)?);
            vs_srvs[1] = Some(Self::make_raw_srv(device, &raw_buf, r.vertex_info.0, r.vertex_info.1, raw_total)?);
            vs_srvs[2] = Some(Self::make_raw_srv(
                device,
                &raw_buf,
                r.vertex_uniforms.offset,
                r.vertex_uniforms.size,
                raw_total,
            )?);
            for (s, b) in &r.streams {
                let slot = (STREAM_BINDINGS + *s) as usize;
                if slot < vs_srvs.len() {
                    vs_srvs[slot] = Some(Self::make_raw_srv(device, &raw_buf, b.offset, b.size, raw_total)?);
                }
            }
            let mut ps_srvs: [Option<ID3D11ShaderResourceView>; SRV_SLOTS] =
                [const { None }; SRV_SLOTS];
            ps_srvs[FRAGMENT_BINDINGS as usize] =
                Some(Self::make_raw_srv(device, &raw_buf, r.fragment_sa.0, r.fragment_sa.1, raw_total)?);
            ps_srvs[(FRAGMENT_BINDINGS + 1) as usize] =
                Some(Self::make_raw_srv(device, &raw_buf, r.fragment_info.0, r.fragment_info.1, raw_total)?);
            ps_srvs[(FRAGMENT_BINDINGS + 2) as usize] = Some(Self::make_raw_srv(
                device,
                &raw_buf,
                r.fragment_uniforms.offset,
                r.fragment_uniforms.size,
                raw_total,
            )?);
            let mut samplers: [Option<ID3D11SamplerState>; MAX_UNITS as usize] =
                [const { None }; MAX_UNITS as usize];
            for (unit, tex, samp) in &r.textures {
                let tslot = (TEXTURE_BINDINGS + *unit) as usize;
                if tslot < ps_srvs.len() {
                    ps_srvs[tslot] = tex.srv.clone();
                }
                if (*unit as usize) < samplers.len() {
                    samplers[*unit as usize] = Some(samp.clone());
                }
            }
            // SAFETY: all COM objects live across the draw call.
            unsafe {
                ctx.VSSetShader(&r.vs, None);
                ctx.PSSetShader(&r.ps, None);
                ctx.OMSetBlendState(&r.blend, None, u32::MAX);
                ctx.RSSetState(&r.raster);
                ctx.OMSetDepthStencilState(&r.depth, 0);
                ctx.RSSetScissorRects(Some(&[r.scissor]));
                ctx.VSSetShaderResources(0, Some(&vs_srvs));
                ctx.PSSetShaderResources(0, Some(&ps_srvs));
                ctx.PSSetSamplers(0, Some(&samplers));
                ctx.IASetIndexBuffer(&idx_buf, r.index_format, r.index_offset as u32);
                ctx.DrawIndexed(r.index_count, 0, 0);
            }
        }
        Ok(())
    }

    fn reach(batch: &[Ready]) -> Option<Rect> {
        batch.iter().fold(None, |acc, r| {
            let s = r.scissor;
            union(
                acc,
                [s.left as usize, s.top as usize, s.right as usize, s.bottom as usize],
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
        let target = self.target(desc, frame.index)?;
        let depth = if scene.depth.is_some() {
            let key = (
                scale_dim(desc.width, self.scale_q),
                scale_dim(desc.height, self.scale_q),
            );
            let d = match self.depths.get(&key) {
                Some(d) => d.clone(),
                None => {
                    let d = self.depth_image(key.0, key.1)?;
                    self.depths.insert(key, d.clone());
                    d
                }
            };
            Some(d)
        } else {
            None
        };
        let mut copied = HashMap::new();
        let mut batch = Vec::new();
        let mut first = true;
        self.batch_data.clear();
        for draw in &scene.draws {
            if !batch.is_empty() && self.samples_surface(draw, desc.data, store) {
                if let Some(rect) = Self::reach(&batch) {
                    self.touched(desc.data, rect);
                }
                self.encode_pass(&target, depth.as_deref(), first, &batch)?;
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
            self.encode_pass(&target, depth.as_deref(), first, &batch)?;
        }
        self.batch_data.clear();
        Ok(())
    }

    pub fn render(&mut self, frame: &Frame, store: &dyn Store) -> Outcome {
        self.surfaces
            .retain(|_, s| frame.index.saturating_sub(s.drawn) <= surface_life());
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
        layer: &mut WindowLayer11,
    ) -> (Outcome, Result<(), String>) {
        let outcome = self.render(frame, store);
        let shown = self.present(display_address, layer);
        (outcome, shown)
    }

    fn show_shaders(&mut self) -> Result<&ShowShaders, String> {
        if self.show.is_none() {
            let vcode = self.compile(wgsl::SHOW, "vshow", naga::ShaderStage::Vertex)?;
            let fcode = self.compile(wgsl::SHOW, "fshow", naga::ShaderStage::Fragment)?;
            let bcode = self.compile(wgsl::SHOW, "fback", naga::ShaderStage::Fragment)?;
            let blend = self.blend_state(None)?;
            let raster = self.raster_state(0)?;
            let depth = self.depth_state(None)?;
            // SAFETY: valid DXBC and sampler desc.
            let made = unsafe {
                let mut vs = None;
                self.cx
                    .device
                    .CreateVertexShader(&vcode, None, Some(&mut vs))
                    .map_err(err("vshow"))?;
                let mut ps_show = None;
                self.cx
                    .device
                    .CreatePixelShader(&fcode, None, Some(&mut ps_show))
                    .map_err(err("fshow"))?;
                let mut ps_back = None;
                self.cx
                    .device
                    .CreatePixelShader(&bcode, None, Some(&mut ps_back))
                    .map_err(err("fback"))?;
                let sdesc = D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: 0.0,
                    ..Default::default()
                };
                let mut sampler = None;
                self.cx
                    .device
                    .CreateSamplerState(&sdesc, Some(&mut sampler))
                    .map_err(err("show sampler"))?;
                ShowShaders {
                    vs: vs.ok_or("vshow")?,
                    ps_show: ps_show.ok_or("fshow")?,
                    ps_back: ps_back.ok_or("fback")?,
                    sampler: sampler.ok_or("show sampler")?,
                    blend,
                    raster,
                    depth,
                }
            };
            self.show = Some(made);
        }
        Ok(self.show.as_ref().expect("set above"))
    }

    pub fn present(&mut self, address: u32, layer: &mut WindowLayer11) -> Result<(), String> {
        let s = self.surfaces.get(&address).ok_or("no surface")?;
        let (texture, w, h) = (
            s.texture.clone(),
            f64::from(s.desc.width),
            f64::from(s.desc.height),
        );
        self.show_shaders()?;
        let show = self.show.as_ref().expect("set above");
        let cx = self.cx;
        let Some(sc) = layer.ensure(cx)? else {
            return Ok(());
        };
        let (ww, wh) = (f64::from(sc.width), f64::from(sc.height));
        let fit = divax_gfx::screen::fit();
        let rect = divax_gfx::screen::place(fit, (w, h), (ww, wh));
        let ctx = &cx.immediate;
        // SAFETY: live swapchain RTV, shaders, and source texture SRV.
        unsafe {
            ctx.ClearRenderTargetView(&sc.rtv, &[0.0, 0.0, 0.0, 1.0]);
            ctx.OMSetRenderTargets(Some(&[Some(sc.rtv.clone())]), None);
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.OMSetBlendState(&show.blend, None, u32::MAX);
            ctx.RSSetState(&show.raster);
            ctx.OMSetDepthStencilState(&show.depth, 0);
            ctx.VSSetShader(&show.vs, None);
            // `wgsl::SHOW`: binding 0 = texture (t0), binding 1 = sampler (s1).
            ctx.PSSetShaderResources(0, Some(std::slice::from_ref(&texture.srv)));
            ctx.PSSetSamplers(1, Some(&[Some(show.sampler.clone())]));
            if fit == divax_gfx::screen::Fit::Ambient {
                let bars = divax_gfx::screen::bars(rect, (ww, wh));
                if !bars.is_empty() {
                    let zoom = divax_gfx::screen::place(divax_gfx::screen::Fit::Zoom, (w, h), (ww, wh));
                    ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                        TopLeftX: zoom[0] as f32,
                        TopLeftY: zoom[1] as f32,
                        Width: zoom[2] as f32,
                        Height: zoom[3] as f32,
                        MinDepth: 0.0,
                        MaxDepth: 1.0,
                    }]));
                    ctx.PSSetShader(&show.ps_back, None);
                    for [bx, by, bw, bh] in bars {
                        ctx.RSSetScissorRects(Some(&[RECT {
                            left: bx as i32,
                            top: by as i32,
                            right: (bx + bw) as i32,
                            bottom: (by + bh) as i32,
                        }]));
                        ctx.Draw(3, 0);
                    }
                }
            }
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: rect[0] as f32,
                TopLeftY: rect[1] as f32,
                Width: rect[2] as f32,
                Height: rect[3] as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            ctx.RSSetScissorRects(Some(&[RECT {
                left: 0,
                top: 0,
                right: ww as i32,
                bottom: wh as i32,
            }]));
            ctx.PSSetShader(&show.ps_show, None);
            ctx.Draw(3, 0);
            // Unbind SRV so the surface can be rendered to next frame cleanly.
            ctx.PSSetShaderResources(0, Some(&[None]));
        }
        layer.present(crate::layer::now_ns())
    }

    pub fn surfaces(&self) -> Vec<u32> {
        self.surfaces.keys().copied().collect()
    }

    pub fn read(&mut self, address: u32) -> Result<(u32, u32, Vec<u8>), String> {
        let s = self.surfaces.get(&address).ok_or("no surface")?;
        let texture = s.texture.clone();
        let half = s.desc.format != 0;
        let (w, h) = (texture.width, texture.height);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: texture.format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        // SAFETY: staging texture copy and CPU readback.
        unsafe {
            let mut staging = None;
            self.cx
                .device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .map_err(err("staging texture"))?;
            let staging = staging.ok_or("staging texture")?;
            self.cx.immediate.CopyResource(&staging, &texture.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.cx
                .immediate
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(err("map staging"))?;
            let pitch = mapped.RowPitch as usize;
            let mut rgb = Vec::with_capacity((w * h * 3) as usize);
            let base = mapped.pData.cast::<u8>();
            for y in 0..h as usize {
                let row = std::slice::from_raw_parts(base.add(y * pitch), w as usize * if half { 8 } else { 4 });
                if half {
                    for p in row.as_chunks::<8>().0 {
                        for c in 0..3 {
                            let v = texture::half(u16::from_le_bytes([p[2 * c], p[2 * c + 1]]));
                            rgb.push((v.clamp(0.0, 1.0) * 255.0).round() as u8);
                        }
                    }
                } else {
                    for p in row.as_chunks::<4>().0 {
                        rgb.extend_from_slice(&p[..3]);
                    }
                }
            }
            self.cx.immediate.Unmap(&staging, 0);
            Ok((w, h, rgb))
        }
    }

    pub fn finish(&mut self) {
        // SAFETY: flushes queued commands on the immediate context.
        unsafe { self.cx.immediate.Flush() };
    }

    pub fn forget_surfaces(&mut self) {
        self.surfaces.clear();
    }

    pub fn max_units() -> u32 {
        MAX_UNITS
    }
}

impl Drop for Renderer11 {
    fn drop(&mut self) {
        divax_gfx::shader_cache::flush_writes();
    }
}
