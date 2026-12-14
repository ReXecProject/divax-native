//! A window's flip-model swapchain: made on the window's thread from its `HWND`, then used by
//! the renderer's thread alone, as `divax-vulkan`'s layer.
//!
//! - Flip discard, three buffers, with the frame-latency waitable object: the renderer waits on
//!   it before drawing a frame, so frames queue at most one deep and pacing follows the display.
//! - VSync off presents with tearing where the display path allows it (variable refresh too).
//! - Present times come from `IDXGISwapChain::GetFrameStatistics` (the performance counter, as
//!   `divax_boot`'s frame clock on Windows).


use crate::context::{self, Context};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_ASPECT_RATIO_STRETCH, DXGI_SCALING_NONE,
    DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory5, IDXGISwapChain2, IDXGISwapChain3,
};
use windows::core::{IUnknown, Interface};

/// Told when a frame reaches the screen, with the time it did (performance counter, seconds).
static PRESENTED: OnceLock<fn(f64)> = OnceLock::new();
/// How long the last shown frame took from being handed to the GPU to reaching the screen (µs).
static SHOWN_AFTER: AtomicU64 = AtomicU64::new(0);

/// Call `f` with the time each presented frame reached the screen.
pub fn on_presented(f: fn(f64)) {
    let _ = PRESENTED.set(f);
}

/// How long the last shown frame took from being handed to the GPU to reaching the screen.
pub fn present_latency() -> Option<f64> {
    match SHOWN_AFTER.load(Ordering::Relaxed) {
        0 => None,
        us => Some(us as f64 / 1e6),
    }
}

/// Keep the screen on while the game runs (a gamepad is no input to the screen saver).
pub fn stay_awake() {
    #[cfg(not(target_vendor = "uwp"))]
    {
        use windows::Win32::System::Power::{
            ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
        };
        static ONCE: AtomicBool = AtomicBool::new(false);
        if !ONCE.swap(true, Ordering::Relaxed) {
            // SAFETY: a flag change for this process. Kept until it ends (ES_CONTINUOUS).
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)
            };
        }
    }
}

pub(crate) struct Swapchain {
    pub chain: IDXGISwapChain3,
    /// Signalled when the swapchain can take another frame.
    pub waitable: HANDLE,
    pub width: u32,
    pub height: u32,
    pub tearing: bool,
}

enum NativeWindow {
    Hwnd(HWND),
    CoreWindow(*mut core::ffi::c_void),
}

pub struct WindowLayer {
    window: NativeWindow,
    pub(crate) swapchain: Option<Swapchain>,
    /// The size the window asks for, packed (width << 32 | height).
    size: AtomicU64,
    vsync: AtomicBool,
    /// Bumped when the swapchain must be made again (resize, VSync change).
    pub(crate) stale: AtomicU32,
}

// SAFETY: the window handle and the swapchain may move to the renderer's thread; one thread uses
// the layer at a time.
unsafe impl Send for WindowLayer {}

