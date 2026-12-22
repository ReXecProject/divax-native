//! A window's Vulkan surface and its swapchain, which frames are presented to. Made on the
//! window's thread, then moved to the renderer's, which alone uses it.

use crate::context::{self, Context};
use ash::vk;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Told when a frame reaches the screen, with the time it did (`CLOCK_MONOTONIC` seconds).
static PRESENTED: std::sync::OnceLock<fn(f64)> = std::sync::OnceLock::new();

/// How long the last shown frame took from being handed to the GPU to reaching the screen (µs).
static SHOWN_AFTER: AtomicU64 = AtomicU64::new(0);

/// Call `f` with the time each presented frame reached the screen.
///
/// With `VK_KHR_present_wait` (Mesa 22 and newer, NVIDIA 515 and newer) that is when the
/// display really showed it ([`watch_present`]); without, when the present was queued, which
/// runs ahead of the display and drifts against it.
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
///
/// Asks the desktop through `xdg-screensaver`/`systemd-inhibit` when one is there; otherwise
/// nothing changes.
pub fn stay_awake() {
    static ONCE: AtomicBool = AtomicBool::new(false);
    if ONCE.swap(true, Ordering::Relaxed) {
        return;
    }
    // Held for the life of the process: `systemd-inhibit` keeps its lock while its child runs,
    // and the child waits for this process to end.
    let pid = std::process::id();
    let _ = std::process::Command::new("systemd-inhibit")
        .args([
            "--what=idle",
            "--who=DivaX Native",
            "--why=Playing",
            "--mode=block",
            "sh",
            "-c",
            &format!("while kill -0 {pid} 2>/dev/null; do sleep 5; done"),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

pub(crate) struct Swapchain {
    pub handle: vk::SwapchainKHR,
    pub images: Vec<vk::Image>,
    pub views: Vec<vk::ImageView>,
    pub format: vk::Format,
    pub extent: vk::Extent2D,
    /// Signalled when the frame drawn into image n may be presented.
    pub ready: Vec<vk::Semaphore>,
    /// The id of the last present (`VK_KHR_present_id`; ids rise per swapchain).
    pub presented: u64,
}

pub struct WindowLayer {
    pub(crate) surface: vk::SurfaceKHR,
    pub(crate) swapchain: Option<Swapchain>,
    /// The size the window asks for, packed (width << 32 | height).
    size: AtomicU64,
    vsync: AtomicBool,
    /// Bumped when the swapchain must be made again (resize, vsync change).
    pub(crate) stale: AtomicU32,
}

// SAFETY: Vulkan handles may move between threads; one thread uses the layer at a time.
unsafe impl Send for WindowLayer {}

impl WindowLayer {
    /// A surface on `window`.
    ///
    /// # Safety
    /// `window` must outlive the layer.
    pub unsafe fn attach(
        window: &(impl HasWindowHandle + HasDisplayHandle),
    ) -> Result<Self, String> {
        let cx = context::get()?;
        let display = window.display_handle().map_err(|e| e.to_string())?;
        let handle = window.window_handle().map_err(|e| e.to_string())?;
        // SAFETY: the handles are live; the caller keeps the window alive.
        // KosmicKrisp (Vulkan on Metal) surfaces are made from a CAMetalLayer; winit hands
        // us the NSView, so resolve (or install) its layer first.
        #[cfg(target_os = "macos")]
        let surface = {
            let view = match handle.as_raw() {
                raw_window_handle::RawWindowHandle::AppKit(h) => h.ns_view.as_ptr(),
                _ => std::ptr::null_mut(),
            };
            let layer = unsafe { metal_layer(view) };
            let ns_view = std::ptr::NonNull::new(layer)
                .unwrap_or_else(|| unsafe { std::ptr::NonNull::new_unchecked(view) });
            let metal_handle = raw_window_handle::RawWindowHandle::AppKit(
                raw_window_handle::AppKitWindowHandle::new(ns_view),
            );
            unsafe {
                ash_window::create_surface(&cx.entry, &cx.instance, display.as_raw(), metal_handle, None)
            }
        };
        #[cfg(not(target_os = "macos"))]
        let surface = unsafe {
            ash_window::create_surface(&cx.entry, &cx.instance, display.as_raw(), handle.as_raw(), None)
        };
        #[cfg(target_os = "macos")]
        let surface = surface.map_err(|e| format!("cannot make a Vulkan surface: {e}"))?;
        #[cfg(not(target_os = "macos"))]
        let surface = surface.map_err(|e| format!("cannot make a Vulkan surface: {e}"))?;
        // SAFETY: plain queries on live handles.
        let presentable = unsafe {
            cx.surface
                .get_physical_device_surface_support(cx.physical, cx.queue_family, surface)
        }
        .unwrap_or(false);
        if !presentable {
            // SAFETY: made above, not used elsewhere.
            unsafe { cx.surface.destroy_surface(surface, None) };
            return Err(format!("{} cannot present to this window", cx.name));
        }
        Ok(Self {
            surface,
            swapchain: None,
            size: AtomicU64::new(0),
            vsync: AtomicBool::new(true),
            stale: AtomicU32::new(0),
        })
    }

    /// The window's size in pixels.
    pub fn resize(&self, width: u32, height: u32) {
        let packed = u64::from(width) << 32 | u64::from(height);
        if self.size.swap(packed, Ordering::Relaxed) != packed {
            self.stale.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn set_scale_factor(&self, _scale: f64) {}

    /// Wait for the display's vertical blank (FIFO) or not (mailbox / immediate).
    pub fn set_vsync(&self, on: bool) {
        if self.vsync.swap(on, Ordering::Relaxed) != on {
            self.stale.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn wanted_size(&self) -> (u32, u32) {
        let packed = self.size.load(Ordering::Relaxed);
        ((packed >> 32) as u32, packed as u32)
    }

    /// The swapchain, made (again) when there is none or it is out of date. `None` while the
    /// window has no area (minimised).
    pub(crate) fn ensure(&mut self, cx: &Context) -> Result<Option<&Swapchain>, String> {
        if self.stale.swap(0, Ordering::Relaxed) != 0 || self.swapchain.is_none() {
            self.rebuild(cx)?;
        }
        Ok(self.swapchain.as_ref())
    }

    pub(crate) fn invalidate(&self) {
        self.stale.fetch_add(1, Ordering::Relaxed);
    }

    fn rebuild(&mut self, cx: &Context) -> Result<(), String> {
        // SAFETY: waits for the GPU, then replaces swapchain objects nothing uses any more.
        unsafe {
            let _ = cx.device.device_wait_idle();
        }
        let old = self.swapchain.take();
        let caps = unsafe {
            cx.surface
                .get_physical_device_surface_capabilities(cx.physical, self.surface)
        }
        .map_err(|e| format!("surface: {e}"))?;
        let (w, h) = self.wanted_size();
        let extent = if caps.current_extent.width != u32::MAX {
            caps.current_extent
        } else {
            vk::Extent2D {
                width: w.clamp(caps.min_image_extent.width, caps.max_image_extent.width.max(1)),
                height: h.clamp(caps.min_image_extent.height, caps.max_image_extent.height.max(1)),
            }
        };
        // The picture as the window is now. A phone held sideways reports its panel's own
        // turn as the current transform: naming that one would tell the compositor the picture
        // is already turned, and it would show it on its side.
        let transform = if caps
            .supported_transforms
            .contains(vk::SurfaceTransformFlagsKHR::IDENTITY)
        {
            vk::SurfaceTransformFlagsKHR::IDENTITY
        } else {
            caps.current_transform
        };
        if extent.width == 0 || extent.height == 0 {
            if let Some(old) = old {
                destroy(cx, old);
            }
            return Ok(());
        }
        let formats = unsafe {
            cx.surface
                .get_physical_device_surface_formats(cx.physical, self.surface)
        }
        .map_err(|e| format!("surface: {e}"))?;
        // Plain 8-bit, not sRGB: the game's colours are shown as they are, as on macOS.
        let format = formats
            .iter()
            .find(|f| {
                matches!(f.format, vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM)
                    && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
            })
            .or(formats.first())
            .copied()
            .ok_or("the surface has no formats")?;
        let modes = unsafe {
            cx.surface
                .get_physical_device_surface_present_modes(cx.physical, self.surface)
        }
        .unwrap_or_default();
        let vsync = self.vsync.load(Ordering::Relaxed);
        // With VSync, FIFO: measured on screen (Mesa, Wayland, present times from
        // `VK_KHR_present_wait`) every refresh showed a new frame, where MAILBOX repeated or
        // replaced one every ~1.5 s. `DIVAX_MAILBOX=1` uses MAILBOX.
        let mailbox = std::env::var_os("DIVAX_MAILBOX").is_some_and(|v| v != "0");
        let wanted: &[vk::PresentModeKHR] = match (vsync, mailbox) {
            (true, false) => &[],
            (true, true) => &[vk::PresentModeKHR::MAILBOX],
            (false, _) => &[vk::PresentModeKHR::IMMEDIATE, vk::PresentModeKHR::MAILBOX],
        };
        let mode = wanted
            .iter()
            .copied()
            .find(|m| modes.contains(m))
            .unwrap_or(vk::PresentModeKHR::FIFO);
        // 3 images under VSync: one presenting, one queued, one rendering — the lowest
        // FIFO depth that does not stall acquire behind a slow compositor release, and
        // far less present latency than a deep queue. VSync off keeps 2.
        let desired = if vsync { 3 } else { 2 };
        let mut count = caps.min_image_count.max(desired);
        if caps.max_image_count != 0 {
            count = count.min(caps.max_image_count);
        }
        let composite = [
            vk::CompositeAlphaFlagsKHR::OPAQUE,
            vk::CompositeAlphaFlagsKHR::INHERIT,
            vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
            vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
        ]
        .into_iter()
        .find(|c| caps.supported_composite_alpha.contains(*c))
        .unwrap_or(vk::CompositeAlphaFlagsKHR::OPAQUE);
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(self.surface)
            .min_image_count(count)
            .image_format(format.format)
            .image_color_space(format.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(transform)
            .composite_alpha(composite)
            .present_mode(mode)
            .clipped(true)
            .old_swapchain(old.as_ref().map_or(vk::SwapchainKHR::null(), |s| s.handle));
        let handle = unsafe { cx.swapchain.create_swapchain(&info, None) }
            .map_err(|e| format!("swapchain: {e}"));
        if let Some(old) = old {
            destroy(cx, old);
        }
        let handle = handle?;
        let images = unsafe { cx.swapchain.get_swapchain_images(handle) }
            .map_err(|e| format!("swapchain: {e}"))?;
        let mut views = Vec::new();
        let mut ready = Vec::new();
        for &image in &images {
            let view = unsafe {
                cx.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format.format)
                        .subresource_range(color_range()),
                    None,
                )
            }
            .map_err(|e| format!("swapchain view: {e}"))?;
            views.push(view);
            ready.push(
                unsafe { cx.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
                    .map_err(|e| format!("semaphore: {e}"))?,
            );
        }
        eprintln!(
            "[vulkan] swapchain {}x{}, {} images, {mode:?}{}",
            extent.width,
            extent.height,
            images.len(),
            if caps.current_transform == vk::SurfaceTransformFlagsKHR::IDENTITY {
                String::new()
            } else {
                format!(", display turned {:?}", caps.current_transform)
            }
        );
        self.swapchain = Some(Swapchain {
            handle,
            images,
            views,
            format: format.format,
            extent,
            ready,
            presented: 0,
        });
        Ok(())
    }

    /// Note that a frame handed to the GPU at `encoded` (monotonic ns) is on screen now.
    pub(crate) fn shown(encoded: u64) {
        let now = monotonic_ns();
        SHOWN_AFTER.store(now.saturating_sub(encoded) / 1000, Ordering::Relaxed);
        screen_stats(now);
        if let Some(hook) = PRESENTED.get() {
            // `shown` fires right after `wait_for_present` returns, so pass `0.0` to let the
            // pacing layer stamp the exact current boot-clock instant without cross-clock drift.
            hook(0.0);
        }
    }
}

/// With `DIVAX_LOG_FPS` and present times from the display: every 2 s, what reached the screen —
/// frames shown, refreshes that showed the previous frame again (a stutter you can see), and
/// frames replaced in the queue before they were shown (a skip).
fn screen_stats(now: u64) {
    struct Stats {
        last: u64,
        since: u64,
        /// The last gaps: the refresh is their median (single reports are a few ms early or late,
        /// and an average follows that jitter).
        gaps: std::collections::VecDeque<u64>,
        shown: u32,
        repeated: u32,
        replaced: u32,
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static STATS: Mutex<Stats> = Mutex::new(Stats {
        last: 0,
        since: 0,
        gaps: std::collections::VecDeque::new(),
        shown: 0,
        repeated: 0,
        replaced: 0,
    });
    if !*ON.get_or_init(|| {
        std::env::var_os("DIVAX_LOG_FPS").is_some_and(|v| v != "0") && watcher().is_some()
    }) {
        return;
    }
    let mut s = STATS.lock().unwrap_or_else(|e| e.into_inner());
    let gap = now.saturating_sub(s.last);
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if s.last != 0 && *TRACE.get_or_init(|| std::env::var_os("DIVAX_TRACE_PRESENT").is_some()) {
        eprintln!("[present] {:.3}", gap as f64 / 1e6);
    }
    if s.last != 0 && gap < 100_000_000 {
        s.shown += 1;
        s.gaps.push_back(gap);
        if s.gaps.len() > 64 {
            s.gaps.pop_front();
        }
        let mut sorted: Vec<u64> = s.gaps.iter().copied().collect();
        sorted.sort_unstable();
        let refresh = sorted[sorted.len() / 2].max(4_000_000);
        // A report a few ms late is followed by one as early: only well past one refresh is a
        // repeat, and only well under one a replaced frame.
        if gap < refresh / 4 {
            s.replaced += 1;
        } else if gap * 10 > refresh * 16 {
            s.repeated += ((gap + refresh / 2) / refresh).saturating_sub(1) as u32;
        }
    }
    s.last = now;
    if s.since == 0 {
        s.since = now;
    }
    if now - s.since >= 2_000_000_000 {
        eprintln!(
            "[vulkan] on screen: {} frames, {} refreshes repeated, {} frames replaced",
            s.shown, s.repeated, s.replaced
        );
        s.since = now;
        s.shown = 0;
        s.repeated = 0;
        s.replaced = 0;
    }
}

pub(crate) fn monotonic_ns() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

pub(crate) fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

// ---- when frames reach the screen -----------------------------------------------------------

/// The present watcher: a thread that waits for each presented frame (by its present id) to reach
/// the screen, and reports the time it did. `busy` is held while it waits on a swapchain, so a
/// swapchain is destroyed only once no wait uses it.
struct Watcher {
    send: Mutex<std::sync::mpsc::Sender<(vk::SwapchainKHR, u64, u64)>>,
    busy: Arc<Mutex<()>>,
    retired: Arc<Mutex<crate::fast::HashSet<vk::SwapchainKHR>>>,
}

static WATCHER: std::sync::OnceLock<Option<Watcher>> = std::sync::OnceLock::new();

fn watcher() -> Option<&'static Watcher> {
    WATCHER
        .get_or_init(|| {
            let cx = context::get().ok()?;
            let wait = cx.present_wait.clone()?;
            let (send, receive) = std::sync::mpsc::channel::<(vk::SwapchainKHR, u64, u64)>();
            let busy = Arc::new(Mutex::new(()));
            let retired = Arc::new(Mutex::new(crate::fast::HashSet::default()));
            let w = (busy.clone(), retired.clone());
            std::thread::Builder::new()
                .name("divax-present".into())
                .spawn(move || {
                    let (busy, retired) = w;
                    for (swapchain, id, encoded) in receive {
                        // Up to half a second per frame, in steps that let a swapchain go.
                        for _ in 0..10 {
                            let _busy = busy.lock().unwrap_or_else(|e| e.into_inner());
                            if retired
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .contains(&swapchain)
                            {
                                break;
                            }
                            // SAFETY: a live swapchain of this device (not retired: `destroy`
                            // waits for `busy` after retiring it).
                            match unsafe { wait.wait_for_present(swapchain, id, 50_000_000) } {
                                Ok(()) => {
                                    WindowLayer::shown(encoded);
                                    break;
                                }
                                Err(vk::Result::TIMEOUT) => {}
                                Err(_) => break,
                            }
                        }
                    }
                })
                .ok()?;
            Some(Watcher {
                send: Mutex::new(send),
                busy,
                retired,
            })
        })
        .as_ref()
}

/// Whether presents carry ids that [`watch_present`] waits for.
pub(crate) fn present_ids() -> bool {
    watcher().is_some()
}

/// Present `id` of `swapchain` was queued (encoded at `encoded`, ns): report when it is shown.
pub(crate) fn watch_present(swapchain: vk::SwapchainKHR, id: u64, encoded: u64) {
    if let Some(w) = watcher() {
        let _ = w
            .send
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send((swapchain, id, encoded));
    }
}

fn destroy(cx: &Context, s: Swapchain) {
    // No present wait may be using it.
    if let Some(w) = watcher() {
        w.retired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(s.handle);
        drop(w.busy.lock().unwrap_or_else(|e| e.into_inner()));
    }
    // SAFETY: the device is idle (see `rebuild` and `Drop`); nothing uses these any more.
    unsafe {
        for v in s.views {
            cx.device.destroy_image_view(v, None);
        }
        for r in s.ready {
            cx.device.destroy_semaphore(r, None);
        }
        cx.swapchain.destroy_swapchain(s.handle, None);
    }
}

impl Drop for WindowLayer {
    fn drop(&mut self) {
        let Ok(cx) = context::get() else { return };
        // SAFETY: the GPU is idle before the surface and its swapchain go.
        unsafe {
            let _ = cx.device.device_wait_idle();
        }
        if let Some(s) = self.swapchain.take() {
            destroy(cx, s);
        }
        // SAFETY: made in `attach`; its swapchain is gone.
        unsafe { cx.surface.destroy_surface(self.surface, None) };
    }
}


/// The CAMetalLayer of an AppKit view, installed on it when it has none (KosmicKrisp
/// surfaces). Plain Objective-C runtime calls; nulls fall back to the view itself.
#[cfg(target_os = "macos")]
unsafe fn metal_layer(view: *mut std::ffi::c_void) -> *mut std::ffi::c_void {
    type Send = unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    type BoolSend = unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void, bool);
    unsafe extern "C" {
        fn objc_msgSend(receiver: *mut std::ffi::c_void, selector: *mut std::ffi::c_void, ...) -> *mut std::ffi::c_void;
        fn sel_registerName(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
        fn objc_getClass(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
        fn object_getClass(obj: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    if view.is_null() {
        return view;
    }
    let sel = |s: &std::ffi::CStr| unsafe { sel_registerName(s.as_ptr()) };
    let send: Send = unsafe { std::mem::transmute(objc_msgSend as usize) };
    let _ = sel;
    let layer_sel = sel(c"layer");
    let layer = unsafe { send(view, layer_sel) };
    if !layer.is_null() {
        let metal = unsafe { objc_getClass(c"CAMetalLayer".as_ptr()) };
        let cls = unsafe { object_getClass(layer) };
        if cls == metal {
            return layer;
        }
    }
    let set_wants: BoolSend = unsafe { std::mem::transmute(objc_msgSend as usize) };
    unsafe { set_wants(view, sel(c"setWantsLayer:"), true) };
    let metal = unsafe { objc_getClass(c"CAMetalLayer".as_ptr()) };
    if metal.is_null() {
        return view;
    }
    let made = unsafe { send(metal, sel(c"alloc")) };
    let made = if made.is_null() {
        made
    } else {
        unsafe { send(made, sel(c"init")) }
    };
    if made.is_null() {
        return view;
    }
    type Send3 = unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void, *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    let send3: Send3 = unsafe { std::mem::transmute(objc_msgSend as usize) };
    unsafe { send3(view, sel(c"setLayer:"), made) };
    made
}
