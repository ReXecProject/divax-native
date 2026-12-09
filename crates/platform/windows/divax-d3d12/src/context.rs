//! One Direct3D 12 device, direct queue and fence for the process, made on first use, as
//! `divax-vulkan`'s context. The adapter is the high-performance one (`DIVAX_GPU=<part of the
//! name>` picks another); `DIVAX_D3D12_DEBUG=1` turns on the debug layer.

use std::sync::{Arc, Mutex};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FEATURE_ARCHITECTURE1,
    D3D12_FEATURE_D3D12_OPTIONS, D3D12_FEATURE_DATA_ARCHITECTURE1,
    D3D12_FEATURE_DATA_D3D12_OPTIONS, D3D12_FENCE_FLAG_NONE, D3D12CreateDevice,
    D3D12GetDebugInterface, ID3D12CommandQueue, ID3D12Debug, ID3D12Device, ID3D12Device3,
    ID3D12Fence,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_DEBUG,
    DXGI_CREATE_FACTORY_FLAGS, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IDXGIAdapter1, IDXGIFactory6,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuVendor {
    Amd,
    Intel,
    Nvidia,
    Other,
}

impl GpuVendor {
    fn from_id(vendor_id: u32) -> Self {
        match vendor_id {
            0x1002 => Self::Amd,
            0x8086 => Self::Intel,
            0x10DE => Self::Nvidia,
            _ => Self::Other,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Amd => "AMD",
            Self::Intel => "Intel",
            Self::Nvidia => "NVIDIA",
            Self::Other => "Other",
        }
    }
}

pub struct Context {
    pub factory: IDXGIFactory6,
    pub adapter: IDXGIAdapter1,
    pub device: ID3D12Device,
    /// Submissions go through this lock, as on Vulkan.
    pub queue: Mutex<ID3D12CommandQueue>,
    /// Signalled with rising values as submissions finish.
    pub fence: ID3D12Fence,
    pub name: String,
    pub vendor: GpuVendor,
    pub uma: bool,
    pub cache_coherent_uma: bool,
    pub is_xbox_one: bool,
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

static CONTEXT: Mutex<Option<Result<Arc<Context>, String>>> = Mutex::new(None);

/// The process's Direct3D 12 context, made the first time it is asked for.
pub fn get() -> Result<Arc<Context>, String> {
    let mut slot = CONTEXT.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        // SAFETY: COM calls with valid arguments; failures are returned.
        *slot = Some(unsafe { Context::new() }.map(Arc::new));
    }
    match slot.as_ref().expect("just set") {
        Ok(cx) => Ok(cx.clone()),
        Err(e) => Err(e.clone()),
    }
}

/// Drop the process context, so the next [`get`] makes a fresh device. Xbox One
/// suspends the GPU context with the app; after resume the old device is gone
/// (presenting on it fails and resources come back corrupt), so the host resets
/// it there and every holder drops its old resources first.
pub fn reset() {
    *CONTEXT.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The adapter Direct3D 12 uses, its memory and its zero-copy support, for `divaxctl gpu-check`.
pub fn adapter_info() -> Result<String, String> {
    let cx = get()?;
    // SAFETY: a plain query of the adapter.
    let desc = unsafe { cx.adapter.GetDesc1() }.map_err(|e| e.to_string())?;
    Ok(format!(
        "{} ({}{}) · {} MiB video memory, {} MiB shared · resource binding tier {} · {}",
        cx.name,
        cx.vendor.label(),
        if cx.is_xbox_one {
            ", Xbox One UMA"
        } else if cx.cache_coherent_uma {
            ", CacheCoherent UMA"
        } else if cx.uma {
            ", UMA"
        } else {
            ""
        },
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
            let mut chosen: Option<(IDXGIAdapter1, String, u32, ID3D12Device)> = None;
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
                    chosen = Some((adapter, name, desc.VendorId, device));
                    break;
                }
            }
            let (adapter, name, vendor_id, device) = chosen.ok_or("no GPU with Direct3D 12")?;
            let vendor = GpuVendor::from_id(vendor_id);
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
            let mut arch = D3D12_FEATURE_DATA_ARCHITECTURE1::default();
            let _ = device.CheckFeatureSupport(
                D3D12_FEATURE_ARCHITECTURE1,
                (&raw mut arch).cast(),
                std::mem::size_of_val(&arch) as u32,
            );
            let is_xbox_one = cfg!(target_vendor = "uwp");
            let uma = is_xbox_one || arch.UMA.as_bool();
            let cache_coherent_uma = arch.CacheCoherentUMA.as_bool();
            // On Xbox One / UWP, guest memory is lazily committed (MEM_RESERVE + fault commit),
            // so `OpenExistingHeapFromAddress` over the entire 4 GiB space is disabled in favor
            // of the upload arena.
            let open_existing_heap = !is_xbox_one
                && windows::core::Interface::cast::<ID3D12Device3>(&device).is_ok();
            Ok(Self {
                factory,
                adapter,
                device,
                queue: Mutex::new(queue),
                fence,
                name,
                vendor,
                uma,
                cache_coherent_uma,
                is_xbox_one,
                open_existing_heap,
                binding_tier: options.ResourceBindingTier.0,
            })
        }
    }
}