impl WindowLayer {
    /// The layer of `window` (a Win32 HWND or a UWP/Xbox One WinRT `CoreWindow`).
    ///
    /// # Safety
    /// `window` must outlive the layer.
    pub unsafe fn attach(window: &impl HasWindowHandle) -> Result<Self, String> {
        let handle = window.window_handle().map_err(|e| e.to_string())?;
        let window = match handle.as_raw() {
            RawWindowHandle::Win32(h) => {
                NativeWindow::Hwnd(HWND(h.hwnd.get() as *mut core::ffi::c_void))
            }
            RawWindowHandle::WinRt(h) => NativeWindow::CoreWindow(h.core_window.as_ptr()),
            _ => return Err("not a Win32 or WinRT window".into()),
        };
        context::get()?;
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

    pub fn set_scale_factor(&self, _scale: f64) {}

    pub fn set_vsync(&self, on: bool) {
        if self.vsync.swap(on, Ordering::Relaxed) != on {
            self.stale.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Drop the swapchain (its device is gone after Xbox suspend/resume); the
    /// next `ensure` makes a fresh one on the same window with the new device.
    pub fn reset_swapchain(&mut self) {
        self.swapchain = None;
    }

    pub(crate) fn vsync(&self) -> bool {
        self.vsync.load(Ordering::Relaxed)
    }

    /// Whether the next [`WindowLayer::ensure`] resizes the swapchain's buffers, which needs the
    /// GPU done with them first.
    pub(crate) fn needs_resize(&self) -> bool {
        let size = self.size.load(Ordering::Relaxed);
        self.swapchain
            .as_ref()
            .is_some_and(|s| (s.width, s.height) != ((size >> 32) as u32, size as u32))
    }

    /// The swapchain, made (or resized) when needed. `None` while the window has no size.
    pub(crate) fn ensure(&mut self, cx: &Context) -> Result<Option<&mut Swapchain>, String> {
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
        let is_core_window = matches!(self.window, NativeWindow::CoreWindow(_));
        let tearing = !is_core_window && tearing(cx);
        let flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0
            | if tearing {
                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0
            } else {
                0
            };
        // SAFETY: COM calls on live objects with valid descriptions.
        unsafe {
            if let Some(s) = &self.swapchain {
                // The renderer has waited for the GPU and dropped its back-buffer references.
                s.chain
                    .ResizeBuffers(0, width, height, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(flags))
                    .map_err(|e| format!("swapchain resize: {e}"))?;
                let s = self.swapchain.as_mut().ok_or("no swapchain")?;
                (s.width, s.height) = (width, height);
                return Ok(Some(s));
            }
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 3,
                Scaling: if is_core_window {
                    DXGI_SCALING_ASPECT_RATIO_STRETCH
                } else {
                    DXGI_SCALING_STRETCH
                },
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                Flags: flags as u32,
                ..Default::default()
            };
            let queue = cx.queue.lock().unwrap_or_else(|e| e.into_inner());
            let chain = match self.window {
                NativeWindow::Hwnd(hwnd) => {
                    let c = cx
                        .factory
                        .CreateSwapChainForHwnd(&*queue, hwnd, &desc, None, None)
                        .map_err(|e| format!("swapchain: {e}"))?;
                    // Full screen is the window's own (borderless), never DXGI's exclusive mode.
                    let _ = cx.factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
                    c
                }
                NativeWindow::CoreWindow(ptr) => {
                    let core_win = IUnknown::from_raw_borrowed(&ptr).ok_or("null CoreWindow")?;
                    match cx.factory.CreateSwapChainForCoreWindow(&*queue, core_win, &desc, None) {
                        Ok(chain) => chain,
                        Err(first_err) => {
                            let mut fallback = desc;
                            fallback.Scaling = DXGI_SCALING_NONE;
                            cx.factory
                                .CreateSwapChainForCoreWindow(&*queue, core_win, &fallback, None)
                                .map_err(|e| format!("corewindow swapchain: {first_err} / {e}"))?
                        }
                    }
                }
            };
            drop(queue);
            let chain: IDXGISwapChain3 = chain.cast().map_err(|e| format!("swapchain: {e}"))?;
            let two: IDXGISwapChain2 = chain.cast().map_err(|e| format!("swapchain: {e}"))?;
            let _ = two.SetMaximumFrameLatency(1);
            let waitable = two.GetFrameLatencyWaitableObject();
            self.swapchain = Some(Swapchain {
                chain,
                waitable,
                width,
                height,
                tearing,
            });
        }
        eprintln!(
            "[d3d12] swapchain {width}x{height}, 3 buffers, flip discard{}",
            if tearing { ", tearing allowed" } else { "" }
        );
        Ok(self.swapchain.as_mut())
    }

    /// Present the current back buffer: on the next vertical blank with VSync, else at once
    /// (tearing where allowed).
    pub(crate) fn present(&mut self, encoded: u64) -> Result<(), String> {
        let vsync = self.vsync();
        let s = self.swapchain.as_ref().ok_or("no swapchain")?;
        // With VSync, present at the game's rate, not the display's: pacing is
        // in the guest clock (boot pacing inserts the waits), and Present(1)
        // would clamp a 120 FPS game to a 60 Hz display's blanks. Interval 0
        // with tearing allowed where the path permits; on displays without
        // tearing it still presents immediately (the sleep before it is what
        // paces), which is the same uncapped cadence without the tear flag.
        let (interval, flags) = if vsync {
            if s.tearing {
                (0, DXGI_PRESENT_ALLOW_TEARING)
            } else {
                (0, DXGI_PRESENT(0))
            }
        } else if s.tearing {
            (0, DXGI_PRESENT_ALLOW_TEARING)
        } else {
            (0, DXGI_PRESENT(0))
        };
        // SAFETY: a live swapchain; the back buffer's commands were submitted.
        unsafe { s.chain.Present(interval, flags) }
            .ok()
            .map_err(|e| format!("present: {e}"))?;
        shown(&s.chain, encoded);
        Ok(())
    }
}

/// Whether the display path can show torn frames (VSync off, variable refresh).
fn tearing(cx: &Context) -> bool {
    let Ok(f5) = cx.factory.cast::<IDXGIFactory5>() else {
        return false;
    };
    let mut allow = windows::core::BOOL(0);
    // SAFETY: writes the BOOL it is given.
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

/// The performance counter in ns: the clock of the swapchain's present times.
pub(crate) fn now_ns() -> u64 {
    let (mut count, mut frequency) = (0i64, 0i64);
    // SAFETY: each writes the value it is given.
    unsafe {
        let _ = windows::Win32::System::Performance::QueryPerformanceCounter(&mut count);
        let _ = windows::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency);
    }
    (u128::from(count as u64) * 1_000_000_000 / u128::from(frequency.max(1) as u64)) as u64
}

/// After a present: the last frame's time on screen from the swapchain's statistics, told to
/// the frame pacer.
fn shown(chain: &IDXGISwapChain3, encoded: u64) {
    // SAFETY: a plain query; it fails until a frame has been shown.
    let mut stats = Default::default();
    if unsafe { chain.GetFrameStatistics(&mut stats) }.is_err() {
        return;
    }
    let stats: windows::Win32::Graphics::Dxgi::DXGI_FRAME_STATISTICS = stats;
    record_presented(stats.SyncQPCTime as u64, encoded);
}

/// Record a swapchain's `SyncQPCTime` for [`present_latency`] and [`on_presented`].
pub(crate) fn record_presented(sync_qpc_time: u64, encoded: u64) {
    let frequency = {
        let mut f = 0i64;
        // SAFETY: writes the value it is given.
        let _ = unsafe { windows::Win32::System::Performance::QueryPerformanceFrequency(&mut f) };
        f.max(1) as u64
    };
    let at = (u128::from(sync_qpc_time) * 1_000_000_000 / u128::from(frequency)) as u64;
    SHOWN_AFTER.store(at.saturating_sub(encoded) / 1000, Ordering::Relaxed);
    if let Some(hook) = PRESENTED.get() {
        hook(at as f64 / 1e9);
    }
}
