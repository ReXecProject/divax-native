//! One Direct3D 12 device, direct queue and fence for the process, made on first use, as
//! `divax-vulkan`'s context. The adapter is the high-performance one (`DIVAX_GPU=<part of the
//! name>` picks another); `DIVAX_D3D12_DEBUG=1` turns on the debug layer.

use std::sync::{Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FEATURE_D3D12_OPTIONS,
    D3D12_FEATURE_DATA_D3D12_OPTIONS, D3D12_FENCE_FLAG_NONE, D3D12CreateDevice,
    D3D12GetDebugInterface, ID3D12CommandQueue, ID3D12Debug, ID3D12Device, ID3D12Device3,
    ID3D12Fence,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_DEBUG,
    DXGI_CREATE_FACTORY_FLAGS, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IDXGIAdapter1, IDXGIFactory6,
};

pub struct Context {
    pub factory: IDXGIFactory6,
    pub adapter: IDXGIAdapter1,
    pub device: ID3D12Device,
    /// Submissions go through this lock, as on Vulkan.
    pub queue: Mutex<ID3D12CommandQueue>,
    /// Signalled with rising values as submissions finish.
    pub fence: ID3D12Fence,
    pub name: String,
    /// `ID3D12Device3::OpenExistingHeapFromAddress`: the game's memory as a GPU heap, read in
    /// place (zero copy).
    pub open_existing_heap: bool,
    /// Typed UAV loads and the resource binding tier, for the record.
    pub binding_tier: i32,
}

// SAFETY: Direct3D 12 devices, queues and fences are free-threaded; the queue is behind a lock.
unsafe impl Send for Context {}
// SAFETY: as above.
unsafe impl Sync for Context {}

static CONTEXT: OnceLock<Result<Context, String>> = OnceLock::new();

/// The process's Direct3D 12 context, made the first time it is asked for.
pub fn get() -> Result<&'static Context, String> {
    CONTEXT
        .get_or_init(|| {
            // SAFETY: COM calls with valid arguments; failures are returned.
            unsafe { Context::new() }
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// The adapter Direct3D 12 uses, its memory and its zero-copy support, for `divaxctl gpu-check`.
pub fn adapter_info() -> Result<String, String> {
    let cx = get()?;
    // SAFETY: a plain query of the adapter.
    let desc = unsafe { cx.adapter.GetDesc1() }.map_err(|e| e.to_string())?;
    Ok(format!(
        "{} · {} MiB video memory, {} MiB shared · resource binding tier {} · {}",
        cx.name,
        desc.DedicatedVideoMemory >> 20,
        desc.SharedSystemMemory >> 20,
        cx.binding_tier,
        if cx.open_existing_heap {
            "can read the game's memory in place"
        } else {
            "copies frame data"
        }
    ))
}

impl Context {
    unsafe fn new() -> Result<Self, String> {
        let debug = std::env::var_os("DIVAX_D3D12_DEBUG").is_some_and(|v| v != "0");
        unsafe {
            if debug {
                let mut layer: Option<ID3D12Debug> = None;
                if D3D12GetDebugInterface(&mut layer).is_ok()
                    && let Some(layer) = layer
                {
                    layer.EnableDebugLayer();
                }
            }
            let flags = if debug {
                DXGI_CREATE_FACTORY_DEBUG
            } else {
                DXGI_CREATE_FACTORY_FLAGS(0)
            };
            let factory: IDXGIFactory6 =
                CreateDXGIFactory2(flags).map_err(|e| format!("DXGI: {e}"))?;
            let wanted = std::env::var("DIVAX_GPU").ok().map(|w| w.to_ascii_lowercase());
            let mut chosen: Option<(IDXGIAdapter1, String, ID3D12Device)> = None;
            for i in 0.. {
                let adapter = factory
                    .EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                        i,
                        DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
                    )
                    .or_else(|_| factory.EnumAdapters1(i));
                let Ok(adapter) = adapter else {
                    break;
                };
                let Ok(desc) = adapter.GetDesc1() else { continue };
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
                let mut device: Option<ID3D12Device> = None;
                if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).is_ok()
                    && let Some(device) = device
                {
                    chosen = Some((adapter, name, device));
                    break;
                }
            }
            let (adapter, name, device) = chosen.ok_or("no GPU with Direct3D 12")?;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .map_err(|e| format!("{name}: command queue: {e}"))?;
            let fence: ID3D12Fence = device
                .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .map_err(|e| format!("{name}: fence: {e}"))?;
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
            let _ = device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS,
                (&raw mut options).cast(),
                std::mem::size_of_val(&options) as u32,
            );
            // On Xbox One / UWP, guest memory is lazily committed (MEM_RESERVE + fault commit),
            // so `OpenExistingHeapFromAddress` over the entire 4 GiB space is disabled in favor
            // of the upload arena.
            let open_existing_heap = !cfg!(target_vendor = "uwp")
                && windows::core::Interface::cast::<ID3D12Device3>(&device).is_ok();
            Ok(Self {
                factory,
                adapter,
                device,
                queue: Mutex::new(queue),
                fence,
                name,
                open_existing_heap,
                binding_tier: options.ResourceBindingTier.0,
            })
        }
    }
}
